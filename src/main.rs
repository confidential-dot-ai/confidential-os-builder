mod boot_disk;
mod boot_gpu_overlay;
mod boot_manifest;
mod boot_measure;
mod boot_uki;
mod rootfs;
mod staged_output;

use clap::Parser;
use clap_verbosity_flag::Verbosity;
use confos::{
    commands, BuildArgs, IgvmArgs, KernelArgs, KernelSourceArgs, PullArgs, PushArgs, RunArgs,
};

#[derive(Parser)]
#[command(
    name = "confos",
    about = "Confidential OS Builder: confidential VM image builder"
)]
struct Cli {
    #[command(flatten)]
    verbose: Verbosity,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Build the hardened custom kernel (internal)
    #[command(hide = true)]
    Kernel(KernelArgs),
    /// Fetch, patch and stage the pinned kernel source without building it (internal)
    #[command(hide = true)]
    KernelSource(KernelSourceArgs),
    /// Build a measured VM image, or with --root-disk only a read-only root disk
    Build(Box<BuildArgs>),
    /// Build a read-only root disk with dm-verity from a prepared tree
    Rootfs(rootfs::Args),
    /// Build a fixed-size ESP boot disk from a prepared unified kernel image
    BootDisk(boot_disk::Args),
    /// Sign the NVIDIA modules and pack them with the GSP firmware for the boot-worker initrd
    BootGpuOverlay(boot_gpu_overlay::Args),
    /// Build SEV-SNP IGVMs and predict TDX and SEV-SNP launch measurements for a boot disk
    BootMeasure(boot_measure::Args),
    /// Write the confos.boot-manifest/v1 file for a boot disk's measurements
    BootManifest(boot_manifest::Args),
    /// Build the boot-ta or boot-worker unified kernel image with `roothash=measured`
    BootUki(boot_uki::Args),
    /// Generate IGVM files for additional SMP counts from a sealed output
    Igvm(IgvmArgs),
    /// Build and push an image to an OCI registry using oras
    Push(PushArgs),
    /// Pull build files from an OCI registry using oras
    Pull(PullArgs),
    /// Launch a confidential VM from build output directory
    Run(RunArgs),
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let tracing_level = match cli.verbose.log_level() {
        Some(clap_verbosity_flag::log::Level::Error) => tracing::Level::ERROR,
        Some(clap_verbosity_flag::log::Level::Warn) => tracing::Level::WARN,
        Some(clap_verbosity_flag::log::Level::Info) => tracing::Level::INFO,
        Some(clap_verbosity_flag::log::Level::Debug) => tracing::Level::DEBUG,
        Some(clap_verbosity_flag::log::Level::Trace) => tracing::Level::TRACE,
        None => tracing::Level::ERROR,
    };
    let filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing_level.into())
        .from_env_lossy();

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    match &cli.command {
        Commands::Kernel(args) => commands::kernel::run(args),
        Commands::KernelSource(args) => commands::kernel::prepare_source(args),
        Commands::Build(args) => commands::build::run(args),
        Commands::Rootfs(args) => rootfs::run(args),
        Commands::BootDisk(args) => boot_disk::run(args),
        Commands::BootGpuOverlay(args) => boot_gpu_overlay::run(args),
        Commands::BootMeasure(args) => boot_measure::run(args),
        Commands::BootManifest(args) => boot_manifest::run(args),
        Commands::BootUki(args) => boot_uki::run(args),
        Commands::Igvm(args) => commands::igvm::run(args),
        Commands::Push(args) => commands::push::run(args),
        Commands::Pull(args) => commands::pull::run(args),
        Commands::Run(args) => commands::run::run(args),
    }
}
