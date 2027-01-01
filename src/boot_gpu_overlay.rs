use std::ffi::OsString;
use std::fs::{Metadata, Permissions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use anyhow::{ensure, Context, Result};

use crate::staged_output::{private_dir, OutputPath, StagedFile};

/// In byte order, as `stage_inputs` returns them.
const MODULES: [&str; 2] = ["nvidia-uvm.ko", "nvidia.ko"];
const SIGNATURE_MAGIC: &[u8] = b"~Module signature appended~\n";
const TOOL_PATH: &str = "/usr/bin:/usr/sbin";

#[derive(clap::Args)]
pub(crate) struct Args {
    /// `confos kernel` output directory: manifest.json and the kernel build tree with sign-file
    #[arg(long)]
    kernel_dir: PathBuf,
    /// Directory holding exactly the unsigned nvidia.ko and nvidia-uvm.ko
    #[arg(long)]
    modules: PathBuf,
    /// Directory holding the GSP firmware, only *.bin files
    #[arg(long)]
    firmware: PathBuf,
    /// NVIDIA driver version, used as the firmware directory name
    #[arg(long)]
    driver_version: String,
    /// Module signing certificate built into the kernel
    #[arg(long)]
    signing_cert: PathBuf,
    /// Private key of the certificate; only sign-file and openssl open it
    #[arg(long)]
    signing_key: PathBuf,
    /// New uncompressed cpio archive for the boot-worker initrd
    output: PathBuf,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let output = OutputPath::resolve(&args.output)?;
    let (kernel_version, sign_file) = signing_kernel(&args.kernel_dir, &args.signing_cert)?;
    ensure_key_matches_cert(&args.signing_key, &args.signing_cert)?;
    ensure_path_component(&args.driver_version)?;
    let key = fs_err::metadata(&args.signing_key)?;
    let cpio = StagedFile::new(&output, "overlay.cpio", "GPU overlay")?;
    let tree = private_dir(&std::env::temp_dir(), &output, "GPU overlay")?;
    let gpu = tree.path().join("confai-gpu");
    let extra = gpu.join(format!("modules/{kernel_version}/extra"));
    let firmware = gpu.join("firmware/nvidia").join(&args.driver_version);
    ensure_unsigned_modules(&stage_inputs(&args.modules, &extra, &key)?, &extra)?;
    ensure_gsp_firmware(&stage_inputs(&args.firmware, &firmware, &key)?)?;
    sign_modules(args, &sign_file, &extra)?;
    let entries = archive_entries(tree.path(), tree.path())?;
    normalize(tree.path(), &entries)?;
    pack_cpio(tree.path(), &entries, cpio.image())?;
    cpio.publish()
}

fn tool(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear().env("PATH", TOOL_PATH);
    command
}

/// Accepts one plain path component, such as a kernel or driver version.
pub(crate) fn ensure_path_component(name: &str) -> Result<()> {
    let plain = name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    ensure!(
        plain && !name.is_empty() && !name.starts_with('.'),
        "{name:?} is not a plain version"
    );
    Ok(())
}

fn signing_kernel(kernel_dir: &Path, cert: &Path) -> Result<(String, PathBuf)> {
    let manifest = confos::kernel::manifest::read(&kernel_dir.join("manifest.json"))?;
    let digest = confos::manifest::sha256_file(cert)?;
    let built_in = &manifest.inputs.module_signing_cert_sha256;
    ensure!(
        digest == *built_in,
        "{cert:?} is not the certificate in the kernel manifest"
    );
    let version = manifest.linux_version;
    ensure_path_component(&version)?;
    let sign_file = kernel_dir.join(format!("build/linux-{version}/scripts/sign-file"));
    ensure!(sign_file.is_file(), "{sign_file:?} is missing");
    Ok((version, sign_file))
}

fn openssl_public_key(args: &[&str], path: &Path) -> Result<Vec<u8>> {
    let output = tool("/usr/bin/openssl").args(args).arg(path).output()?;
    ensure!(output.status.success(), "openssl could not read {path:?}");
    Ok(output.stdout)
}

fn ensure_key_matches_cert(key: &Path, cert: &Path) -> Result<()> {
    let from_key = openssl_public_key(&["pkey", "-pubout", "-in"], key)?;
    let from_cert = openssl_public_key(&["x509", "-pubkey", "-noout", "-in"], cert)?;
    ensure!(from_key == from_cert, "{key:?} does not match {cert:?}");
    Ok(())
}

/// Copies each entry of `source` into `dest`; each must be a regular file, not the key.
fn stage_inputs(source: &Path, dest: &Path, key: &Metadata) -> Result<Vec<OsString>> {
    fs_err::create_dir_all(dest)?;
    let mut names = Vec::new();
    for entry in fs_err::read_dir(source)? {
        let path = entry?.path();
        let name = path.file_name().context("input file name")?.to_owned();
        copy_regular_file(&path, &dest.join(&name), key)?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

// INVARIANT: the bytes copied are those of the regular file checked, never the key.
fn copy_regular_file(source: &Path, dest: &Path, key: &Metadata) -> Result<()> {
    let listed = fs_err::symlink_metadata(source)?;
    ensure!(listed.is_file(), "{source:?} is not a regular file");
    let mut file = fs_err::File::open(source)?;
    let opened = file.metadata()?;
    let same = (listed.dev(), listed.ino()) == (opened.dev(), opened.ino());
    ensure!(same, "{source:?} is not a regular file");
    let is_key = (opened.dev(), opened.ino()) == (key.dev(), key.ino());
    ensure!(!is_key, "{source:?} is the signing key");
    std::io::copy(&mut file, &mut fs_err::File::create_new(dest)?)?;
    Ok(())
}

fn ensure_unsigned_modules(names: &[OsString], extra: &Path) -> Result<()> {
    ensure!(
        names == MODULES,
        "the modules directory must hold exactly {MODULES:?}"
    );
    for name in MODULES {
        let signed = fs_err::read(extra.join(name))?.ends_with(SIGNATURE_MAGIC);
        ensure!(!signed, "{name} is already signed");
    }
    Ok(())
}

fn ensure_gsp_firmware(names: &[OsString]) -> Result<()> {
    let all_bin = names
        .iter()
        .all(|n| Path::new(n).extension().is_some_and(|e| e == "bin"));
    ensure!(
        !names.is_empty() && all_bin,
        "the firmware directory must hold only *.bin"
    );
    Ok(())
}

fn sign_modules(args: &Args, sign_file: &Path, extra: &Path) -> Result<()> {
    for name in MODULES {
        let module = extra.join(name);
        let mut command = tool(sign_file);
        command.arg("sha512").arg(&args.signing_key);
        command.arg(&args.signing_cert).arg(&module);
        let output = command
            .output()
            .with_context(|| format!("running {sign_file:?}"))?;
        ensure!(
            output.status.success(),
            "{sign_file:?} could not sign {module:?}"
        );
    }
    Ok(())
}

/// Every entry under `dir`, relative to `root`, parents first, siblings sorted.
fn archive_entries(root: &Path, dir: &Path) -> Result<Vec<PathBuf>> {
    let mut children: Vec<_> = fs_err::read_dir(dir)?
        .map(|e| Ok(e?.path()))
        .collect::<Result<_>>()?;
    children.sort();
    let mut entries = Vec::new();
    for child in children {
        entries.push(child.strip_prefix(root)?.to_path_buf());
        if fs_err::symlink_metadata(&child)?.is_dir() {
            entries.extend(archive_entries(root, &child)?);
        }
    }
    Ok(entries)
}

fn normalize(root: &Path, entries: &[PathBuf]) -> Result<()> {
    for entry in entries.iter().map(|e| root.join(e)) {
        let mode = if entry.is_dir() { 0o755 } else { 0o644 };
        fs_err::set_permissions(&entry, Permissions::from_mode(mode))?;
        fs_err::File::open(&entry)?.set_modified(SystemTime::UNIX_EPOCH)?;
    }
    Ok(())
}

fn pack_cpio(root: &Path, entries: &[PathBuf], image: &Path) -> Result<()> {
    let mut list = Vec::new();
    for entry in entries {
        list.extend_from_slice(entry.as_os_str().as_bytes());
        list.push(0);
    }
    let mut command = tool("/usr/bin/cpio");
    command.args([
        "-o",
        "--null",
        "-H",
        "newc",
        "--reproducible",
        "-R",
        "0:0",
        "--quiet",
    ]);
    let archive = fs_err::File::create(image)?.into_parts().0;
    command
        .current_dir(root)
        .stdout(archive)
        .stderr(Stdio::null());
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    child.stdin.take().context("cpio stdin")?.write_all(&list)?;
    ensure!(child.wait()?.success(), "cpio could not pack {root:?}");
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    fn openssl_keypair(dir: &Path, name: &str) -> Result<()> {
        let status = Command::new("openssl")
            .args([
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            ])
            .args(["-subj", "/CN=confos test module signing", "-keyout"])
            .arg(dir.join(format!("{name}.key")))
            .arg("-out")
            .arg(dir.join(format!("{name}.crt")))
            .stderr(Stdio::null())
            .status()?;
        ensure!(status.success(), "openssl req failed");
        Ok(())
    }

    impl Fixture {
        fn new(sign_file: &Path) -> Result<Self> {
            let fixture = Self {
                dir: tempfile::tempdir()?,
            };
            openssl_keypair(fixture.dir.path(), "signer")?;
            let scripts = fixture.path("kernel/build/linux-6.18.0/scripts");
            fs_err::create_dir_all(&scripts)?;
            fs_err::copy(sign_file, scripts.join("sign-file"))?;
            fixture.write_manifest(
                "6.18.0",
                &confos::manifest::sha256_file(&fixture.path("signer.crt"))?,
            )?;
            fs_err::create_dir(fixture.path("modules"))?;
            fs_err::create_dir(fixture.path("firmware"))?;
            #[rustfmt::skip]
            let inputs = [("modules/nvidia.ko", 4096), ("modules/nvidia-uvm.ko", 2048),
                ("firmware/gsp_ga10x.bin", 1024), ("firmware/gsp_tu10x.bin", 512)];
            for (name, len) in inputs {
                fs_err::write(fixture.path(name), vec![name.len() as u8; len])?;
            }
            fs_err::create_dir(fixture.path("out"))?;
            Ok(fixture)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write_manifest(&self, version: &str, cert_sha256: &str) -> Result<()> {
            let manifest = serde_json::json!({"version": 1, "linux_version": version,
                "built_at": "", "outputs": {"vmlinuz_sha256": ""}, "inputs": {"linux_version": "",
                "tarball_sha256": "", "required_config_sha256": "", "hardening_config_sha256": "",
                "snapshot_config_sha256": "", "tools_tree_digest": "",
                "module_signing_cert_sha256": cert_sha256}});
            fs_err::write(self.path("kernel/manifest.json"), manifest.to_string())?;
            Ok(())
        }

        fn args(&self, output: &str) -> Args {
            Args {
                kernel_dir: self.path("kernel"),
                modules: self.path("modules"),
                firmware: self.path("firmware"),
                driver_version: "595.112.13".into(),
                signing_cert: self.path("signer.crt"),
                signing_key: self.path("signer.key"),
                output: self.path("out").join(output),
            }
        }

        fn out_contents(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
            let entries = archive_entries(&self.path("out"), &self.path("out"))?;
            entries
                .into_iter()
                .map(|e| Ok((e.clone(), fs_err::read(self.path("out").join(e))?)))
                .collect()
        }
    }

    /// A failing sign-file stand-in that writes its HOME and PATH to `sign-file-env`.
    fn recording_sign_file(dir: &Path) -> Result<PathBuf> {
        let script = dir.join("sign-file");
        let marker = dir.join("sign-file-env");
        let body = format!(
            "#!/bin/sh\nprintf '%s|%s' \"${{HOME-unset}}\" \"$PATH\" > '{}'\nexit 1\n",
            marker.display()
        );
        fs_err::write(&script, body)?;
        fs_err::set_permissions(&script, Permissions::from_mode(0o755))?;
        Ok(script)
    }

    type Breakage = fn(&Fixture, &mut Args) -> Result<()>;

    #[rustfmt::skip]
    const BREAKAGES: [(&str, Breakage); 16] = [
        ("kernel certificate", |f, _| f.write_manifest("6.18.0", &"0".repeat(64))),
        ("kernel version path", |f, _| {
            let nested = f.path("kernel/build/linux-6.18.0/x/scripts");
            fs_err::create_dir_all(&nested)?;
            fs_err::copy(f.path("kernel/build/linux-6.18.0/scripts/sign-file"), nested.join("sign-file"))?;
            f.write_manifest("6.18.0/x", &confos::manifest::sha256_file(&f.path("signer.crt"))?)
        }),
        ("missing sign-file", |f, _| Ok(fs_err::remove_file(f.path("kernel/build/linux-6.18.0/scripts/sign-file"))?)),
        ("key of another certificate", |f, args| {
            openssl_keypair(f.dir.path(), "other")?;
            args.signing_key = f.path("other.key");
            Ok(())
        }),
        ("extra module", |f, _| Ok(fs_err::write(f.path("modules/nvidia-drm.ko"), b"x")?)),
        ("missing module", |f, _| Ok(fs_err::remove_file(f.path("modules/nvidia-uvm.ko"))?)),
        ("signed module", |f, _| {
            let mut bytes = fs_err::read(f.path("modules/nvidia.ko"))?;
            bytes.extend_from_slice(SIGNATURE_MAGIC);
            Ok(fs_err::write(f.path("modules/nvidia.ko"), bytes)?)
        }),
        ("module symlinked to the key", |f, _| {
            fs_err::remove_file(f.path("modules/nvidia.ko"))?;
            Ok(std::os::unix::fs::symlink(f.path("signer.key"), f.path("modules/nvidia.ko"))?)
        }),
        ("module hard-linked to the key", |f, _| {
            fs_err::remove_file(f.path("modules/nvidia.ko"))?;
            Ok(fs_err::hard_link(f.path("signer.key"), f.path("modules/nvidia.ko"))?)
        }),
        ("module FIFO", |f, _| {
            fs_err::remove_file(f.path("modules/nvidia.ko"))?;
            ensure!(Command::new("mkfifo").arg(f.path("modules/nvidia.ko")).status()?.success());
            Ok(())
        }),
        ("non-firmware file", |f, _| Ok(fs_err::write(f.path("firmware/README"), b"x")?)),
        ("firmware symlink", |f, _| Ok(std::os::unix::fs::symlink(f.path("signer.crt"), f.path("firmware/cert.bin"))?)),
        ("empty firmware", |f, _| { fs_err::remove_dir_all(f.path("firmware"))?; Ok(fs_err::create_dir(f.path("firmware"))?) }),
        ("driver version path", |_, args| { args.driver_version = "../595".into(); Ok(()) }),
        ("empty driver version", |_, args| { args.driver_version = String::new(); Ok(()) }),
        ("existing output", |f, _| Ok(fs_err::write(f.path("out/overlay.cpio"), b"x")?)),
    ];

    #[test]
    fn refuses_bad_inputs_before_sign_file_runs() -> Result<()> {
        let stand_in = tempfile::tempdir()?;
        let sign_file = recording_sign_file(stand_in.path())?;
        for (name, breakage) in BREAKAGES {
            let fixture = Fixture::new(&sign_file)?;
            let mut args = fixture.args("overlay.cpio");
            breakage(&fixture, &mut args)?;
            let before = fixture.out_contents()?;
            assert!(run(&args).is_err(), "{name}");
            assert!(!stand_in.path().join("sign-file-env").exists(), "{name}");
            assert!(fixture.out_contents()? == before, "{name}");
        }
        Ok(())
    }

    #[test]
    fn valid_inputs_reach_sign_file_with_a_cleared_environment() -> Result<()> {
        let stand_in = tempfile::tempdir()?;
        let fixture = Fixture::new(&recording_sign_file(stand_in.path())?)?;
        let error = format!("{:#}", run(&fixture.args("overlay.cpio")).unwrap_err());
        assert!(error.contains("could not sign"), "{error}");
        let env = fs_err::read_to_string(stand_in.path().join("sign-file-env"))?;
        assert_eq!(env, format!("unset|{TOOL_PATH}"));
        assert!(fixture.out_contents()?.is_empty());
        Ok(())
    }

    /// 32 bytes of the key's private exponent, and its PEM body.
    fn private_key_samples(key: &Path) -> Result<(Vec<u8>, String)> {
        let der = Command::new("openssl")
            .args(["pkey", "-outform", "DER", "-in"])
            .arg(key)
            .output()?
            .stdout;
        let pem = fs_err::read_to_string(key)?;
        Ok((
            der[400..432].to_vec(),
            pem.lines().filter(|l| !l.starts_with("-----")).collect(),
        ))
    }

    #[test]
    fn errors_name_paths_not_key_bytes() -> Result<()> {
        let stand_in = tempfile::tempdir()?;
        let fixture = Fixture::new(&recording_sign_file(stand_in.path())?)?;
        openssl_keypair(fixture.dir.path(), "other")?;
        let mut args = fixture.args("overlay.cpio");
        args.signing_key = fixture.path("other.key");
        let error = format!("{:#}", run(&args).unwrap_err());
        let (_, body) = private_key_samples(&fixture.path("other.key"))?;
        assert!(error.contains("other.key"), "{error}");
        assert!(
            !error.contains("PRIVATE KEY")
                && !body
                    .as_bytes()
                    .chunks(32)
                    .any(|c| error.contains(std::str::from_utf8(c).unwrap()))
        );
        Ok(())
    }

    fn host_sign_file() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("CONFOS_TEST_SIGN_FILE") {
            return Ok(PathBuf::from(path));
        }
        let mut headers: Vec<_> = fs_err::read_dir("/usr/src")?
            .map(|e| Ok(e?.path()))
            .collect::<Result<_>>()?;
        headers.sort();
        let mut found = headers.iter().rev().map(|h| h.join("scripts/sign-file"));
        let found = found.find(|p| p.is_file());
        found.context("no sign-file: set CONFOS_TEST_SIGN_FILE or install linux headers")
    }

    fn cpio_listing(archive: &Path) -> Result<Vec<String>> {
        let output = Command::new("cpio")
            .args(["-itv", "--numeric-uid-gid", "--quiet"])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .stdin(fs_err::File::open(archive)?.into_parts().0)
            .output()?;
        ensure!(output.status.success(), "cpio -t failed");
        let text = String::from_utf8(output.stdout)?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    fn extract(archive: &Path, into: &Path) -> Result<()> {
        fs_err::create_dir(into)?;
        let status = Command::new("cpio")
            .args(["-id", "--quiet"])
            .current_dir(into)
            .stdin(fs_err::File::open(archive)?.into_parts().0)
            .status()?;
        ensure!(status.success(), "cpio -i failed");
        Ok(())
    }

    fn split_signature(module: &[u8]) -> (&[u8], &[u8]) {
        let trailer = module.len() - SIGNATURE_MAGIC.len();
        let length = u32::from_be_bytes(module[trailer - 4..trailer].try_into().unwrap()) as usize;
        let signature = trailer - 12 - length;
        (&module[..signature], &module[signature..trailer - 12])
    }

    fn signature_verifies(dir: &Path, module: &[u8], cert: &Path) -> Result<bool> {
        let (content, signature) = split_signature(module);
        fs_err::write(dir.join("content"), content)?;
        fs_err::write(dir.join("signature.der"), signature)?;
        let status = Command::new("openssl")
            .args(["cms", "-verify", "-binary", "-noverify", "-inform", "DER"])
            .arg("-in")
            .arg(dir.join("signature.der"))
            .arg("-content")
            .arg(dir.join("content"))
            .arg("-certfile")
            .arg(cert)
            .args(["-out", "/dev/null"])
            .stderr(Stdio::null())
            .status()?;
        let mut print = Command::new("openssl");
        print.args(["cms", "-cmsout", "-print", "-inform", "DER", "-in"]);
        let printed = print.arg(dir.join("signature.der")).output()?.stdout;
        Ok(status.success() && String::from_utf8_lossy(&printed).contains("sha512"))
    }

    fn check_listing(archive: &Path) -> Result<()> {
        let listing = cpio_listing(archive)?;
        let names: Vec<_> = listing
            .iter()
            .filter_map(|l| l.split(' ').next_back())
            .collect();
        let (firmware, extra) = (
            "confai-gpu/firmware/nvidia/595.112.13",
            "confai-gpu/modules/6.18.0/extra",
        );
        #[rustfmt::skip]
        let expected = ["confai-gpu", "confai-gpu/firmware", "confai-gpu/firmware/nvidia", firmware,
            &format!("{firmware}/gsp_ga10x.bin"), &format!("{firmware}/gsp_tu10x.bin"),
            "confai-gpu/modules", "confai-gpu/modules/6.18.0", extra,
            &format!("{extra}/nvidia-uvm.ko"), &format!("{extra}/nvidia.ko")];
        assert_eq!(names, expected);
        for line in &listing {
            let mode_ok = line.starts_with("drwxr-xr-x ") || line.starts_with("-rw-r--r-- ");
            let root_epoch = line.contains(" 0        0 ") && line.contains(" Jan  1  1970 ");
            assert!(mode_ok && root_epoch, "{line}");
        }
        Ok(())
    }

    fn check_modules(fixture: &Fixture, tree: &Path, cert: &Path) -> Result<()> {
        for name in MODULES {
            let signed = fs_err::read(tree.join("confai-gpu/modules/6.18.0/extra").join(name))?;
            let unsigned = fs_err::read(fixture.path("modules").join(name))?;
            assert!(signed.ends_with(SIGNATURE_MAGIC) && split_signature(&signed).0 == unsigned);
            let mut tampered = signed.clone();
            tampered[0] ^= 1;
            let dir = fixture.dir.path();
            assert!(signature_verifies(dir, &signed, cert)?, "{name}");
            assert!(!signature_verifies(dir, &tampered, cert)?, "{name}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a kernel sign-file (CONFOS_TEST_SIGN_FILE or linux headers), openssl and cpio"]
    fn signs_and_packs_a_reproducible_overlay() -> Result<()> {
        let fixture = Fixture::new(&host_sign_file()?)?;
        run(&fixture.args("first.cpio"))?;
        run(&fixture.args("second.cpio"))?;
        let first = fs_err::read(fixture.path("out/first.cpio"))?;
        assert!(first == fs_err::read(fixture.path("out/second.cpio"))?);
        check_listing(&fixture.path("out/first.cpio"))?;
        extract(&fixture.path("out/first.cpio"), &fixture.path("tree"))?;
        check_modules(&fixture, &fixture.path("tree"), &fixture.path("signer.crt"))?;
        for name in ["gsp_ga10x.bin", "gsp_tu10x.bin"] {
            let packed = fixture
                .path("tree/confai-gpu/firmware/nvidia/595.112.13")
                .join(name);
            assert!(fs_err::read(packed)? == fs_err::read(fixture.path("firmware").join(name))?);
        }
        assert!(first.starts_with(b"070701"), "uncompressed newc");
        let (private, body) = private_key_samples(&fixture.path("signer.key"))?;
        assert!(!first.windows(private.len()).any(|w| w == private));
        let text = String::from_utf8_lossy(&first);
        let pem_line = |c: &[u8]| text.contains(std::str::from_utf8(c).unwrap());
        assert!(!body.as_bytes().chunks(64).any(pem_line));
        assert_eq!(fs_err::read_dir(fixture.path("out"))?.count(), 2);
        Ok(())
    }

    #[test]
    #[ignore = "requires a kernel sign-file (CONFOS_TEST_SIGN_FILE or linux headers), openssl and cpio"]
    fn another_key_gives_other_module_bytes() -> Result<()> {
        let fixture = Fixture::new(&host_sign_file()?)?;
        run(&fixture.args("first.cpio"))?;
        openssl_keypair(fixture.dir.path(), "other")?;
        fixture.write_manifest(
            "6.18.0",
            &confos::manifest::sha256_file(&fixture.path("other.crt"))?,
        )?;
        let mut args = fixture.args("other.cpio");
        args.signing_cert = fixture.path("other.crt");
        args.signing_key = fixture.path("other.key");
        run(&args)?;
        extract(&fixture.path("out/first.cpio"), &fixture.path("first"))?;
        extract(&fixture.path("out/other.cpio"), &fixture.path("other"))?;
        let nvidia = "confai-gpu/modules/6.18.0/extra/nvidia.ko";
        let module = |tree: &str| fs_err::read(fixture.path(tree).join(nvidia));
        assert!(module("first")? != module("other")?);
        Ok(())
    }
}
