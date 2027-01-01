use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::boot_gpu_overlay::ensure_path_component;
use crate::boot_measure::LaunchMeasurements;
use crate::boot_uki::Image;
use crate::staged_output::{OutputPath, StagedFile};

const SCHEMA: &str = "confos.boot-manifest/v1";

/// boot-measure writes about 100 bytes per vCPU count; this bounds the read.
const MEASUREMENTS_MAX_BYTES: u64 = 1 << 20;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Boot image the measurements describe
    #[arg(long, value_enum)]
    name: Image,
    /// Release tag, vX.Y.Z
    #[arg(long, value_parser = parse_release_tag)]
    version: ReleaseTag,
    /// Source repository, such as github.com/owner/repo
    #[arg(long, value_parser = parse_source_repo)]
    source_repo: SourceRepo,
    /// Full lowercase commit hash the boot image was built from
    #[arg(long, value_parser = parse_commit)]
    source_commit: Commit,
    /// Kernel version in the boot image
    #[arg(long, value_parser = parse_plain_version)]
    kernel_version: PlainVersion,
    /// NVIDIA driver version in the boot-worker GPU overlay; boot-worker only
    #[arg(long, value_parser = parse_plain_version)]
    nvidia_driver_version: Option<PlainVersion>,
    /// `measurements.json` written by `confos boot-measure`
    #[arg(long)]
    measurements: PathBuf,
    /// New boot manifest file
    output: PathBuf,
}

#[derive(Clone)]
struct ReleaseTag(String);

#[derive(Clone)]
struct SourceRepo(String);

#[derive(Clone)]
struct Commit(String);

#[derive(Clone)]
struct PlainVersion(String);

#[derive(Serialize)]
struct BootManifest<'a> {
    schema: &'static str,
    name: Image,
    version: &'a str,
    source: Source<'a>,
    kernel_version: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    nvidia_driver_version: Option<&'a str>,
    #[serde(flatten)]
    measurements: LaunchMeasurements,
}

#[derive(Serialize)]
struct Source<'a> {
    repo: &'a str,
    commit: &'a str,
}

pub(crate) fn run(args: &Args) -> Result<()> {
    let new_output = OutputPath::resolve(&args.output)?;
    let manifest = canonical_json(&boot_manifest(args)?)?;
    let file = StagedFile::new(&new_output, "boot-manifest.json", "boot manifest")?;
    fs_err::write(file.image(), manifest)?;
    file.publish()
}

fn boot_manifest(args: &Args) -> Result<BootManifest<'_>> {
    let driver = args.nvidia_driver_version.as_ref().map(|v| v.0.as_str());
    Ok(BootManifest {
        schema: SCHEMA,
        name: args.name,
        version: &args.version.0,
        source: Source {
            repo: &args.source_repo.0,
            commit: &args.source_commit.0,
        },
        kernel_version: &args.kernel_version.0,
        nvidia_driver_version: checked_driver_version(args.name, driver)?,
        measurements: read_measurements(&args.measurements)?,
    })
}

fn canonical_json(manifest: &BootManifest) -> Result<Vec<u8>> {
    // INVARIANT: keys are ASCII and every leaf is a string, so sorted compact serde_json output is RFC 8785 JCS.
    let sorted_keys = serde_json::to_value(manifest)?;
    Ok(serde_json::to_vec(&sorted_keys)?)
}

fn parse_release_tag(version: &str) -> Result<ReleaseTag> {
    let is_tag = version
        .strip_prefix('v')
        .is_some_and(are_three_plain_decimals);
    ensure!(is_tag, "{version:?} is not a release tag vX.Y.Z");
    Ok(ReleaseTag(version.to_owned()))
}

fn are_three_plain_decimals(dotted: &str) -> bool {
    let numbers: Vec<&str> = dotted.split('.').collect();
    numbers.len() == 3 && numbers.iter().all(|n| is_plain_decimal(n))
}

fn is_plain_decimal(number: &str) -> bool {
    let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    digits && (number == "0" || !number.starts_with('0'))
}

/// Accepts two or more non-empty `/`-separated segments of printable ASCII, such as `host/owner/repo`.
fn parse_source_repo(repo: &str) -> Result<SourceRepo> {
    let printable = repo.bytes().all(|b| b.is_ascii_graphic());
    let segments: Vec<&str> = repo.split('/').collect();
    ensure!(
        printable && segments.len() >= 2 && segments.iter().all(|s| !s.is_empty()),
        "{repo:?} is not a source repository such as github.com/owner/repo"
    );
    Ok(SourceRepo(repo.to_owned()))
}

fn parse_commit(commit: &str) -> Result<Commit> {
    ensure!(
        is_lowercase_hex(commit, 40),
        "{commit:?} is not a full lowercase commit hash"
    );
    Ok(Commit(commit.to_owned()))
}

fn parse_plain_version(version: &str) -> Result<PlainVersion> {
    ensure_path_component(version)?;
    Ok(PlainVersion(version.to_owned()))
}

fn checked_driver_version(image: Image, version: Option<&str>) -> Result<Option<&str>> {
    match (image, version) {
        (Image::BootTa, None) => Ok(None),
        (Image::BootTa, Some(_)) => bail!("boot-ta does not take --nvidia-driver-version"),
        (Image::BootWorker, None) => bail!("boot-worker needs --nvidia-driver-version"),
        (Image::BootWorker, Some(version)) => Ok(Some(version)),
    }
}

fn read_measurements(path: &Path) -> Result<LaunchMeasurements> {
    let bytes = read_at_most(path, MEASUREMENTS_MAX_BYTES)?;
    let not_boot_measure_output = || format!("{} is not boot-measure output", path.display());
    let measurements: LaunchMeasurements =
        serde_json::from_slice(&bytes).with_context(not_boot_measure_output)?;
    let document: Value = serde_json::from_slice(&bytes)?;
    ensure!(are_objects(&document), not_boot_measure_output());
    ensure_launch_digests(&measurements).with_context(not_boot_measure_output)?;
    Ok(measurements)
}

fn read_at_most(path: &Path, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs_err::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "{} is larger than {max} bytes",
        path.display()
    );
    Ok(bytes)
}

/// Serde also decodes a struct from a JSON array; boot-measure writes only objects.
fn are_objects(document: &Value) -> bool {
    document.is_object() && document["tdx"].is_object() && document["snp"].is_object()
}

fn ensure_launch_digests(measurements: &LaunchMeasurements) -> Result<()> {
    let snp = &measurements.snp.measurements;
    ensure_hex384("tdx.mrtd", &measurements.tdx.mrtd)?;
    ensure_hex384("tdx.rtmr1", &measurements.tdx.rtmr1)?;
    ensure_hex384("tdx.rtmr2", &measurements.tdx.rtmr2)?;
    ensure!(!snp.is_empty(), "snp.measurements is empty");
    for digest in snp {
        ensure_hex384("snp.measurements", digest)?;
    }
    Ok(())
}

fn ensure_hex384(member: &str, value: &str) -> Result<()> {
    let is_hex384 = is_lowercase_hex(value, 96);
    ensure!(is_hex384, "{member} is not 96 lowercase hex digits");
    Ok(())
}

fn is_lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
