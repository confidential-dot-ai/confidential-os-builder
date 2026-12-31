use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

const TDVF: &str = "firmware/OVMF.inteltdx.fd";
const SNP_OVMF: &str = "output/OVMF.fd";

fn confos() -> assert_cmd::Command {
    assert_cmd::Command::cargo_bin("confos").unwrap()
}

fn boot_measure(inputs: [&Path; 3], smp: &[&str], output: &Path) -> assert_cmd::Command {
    let mut command = confos();
    command.arg("boot-measure");
    for (flag, input) in ["--boot-disk", "--tdx-firmware", "--snp-firmware"]
        .iter()
        .zip(inputs)
    {
        command.arg(flag).arg(input);
    }
    for count in smp {
        command.args(["--smp", count]);
    }
    command.arg(output);
    command
}

fn measured(inputs: [&Path; 3], smp: &[&str], output: &Path) -> Value {
    boot_measure(inputs, smp, output).assert().success();
    serde_json::from_slice(&std::fs::read(output.join("measurements.json")).unwrap()).unwrap()
}

fn sorted_keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    keys
}

fn is_lowercase_hex_of_48_bytes(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 96 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn has_boot_manifest_member_shape(measurements: &Value) -> bool {
    let tdx = &measurements["tdx"];
    let snp = measurements["snp"]["measurements"].as_array();
    sorted_keys(measurements) == ["snp", "tdx"]
        && sorted_keys(tdx) == ["mrtd", "rtmr1", "rtmr2"]
        && tdx
            .as_object()
            .unwrap()
            .values()
            .all(is_lowercase_hex_of_48_bytes)
        && sorted_keys(&measurements["snp"]) == ["measurements"]
        && snp.is_some_and(|list| !list.is_empty() && list.iter().all(is_lowercase_hex_of_48_bytes))
}

#[test]
fn shape_check_rejects_malformed_members() {
    let hex = "ab".repeat(48);
    let valid = serde_json::json!({"tdx": {"mrtd": hex, "rtmr1": hex, "rtmr2": hex}, "snp": {"measurements": [hex]}});
    assert!(has_boot_manifest_member_shape(&valid));
    let uppercase = serde_json::json!({"tdx": {"mrtd": hex.to_uppercase(), "rtmr1": hex, "rtmr2": hex}, "snp": {"measurements": [hex]}});
    let short = serde_json::json!({"tdx": {"mrtd": hex, "rtmr1": &hex[2..], "rtmr2": hex}, "snp": {"measurements": [hex]}});
    let empty_list = serde_json::json!({"tdx": {"mrtd": hex, "rtmr1": hex, "rtmr2": hex}, "snp": {"measurements": []}});
    let extra_register = serde_json::json!({"tdx": {"mrtd": hex, "rtmr0": hex, "rtmr1": hex, "rtmr2": hex}, "snp": {"measurements": [hex]}});
    for invalid in [uppercase, short, empty_list, extra_register] {
        assert!(!has_boot_manifest_member_shape(&invalid));
    }
}

fn assert_fails_and_keeps_one_file(inputs: [&Path; 3], smp: &[&str], dir: &Path, error: &str) {
    let failure = boot_measure(inputs, smp, &dir.join("launch"))
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&failure.get_output().stderr).into_owned();
    assert!(stderr.contains(error), "{stderr}");
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);
}

#[test]
fn rejects_bad_requests_without_output() {
    let dir = tempfile::tempdir().unwrap();
    let garbage = dir.path().join("garbage.raw");
    std::fs::write(&garbage, vec![7; 4096]).unwrap();
    let missing = dir.path().join("missing");
    let (tdvf, ovmf) = (Path::new(TDVF), Path::new(SNP_OVMF));
    assert_fails_and_keeps_one_file([&garbage, tdvf, ovmf], &["2", "2"], dir.path(), "repeated");
    assert_fails_and_keeps_one_file([&garbage, tdvf, ovmf], &["1"], dir.path(), "boot disk");
    assert_fails_and_keeps_one_file([&garbage, tdvf, &missing], &["1"], dir.path(), "missing");
    assert_fails_and_keeps_one_file([&garbage, &missing, ovmf], &["1"], dir.path(), "missing");
    assert_fails_and_keeps_one_file([&missing, tdvf, ovmf], &["1"], dir.path(), "missing");
}

struct Workspace(tempfile::TempDir);

impl Workspace {
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// A ukify-built PE; it stands in for both kernel images and bootloaders.
    fn synthetic_pe(&self, name: &str, payload: u8) -> PathBuf {
        let linux = self.path(&format!("{name}.payload"));
        std::fs::write(&linux, vec![payload; 1 << 20]).unwrap();
        let status = Command::new("ukify")
            .env("SOURCE_DATE_EPOCH", "0")
            .arg("build")
            .arg(format!("--linux={}", linux.display()))
            .args(["--cmdline=roothash=measured", "--uname=6.0.0"])
            .arg(format!("--output={}", self.path(name).display()))
            .status()
            .unwrap();
        assert!(status.success());
        self.path(name)
    }

    fn boot_disk(&self, uki: &Path, bootloader: &Path, name: &str) -> PathBuf {
        let disk = self.path(name);
        let mut command = confos();
        command
            .arg("boot-disk")
            .arg("--uki")
            .arg(uki)
            .arg("--bootloader")
            .arg(bootloader);
        command.arg(&disk).assert().success();
        disk
    }

    fn baseline_disk(&self) -> PathBuf {
        let uki = self.synthetic_pe("uki.efi", 1);
        let bootloader = self.synthetic_pe("bootloader.efi", 3);
        self.boot_disk(&uki, &bootloader, "baseline.raw")
    }
}

fn flip_middle_byte(source: &str, copy: &Path) -> PathBuf {
    let mut firmware = std::fs::read(source).unwrap();
    let middle = firmware.len() / 2;
    firmware[middle] ^= 1;
    std::fs::write(copy, firmware).unwrap();
    copy.to_path_buf()
}

fn changed_fields(a: &Value, b: &Value) -> Vec<&'static str> {
    let fields = [
        ("mrtd", "/tdx/mrtd"),
        ("rtmr1", "/tdx/rtmr1"),
        ("rtmr2", "/tdx/rtmr2"),
        ("snp", "/snp/measurements"),
    ];
    fields
        .into_iter()
        .filter(|(_, p)| a.pointer(p) != b.pointer(p))
        .map(|(name, _)| name)
        .collect()
}

#[test]
#[ignore = "requires systemd-repart, mkfs.vfat, mtools and ukify"]
fn boot_measure_maps_each_count_to_its_single_count_build() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    let disk = ws.baseline_disk();
    let inputs = [disk.as_path(), Path::new(TDVF), Path::new(SNP_OVMF)];
    let together = measured(inputs, &["2", "1"], &ws.path("together"));
    assert_eq!(
        together,
        measured(inputs, &["1", "2"], &ws.path("ascending"))
    );
    assert!(has_boot_manifest_member_shape(&together));
    assert_eq!(std::fs::read_dir(ws.path("together")).unwrap().count(), 3);
    let one = measured(inputs, &["1"], &ws.path("one"));
    let two = measured(inputs, &["2"], &ws.path("two"));
    let singles = [
        &one["snp"]["measurements"][0],
        &two["snp"]["measurements"][0],
    ];
    assert_eq!(together["snp"]["measurements"], json!(singles));
    for (name, single) in [("guest-smp1.igvm", "one"), ("guest-smp2.igvm", "two")] {
        let file = |run: &str| std::fs::read(ws.path(run).join(name)).unwrap();
        assert!(file("together") == file(single) && file("ascending") == file(single));
    }
}

#[test]
#[ignore = "requires systemd-repart, mkfs.vfat, mtools and ukify"]
fn each_input_moves_only_its_registers() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    let (tdvf, ovmf) = (Path::new(TDVF), Path::new(SNP_OVMF));
    let disk = ws.baseline_disk();
    let baseline = measured([&disk, tdvf, ovmf], &["1"], &ws.path("baseline"));
    let other_uki = ws.synthetic_pe("other-uki.efi", 2);
    let uki_disk = ws.boot_disk(&other_uki, &ws.path("bootloader.efi"), "uki.raw");
    let uki = measured([&uki_disk, tdvf, ovmf], &["1"], &ws.path("uki"));
    let other_bootloader = ws.synthetic_pe("other-bootloader.efi", 4);
    let boot_disk = ws.boot_disk(&ws.path("uki.efi"), &other_bootloader, "boot.raw");
    let bootloader = measured([&boot_disk, tdvf, ovmf], &["1"], &ws.path("bootloader"));
    let flipped = flip_middle_byte(TDVF, &ws.path("tdvf.fd"));
    let firmware = measured([&disk, &flipped, ovmf], &["1"], &ws.path("tdx-firmware"));
    assert_eq!(changed_fields(&baseline, &uki), ["rtmr1", "rtmr2", "snp"]);
    assert_eq!(changed_fields(&baseline, &bootloader), ["rtmr1"]);
    assert_eq!(changed_fields(&baseline, &firmware), ["mrtd"]);
}
