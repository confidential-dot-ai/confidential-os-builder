use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

const STUB: &str = "/usr/lib/systemd/boot/efi/linuxx64.efi.stub";
const BOOTLOADER: &str = "/usr/lib/systemd/boot/efi/systemd-bootx64.efi";
const BOOT_TA_OS_RELEASE: &str = include_str!("../src/boot_uki/boot-ta.os-release");

fn confos() -> Command {
    Command::cargo_bin("confos").unwrap()
}

struct Workspace(tempfile::TempDir);

impl Workspace {
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        std::fs::write(self.path(name), bytes).unwrap();
        self.path(name)
    }

    /// A `confos kernel` output directory without a config fragment; its manifest records the
    /// throwaway certificate `worker.crt` written beside it.
    fn kernel_dir(&self) -> PathBuf {
        let dir = self.path("kernel");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("vmlinuz"), vec![0x4b; 1 << 20]).unwrap();
        let digest = confos::manifest::sha256_file(&dir.join("vmlinuz")).unwrap();
        let cert = self.path("worker.crt");
        let mut openssl = std::process::Command::new("openssl");
        openssl.args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
        ]);
        openssl.args([
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=confos test",
            "-keyout",
        ]);
        openssl.arg(self.path("worker.key")).arg("-out").arg(&cert);
        assert!(openssl
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success());
        let cert_digest = confos::manifest::sha256_file(&cert).unwrap();
        let manifest = serde_json::json!({"version": 1, "linux_version": "6.18.0",
            "built_at": "", "outputs": {"vmlinuz_sha256": digest}, "inputs": {"linux_version": "",
            "tarball_sha256": "", "required_config_sha256": "", "hardening_config_sha256": "",
            "kernel_extra_config_sha256": "", "snapshot_config_sha256": "",
            "tools_tree_digest": "", "module_signing_cert_sha256": cert_digest}});
        std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
        dir
    }

    fn uki_command(&self, initrd: &Path, stub: &Path, cmdline: &Path, name: &str) -> Command {
        let mut command = confos();
        let (kernel, output) = (self.path("kernel"), self.path(name));
        command.args(["boot-uki", "--kernel-dir"]).arg(kernel);
        command.arg("--initrd").arg(initrd).arg("--stub").arg(stub);
        command.arg("--cmdline-file").arg(cmdline).arg(output);
        command
    }

    fn uki(&self, initrd: &Path, stub: &Path, cmdline: &Path, name: &str) -> PathBuf {
        let mut command = self.uki_command(initrd, stub, cmdline, name);
        command.assert().success();
        self.path(name)
    }

    fn worker_uki(&self, initrd: &Path, overlay: &Path, cmdline: &Path, name: &str) -> PathBuf {
        let mut command = self.uki_command(initrd, Path::new(STUB), cmdline, name);
        command.args(["--image", "boot-worker"]);
        command.arg("--gpu-overlay").arg(overlay);
        command
            .arg("--module-signing-cert")
            .arg(self.path("worker.crt"));
        command.assert().success();
        self.path(name)
    }
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

fn section(uki: &Path, name: &str) -> Vec<u8> {
    let all = tdx_measure::pe::parse_sections(&bytes(uki)).unwrap();
    all.into_iter().find(|(n, _)| n == name).unwrap().1
}

#[test]
#[ignore = "requires ukify and systemd-stub"]
fn packages_inputs_unchanged_and_reproducibly() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    let kernel = ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let cmdline = ws.write("cmdline", b"quiet page_alloc.shuffle=1\n");
    let stub = Path::new(STUB);
    let uki = ws.uki(&initrd, stub, &cmdline, "uki.efi");
    assert!(section(&uki, ".linux") == bytes(&kernel.join("vmlinuz")));
    assert!(section(&uki, ".initrd") == bytes(&initrd));
    let expected_cmdline = b"quiet page_alloc.shuffle=1 roothash=measured\0";
    assert_eq!(section(&uki, ".cmdline"), expected_cmdline);
    assert_eq!(section(&uki, ".uname"), b"6.18.0");
    assert_eq!(section(&uki, ".osrel"), BOOT_TA_OS_RELEASE.as_bytes());
    assert!(bytes(&uki) == bytes(&ws.uki(&initrd, stub, &cmdline, "again.efi")));
    let other_initrd = ws.write("other-initrd", &[0x4a; 1 << 16]);
    let other_stub = ws.write("other-stub", &[bytes(stub), vec![0]].concat());
    let other_cmdline = ws.write("other-cmdline", b"quiet\n");
    for other in [
        ws.uki(&other_initrd, stub, &cmdline, "initrd.efi"),
        ws.uki(&initrd, &other_stub, &cmdline, "stub.efi"),
        ws.uki(&initrd, stub, &other_cmdline, "cmdline.efi"),
    ] {
        assert!(bytes(&uki) != bytes(&other));
    }
}

/// Failing `ukify`, `python3` and `pefile` stand-ins for the caller's PATH and PYTHONPATH.
fn hostile_environment(ws: &Workspace) -> PathBuf {
    let dir = ws.path("hostile");
    std::fs::create_dir(&dir).unwrap();
    for tool in ["ukify", "python3"] {
        std::fs::write(dir.join(tool), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(dir.join(tool), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let marker = dir.join("pefile-imported");
    let pefile = format!("open({marker:?}, 'w').close()\nraise ImportError\n");
    std::fs::write(dir.join("pefile.py"), pefile).unwrap();
    dir
}

#[test]
#[ignore = "requires ukify and systemd-stub"]
fn ignores_the_caller_environment() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let cmdline = ws.write("cmdline", b"quiet\n");
    let uki = ws.uki(&initrd, Path::new(STUB), &cmdline, "uki.efi");
    let hostile = hostile_environment(&ws);
    let mut command = ws.uki_command(&initrd, Path::new(STUB), &cmdline, "hostile.efi");
    command.env("PATH", &hostile).env("PYTHONPATH", &hostile);
    command.assert().success();
    assert!(!hostile.join("pefile-imported").exists());
    assert!(bytes(&uki) == bytes(&ws.path("hostile.efi")));
}

#[test]
#[ignore = "requires ukify"]
fn ukify_failure_leaves_no_output() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    ws.kernel_dir();
    let initrd = ws.write("initrd", b"initrd");
    let cmdline = ws.write("cmdline", b"quiet\n");
    let not_pe = ws.write("not-pe.efi", b"not a PE file");
    let before = std::fs::read_dir(ws.0.path()).unwrap().count();
    let mut command = ws.uki_command(&initrd, &not_pe, &cmdline, "uki.efi");
    command.assert().failure();
    assert_eq!(std::fs::read_dir(ws.0.path()).unwrap().count(), before);
}

fn boot_measurements(ws: &Workspace, uki: &Path, name: &str) -> Value {
    let disk = ws.path(&format!("{name}.raw"));
    let mut command = confos();
    command
        .args(["boot-disk", "--bootloader", BOOTLOADER, "--uki"])
        .arg(uki);
    command.arg(&disk).assert().success();
    let packaged = tdx_measure::esp::read_esp_file(&bytes(&disk), "EFI/Linux/uki.efi").unwrap();
    assert!(packaged == bytes(uki));
    let output = ws.path(name);
    let mut command = confos();
    command.arg("boot-measure").arg("--boot-disk").arg(&disk);
    command.args(["--tdx-firmware", "firmware/OVMF.inteltdx.fd"]);
    command.args(["--snp-firmware", "output/OVMF.fd"]);
    command.args(["--smp", "1", "--smp", "2"]).arg(&output);
    command.assert().success();
    serde_json::from_slice(&bytes(&output.join("measurements.json"))).unwrap()
}

#[test]
#[ignore = "requires ukify, systemd-stub, systemd-repart, mkfs.vfat and mtools"]
fn command_line_change_moves_rtmr1_rtmr2_and_snp_but_not_mrtd() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let stub = Path::new(STUB);
    let quiet = ws.uki(&initrd, stub, &ws.write("quiet", b"quiet\n"), "quiet.efi");
    let loud_cmdline = ws.write("loud", b"loglevel=7\n");
    let loud = ws.uki(&initrd, stub, &loud_cmdline, "loud.efi");
    let quiet = boot_measurements(&ws, &quiet, "q");
    let loud = boot_measurements(&ws, &loud, "l");
    assert_eq!(quiet["tdx"]["mrtd"], loud["tdx"]["mrtd"]);
    assert_ne!(quiet["tdx"]["rtmr1"], loud["tdx"]["rtmr1"]);
    assert_ne!(quiet["tdx"]["rtmr2"], loud["tdx"]["rtmr2"]);
    let (quiet_snp, loud_snp) = (&quiet["snp"]["measurements"], &loud["snp"]["measurements"]);
    for index in 0..2 {
        assert_ne!(quiet_snp[index], loud_snp[index]);
    }
}

#[test]
#[ignore = "requires ukify and systemd-stub"]
fn boot_worker_appends_the_gpu_overlay_to_the_initrd() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    let kernel = ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let overlay = ws.write("overlay.cpio", &[0x4f; 1 << 12]);
    let cmdline = ws.write("cmdline", b"quiet\n");
    let worker = ws.worker_uki(&initrd, &overlay, &cmdline, "worker.efi");
    assert!(section(&worker, ".linux") == bytes(&kernel.join("vmlinuz")));
    assert!(section(&worker, ".initrd") == [bytes(&initrd), bytes(&overlay)].concat());
    assert_eq!(
        section(&worker, ".osrel"),
        b"ID=confos\nVARIANT_ID=boot-worker\n"
    );
    assert_eq!(section(&worker, ".cmdline"), b"quiet roothash=measured\0");
    assert!(bytes(&worker) == bytes(&ws.worker_uki(&initrd, &overlay, &cmdline, "again.efi")));
}

#[test]
#[ignore = "requires ukify, systemd-stub, systemd-repart, mkfs.vfat and mtools"]
fn boot_disk_and_boot_measure_accept_a_worker_uki() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let overlay = ws.write("overlay.cpio", &[0x4f; 1 << 12]);
    let cmdline = ws.write("cmdline", b"quiet\n");
    let ta = ws.uki(&initrd, Path::new(STUB), &cmdline, "ta.efi");
    let worker = ws.worker_uki(&initrd, &overlay, &cmdline, "worker.efi");
    let ta = boot_measurements(&ws, &ta, "t");
    let worker = boot_measurements(&ws, &worker, "w");
    assert_eq!(ta["tdx"]["mrtd"], worker["tdx"]["mrtd"]);
    assert_ne!(ta["tdx"]["rtmr2"], worker["tdx"]["rtmr2"]);
    assert_ne!(
        ta["snp"]["measurements"][0],
        worker["snp"]["measurements"][0]
    );
}

#[test]
#[ignore = "requires ukify and systemd-stub"]
fn boot_ta_is_the_default_image() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    ws.kernel_dir();
    let initrd = ws.write("initrd", &[0x49; 1 << 16]);
    let cmdline = ws.write("cmdline", b"quiet\n");
    let default = ws.uki(&initrd, Path::new(STUB), &cmdline, "default.efi");
    let mut command = ws.uki_command(&initrd, Path::new(STUB), &cmdline, "boot-ta.efi");
    command.args(["--image", "boot-ta"]).assert().success();
    assert!(bytes(&default) == bytes(&ws.path("boot-ta.efi")));
    assert_eq!(
        section(&default, ".osrel"),
        b"ID=confos\nVARIANT_ID=boot-ta\n"
    );
}
