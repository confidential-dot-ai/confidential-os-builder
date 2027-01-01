use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{ensure, Context, Result};
use confos::kernel::manifest::KernelManifest;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::staged_output::{OutputPath, StagedFile};

const MEASURED_ROOT: &str = "roothash=measured";
// x86 COMMAND_LINE_SIZE minus the NUL.
const KERNEL_COMMAND_LINE_MAX: usize = 2047;
const TOO_LONG: &str = "leaves no room for roothash=measured";
/// Its private key is a shared CI secret, so a boot-worker kernel must not trust it.
const DEFAULT_MODULE_SIGNING_CERT: &[u8] = include_bytes!("../kernel/module-signing.crt");
const PEM_CERTIFICATE_END: &str = "-----END CERTIFICATE-----\n";

#[derive(clap::ValueEnum, Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Image {
    BootTa,
    BootWorker,
}

impl Image {
    fn os_release(self) -> &'static str {
        match self {
            Image::BootTa => include_str!("boot_uki/boot-ta.os-release"),
            Image::BootWorker => include_str!("boot_uki/boot-worker.os-release"),
        }
    }
}

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Boot image to build; boot-worker also needs --gpu-overlay and --module-signing-cert
    #[arg(long, value_enum, default_value = "boot-ta")]
    image: Image,
    /// `confos kernel` output directory holding vmlinuz and manifest.json
    #[arg(long)]
    kernel_dir: PathBuf,
    /// Prepared base initrd, packaged unchanged first in the .initrd section
    #[arg(long)]
    initrd: PathBuf,
    /// systemd-stub EFI binary (linuxx64.efi.stub)
    #[arg(long)]
    stub: PathBuf,
    /// File with the base kernel command line; `roothash=measured` is appended
    #[arg(long)]
    cmdline_file: PathBuf,
    /// boot-worker only: `confos boot-gpu-overlay` archive, appended to the .initrd section
    #[arg(long)]
    gpu_overlay: Option<PathBuf>,
    /// boot-worker only: the kernel's --module-signing-cert
    #[arg(long)]
    module_signing_cert: Option<PathBuf>,
    /// New unified kernel image
    output: PathBuf,
}

/// The image to build, with the inputs only boot-worker takes.
enum Build<'a> {
    BootTa,
    BootWorker {
        gpu_overlay: &'a Path,
        module_signing_cert: &'a Path,
    },
}

impl<'a> Build<'a> {
    fn from_args(args: &'a Args) -> Result<Self> {
        match (args.image, &args.gpu_overlay, &args.module_signing_cert) {
            (Image::BootTa, None, None) => Ok(Build::BootTa),
            (Image::BootWorker, Some(gpu_overlay), Some(module_signing_cert)) => {
                Ok(Build::BootWorker {
                    gpu_overlay,
                    module_signing_cert,
                })
            }
            (Image::BootTa, ..) => {
                anyhow::bail!("boot-ta takes neither --gpu-overlay nor --module-signing-cert")
            }
            (Image::BootWorker, ..) => {
                anyhow::bail!("boot-worker needs --gpu-overlay and --module-signing-cert")
            }
        }
    }

    /// boot-ta: modules stay disabled. boot-worker: the kernel was built with the given certificate.
    fn ensure_kernel_fits(&self, kernel: &KernelManifest) -> Result<()> {
        match self {
            Build::BootTa => ensure_modules_off(kernel),
            Build::BootWorker {
                module_signing_cert,
                ..
            } => ensure_worker_signing_cert(module_signing_cert, kernel),
        }
    }

    /// boot-worker: ukify appends the overlay to .initrd after the base initrd.
    fn stage_gpu_overlay(&self, work: &Path, ukify: &mut Command) -> Result<()> {
        if let Build::BootWorker { gpu_overlay, .. } = self {
            fs_err::copy(gpu_overlay, work.join("gpu-overlay"))?;
            ukify.arg("--initrd=gpu-overlay");
        }
        Ok(())
    }
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let cmdline = measured_root_cmdline(&read_base_cmdline(&args.cmdline_file)?)?;
    let build = Build::from_args(args)?;
    let uki = staged_uki(&args.output)?;
    let work = uki.work();
    fs_err::copy(args.kernel_dir.join("vmlinuz"), work.join("vmlinuz"))?;
    let kernel = manifest_matching_vmlinuz(&args.kernel_dir, &work.join("vmlinuz"))?;
    build.ensure_kernel_fits(&kernel)?;
    fs_err::copy(&args.initrd, work.join("initrd"))?;
    fs_err::copy(&args.stub, work.join("stub.efi"))?;
    fs_err::write(work.join("cmdline"), cmdline)?;
    fs_err::write(work.join("os-release"), args.image.os_release())?;
    let mut command = ukify_command(work, &kernel.linux_version);
    build.stage_gpu_overlay(work, &mut command)?;
    run_ukify(command)?;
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

fn manifest_matching_vmlinuz(kernel_dir: &Path, staged_vmlinuz: &Path) -> Result<KernelManifest> {
    let manifest = confos::kernel::manifest::read(&kernel_dir.join("manifest.json"))?;
    let digest = confos::manifest::sha256_file(staged_vmlinuz)?;
    let expected = &manifest.outputs.vmlinuz_sha256;
    ensure!(digest == *expected, "vmlinuz does not match its manifest");
    Ok(manifest)
}

fn ensure_modules_off(kernel: &KernelManifest) -> Result<()> {
    ensure!(
        kernel.inputs.kernel_extra_config_sha256.is_empty(),
        "kernel has a config fragment, which can enable modules"
    );
    Ok(())
}

fn ensure_worker_signing_cert(cert: &Path, kernel: &KernelManifest) -> Result<()> {
    let pem = fs_err::read(cert)?;
    ensure!(
        hex::encode(Sha256::digest(&pem)) == kernel.inputs.module_signing_cert_sha256,
        "{cert:?} is not the module signing certificate the kernel manifest records"
    );
    ensure_no_default_key(&pem, DEFAULT_MODULE_SIGNING_CERT).with_context(|| format!("{cert:?}"))
}

/// Refuses a PEM file with no certificate, or one whose certificate carries a default key.
fn ensure_no_default_key(pem: &[u8], default_pem: &[u8]) -> Result<()> {
    let keys = certificate_public_keys(pem)?;
    ensure!(!keys.is_empty(), "holds no certificate");
    let default = certificate_public_keys(default_pem)?;
    ensure!(
        !keys.iter().any(|key| default.contains(key)),
        "holds a certificate for the committed default module signing key"
    );
    Ok(())
}

/// The public key of every certificate in a PEM file, as OpenSSL, which builds the kernel keyring, reads them.
fn certificate_public_keys(pem: &[u8]) -> Result<Vec<String>> {
    let listing = openssl(&["storeutl", "-certs", "/dev/stdin"], pem)?;
    pem_certificates(&listing)
        .into_iter()
        .map(|cert| openssl(&["x509", "-noout", "-pubkey"], cert.as_bytes()))
        .collect()
}

fn pem_certificates(listing: &str) -> Vec<&str> {
    let blocks = listing.split_inclusive(PEM_CERTIFICATE_END);
    let starts = blocks.filter_map(|block| {
        block
            .find("-----BEGIN CERTIFICATE-----")
            .map(|at| &block[at..])
    });
    starts.collect()
}

/// Runs `/usr/bin/openssl` with a cleared environment and `input` on stdin; returns its stdout.
fn openssl(args: &[&str], input: &[u8]) -> Result<String> {
    let mut command = Command::new("/usr/bin/openssl");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/usr/sbin")
        .args(args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().context("running openssl")?;
    let mut stdin = child.stdin.take().context("openssl stdin")?;
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (child.wait_with_output(), writer.join())
    });
    let output = output?;
    ensure!(
        output.status.success(),
        "openssl {} could not read the input",
        args[0]
    );
    written.map_err(|_| anyhow::anyhow!("writing to openssl panicked"))??;
    Ok(String::from_utf8(output.stdout)?)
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

fn staged_uki(requested: &Path) -> Result<StagedFile> {
    StagedFile::new(&OutputPath::resolve(requested)?, "uki.efi", "UKI")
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

    /// A throwaway self-signed certificate at `dir/<name>.crt` for `dir/<key>.key`, made if absent.
    pub(super) fn certificate_for(dir: &Path, name: &str, key: &str) -> Result<PathBuf> {
        let (cert, key) = (
            dir.join(format!("{name}.crt")),
            dir.join(format!("{key}.key")),
        );
        let mut openssl = Command::new("openssl");
        openssl.args([
            "req",
            "-x509",
            "-nodes",
            "-days",
            "1",
            "-subj",
            &format!("/CN={name}"),
        ]);
        if key.exists() {
            openssl.arg("-key").arg(&key);
        } else {
            openssl.args([
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-keyout",
            ]);
            openssl.arg(&key);
        }
        let status = openssl
            .arg("-out")
            .arg(&cert)
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "openssl req failed");
        Ok(cert)
    }

    pub(super) fn certificate(dir: &Path, name: &str) -> Result<PathBuf> {
        certificate_for(dir, name, name)
    }

    /// A `confos kernel` output directory whose manifest records its `worker.crt`.
    pub(super) fn kernel_dir(config_fragment_sha256: &str) -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs_err::write(dir.path().join("vmlinuz"), b"kernel")?;
        let digest = confos::manifest::sha256_file(&dir.path().join("vmlinuz"))?;
        let cert = confos::manifest::sha256_file(&certificate(dir.path(), "worker")?)?;
        let manifest = serde_json::json!({"version": 1, "linux_version": "6.18.0",
            "built_at": "", "outputs": {"vmlinuz_sha256": digest}, "inputs": {"linux_version": "",
            "tarball_sha256": "", "required_config_sha256": "", "hardening_config_sha256": "",
            "kernel_extra_config_sha256": config_fragment_sha256, "snapshot_config_sha256": "",
            "tools_tree_digest": "", "module_signing_cert_sha256": cert}});
        fs_err::write(dir.path().join("manifest.json"), manifest.to_string())?;
        Ok(dir)
    }

    pub(super) fn manifest_of(dir: &tempfile::TempDir) -> Result<KernelManifest> {
        manifest_matching_vmlinuz(dir.path(), &dir.path().join("vmlinuz"))
    }

    #[test]
    fn boot_ta_needs_a_fragment_free_kernel_matching_its_manifest() -> Result<()> {
        let base = kernel_dir("")?;
        let kernel = manifest_of(&base)?;
        assert_eq!(kernel.linux_version, "6.18.0");
        Build::BootTa.ensure_kernel_fits(&kernel)?;
        let fragment = manifest_of(&kernel_dir(&"a".repeat(64))?)?;
        assert!(Build::BootTa.ensure_kernel_fits(&fragment).is_err());
        let other = tempfile::NamedTempFile::new()?;
        fs_err::write(other.path(), b"other kernel")?;
        assert!(manifest_matching_vmlinuz(base.path(), other.path()).is_err());
        Ok(())
    }

    #[test]
    fn boot_ta_is_the_default_image_with_its_os_release() -> Result<()> {
        let command = <Args as clap::Args>::augment_args(clap::Command::new("boot-uki"));
        #[rustfmt::skip]
        let matches = command.try_get_matches_from(["boot-uki", "--kernel-dir", "k",
            "--initrd", "i", "--stub", "s", "--cmdline-file", "c", "out"])?;
        let args = <Args as clap::FromArgMatches>::from_arg_matches(&matches)?;
        assert!(matches!(args.image, Image::BootTa));
        assert_eq!(
            Image::BootTa.os_release(),
            "ID=confos\nVARIANT_ID=boot-ta\n"
        );
        assert_eq!(
            Image::BootWorker.os_release(),
            "ID=confos\nVARIANT_ID=boot-worker\n"
        );
        Ok(())
    }

    pub(super) fn inputs(kernel: &Path, dir: &Path, output: &Path) -> Result<Args> {
        fs_err::write(dir.join("cmdline"), "quiet\n")?;
        fs_err::write(dir.join("initrd"), b"initrd")?;
        fs_err::write(dir.join("stub"), b"stub")?;
        Ok(Args {
            image: Image::BootTa,
            kernel_dir: kernel.to_path_buf(),
            initrd: dir.join("initrd"),
            stub: dir.join("stub"),
            cmdline_file: dir.join("cmdline"),
            gpu_overlay: None,
            module_signing_cert: None,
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
        let uki = staged_uki(&output)?;
        fs_err::write(uki.image(), b"uki")?;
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
        #[rustfmt::skip]
        let boot_ta_args = ["build", "--config=/dev/null", "--efi-arch=x64", "--stub=stub.efi",
            "--linux=vmlinuz", "--initrd=initrd", "--cmdline=@cmdline", "--os-release=@os-release",
            "--output=uki.efi", "--uname=6.18.0"];
        assert!(command.get_args().eq(boot_ta_args));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod certificate_tests {
    use super::tests::{certificate, certificate_for, inputs, kernel_dir, manifest_of};
    use super::*;

    fn worker(module_signing_cert: &Path) -> Build<'_> {
        let gpu_overlay = Path::new("unused");
        Build::BootWorker {
            gpu_overlay,
            module_signing_cert,
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    #[test]
    fn boot_worker_needs_the_kernel_certificate_and_not_the_default() -> Result<()> {
        let dir = kernel_dir(&"a".repeat(64))?;
        let kernel = manifest_of(&dir)?;
        worker(&dir.path().join("worker.crt")).ensure_kernel_fits(&kernel)?;
        let other = certificate(dir.path(), "other")?;
        assert!(worker(&other).ensure_kernel_fits(&kernel).is_err());
        let crlf = String::from_utf8(DEFAULT_MODULE_SIGNING_CERT.to_vec())?.replace('\n', "\r\n");
        #[rustfmt::skip]
        let refused = [
            (DEFAULT_MODULE_SIGNING_CERT.to_vec(), "default module signing key"),
            ([b"comment\n", DEFAULT_MODULE_SIGNING_CERT].concat(), "default module signing key"),
            (crlf.into_bytes(), "default module signing key"),
            ([fs_err::read(&other)?, DEFAULT_MODULE_SIGNING_CERT.to_vec()].concat(), "default module signing key"),
            (b"no certificate".to_vec(), "holds no certificate"),
        ];
        let pem = dir.path().join("refused.crt");
        for (bytes, refusal) in refused {
            fs_err::write(&pem, &bytes)?;
            let mut recorded = manifest_of(&dir)?;
            recorded.inputs.module_signing_cert_sha256 = sha256_hex(&bytes);
            let error = worker(&pem).ensure_kernel_fits(&recorded).unwrap_err();
            assert!(format!("{error:#}").contains(refusal), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn a_reissued_default_key_is_refused_and_another_key_is_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default = fs_err::read(certificate(dir.path(), "default")?)?;
        let reissued = fs_err::read(certificate_for(dir.path(), "reissued", "default")?)?;
        let other = fs_err::read(certificate(dir.path(), "other")?)?;
        assert!(reissued != default);
        let error = ensure_no_default_key(&reissued, &default).unwrap_err();
        assert!(
            error.to_string().contains("default module signing key"),
            "{error}"
        );
        ensure_no_default_key(&other, &default)?;
        ensure_no_default_key(&other.repeat(500), &default)?;
        Ok(())
    }

    #[test]
    fn refuses_inputs_that_do_not_fit_the_image_and_leaves_no_output() -> Result<()> {
        let (kernel, input_dir, output_dir) =
            (kernel_dir("")?, tempfile::tempdir()?, tempfile::tempdir()?);
        let (overlay, cert) = (
            input_dir.path().join("overlay"),
            kernel.path().join("worker.crt"),
        );
        fs_err::write(&overlay, b"overlay")?;
        let (absent_overlay, absent_cert) = (
            input_dir.path().join("absent-overlay"),
            input_dir.path().join("absent.crt"),
        );
        #[rustfmt::skip]
        let cases = [
            (Image::BootTa, Some(&overlay), None, "boot-ta takes neither"),
            (Image::BootTa, None, Some(&cert), "boot-ta takes neither"),
            (Image::BootTa, Some(&overlay), Some(&cert), "boot-ta takes neither"),
            (Image::BootWorker, None, Some(&cert), "boot-worker needs"),
            (Image::BootWorker, Some(&overlay), None, "boot-worker needs"),
            (Image::BootWorker, Some(&absent_overlay), Some(&cert), "absent-overlay"),
            (Image::BootWorker, Some(&overlay), Some(&absent_cert), "absent.crt"),
            (Image::BootWorker, Some(&overlay), Some(&overlay), "the kernel manifest records"),
        ];
        for (image, gpu_overlay, module_signing_cert, refusal) in cases {
            let mut args = inputs(kernel.path(), input_dir.path(), output_dir.path())?;
            args.image = image;
            args.gpu_overlay = gpu_overlay.cloned();
            args.module_signing_cert = module_signing_cert.cloned();
            let error = format!("{:#}", run(&args).unwrap_err());
            assert!(error.contains(refusal), "{error}");
            assert_eq!(fs_err::read_dir(output_dir.path())?.count(), 0, "{refusal}");
        }
        Ok(())
    }
}
