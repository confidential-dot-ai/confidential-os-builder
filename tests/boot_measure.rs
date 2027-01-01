use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const BOOT_MANIFEST_SCHEMA: &str =
    include_str!("fixtures/attestation-spec/boot-manifest.schema.json");
const COMMON_SCHEMA: &str = include_str!("fixtures/attestation-spec/common.schema.json");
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

#[test]
fn pinned_schemas_are_unmodified() {
    let digest = |text: &str| hex::encode(Sha256::digest(text));
    assert_eq!(
        digest(BOOT_MANIFEST_SCHEMA),
        "bcbb4120804d15439f20400fa351c8826c584e59559d016233947e28ac4c317f"
    );
    assert_eq!(
        digest(COMMON_SCHEMA),
        "7ac90d295b46cd5e6ba420e9ad19b2c3f87fb9021567a8944f811bb51ccf04ec"
    );
}

fn pinned_schemas() -> (Value, Value) {
    let manifest = serde_json::from_str(BOOT_MANIFEST_SCHEMA).unwrap();
    let common = serde_json::from_str(COMMON_SCHEMA).unwrap();
    (manifest, common)
}

#[test]
fn pinned_contract_members_are_the_ones_boot_measure_writes() {
    let (manifest, common) = pinned_schemas();
    let hex384_ref = json!({"$ref": "common.schema.json#/$defs/hex384"});
    let tdx = json!({
        "type": "object",
        "required": ["mrtd", "rtmr1", "rtmr2"],
        "properties": {"mrtd": hex384_ref, "rtmr1": hex384_ref, "rtmr2": hex384_ref},
        "additionalProperties": false
    });
    let snp = json!({
        "type": "object",
        "required": ["measurements"],
        "properties": {
            "measurements": {"type": "array", "items": hex384_ref, "minItems": 1}
        },
        "additionalProperties": false
    });
    let hex384 = json!({"type": "string", "pattern": "^[0-9a-f]{96}$", "maxLength": 96});
    assert_eq!(manifest["properties"]["tdx"], tdx);
    assert_eq!(manifest["properties"]["snp"], snp);
    assert_eq!(common["$defs"]["hex384"], hex384);
    let required = manifest["required"].as_array().unwrap();
    assert!(required.contains(&json!("tdx")) && required.contains(&json!("snp")));
}

fn instance_from_schema(manifest: &Value, list_len: usize, value: &str) -> Value {
    let fields = |member: &str| {
        manifest["properties"][member]["properties"]
            .as_object()
            .unwrap()
    };
    let tdx: serde_json::Map<_, _> = fields("tdx")
        .keys()
        .map(|k| (k.clone(), json!(value)))
        .collect();
    let snp: serde_json::Map<_, _> = fields("snp")
        .keys()
        .map(|k| (k.clone(), json!(vec![value; list_len])))
        .collect();
    json!({"tdx": tdx, "snp": snp})
}

#[test]
fn shape_check_agrees_with_the_pinned_schema() {
    let (manifest, _) = pinned_schemas();
    let min_items = &manifest["properties"]["snp"]["properties"]["measurements"]["minItems"];
    let min_items = min_items.as_u64().unwrap() as usize;
    let hex = "0f".repeat(48);
    assert!(has_boot_manifest_member_shape(&instance_from_schema(
        &manifest, min_items, &hex
    )));
    let too_few = instance_from_schema(&manifest, min_items - 1, &hex);
    let uppercase = instance_from_schema(&manifest, min_items, &hex.to_uppercase());
    let mut extra_field = instance_from_schema(&manifest, min_items, &hex);
    extra_field["tdx"]["undeclared"] = json!(hex);
    for forbidden in [too_few, uppercase, extra_field] {
        assert!(!has_boot_manifest_member_shape(&forbidden));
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
    let files = [("guest-smp1.igvm", "one"), ("guest-smp2.igvm", "two")];
    for (index, (name, single)) in files.into_iter().enumerate() {
        let file = |run: &str| std::fs::read(ws.path(run).join(name)).unwrap();
        assert!(file("together") == file(single) && file("ascending") == file(single));
        let digest = igvm_tools::measure::measure_snp_bytes(&file("together"), false).unwrap();
        assert_eq!(
            together["snp"]["measurements"][index],
            hex::encode(digest.launch_digest)
        );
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

fn boot_manifest_from(measurements: &Path, output: &Path) {
    let repo = "github.com/confidential-dot-ai/confidential-os-builder";
    let commit = "0123456789abcdef0123456789abcdef01234567";
    confos()
        .args(["boot-manifest", "--name", "boot-ta", "--version", "v0.11.0"])
        .args(["--source-repo", repo, "--source-commit", commit])
        .args(["--kernel-version", "6.18.2", "--measurements"])
        .arg(measurements)
        .arg(output)
        .assert()
        .success();
}

#[test]
#[ignore = "requires systemd-repart, mkfs.vfat, mtools and ukify"]
fn two_boot_measure_runs_give_identical_boot_manifests_of_their_measurements() {
    let ws = Workspace(tempfile::tempdir().unwrap());
    let disk = ws.baseline_disk();
    let inputs = [disk.as_path(), Path::new(TDVF), Path::new(SNP_OVMF)];
    let smp_counts = ["1", "2"];
    let manifests = ["first-run", "second-run"].map(|run| {
        let measurements = measured(inputs, &smp_counts, &ws.path(run));
        let output = ws.path(&format!("{run}.json"));
        boot_manifest_from(&ws.path(run).join("measurements.json"), &output);
        let manifest = std::fs::read(output).unwrap();
        let parsed: Value = serde_json::from_slice(&manifest).unwrap();
        assert_eq!(parsed["tdx"], measurements["tdx"]);
        assert_eq!(parsed["snp"], measurements["snp"]);
        manifest
    });
    assert!(manifests[0] == manifests[1]);
}
