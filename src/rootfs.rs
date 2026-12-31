use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use tempfile::TempDir;

use crate::staged_output::{private_dir, OutputPath, StagedFile};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Prepared guest filesystem tree
    tree: PathBuf,
    /// New raw disk image outside the tree
    output: PathBuf,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let tree = fs_err::canonicalize(&args.tree)?;
    ensure!(tree.is_dir(), "{} is not a directory", tree.display());
    let disk = StagedDisk::new(&tree, &args.output)?;
    write_definitions(disk.inputs.path())?;
    let report = run_repart(repart_command(&tree, &disk))?;
    let partitions = serde_json::from_slice(&report).context("invalid systemd-repart report")?;
    write_root_hash(disk.file.image(), partitions).context("writing confai-root-hash")?;
    disk.publish()
}

/// INVARIANT: only the image lies beside the output; repart's own files stay in `inputs`.
struct StagedDisk {
    file: StagedFile,
    inputs: TempDir,
}

impl StagedDisk {
    fn new(tree: &Path, requested: &Path) -> Result<Self> {
        Self::new_with_temp_root(tree, requested, &std::env::temp_dir())
    }

    fn new_with_temp_root(tree: &Path, requested: &Path, temp_root: &Path) -> Result<Self> {
        let output = OutputPath::resolve(requested)?;
        ensure!(
            !output.dir().starts_with(tree),
            "output must be outside the tree"
        );
        ensure!(
            !fs_err::canonicalize(temp_root)?.starts_with(tree),
            "TMPDIR must not lie inside the tree"
        );
        let file = StagedFile::new(&output, "rootfs.raw", "root disk")?;
        let inputs = private_dir(temp_root, &output, "root disk")?;
        Ok(Self { file, inputs })
    }

    fn publish(self) -> Result<()> {
        self.file.publish()
    }
}

fn write_definitions(dir: &Path) -> Result<()> {
    fs_err::write(
        dir.join("10-root.conf"),
        include_str!("rootfs/10-root.conf"),
    )?;
    fs_err::write(
        dir.join("20-verity.conf"),
        include_str!("rootfs/20-verity.conf"),
    )?;
    fs_err::write(
        dir.join("30-hash.conf"),
        include_str!("rootfs/30-hash.conf"),
    )?;
    Ok(())
}

fn repart_command(tree: &Path, disk: &StagedDisk) -> Command {
    let (image, inputs) = (disk.file.image(), disk.inputs.path());
    let mut command = Command::new("systemd-repart");
    command
        .env("SOURCE_DATE_EPOCH", "0")
        .env("TMPDIR", inputs)
        .args(["--offline=yes", "--empty=create", "--dry-run=no"])
        .arg("--size=auto")
        .args(["--sector-size=512", "--architecture=x86-64", "--json=short"])
        .arg("--seed=d4f09d27-7e4e-4b1a-9c3a-deadbeef0001")
        .arg("--copy-source")
        .arg(tree)
        .arg("--definitions")
        .arg(inputs)
        .arg(image);
    command
}

fn run_repart(mut command: Command) -> Result<Vec<u8>> {
    let output = command.output().context("running systemd-repart")?;
    ensure!(
        output.status.success(),
        "systemd-repart failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

#[derive(Debug, Deserialize)]
struct Partition<'a> {
    partno: usize,
    label: &'a str,
    offset: u64,
    raw_size: u64,
    roothash: Option<&'a str>,
}

impl Partition<'_> {
    fn validate(&self, index: usize, label: &str) -> Result<()> {
        ensure!(
            self.partno == index && self.label == label,
            "expected {label} at p{}",
            index + 1
        );
        ensure!(
            self.raw_size > 0 && self.offset.is_multiple_of(512),
            "invalid {label} bounds"
        );
        Ok(())
    }

    fn end(&self) -> Result<u64> {
        self.offset
            .checked_add(self.raw_size)
            .context("partition end overflow")
    }
}

fn validate_layout(parts: &[Partition; 3], image_len: u64) -> Result<()> {
    const FIRST_USABLE: u64 = 34 * 512;
    const BACKUP_GPT: u64 = 33 * 512;
    let [data, verity, hash] = parts;
    data.validate(0, "confai-root-data")?;
    verity.validate(1, "confai-root-verity")?;
    hash.validate(2, "confai-root-hash")?;
    ensure!(
        data.offset >= FIRST_USABLE && data.end()? == verity.offset,
        "invalid data extent"
    );
    ensure!(verity.end()? == hash.offset, "invalid verity extent");
    ensure!(
        hash.raw_size == 4096 && hash.end()? <= image_len.saturating_sub(BACKUP_GPT),
        "invalid hash extent"
    );
    Ok(())
}

fn root_hash_block(data: &Partition, verity: &Partition) -> Result<[u8; 4096]> {
    let hash = data.roothash.context("missing data root hash")?;
    let expected = verity.roothash.context("missing verity root hash")?;
    ensure!(hash == expected, "inconsistent verity root hashes");
    encode_root_hash(hash)
}

fn encode_root_hash(hash: &str) -> Result<[u8; 4096]> {
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "expected lowercase SHA-256 root hash"
    );
    let mut block = [0; 4096];
    block[..64].copy_from_slice(hash.as_bytes());
    Ok(block)
}

fn write_root_hash(image: &Path, parts: [Partition; 3]) -> Result<()> {
    let disk = OpenOptions::new().write(true).open(image)?;
    validate_layout(&parts, disk.metadata()?.len())?;
    let [data, verity, hash] = parts;
    let block = root_hash_block(&data, &verity)?;
    disk.write_all_at(&block, hash.offset)?;
    disk.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_only_lowercase_sha256() -> Result<()> {
        let hash = "0123456789abcdef".repeat(4);
        let block = encode_root_hash(&hash)?;
        assert_eq!(&block[..64], hash.as_bytes());
        assert_eq!(&block[64..], &[0; 4032]);
        assert!(encode_root_hash(&hash.to_uppercase()).is_err());
        assert!(encode_root_hash(&hash[..63]).is_err());
        assert!(encode_root_hash(&format!("sha256:{hash}")).is_err());
        assert!(encode_root_hash(&hash.replace('a', "g")).is_err());
        Ok(())
    }

    fn layout() -> [Partition<'static>; 3] {
        let labels = ["confai-root-data", "confai-root-verity", "confai-root-hash"];
        std::array::from_fn(|i| Partition {
            partno: i,
            label: labels[i],
            offset: [20480, 24576, 28672][i],
            raw_size: 4096,
            roothash: None,
        })
    }

    #[test]
    fn rejects_wrong_partition_order() -> Result<()> {
        let len = 53248;
        validate_layout(&layout(), len)?;
        let mut parts = layout();
        parts.swap(0, 1);
        assert!(validate_layout(&parts, len).is_err());
        let mut parts = layout();
        parts[0].label = "confai-root-verity";
        assert!(validate_layout(&parts, len).is_err());
        let mut parts = layout();
        parts[0].partno = 1;
        assert!(validate_layout(&parts, len).is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_extents() {
        let len = 53248;
        let mut parts = layout();
        parts[2].raw_size = 3584;
        assert!(validate_layout(&parts, len).is_err());
        parts[2].raw_size = 8192;
        assert!(validate_layout(&parts, len).is_err());
        assert!(validate_layout(&parts, 57344).is_err());
        let mut parts = layout();
        parts[2].offset -= 512;
        assert!(validate_layout(&parts, len).is_err());
        let mut parts = layout();
        parts[1].raw_size = u64::MAX;
        assert!(validate_layout(&parts, len).is_err());
        assert!(validate_layout(&layout(), 32000).is_err());
        assert!(validate_layout(&layout(), 36864).is_err());
    }

    #[test]
    fn leaves_disk_untouched_on_missing_or_inconsistent_hash() -> Result<()> {
        let image = tempfile::NamedTempFile::new()?;
        let original = vec![0xa5; 53248];
        fs_err::write(image.path(), &original)?;
        assert!(write_root_hash(image.path(), layout()).is_err());
        let mut parts = layout();
        let first = "a".repeat(64);
        let second = "b".repeat(64);
        parts[0].roothash = Some(&first);
        assert!(write_root_hash(image.path(), parts).is_err());
        let mut parts = layout();
        parts[1].roothash = Some(&second);
        assert!(write_root_hash(image.path(), parts).is_err());
        let mut parts = layout();
        parts[0].roothash = Some(&first);
        parts[1].roothash = Some(&second);
        assert!(write_root_hash(image.path(), parts).is_err());
        assert!(fs_err::read(image.path())? == original);
        Ok(())
    }

    #[test]
    fn rejects_recursive_output_through_symlink() -> Result<()> {
        let work = tempfile::tempdir()?;
        let tree = work.path().join("tree");
        fs_err::create_dir(&tree)?;
        let alias = work.path().join("alias");
        std::os::unix::fs::symlink(&tree, &alias)?;
        assert!(StagedDisk::new(&tree.canonicalize()?, &alias.join("disk.raw")).is_err());
        Ok(())
    }

    #[test]
    fn checks_the_tree_before_an_existing_output() -> Result<()> {
        let tree = tempfile::tempdir()?;
        let output = tree.path().join("disk.raw");
        fs_err::write(&output, b"existing")?;
        let error = StagedDisk::new(&tree.path().canonicalize()?, &output)
            .err()
            .context("an output inside the tree must be refused")?;
        assert!(error.to_string().contains("outside the tree"), "{error}");
        Ok(())
    }

    fn repart_inputs_dir(command: &Command) -> Result<PathBuf> {
        let (_, tmpdir) = command
            .get_envs()
            .find(|(name, _)| *name == "TMPDIR")
            .context("TMPDIR")?;
        let mut args = command.get_args().skip_while(|arg| *arg != "--definitions");
        let definitions = args.nth(1).context("--definitions")?;
        ensure!(
            tmpdir == Some(definitions),
            "TMPDIR and --definitions differ"
        );
        Ok(PathBuf::from(definitions))
    }

    #[test]
    fn repart_reads_nothing_from_the_output_directory() -> Result<()> {
        let (tree, dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let disk = StagedDisk::new(tree.path(), &dir.path().join("disk.raw"))?;
        let command = repart_command(tree.path(), &disk);
        let inputs = repart_inputs_dir(&command)?;
        assert!(!fs_err::canonicalize(&inputs)?.starts_with(fs_err::canonicalize(dir.path())?));
        Ok(())
    }

    #[test]
    fn refuses_a_tmpdir_inside_the_tree() -> Result<()> {
        let (tree, dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let tree = fs_err::canonicalize(tree.path())?;
        let known = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
        fs_err::File::open(&tree)?.set_modified(known)?;
        let staged = StagedDisk::new_with_temp_root(&tree, &dir.path().join("disk.raw"), &tree);
        let error = staged
            .err()
            .context("a TMPDIR inside the tree must be refused")?;
        assert!(error.to_string().contains("inside the tree"), "{error}");
        assert_eq!(fs_err::metadata(&tree)?.modified()?, known);
        assert_eq!(fs_err::read_dir(&tree)?.count(), 0);
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn refuses_a_tmpdir_in_the_output_directory() -> Result<()> {
        let (tree, dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let staged =
            StagedDisk::new_with_temp_root(tree.path(), &dir.path().join("disk.raw"), dir.path());
        let error = staged
            .err()
            .context("a TMPDIR in the output directory must be refused")?;
        assert!(error.to_string().contains("output directory"), "{error}");
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn dropping_a_staged_disk_removes_both_staging_directories() -> Result<()> {
        let (tree, dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let disk = StagedDisk::new(tree.path(), &dir.path().join("disk.raw"))?;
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

    #[derive(Deserialize)]
    struct Disk {
        partitiontable: Table,
    }

    #[derive(Deserialize)]
    struct Table {
        label: String,
        sectorsize: usize,
        partitions: [Entry; 3],
    }

    #[derive(Deserialize)]
    struct Entry {
        name: String,
        attrs: Option<String>,
        start: usize,
        size: usize,
    }

    fn extract_partitions(image: &Path) -> Result<[Vec<u8>; 3]> {
        let output = Command::new("sfdisk").arg("--json").arg(image).output()?;
        ensure!(output.status.success(), "sfdisk failed");
        let disk: Disk = serde_json::from_slice(&output.stdout)?;
        let table = disk.partitiontable;
        assert_eq!(table.label, "gpt");
        assert_eq!(table.sectorsize, 512);
        assert_eq!(table.partitions[0].name, "confai-root-data");
        assert_eq!(table.partitions[0].attrs.as_deref(), Some("GUID:60"));
        assert_eq!(table.partitions[1].name, "confai-root-verity");
        assert_eq!(table.partitions[2].name, "confai-root-hash");
        let bytes = fs_err::read(image)?;
        Ok(table
            .partitions
            .map(|p| bytes[p.start * 512..(p.start + p.size) * 512].to_vec()))
    }

    fn verifies(data: &Path, tree: &Path, root_hash: &str) -> Result<bool> {
        let output = Command::new("veritysetup")
            .arg("verify")
            .arg(data)
            .arg(tree)
            .arg(root_hash)
            .output()?;
        Ok(output.status.success())
    }

    fn check_integrity(args: &Args) -> Result<()> {
        let work = tempfile::tempdir()?;
        let dir = work.path();
        let [mut data, mut tree, block] = extract_partitions(&args.output)?;
        let hash = std::str::from_utf8(&block[..64])?;
        assert!(block == encode_root_hash(hash)?);
        let p1 = dir.join("data");
        let p2 = dir.join("verity");
        fs_err::write(&p1, &data)?;
        fs_err::write(&p2, &tree)?;
        assert!(verifies(&p1, &p2, hash)?);
        check_contents(dir, &p1, &args.tree)?;
        data[0] ^= 1;
        fs_err::write(&p1, &data)?;
        assert!(!verifies(&p1, &p2, hash)?);
        data[0] ^= 1;
        fs_err::write(&p1, &data)?;
        tree[512] ^= 1;
        fs_err::write(&p2, &tree)?;
        assert!(!verifies(&p1, &p2, hash)?);
        Ok(())
    }

    fn check_contents(dir: &Path, data: &Path, source: &Path) -> Result<()> {
        let status = Command::new("fsck.erofs")
            .current_dir(dir)
            .arg("--extract=unpacked")
            .arg(data)
            .status()?;
        assert!(status.success());
        assert!(
            fs_err::read(dir.join("unpacked/payload"))? == fs_err::read(source.join("payload"))?
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires systemd-repart, erofs-utils, sfdisk and veritysetup"]
    fn builds_reproducible_verity_disks() -> Result<()> {
        let work = tempfile::tempdir()?;
        let dir = work.path();
        let mut args = Args {
            tree: dir.join("source"),
            output: dir.join("first.raw"),
        };
        fs_err::create_dir(&args.tree)?;
        fs_err::write(args.tree.join("payload"), vec![1; 16384])?;
        run(&args)?;
        check_integrity(&args)?;
        let first = fs_err::read(&args.output)?;
        args.output = dir.join("second.raw");
        run(&args)?;
        assert!(first == fs_err::read(&args.output)?);
        fs_err::write(args.tree.join("payload"), vec![2; 2 * 1024 * 1024])?;
        assert!(run(&args).is_err());
        assert!(first == fs_err::read(&args.output)?);
        args.output = dir.join("large.raw");
        run(&args)?;
        check_integrity(&args)?;
        assert!(fs_err::metadata(&args.output)?.len() > first.len() as u64);
        Ok(())
    }
}
