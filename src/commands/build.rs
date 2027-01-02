use std::path::{Path, PathBuf};

mod root_disk;
mod staging;

use crate::{igvm, manifest, qemu, tools, BuildArgs, BuildPlatform};
use staging::{stage_build, stage_kernel};

pub fn run(args: &BuildArgs) -> anyhow::Result<()> {
    if args.root_disk {
        return root_disk::build_root_disk(args);
    }
    tracing::info!("building base image with dm-verity + UKI");

    // Resolve the requested platform set. --skip-igvm is the historical
    // way to ask for "no SNP measurement", which now corresponds to
    // `--platform tdx`. Honour it for back-compat with shell wrappers,
    // but warn so the operator migrates. Reject conflicting combos to
    // catch typos before a 10-minute build runs.
    let platform = if args.skip_igvm {
        match args.platform {
            // The legacy `--skip-igvm` and the new `--platform tdx` mean
            // the same thing; accept the combo silently as redundant
            // rather than rejecting it as a "conflict" — operators
            // migrating their wrapper scripts get a smooth path that
            // accepts both spellings.
            BuildPlatform::Tdx | BuildPlatform::Both => {}
            BuildPlatform::Snp => anyhow::bail!(
                "--skip-igvm with --platform snp is incoherent (skip-igvm \
                 produces no SNP launch digest, but --platform snp asks for one). \
                 Drop one of the flags."
            ),
        }
        eprintln!(
            "warning: --skip-igvm is deprecated; use `--platform tdx` instead. \
             treating this build as `--platform tdx`."
        );
        BuildPlatform::Tdx
    } else {
        args.platform
    };

    // SNP firmware: required only when building SNP variants. Must be
    // confos's edk2 build with IgvmHobArea — Ubuntu's stock OVMF does not
    // have that region and IGVM construction fails on it.
    let snp_firmware = if platform.needs_snp() {
        let fw = args.firmware.clone();
        if !fw.exists() {
            anyhow::bail!(
                "SNP firmware not found: {} (--firmware). Pass `--platform tdx` to build without SNP measurement.",
                fw.display()
            );
        }
        Some(fw)
    } else {
        None
    };

    // TDX firmware: required only when computing TDX measurements. Must
    // be an OVMF build with TDVF code paths (Ubuntu's `ovmf` package
    // works). confos's IGVM-aware firmware does NOT include TDVF — a TDX
    // guest booted on it hangs silently in firmware. So we keep two
    // firmware binaries side by side, one per platform.
    let tdx_firmware = if platform.needs_tdx() {
        let fw = args.tdx_firmware.clone();
        if !fw.exists() {
            anyhow::bail!(
                "TDX firmware not found: {} (--tdx-firmware). Needs the unified \
                 Intel TDX build `OVMF.inteltdx.fd` (boots a TD via -bios); \
                 ubuntu's `ovmf` package ships it under /usr/share/ovmf/. If \
                 your distro names it differently (e.g. some builds ship only \
                 OVMF.tdx.fd, which is pflash-style and does NOT -bios-boot), \
                 point --tdx-firmware / CONFOS_TDX_FIRMWARE at a -bios-capable \
                 OVMF.inteltdx.fd.",
                fw.display()
            );
        }
        Some(fw)
    } else {
        None
    };

    // Validate memory format before it reaches QEMU arg interpolation
    qemu::validate_memory(&args.memory)?;

    let staged = stage_build(args)?;
    let output = &staged.output;
    println!("\n=== Step 1/4: Ensuring custom kernel ===");
    let kernel = stage_kernel(&args.kernel_inputs)?;

    // Step 2: Build the verity initrd via mkosi (declarative)
    println!("\n=== Step 2/4: Building verity initrd (mkosi) ===");
    let initrd_dir = PathBuf::from("mkosi/initrd");
    if !initrd_dir.exists() {
        anyhow::bail!("mkosi initrd config not found: {}", initrd_dir.display());
    }
    tools::run_mkosi(&["--directory", &*initrd_dir.to_string_lossy(), "--force"])?;
    let mkosi_initrd = initrd_dir
        .join("mkosi.output/image.cpio.gz")
        .canonicalize()?;

    // AML is built into the measured kernel. Normalize only a copy of the
    // mkosi initrd; its original may be root-owned and must remain untouched.
    let initrd_path = prepare_initrd(output, &mkosi_initrd)?;
    println!(
        "Initrd: {} ({})",
        initrd_path.display(),
        human_size(&initrd_path)?
    );

    // Step 3: Run mkosi — builds disk with verity, UKI with root hash + our initrd + modules
    println!("\n=== Step 3/4: Building image with mkosi (verity + UKI) ===");
    let mkosi_dir = base_config_dir()?;
    let content = image_content_args(args, &staged.profiles)?;
    tools::run_mkosi(&disk_image_mkosi_args(&mkosi_dir, &initrd_path, content))?;

    let mkosi_output = mkosi_dir.join("mkosi.output");
    // Find the split artifacts mkosi produced
    let uki_path = mkosi_output.join("image.efi");
    if !uki_path.exists() {
        anyhow::bail!("UKI .efi not found in mkosi output. Check mkosi build logs.");
    }
    let base_image = mkosi_output.join("image.raw");
    if !base_image.exists() {
        anyhow::bail!("image.raw not found in mkosi output. Check mkosi build logs.");
    }

    // Copy UKI to output
    let output_uki = output.join("uki.efi");
    tools::sudo_mv(&uki_path, &output_uki)?;

    // Read roothash (produced by mkosi SplitArtifacts=roothash)
    let roothash_path = mkosi_output.join("image.roothash");
    if !roothash_path.exists() {
        anyhow::bail!("image.roothash not found — check mkosi.conf has SplitArtifacts=roothash");
    }
    tools::sudo_chmod_readable(&roothash_path)?;
    let roothash = fs_err::read_to_string(&roothash_path)?
        .trim()
        .to_lowercase();
    let valid_lengths = [64, 96, 128]; // SHA-256, SHA-384, SHA-512
    if !valid_lengths.contains(&roothash.len()) || !roothash.chars().all(|c| c.is_ascii_hexdigit())
    {
        anyhow::bail!(
            "invalid roothash from mkosi: {roothash:?} (expected 64/96/128 hex chars, got {})",
            roothash.len()
        );
    }
    fs_err::write(output.join("roothash"), &roothash)?;
    println!("Root hash: {roothash}");
    println!(
        "UKI: {} ({})",
        output_uki.display(),
        human_size(&output_uki)?
    );

    // Read firmware + UKI bytes once per platform; the file reads aren't
    // free on large OVMF builds. SNP and TDX use DIFFERENT firmware
    // binaries (confos-edk2 with IgvmHobArea for SNP, Ubuntu/TDVF-capable
    // for TDX) so we read each independently.
    let snp_fw_bytes_opt = match snp_firmware.as_ref() {
        Some(fw) => Some(fs_err::read(fw)?),
        None => None,
    };
    let tdx_fw_bytes_opt = match tdx_firmware.as_ref() {
        Some(fw) => Some(fs_err::read(fw)?),
        None => None,
    };
    let uki_bytes = fs_err::read(&output_uki)?;

    // Step 4: Build IGVM variants (optional). Emits one `guest-smp{N}.igvm`
    // per value in `args.smp` (default [2, 4, 8, 16] — the standard
    // powers-of-two), each as its own entry in manifest.snp_variants[].
    // The firmware + UKI bytes are read once and reused; the per-variant
    // cost is just the measurement pass.
    let igvm_variants: Vec<manifest::SnpVariant> = if platform.needs_snp() {
        println!(
            "\n=== Step 4a: Building IGVM variants (smp = {:?}) ===",
            args.smp
        );

        let fw_bytes = snp_fw_bytes_opt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("SNP firmware path required for IGVM build"))?;

        // Sort + dedup so the on-disk manifest has a canonical ordering
        // regardless of how the operator listed --smp.
        let mut smps = args.smp.clone();
        smps.sort_unstable();
        smps.dedup();
        if smps.is_empty() {
            anyhow::bail!("--smp must list at least one vCPU count");
        }

        let mut out = Vec::with_capacity(smps.len());
        for smp in smps {
            if smp == 0 {
                anyhow::bail!("SMP count must be >= 1, got 0");
            }
            print!("  smp={smp} ... ");
            let result = igvm::invoke::build_snp(fw_bytes, &uki_bytes, smp)?;

            let igvm_name = format!("guest-smp{smp}.igvm");
            let igvm_path = output.join(&igvm_name);
            fs_err::write(&igvm_path, &result.igvm_bytes)?;

            let digest = hex::encode(result.measurement.launch_digest);
            println!(
                "{} ({}, digest: {}...{})",
                igvm_name,
                human_size(&igvm_path)?,
                &digest[..8],
                &digest[digest.len() - 8..],
            );

            let igvm_sha256 = manifest::sha256_file(&igvm_path)?;
            out.push(manifest::SnpVariant {
                smp,
                igvm: manifest::FileEntry {
                    path: igvm_name,
                    sha256: igvm_sha256,
                },
                measurement: manifest::Measurement {
                    snp_launch_digest: digest,
                    algorithm: "sha384".to_string(),
                    page_count: result.measurement.page_count,
                    vmsa_count: result.measurement.vmsa_count,
                },
            });
        }
        out
    } else {
        println!(
            "\n=== Step 4a: Skipping IGVM (platform = {:?}) ===",
            platform
        );
        Vec::new()
    };

    // Copy firmware(s) into output so the directory is self-contained
    // for publish/run. SNP firmware lives at `OVMF.fd` (back-compat),
    // TDX firmware at `OVMF.tdx.fd` when present.
    if let Some(ref fw) = snp_firmware {
        let output_fw = output.join("OVMF.fd");
        fs_err::copy(fw, &output_fw)?;
        println!("SNP firmware: {}", output_fw.display());
    }
    if let Some(ref fw) = tdx_firmware {
        let output_fw = output.join("OVMF.tdx.fd");
        fs_err::copy(fw, &output_fw)?;
        println!("TDX firmware: {}", output_fw.display());
    }

    // move raw disk image to output
    let disk_path = output.join("disk.raw");
    let base_abs = base_image.canonicalize()?;
    tools::sudo_mv(&base_abs, &disk_path)?;

    // Step 4b: TDX measurement pass. We need to read the now-user-owned
    // disk image (for the RTMR[1] GPT event), so this runs after the
    // sudo_mv above. The pass is fast (a few hundred ms on a 1G UKI +
    // 4G disk) — no disk crypto, no firmware-side simulation beyond
    // MRTD's MEM.PAGE.ADD / MR.EXTEND replay.
    let tdx_measurement: Option<manifest::TdxMeasurement> = if platform.needs_tdx() {
        println!("\n=== Step 4b: Computing TDX measurements ===");
        let fw_bytes = tdx_fw_bytes_opt
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("TDX firmware path required for TDX measurement"))?;
        let disk_bytes = fs_err::read(&disk_path)?;
        let m =
            tdx_measure::measure_uki_topology_invariant(fw_bytes, &uki_bytes, Some(&disk_bytes))
                .map_err(|e| anyhow::anyhow!("TDX measurement failed: {e}"))?;
        println!("  MRTD:    {}", m.mrtd);
        println!("  RTMR[1]: {}", m.rtmr1);
        println!("  RTMR[2]: {}", m.rtmr2);
        let tdx_fw_entry = tdx_firmware
            .as_ref()
            .map(|fw| -> anyhow::Result<manifest::FileEntry> {
                Ok(manifest::FileEntry {
                    path: "OVMF.tdx.fd".to_string(),
                    sha256: manifest::sha256_file(fw)?,
                })
            })
            .transpose()?;
        Some(manifest::TdxMeasurement {
            mrtd: m.mrtd,
            rtmr1: m.rtmr1,
            rtmr2: m.rtmr2,
            firmware: tdx_fw_entry,
        })
    } else {
        println!(
            "\n=== Step 4b: Skipping TDX measurement (platform = {:?}) ===",
            platform
        );
        None
    };

    println!("\n=== Calculating checksums ===");
    // mkosi records checksums for several split artifacts in this file. Do
    // not rely on their order: image.roothash may precede image.raw.
    let mkosi_checksums = fs_err::read(mkosi_output.join("image.SHA256SUMS"))?;
    let disk_checksum = checksum_for_file(&mkosi_checksums, "image.raw")?;
    println!("disk.raw {}", disk_checksum);

    // calculate the other checksums
    let initrd_hash = manifest::sha256_file(&initrd_path)?;
    println!("initrd   {}", initrd_hash);
    for v in &igvm_variants {
        println!("igvm     {} ({})", v.igvm.sha256, v.igvm.path);
    }
    let uki_hash = manifest::sha256_file(&output_uki)?;
    println!("uki      {}", uki_hash);

    println!("\n=== Writing manifest.json ===");
    // build.platform: a short tag for the runner / publisher to know
    // what hardware this artifact was prepared for. The set of accepted
    // values mirrors commands::run::ALLOWED_PLATFORMS — keep these two
    // in sync. A both-platforms build encodes as `multi`; a TDX-only
    // build encodes as `tdx`; SNP-only stays `snp`. This lets a verifier
    // reading just `build.platform` know which entries to expect in
    // `snp_variants[]` / `tdx`. The historical `generic` value remains
    // accepted by `confos run` for back-compat with non-confidential
    // KVM-only builds.
    let platform_tag = match platform {
        BuildPlatform::Snp => "snp".to_string(),
        BuildPlatform::Tdx => "tdx".to_string(),
        BuildPlatform::Both => "multi".to_string(),
    };
    // Write manifest
    let build_manifest = manifest::BuildManifest {
        version: manifest::MANIFEST_VERSION,
        build: manifest::BuildConfig {
            timestamp: crate::utc_now_rfc3339(),
            memory: args.memory.clone(),
            format: "raw".to_string(),
            platform: platform_tag,
        },
        inputs: manifest::ManifestInputs {
            kernel: Some(image_kernel_inputs(&kernel.manifest)),
            initrd: manifest::FileEntry {
                path: manifest::basename_of(&initrd_path),
                sha256: initrd_hash,
            },
            // inputs.firmware records the SNP firmware specifically.
            // Both common firmware files ship as `OVMF.fd`, so recording
            // the source basename would collide with the TDX firmware in
            // a both-platform build. Use the deterministic output-relative
            // path that `Copy firmware(s) into output` writes earlier
            // ("OVMF.fd" for SNP), so a verifier reading the manifest
            // resolves it the same way regardless of where the build
            // pulled its firmware from. The TDX firmware is recorded
            // separately under `tdx.firmware` with path "OVMF.tdx.fd".
            firmware: snp_firmware
                .as_ref()
                .map(|fw| -> anyhow::Result<manifest::FileEntry> {
                    Ok(manifest::FileEntry {
                        path: "OVMF.fd".to_string(),
                        sha256: manifest::sha256_file(fw)?,
                    })
                })
                .transpose()?,
            base_image: manifest::FileEntry {
                path: manifest::basename_of(&base_abs),
                sha256: disk_checksum.to_owned(),
            },
        },
        outputs: manifest::ManifestOutputs {
            disk_image: manifest::FileEntry {
                path: manifest::basename_of(&disk_path),
                sha256: disk_checksum,
            },
            uki: manifest::FileEntry {
                path: manifest::basename_of(&output_uki),
                sha256: uki_hash,
            },
        },
        snp_variants: igvm_variants,
        tdx: tdx_measurement,
    };
    let manifest_path = output.join("manifest.json");
    manifest::write_manifest(&build_manifest, &manifest_path)?;

    println!("\n===============================");
    println!("  Build complete!");
    println!("  Output:     {}", output.display());
    for v in &build_manifest.snp_variants {
        println!("  IGVM:       {} (smp={})", v.igvm.path, v.smp);
    }
    println!("  Disk:       {}", disk_path.display());
    println!("  Manifest:   {}", manifest_path.display());
    println!("  Root hash:  {roothash}");
    for v in &build_manifest.snp_variants {
        println!(
            "  Launch digest (smp={}): {}",
            v.smp, v.measurement.snp_launch_digest
        );
    }
    if let Some(ref t) = build_manifest.tdx {
        println!("  TDX MRTD:    {}", t.mrtd);
        println!("  TDX RTMR[1]: {}", t.rtmr1);
        println!("  TDX RTMR[2]: {}", t.rtmr2);
    }
    if args.cloud_init.is_some() {
        println!("  Cloud-init: measured in verity root");
    }
    println!("===============================");

    Ok(())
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
