use std::path::{Path, PathBuf};

use super::{copy_tree, reject_escaping_includes, reject_escaping_symlinks};
use crate::{is_safe_name, kernel_cache, tools, BuildArgs, KernelInputs, SyncInput};

/// The staged inputs both builds share. Dropping it unstages them.
pub(super) struct StagedBuild {
    pub(super) output: PathBuf,
    pub(super) profiles: Vec<String>,
    _profile_dirs: Vec<RemoveDirOnDrop>,
    _mkosi_local: RemoveDirOnDrop,
    // INVARIANT: after `_mkosi_local`, so it drops only once the staging is removed.
    _staging_marker: StagingMarker,
    // INVARIANT: the last field, so the lock is released after the guards above unstage.
    _build_lock: fs_err::File,
}

/// Validate the build inputs and stage them under the build lock.
pub(super) fn stage_build(args: &BuildArgs) -> anyhow::Result<StagedBuild> {
    validate_image_inputs(args)?;
    let build_lock = lock_checkout(Path::new(BUILD_LOCK))?;
    let staging_marker = mark_staging(Path::new(MKOSI_LOCAL_MARKER), Path::new(MKOSI_LOCAL))?;
    let mkosi_local = stage_mkosi_local(args)?;
    tools::resolve_mkosi()?;
    let output = fresh_output_dir(Path::new("output"), &args.name)?;
    let seed_dir = PathBuf::from("mkosi/base/mkosi.local/mkosi.extra/var/lib/cloud/seed/nocloud");
    if let Some(ref ci) = args.cloud_init {
        inject_cloud_init(ci, &seed_dir)?;
    }
    let (profiles, profile_dirs) = stage_profiles(args)?;
    Ok(StagedBuild {
        output,
        profiles,
        _profile_dirs: profile_dirs,
        _mkosi_local: mkosi_local,
        _staging_marker: staging_marker,
        _build_lock: build_lock,
    })
}

fn validate_image_inputs(args: &BuildArgs) -> anyhow::Result<()> {
    if let Some(ref ci) = args.cloud_init {
        if !ci.exists() {
            anyhow::bail!("cloud-init user-data not found: {}", ci.display());
        }
    }

    if let Some(ref extra) = args.extra {
        if !extra.exists() {
            anyhow::bail!("--extra directory not found: {}", extra.display());
        }
        if !extra.is_dir() {
            anyhow::bail!("--extra path is not a directory: {}", extra.display());
        }
    }

    if let Some(ref script) = args.script {
        if !script.exists() {
            anyhow::bail!("--script file not found: {}", script.display());
        }
        if !script.is_file() {
            anyhow::bail!("--script path is not a file: {}", script.display());
        }
    }
    Ok(())
}

/// Stage `--sync-input` and `--extra` under `mkosi.local/`, removed when the guard drops.
fn stage_mkosi_local(args: &BuildArgs) -> anyhow::Result<RemoveDirOnDrop> {
    // Keeps operator prep from bin/confos-fetch-<NAME>; the guard removes the dir after the build.
    let mkosi_local = PathBuf::from(MKOSI_LOCAL);
    write_sync_inputs(&mkosi_local, &args.sync_inputs)?;

    let guard = RemoveDirOnDrop {
        dir: mkosi_local.clone(),
    };
    let mkosi_local_extra = mkosi_local.join("mkosi.extra");
    fs_err::create_dir_all(&mkosi_local_extra)?;

    if let Some(ref extra) = args.extra {
        copy_tree(extra, &mkosi_local_extra)?;
    }
    Ok(guard)
}

/// Mark `staged` as holding this build's injections, refusing an unfinished build's leftovers.
fn mark_staging(marker: &Path, staged: &Path) -> anyhow::Result<StagingMarker> {
    // INVARIANT: create_new fails on any existing path, a dangling symlink included.
    let created = fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker);
    match created {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
            "an interrupted build, or one whose clean-up failed, left its staging in {staged}. \
             Once no process from that build is still running \
             (`pgrep -af 'mkosi|systemd-nspawn|systemd-repart|confos'`), remove it with \
             `sudo rm -rf {staged} {marker}`, rerun the prep that staged into it \
             (for example bin/confos-fetch-*), then build again.",
            staged = staged.display(),
            marker = marker.display()
        ),
        Err(e) => return Err(e.into()),
    }
    Ok(StagingMarker {
        marker: marker.to_path_buf(),
        staged: staged.to_path_buf(),
    })
}

/// Removes `marker` on drop only once `staged` is gone, so a failed clean-up keeps it.
struct StagingMarker {
    marker: PathBuf,
    staged: PathBuf,
}

impl Drop for StagingMarker {
    fn drop(&mut self) {
        if is_gone(&self.staged) {
            let _ = fs_err::remove_file(&self.marker);
        }
    }
}

/// Nothing, not even a dangling symlink, is at `path`; a failed check counts as present.
fn is_gone(path: &Path) -> bool {
    matches!(fs_err::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Recreate `root/name` empty, refusing a symlink.
fn fresh_output_dir(root: &Path, name: &Path) -> anyhow::Result<PathBuf> {
    let dir = root.join(name);
    if fs_err::exists(&dir)? {
        let meta = fs_err::symlink_metadata(&dir)?;
        if meta.is_symlink() {
            anyhow::bail!(
                "output path is a symlink (refusing to delete): {}",
                name.display()
            );
        }
        fs_err::remove_dir_all(&dir)?;
    }
    fs_err::create_dir_all(&dir)?;
    Ok(dir.canonicalize()?)
}

/// The enabled profiles in mkosi order, and the guards that unstage `--profile-dir` copies.
fn stage_profiles(args: &BuildArgs) -> anyhow::Result<(Vec<String>, Vec<RemoveDirOnDrop>)> {
    let profiles_root = Path::new("mkosi/base/mkosi.profiles");
    sweep_stale_staged_profiles(profiles_root)?;
    let mut profiles = args.profiles.clone();
    let guards = stage_profile_dirs(profiles_root, &args.profile_dirs, &mut profiles)?;
    for profile in &profiles {
        tracing::debug!("profile enabled: {profile}");
    }
    Ok((profiles, guards))
}

/// Build or reuse the custom kernel and stage it into the image tree.
pub(super) fn stage_kernel(inputs: &KernelInputs) -> anyhow::Result<kernel_cache::KernelArtifact> {
    let kernel = kernel_cache::ensure_kernel(false, inputs.clone())?;
    println!("custom kernel ready");

    let staged_kernel_dir = PathBuf::from("mkosi/base/mkosi.local/mkosi.extra/usr/lib/modules")
        .join(&kernel.linux_version);
    fs_err::create_dir_all(&staged_kernel_dir)?;
    fs_err::copy(&kernel.vmlinuz_path, staged_kernel_dir.join("vmlinuz"))?;
    Ok(kernel)
}

/// Inject cloud-init user-data into the mkosi.local/mkosi.extra seed directory.
/// The NoCloud datasource picks up user-data from /var/lib/cloud/seed/nocloud/.
fn inject_cloud_init(user_data: &Path, seed_dir: &Path) -> anyhow::Result<()> {
    fs_err::create_dir_all(seed_dir)?;

    // Copy user-data
    fs_err::copy(user_data, seed_dir.join("user-data"))?;

    // Create minimal meta-data
    fs_err::write(
        seed_dir.join("meta-data"),
        "instance-id: confos-sealed\nlocal-hostname: confos\n",
    )?;

    println!("Cloud-init: config measured in image, will run at boot");

    Ok(())
}

/// Removes a staged directory on drop, error paths included. Used for the
/// `mkosi.local/` overlay (which holds every per-build injection) and for each
/// `--profile-dir` copy.
///
/// Cannot run on a hard kill; the next build then refuses to start (`MKOSI_LOCAL_MARKER`).
/// Exit-time cleanup wipes `mkosi.local/` wholesale because everything in it is
/// spent by then; entry-time recovery must stay scoped (the sync-input subdir,
/// the staged-profile marker), since prep for the build about to run is
/// indistinguishable from a dead build's residue.
pub(super) struct RemoveDirOnDrop {
    pub(super) dir: PathBuf,
}

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = tools::force_remove_dir_all(&self.dir);
    }
}

/// Marks a profile dir as staged; sits at its root, never inside the image's
/// mkosi.extra tree. Absence means in-tree, which is never ours to remove.
const STAGED_PROFILE_MARKER: &str = ".confos-staged-profile";

/// Subdirectory of `mkosi.local` holding the `--sync-input` files. The
/// directory boundary is the recovery scope: clearing it cannot touch
/// operator prep staged elsewhere in `mkosi.local`.
const SYNC_INPUT_DIR: &str = ".confos-sync-inputs";

/// The base config's `mkosi.local/`: operator prep plus this build's injections.
const MKOSI_LOCAL: &str = "mkosi/base/mkosi.local";

/// Present from before a build stages into `MKOSI_LOCAL` until that directory is gone.
const MKOSI_LOCAL_MARKER: &str = ".confos-build-staged";

/// Whole-checkout build lock: builds share `mkosi.local/`, `mkosi.profiles/`,
/// `mkosi.output/` and `output/`, so they cannot overlap.
const BUILD_LOCK: &str = ".confos-build.lock";

/// Take the exclusive build lock, released on drop and on process death (the
/// kernel drops flock on close, hard kills included).
///
/// Holding it means no other confos build is running; a killed build's mkosi child may still be.
fn lock_checkout(path: &Path) -> anyhow::Result<fs_err::File> {
    let lock = fs_err::File::create(path)?;
    match lock.file().try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another confos build is already running in this checkout (lock: {}). \
             Builds share mkosi.local, mkosi.profiles and mkosi.output, so they \
             cannot overlap — wait for it to finish.",
            path.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(anyhow::Error::new(e).context(format!("taking build lock {}", path.display())))
        }
    }
}

/// Clear the `--sync-input` files a dead build left behind and stage this
/// build's under `mkosi.local/.confos-sync-inputs/`.
fn write_sync_inputs(mkosi_local: &Path, inputs: &[SyncInput]) -> anyhow::Result<()> {
    let dir = mkosi_local.join(SYNC_INPUT_DIR);
    if fs_err::symlink_metadata(&dir).is_ok() {
        tracing::warn!("removing stale --sync-input files left by an interrupted build");
        tools::force_remove_dir_all(&dir)?;
    }
    if inputs.is_empty() {
        return Ok(());
    }
    fs_err::create_dir_all(&dir)?;
    for input in inputs {
        fs_err::write(dir.join(&input.name), format!("{}\n", input.value))?;
    }
    Ok(())
}

/// Profile name for an out-of-tree profile dir: its basename.
fn external_profile_name(dir: &Path) -> anyhow::Result<String> {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !is_safe_name(name) {
        anyhow::bail!(
            "--profile-dir {} basename is not a valid mkosi profile name (want [A-Za-z0-9_-]+)",
            dir.display()
        );
    }
    Ok(name.to_string())
}

/// Stage each `--profile-dir` as a copy under `mkosi/base/mkosi.profiles/`
/// for the build's duration and add its basename to `profiles` — unless the
/// caller already pinned a position for it via `--profile`, which decides
/// mkosi's config-merge order. Returns the guards that remove the copies.
///
/// A copy, not a symlink or an `Include=`: mkosi v26 resolves profiles only
/// under cwd's `mkosi.profiles/`, and CLI includes parse BEFORE the main
/// config tree while profiles parse after it — only a staged copy keeps
/// profile merge precedence identical to in-tree, which is what lets a
/// moved-out profile build bit-identically.
///
/// Expects `sweep_stale_staged_profiles` to have run first, so anything left
/// at a target path is in-tree.
fn stage_profile_dirs(
    profiles_root: &Path,
    dirs: &[PathBuf],
    profiles: &mut Vec<String>,
) -> anyhow::Result<Vec<RemoveDirOnDrop>> {
    // Validate every dir before staging any: a bad argument stages nothing.
    let mut validated: Vec<(String, &Path)> = Vec::new();
    for dir in dirs {
        let name = external_profile_name(dir)?;
        if !dir.join("mkosi.conf").is_file() {
            anyhow::bail!("--profile-dir has no mkosi.conf: {}", dir.display());
        }
        if validated.iter().any(|(staged, _)| *staged == name) {
            anyhow::bail!(
                "two --profile-dir arguments share the basename {name:?}; the second ({}) would silently replace the first",
                dir.display()
            );
        }
        if fs_err::symlink_metadata(profiles_root.join(&name)).is_ok() {
            // The sweep took every staged leftover, so this is in-tree.
            anyhow::bail!(
                "--profile-dir {} collides with in-tree profile {name:?} at {}",
                dir.display(),
                profiles_root.join(&name).display()
            );
        }
        reject_escaping_symlinks(dir)?;
        reject_escaping_includes(dir, Path::new(""))?;
        validated.push((name, dir));
    }

    let mut guards = Vec::new();
    for (name, dir) in validated {
        let target = profiles_root.join(&name);
        guards.push(RemoveDirOnDrop {
            dir: target.clone(),
        });
        // Marker before content: a kill mid-copy must leave a recognizably
        // staged dir, or the next run hard-errors on it.
        fs_err::create_dir_all(&target)?;
        fs_err::write(target.join(STAGED_PROFILE_MARKER), b"")?;
        copy_tree(dir, &target)?;
        tracing::info!("out-of-tree profile {name} staged from {}", dir.display());
        if !profiles.contains(&name) {
            profiles.push(name);
        }
    }
    Ok(guards)
}

/// Remove every staged profile under `mkosi.profiles/`. Call under the build
/// lock, which is what makes "staged" imply "abandoned".
///
/// Orphans are not just clutter: `--profile <name>` cannot tell one from an
/// in-tree profile, and `mkosi.profiles/` is git-tracked territory
/// `.gitignore` cannot cover by name, so `git add -A` would commit it.
fn sweep_stale_staged_profiles(profiles_root: &Path) -> anyhow::Result<()> {
    let entries = match fs_err::read_dir(profiles_root) {
        Ok(entries) => entries,
        // Staging creates it; absent is normal.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        // Unmarked means in-tree: never ours to remove.
        if !dir.join(STAGED_PROFILE_MARKER).is_file() {
            continue;
        }
        tracing::warn!(
            "removing stale staged profile {} left by an interrupted build",
            dir.display()
        );
        tools::force_remove_dir_all(&dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fresh_output_dir_clears_a_previous_build() {
        let root = TempDir::new().unwrap();
        let previous = root.path().join("ta");
        fs_err::create_dir_all(&previous).unwrap();
        for artifact in ["disk.raw", "uki.efi", "manifest.json"] {
            fs_err::write(previous.join(artifact), "").unwrap();
        }
        let output = fresh_output_dir(root.path(), Path::new("ta")).unwrap();
        assert_eq!(output, previous.canonicalize().unwrap());
        assert_eq!(fs_err::read_dir(&output).unwrap().count(), 0);
    }

    #[test]
    fn fresh_output_dir_refuses_a_symlink() {
        let root = TempDir::new().unwrap();
        let target = root.path().join("elsewhere");
        fs_err::create_dir_all(&target).unwrap();
        fs_err::write(target.join("keep"), "").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("ta")).unwrap();
        let error = fresh_output_dir(root.path(), Path::new("ta")).unwrap_err();
        assert!(error.to_string().contains("refusing to delete"));
        assert!(target.join("keep").exists());
    }

    fn mk_profile(dir: &Path) {
        fs_err::create_dir_all(dir).unwrap();
        fs_err::write(dir.join("mkosi.conf"), "[Content]\n").unwrap();
    }

    /// A valid out-of-tree profile named `c8s` plus an empty profiles root.
    fn profile_fixture() -> (TempDir, TempDir, PathBuf) {
        let src_root = TempDir::new().unwrap();
        let profiles_root = TempDir::new().unwrap();
        let src = src_root.path().join("c8s");
        mk_profile(&src);
        (src_root, profiles_root, src)
    }

    #[test]
    fn stage_profile_dirs_stages_marked_copy_and_appends_name() {
        let (_src_root, profiles_root, src) = profile_fixture();
        fs_err::write(src.join("data"), b"x").unwrap();
        let mut profiles = vec!["gpu".to_string()];
        let guards = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        let staged = profiles_root.path().join("c8s");
        assert!(staged.join("mkosi.conf").is_file());
        assert!(staged.join("data").is_file());
        assert!(staged.join(STAGED_PROFILE_MARKER).is_file());
        assert_eq!(profiles, ["gpu", "c8s"]);
        drop(guards);
        assert!(!staged.exists());
    }

    #[test]
    fn stage_profile_dirs_keeps_explicit_profile_position() {
        let (_src_root, profiles_root, src) = profile_fixture();
        let mut profiles = vec!["c8s".to_string(), "dev".to_string()];
        let _g = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        assert_eq!(profiles, ["c8s", "dev"]);
    }

    #[test]
    fn stage_profile_dirs_rejects_unmarked_collision_but_replaces_stale() {
        let (_src_root, profiles_root, src) = profile_fixture();
        let in_tree = profiles_root.path().join("c8s");
        mk_profile(&in_tree);
        let mut profiles = vec![];
        assert!(
            stage_profile_dirs(
                profiles_root.path(),
                std::slice::from_ref(&src),
                &mut profiles
            )
            .is_err(),
            "unmarked (in-tree) profile must be a hard error"
        );
        // Once marked, the sweep is what frees the basename.
        fs_err::write(in_tree.join(STAGED_PROFILE_MARKER), b"").unwrap();
        fs_err::write(in_tree.join("stale"), b"").unwrap();
        sweep_stale_staged_profiles(profiles_root.path()).unwrap();
        let _g = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        assert!(
            !profiles_root.path().join("c8s/stale").exists(),
            "marked leftover must be replaced, not merged"
        );
    }

    #[test]
    fn stage_profile_dirs_rejects_duplicate_basenames() {
        let src_root = TempDir::new().unwrap();
        let profiles_root = TempDir::new().unwrap();
        let a = src_root.path().join("a/c8s");
        let b = src_root.path().join("b/c8s");
        mk_profile(&a);
        mk_profile(&b);
        let mut profiles = vec![];
        assert!(stage_profile_dirs(profiles_root.path(), &[a, b], &mut profiles).is_err());
    }

    #[test]
    fn sweep_stale_staged_profiles_removes_orphans_and_spares_in_tree() {
        let profiles_root = TempDir::new().unwrap();
        let orphan = profiles_root.path().join("c8s");
        mk_profile(&orphan);
        fs_err::write(orphan.join(STAGED_PROFILE_MARKER), b"").unwrap();
        let in_tree = profiles_root.path().join("attest");
        mk_profile(&in_tree);

        sweep_stale_staged_profiles(profiles_root.path()).unwrap();

        assert!(!orphan.exists(), "orphaned staged profile must be swept");
        assert!(in_tree.exists(), "in-tree profile must survive the sweep");
    }

    #[test]
    fn sweep_stale_staged_profiles_tolerates_a_missing_profiles_root() {
        let parent = TempDir::new().unwrap();
        sweep_stale_staged_profiles(&parent.path().join("never-existed")).unwrap();
    }

    /// Child-mode switch for the lock test below.
    const LOCK_PROBE_ENV: &str = "CONFOS_TEST_TRY_LOCK";

    /// Re-run this test binary as a lock-probe child; its exit code reports
    /// what `lock_checkout` saw in a separate process.
    fn probe_lock_from_child(path: &Path) -> i32 {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::build::staging::tests::build_lock_refuses_a_second_holder_and_frees_on_drop",
                "--nocapture",
            ])
            .env(LOCK_PROBE_ENV, path)
            .output()
            .unwrap();
        out.status.code().unwrap_or(-1)
    }

    #[test]
    fn build_lock_refuses_a_second_holder_and_frees_on_drop() {
        // Recovery rests on this exclusion. The contender is a child process:
        // same-process retake is platform-dependent (fcntl-style locks are
        // per-process), and the real contender is another build anyway.
        if let Ok(path) = std::env::var(LOCK_PROBE_ENV) {
            match lock_checkout(Path::new(&path)) {
                Ok(_held) => std::process::exit(3),
                Err(e) if e.to_string().contains("already running") => std::process::exit(42),
                Err(_) => std::process::exit(44),
            }
        }

        let dir = TempDir::new().unwrap();
        let path = dir.path().join(BUILD_LOCK);

        let held = lock_checkout(&path).unwrap();
        assert_eq!(
            probe_lock_from_child(&path),
            42,
            "a second build must not get the lock"
        );

        drop(held);
        assert_eq!(
            probe_lock_from_child(&path),
            3,
            "lock must be free once the holder is gone"
        );
    }

    #[test]
    fn stage_profile_dirs_rejects_escaping_symlink_in_profile_config() {
        let (_src_root, profiles_root, src) = profile_fixture();
        fs_err::create_dir_all(src.join("mkosi.conf.d")).unwrap();
        std::os::unix::fs::symlink(
            "../../common/shared.conf",
            src.join("mkosi.conf.d/shared.conf"),
        )
        .unwrap();

        let mut profiles = vec![];
        assert!(
            stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).is_err(),
            "a config symlink escaping the profile root must not be staged"
        );
        assert!(
            !profiles_root.path().join("c8s").exists(),
            "the rejected profile must not be left half-staged"
        );
    }

    fn sync_input(name: &str, value: &str) -> SyncInput {
        SyncInput {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    #[test]
    fn write_sync_inputs_stages_values_under_the_input_dir() {
        let local = TempDir::new().unwrap();
        write_sync_inputs(local.path(), &[sync_input("c8s-ref", "abc123")]).unwrap();

        assert_eq!(
            fs_err::read_to_string(local.path().join(SYNC_INPUT_DIR).join("c8s-ref")).unwrap(),
            "abc123\n"
        );
    }

    #[test]
    fn write_sync_inputs_clears_leftovers_even_with_no_inputs_of_its_own() {
        // Guards the silent-reuse failure, in the build that passed none.
        let local = TempDir::new().unwrap();
        let dir = local.path().join(SYNC_INPUT_DIR);
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::write(dir.join("c8s-ref"), "stale-ref\n").unwrap();

        write_sync_inputs(local.path(), &[]).unwrap();

        assert!(!dir.exists());
    }

    #[test]
    fn write_sync_inputs_leaves_operator_prep_alone() {
        // Only the input dir is ours; fetch-helper prep is not.
        let local = TempDir::new().unwrap();
        fs_err::write(local.path().join("attest-binary"), b"prep").unwrap();
        fs_err::create_dir_all(local.path().join(SYNC_INPUT_DIR)).unwrap();

        write_sync_inputs(local.path(), &[]).unwrap();

        assert!(local.path().join("attest-binary").exists());
    }

    #[test]
    fn staging_marker_is_kept_while_its_staging_remains() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let staged = root.path().join("mkosi.local");
        fs_err::create_dir(&staged).unwrap();
        drop(mark_staging(&marker, &staged).unwrap());
        assert!(marker.exists());
    }

    #[test]
    fn staging_marker_is_removed_once_its_staging_is_gone() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        drop(mark_staging(&marker, &root.path().join("mkosi.local")).unwrap());
        assert!(!marker.exists());
    }

    #[test]
    fn staging_marker_is_kept_when_its_staging_cannot_be_checked() {
        let root = TempDir::new().unwrap();
        let looped = root.path().join("looped");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        drop(mark_staging(&marker, &looped.join("mkosi.local")).unwrap());
        assert!(marker.exists());
    }

    #[test]
    fn mark_staging_refuses_an_existing_marker_and_keeps_the_staging() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let injected = root.path().join("mkosi.local/injected");
        fs_err::create_dir_all(injected.parent().unwrap()).unwrap();
        fs_err::write(&injected, "").unwrap();
        fs_err::write(&marker, "").unwrap();
        let Err(error) = mark_staging(&marker, injected.parent().unwrap()) else {
            panic!("staged over an unfinished build");
        };
        assert!(error.to_string().contains("sudo rm -rf"), "{error:#}");
        assert!(injected.exists() && marker.exists());
    }

    #[test]
    fn mark_staging_refuses_a_dangling_symlink_marker() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let target = root.path().join("victim");
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        let Err(error) = mark_staging(&marker, &root.path().join("mkosi.local")) else {
            panic!("staged over a dangling marker");
        };
        assert!(error.to_string().contains("sudo rm -rf"), "{error:#}");
        assert!(!target.exists());
    }

    #[test]
    fn external_profile_name_takes_basename() {
        assert_eq!(
            external_profile_name(Path::new("../c8s/node-guest-image/c8s")).unwrap(),
            "c8s"
        );
        assert_eq!(
            external_profile_name(Path::new("/abs/path/my_profile-2")).unwrap(),
            "my_profile-2"
        );
    }

    #[test]
    fn external_profile_name_rejects_unsafe_names() {
        for bad in ["/", "..", "a b", "pr!file", ""] {
            assert!(
                external_profile_name(Path::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn mkosi_local_cleanup_removes_directory_on_drop() {
        let parent = TempDir::new().unwrap();
        let dir = parent.path().join("mkosi.local");
        fs_err::create_dir_all(dir.join("mkosi.extra/etc")).unwrap();
        fs_err::write(dir.join("mkosi.extra/etc/file"), b"x").unwrap();

        {
            let _guard = RemoveDirOnDrop { dir: dir.clone() };
            assert!(dir.exists());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn mkosi_local_cleanup_swallows_missing_directory() {
        let parent = TempDir::new().unwrap();
        let dir = parent.path().join("never-existed");
        drop(RemoveDirOnDrop { dir });
        // No panic == pass.
    }
}
