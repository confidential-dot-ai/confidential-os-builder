use std::ffi::OsString;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{ensure, Context, Result};

const DISK_SIZE: u64 = 512 * 1024 * 1024;
// INVARIANT: the measured GPT derives from this seed.
const BOOT_DISK_SEED: &str = "d4f09d27-7e4e-4b1a-9c3a-deadbeef0004";

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Prepared unified kernel image, packaged unchanged as EFI/Linux/uki.efi
    #[arg(long)]
    uki: PathBuf,
    /// systemd-boot EFI binary, packaged unchanged as EFI/BOOT/BOOTX64.EFI
    #[arg(long)]
    bootloader: PathBuf,
    /// New raw disk image
    output: PathBuf,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let disk = StagedDisk::new(&args.output)?;
    let inputs = disk.inputs.path();
    stage_esp_files(args, inputs)?;
    write_definition(inputs)?;
    install_mcopy_in_sorted_order(&inputs.join("bin"))?;
    ensure_sorted_mcopy_runs(&inputs.join("bin"))?;
    run_repart(repart_command(inputs, &disk.image)?)?;
    disk.publish()
}

/// The disk is staged beside the output; repart reads and runs only files under `inputs`.
struct StagedDisk {
    _disk_dir: tempfile::TempDir,
    inputs: tempfile::TempDir,
    image: PathBuf,
    output: PathBuf,
}

impl StagedDisk {
    fn new(requested: &Path) -> Result<Self> {
        Self::new_with_temp_root(requested, &std::env::temp_dir())
    }

    fn new_with_temp_root(requested: &Path, temp_root: &Path) -> Result<Self> {
        let parent = requested.parent().context("missing output directory")?;
        let dir = fs_err::canonicalize(Path::new(".").join(parent))?;
        let output = new_output_path(&dir, requested)?;
        let disk_dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&dir)
            .with_context(|| format!("staging boot disk in {}", dir.display()))?;
        let image = disk_dir.path().join("boot.raw");
        let inputs = private_inputs_dir(temp_root, &dir)?;
        Ok(Self {
            _disk_dir: disk_dir,
            inputs,
            image,
            output,
        })
    }

    fn publish(self) -> Result<()> {
        fs_err::hard_link(self.image, self.output)?;
        Ok(())
    }
}

fn private_inputs_dir(temp_root: &Path, output_dir: &Path) -> Result<tempfile::TempDir> {
    let root = fs_err::canonicalize(temp_root)?;
    ensure!(
        !root.starts_with(output_dir),
        "TMPDIR must not be the output directory or lie under it"
    );
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&root)
        .context("staging boot disk inputs in the system temp directory")
}

fn new_output_path(dir: &Path, requested: &Path) -> Result<PathBuf> {
    let name = requested.file_name().context("missing output filename")?;
    let path = requested.as_os_str().as_encoded_bytes();
    ensure!(path.ends_with(name.as_encoded_bytes()), "expected a file");
    let output = dir.join(name);
    match fs_err::symlink_metadata(&output) {
        Ok(_) => anyhow::bail!("{} already exists", output.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(output),
        Err(e) => Err(e.into()),
    }
}

fn stage_esp_files(args: &Args, work: &Path) -> Result<()> {
    stage_file(&args.bootloader, &work.join("bootloader.efi"))?;
    stage_file(&args.uki, &work.join("uki.efi"))?;
    Ok(())
}

fn stage_file(source: &Path, staged: &Path) -> Result<()> {
    fs_err::copy(source, staged)?;
    // INVARIANT: FAT records this mtime, so it is the epoch for every build.
    fs_err::File::open(staged)?.set_modified(SystemTime::UNIX_EPOCH)?;
    Ok(())
}

fn write_definition(work: &Path) -> Result<()> {
    fs_err::write(
        work.join("00-esp.conf"),
        include_str!("boot_disk/00-esp.conf"),
    )?;
    Ok(())
}

fn install_mcopy_in_sorted_order(bin: &Path) -> Result<()> {
    fs_err::create_dir(bin)?;
    let mcopy = bin.join("mcopy");
    fs_err::write(&mcopy, include_str!("../mkosi/base/repart-bin/mcopy"))?;
    fs_err::set_permissions(&mcopy, Permissions::from_mode(0o700))?;
    Ok(())
}

// INVARIANT: repart silently falls back to an unsorted mcopy if the wrapper cannot run.
fn ensure_sorted_mcopy_runs(bin: &Path) -> Result<()> {
    let output = Command::new(bin.join("mcopy"))
        .env_clear()
        .arg("--version")
        .output()
        .context("the system temp directory must allow executables; set TMPDIR to one that does")?;
    ensure!(
        output.status.success(),
        "the sorted mcopy wrapper failed ({}); is /usr/bin/mcopy installed?",
        output.status
    );
    Ok(())
}

fn repart_search_path(bin: &Path) -> Result<OsString> {
    let dirs = [bin, Path::new("/usr/bin"), Path::new("/usr/sbin")];
    std::env::join_paths(dirs).context("staging directory cannot be a PATH entry")
}

fn repart_command(inputs: &Path, image: &Path) -> Result<Command> {
    let mut command = Command::new("/usr/bin/systemd-repart");
    command
        .env_clear()
        .env("SOURCE_DATE_EPOCH", "0")
        .env("TMPDIR", inputs)
        .env("PATH", repart_search_path(&inputs.join("bin"))?)
        .args(["--offline=yes", "--empty=create", "--dry-run=no"])
        .arg(format!("--size={DISK_SIZE}"))
        .arg("--sector-size=512")
        .arg(format!("--seed={BOOT_DISK_SEED}"))
        .arg("--copy-source")
        .arg(inputs)
        .arg("--definitions")
        .arg(inputs)
        .arg(image);
    Ok(command)
}

fn run_repart(mut command: Command) -> Result<()> {
    let output = command.output().context("running systemd-repart")?;
    ensure!(
        output.status.success(),
        "systemd-repart failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_occupied_destinations_before_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("boot.raw");
        assert!(StagedDisk::new(&dir.path().join("boot.raw/")).is_err());
        fs_err::write(&output, b"existing")?;
        assert!(StagedDisk::new(&output).is_err());
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink("missing", &dangling)?;
        assert!(StagedDisk::new(&dangling).is_err());
        assert_eq!(fs_err::read(&output)?, b"existing");
        Ok(())
    }

    #[test]
    fn preserves_output_created_after_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("boot.raw");
        let disk = StagedDisk::new(&output)?;
        fs_err::write(&disk.image, b"disk")?;
        fs_err::write(&output, b"existing")?;
        assert!(disk.publish().is_err());
        assert_eq!(fs_err::read(&output)?, b"existing");
        Ok(())
    }

    #[test]
    fn repart_runs_nothing_from_the_output_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let disk = StagedDisk::new(&dir.path().join("boot.raw"))?;
        let command = repart_command(disk.inputs.path(), &disk.image)?;
        let (_, path) = command
            .get_envs()
            .find(|(name, _)| *name == "PATH")
            .unwrap();
        let output_dir = fs_err::canonicalize(dir.path())?;
        for entry in std::env::split_paths(path.unwrap()) {
            assert!(!fs_err::canonicalize(&entry)
                .unwrap_or(entry)
                .starts_with(&output_dir));
        }
        Ok(())
    }

    #[test]
    fn refuses_inputs_under_the_output_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let error = StagedDisk::new_with_temp_root(&dir.path().join("boot.raw"), dir.path());
        assert!(error.is_err_and(|e| e.to_string().contains("TMPDIR")));
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn refuses_a_tmpdir_symlink_that_resolves_into_the_output_directory() -> Result<()> {
        let (dir, elsewhere) = (tempfile::tempdir()?, tempfile::tempdir()?);
        fs_err::create_dir(dir.path().join("sub"))?;
        let link = elsewhere.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("sub"), &link)?;
        let staged = StagedDisk::new_with_temp_root(&dir.path().join("boot.raw"), &link);
        assert!(staged.is_err_and(|e| e.to_string().contains("TMPDIR")));
        assert_eq!(fs_err::read_dir(dir.path().join("sub"))?.count(), 0);
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn stages_inputs_at_the_real_path_of_a_symlinked_tmpdir() -> Result<()> {
        let (dir, private) = (tempfile::tempdir()?, tempfile::tempdir()?);
        std::os::unix::fs::symlink(private.path(), dir.path().join("link"))?;
        let disk =
            StagedDisk::new_with_temp_root(&dir.path().join("boot.raw"), &dir.path().join("link"))?;
        let output_dir = fs_err::canonicalize(dir.path())?;
        assert!(!disk.inputs.path().starts_with(&output_dir));
        assert!(disk
            .inputs
            .path()
            .starts_with(fs_err::canonicalize(private.path())?));
        Ok(())
    }

    #[test]
    fn refuses_a_wrapper_that_cannot_run() -> Result<()> {
        let bin = tempfile::tempdir()?;
        install_mcopy_in_sorted_order(&bin.path().join("bin"))?;
        let mcopy = bin.path().join("bin/mcopy");
        fs_err::set_permissions(&mcopy, Permissions::from_mode(0o600))?;
        let error = ensure_sorted_mcopy_runs(&bin.path().join("bin")).unwrap_err();
        assert!(format!("{error:#}").contains("TMPDIR"));
        Ok(())
    }

    #[test]
    fn dropping_a_staged_disk_removes_both_staging_directories() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let disk = StagedDisk::new(&dir.path().join("boot.raw"))?;
        let inputs = disk.inputs.path().to_path_buf();
        drop(disk);
        assert!(!inputs.exists());
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 0);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod integration {
    use super::*;
    use serde::Deserialize;

    const FAT_TIME_RESOLUTION: std::time::Duration = std::time::Duration::from_secs(2);
    const ESP_TYPE: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    const SEEDED_DISK_GUID: &str = "08F2F8BA-AE55-444B-84ED-CF04EBF966C2";
    const SEEDED_ESP_UUID: &str = "2E00BD28-946F-4D6D-912B-11F85F756D15";

    #[derive(Deserialize)]
    struct Disk {
        partitiontable: Table,
    }

    #[derive(Deserialize)]
    struct Table {
        label: String,
        id: String,
        sectorsize: u64,
        partitions: Vec<Entry>,
    }

    #[derive(Deserialize)]
    struct Entry {
        start: u64,
        uuid: String,
        #[serde(rename = "type")]
        kind: String,
    }

    fn seeded_esp_byte_offset(image: &Path) -> Result<u64> {
        let output = Command::new("sfdisk").arg("--json").arg(image).output()?;
        ensure!(output.status.success(), "sfdisk failed");
        let table = serde_json::from_slice::<Disk>(&output.stdout)?.partitiontable;
        assert_eq!(table.label, "gpt");
        assert_eq!(table.id, SEEDED_DISK_GUID);
        assert_eq!(table.partitions.len(), 1);
        assert_eq!(table.partitions[0].kind, ESP_TYPE);
        assert_eq!(table.partitions[0].uuid, SEEDED_ESP_UUID);
        Ok(table.partitions[0].start * table.sectorsize)
    }

    fn mtools(tool: &str, image_at_offset: &str, args: &[&str]) -> Result<Vec<u8>> {
        let output = Command::new(tool)
            .arg("-i")
            .arg(image_at_offset)
            .args(args)
            .output()?;
        ensure!(output.status.success(), "{tool} failed");
        Ok(output.stdout)
    }

    fn check_esp_contents(args: &Args) -> Result<()> {
        let offset = seeded_esp_byte_offset(&args.output)?;
        let esp = format!("{}@@{offset}", args.output.display());
        let recursive_listing = mtools("mdir", &esp, &["-/", "-b", "-a", "::"])?;
        assert_eq!(
            String::from_utf8(recursive_listing)?
                .lines()
                .collect::<Vec<_>>(),
            [
                "::/EFI/",
                "::/EFI/BOOT/",
                "::/EFI/Linux/",
                "::/EFI/BOOT/BOOTX64.EFI",
                "::/EFI/Linux/uki.efi",
            ]
        );
        let bootloader = mtools("mcopy", &esp, &["::/EFI/BOOT/BOOTX64.EFI", "-"])?;
        assert!(bootloader == fs_err::read(&args.bootloader)?);
        assert!(mtools("mcopy", &esp, &["::/EFI/Linux/uki.efi", "-"])? == fs_err::read(&args.uki)?);
        Ok(())
    }

    fn identical_files(first: &Path, second: &Path) -> Result<bool> {
        Ok(Command::new("cmp")
            .arg("-s")
            .arg(first)
            .arg(second)
            .status()?
            .success())
    }

    fn synthetic_inputs(dir: &Path) -> Result<Args> {
        let args = Args {
            uki: dir.join("uki.efi"),
            bootloader: dir.join("systemd-bootx64.efi"),
            output: dir.join("first.raw"),
        };
        fs_err::write(
            &args.uki,
            (0..3_000_000).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
        )?;
        fs_err::write(&args.bootloader, vec![0x5a; 100_000])?;
        fs_err::set_permissions(&args.bootloader, Permissions::from_mode(0o444))?;
        Ok(args)
    }

    #[test]
    #[ignore = "requires systemd-repart, mkfs.vfat, mtools, sfdisk and cmp"]
    fn builds_reproducible_fixed_size_esp() -> Result<()> {
        let work = tempfile::tempdir()?;
        let mut args = synthetic_inputs(work.path())?;
        run(&args)?;
        assert_eq!(fs_err::metadata(&args.output)?.len(), DISK_SIZE);
        check_esp_contents(&args)?;
        let first = args.output.clone();
        let unrelated_mtime =
            SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs_err::File::open(&args.uki)?.set_modified(unrelated_mtime)?;
        std::thread::sleep(FAT_TIME_RESOLUTION);
        args.output = work.path().join("second.raw");
        run(&args)?;
        assert!(identical_files(&first, &args.output)?);
        Ok(())
    }

    fn assert_fails_without_output(args: &Args, dir: &Path) -> Result<()> {
        let before = fs_err::read_dir(dir)?.count();
        assert!(run(args).is_err());
        assert!(!args.output.try_exists()?);
        assert_eq!(fs_err::read_dir(dir)?.count(), before);
        Ok(())
    }

    #[test]
    #[ignore = "requires systemd-repart, mkfs.vfat, mtools, sfdisk and cmp"]
    fn rejects_unusable_inputs_without_output() -> Result<()> {
        let work = tempfile::tempdir()?;
        let mut args = synthetic_inputs(work.path())?;
        args.output = work.path().join("boot.raw");
        let larger_than_disk = work.path().join("large.efi");
        fs_err::File::create(&larger_than_disk)?.set_len(DISK_SIZE + 8 * 1024 * 1024)?;
        let valid_uki = std::mem::replace(&mut args.uki, larger_than_disk);
        assert_fails_without_output(&args, work.path())?;
        args.uki = work.path().join("missing.efi");
        assert_fails_without_output(&args, work.path())?;
        args.uki = valid_uki;
        args.bootloader = work.path().join("missing-bootloader.efi");
        assert_fails_without_output(&args, work.path())?;
        Ok(())
    }
}
