use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::Serialize;

const UKI_PATH_IN_BOOT_DISK: &str = "EFI/Linux/uki.efi";

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Boot disk from `confos boot-disk`; its UKI is used for both platforms
    #[arg(long)]
    boot_disk: PathBuf,
    /// TDX firmware (TDVF) that boots the boot disk
    #[arg(long)]
    tdx_firmware: PathBuf,
    /// IGVM-capable OVMF for SEV-SNP
    #[arg(long)]
    snp_firmware: PathBuf,
    /// vCPU count of one SEV-SNP IGVM; repeat for each count
    #[arg(long, required = true)]
    smp: Vec<u32>,
    /// New output directory
    output: PathBuf,
}

#[derive(Serialize)]
struct LaunchMeasurements {
    tdx: TdxLaunchTuple,
    snp: SnpLaunchMeasurements,
}

/// The boot manifest's TDX tuple; RTMR[0] depends on VM topology and is not pinned.
#[derive(Serialize)]
struct TdxLaunchTuple {
    mrtd: String,
    rtmr1: String,
    rtmr2: String,
}

#[derive(Serialize)]
struct SnpLaunchMeasurements {
    measurements: Vec<String>,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let smp = ascending_vcpu_counts(&args.smp)?;
    let output = StagedOutput::new(&args.output)?;
    let boot_disk = fs_err::read(&args.boot_disk)?;
    let tdx_firmware = fs_err::read(&args.tdx_firmware)?;
    let snp_firmware = fs_err::read(&args.snp_firmware)?;
    let uki = tdx_measure::esp::read_esp_file(&boot_disk, UKI_PATH_IN_BOOT_DISK)
        .with_context(|| format!("reading {UKI_PATH_IN_BOOT_DISK} from the boot disk"))?;
    let tdx = predict_tdx(&tdx_firmware, &uki, &boot_disk)?;
    let snp = write_snp_igvms(&snp_firmware, &uki, &smp, output.staging.path())?;
    let measurements = serde_json::to_vec_pretty(&LaunchMeasurements { tdx, snp })?;
    fs_err::write(
        output.staging.path().join("measurements.json"),
        measurements,
    )?;
    output.publish()
}

fn ascending_vcpu_counts(requested: &[u32]) -> Result<Vec<u32>> {
    let mut counts = requested.to_vec();
    counts.sort_unstable();
    ensure!(counts.first() != Some(&0), "vCPU count must be at least 1");
    if let Some(pair) = counts.windows(2).find(|pair| pair[0] == pair[1]) {
        anyhow::bail!("vCPU count {} is repeated", pair[0]);
    }
    Ok(counts)
}

fn predict_tdx(firmware: &[u8], uki: &[u8], boot_disk: &[u8]) -> Result<TdxLaunchTuple> {
    let m = tdx_measure::measure_uki_topology_invariant(firmware, uki, Some(boot_disk))
        .context("predicting TDX measurements")?;
    Ok(TdxLaunchTuple {
        mrtd: m.mrtd,
        rtmr1: m.rtmr1,
        rtmr2: m.rtmr2,
    })
}

fn write_snp_igvms(
    firmware: &[u8],
    uki: &[u8],
    smp: &[u32],
    dir: &Path,
) -> Result<SnpLaunchMeasurements> {
    let mut measurements = Vec::new();
    for &count in smp {
        let built = confos::igvm::invoke::build_snp(firmware, uki, count)?;
        fs_err::write(dir.join(format!("guest-smp{count}.igvm")), built.igvm_bytes)?;
        measurements.push(hex::encode(built.measurement.launch_digest));
    }
    Ok(SnpLaunchMeasurements { measurements })
}

/// The new output directory, claimed empty at the start and removed again unless published.
struct OutputClaim {
    path: PathBuf,
    published: bool,
}

impl Drop for OutputClaim {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_dir(&self.path);
        }
    }
}

struct StagedOutput {
    claim: OutputClaim,
    staging: tempfile::TempDir,
}

impl StagedOutput {
    fn new(requested: &Path) -> Result<Self> {
        let name = requested
            .file_name()
            .context("output needs a directory name")?;
        let parent = requested
            .parent()
            .context("output needs a parent directory")?;
        let parent = fs_err::canonicalize(Path::new(".").join(parent))?;
        let path = parent.join(name);
        fs_err::create_dir(&path)?;
        let claim = OutputClaim {
            path,
            published: false,
        };
        let staging = tempfile::tempdir_in(&parent)?;
        Ok(Self { claim, staging })
    }

    fn publish(mut self) -> Result<()> {
        let mode = fs_err::metadata(&self.claim.path)?.permissions();
        fs_err::set_permissions(self.staging.path(), mode)?;
        fs_err::rename(self.staging.path(), &self.claim.path)?;
        self.claim.published = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNP_OVMF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/output/OVMF.fd");

    #[test]
    fn sorts_vcpu_counts_and_rejects_zero_or_repeats() -> Result<()> {
        assert_eq!(ascending_vcpu_counts(&[8, 2, 4])?, [2, 4, 8]);
        assert!(ascending_vcpu_counts(&[2, 0]).is_err());
        assert!(ascending_vcpu_counts(&[2, 4, 2]).is_err());
        Ok(())
    }

    #[test]
    fn refuses_any_existing_output_path() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let file = parent.path().join("file");
        fs_err::write(&file, b"existing")?;
        let empty_dir = parent.path().join("dir");
        fs_err::create_dir(&empty_dir)?;
        let dangling = parent.path().join("dangling");
        std::os::unix::fs::symlink("missing", &dangling)?;
        assert!(StagedOutput::new(&file).is_err());
        assert!(StagedOutput::new(&empty_dir).is_err());
        assert!(StagedOutput::new(&dangling).is_err());
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 3);
        assert!(empty_dir.is_dir());
        Ok(())
    }

    #[test]
    fn claim_blocks_other_writers_and_vanishes_on_failure() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let output = parent.path().join("launch");
        let staged = StagedOutput::new(&output)?;
        assert!(fs_err::create_dir(&output).is_err());
        drop(staged);
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn keeps_files_another_writer_put_in_the_claim() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let output = parent.path().join("launch");
        let staged = StagedOutput::new(&output)?;
        fs_err::write(staged.staging.path().join("measurements.json"), b"new")?;
        fs_err::write(output.join("measurements.json"), b"existing")?;
        assert!(staged.publish().is_err());
        assert_eq!(fs_err::read(output.join("measurements.json"))?, b"existing");
        Ok(())
    }

    #[test]
    fn publishes_with_plain_mkdir_mode() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let plain = parent.path().join("plain");
        fs_err::create_dir(&plain)?;
        let output = parent.path().join("launch");
        let staged = StagedOutput::new(&output)?;
        fs_err::write(staged.staging.path().join("measurements.json"), b"{}")?;
        staged.publish()?;
        assert_eq!(
            fs_err::metadata(&output)?.permissions(),
            fs_err::metadata(&plain)?.permissions()
        );
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 2);
        Ok(())
    }

    fn measurements(firmware: &[u8], uki: &[u8]) -> Result<Vec<String>> {
        let dir = tempfile::tempdir()?;
        Ok(write_snp_igvms(firmware, uki, &[1, 2], dir.path())?.measurements)
    }

    #[test]
    fn snp_measurements_follow_count_uki_and_firmware() -> Result<()> {
        let (firmware, uki) = (fs_err::read(SNP_OVMF)?, vec![0x42; 1 << 16]);
        let baseline = measurements(&firmware, &uki)?;
        assert_eq!(baseline, measurements(&firmware, &uki)?);
        assert_ne!(baseline[0], baseline[1]);
        assert_ne!(baseline, measurements(&firmware, &[0x43; 1 << 16])?);
        let mut other_firmware = firmware.clone();
        let middle = other_firmware.len() / 2;
        other_firmware[middle] ^= 1;
        assert_ne!(baseline, measurements(&other_firmware, &uki)?);
        Ok(())
    }

    #[test]
    fn each_igvm_and_measurement_matches_its_single_count_build() -> Result<()> {
        let (firmware, uki) = (fs_err::read(SNP_OVMF)?, vec![0x42; 1 << 16]);
        let dirs = [
            tempfile::tempdir()?,
            tempfile::tempdir()?,
            tempfile::tempdir()?,
        ];
        let counts = ascending_vcpu_counts(&[2, 1])?;
        let together = write_snp_igvms(&firmware, &uki, &counts, dirs[0].path())?;
        let one = write_snp_igvms(&firmware, &uki, &[1], dirs[1].path())?;
        let two = write_snp_igvms(&firmware, &uki, &[2], dirs[2].path())?;
        assert_eq!(fs_err::read_dir(dirs[0].path())?.count(), 2);
        assert_eq!(
            together.measurements,
            [one.measurements, two.measurements].concat()
        );
        for (name, single) in [("guest-smp1.igvm", &dirs[1]), ("guest-smp2.igvm", &dirs[2])] {
            let igvm = |dir: &tempfile::TempDir| fs_err::read(dir.path().join(name));
            assert!(igvm(&dirs[0])? == igvm(single)?);
        }
        Ok(())
    }

    fn property_names(schema: &serde_json::Value, member: &str) -> Vec<String> {
        schema["properties"][member]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    #[test]
    fn serialized_measurements_use_the_pinned_schema_members() -> Result<()> {
        let schema: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/attestation-spec/boot-manifest.schema.json"
        ))?;
        let dir = tempfile::tempdir()?;
        let snp = write_snp_igvms(
            &fs_err::read(SNP_OVMF)?,
            &[0x42; 1 << 16],
            &[1, 2],
            dir.path(),
        )?;
        let hex = "0f".repeat(48);
        let tdx = TdxLaunchTuple {
            mrtd: hex.clone(),
            rtmr1: hex.clone(),
            rtmr2: hex,
        };
        let json = serde_json::to_value(LaunchMeasurements { tdx, snp })?;
        let keys = |value: &serde_json::Value| {
            value
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&json), ["snp", "tdx"]);
        assert_eq!(keys(&json["tdx"]), property_names(&schema, "tdx"));
        assert_eq!(keys(&json["snp"]), property_names(&schema, "snp"));
        let measurements = json["snp"]["measurements"].as_array().unwrap();
        assert_eq!(measurements.len(), 2);
        for value in measurements {
            let value = value.as_str().unwrap();
            assert!(
                value.len() == 96
                    && value
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            );
        }
        Ok(())
    }
}
