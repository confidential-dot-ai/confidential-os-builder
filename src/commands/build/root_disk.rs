use std::path::{Path, PathBuf};
use std::process::Command;

use super::staging::{stage_build, RemoveDirOnDrop};
use super::{base_config_dir, forced_build_args, human_size, image_content_args};
use crate::{kernel_cache, tools, BuildArgs};

/// Build the profile composition as a directory tree with mkosi and pack it
/// into `output/<name>/rootfs.raw` with `confos rootfs`.
pub(super) fn build_root_disk(args: &BuildArgs) -> anyhow::Result<()> {
    tracing::info!("building root disk");
    let staged = stage_build(args)?;
    println!("\n=== Ensuring custom kernel ===");
    let kernel = kernel_cache::ensure_kernel(false, args.kernel_inputs.clone())?;
    stage_gpu_mountpoints(Path::new(MKOSI_LOCAL_EXTRA), &kernel.linux_version)?;

    println!("\n=== Building root tree with mkosi ===");
    let mkosi_dir = base_config_dir()?;
    let tree = mkosi_dir.join(ROOT_TREE);
    // INVARIANT: declared after `staged`, so the tree is removed under the build lock.
    let _remove_tree = RemoveDirOnDrop { dir: tree.clone() };
    let content = image_content_args(args, &staged.profiles)?;
    tools::run_mkosi(&root_tree_mkosi_args(&mkosi_dir, content))?;

    println!("\n=== Packing rootfs.raw ===");
    let staging = mkosi_dir.join(ROOT_DISK_STAGING);
    let disk = pack_root_disk(&tree, &staging, &staged.output)?;
    println!("Root disk: {} ({})", disk.display(), human_size(&disk)?);
    Ok(())
}

/// Create the empty dirs the boot initrd bind-mounts the GPU modules and firmware onto.
fn stage_gpu_mountpoints(extra: &Path, linux_version: &str) -> anyhow::Result<()> {
    let modules = Path::new("usr/lib/modules")
        .join(linux_version)
        .join("extra");
    for mountpoint in [modules.as_path(), Path::new("usr/lib/firmware/nvidia")] {
        fs_err::create_dir_all(extra.join(mountpoint))?;
    }
    Ok(())
}

/// mkosi arguments for the root tree, built as an unbootable directory.
fn root_tree_mkosi_args(mkosi_dir: &Path, content: Vec<String>) -> Vec<String> {
    let mut mkosi_args = forced_build_args(mkosi_dir);
    mkosi_args.extend([
        "--format=directory".to_string(),
        "--bootable=no".to_string(),
    ]);
    mkosi_args.extend(content);
    mkosi_args
}

/// Pack the root-owned `tree` as root in `staging`, so its ownership and modes reach the disk,
/// then move the disk into `output_dir`, owned by the invoking user (`tools::sudo_mv`).
fn pack_root_disk(tree: &Path, staging: &Path, output_dir: &Path) -> anyhow::Result<PathBuf> {
    require_base_state(tree)?;
    let _remove_staging = fresh_root_disk_staging(staging)?;
    let packed = staging.join("rootfs.raw");
    let confos = std::env::current_exe()?;
    let status = root_disk_pack_command(&confos, tree, &packed).status()?;
    anyhow::ensure!(status.success(), "confos rootfs failed ({status})");
    let disk = output_dir.join("rootfs.raw");
    tools::sudo_mv(&packed, &disk)?;
    Ok(disk)
}

/// Recreate `staging` empty, clearing the root-owned leftovers of a killed pack.
fn fresh_root_disk_staging(staging: &Path) -> anyhow::Result<RemoveDirOnDrop> {
    tools::force_remove_dir_all(staging)?;
    fs_err::create_dir(staging)?;
    Ok(RemoveDirOnDrop {
        dir: staging.to_path_buf(),
    })
}

/// `sudo <confos> rootfs <tree> <disk>`: the root-run packer.
fn root_disk_pack_command(confos: &Path, tree: &Path, disk: &Path) -> Command {
    let mut command = Command::new("sudo");
    command.arg(confos).arg("rootfs").arg(tree).arg(disk);
    command
}

/// The `--format=directory` tree in the mkosi config dir: mkosi's default output name.
const ROOT_TREE: &str = "mkosi.output/image";

/// The mkosi.local overlay's extra tree, which mkosi copies into the root tree.
const MKOSI_LOCAL_EXTRA: &str = "mkosi/base/mkosi.local/mkosi.extra";

/// The root disk's staging dir in the mkosi config dir, beside `ROOT_TREE`.
const ROOT_DISK_STAGING: &str = "mkosi.output/rootfs-staging";

/// The base profile's state.d file; the boot initrd powers off on a root without one.
const BASE_STATE: &str = "usr/lib/confai/state.d/00-base.conf";

/// INVARIANT: each path from `tree` down to the state file is checked with lstat top down,
/// so no symlink on the way is followed.
fn require_base_state(tree: &Path) -> anyhow::Result<()> {
    let state = tree.join(BASE_STATE);
    let lstat = |path: &Path| {
        fs_err::symlink_metadata(path)
            .map_err(|error| anyhow::anyhow!("checking {}: {error}", state.display()))
    };
    let mut dirs: Vec<&Path> = state
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(tree))
        .collect();
    dirs.reverse();
    for dir in dirs {
        let is_dir = lstat(dir)?.is_dir();
        anyhow::ensure!(is_dir, "{} is not a directory", dir.display());
    }
    let is_file = lstat(&state)?.is_file();
    anyhow::ensure!(is_file, "{} is not a regular file", state.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn stage_gpu_mountpoints_adds_two_empty_dirs_and_no_kernel() {
        let extra = TempDir::new().unwrap();
        stage_gpu_mountpoints(extra.path(), "6.18.62").unwrap();
        let names = |dir: &str| -> Vec<_> {
            let entries = fs_err::read_dir(extra.path().join(dir)).unwrap();
            entries.map(|entry| entry.unwrap().file_name()).collect()
        };
        assert_eq!(names("usr/lib/modules/6.18.62"), ["extra"]);
        assert!(names("usr/lib/modules/6.18.62/extra").is_empty());
        assert_eq!(names("usr/lib/firmware"), ["nvidia"]);
        assert!(names("usr/lib/firmware/nvidia").is_empty());
    }

    #[test]
    fn root_tree_mkosi_args_build_a_directory_with_no_initrd() {
        let content = vec!["--package=a".to_string(), "--profile=attest".to_string()];
        let args = root_tree_mkosi_args(Path::new("mkosi/base"), content);
        let expected = [
            "--directory",
            "mkosi/base",
            "--force",
            "--format=directory",
            "--bootable=no",
            "--package=a",
            "--profile=attest",
        ];
        assert_eq!(args, expected.map(String::from));
    }

    #[test]
    fn root_disk_pack_command_runs_confos_rootfs_under_sudo() {
        let (confos, tree, disk) = (
            Path::new("/bin/confos"),
            Path::new("/o/tree"),
            Path::new("/o/rootfs.raw"),
        );
        let command = root_disk_pack_command(confos, tree, disk);
        assert_eq!(command.get_program(), "sudo");
        let args: Vec<_> = command.get_args().collect();
        let expected = [
            confos.as_os_str(),
            "rootfs".as_ref(),
            tree.as_os_str(),
            disk.as_os_str(),
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn require_base_state_accepts_only_a_regular_file() {
        let tree = TempDir::new().unwrap();
        let missing = require_base_state(tree.path()).unwrap_err();
        assert!(missing.to_string().contains(BASE_STATE));

        let state = tree.path().join(BASE_STATE);
        fs_err::create_dir_all(&state).unwrap();
        let directory = require_base_state(tree.path()).unwrap_err();
        assert!(directory.to_string().contains(BASE_STATE));
        fs_err::remove_dir(&state).unwrap();

        fs_err::write(tree.path().join("elsewhere.conf"), "").unwrap();
        std::os::unix::fs::symlink("../../../../elsewhere.conf", &state).unwrap();
        let linked = require_base_state(tree.path()).unwrap_err();
        assert!(linked.to_string().contains(BASE_STATE));
        fs_err::remove_file(&state).unwrap();

        fs_err::write(&state, "").unwrap();
        require_base_state(tree.path()).unwrap();
    }

    /// A directory outside any tree that holds a valid base state file.
    fn host_with_base_state() -> TempDir {
        let host = TempDir::new().unwrap();
        let state = host.path().join(BASE_STATE);
        fs_err::create_dir_all(state.parent().unwrap()).unwrap();
        fs_err::write(&state, "").unwrap();
        host
    }

    #[test]
    fn require_base_state_refuses_a_symlinked_state_dir() {
        let (tree, host) = (TempDir::new().unwrap(), host_with_base_state());
        let state_dir = Path::new(BASE_STATE).parent().unwrap();
        fs_err::create_dir_all(tree.path().join(state_dir.parent().unwrap())).unwrap();
        std::os::unix::fs::symlink(host.path().join(state_dir), tree.path().join(state_dir))
            .unwrap();
        let error = require_base_state(tree.path()).unwrap_err();
        assert!(
            error.to_string().contains("state.d is not a directory"),
            "{error:#}"
        );
    }

    #[test]
    fn require_base_state_refuses_a_symlinked_usr() {
        let (tree, host) = (TempDir::new().unwrap(), host_with_base_state());
        std::os::unix::fs::symlink(host.path().join("usr"), tree.path().join("usr")).unwrap();
        let error = require_base_state(tree.path()).unwrap_err();
        assert!(
            error.to_string().contains("usr is not a directory"),
            "{error:#}"
        );
    }

    #[test]
    fn require_base_state_refuses_a_symlinked_usr_before_looking_through_it() {
        let (tree, host) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        std::os::unix::fs::symlink(host.path(), tree.path().join("usr")).unwrap();
        let error = require_base_state(tree.path()).unwrap_err();
        assert!(
            error.to_string().contains("usr is not a directory"),
            "{error:#}"
        );
    }

    #[test]
    fn require_base_state_refuses_a_symlinked_tree_root() {
        let (root, host) = (TempDir::new().unwrap(), host_with_base_state());
        let tree = root.path().join("image");
        std::os::unix::fs::symlink(host.path(), &tree).unwrap();
        let error = require_base_state(&tree).unwrap_err();
        assert!(
            error.to_string().contains("image is not a directory"),
            "{error:#}"
        );
    }

    #[test]
    fn pack_root_disk_refuses_a_tree_without_the_base_state() {
        let tree = TempDir::new().unwrap();
        // A missing staging parent makes any step after the check fail before sudo runs.
        let missing = tree.path().join("missing");
        let error = pack_root_disk(tree.path(), &missing.join("staging"), &missing).unwrap_err();
        assert!(error.to_string().contains(BASE_STATE), "{error:#}");
    }

    #[test]
    fn fresh_root_disk_staging_clears_a_killed_pack() {
        let root = TempDir::new().unwrap();
        let staging = root.path().join("rootfs-staging");
        fs_err::create_dir_all(staging.join(".tmpwork")).unwrap();
        let remove_staging = fresh_root_disk_staging(&staging).unwrap();
        assert_eq!(fs_err::read_dir(&staging).unwrap().count(), 0);
        drop(remove_staging);
        assert!(!staging.exists());
    }
}
