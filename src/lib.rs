pub mod igvm;
pub mod kernel;
pub mod kernel_cache;
pub mod manifest;
pub mod qemu;
pub mod tools;

use std::path::{Path, PathBuf};

/// Which confidential-VM platform(s) `confos build` should emit
/// measurements for. The artifact set (disk + UKI + IGVM) is the same
/// across platforms; this just toggles which measurement passes run
/// and which manifest fields get populated.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildPlatform {
    /// AMD SEV-SNP: build IGVM variants and populate `snp_variants[]`.
    Snp,
    /// Intel TDX: compute MRTD + RTMR[1] + RTMR[2] and populate `tdx`.
    Tdx,
    /// Both — default. Produces a manifest that attests on either fleet.
    Both,
}

impl BuildPlatform {
    pub fn needs_snp(self) -> bool {
        matches!(self, BuildPlatform::Snp | BuildPlatform::Both)
    }
    pub fn needs_tdx(self) -> bool {
        matches!(self, BuildPlatform::Tdx | BuildPlatform::Both)
    }
}

/// Inputs to the kernel build, shared by `confos kernel` and `confos build`
/// (which runs the kernel step itself). One struct so a new kernel input is
/// declared once instead of in both subcommands.
#[derive(clap::Args, Clone, Default)]
pub struct KernelInputs {
    /// Optional kernel config fragment, merged after required + hardening.
    /// Omitted: confos builds only its hardened required + hardening baseline.
    /// Lets a project enable extra kernel symbols without modifying confos.
    #[arg(long, value_name = "PATH")]
    pub kernel_config_fragment: Option<PathBuf>,

    /// X.509 certificate (PEM) of the key that will sign out-of-tree
    /// modules, overriding the committed default
    /// (`kernel/module-signing.crt`). Built into the kernel's system
    /// keyring, so modules signed with the matching private key load under
    /// lockdown — and so changing it changes the measurement. Pass this only
    /// to sign with your own key. See docs/module-signing.md.
    #[arg(long, value_name = "PATH")]
    pub module_signing_cert: Option<PathBuf>,

    /// Extra packages for the kernel-builder tools tree (build-time tools a
    /// fragment needs, e.g. `dwarves` for CONFIG_DEBUG_INFO_BTF). Repeatable
    /// and comma-separated.
    #[arg(
        long = "kernel-builder-package",
        value_name = "PKG",
        value_delimiter = ','
    )]
    pub kernel_builder_package: Vec<String>,
}

#[derive(clap::Args)]
pub struct KernelArgs {
    /// Ensure the kernel-builder tools tree even on a kernel cache hit
    /// (needed by subsequent out-of-tree GPU module staging).
    #[arg(long)]
    pub ensure_tools: bool,

    /// Force rebuild even if cache is current
    #[arg(short, long)]
    pub force: bool,

    /// Output directory.
    #[arg(short, long, default_value = "output/kernel")]
    pub output: PathBuf,

    #[command(flatten)]
    pub kernel_inputs: KernelInputs,
}

/// `confos kernel-source`: the pinned, patched kernel tree the build
/// compiles, prepared the same way but left as source for the ACPI harness.
/// Its tools tree is built beside the production one with the harness's
/// QEMU, Python and static libc, which the measured toolchain must not carry.
#[derive(clap::Args)]
pub struct KernelSourceArgs {
    /// Output directory; the tree lands at `<output>/linux-<version>`.
    #[arg(short, long, default_value = "output/kernel-source")]
    pub output: PathBuf,

    /// Boot the harness (tests/acpi/run.py) against the prepared tree inside
    /// the tools tree; results land in `<output>/results`.
    #[arg(long)]
    pub acpi_harness: bool,

    /// Arguments after `--` go to run.py, e.g. `--jobs 4`.
    #[arg(last = true, value_name = "RUN_PY_ARG")]
    pub harness_args: Vec<String>,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// Output directory from confos build
    #[arg(default_value = "output/base")]
    pub dir: PathBuf,

    /// Forward a host port to a guest port (HOST:GUEST, e.g. 8080:80). Repeatable.
    #[arg(long, value_name = "HOST:GUEST")]
    pub port_forward: Vec<String>,

    /// Path to QEMU binary
    #[arg(long, default_value = "qemu-system-x86_64", env = "CONFOS_QEMU_BIN")]
    pub qemu_bin: String,

    /// Path to OVMF firmware (overrides manifest; needed for --skip-igvm images on KVM)
    #[arg(long, env = "CONFOS_FIRMWARE")]
    pub firmware: Option<PathBuf>,

    /// Set `HOST_DATA` to exactly 64 lowercase hex characters. Requires the SEV-SNP tier.
    #[arg(long, value_name = "HEX", value_parser = parse_host_data)]
    pub host_data: Option<[u8; 32]>,

    /// Attach an existing ISO file as a read-only CD-ROM. Repeatable.
    #[arg(long = "cdrom", value_name = "ISO")]
    pub cdroms: Vec<PathBuf>,

    /// vCPU count (1-1024). SEV-SNP requires a matching manifest variant.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=1024))]
    pub smp: Option<u32>,

    /// Attach an ephemeral encrypted scratch disk of this size (e.g. "20G") as
    /// the backing for declared writable state directories. Creates a fresh raw
    /// disk in the output directory and attaches it with serial=confai-scratch.
    /// The guest initrd encrypts and reformats it on every boot. Under SNP or
    /// TDX, guest-memory protection hides the per-boot key from the host; a
    /// plain VM provides no such protection.
    #[arg(long, value_name = "SIZE")]
    pub scratch: Option<String>,
}

fn parse_host_data(value: &str) -> Result<[u8; 32], String> {
    let mut bytes = [0; 32];
    if value.bytes().any(|b| b.is_ascii_uppercase())
        || hex::decode_to_slice(value, &mut bytes).is_err()
    {
        return Err("expected exactly 64 lowercase hex characters (32 bytes)".into());
    }
    Ok(bytes)
}

#[derive(clap::Args)]
pub struct BuildArgs {
    /// Output directory for artifacts (IGVM, UKI, manifest, disk image):
    /// a single directory name under `output/`, not `kernel` (the kernel cache)
    #[arg(default_value = "base", value_parser = parse_image_name)]
    pub name: PathBuf,

    /// Path to cloud-init user-data file to optionally include in the image
    #[arg(short, long)]
    pub cloud_init: Option<PathBuf>,

    /// Directory of extra files to bake into the image. Contents are copied
    /// into the image filesystem root, layered on top of the base image.
    #[arg(short = 'e', long, value_name = "DIR")]
    pub extra: Option<PathBuf>,

    /// Extra package to install in the base image. Repeatable and
    /// comma-separated. Passed through to mkosi as `--package`.
    #[arg(
        short = 'p',
        long = "package",
        value_name = "PKG",
        value_delimiter = ','
    )]
    pub package: Vec<String>,

    /// Extra package to install in the kernel-builder tools tree (where the
    /// custom kernel is compiled), not the final image. Repeatable and
    /// comma-separated. Use for build-time tools a fragment needs — e.g.
    /// `dwarves` (pahole) when the fragment enables CONFIG_DEBUG_INFO_BTF.
    /// Twin of `--package`, routed to the kernel-builder mkosi run.
    #[command(flatten)]
    pub kernel_inputs: KernelInputs,

    /// Path to a post-install script to run during the build. Passed through
    /// to mkosi as --postinst-script, with --with-network=yes so the script
    /// can download resources from the network.
    #[arg(short = 's', long, value_name = "FILE")]
    pub script: Option<PathBuf>,

    /// Which confidential-VM platform(s) to measure for. `both` (default)
    /// emits SNP IGVM variants AND a TDX measurement block in the manifest.
    /// `snp` is IGVM-only (no TDX measurements). `tdx` skips IGVM
    /// generation entirely — same shape as the legacy `--skip-igvm`.
    #[arg(long, value_enum, default_value = "both")]
    pub platform: BuildPlatform,

    /// DEPRECATED: alias for `--platform tdx`. Use that instead.
    /// Skip IGVM generation (produce only disk + UKI, no SNP measurement).
    #[arg(long)]
    pub skip_igvm: bool,

    /// Path to OVMF firmware binary used for SNP launch. Must be confos's
    /// edk2 build that includes the IgvmHobArea region (region type 0x200),
    /// because IGVM construction injects the UKI/shim into that area. The
    /// upstream Ubuntu OVMF does NOT have this region and will fail
    /// IGVM build.
    #[arg(long, env = "CONFOS_FIRMWARE", default_value = "output/OVMF.fd")]
    pub firmware: PathBuf,

    /// Path to OVMF firmware binary used for TDX measurement. Defaults to the
    /// firmware vendored at `firmware/OVMF.inteltdx.fd` — the unified,
    /// `-bios`-bootable Intel TDX build (TDVF) that KubeVirt's virt-launcher
    /// boots a TD with, so the manifest measures exactly what the guest runs.
    ///
    /// Do NOT point this at the plain `/usr/share/ovmf/OVMF.fd`: that is the
    /// split/pflash CODE image, and while `tdx-measure` can still hash it, it
    /// does NOT execute as a TD `-bios` firmware — the guest hangs silently
    /// with zero console output (verified on b200: OVMF.fd → 0 bytes, the
    /// vendored inteltdx → boots to `tdx: Guest detected` → Linux). Since
    /// KubeVirt boots TDX via `-bios`, the firmware whose bytes the manifest
    /// measures MUST be the -bios-bootable one, or `c8s install --measurements
    /// <manifest mrtd>` can never match a live quote (confidential-metal#82).
    /// The firmware is vendored rather than apt-installed because Ubuntu's
    /// `ovmf` ships only the non-bootable OVMF.fd, `ovmf-inteltdx` is absent
    /// on noble, and resolute's is an MS-keys `.ms.fd` — see firmware/README.
    ///
    /// If --platform is `snp`, this firmware is ignored. If --platform is
    /// `tdx` or `both`, the TDX `mrtd` in the manifest is the hash of
    /// THIS firmware (not --firmware).
    #[arg(
        long = "tdx-firmware",
        env = "CONFOS_TDX_FIRMWARE",
        default_value = "firmware/OVMF.inteltdx.fd"
    )]
    pub tdx_firmware: PathBuf,

    /// RAM for VM (QEMU-style suffix, e.g. "4G")
    #[arg(long, default_value = "4G")]
    pub memory: String,

    /// SMP counts to generate IGVM variants for. Each value produces one
    /// `guest-smp{N}.igvm` file alongside a manifest entry under
    /// `variants[]`. Defaults to the standard powers-of-two set so a
    /// single `confos build` is enough to serve any common vCPU topology;
    /// `confos igvm` is then only needed for unusual SMP values or repair.
    #[arg(long, num_args = 1.., default_values_t = [2u32, 4, 8, 16])]
    pub smp: Vec<u32>,

    /// Enable an mkosi profile from `mkosi/base/mkosi.profiles/<NAME>/`.
    /// Repeatable. Profiles compose extra config (packages, systemd units,
    /// files) into the base image at build time. Each enabled profile may
    /// also trigger pre-build hooks (e.g. fetching binaries from GHCR).
    /// Shipped profiles: `attest` adds the attestation-api HTTP service;
    /// `gpu` adds the NVIDIA stack; `attest-gpu` combines both; `ssh`
    /// adds OpenSSH with first-boot host keys; and `dev` adds serial
    /// autologin and the ttyS0 boot argument while retaining the immutable
    /// root. Pair `dev` with `--kernel-config-fragment kernel/dev.config`
    /// to enable the UART driver.
    #[arg(long = "profile", value_name = "NAME")]
    pub profiles: Vec<String>,

    /// Enable an mkosi profile from an out-of-tree directory. The directory
    /// (which must contain an mkosi.conf) is copied under
    /// `mkosi/base/mkosi.profiles/<basename>` for the build's duration and
    /// enabled as if passed via `--profile <basename>`. Repeatable; the
    /// basename must not collide with an in-tree profile, and if it is also
    /// named via `--profile`, that position decides the config-merge order.
    /// The basename is load-bearing: sync hooks that self-reference their
    /// profile path (`$SRCDIR/mkosi.profiles/<name>/...`) only resolve if
    /// the directory keeps the name they were written for.
    #[arg(long = "profile-dir", value_name = "DIR")]
    pub profile_dirs: Vec<PathBuf>,

    /// Write VALUE (newline-terminated) to
    /// `mkosi/base/mkosi.local/.confos-sync-inputs/<NAME>` before the build,
    /// for profile sync hooks to read. mkosi runs under sudo with a stripped
    /// environment, so this is the sanctioned way to hand a value (e.g. a
    /// component ref) to a profile's mkosi.sync without writing into this
    /// repo's tree by hand. Repeatable.
    #[arg(long = "sync-input", value_name = "NAME=VALUE", value_parser = parse_sync_input)]
    pub sync_inputs: Vec<SyncInput>,

    /// Build only `output/<NAME>/rootfs.raw`: the image tree of the selected profiles,
    /// packed by `confos rootfs` under sudo. Rejects --platform, --skip-igvm, --memory and --smp.
    #[arg(long, conflicts_with_all = ["platform", "skip_igvm", "memory", "smp"])]
    pub root_disk: bool,
}

/// A `--sync-input NAME=VALUE` pair, split and validated by clap so a bad
/// spec fails as a usage error before the build touches the checkout.
#[derive(Clone, Debug)]
pub struct SyncInput {
    pub name: String,
    pub value: String,
}

/// Charset shared by staged file/profile names: safe as a filesystem path
/// component and as an mkosi `--profile=` value (no separators, no shell
/// metacharacters).
pub(crate) fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// INVARIANT: `output/<name>` is a direct child of `output/` other than the kernel cache.
fn parse_image_name(name: &str) -> Result<PathBuf, String> {
    if !is_one_directory_name(name) {
        return Err(format!("{name:?} is not a single directory name"));
    }
    if is_kernel_cache(name) {
        return Err(format!(
            "{name:?} is the kernel cache ({})",
            kernel_cache::KERNEL_OUT_DIR
        ));
    }
    Ok(PathBuf::from(name))
}

/// A name that `Path::join` appends as exactly one new directory.
fn is_one_directory_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains('/')
}

fn is_kernel_cache(name: &str) -> bool {
    Path::new("output").join(name) == Path::new(kernel_cache::KERNEL_OUT_DIR)
}

/// NAME becomes a file under mkosi.local, so it gets the same charset
/// restriction as profile names.
fn parse_sync_input(spec: &str) -> Result<SyncInput, String> {
    let Some((name, value)) = spec.split_once('=') else {
        return Err(format!("wants NAME=VALUE, got {spec:?}"));
    };
    if !is_safe_name(name) {
        return Err(format!("name {name:?} must match [A-Za-z0-9_-]+"));
    }
    Ok(SyncInput {
        name: name.to_string(),
        value: value.to_string(),
    })
}

#[derive(clap::Args)]
pub struct IgvmArgs {
    /// Build output directory (from confos build)
    pub dir: PathBuf,

    /// SMP counts to generate IGVM files for (e.g. --smp 1 2 4 8)
    #[arg(long, required = true, num_args = 1..)]
    pub smp: Vec<u32>,

    /// Path to OVMF firmware binary
    #[arg(long, env = "CONFOS_FIRMWARE")]
    pub firmware: PathBuf,
}

#[derive(clap::Args)]
pub struct PushArgs {
    /// Directory to push (output from `confos build`)
    pub dir: PathBuf,

    /// OCI registry (e.g. ghcr.io/confidential-dot-ai/confidential-os-builder)
    #[arg(
        long,
        env = "CONFOS_OCI_REGISTRY",
        default_value = "ghcr.io/confidential-dot-ai/confidential-os-builder"
    )]
    pub registry: String,

    /// Image tag [default: the basename of <DIR>]
    #[arg(long)]
    pub tag: Option<String>,

    /// Build a CDI-compatible single-layer tar+gzip image (for KubeVirt CDI importer).
    ///
    /// When set, all files are packed into one `application/vnd.oci.image.layer.v1.tar+gzip`
    /// layer where `disk.raw` lives under `disk/` and other files sit at the tar root.
    #[arg(long, default_value_t = false)]
    pub cdi: bool,

    /// Write the pushed manifest's digest (`sha256:<hex>`) to this file
    #[arg(long, value_name = "PATH")]
    pub digest_file: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct PullArgs {
    /// Image reference to pull (e.g. "ghcr.io/confidential-dot-ai/confidential-os-builder:base")
    pub image: String,

    /// Directory to pull into [default: output/<tag from IMAGE>]
    pub dir: Option<PathBuf>,
}

pub mod commands {
    pub mod build;
    pub mod igvm;
    pub mod kernel;
    pub mod pull;
    pub mod push;
    pub mod run;
}

/// Current UTC time to the second, e.g. `2026-07-09T12:34:56Z`.
pub(crate) fn utc_now_rfc3339() -> String {
    rfc3339_seconds(jiff::Timestamp::now())
}

fn rfc3339_seconds(instant: jiff::Timestamp) -> String {
    instant.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::parse_sync_input;

    #[test]
    fn rfc3339_seconds_drops_the_fraction_and_uses_z() {
        let instant: jiff::Timestamp = "2026-07-09T14:34:56.987654321+02:00".parse().unwrap();
        assert_eq!(super::rfc3339_seconds(instant), "2026-07-09T12:34:56Z");
    }

    #[test]
    fn parse_sync_input_splits_on_first_eq() {
        for (spec, name, value) in [
            ("c8s-ref=3a2517b", "c8s-ref", "3a2517b"),
            ("k=a=b", "k", "a=b"),
            ("empty=", "empty", ""),
        ] {
            let input = parse_sync_input(spec).unwrap();
            assert_eq!((input.name.as_str(), input.value.as_str()), (name, value));
        }
    }

    #[test]
    fn parse_sync_input_rejects_bad_specs() {
        for bad in ["no-eq", "=value", "a/b=x", "a b=x"] {
            assert!(
                parse_sync_input(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }
}
