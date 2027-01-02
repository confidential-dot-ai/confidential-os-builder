use std::path::{Path, PathBuf};

use super::{
    copy_tree, lock_checkout, stage_profile_dirs, sweep_stale_staged_profiles, write_sync_inputs,
    BUILD_LOCK, MKOSI_LOCAL, MKOSI_LOCAL_MARKER,
};
use crate::{kernel_cache, tools, BuildArgs, KernelInputs};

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
