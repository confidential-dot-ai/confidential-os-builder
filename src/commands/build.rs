use std::path::{Path, PathBuf};

mod root_disk;

use crate::{
    igvm, is_safe_name, kernel_cache, manifest, qemu, tools, BuildArgs, BuildPlatform,
    KernelInputs, SyncInput,
};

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

/// The staged inputs both builds share. Dropping it unstages them.
struct StagedBuild {
    output: PathBuf,
    profiles: Vec<String>,
    _profile_dirs: Vec<RemoveDirOnDrop>,
    _mkosi_local: RemoveDirOnDrop,
    // INVARIANT: after `_mkosi_local`, so it drops only once the staging is removed.
    _staging_marker: StagingMarker,
    // INVARIANT: the last field, so the lock is released after the guards above unstage.
    _build_lock: fs_err::File,
}

/// Validate the build inputs and stage them under the build lock.
fn stage_build(args: &BuildArgs) -> anyhow::Result<StagedBuild> {
    validate_image_inputs(args)?;
    let build_lock = lock_checkout(Path::new(BUILD_LOCK))?;
    let staging_marker = mark_staging(Path::new(MKOSI_LOCAL_MARKER), Path::new(MKOSI_LOCAL))?;
    let mkosi_local = stage_mkosi_local(args)?;
    tools::resolve_mkosi()?;
    let output = fresh_output_dir(Path::new("output"), &args.name)?;
    let seed_dir = PathBuf::from("mkosi/base/mkosi.local/mkosi.extra/var/lib/cloud/seed/nocloud");
    if let Some(ref ci) = args.cloud_init {
        inject_cloud_init(ci, &seed_dir)?;
    }
    let (profiles, profile_dirs) = stage_profiles(args)?;
    Ok(StagedBuild {
        output,
        profiles,
        _profile_dirs: profile_dirs,
        _mkosi_local: mkosi_local,
        _staging_marker: staging_marker,
        _build_lock: build_lock,
    })
}

fn validate_image_inputs(args: &BuildArgs) -> anyhow::Result<()> {
    if let Some(ref ci) = args.cloud_init {
        if !ci.exists() {
            anyhow::bail!("cloud-init user-data not found: {}", ci.display());
        }
    }

    if let Some(ref extra) = args.extra {
        if !extra.exists() {
            anyhow::bail!("--extra directory not found: {}", extra.display());
        }
        if !extra.is_dir() {
            anyhow::bail!("--extra path is not a directory: {}", extra.display());
        }
    }

    if let Some(ref script) = args.script {
        if !script.exists() {
            anyhow::bail!("--script file not found: {}", script.display());
        }
        if !script.is_file() {
            anyhow::bail!("--script path is not a file: {}", script.display());
        }
    }
    Ok(())
}

/// Stage `--sync-input` and `--extra` under `mkosi.local/`, removed when the guard drops.
fn stage_mkosi_local(args: &BuildArgs) -> anyhow::Result<RemoveDirOnDrop> {
    // Keeps operator prep from bin/confos-fetch-<NAME>; the guard removes the dir after the build.
    let mkosi_local = PathBuf::from(MKOSI_LOCAL);
    write_sync_inputs(&mkosi_local, &args.sync_inputs)?;

    let guard = RemoveDirOnDrop {
        dir: mkosi_local.clone(),
    };
    let mkosi_local_extra = mkosi_local.join("mkosi.extra");
    fs_err::create_dir_all(&mkosi_local_extra)?;

    if let Some(ref extra) = args.extra {
        copy_tree(extra, &mkosi_local_extra)?;
    }
    Ok(guard)
}

/// Mark `staged` as holding this build's injections, refusing an unfinished build's leftovers.
fn mark_staging(marker: &Path, staged: &Path) -> anyhow::Result<StagingMarker> {
    // INVARIANT: create_new fails on any existing path, a dangling symlink included.
    let created = fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker);
    match created {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
            "an interrupted build, or one whose clean-up failed, left its staging in {staged}. \
             Once no process from that build is still running \
             (`pgrep -af 'mkosi|systemd-nspawn|systemd-repart|confos'`), remove it with \
             `sudo rm -rf {staged} {marker}`, rerun the prep that staged into it \
             (for example bin/confos-fetch-*), then build again.",
            staged = staged.display(),
            marker = marker.display()
        ),
        Err(e) => return Err(e.into()),
    }
    Ok(StagingMarker {
        marker: marker.to_path_buf(),
        staged: staged.to_path_buf(),
    })
}

/// Removes `marker` on drop only once `staged` is gone, so a failed clean-up keeps it.
struct StagingMarker {
    marker: PathBuf,
    staged: PathBuf,
}

impl Drop for StagingMarker {
    fn drop(&mut self) {
        if is_gone(&self.staged) {
            let _ = fs_err::remove_file(&self.marker);
        }
    }
}

/// Nothing, not even a dangling symlink, is at `path`; a failed check counts as present.
fn is_gone(path: &Path) -> bool {
    matches!(fs_err::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Recreate `root/name` empty, refusing a symlink.
fn fresh_output_dir(root: &Path, name: &Path) -> anyhow::Result<PathBuf> {
    let dir = root.join(name);
    if fs_err::exists(&dir)? {
        let meta = fs_err::symlink_metadata(&dir)?;
        if meta.is_symlink() {
            anyhow::bail!(
                "output path is a symlink (refusing to delete): {}",
                name.display()
            );
        }
        fs_err::remove_dir_all(&dir)?;
    }
    fs_err::create_dir_all(&dir)?;
    Ok(dir.canonicalize()?)
}

/// The enabled profiles in mkosi order, and the guards that unstage `--profile-dir` copies.
fn stage_profiles(args: &BuildArgs) -> anyhow::Result<(Vec<String>, Vec<RemoveDirOnDrop>)> {
    let profiles_root = Path::new("mkosi/base/mkosi.profiles");
    sweep_stale_staged_profiles(profiles_root)?;
    let mut profiles = args.profiles.clone();
    let guards = stage_profile_dirs(profiles_root, &args.profile_dirs, &mut profiles)?;
    for profile in &profiles {
        tracing::debug!("profile enabled: {profile}");
    }
    Ok((profiles, guards))
}

/// Build or reuse the custom kernel and stage it into the image tree.
fn stage_kernel(inputs: &KernelInputs) -> anyhow::Result<kernel_cache::KernelArtifact> {
    let kernel = kernel_cache::ensure_kernel(false, inputs.clone())?;
    println!("custom kernel ready");

    let staged_kernel_dir = PathBuf::from("mkosi/base/mkosi.local/mkosi.extra/usr/lib/modules")
        .join(&kernel.linux_version);
    fs_err::create_dir_all(&staged_kernel_dir)?;
    fs_err::copy(&kernel.vmlinuz_path, staged_kernel_dir.join("vmlinuz"))?;
    Ok(kernel)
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

/// Inject cloud-init user-data into the mkosi.local/mkosi.extra seed directory.
/// The NoCloud datasource picks up user-data from /var/lib/cloud/seed/nocloud/.
fn inject_cloud_init(user_data: &Path, seed_dir: &Path) -> anyhow::Result<()> {
    fs_err::create_dir_all(seed_dir)?;

    // Copy user-data
    fs_err::copy(user_data, seed_dir.join("user-data"))?;

    // Create minimal meta-data
    fs_err::write(
        seed_dir.join("meta-data"),
        "instance-id: confos-sealed\nlocal-hostname: confos\n",
    )?;

    println!("Cloud-init: config measured in image, will run at boot");

    Ok(())
}

/// Removes a staged directory on drop, error paths included. Used for the
/// `mkosi.local/` overlay (which holds every per-build injection) and for each
/// `--profile-dir` copy.
///
/// Cannot run on a hard kill; the next build then refuses to start (`MKOSI_LOCAL_MARKER`).
/// Exit-time cleanup wipes `mkosi.local/` wholesale because everything in it is
/// spent by then; entry-time recovery must stay scoped (the sync-input subdir,
/// the staged-profile marker), since prep for the build about to run is
/// indistinguishable from a dead build's residue.
struct RemoveDirOnDrop {
    dir: PathBuf,
}

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = tools::force_remove_dir_all(&self.dir);
    }
}

/// Marks a profile dir as staged; sits at its root, never inside the image's
/// mkosi.extra tree. Absence means in-tree, which is never ours to remove.
const STAGED_PROFILE_MARKER: &str = ".confos-staged-profile";

/// Subdirectory of `mkosi.local` holding the `--sync-input` files. The
/// directory boundary is the recovery scope: clearing it cannot touch
/// operator prep staged elsewhere in `mkosi.local`.
const SYNC_INPUT_DIR: &str = ".confos-sync-inputs";

/// The base config's `mkosi.local/`: operator prep plus this build's injections.
const MKOSI_LOCAL: &str = "mkosi/base/mkosi.local";

/// Present from before a build stages into `MKOSI_LOCAL` until that directory is gone.
const MKOSI_LOCAL_MARKER: &str = ".confos-build-staged";

/// Whole-checkout build lock: builds share `mkosi.local/`, `mkosi.profiles/`,
/// `mkosi.output/` and `output/`, so they cannot overlap.
const BUILD_LOCK: &str = ".confos-build.lock";

/// Take the exclusive build lock, released on drop and on process death (the
/// kernel drops flock on close, hard kills included).
///
/// Holding it means no other confos build is running; a killed build's mkosi child may still be.
fn lock_checkout(path: &Path) -> anyhow::Result<fs_err::File> {
    let lock = fs_err::File::create(path)?;
    match lock.file().try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another confos build is already running in this checkout (lock: {}). \
             Builds share mkosi.local, mkosi.profiles and mkosi.output, so they \
             cannot overlap — wait for it to finish.",
            path.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(anyhow::Error::new(e).context(format!("taking build lock {}", path.display())))
        }
    }
}

/// Clear the `--sync-input` files a dead build left behind and stage this
/// build's under `mkosi.local/.confos-sync-inputs/`.
fn write_sync_inputs(mkosi_local: &Path, inputs: &[SyncInput]) -> anyhow::Result<()> {
    let dir = mkosi_local.join(SYNC_INPUT_DIR);
    if fs_err::symlink_metadata(&dir).is_ok() {
        tracing::warn!("removing stale --sync-input files left by an interrupted build");
        tools::force_remove_dir_all(&dir)?;
    }
    if inputs.is_empty() {
        return Ok(());
    }
    fs_err::create_dir_all(&dir)?;
    for input in inputs {
        fs_err::write(dir.join(&input.name), format!("{}\n", input.value))?;
    }
    Ok(())
}

/// Profile name for an out-of-tree profile dir: its basename.
fn external_profile_name(dir: &Path) -> anyhow::Result<String> {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !is_safe_name(name) {
        anyhow::bail!(
            "--profile-dir {} basename is not a valid mkosi profile name (want [A-Za-z0-9_-]+)",
            dir.display()
        );
    }
    Ok(name.to_string())
}

/// Stage each `--profile-dir` as a copy under `mkosi/base/mkosi.profiles/`
/// for the build's duration and add its basename to `profiles` — unless the
/// caller already pinned a position for it via `--profile`, which decides
/// mkosi's config-merge order. Returns the guards that remove the copies.
///
/// A copy, not a symlink or an `Include=`: mkosi v26 resolves profiles only
/// under cwd's `mkosi.profiles/`, and CLI includes parse BEFORE the main
/// config tree while profiles parse after it — only a staged copy keeps
/// profile merge precedence identical to in-tree, which is what lets a
/// moved-out profile build bit-identically.
///
/// Expects `sweep_stale_staged_profiles` to have run first, so anything left
/// at a target path is in-tree.
fn stage_profile_dirs(
    profiles_root: &Path,
    dirs: &[PathBuf],
    profiles: &mut Vec<String>,
) -> anyhow::Result<Vec<RemoveDirOnDrop>> {
    // Validate every dir before staging any: a bad argument stages nothing.
    let mut validated: Vec<(String, &Path)> = Vec::new();
    for dir in dirs {
        let name = external_profile_name(dir)?;
        if !dir.join("mkosi.conf").is_file() {
            anyhow::bail!("--profile-dir has no mkosi.conf: {}", dir.display());
        }
        if validated.iter().any(|(staged, _)| *staged == name) {
            anyhow::bail!(
                "two --profile-dir arguments share the basename {name:?}; the second ({}) would silently replace the first",
                dir.display()
            );
        }
        if fs_err::symlink_metadata(profiles_root.join(&name)).is_ok() {
            // The sweep took every staged leftover, so this is in-tree.
            anyhow::bail!(
                "--profile-dir {} collides with in-tree profile {name:?} at {}",
                dir.display(),
                profiles_root.join(&name).display()
            );
        }
        reject_escaping_symlinks(dir)?;
        reject_escaping_includes(dir, Path::new(""))?;
        validated.push((name, dir));
    }

    let mut guards = Vec::new();
    for (name, dir) in validated {
        let target = profiles_root.join(&name);
        guards.push(RemoveDirOnDrop {
            dir: target.clone(),
        });
        // Marker before content: a kill mid-copy must leave a recognizably
        // staged dir, or the next run hard-errors on it.
        fs_err::create_dir_all(&target)?;
        fs_err::write(target.join(STAGED_PROFILE_MARKER), b"")?;
        copy_tree(dir, &target)?;
        tracing::info!("out-of-tree profile {name} staged from {}", dir.display());
        if !profiles.contains(&name) {
            profiles.push(name);
        }
    }
    Ok(guards)
}

/// Remove every staged profile under `mkosi.profiles/`. Call under the build
/// lock, which is what makes "staged" imply "abandoned".
///
/// Orphans are not just clutter: `--profile <name>` cannot tell one from an
/// in-tree profile, and `mkosi.profiles/` is git-tracked territory
/// `.gitignore` cannot cover by name, so `git add -A` would commit it.
fn sweep_stale_staged_profiles(profiles_root: &Path) -> anyhow::Result<()> {
    let entries = match fs_err::read_dir(profiles_root) {
        Ok(entries) => entries,
        // Staging creates it; absent is normal.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        // Unmarked means in-tree: never ours to remove.
        if !dir.join(STAGED_PROFILE_MARKER).is_file() {
            continue;
        }
        tracing::warn!(
            "removing stale staged profile {} left by an interrupted build",
            dir.display()
        );
        tools::force_remove_dir_all(&dir)?;
    }
    Ok(())
}

/// Profile subtrees whose symlinks are resolved inside the built image rather
/// than on the host, so re-parenting the profile cannot break them.
const IMAGE_RELATIVE_SUBTREES: [&str; 2] = ["mkosi.extra", "mkosi.skeleton"];

/// Directory whose subdirectories mkosi parses as nested extras dirs. Both
/// validators below key their recursion on this name; keep them in sync.
const MKOSI_CONF_D: &str = "mkosi.conf.d";

/// Reject symlinks in a profile's config tree that point outside the profile.
///
/// Staging re-parents the dir under `mkosi.profiles/<name>/`, so an escaping
/// link (`mkosi.conf.d/shared.conf -> ../../common/shared.conf`, valid in the
/// consumer's repo) dangles or resolves to an unrelated file in *this* repo.
fn reject_escaping_symlinks(root: &Path) -> anyhow::Result<()> {
    // The exempt subtrees sit at extras-dir roots. An extras-dir root is the
    // profile root, or a `mkosi.conf.d/<dir>` dropin reached from one —
    // mkosi parses every dropin dir as a top-level dir, recursively.
    //
    // The two flags track that chain through the recursion, mirroring the
    // anchors of reject_escaping_includes below. So the exemption fires
    // exactly where mkosi resolves the default trees, and a stray
    // `subdir/mkosi.conf.d/x` gets no exemption.
    fn walk(
        root: &Path,
        rel: &Path,
        at_extras_root: bool,
        in_dropin_container: bool,
    ) -> anyhow::Result<()> {
        for entry in fs_err::read_dir(root.join(rel))? {
            let entry = entry?;
            let name = entry.file_name();
            let ft = entry.file_type()?;
            if at_extras_root && IMAGE_RELATIVE_SUBTREES.iter().any(|s| name == *s) {
                // The exemption covers links *inside* these trees; the roots
                // themselves are copied on the host, so a symlinked root is
                // still re-parented by staging.
                if ft.is_symlink() {
                    anyhow::bail!(
                        "--profile-dir {}: {} must be a real directory, not a symlink",
                        root.display(),
                        name.to_string_lossy()
                    );
                }
                continue;
            }
            let rel_child = rel.join(&name);
            if ft.is_symlink() {
                let target = fs_err::read_link(entry.path())?;
                if escapes_root(rel, &target) {
                    anyhow::bail!(
                        "--profile-dir {} contains symlink {} -> {}, which points outside \
                         the profile; a profile dir must be self-contained because staging \
                         re-parents it under mkosi.profiles/",
                        root.display(),
                        rel_child.display(),
                        target.display()
                    );
                }
            } else if ft.is_dir() {
                walk(
                    root,
                    &rel_child,
                    in_dropin_container,
                    at_extras_root && name == MKOSI_CONF_D,
                )?;
            }
        }
        Ok(())
    }
    walk(root, Path::new(""), true, false)
}

/// Reject `Include=` values in the profile's mkosi config files that resolve
/// outside the profile. mkosi parses an extras dir with the process cwd set
/// to that dir (the profile root, or a nested `mkosi.conf.d/<dir>`) and
/// resolves relative include paths against it, so staging re-anchors them
/// exactly like escaping symlinks — one that matches a sibling in-tree
/// profile would silently merge the wrong config.
///
/// Scans exactly the files mkosi parses under an extras dir `anchor`:
/// `mkosi.conf`, `mkosi.local.conf` and `mkosi.conf.d/*.conf` (all resolved
/// against `anchor`, including the conf.d ones), recursing into
/// `mkosi.conf.d/<dir>` as a nested extras dir.
fn reject_escaping_includes(root: &Path, anchor: &Path) -> anyhow::Result<()> {
    for name in ["mkosi.conf", "mkosi.local.conf"] {
        let rel = anchor.join(name);
        if root.join(&rel).is_file() {
            reject_escaping_include_lines(root, anchor, &rel)?;
        }
    }
    let confd = anchor.join(MKOSI_CONF_D);
    if !root.join(&confd).is_dir() {
        return Ok(());
    }
    for entry in fs_err::read_dir(root.join(&confd))? {
        let entry = entry?;
        let rel = confd.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            reject_escaping_includes(root, &rel)?;
        } else if rel.extension() == Some("conf".as_ref()) {
            reject_escaping_include_lines(root, anchor, &rel)?;
        }
    }
    Ok(())
}

/// Check one config file's `Include=` lines against the extras dir `anchor`
/// they resolve from. `@Include=` (deprecated spelling) is matched too;
/// values are comma-delimited; mkosi's builtin config names are bare names,
/// which never escape.
fn reject_escaping_include_lines(root: &Path, anchor: &Path, rel: &Path) -> anyhow::Result<()> {
    let text = fs_err::read_to_string(root.join(rel))?;
    for line in text.lines() {
        let Some(value) = line
            .trim_start()
            .trim_start_matches('@')
            .strip_prefix("Include")
            .map(str::trim_start)
            .and_then(|rest| rest.strip_prefix('='))
        else {
            continue;
        };
        for target in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if escapes_root(anchor, Path::new(target)) {
                anyhow::bail!(
                    "--profile-dir {}: {} has Include={target}, which resolves outside \
                     the profile; a profile dir must be self-contained because staging \
                     re-parents it under mkosi.profiles/",
                    root.display(),
                    rel.display()
                );
            }
        }
    }
    Ok(())
}

/// Does a symlink at `rel_parent/<link>` resolve outside the tree root?
/// Lexical and deliberately conservative: intermediate components count as
/// directories, so a link that only *looks* like it escapes is rejected too.
fn escapes_root(rel_parent: &Path, target: &Path) -> bool {
    use std::path::Component;
    let mut depth = rel_parent.components().count() as isize;
    for component in target.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return true,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::Normal(_) => depth += 1,
        }
    }
    false
}

/// Recursively copy the contents of `src` into `dst`.
///
/// - `src` must be an existing directory (caller validates).
/// - `dst` is created if missing.
/// - Files preserve their unix mode bits.
/// - Symlinks are copied as symlinks (target path verbatim, not dereferenced).
fn copy_tree(src: &Path, dst: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs_err::create_dir_all(dst)?;
    for entry in fs_err::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            let target = fs_err::read_link(&from)?;
            // If the destination already exists, remove it so symlink() doesn't fail.
            if fs_err::symlink_metadata(&to).is_ok() {
                let _ = fs_err::remove_file(&to);
            }
            std::os::unix::fs::symlink(&target, &to)?;
        } else if ft.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs_err::copy(&from, &to)?;
            let mode = fs_err::metadata(&from)?.permissions().mode();
            fs_err::set_permissions(&to, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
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
    fn fresh_output_dir_clears_a_previous_build() {
        let root = TempDir::new().unwrap();
        let previous = root.path().join("ta");
        fs_err::create_dir_all(&previous).unwrap();
        for artifact in ["disk.raw", "uki.efi", "manifest.json"] {
            fs_err::write(previous.join(artifact), "").unwrap();
        }
        let output = fresh_output_dir(root.path(), Path::new("ta")).unwrap();
        assert_eq!(output, previous.canonicalize().unwrap());
        assert_eq!(fs_err::read_dir(&output).unwrap().count(), 0);
    }

    #[test]
    fn fresh_output_dir_refuses_a_symlink() {
        let root = TempDir::new().unwrap();
        let target = root.path().join("elsewhere");
        fs_err::create_dir_all(&target).unwrap();
        fs_err::write(target.join("keep"), "").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("ta")).unwrap();
        let error = fresh_output_dir(root.path(), Path::new("ta")).unwrap_err();
        assert!(error.to_string().contains("refusing to delete"));
        assert!(target.join("keep").exists());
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

    fn mk_profile(dir: &Path) {
        fs_err::create_dir_all(dir).unwrap();
        fs_err::write(dir.join("mkosi.conf"), "[Content]\n").unwrap();
    }

    /// A valid out-of-tree profile named `c8s` plus an empty profiles root.
    fn profile_fixture() -> (TempDir, TempDir, PathBuf) {
        let src_root = TempDir::new().unwrap();
        let profiles_root = TempDir::new().unwrap();
        let src = src_root.path().join("c8s");
        mk_profile(&src);
        (src_root, profiles_root, src)
    }

    #[test]
    fn stage_profile_dirs_stages_marked_copy_and_appends_name() {
        let (_src_root, profiles_root, src) = profile_fixture();
        fs_err::write(src.join("data"), b"x").unwrap();
        let mut profiles = vec!["gpu".to_string()];
        let guards = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        let staged = profiles_root.path().join("c8s");
        assert!(staged.join("mkosi.conf").is_file());
        assert!(staged.join("data").is_file());
        assert!(staged.join(STAGED_PROFILE_MARKER).is_file());
        assert_eq!(profiles, ["gpu", "c8s"]);
        drop(guards);
        assert!(!staged.exists());
    }

    #[test]
    fn stage_profile_dirs_keeps_explicit_profile_position() {
        let (_src_root, profiles_root, src) = profile_fixture();
        let mut profiles = vec!["c8s".to_string(), "dev".to_string()];
        let _g = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        assert_eq!(profiles, ["c8s", "dev"]);
    }

    #[test]
    fn stage_profile_dirs_rejects_unmarked_collision_but_replaces_stale() {
        let (_src_root, profiles_root, src) = profile_fixture();
        let in_tree = profiles_root.path().join("c8s");
        mk_profile(&in_tree);
        let mut profiles = vec![];
        assert!(
            stage_profile_dirs(
                profiles_root.path(),
                std::slice::from_ref(&src),
                &mut profiles
            )
            .is_err(),
            "unmarked (in-tree) profile must be a hard error"
        );
        // Once marked, the sweep is what frees the basename.
        fs_err::write(in_tree.join(STAGED_PROFILE_MARKER), b"").unwrap();
        fs_err::write(in_tree.join("stale"), b"").unwrap();
        sweep_stale_staged_profiles(profiles_root.path()).unwrap();
        let _g = stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).unwrap();
        assert!(
            !profiles_root.path().join("c8s/stale").exists(),
            "marked leftover must be replaced, not merged"
        );
    }

    #[test]
    fn stage_profile_dirs_rejects_duplicate_basenames() {
        let src_root = TempDir::new().unwrap();
        let profiles_root = TempDir::new().unwrap();
        let a = src_root.path().join("a/c8s");
        let b = src_root.path().join("b/c8s");
        mk_profile(&a);
        mk_profile(&b);
        let mut profiles = vec![];
        assert!(stage_profile_dirs(profiles_root.path(), &[a, b], &mut profiles).is_err());
    }

    #[test]
    fn sweep_stale_staged_profiles_removes_orphans_and_spares_in_tree() {
        let profiles_root = TempDir::new().unwrap();
        let orphan = profiles_root.path().join("c8s");
        mk_profile(&orphan);
        fs_err::write(orphan.join(STAGED_PROFILE_MARKER), b"").unwrap();
        let in_tree = profiles_root.path().join("attest");
        mk_profile(&in_tree);

        sweep_stale_staged_profiles(profiles_root.path()).unwrap();

        assert!(!orphan.exists(), "orphaned staged profile must be swept");
        assert!(in_tree.exists(), "in-tree profile must survive the sweep");
    }

    #[test]
    fn sweep_stale_staged_profiles_tolerates_a_missing_profiles_root() {
        let parent = TempDir::new().unwrap();
        sweep_stale_staged_profiles(&parent.path().join("never-existed")).unwrap();
    }

    /// Child-mode switch for the lock test below.
    const LOCK_PROBE_ENV: &str = "CONFOS_TEST_TRY_LOCK";

    /// Re-run this test binary as a lock-probe child; its exit code reports
    /// what `lock_checkout` saw in a separate process.
    fn probe_lock_from_child(path: &Path) -> i32 {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::build::tests::build_lock_refuses_a_second_holder_and_frees_on_drop",
                "--nocapture",
            ])
            .env(LOCK_PROBE_ENV, path)
            .output()
            .unwrap();
        out.status.code().unwrap_or(-1)
    }

    #[test]
    fn build_lock_refuses_a_second_holder_and_frees_on_drop() {
        // Recovery rests on this exclusion. The contender is a child process:
        // same-process retake is platform-dependent (fcntl-style locks are
        // per-process), and the real contender is another build anyway.
        if let Ok(path) = std::env::var(LOCK_PROBE_ENV) {
            match lock_checkout(Path::new(&path)) {
                Ok(_held) => std::process::exit(3),
                Err(e) if e.to_string().contains("already running") => std::process::exit(42),
                Err(_) => std::process::exit(44),
            }
        }

        let dir = TempDir::new().unwrap();
        let path = dir.path().join(BUILD_LOCK);

        let held = lock_checkout(&path).unwrap();
        assert_eq!(
            probe_lock_from_child(&path),
            42,
            "a second build must not get the lock"
        );

        drop(held);
        assert_eq!(
            probe_lock_from_child(&path),
            3,
            "lock must be free once the holder is gone"
        );
    }

    #[test]
    fn stage_profile_dirs_rejects_escaping_symlink_in_profile_config() {
        let (_src_root, profiles_root, src) = profile_fixture();
        fs_err::create_dir_all(src.join("mkosi.conf.d")).unwrap();
        std::os::unix::fs::symlink(
            "../../common/shared.conf",
            src.join("mkosi.conf.d/shared.conf"),
        )
        .unwrap();

        let mut profiles = vec![];
        assert!(
            stage_profile_dirs(profiles_root.path(), &[src], &mut profiles).is_err(),
            "a config symlink escaping the profile root must not be staged"
        );
        assert!(
            !profiles_root.path().join("c8s").exists(),
            "the rejected profile must not be left half-staged"
        );
    }

    #[test]
    fn reject_escaping_symlinks_allows_self_contained_and_image_relative_links() {
        let root = TempDir::new().unwrap();
        let root = root.path();
        fs_err::create_dir_all(root.join("mkosi.conf.d")).unwrap();
        fs_err::write(root.join("mkosi.conf.d/base.conf"), b"").unwrap();
        // Self-contained: staging moves these wholesale.
        std::os::unix::fs::symlink("base.conf", root.join("mkosi.conf.d/alias.conf")).unwrap();
        std::os::unix::fs::symlink("mkosi.conf.d/base.conf", root.join("top.conf")).unwrap();
        // Image-relative: exempt even when absolute or escaping.
        fs_err::create_dir_all(root.join("mkosi.extra/usr/bin")).unwrap();
        std::os::unix::fs::symlink(
            "/usr/lib/systemd/systemd",
            root.join("mkosi.extra/usr/bin/init"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "../../../../etc/hosts",
            root.join("mkosi.extra/usr/bin/hosts"),
        )
        .unwrap();

        reject_escaping_symlinks(root).unwrap();
    }

    #[test]
    fn reject_escaping_symlinks_exempts_dropin_local_image_relative_trees() {
        // Dropins get the same exemption as the profile root: mkosi parses
        // each mkosi.conf.d/<dir> as a top-level dir, recursively, and
        // resolves mkosi.extra/mkosi.skeleton there too.
        let root = TempDir::new().unwrap();
        for dropin in [
            "mkosi.conf.d/10-gpu",
            "mkosi.conf.d/10-gpu/mkosi.conf.d/00-fw",
        ] {
            let dropin = root.path().join(dropin);
            fs_err::create_dir_all(dropin.join("mkosi.extra/usr/bin")).unwrap();
            std::os::unix::fs::symlink(
                "/usr/lib/systemd/systemd",
                dropin.join("mkosi.extra/usr/bin/init"),
            )
            .unwrap();
        }
        reject_escaping_symlinks(root.path()).unwrap();

        // No exemption where mkosi would not resolve a tree — not even
        // under a dir merely named mkosi.conf.d.
        for stray in ["subdir/mkosi.extra", "subdir/mkosi.conf.d/x/mkosi.extra"] {
            let root = TempDir::new().unwrap();
            let stray = root.path().join(stray);
            fs_err::create_dir_all(&stray).unwrap();
            std::os::unix::fs::symlink("/etc/hosts", stray.join("hosts")).unwrap();
            assert!(
                reject_escaping_symlinks(root.path()).is_err(),
                "escaping link under {} must not be exempt",
                stray.display()
            );
        }
    }

    #[test]
    fn reject_escaping_symlinks_rejects_absolute_host_links() {
        let root = TempDir::new().unwrap();
        std::os::unix::fs::symlink("/etc/confos/shared.conf", root.path().join("mkosi.conf"))
            .unwrap();
        assert!(reject_escaping_symlinks(root.path()).is_err());
    }

    #[test]
    fn reject_escaping_symlinks_rejects_symlinked_image_relative_roots() {
        // The exemption is for links inside these trees, not for the roots
        // themselves being links — at the profile root and in dropins alike.
        for prefix in ["", "mkosi.conf.d/10-gpu"] {
            for target in ["/outside", "../elsewhere"] {
                for subtree in IMAGE_RELATIVE_SUBTREES {
                    let root = TempDir::new().unwrap();
                    let dir = root.path().join(prefix);
                    fs_err::create_dir_all(&dir).unwrap();
                    std::os::unix::fs::symlink(target, dir.join(subtree)).unwrap();
                    assert!(
                        reject_escaping_symlinks(root.path()).is_err(),
                        "symlinked {prefix}/{subtree} -> {target} must be rejected"
                    );
                }
            }
        }
    }

    #[test]
    fn reject_escaping_includes_rejects_relative_and_absolute_escapes() {
        // The conf.d case is the subtle one: includes resolve against the
        // profile root (mkosi's parse cwd), not the file's own directory.
        for (file, line) in [
            ("mkosi.conf", "Include=../../common/base.conf"),
            ("mkosi.conf", "Include=/etc/mkosi/shared.conf"),
            ("mkosi.conf", "@Include=../shared.conf"),
            ("mkosi.local.conf", "Include=../shared.conf"),
            ("mkosi.conf.d/extra.conf", "Include=../shared.conf"),
        ] {
            let root = TempDir::new().unwrap();
            let path = root.path().join(file);
            fs_err::create_dir_all(path.parent().unwrap()).unwrap();
            fs_err::write(&path, format!("[Include]\n{line}\n")).unwrap();
            assert!(
                reject_escaping_includes(root.path(), Path::new("")).is_err(),
                "expected rejection for {file}: {line}"
            );
        }
    }

    #[test]
    fn reject_escaping_includes_allows_in_profile_and_builtin_targets() {
        let root = TempDir::new().unwrap();
        let root = root.path();
        fs_err::create_dir_all(root.join("mkosi.conf.d/sub")).unwrap();
        fs_err::write(
            root.join("mkosi.conf"),
            "[Include]\nInclude=mkosi.conf.d/common.conf, mkosi-vm\n# Include=../commented.conf\n",
        )
        .unwrap();
        // Resolved against the profile root, so a bare name lands there even
        // from a conf.d file.
        fs_err::write(
            root.join("mkosi.conf.d/extra.conf"),
            "Include=common.conf\n",
        )
        .unwrap();
        // A conf.d subdir is its own extras dir: mkosi chdirs into it, so one
        // level up still stays inside the profile.
        fs_err::write(
            root.join("mkosi.conf.d/sub/mkosi.conf"),
            "Include=../shared.conf\n",
        )
        .unwrap();

        reject_escaping_includes(root, Path::new("")).unwrap();
    }

    #[test]
    fn escapes_root_counts_depth_lexically() {
        let at_root = Path::new("");
        let nested = Path::new("mkosi.conf.d");
        assert!(!escapes_root(at_root, Path::new("sibling.conf")));
        assert!(!escapes_root(at_root, Path::new("./a/b")));
        assert!(!escapes_root(nested, Path::new("../mkosi.conf")));
        assert!(!escapes_root(nested, Path::new("../a/../mkosi.conf")));
        assert!(escapes_root(at_root, Path::new("../outside")));
        assert!(escapes_root(nested, Path::new("../../outside")));
        assert!(escapes_root(nested, Path::new("/abs/path")));
    }

    fn sync_input(name: &str, value: &str) -> SyncInput {
        SyncInput {
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    #[test]
    fn write_sync_inputs_stages_values_under_the_input_dir() {
        let local = TempDir::new().unwrap();
        write_sync_inputs(local.path(), &[sync_input("c8s-ref", "abc123")]).unwrap();

        assert_eq!(
            fs_err::read_to_string(local.path().join(SYNC_INPUT_DIR).join("c8s-ref")).unwrap(),
            "abc123\n"
        );
    }

    #[test]
    fn write_sync_inputs_clears_leftovers_even_with_no_inputs_of_its_own() {
        // Guards the silent-reuse failure, in the build that passed none.
        let local = TempDir::new().unwrap();
        let dir = local.path().join(SYNC_INPUT_DIR);
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::write(dir.join("c8s-ref"), "stale-ref\n").unwrap();

        write_sync_inputs(local.path(), &[]).unwrap();

        assert!(!dir.exists());
    }

    #[test]
    fn write_sync_inputs_leaves_operator_prep_alone() {
        // Only the input dir is ours; fetch-helper prep is not.
        let local = TempDir::new().unwrap();
        fs_err::write(local.path().join("attest-binary"), b"prep").unwrap();
        fs_err::create_dir_all(local.path().join(SYNC_INPUT_DIR)).unwrap();

        write_sync_inputs(local.path(), &[]).unwrap();

        assert!(local.path().join("attest-binary").exists());
    }

    #[test]
    fn staging_marker_is_kept_while_its_staging_remains() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let staged = root.path().join("mkosi.local");
        fs_err::create_dir(&staged).unwrap();
        drop(mark_staging(&marker, &staged).unwrap());
        assert!(marker.exists());
    }

    #[test]
    fn staging_marker_is_removed_once_its_staging_is_gone() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        drop(mark_staging(&marker, &root.path().join("mkosi.local")).unwrap());
        assert!(!marker.exists());
    }

    #[test]
    fn staging_marker_is_kept_when_its_staging_cannot_be_checked() {
        let root = TempDir::new().unwrap();
        let looped = root.path().join("looped");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        drop(mark_staging(&marker, &looped.join("mkosi.local")).unwrap());
        assert!(marker.exists());
    }

    #[test]
    fn mark_staging_refuses_an_existing_marker_and_keeps_the_staging() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let injected = root.path().join("mkosi.local/injected");
        fs_err::create_dir_all(injected.parent().unwrap()).unwrap();
        fs_err::write(&injected, "").unwrap();
        fs_err::write(&marker, "").unwrap();
        let Err(error) = mark_staging(&marker, injected.parent().unwrap()) else {
            panic!("staged over an unfinished build");
        };
        assert!(error.to_string().contains("sudo rm -rf"), "{error:#}");
        assert!(injected.exists() && marker.exists());
    }

    #[test]
    fn mark_staging_refuses_a_dangling_symlink_marker() {
        let root = TempDir::new().unwrap();
        let marker = root.path().join(MKOSI_LOCAL_MARKER);
        let target = root.path().join("victim");
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        let Err(error) = mark_staging(&marker, &root.path().join("mkosi.local")) else {
            panic!("staged over a dangling marker");
        };
        assert!(error.to_string().contains("sudo rm -rf"), "{error:#}");
        assert!(!target.exists());
    }

    #[test]
    fn external_profile_name_takes_basename() {
        assert_eq!(
            external_profile_name(Path::new("../c8s/node-guest-image/c8s")).unwrap(),
            "c8s"
        );
        assert_eq!(
            external_profile_name(Path::new("/abs/path/my_profile-2")).unwrap(),
            "my_profile-2"
        );
    }

    #[test]
    fn external_profile_name_rejects_unsafe_names() {
        for bad in ["/", "..", "a b", "pr!file", ""] {
            assert!(
                external_profile_name(Path::new(bad)).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn copy_tree_copies_files_at_root() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        fs_err::write(src.path().join("a.txt"), b"hello").unwrap();

        copy_tree(src.path(), dst.path()).unwrap();

        let copied = fs_err::read(dst.path().join("a.txt")).unwrap();
        assert_eq!(copied, b"hello");
    }

    #[test]
    fn copy_tree_copies_nested_directories() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        fs_err::create_dir_all(src.path().join("etc/foo")).unwrap();
        fs_err::write(src.path().join("etc/foo/bar.conf"), b"x=1").unwrap();

        copy_tree(src.path(), dst.path()).unwrap();

        assert_eq!(
            fs_err::read(dst.path().join("etc/foo/bar.conf")).unwrap(),
            b"x=1"
        );
    }

    #[test]
    fn copy_tree_preserves_file_modes() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let path = src.path().join("script");
        fs_err::write(&path, b"#!/bin/sh\n").unwrap();
        fs_err::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        copy_tree(src.path(), dst.path()).unwrap();

        let mode = fs_err::metadata(dst.path().join("script"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn copy_tree_preserves_symlinks() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        fs_err::write(src.path().join("target"), b"t").unwrap();
        std::os::unix::fs::symlink("target", src.path().join("link")).unwrap();

        copy_tree(src.path(), dst.path()).unwrap();

        let link_meta = fs_err::symlink_metadata(dst.path().join("link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        let target = fs_err::read_link(dst.path().join("link")).unwrap();
        assert_eq!(target, std::path::PathBuf::from("target"));
    }

    #[test]
    fn copy_tree_empty_source_is_ok() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        copy_tree(src.path(), dst.path()).unwrap();
        // dst should exist and be empty
        assert!(dst.path().exists());
        assert_eq!(fs_err::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[test]
    fn copy_tree_creates_destination_if_missing() {
        let src = TempDir::new().unwrap();
        let dst_parent = TempDir::new().unwrap();
        let dst = dst_parent.path().join("does/not/exist/yet");
        fs_err::write(src.path().join("f"), b"x").unwrap();

        copy_tree(src.path(), &dst).unwrap();

        assert_eq!(fs_err::read(dst.join("f")).unwrap(), b"x");
    }

    #[test]
    fn copy_tree_fails_on_nonexistent_source() {
        let parent = TempDir::new().unwrap();
        let src = parent.path().join("nonexistent-child");
        let dst = TempDir::new().unwrap();
        let result = copy_tree(&src, dst.path());
        assert!(result.is_err());
    }

    #[test]
    fn copy_tree_fails_on_file_source() {
        let parent = TempDir::new().unwrap();
        let src = parent.path().join("a-file");
        fs_err::write(&src, b"x").unwrap();
        let dst = TempDir::new().unwrap();
        let result = copy_tree(&src, dst.path());
        assert!(result.is_err());
    }

    #[test]
    fn mkosi_local_cleanup_removes_directory_on_drop() {
        let parent = TempDir::new().unwrap();
        let dir = parent.path().join("mkosi.local");
        fs_err::create_dir_all(dir.join("mkosi.extra/etc")).unwrap();
        fs_err::write(dir.join("mkosi.extra/etc/file"), b"x").unwrap();

        {
            let _guard = RemoveDirOnDrop { dir: dir.clone() };
            assert!(dir.exists());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn mkosi_local_cleanup_swallows_missing_directory() {
        let parent = TempDir::new().unwrap();
        let dir = parent.path().join("never-existed");
        drop(RemoveDirOnDrop { dir });
        // No panic == pass.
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
