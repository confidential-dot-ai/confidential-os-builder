use std::path::PathBuf;

use super::staging::{stage_build, stage_kernel};
use super::{
    base_config_dir, checksum_for_file, disk_image_mkosi_args, human_size, image_content_args,
    image_kernel_inputs, prepare_initrd,
};
use crate::{igvm, manifest, qemu, tools, BuildArgs, BuildPlatform};

pub(super) fn build_disk(args: &BuildArgs) -> anyhow::Result<()> {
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
