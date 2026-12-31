use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn build_boot_disk(dir: &Path, output: &str, envs: &[(&str, &OsStr)]) {
    assert_cmd::Command::cargo_bin("confos")
        .unwrap()
        .envs(envs.iter().copied())
        .args([
            "boot-disk",
            "--uki",
            "uki.efi",
            "--bootloader",
            "boot.efi",
            output,
        ])
        .current_dir(dir)
        .assert()
        .success();
}

fn install_failing_tools(bin: &Path, marker: &Path) {
    std::fs::create_dir(bin).unwrap();
    for tool in ["mcopy", "mmd", "mkfs.vfat", "mkfs.fat", "systemd-repart"] {
        let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
        std::fs::write(bin.join(tool), script).unwrap();
        std::fs::set_permissions(bin.join(tool), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
#[ignore = "requires systemd-repart, mkfs.vfat, mtools and cmp"]
fn boot_disk_ignores_the_caller_environment() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("uki.efi"), vec![1; 1 << 20]).unwrap();
    std::fs::write(dir.path().join("boot.efi"), vec![2; 1 << 16]).unwrap();
    let (fakes, marker) = (dir.path().join("fakes"), dir.path().join("fake-tool-ran"));
    install_failing_tools(&fakes, &marker);
    build_boot_disk(dir.path(), "host.raw", &[]);
    let hostile = [
        ("PATH", fakes.as_os_str()),
        (
            "SYSTEMD_REPART_MKFS_OPTIONS_VFAT",
            OsStr::new("-i 12345678"),
        ),
    ];
    build_boot_disk(dir.path(), "hostile.raw", &hostile);
    assert!(!marker.exists());
    let identical = std::process::Command::new("cmp")
        .args(["-s", "host.raw", "hostile.raw"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(identical.success());
}
