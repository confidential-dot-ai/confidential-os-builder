use assert_cmd::Command;
use clap::{Args, FromArgMatches};
use confos::{BuildArgs, RunArgs};
use std::os::unix::fs::PermissionsExt;

fn run_output(smp_counts: &[u32]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let manifest = serde_json::json!({
        "version": confos::manifest::MANIFEST_VERSION,
        "build": {"timestamp": "2026-01-01T00:00:00Z", "memory": "2G", "format": "raw", "platform": "snp"},
        "inputs": {
            "initrd": {"path": "initrd.cpio.gz", "sha256": ""},
            "firmware": {"path": "OVMF.fd", "sha256": ""},
            "base_image": {"path": "base.raw", "sha256": ""}
        },
        "outputs": {
            "disk_image": {"path": "disk.raw", "sha256": ""},
            "uki": {"path": "uki.efi", "sha256": ""}
        },
        "snp_variants": smp_counts.iter().map(|smp| serde_json::json!({
            "smp": smp,
            "igvm": {"path": format!("guest-smp{smp}.igvm"), "sha256": ""},
            "measurement": {"snp_launch_digest": format!("digest{smp}"), "algorithm": "sha384", "page_count": 1, "vmsa_count": smp}
        })).collect::<Vec<_>>()
    });
    std::fs::write(dir.path().join("manifest.json"), manifest.to_string()).unwrap();
    for artifact in ["disk.raw", "uki.efi", "OVMF.fd"] {
        std::fs::write(dir.path().join(artifact), []).unwrap();
    }
    dir
}

fn non_snp_qemu_stub(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("qemu-stub");
    std::fs::write(
        &path,
        r#"#!/bin/sh
if [ "$1" = "-object" ] && [ "$2" = "help" ]; then
    exit 0
fi
printf '%s\n' "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn test_run_smp_override_on_fallback_tier() {
    for counts in [vec![], vec![2, 4, 8, 16]] {
        let dir = run_output(&counts);
        Command::cargo_bin("confos")
            .unwrap()
            .arg("run")
            .arg(dir.path())
            .arg("--qemu-bin")
            .arg(non_snp_qemu_stub(dir.path()))
            .args(["--smp", "3"])
            .assert()
            .success()
            .stdout(predicates::str::contains("-smp\n3\n"))
            .stdout(predicates::str::contains("Launch digest:").count(0));
    }
}

#[test]
fn test_run_default_smp_on_fallback_tier() {
    for (counts, expected) in [(vec![], "2"), (vec![4, 2, 8, 16], "4")] {
        let dir = run_output(&counts);
        Command::cargo_bin("confos")
            .unwrap()
            .arg("run")
            .arg(dir.path())
            .arg("--qemu-bin")
            .arg(non_snp_qemu_stub(dir.path()))
            .assert()
            .success()
            .stdout(predicates::str::contains(format!("-smp\n{expected}\n")))
            .stdout(predicates::str::contains("Launch digest:").count(0));
    }
}

#[test]
fn test_run_smp_parser_range() {
    for valid in ["1", "8", "1024"] {
        assert_eq!(
            parse_run_args(&["run", "--smp", valid]).unwrap().smp,
            Some(valid.parse().unwrap())
        );
    }
    for invalid in ["0", "1025", "-1", "not-a-number"] {
        assert!(parse_run_args(&["run", "--smp", invalid]).is_err());
    }
}

#[test]
fn test_run_help_shows_smp() {
    Command::cargo_bin("confos")
        .unwrap()
        .args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--smp"));
}

fn parse_run_args(args: &[&str]) -> Result<RunArgs, clap::Error> {
    let matches = RunArgs::augment_args(clap::Command::new("run")).try_get_matches_from(args)?;
    RunArgs::from_arg_matches(&matches)
}

#[test]
fn test_run_cdrom_is_repeatable() {
    let args = parse_run_args(&["run", "--cdrom", "op.iso", "--cdrom", "cidata.iso"]).unwrap();
    assert_eq!(
        args.cdroms,
        [
            std::path::PathBuf::from("op.iso"),
            std::path::PathBuf::from("cidata.iso")
        ]
    );
}

#[test]
fn test_run_help_shows_cdrom() {
    Command::cargo_bin("confos")
        .unwrap()
        .args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--cdrom"));
}

#[test]
fn test_run_missing_cdrom_fails_before_qemu_probe() {
    let dir = run_output(&[]);
    let media = dir.path().join("missing.iso");
    Command::cargo_bin("confos")
        .unwrap()
        .arg("run")
        .arg(dir.path())
        .arg("--cdrom")
        .arg(&media)
        .args(["--qemu-bin", "/nonexistent/qemu"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "cdrom must be an existing regular file",
        ));
}

#[test]
fn test_run_host_data_parser() {
    let args = parse_run_args(&["run", "--host-data", &"ab".repeat(32)]).unwrap();
    assert_eq!(args.host_data, Some([0xab; 32]));
    for invalid in [
        "a".repeat(63),
        "a".repeat(65),
        "AB".repeat(32),
        "g".repeat(64),
        "é".repeat(32),
    ] {
        let err = parse_run_args(&["run", "--host-data", &invalid])
            .err()
            .unwrap();
        assert!(err
            .to_string()
            .contains("exactly 64 lowercase hex characters"));
    }
}

#[test]
fn test_run_help_shows_host_data() {
    Command::cargo_bin("confos")
        .unwrap()
        .args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--host-data"));
}

#[test]
fn test_help_shows_subcommands() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("build"))
        .stdout(predicates::str::contains("run"));
}

#[test]
fn test_run_requires_dir() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["run"]).assert().failure();
}

#[test]
fn test_run_accepts_dir() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["run", "/tmp/nonexistent"]).assert().failure();
}

#[test]
fn test_help_shows_run_subcommand() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("run"));
}

#[test]
fn test_cloud_init_requires_dir() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["cloud-init"]).assert().failure();
}

#[test]
fn test_build_help() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("output"))
        .stdout(predicates::str::contains("firmware"));
}

#[test]
fn test_build_skip_igvm_flag() {
    // --skip-igvm survives as a deprecated alias for --platform tdx;
    // verify it still shows up in --help.
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("skip-igvm"))
        .stdout(predicates::str::contains("cloud-init"));
}

#[test]
fn test_build_platform_flag_documented() {
    // --platform replaces --skip-igvm; check it documents the three
    // expected values.
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--platform"))
        .stdout(predicates::str::contains("snp"))
        .stdout(predicates::str::contains("tdx"))
        .stdout(predicates::str::contains("both"));
}

#[test]
fn test_build_rejects_skip_igvm_with_explicit_platform() {
    // The deprecated alias is rejected when combined with an explicit
    // --platform (other than the default) so silent ambiguity is
    // impossible. We exercise the --help path indirectly here — the
    // actual rejection happens at run-time in commands::build::disk, so
    // assert it via a build invocation that fails fast on mkosi.
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--platform", "snp", "--skip-igvm"])
        .assert()
        .failure();
}

#[test]
fn test_build_root_disk_rejects_launch_flags() {
    for flag in [
        &["--platform", "snp"][..],
        &["--skip-igvm"],
        &["--memory", "8G"],
        &["--smp", "4"],
    ] {
        let cli = [&["build", "--root-disk"][..], flag].concat();
        let Err(error) = parse_build_args(&cli) else {
            panic!("--root-disk accepted {flag:?}");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(error.to_string().contains(flag[0]), "{error}");
    }
}

#[test]
fn test_build_root_disk_conflicts_with_no_env_backed_flag() {
    let mut cmd = BuildArgs::augment_args(clap::Command::new("build"));
    cmd.build();
    let root_disk = cmd
        .get_arguments()
        .find(|a| a.get_id() == "root_disk")
        .unwrap();
    for arg in cmd.get_arg_conflicts_with(root_disk) {
        assert_eq!(arg.get_env(), None, "conflicts with {}", arg.get_id());
    }
}

#[test]
fn test_build_root_disk_accepts_content_kernel_and_firmware_flags() {
    let args = parse_build_args(&[
        "build",
        "ta",
        "--root-disk",
        "--cloud-init",
        "user-data",
        "--extra",
        "extra",
        "--package",
        "curl",
        "--script",
        "postinst",
        "--profile",
        "attest",
        "--profile-dir",
        "ta",
        "--sync-input",
        "c8s-ref=abc",
        "--kernel-config-fragment",
        "c8s.config",
        "--firmware",
        "OVMF.fd",
        "--tdx-firmware",
        "OVMF.tdx.fd",
    ])
    .unwrap();
    assert!(args.root_disk);
}

fn parse_build_args(args: &[&str]) -> Result<BuildArgs, clap::Error> {
    let matches =
        BuildArgs::augment_args(clap::Command::new("build")).try_get_matches_from(args)?;
    BuildArgs::from_arg_matches(&matches)
}

#[test]
fn test_build_name_is_one_directory_name_other_than_the_kernel_cache() {
    for name in ["ta", "ta.v2", "kernels", "kernel.v2"] {
        let args = parse_build_args(&["build", name]).unwrap();
        assert_eq!(args.name, std::path::Path::new(name));
    }
    assert_eq!(
        parse_build_args(&["build"]).unwrap().name,
        std::path::Path::new("base")
    );
    for name in [
        "/tmp/x", "../x", "a/b", ".", "..", "./ta", "ta/", "ta/.", "",
    ] {
        let error = parse_build_args(&["build", name]).err();
        assert!(error.is_some(), "{name:?} accepted");
    }
    let Err(error) = parse_build_args(&["build", "kernel"]) else {
        panic!("kernel accepted");
    };
    assert!(error.to_string().contains("kernel cache"), "{error}");
}

/// `confos build --root-disk` in `checkout` with no tools on PATH, so it fails before mkosi runs.
fn failed_root_disk_build(
    checkout: &std::path::Path,
    args: &[&std::ffi::OsStr],
) -> assert_cmd::assert::Assert {
    let no_tools = tempfile::tempdir().unwrap();
    Command::cargo_bin("confos")
        .unwrap()
        .current_dir(checkout)
        .env("PATH", no_tools.path())
        .args(["build", "--root-disk"])
        .args(args)
        .assert()
        .failure()
}

#[test]
fn test_build_refuses_while_an_unfinished_build_staging_remains() {
    let checkout = tempfile::tempdir().unwrap();
    let leftover = checkout.path().join("mkosi/base/mkosi.local/leftover");
    std::fs::create_dir_all(leftover.parent().unwrap()).unwrap();
    std::fs::write(&leftover, "").unwrap();
    let marker = checkout.path().join(".confos-build-staged");
    std::fs::write(&marker, "").unwrap();
    failed_root_disk_build(checkout.path(), &[])
        .stderr(predicates::str::contains(
            "pgrep -af 'mkosi|systemd-nspawn|systemd-repart|confos'",
        ))
        .stderr(predicates::str::contains(
            "sudo rm -rf mkosi/base/mkosi.local .confos-build-staged",
        ));
    assert!(leftover.exists() && marker.exists());
}

#[test]
fn test_failed_build_removes_its_staging_and_marker() {
    let checkout = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    std::fs::write(extra.path().join("f"), "").unwrap();
    failed_root_disk_build(
        checkout.path(),
        &["--extra".as_ref(), extra.path().as_os_str()],
    )
    .stderr(predicates::str::contains("mkosi"));
    assert!(!checkout.path().join("mkosi/base/mkosi.local").exists());
    assert!(!checkout.path().join(".confos-build-staged").exists());
}

#[test]
fn test_build_whose_clean_up_fails_keeps_its_marker() {
    let checkout = tempfile::tempdir().unwrap();
    let not_a_dir = checkout.path().join("mkosi/base/mkosi.local");
    std::fs::create_dir_all(not_a_dir.parent().unwrap()).unwrap();
    std::fs::write(&not_a_dir, "").unwrap();
    failed_root_disk_build(checkout.path(), &[]);
    assert!(checkout.path().join(".confos-build-staged").exists());
    failed_root_disk_build(checkout.path(), &[]).stderr(predicates::str::contains("sudo rm -rf"));
}

#[test]
fn test_run_port_forward_flag() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("port-forward"));
}

#[test]
fn test_run_help_shows_scratch() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["run", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--scratch"));
}

// --- push command tests ---

#[test]
fn test_push_help() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["push", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("registry"))
        .stdout(predicates::str::contains("tag"));
}

#[test]
fn test_push_requires_dir() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["push"]).assert().failure();
}

const FAKE_MANIFEST: &str = r#"{"schemaVersion":2}"#;

/// A push dir plus a fake `oras` that logs its args to `args` and writes
/// FAKE_MANIFEST to any `--export-manifest` path before exiting with `code`.
fn fake_oras_push(code: i32) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    let image = root.path().join("image");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&image).unwrap();
    std::fs::write(image.join("disk.raw"), b"disk").unwrap();
    std::fs::write(image.join("manifest.json"), b"{}").unwrap();
    let oras = bin.join("oras");
    std::fs::write(
        &oras,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > '{args}'
while [ $# -gt 0 ]; do
    if [ "$1" = --export-manifest ]; then printf '%s' '{FAKE_MANIFEST}' > "$2"; fi
    shift
done
exit {code}
"#,
            args = root.path().join("args").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&oras, std::fs::Permissions::from_mode(0o755)).unwrap();
    root
}

fn confos_push(
    root: &std::path::Path,
    cdi: bool,
    digest_file: Option<&std::path::Path>,
) -> assert_cmd::assert::Assert {
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.env("PATH", path)
        .arg("push")
        .arg(root.join("image"))
        .args(["--registry", "registry.test/confos", "--tag", "t"]);
    if cdi {
        cmd.arg("--cdi");
    }
    if let Some(digest_file) = digest_file {
        cmd.arg("--digest-file").arg(digest_file);
    }
    cmd.assert()
}

fn oras_args(root: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(root.join("args"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn test_push_digest_file_holds_exported_manifest_digest() {
    use sha2::Digest;
    let expected = format!(
        "sha256:{}\n",
        hex::encode(sha2::Sha256::digest(FAKE_MANIFEST))
    );
    for cdi in [false, true] {
        let root = fake_oras_push(0);
        confos_push(root.path(), cdi, None).success();
        let plain = oras_args(root.path());

        let digest_file = root.path().join("digest");
        confos_push(root.path(), cdi, Some(&digest_file)).success();
        assert_eq!(std::fs::read_to_string(&digest_file).unwrap(), expected);
        let exported = oras_args(root.path());
        assert_eq!(exported[exported.len() - 2], "--export-manifest");
        if !cdi {
            // CDI args carry random temp file names; the default ones are fixed.
            assert_eq!(exported[..exported.len() - 2], plain[..]);
        }
    }
}

#[test]
fn test_push_without_digest_file_passes_unchanged_oras_args() {
    let root = fake_oras_push(0);
    confos_push(root.path(), false, None).success();
    assert_eq!(
        oras_args(root.path()),
        [
            "push",
            "registry.test/confos:t",
            "--artifact-type",
            "application/vnd.confos.image.v1",
            "disk.raw",
            "manifest.json"
        ]
    );
    let root = fake_oras_push(0);
    confos_push(root.path(), true, None).success();
    let args = oras_args(root.path());
    assert_eq!(args.len(), 5, "{args:?}");
    assert_eq!(args[..3], ["push", "registry.test/confos:t", "--config"]);
}

#[test]
fn test_push_failure_leaves_no_digest_file() {
    for cdi in [false, true] {
        let root = fake_oras_push(1);
        let digest_file = root.path().join("digest");
        confos_push(root.path(), cdi, Some(&digest_file)).failure();
        assert!(!digest_file.exists());
    }
}

#[test]
fn test_push_unwritable_digest_file_is_an_error() {
    let root = fake_oras_push(0);
    let digest_file = root.path().join("missing-dir/digest");
    confos_push(root.path(), false, Some(&digest_file))
        .failure()
        .stderr(predicates::str::contains(digest_file.display().to_string()));
}

// --- pull command tests ---

#[test]
fn test_pull_help() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["pull", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("registry"))
        .stdout(predicates::str::contains("tag"));
}

#[test]
fn test_pull_requires_name() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["pull"]).assert().failure();
}

// --- igvm command tests ---

#[test]
fn test_igvm_help() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["igvm", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("smp"))
        .stdout(predicates::str::contains("firmware"));
}

#[test]
fn test_igvm_requires_dir_and_smp() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["igvm"]).assert().failure();
}

// --- kernel command tests ---

#[test]
fn test_kernel_help() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["kernel", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("force"))
        .stdout(predicates::str::contains("kernel-config-fragment"))
        .stdout(predicates::str::contains("output"));
}

// --- build command validation tests ---

#[test]
fn test_build_rejects_invalid_memory() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--memory", "4GB", "--skip-igvm"])
        .assert()
        .failure();
}

#[test]
fn test_build_name_argument() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("[NAME]"))
        .stdout(predicates::str::contains("--smp"))
        .stdout(predicates::str::contains("--memory"));
}

#[test]
fn test_build_extra_flag() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--extra"))
        .stdout(predicates::str::contains("-e"));
}

#[test]
fn test_build_package_flag() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--package"))
        .stdout(predicates::str::contains("-p,"));
}

#[test]
fn test_build_script_flag() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--script"))
        .stdout(predicates::str::contains("-s,"));
}

#[test]
fn test_build_out_of_tree_profile_flags() {
    let mut cmd = Command::cargo_bin("confos").unwrap();
    cmd.args(["build", "--help"])
        .assert()
        .success()
        .stdout(predicates::str::contains("--profile-dir"))
        .stdout(predicates::str::contains("<DIR>"))
        .stdout(predicates::str::contains("--sync-input"))
        .stdout(predicates::str::contains("<NAME=VALUE>"));
}
