use std::fs::Permissions;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{ensure, Context, Result};

const MEASURED_ROOT: &str = "roothash=measured";
// x86 COMMAND_LINE_SIZE minus the NUL.
const KERNEL_COMMAND_LINE_MAX: usize = 2047;
const TOO_LONG: &str = "leaves no room for roothash=measured";

#[derive(clap::Args)]
pub(crate) struct Args {
    /// `confos kernel` output directory holding vmlinuz and manifest.json
    #[arg(long)]
    kernel_dir: PathBuf,
    /// Prepared initrd, packaged unchanged as the .initrd section
    #[arg(long)]
    initrd: PathBuf,
    /// systemd-stub EFI binary (linuxx64.efi.stub)
    #[arg(long)]
    stub: PathBuf,
    /// File with the base kernel command line; `roothash=measured` is appended
    #[arg(long)]
    cmdline_file: PathBuf,
    /// New unified kernel image
    output: PathBuf,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let cmdline = measured_root_cmdline(&read_base_cmdline(&args.cmdline_file)?)?;
    let uki = StagedUki::new(&args.output)?;
    let work = uki.work.path();
    fs_err::copy(args.kernel_dir.join("vmlinuz"), work.join("vmlinuz"))?;
    let kernel_version = kernel_version_if_modules_off(&args.kernel_dir, &work.join("vmlinuz"))?;
    fs_err::copy(&args.initrd, work.join("initrd"))?;
    fs_err::copy(&args.stub, work.join("stub.efi"))?;
    fs_err::write(work.join("cmdline"), cmdline)?;
    fs_err::write(work.join("os-release"), include_str!("boot_uki/os-release"))?;
    run_ukify(ukify_command(work, &kernel_version))?;
    uki.publish()
}

/// Reads at most one byte more than the longest base line plus its newline.
fn read_base_cmdline(path: &Path) -> Result<String> {
    let limit = KERNEL_COMMAND_LINE_MAX - MEASURED_ROOT.len() + 1;
    let mut bytes = Vec::new();
    fs_err::File::open(path)?
        .take(limit as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() < limit, "the base command line {TOO_LONG}");
    String::from_utf8(bytes).context("the base command line must be one line of printable ASCII")
}

fn measured_root_cmdline(file: &str) -> Result<String> {
    let base = file.strip_suffix('\n').unwrap_or(file);
    let cmdline = format!("{base} {MEASURED_ROOT}");
    ensure!(
        cmdline.len() <= KERNEL_COMMAND_LINE_MAX,
        "the base command line {TOO_LONG}"
    );
    #[rustfmt::skip]
    let rules = [
        (base.bytes().all(|b| b == b' ' || b.is_ascii_graphic()), "must be one line of printable ASCII"),
        (!base.contains("roothash="), "must not set roothash="),
        (base.matches('"').count().is_multiple_of(2), "has an unclosed quote"),
        (!kernel_words(base).iter().any(|word| word == "--"), "must not end kernel parameters with --"),
        (!base.trim().is_empty(), "is empty"),
    ];
    if let Some((_, problem)) = rules.iter().find(|(holds, _)| !holds) {
        anyhow::bail!("the base command line {problem}");
    }
    // INVARIANT: the command line ends in NUL.
    Ok(cmdline + "\0")
}

/// Words as the kernel splits them: spaces inside double quotes do not split; every quote is dropped.
fn kernel_words(cmdline: &str) -> Vec<String> {
    let (mut words, mut quoted) = (vec![String::new()], false);
    for c in cmdline.chars() {
        match (c, quoted) {
            ('"', _) => quoted = !quoted,
            (' ', false) => words.push(String::new()),
            _ => words.last_mut().expect("starts with one word").push(c),
        }
    }
    words
}

fn kernel_version_if_modules_off(kernel_dir: &Path, staged_vmlinuz: &Path) -> Result<String> {
    let manifest = confos::kernel::manifest::read(&kernel_dir.join("manifest.json"))?;
    let fragment = &manifest.inputs.kernel_extra_config_sha256;
    ensure!(
        fragment.is_empty(),
        "kernel has a config fragment, which can enable modules"
    );
    let digest = confos::manifest::sha256_file(staged_vmlinuz)?;
    let expected = &manifest.outputs.vmlinuz_sha256;
    ensure!(digest == *expected, "vmlinuz does not match its manifest");
    Ok(manifest.linux_version)
}

/// Runs ukify on the staged files with `--config=/dev/null` and a cleared environment.
fn ukify_command(work: &Path, kernel_version: &str) -> Command {
    let mut command = Command::new("/usr/bin/ukify");
    command.env_clear().current_dir(work);
    command.env("PATH", "/usr/bin:/usr/sbin");
    command.env("PYTHONNOUSERSITE", "1");
    command.env("SOURCE_DATE_EPOCH", "0").env("TMPDIR", work);
    command.args(["build", "--config=/dev/null"]);
    command.args(["--efi-arch=x64", "--stub=stub.efi"]);
    command.args(["--linux=vmlinuz", "--initrd=initrd", "--cmdline=@cmdline"]);
    command.args(["--os-release=@os-release", "--output=uki.efi"]);
    command.arg(format!("--uname={kernel_version}"));
    command
}

fn run_ukify(mut command: Command) -> Result<()> {
    let output = command.output().context("running ukify")?;
    ensure!(
        output.status.success(),
        "ukify failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

struct StagedUki {
    work: tempfile::TempDir,
    image: PathBuf,
    output: PathBuf,
}

impl StagedUki {
    fn new(requested: &Path) -> Result<Self> {
        let parent = requested.parent().context("missing output directory")?;
        let dir = fs_err::canonicalize(Path::new(".").join(parent))?;
        let output = new_output_path(&dir, requested)?;
        let work = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&dir)
            .with_context(|| format!("staging UKI in {}", dir.display()))?;
        let image = work.path().join("uki.efi");
        Ok(Self {
            work,
            image,
            output,
        })
    }

    fn publish(self) -> Result<()> {
        fs_err::hard_link(self.image, self.output)?;
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_measured_root_to_one_base_line() -> Result<()> {
        let expected = "quiet page_alloc.shuffle=1 roothash=measured\0";
        for base in ["quiet page_alloc.shuffle=1\n", "quiet page_alloc.shuffle=1"] {
            assert_eq!(measured_root_cmdline(base)?, expected);
        }
        for accepted in ["a=\"b c\"", "foo=\"before -- after\""] {
            assert!(measured_root_cmdline(accepted).is_ok(), "{accepted:?}");
        }
        let longest = "a".repeat(KERNEL_COMMAND_LINE_MAX - MEASURED_ROOT.len() - 1);
        let full = measured_root_cmdline(&longest)?;
        assert_eq!(full.len(), KERNEL_COMMAND_LINE_MAX + 1);
        assert!(measured_root_cmdline(&(longest + "a")).is_err());
        #[rustfmt::skip]
        let rejected = ["", "\n", "a roothash=abc", "roothash=measured", "quiet \"roothash=abc\"",
            "a \"b", "a\nb", "a\0b", "a\n\n", "a\r\n", "a\tb", "quiet --", "a -- b", "quiet \"--\""];
        for base in rejected {
            assert!(measured_root_cmdline(base).is_err(), "{base:?}");
        }
        Ok(())
    }

    #[test]
    fn checks_length_before_any_other_rule() {
        let base = "-- ".repeat(KERNEL_COMMAND_LINE_MAX);
        let error = measured_root_cmdline(&base).unwrap_err().to_string();
        assert!(error.contains(TOO_LONG), "{error}");
    }

    #[test]
    fn reads_a_bounded_prefix_of_the_command_line_file() -> Result<()> {
        let error = read_base_cmdline(Path::new("/dev/zero"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(TOO_LONG), "{error}");
        let longest = tempfile::NamedTempFile::new()?;
        let base = "a".repeat(KERNEL_COMMAND_LINE_MAX - MEASURED_ROOT.len() - 1);
        fs_err::write(longest.path(), format!("{base}\n"))?;
        assert_eq!(read_base_cmdline(longest.path())?, format!("{base}\n"));
        Ok(())
    }

    fn kernel_dir(config_fragment_sha256: &str) -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs_err::write(dir.path().join("vmlinuz"), b"kernel")?;
        let digest = confos::manifest::sha256_file(&dir.path().join("vmlinuz"))?;
        let manifest = serde_json::json!({"version": 1, "linux_version": "6.18.0",
            "built_at": "", "outputs": {"vmlinuz_sha256": digest}, "inputs": {"linux_version": "",
            "tarball_sha256": "", "required_config_sha256": "", "hardening_config_sha256": "",
            "kernel_extra_config_sha256": config_fragment_sha256, "snapshot_config_sha256": "",
            "tools_tree_digest": ""}});
        fs_err::write(dir.path().join("manifest.json"), manifest.to_string())?;
        Ok(dir)
    }

    #[test]
    fn accepts_only_a_fragment_free_kernel_matching_its_manifest() -> Result<()> {
        let base = kernel_dir("")?;
        let vmlinuz = base.path().join("vmlinuz");
        let version = kernel_version_if_modules_off(base.path(), &vmlinuz)?;
        assert_eq!(version, "6.18.0");
        let fragment = kernel_dir(&"a".repeat(64))?;
        let fragment_vmlinuz = fragment.path().join("vmlinuz");
        assert!(kernel_version_if_modules_off(fragment.path(), &fragment_vmlinuz).is_err());
        let other = tempfile::NamedTempFile::new()?;
        fs_err::write(other.path(), b"other kernel")?;
        assert!(kernel_version_if_modules_off(base.path(), other.path()).is_err());
        Ok(())
    }

    fn inputs(kernel: &Path, dir: &Path, output: &Path) -> Result<Args> {
        fs_err::write(dir.join("cmdline"), "quiet\n")?;
        fs_err::write(dir.join("initrd"), b"initrd")?;
        fs_err::write(dir.join("stub"), b"stub")?;
        Ok(Args {
            kernel_dir: kernel.to_path_buf(),
            initrd: dir.join("initrd"),
            stub: dir.join("stub"),
            cmdline_file: dir.join("cmdline"),
            output: output.join("uki.efi"),
        })
    }

    #[test]
    fn missing_inputs_fail_before_ukify_and_leave_no_output() -> Result<()> {
        let (input_dir, output_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        for missing in ["vmlinuz", "manifest.json", "initrd", "stub", "cmdline"] {
            let kernel = kernel_dir("")?;
            let args = inputs(kernel.path(), input_dir.path(), output_dir.path())?;
            let in_kernel_dir = kernel.path().join(missing).exists();
            let owner = [input_dir.path(), kernel.path()][usize::from(in_kernel_dir)];
            fs_err::remove_file(owner.join(missing))?;
            assert!(run(&args).is_err(), "{missing}");
            assert_eq!(fs_err::read_dir(output_dir.path())?.count(), 0, "{missing}");
        }
        Ok(())
    }

    #[test]
    fn refuses_an_existing_output_before_staging() -> Result<()> {
        let (kernel, dir) = (kernel_dir("")?, tempfile::tempdir()?);
        let args = inputs(kernel.path(), dir.path(), dir.path())?;
        fs_err::write(&args.output, b"existing")?;
        let error = run(&args).unwrap_err().to_string();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(fs_err::read(&args.output)?, b"existing");
        Ok(())
    }

    #[test]
    fn publish_fails_on_an_output_created_after_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("uki.efi");
        let uki = StagedUki::new(&output)?;
        fs_err::write(&uki.image, b"uki")?;
        fs_err::write(&output, b"existing")?;
        assert!(uki.publish().is_err());
        assert_eq!(fs_err::read(&output)?, b"existing");
        Ok(())
    }

    #[test]
    fn ukify_command_disables_host_config_and_sets_its_environment() {
        let work = Path::new("/staging");
        let command = ukify_command(work, "6.18.0");
        assert!(command.get_args().any(|arg| arg == "--config=/dev/null"));
        assert_eq!(command.get_current_dir(), Some(work));
        let mut names: Vec<_> = command.get_envs().map(|(name, _)| name).collect();
        names.sort();
        let expected = ["PATH", "PYTHONNOUSERSITE", "SOURCE_DATE_EPOCH", "TMPDIR"];
        assert_eq!(names, expected);
    }
}
