use std::path::{Path, PathBuf};

mod disk;
mod root_disk;
mod staging;

use crate::{manifest, BuildArgs};

pub fn run(args: &BuildArgs) -> anyhow::Result<()> {
    if args.root_disk {
        return root_disk::build_root_disk(args);
    }
    disk::build_disk(args)
}

/// The base image's mkosi config dir, with its `mkosi.output/` created.
fn base_config_dir() -> anyhow::Result<PathBuf> {
    let mkosi_dir = PathBuf::from("mkosi/base");
    if !mkosi_dir.exists() {
        anyhow::bail!("mkosi config dir not found: {}", mkosi_dir.display());
    }
    // mkosi v27 writes artifacts to mkosi.output/ only if it exists.
    fs_err::create_dir_all(mkosi_dir.join("mkosi.output"))?;
    Ok(mkosi_dir)
}

/// The mkosi arguments that shape the image content, the same for both builds.
fn image_content_args(args: &BuildArgs, profiles: &[String]) -> anyhow::Result<Vec<String>> {
    let mut content = Vec::new();
    for pkg in &args.package {
        content.push(format!("--package={pkg}"));
    }
    if let Some(ref script) = args.script {
        // mkosi resolves --postinst-script relative to --directory.
        let canonical = script.canonicalize()?;
        content.push(format!("--postinst-script={}", canonical.display()));
        content.push("--with-network=yes".to_string());
    }
    for profile in profiles {
        content.push(format!("--profile={profile}"));
    }
    Ok(content)
}

/// mkosi arguments for the verity disk, whose UKI carries `initrd`.
fn disk_image_mkosi_args(mkosi_dir: &Path, initrd: &Path, content: Vec<String>) -> Vec<String> {
    let mut mkosi_args = forced_build_args(mkosi_dir);
    mkosi_args.extend([
        "--initrd".to_string(),
        initrd.to_string_lossy().into_owned(),
    ]);
    mkosi_args.extend(content);
    mkosi_args
}

/// mkosi arguments that rebuild the config in `mkosi_dir`, replacing its previous output.
fn forced_build_args(mkosi_dir: &Path) -> Vec<String> {
    vec![
        "--directory".to_string(),
        mkosi_dir.to_string_lossy().into_owned(),
        "--force".to_string(),
    ]
}

/// Return the SHA-256 recorded for `filename` in a sha256sum-compatible file.
fn checksum_for_file(contents: &[u8], filename: &str) -> anyhow::Result<String> {
    let contents = std::str::from_utf8(contents)
        .map_err(|e| anyhow::anyhow!("checksum file is not valid UTF-8: {e}"))?;
    let mut found = None;

    for line in contents.lines() {
        let Some((checksum, recorded_name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let recorded_name = recorded_name
            .trim_start()
            .strip_prefix('*')
            .unwrap_or(recorded_name.trim_start());
        if recorded_name != filename {
            continue;
        }
        if checksum.len() != 64 || !checksum.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("invalid SHA-256 for {filename} in checksum file: {checksum:?}");
        }
        if found.is_some() {
            anyhow::bail!("duplicate checksum entries for {filename}");
        }
        found = Some(checksum.to_ascii_lowercase());
    }

    found.ok_or_else(|| anyhow::anyhow!("checksum for {filename} not found in checksum file"))
}

fn human_size(path: &Path) -> anyhow::Result<String> {
    let bytes = fs_err::metadata(path)?.len();
    Ok(humansize::format_size(bytes, humansize::BINARY))
}

// Per-profile fetchers live in bin/confos-fetch-<NAME> shell scripts; the
// `make build-<NAME>` Makefile targets chain fetch + build. Keeping this Rust
// code unaware of registries and pinned digests means the confos CLI stays
// focused on the image-build pipeline.

/// Copy the mkosi initrd and remove its gzip timestamp before measuring it.
fn prepare_initrd(output: &Path, mkosi_initrd: &Path) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let normalized = output.join("initrd.img");
    fs_err::copy(mkosi_initrd, &normalized)?;
    // The copy inherits mkosi's mode, which may be read-only.
    fs_err::set_permissions(&normalized, std::fs::Permissions::from_mode(0o644))?;
    zero_gzip_mtime(&normalized)?;
    Ok(normalized.canonicalize()?)
}

/// Zero the MTIME field of the gzip member at the start of `path`.
///
/// mkosi's `CompressOutput=gzip` stamps the compression wall-clock time into
/// bytes 4..8 of the gzip header (`SourceDateEpoch=0` does not reach gzip,
/// which has no SOURCE_DATE_EPOCH support). Those four bytes are the only
/// non-deterministic bytes in the mkosi initrd, and they cascade into the
/// UKI, the disk image, every SNP launch digest, and RTMR[1]/RTMR[2] — so
/// consecutive builds of identical content would publish different reference
/// measurements. MTIME=0 is defined by RFC 1952 as "no timestamp available";
/// the kernel's initramfs unpacker never reads it.
fn zero_gzip_mtime(path: &Path) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = fs_err::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let mut header = [0u8; 4];
    file.read_exact(&mut header)?;
    // ID1=0x1f ID2=0x8b (gzip magic), CM=8 (deflate) per RFC 1952
    if header[0..3] != [0x1f, 0x8b, 0x08] {
        anyhow::bail!(
            "expected a gzip (deflate) member at the start of {}, found {:02x?} — \
             cannot normalize initrd MTIME for reproducible builds",
            path.display(),
            &header[0..3],
        );
    }
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&[0u8; 4])?;
    Ok(())
}

/// The kernel's reproduction inputs as the image manifest records them.
fn image_kernel_inputs(kernel: &crate::kernel::manifest::KernelManifest) -> manifest::KernelInputs {
    let inputs = &kernel.inputs;
    manifest::KernelInputs {
        linux_version: kernel.linux_version.clone(),
        vmlinuz_sha256: kernel.outputs.vmlinuz_sha256.clone(),
        required_config_sha256: inputs.required_config_sha256.clone(),
        hardening_config_sha256: inputs.hardening_config_sha256.clone(),
        kernel_extra_config_sha256: inputs.kernel_extra_config_sha256.clone(),
        snapshot_config_sha256: inputs.snapshot_config_sha256.clone(),
        module_signing_cert_sha256: inputs.module_signing_cert_sha256.clone(),
        randstruct_seed_sha256: inputs.randstruct_seed_sha256.clone(),
        trusted_dsdt_sha256: inputs.trusted_dsdt_sha256.clone(),
        trusted_aml_patch_sha256: inputs.trusted_aml_patch_sha256.clone(),
        snp_mr_patch_sha256: Some(inputs.snp_mr_patch_sha256.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    const ROOT_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const DISK_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn build_args(cli: &[&str]) -> BuildArgs {
        use clap::{Args, FromArgMatches};
        let matches = BuildArgs::augment_args(clap::Command::new("build"))
            .try_get_matches_from(cli)
            .unwrap();
        BuildArgs::from_arg_matches(&matches).unwrap()
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn image_content_args_pass_packages_script_and_profiles_in_order() {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("postinst");
        fs_err::write(&script, "").unwrap();
        let canonical = script.canonicalize().unwrap();
        let script = script.to_str().unwrap();
        let args = build_args(&["build", "--package", "a,b", "--script", script]);
        let content = image_content_args(&args, &strings(&["attest", "ta"])).unwrap();
        let postinst = format!("--postinst-script={}", canonical.display());
        let expected = [
            "--package=a",
            "--package=b",
            &postinst,
            "--with-network=yes",
            "--profile=attest",
            "--profile=ta",
        ];
        assert_eq!(content, strings(&expected));
    }

    #[test]
    fn disk_image_mkosi_args_build_the_disk_around_the_initrd() {
        let content = strings(&["--package=a", "--profile=attest"]);
        let args =
            disk_image_mkosi_args(Path::new("mkosi/base"), Path::new("/o/initrd.img"), content);
        let expected = [
            "--directory",
            "mkosi/base",
            "--force",
            "--initrd",
            "/o/initrd.img",
            "--package=a",
            "--profile=attest",
        ];
        assert_eq!(args, strings(&expected));
    }

    #[test]
    fn the_image_manifest_records_the_kernel_patches() {
        let kernel: crate::kernel::manifest::KernelManifest =
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "linux_version": "6.18.49",
                "inputs": {
                    "linux_version": "6.18.49",
                    "tarball_sha256": "a",
                    "required_config_sha256": "b",
                    "hardening_config_sha256": "c",
                    "snapshot_config_sha256": "d",
                    "trusted_dsdt_sha256": "e",
                    "trusted_aml_patch_sha256": "f",
                    "snp_mr_patch_sha256": "g",
                    "tools_tree_digest": "h",
                },
                "outputs": { "vmlinuz_sha256": "i" },
                "built_at": "t",
            }))
            .unwrap();
        let recorded = image_kernel_inputs(&kernel);
        assert_eq!(recorded.trusted_dsdt_sha256, "e");
        assert_eq!(recorded.trusted_aml_patch_sha256, "f");
        assert_eq!(recorded.snp_mr_patch_sha256.as_deref(), Some("g"));
    }

    #[test]
    fn checksum_for_file_selects_image_raw_by_name() {
        let sums = format!("{ROOT_HASH}  image.roothash\n{DISK_HASH}  image.raw\n");
        assert_eq!(
            checksum_for_file(sums.as_bytes(), "image.raw").unwrap(),
            DISK_HASH
        );
    }

    #[test]
    fn checksum_for_file_accepts_binary_marker() {
        let sums = format!("{DISK_HASH} *image.raw\n");
        assert_eq!(
            checksum_for_file(sums.as_bytes(), "image.raw").unwrap(),
            DISK_HASH
        );
    }

    #[test]
    fn checksum_for_file_rejects_missing_image_raw() {
        let sums = format!("{ROOT_HASH}  image.roothash\n");
        assert!(checksum_for_file(sums.as_bytes(), "image.raw")
            .unwrap_err()
            .to_string()
            .contains("image.raw not found"));
    }

    #[test]
    fn checksum_for_file_rejects_invalid_image_raw_hash() {
        assert!(checksum_for_file(b"not-a-hash  image.raw\n", "image.raw")
            .unwrap_err()
            .to_string()
            .contains("invalid SHA-256 for image.raw"));
    }

    #[test]
    fn checksum_for_file_rejects_duplicate_image_raw_entries() {
        let sums = format!("{DISK_HASH}  image.raw\n{ROOT_HASH}  image.raw\n");
        assert!(checksum_for_file(sums.as_bytes(), "image.raw")
            .unwrap_err()
            .to_string()
            .contains("duplicate checksum entries"));
    }

    fn gzip_with_mtime(payload: &[u8], mtime: u32) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::GzBuilder::new()
            .mtime(mtime)
            .write(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn zero_gzip_mtime_zeroes_only_the_mtime_field() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("initrd.img");
        let original = gzip_with_mtime(b"initrd payload", 0x6a54_4bad);
        fs_err::write(&path, &original).unwrap();

        zero_gzip_mtime(&path).unwrap();

        let patched = fs_err::read(&path).unwrap();
        let mut expected = original.clone();
        expected[4..8].fill(0);
        assert_eq!(patched, expected);
        // the member must still decompress to the same payload
        let mut out = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(patched.as_slice()),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"initrd payload");
    }

    #[test]
    fn zero_gzip_mtime_makes_time_shifted_archives_identical() {
        // The regression this guards: identical payloads compressed at
        // different wall-clock times produce different bytes until the
        // MTIME field is normalized.
        let a = gzip_with_mtime(b"same initrd", 0x6a54_4bad);
        let b = gzip_with_mtime(b"same initrd", 0x6a54_4c30);
        assert_ne!(a, b);

        let dir = TempDir::new().unwrap();
        let pa = dir.path().join("a");
        let pb = dir.path().join("b");
        fs_err::write(&pa, &a).unwrap();
        fs_err::write(&pb, &b).unwrap();
        zero_gzip_mtime(&pa).unwrap();
        zero_gzip_mtime(&pb).unwrap();

        assert_eq!(fs_err::read(&pa).unwrap(), fs_err::read(&pb).unwrap());
    }

    #[test]
    fn zero_gzip_mtime_rejects_non_gzip_data() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("not-gzip");
        fs_err::write(&path, b"070701-plain-cpio-not-gzip").unwrap();
        assert!(zero_gzip_mtime(&path).is_err());
    }

    #[test]
    fn prepare_initrd_preserves_payload_and_source() {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("mkosi.cpio.gz");
        let original = gzip_with_mtime(b"measured initramfs contents", 1234);
        fs_err::write(&source, &original).unwrap();
        // mkosi may leave its output read-only; the copy must still be patched.
        fs_err::set_permissions(&source, std::fs::Permissions::from_mode(0o444)).unwrap();
        let normalized = prepare_initrd(dir.path(), &source).unwrap();
        assert_eq!(fs_err::read(&source).unwrap(), original);
        let data = fs_err::read(normalized).unwrap();
        assert_eq!(&data[4..8], &[0; 4]);
        let mut payload = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(data.as_slice()),
            &mut payload,
        )
        .unwrap();
        assert_eq!(payload, b"measured initramfs contents");
    }
}
