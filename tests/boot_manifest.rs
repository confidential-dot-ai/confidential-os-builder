use std::path::Path;

use assert_cmd::assert::Assert;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PROOF_SCHEMA_VECTORS: &str = include_str!("fixtures/attestation-spec/proof-schemas.json");
const VECTORS_SHA256: &str = "4760ca50286cc5c68af8ebff6216ac6d1948a4e5f929ef93b4e0a2072090d067";
const PINNED_BOOT_MANIFEST_CASES: usize = 5;
const BOOT_MANIFEST_SCHEMA: &str =
    include_str!("fixtures/attestation-spec/boot-manifest.schema.json");
const OUTPUT: &str = "boot-manifest.json";
const MEASUREMENTS: &str = "measurements.json";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const BOOT_TA_SHA256: &str = "b0149fe4f31d38888c6a76c28fa553da93237f19ebd585fd2447a065515493b5";
const BOOT_WORKER_SHA256: &str = "313332676d75d57927369d3fec71549b38f3b01b34895bc17d6afa01bf51a959";
const FLAGS: &[(&str, &str)] = &[
    ("--name", "/name"),
    ("--version", "/version"),
    ("--source-repo", "/source/repo"),
    ("--source-commit", "/source/commit"),
    ("--kernel-version", "/kernel_version"),
    ("--nvidia-driver-version", "/nvidia_driver_version"),
];

fn measurements_of(manifest: &Value) -> Value {
    json!({"tdx": manifest["tdx"], "snp": manifest["snp"]})
}

/// Passes each field of `manifest` that is present as a flag, and `measurements` as the measurements file.
fn confos_boot_manifest(manifest: &Value, measurements: &Value, dir: &Path) -> Assert {
    let measurements_file = dir.join(MEASUREMENTS);
    let bytes = serde_json::to_vec(measurements).unwrap();
    std::fs::write(&measurements_file, bytes).unwrap();
    let mut command = assert_cmd::Command::cargo_bin("confos").unwrap();
    command.arg("boot-manifest");
    for (flag, pointer) in FLAGS {
        if let Some(value) = manifest.pointer(pointer) {
            command.arg(flag).arg(value.as_str().unwrap());
        }
    }
    command.arg("--measurements").arg(&measurements_file);
    command.arg(dir.join(OUTPUT)).assert()
}

fn written(manifest: &Value) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let measurements = measurements_of(manifest);
    confos_boot_manifest(manifest, &measurements, dir.path()).success();
    std::fs::read(dir.path().join(OUTPUT)).unwrap()
}

fn file_names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap().map(Result::unwrap);
    let names = entries.map(|e| e.file_name().into_string().unwrap());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

fn assert_refused_without_output(manifest: &Value, measurements: &Value, label: &str) {
    let dir = tempfile::tempdir().unwrap();
    confos_boot_manifest(manifest, measurements, dir.path()).failure();
    assert_eq!(file_names(dir.path()), [MEASUREMENTS], "{label}");
}

fn boot_ta() -> Value {
    let hex = "0f".repeat(48);
    json!({
        "schema": "confos.boot-manifest/v1",
        "name": "boot-ta",
        "version": "v0.11.0",
        "source": {
            "repo": "github.com/confidential-dot-ai/confidential-os-builder",
            "commit": COMMIT
        },
        "kernel_version": "6.18.2",
        "tdx": {"mrtd": hex, "rtmr1": hex, "rtmr2": hex},
        "snp": {"measurements": [hex, hex]}
    })
}

fn boot_worker() -> Value {
    let mut manifest = boot_ta();
    manifest["name"] = json!("boot-worker");
    manifest["nvidia_driver_version"] = json!("580.95.05");
    manifest
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn spec_cases() -> Vec<Value> {
    let vectors: Value = serde_json::from_str(PROOF_SCHEMA_VECTORS).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    let is_boot_manifest = |case: &&Value| case["schema"] == "boot-manifest.schema.json";
    cases.iter().filter(is_boot_manifest).cloned().collect()
}

#[test]
fn pinned_vectors_are_unmodified() {
    let digest = sha256(PROOF_SCHEMA_VECTORS.as_bytes());
    assert_eq!(digest, VECTORS_SHA256);
}

#[test]
fn writes_valid_spec_vectors_exactly_and_refuses_invalid_ones() {
    let cases = spec_cases();
    assert_eq!(cases.len(), PINNED_BOOT_MANIFEST_CASES);
    for case in cases {
        let (name, input) = (case["name"].as_str().unwrap(), &case["input"]);
        if case["expected"].as_bool().unwrap() {
            assert!(
                written(input) == serde_json::to_vec(input).unwrap(),
                "case {name}"
            );
        } else {
            assert_refused_without_output(input, &measurements_of(input), name);
        }
    }
}

#[test]
fn valid_spec_vectors_have_the_pinned_jcs_digests() {
    let cases = spec_cases();
    let input = |name: &str| &cases.iter().find(|c| c["name"] == name).unwrap()["input"];
    assert_eq!(sha256(&written(input("boot-ta"))), BOOT_TA_SHA256);
    assert_eq!(sha256(&written(input("boot-worker"))), BOOT_WORKER_SHA256);
}

#[test]
fn refuses_a_measurements_file_over_one_mib_without_output() {
    let manifest = boot_ta();
    let mut measurements = measurements_of(&manifest);
    let digests = vec![json!("0f".repeat(48)); 11_000];
    measurements["snp"]["measurements"] = json!(digests);
    assert!(serde_json::to_vec(&measurements).unwrap().len() > 1 << 20);
    assert_refused_without_output(&manifest, &measurements, "over 1 MiB");
}

#[test]
fn writes_identical_canonical_bytes_without_a_trailing_newline() {
    let first = written(&boot_worker());
    let parsed: Value = serde_json::from_slice(&first).unwrap();
    assert!(first == written(&boot_worker()));
    assert!(first == serde_json::to_vec(&parsed).unwrap());
    assert_eq!(first.last(), Some(&b'}'));
}

fn sorted<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

fn member_names(object: &Value) -> Vec<&str> {
    sorted(object.as_object().unwrap().keys().map(String::as_str))
}

#[test]
fn boot_ta_writes_the_required_members_and_boot_worker_every_member() {
    let schema: Value = serde_json::from_str(BOOT_MANIFEST_SCHEMA).unwrap();
    let required = schema["required"].as_array().unwrap().iter();
    let required = sorted(required.map(|member| member.as_str().unwrap()));
    let ta: Value = serde_json::from_slice(&written(&boot_ta())).unwrap();
    let worker: Value = serde_json::from_slice(&written(&boot_worker())).unwrap();
    assert_eq!(member_names(&ta), required);
    assert_eq!(member_names(&worker), member_names(&schema["properties"]));
}

#[test]
fn refuses_malformed_fields_without_output() {
    let hex = "0f".repeat(48);
    let refusals = [
        ("unknown image", "/name", json!("boot-gpu")),
        ("boot-ta with a driver", "/name", json!("boot-ta")),
        ("no v", "/version", json!("0.11.0")),
        ("leading zero", "/version", json!("v01.1.0")),
        ("leading zero in patch", "/version", json!("v1.0.01")),
        ("prerelease", "/version", json!("v1.0.0-rc.1")),
        ("two numbers", "/version", json!("v1.2")),
        ("four numbers", "/version", json!("v1.2.3.4")),
        ("39 hex", "/source/commit", json!(&COMMIT[1..])),
        ("41 hex", "/source/commit", json!(format!("{COMMIT}0"))),
        ("uppercase", "/source/commit", json!(COMMIT.to_uppercase())),
        ("one segment", "/source/repo", json!("github.com")),
        ("empty segment", "/source/repo", json!("github.com//repo")),
        ("space", "/source/repo", json!("github.com/owner/my repo")),
        ("path", "/kernel_version", json!("../6.18.2")),
        ("path", "/nvidia_driver_version", json!("580/../x")),
        ("uppercase", "/tdx/mrtd", json!(hex.to_uppercase())),
        ("94 hex", "/tdx/rtmr1", json!(&hex[2..])),
        ("not hex", "/tdx/rtmr2", json!("g".repeat(96))),
        ("94 hex", "/snp/measurements/1", json!(&hex[2..])),
        ("none", "/snp/measurements", json!([])),
        (
            "rtmr0",
            "/tdx",
            json!({"mrtd": hex, "rtmr0": hex, "rtmr1": hex, "rtmr2": hex}),
        ),
        (
            "extra",
            "/snp",
            json!({"measurements": [hex], "extra": hex}),
        ),
        ("TDX array", "/tdx", json!([hex, hex, hex])),
        ("SNP array", "/snp", json!([[hex]])),
    ];
    for (label, pointer, value) in refusals {
        let mut manifest = boot_worker();
        *manifest.pointer_mut(pointer).unwrap() = value;
        assert_refused_without_output(&manifest, &measurements_of(&manifest), label);
    }
}

#[test]
fn refuses_measurements_that_boot_measure_does_not_write() {
    let manifest = boot_ta();
    let (tdx, snp) = (&manifest["tdx"], &manifest["snp"]);
    assert_refused_without_output(&manifest, &json!([tdx, snp]), "array");
    let extra = json!({"tdx": tdx, "snp": snp, "extra": snp});
    assert_refused_without_output(&manifest, &extra, "unknown member");
}

#[test]
fn keeps_an_existing_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(OUTPUT), b"existing").unwrap();
    let manifest = boot_ta();
    let measurements = measurements_of(&manifest);
    confos_boot_manifest(&manifest, &measurements, dir.path()).failure();
    assert_eq!(std::fs::read(dir.path().join(OUTPUT)).unwrap(), b"existing");
    assert_eq!(file_names(dir.path()), [OUTPUT, MEASUREMENTS]);
}
