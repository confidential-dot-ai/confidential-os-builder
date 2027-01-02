# Confidential OS Builder

[![Test](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/test.yml?query=branch%3Amain)
[![Base image](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/base.yml/badge.svg?branch=main)](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/base.yml?query=branch%3Amain)
[![General-purpose images](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/general-purpose.yml/badge.svg?branch=main)](https://github.com/confidential-dot-ai/confidential-os-builder/actions/workflows/general-purpose.yml?query=branch%3Amain)

Confidential OS Builder (`confos`) is a confidential VM image builder for
AMD SEV-SNP and Intel TDX. It produces bit-identical, attestable disk images
from declarative configuration. The `build` command builds a dm-verity
protected root filesystem, bundles it into a Unified Kernel Image (UKI),
wraps it in an IGVM for measured launch on SNP hardware, and precomputes the
TDX measurement registers for the same artifacts (see [Scope](#scope)).

## Running confos-built VMs

You can use the base images built by `confos` without installing the tool.

```
mkdir confos-base; cd confos-base
oras pull ghcr.io/confidential-dot-ai/confidential-os-builder:base
qemu-system-x86_64 \
  -machine q35 \
  -kernel uki.efi \
  -drive if=pflash,format=raw,readonly=on,file=OVMF.fd \
  -drive file=disk.raw,format=raw,if=virtio \
  -smp 1 -m 4G -nographic
```

| Document | What it covers |
|----------|---------------|
| [Tutorial](docs/TUTORIAL.md) | Guided first session: build, boot, deploy a workload, find the measurements |
| [Verifying](docs/VERIFYING.md) | How a relying party verifies artifacts, attests running guests, reproduces builds |
| [Threat model](docs/THREAT_MODEL.md) | What confos images defend against, trust assumptions, explicit non-goals |
| [Deploying](docs/DEPLOYING.md) | Production host requirements, KubeVirt, scratch disks, operational policy |
| [General-purpose images](docs/GENERAL-PURPOSE.md) | Opt-in CPU/GPU CVMs: Docker, package installs, open networking and SSH; GPU adds CDI and NCCL |
| [User-data key release](docs/USER-DATA-KEY-RELEASE.md) | The protocol a general-purpose guest uses to fetch its disk key from a tenant-run service at boot |
| [Manifest reference](docs/MANIFEST.md) | Every `manifest.json` field and its role in verification |
| [Versioning](docs/VERSIONING.md) | Version scheme and what invalidates published measurements |
| [Concepts](docs/CONCEPTS.md) | Ground-up explanations: UEFI, UKI, dm-verity, IGVM, measured boot |
| [Architecture](docs/ARCHITECTURE.md) | Codebase map and design invariants, for contributors |
| [Reproducibility](docs/REPRODUCIBILITY.md) | How bit-identical builds are achieved, prior art, open questions |
| [Kernel configuration](docs/KERNEL_CONFIGURATION.md) | The hardened kernel config: every KSPP recommendation we deviate from, and why |
| [FAQ](docs/FAQ.md) | Positioning vs. mkosi/Constellation, security model questions, practicalities |


## Installation

Confidential OS Builder runs on Ubuntu Linux. Clone the confos repo and run `bin/setup` to install everything you'll need (mkosi v27, qemu utils, swtpm, rust, cargo-nextest).

```bash
git clone https://github.com/confidential-dot-ai/confidential-os-builder.git
cd confidential-os-builder
bin/setup
bin/confos --help # builds confos using cargo and then runs it
```

The build host needs to be a real Linux system with `sudo` and the kernel/userns capabilities to run mkosi's sandbox. Most rootless dev containers can't — their nested user namespace can't `chown` to arbitrary uids/gids during package extraction, which mkosi requires.

### Developing

`bin/test` runs the test suite (`cargo nextest run`); `bin/lint` applies
rustfmt (rewriting files in place) and runs clippy over all targets. CI runs both, plus a `cargo deny check` gate for
dependency licenses and advisories (`deny.toml`) — if your change touches
`Cargo.toml`/`Cargo.lock`, run that too before opening a PR.
Each package under `crates/` has its own lock file; test it with
`cargo nextest run --manifest-path crates/<crate>/Cargo.toml`.

To exercise the root disk builder on Linux, install the build tools listed
under `confos rootfs` plus `fsck.erofs`, `sfdisk` and `veritysetup`, then run
`cargo test --bin confos rootfs -- --ignored`. For the boot disk builder,
install `systemd-repart`, `mkfs.vfat`, mtools and `sfdisk`, then run
`cargo test --bin confos boot_disk -- --ignored` and
`cargo test --test boot_disk -- --ignored`. For launch measurements, also
install `ukify`, then run `cargo test --test boot_measure -- --ignored`. The
boot UKI tests also read `linuxx64.efi.stub` and `systemd-bootx64.efi` from
`/usr/lib/systemd/boot/efi` (Ubuntu package `systemd-boot-efi`); run them with
`cargo test --test boot_uki -- --ignored`. The GPU overlay tests need `openssl`,
`cpio` and a kernel `sign-file` (`CONFOS_TEST_SIGN_FILE`, or Linux headers);
run them with `cargo test --bin confos boot_gpu_overlay -- --ignored`.
CI runs all of these with
`cargo nextest run --run-ignored only -E 'not binary(=kernel)'`; the
`tests/kernel.rs` tests need a kernel build under systemd-nspawn (root) or a
prebuilt image and run only by hand.

On Linux, run the cloud-init and writable-state regressions with:

```bash
bin/host-deps cloud-init
sudo tests/immutable-root.sh
```

The suite uses the installed cloud-init package and executes the complete
finalization and init scripts in a disposable chroot and private mount
namespace. Hardware setup and `switch_root` use test shims; filesystem
isolation checks use real OverlayFS mounts. This requires root and mount
namespace support, and does not replace a full image boot test. CI installs
cloud-init from the committed snapshot for the runner's Ubuntu release,
which can differ from the image's release. For image-package coverage, run
the suite in an environment matching the image's Ubuntu release and snapshot.

Run the `mkosi/boot-initrd` init regressions with `sudo tests/boot-initrd.sh`;
the cases with no root disk, with no root partitions and with no `opkeydata`
disk each wait 30 seconds.

## Scope

Confidential OS Builder builds **confidential VM images for AMD SEV-SNP and Intel TDX** —
measurable, dm-verity-protected, attestable VM images that boot inside an L0
hypervisor. The same UKI + disk artifacts boot under both TEEs; the manifest
records the platform-specific reference measurements alongside each other:

| Platform | Measurement registers in the manifest | Firmware |
|----------|---------------------------------------|----------|
| **SEV-SNP** | one entry per `--smp` in `snp_variants[]`: launch digest, IGVM file, page/VMSA counts | confos's IGVM-aware edk2 fork (default `output/OVMF.fd`) |
| **Intel TDX** | singleton `tdx`: `mrtd`, `rtmr1`, `rtmr2` (RTMR[0] floats by design — see "Trusted DSDT" below) | upstream OVMF with TDVF (default `/usr/share/ovmf/OVMF.fd`) |

Confidential OS Builder is **not** a builder for host/hypervisor images that themselves run
other VMs: the guest-oriented kernel, dm-verity initrd, and trusted-DSDT
policy are all designed for the guest side of the trust boundary. For a
plain host or hypervisor image, use a general-purpose image builder such as
mkosi directly.

## Usage


### `confos build` — build a VM image

Produces `output/<name>/{disk.raw, uki.efi, manifest.json, roothash}` and (unless `--platform tdx`/`--skip-igvm`) one `guest-smp<N>.igvm` per `--smp` value. With `--root-disk` it produces only `output/<name>/rootfs.raw` (see [`confos rootfs`](#confos-rootfs--build-a-separate-read-only-root-disk)) and clears the rest of `output/<name>/`.

One build at a time per checkout: builds stage into shared paths (`mkosi.local/`, `mkosi.profiles/`, `mkosi.output/`, `output/`), so `confos build` holds an exclusive lock on `.confos-build.lock` for the run and a second build in the same checkout exits immediately rather than corrupting the first. To build two images at once, use two checkouts. The kernel releases the lock when the process ends. A build that is killed, interrupted with Ctrl-C or fails to clean up leaves `mkosi/base/mkosi.local/` and `.confos-build-staged` behind, and the next build refuses to start. Once no process from that build is still running (`pgrep -af 'mkosi|systemd-nspawn|systemd-repart|confos'`), remove both (`sudo rm -rf mkosi/base/mkosi.local .confos-build-staged`) and rerun the prep that staged into it (for example `bin/confos-fetch-*`).

```bash
confos build [OPTIONS] [NAME]
```

| Arg / flag | Default | Purpose |
|---|---|---|
| `NAME` | `base` | Subdirectory under `output/` for build artifacts: one directory name, not `kernel` (the kernel cache). |
| `-c, --cloud-init <PATH>` | (none) | Standard NoCloud `#cloud-config` user-data, baked into the measured root at `/var/lib/cloud/seed/nocloud/user-data`. Only NoCloud is enabled, its payload source is pinned to this directory, and attached `cidata` disks are ignored. Cloud-init is disabled if either seed file is missing; an existing profile disable marker is preserved. SMBIOS metadata remains host-controlled (see the [threat model](docs/THREAT_MODEL.md#design-decisions-with-security-implications)). At runtime it can write under `/var`, `/home`, `/root`, and `/tmp`, but the immutable root prevents writes to undeclared paths under `/etc` and `/usr`. Bake packages and configuration with `--package` and `--extra` instead (see the [tutorial](docs/TUTORIAL.md)). |
| `-e, --extra <DIR>` | (none) | Directory whose contents are recursively copied **on top of** mkosi's base image filesystem. File modes and symlinks are preserved. Use this to bake binaries, systemd units, configuration files, etc. into the verity root. Measured. |
| `-p, --package <PKG>` | (none) | Extra apt package to install in the base image. Repeatable, also accepts comma-separated lists (`-p curl,jq,iproute2` or `-p curl -p jq`). Passed through to mkosi as `--package=`. |
| `--kernel-config-fragment <PATH>` | (none) | Extra kernel config fragment (kconfig `merge_config.sh` format) merged after confos's three always-applied fragments (`required.config` + `hardening.config` + `confidential.config`). Omitted → confos's hardened baseline kernel. Lets a project enable extra kernel symbols without modifying confos. The build rewrites its lineage's snapshot, `config-x86_64-<fragment stem>.snapshot` beside the fragment, in the caller's own tree (see [Snapshots](#snapshots)). |
| `--kernel-builder-package <PKG>` | (none) | Extra package installed into the kernel-builder tools tree (where the custom kernel is compiled), not the guest image. Repeatable and comma-separated. Use for build-time tools a fragment needs — e.g. `dwarves` (pahole) when the fragment enables `CONFIG_DEBUG_INFO_BTF`. |
| `-s, --script <FILE>` | (none) | mkosi post-install script (`--postinst-script`) run inside the image build with network enabled, so it can download resources. Measured — the script's effects land in the verity root. |
| `--profile <NAME>` | (none) | Enable a shipped or externally staged mkosi profile. Repeatable and composable (`--profile attest --profile ssh`). Shipped profiles: `dev` adds passwordless serial-root autologin and `console=ttyS0` while keeping the production root layout; pair it with `--kernel-config-fragment kernel/dev.config`, and never deploy it because the host controls the serial port. `attest` adds the digest-pinned attestation-api service. `ssh` adds OpenSSH; its host keys regenerate on the unattested `/etc/ssh` state overlay. `gpu` and `attest-gpu` add the NVIDIA stack and GPU-capable attestation. `general-purpose` provides opt-in mutable packages/containers and open networking; compose with `ssh`, `attest` and `kernel/general-purpose.config`. `general-purpose-gpu` adds NVIDIA/CUDA/NCCL to that shared profile; compose with `general-purpose`, `gpu`, `attest-gpu`, `ssh` and `kernel/general-purpose-gpu.config` (see [General-purpose images](docs/GENERAL-PURPOSE.md)). The c8s profile lives in the c8s repository and is staged with `--profile-dir` (see [docs/C8S-IMAGE.md](docs/C8S-IMAGE.md)). Every profile changes the image measurement. |
| `--profile-dir <DIR>` | (none) | Enable an mkosi profile that lives **outside** this repo, so a consumer repo can own its image profile while confos stays the builder. `DIR` must contain an `mkosi.conf`; it is copied to `mkosi/base/mkosi.profiles/<basename>/` for the build's duration and enabled as if passed via `--profile <basename>`, then removed. Repeatable. The basename is load-bearing — sync hooks that self-reference their own profile path (`$SRCDIR/mkosi.profiles/<name>/…`) only resolve if the directory keeps the name they were written for — and it must not collide with a shipped profile. Naming the same basename in `--profile` too pins its position in the config-merge order. The directory must be self-contained: symlinks and relative `Include=` paths in its config tree that leave it are rejected, since staging re-parents both (links under its own `mkosi.extra/` are exempt — those resolve inside the built image). The root is immutable at runtime; if the profile's workload writes anywhere outside `/var`, `/home`, `/root`, `/tmp` (rke2's `/etc/rancher`, say), declare each such directory — which must already exist in the image — one per line in `mkosi.extra/usr/lib/confai/state.d/<NN-name>.conf`, and the initrd gives it an ephemeral writable overlay. Changes the image measurement exactly as an in-tree profile would. |
| `--sync-input <NAME=VALUE>` | (none) | Write `VALUE` (newline-terminated) to `mkosi/base/mkosi.local/.confos-sync-inputs/<NAME>` before the build, for a profile's `mkosi.sync` hook to read. mkosi runs under `sudo` with a stripped environment, so this is the sanctioned way to hand a profile a build-time value (e.g. a component git ref) without hand-editing files in this repo. Repeatable; `NAME` must match `[A-Za-z0-9_-]+`. The files are removed after the build; after an interrupted build, the next one refuses to start (see above) rather than reuse them. |
| `--root-disk` | off | Build the image tree of the selected profiles as a directory and pack it with `confos rootfs` under `sudo` into `rootfs.raw`. Rejects `--platform`, `--skip-igvm`, `--memory` and `--smp`; the firmware flags are accepted and unused. |
| `--platform <snp\|tdx\|both>` | `both` | Which confidential-VM platform(s) to measure for. `both` emits both `snp_variants[]` IGVM measurements AND a singleton `tdx` measurement block. `snp` is IGVM-only. `tdx` skips IGVM and only computes the TDX registers. The same UKI + disk artifacts feed both measurement paths. |
| `--skip-igvm` | off | DEPRECATED — accepted as an alias for `--platform tdx` so older shell wrappers keep working. The combination `--skip-igvm --platform snp` is rejected (it asks for an SNP launch digest while also opting out of IGVM generation). |
| `--firmware <PATH>` | `output/OVMF.fd` (env: `CONFOS_FIRMWARE`) | OVMF firmware binary used for SNP launch. Must be confos's edk2 build with the `IgvmHobArea` region (region type 0x200) — IGVM construction injects UKI/shim/cert bytes into that area. Ubuntu's stock OVMF does not have this region and will fail IGVM build. |
| `--tdx-firmware <PATH>` | `/usr/share/ovmf/OVMF.fd` (env: `CONFOS_TDX_FIRMWARE`) | OVMF firmware used for TDX measurement. Must be a build with TDVF code paths compiled in (the `ovmf` package binary works). confos's IGVM-aware firmware does NOT include TDVF — a TDX guest booted on it hangs silently in firmware. The TDX `mrtd` in the manifest is computed from THIS firmware's measured regions (not from `--firmware`, and not a plain file hash — that's `tdx.firmware.sha256`). Ignored when `--platform snp`. |
| `--memory <SIZE>` | `4G` | VM memory recorded in `manifest.json` (`build.memory`). `confos run` reads this when booting the image; not used at build time. QEMU-style suffix (`512M`, `8G`, `64G`). |
| `--smp <N>...` | `2 4 8 16` | vCPU counts to build IGVM variants for. Repeatable/space-separated. Each count produces a `guest-smp<N>.igvm` and an `snp_variants[]` manifest entry (SMP count is part of the SNP launch measurement). Recorded in `manifest.json`; `confos run --smp N` selects the matching entry (see [`confos run`](#confos-run--boot-a-built-vm-in-qemu)). |

#### Examples

```bash
# Default base image, KVM-bootable, no measurement
confos build --skip-igvm

# A larger image: bake in extra files + packages, more RAM, debug console
confos build myimage \
    --extra ./myimage/extra \
    --cloud-init ./myimage/user-data \
    --package curl,jq \
    --memory 8G --smp 4 \
    --profile dev --skip-igvm

# With a custom kernel config fragment and an IGVM measurement
confos build myimage \
    --extra ./myimage/extra \
    --kernel-config-fragment ./myimage/kernel.config \
    --memory 8G --smp 4 \
    --firmware output/OVMF.fd
```

### `confos rootfs` — build a separate read-only root disk

```bash
confos rootfs <tree> <output.raw>
```

Supply a prepared guest filesystem tree, or build one from profiles with
`confos build --root-disk`. For the boot initrd, the tree needs
`usr/lib/confai/state.d/00-base.conf` as a regular file, or the guest powers
off. Only `confos build --root-disk` checks for it. Choose a new output path outside
that tree, on a filesystem that supports hard links; the disk is staged
beside the output. The partition definitions and `systemd-repart`'s
temporary files, including its full copy of the tree, live in a private
directory under the system temp directory (`TMPDIR`). `TMPDIR` must be
writable only by you or be sticky (as `/tmp` is), must not be the output
directory, lie under it, or lie inside the tree, and needs free space for a
copy of the tree; if `/tmp` is a RAM-backed tmpfs, point `TMPDIR` at a
private directory on disk for large trees. The builder fails without output
if that space runs out. It runs `systemd-repart` and `mkfs.erofs` from the
Linux build host (tested with systemd 259 and erofs-utils 1.9). Use the same
tool versions, input tree (including ownership and permissions) and `TMPDIR`
filesystem type for repeatable builds: repart stages the root directory
there, and its extended attributes reach the image in that filesystem's
order. `confos build --root-disk` runs this under `sudo`, which by default
does not pass `TMPDIR` through, so the copy goes to `/tmp`.

Boot it with a `boot-ta` or `boot-worker` UKI whose base initrd is built from
`mkosi/boot-initrd`. Attach the disk read-only with virtio-blk serial
`confai-rootfs`. Treat the root hash in partition 3 as untrusted: the host can
replace all three partitions. `mkosi/boot-initrd` measures the hash as the
`rootfs` runtime-log event, and the verifier must compare the measured hash
against an independently authenticated pin.

Attach the launch files with Joliet names (for example `genisoimage -J`) on
exactly one read-only ISO9660 disk labelled `opkeydata`. `mkosi/boot-initrd`
mounts it `ro,nodev,nosuid,noexec,norock` and reads only its top level. It
skips directories, not symlinks, whose names start with `..`, which Kubernetes
Secret volumes add. It powers off on any other entry that is not a regular file
named in the role's table, on two names that Joliet lookup treats as one (it
ignores case and trailing dots), on a missing required file and on a file over
its cap. The role is `boot-worker` if the initramfs holds the GPU overlay:

| File | Role | Cap |
|------|------|-----|
| `trust-anchor.json` | both, required | 64 KiB |
| `bootstrap.yaml` | both, required | 1 MiB |
| `bootstrap.yaml.sig` | both, required | 4 KiB |
| `etcd.yaml` | `boot-ta`, optional | 64 KiB |
| `bootstrap-token` | `boot-worker`, optional | 16 KiB |

It copies the files to `/run/confai`, `bootstrap-token` with mode 0600 and the
others 0644, binds that directory read-only and measures the staged
`trust-anchor.json` as the `trust-anchor` runtime-log event.

The GPT uses 512-byte sectors:

| Partition | Label | Contents |
|-----------|-------|----------|
| 1 | `confai-root-data` | Read-only EROFS |
| 2 | `confai-root-verity` | dm-verity superblock and hash tree |
| 3 | `confai-root-hash` | 64 lowercase ASCII hex bytes of the SHA-256 root hash, then 4,032 zero bytes |

### `confos boot-uki` — build the `boot-ta` or `boot-worker` unified kernel image

```bash
confos boot-uki --kernel-dir output/kernel --initrd <initrd> \
    --stub <linuxx64.efi.stub> --cmdline-file <cmdline> <uki.efi>
confos boot-uki --image boot-worker --kernel-dir output/kernel --initrd <initrd> \
    --stub <linuxx64.efi.stub> --cmdline-file <cmdline> \
    --gpu-overlay <overlay.cpio> --module-signing-cert <cert.pem> <uki.efi>
```

| Arg / flag | Purpose |
|---|---|
| `--image <boot-ta\|boot-worker>` | Image to build, `boot-ta` by default. It sets `VARIANT_ID` in `.osrel` and the kernel check: `boot-ta` needs a kernel with modules disabled, `boot-worker` a kernel built with `--module-signing-cert`. |
| `--kernel-dir <DIR>` | `confos kernel` output with `vmlinuz` and `manifest.json`. `vmlinuz` must match the manifest digest. For `boot-ta`, the kernel must be built without `--kernel-config-fragment`, so modules stay disabled. |
| `--initrd <PATH>` | Prepared base initrd, copied unchanged to the start of `.initrd`. It must accept `roothash=measured`, which `mkosi/initrd` does not. `mkosi/boot-initrd` defines one that does; `confos` does not build it. |
| `--stub <PATH>` | systemd-stub EFI binary. |
| `--cmdline-file <PATH>` | One line of printable ASCII with the base kernel command line. It must not contain `roothash=`, a standalone `--` word or an unclosed quote, and with ` roothash=measured` appended it must fit in 2047 bytes. |
| `--gpu-overlay <PATH>` | Required for `boot-worker`, refused for `boot-ta`. The `confos boot-gpu-overlay` archive, appended to `.initrd` after the base initrd; the kernel unpacks both. It is packed as given, like `--initrd`. |
| `--module-signing-cert <PATH>` | Required for `boot-worker`, refused for `boot-ta`. The certificate the kernel was built with: its SHA-256 must equal the manifest's `module_signing_cert_sha256`. No certificate in it may carry the public key of the committed `kernel/module-signing.crt`, whose private key is a shared CI secret. |
| `<uki.efi>` | New file on a filesystem that supports hard links. The command fails if the path exists. |

The builder runs `/usr/bin/ukify` with `/usr/bin` and `/usr/sbin` as its
search path, no inherited environment and no `ukify.conf`. `.uname` comes
from the kernel manifest, and `.osrel` is `ID=confos` with
`VARIANT_ID=boot-ta` or `VARIANT_ID=boot-worker`. The output feeds
`confos boot-disk` and `confos boot-measure`. Byte-identical builds were
checked with ukify 259; other ukify or stub versions may give different bytes.
The `boot-worker` check does not show that the kernel enforces module
signatures; that comes from its configuration.

### `confos boot-gpu-overlay` — sign the NVIDIA modules for the boot-worker initrd

```bash
confos boot-gpu-overlay --kernel-dir output/kernel --modules <dir> --firmware <dir> \
    --driver-version <version> --signing-cert <cert.pem> --signing-key <key.pem> <overlay.cpio>
```

`--modules` holds exactly the unsigned `nvidia.ko` and `nvidia-uvm.ko`, and
`--firmware` only the GSP `*.bin` files. The certificate must be the one built
into the kernel. The kernel tree's `scripts/sign-file` signs copies of the
modules with SHA-512; only `sign-file` and `openssl` read the key. The output
is a new uncompressed newc cpio holding
`confai-gpu/modules/<kernel>/extra/*.ko` and
`confai-gpu/firmware/nvidia/<version>/*.bin`, owned by root, with zero mtimes.

### `confos boot-disk` — build a fixed-size ESP boot disk

```bash
confos boot-disk --uki <uki.efi> --bootloader <systemd-bootx64.efi> <output.raw>
```

| Arg / flag | Purpose |
|---|---|
| `--uki <PATH>` | Prepared unified kernel image, copied unchanged to `EFI/Linux/uki.efi`. |
| `--bootloader <PATH>` | systemd-boot EFI binary, copied unchanged to `EFI/BOOT/BOOTX64.EFI`. |
| `<output.raw>` | New file on a filesystem that supports hard links; the disk is staged beside it. |

The disk is exactly 512 MiB: a GPT with 512-byte sectors and one ESP that
holds only those two files. The builder runs `/usr/bin/systemd-repart` with no
inherited environment to drive `mkfs.vfat` and mtools. Its search path is the
private directory holding the sorted `mcopy` script, then `/usr/bin` and
`/usr/sbin`. That directory and the staged inputs live under the system temp
directory (`TMPDIR`), which must allow executables, must be writable only by
you or be sticky (as `/tmp` is), must not be the output directory or lie
under it, and whose path must not contain `:`. The builder fails if the script
cannot run there. Byte-identical builds were checked with systemd 259,
dosfstools 4.2 and mtools 4.0.49. Other versions may give different bytes, so
use the same tool versions and inputs for repeatable builds.

### `confos boot-measure` — build SEV-SNP IGVMs and predict launch measurements

```bash
confos boot-measure --boot-disk <boot.raw> --tdx-firmware <TDVF.fd> \
    --snp-firmware <OVMF.fd> --smp <N> [--smp <N>...] <output-dir>
```

| Arg / flag | Purpose |
|---|---|
| `--boot-disk <PATH>` | Disk from `confos boot-disk`. Its `EFI/Linux/uki.efi` goes unchanged into every IGVM. |
| `--tdx-firmware <PATH>` | TDX firmware that boots the disk, for example `firmware/OVMF.inteltdx.fd`. |
| `--snp-firmware <PATH>` | IGVM-capable OVMF, for example `output/OVMF.fd`. |
| `--smp <N>` | vCPU count of one IGVM. Repeat for each count; counts must be distinct and non-zero. |
| `<output-dir>` | New directory with `guest-smp<N>.igvm` per count and `measurements.json`. The command fails if the path exists. |

TDX boots the boot disk; SEV-SNP boots an IGVM with the firmware and the same
UKI. `measurements.json` holds the `tdx` and `snp` members of
`confos.boot-manifest/v1`, computed offline: TDX values from the firmware and
boot disk, SNP launch digests of the IGVMs in ascending vCPU-count order.

### `confos boot-manifest` — write the boot manifest for a boot disk's measurements

```bash
confos boot-manifest --name <boot-ta|boot-worker> --version <vX.Y.Z> \
    --source-repo <host/owner/repo> --source-commit <commit> \
    --kernel-version <version> [--nvidia-driver-version <version>] \
    --measurements <measurements.json> <output.json>
```

| Arg / flag | Purpose |
|---|---|
| `--name <NAME>` | Boot image the measurements describe: `boot-ta` or `boot-worker`. |
| `--version <vX.Y.Z>` | Release tag of the boot image. |
| `--source-repo <REPO>` | Repository the boot image was built from, for example `github.com/confidential-dot-ai/confidential-os-builder`. |
| `--source-commit <HASH>` | Full lowercase commit hash the boot image was built from. |
| `--kernel-version <VERSION>` | Kernel version in the boot image. |
| `--nvidia-driver-version <VERSION>` | NVIDIA driver version in the GPU overlay. Required for `boot-worker`, refused for `boot-ta`. |
| `--measurements <PATH>` | `measurements.json` from `confos boot-measure`. |
| `<output.json>` | New `confos.boot-manifest/v1` file. The command fails if the path exists. |

The file holds the flag values and the `tdx` and `snp` members of
`measurements.json` unchanged, as RFC 8785 canonical JSON without a trailing
newline, so its SHA-256 is stable.

### `confos run` — boot a built VM in QEMU

```bash
confos run [OPTIONS] [DIR]
```

| Arg / flag | Default | Purpose |
|---|---|---|
| `DIR` | `output/base` | Output directory from `confos build` (contains `manifest.json`). |
| `--smp <N>` | First variant, or `2` | vCPU count (1–1024). SEV-SNP selects a matching `snp_variants[]` entry; KVM/emulated tiers use the count directly. |
| `--cdrom <ISO>` | (none) | Attach an existing file as a read-only SCSI CD. Repeatable, for example `--cdrom op.iso --cdrom cidata.iso`. |
| `--host-data <HEX>` | (none) | Set SEV-SNP HOST_DATA to exactly 64 lowercase hex characters (32 bytes). Requires the SEV-SNP tier. |
| `--scratch <SIZE>` | (none) | Attach a fresh ephemeral disk (virtio-block serial `confai-scratch`); the initrd encrypts it with a random key and mounts it as expanded writable space. See [Ephemeral scratch space](#ephemeral-scratch-space). |
| `--port-forward HOST:GUEST` | (none) | Forward a host port to a guest port. Repeatable: `--port-forward 8080:80 --port-forward 2222:22`. |
| `--qemu-bin <PATH>` | `qemu-system-x86_64` (env: `CONFOS_QEMU_BIN`) | QEMU binary to invoke. |
| `--firmware <PATH>` | (manifest, or arg) (env: `CONFOS_FIRMWARE`) | OVMF firmware override. Needed when the image was built with `--skip-igvm` and you're booting on KVM (which needs the firmware separately rather than as part of an IGVM). |

`confos run` auto-detects the best available QEMU tier:
- **SEV-SNP** if QEMU has `sev-snp-guest` + `igvm-cfg` support and `/dev/kvm` is present. Uses the IGVM, reports the launch digest.
- **KVM** if `/dev/kvm` is present but SNP support is missing. Loads the UKI + OVMF directly. No measurement.
- **Emulated** otherwise. Same as KVM but in software. Very slow; useful for CI smoke tests only.

Note: `confos run` needs the QEMU system emulator (`qemu-system-x86_64`),
which `bin/setup` does **not** install (it only installs `qemu-utils`). On
Ubuntu: `sudo apt install qemu-system-x86`.

To supply an operator public key on an `opkeydata` volume, place the exact
public-key bytes in `pubkey`, build the ISO, and bind its digest at launch:

```bash
genisoimage -V opkeydata -r -J -o op.iso pubkey
confos run output/NAME --scratch 20G --cdrom op.iso \
  --host-data "$(sha256sum pubkey | cut -d' ' -f1)"
```

### Ephemeral scratch space

A booted CVM's root is the read-only verity image; its writable state
directories (`/var`, `/home`, `/root`, `/tmp` — see the state.d note under
`--profile-dir`) are overlays whose upper layer defaults to a 2G RAM tmpfs,
so workloads that need more room run out of space. Attach an **ephemeral
encrypted scratch disk** to expand them:

```bash
confos run output/NAME --scratch 20G
```

This creates a fresh `scratch.raw` and attaches it as a virtio-blk device with
the **virtio-block serial `confai-scratch`**. The initrd matches on that serial
(not a filesystem label — the disk needs no formatting or partitioning at
all), encrypts it with a random key generated in-guest at boot (never
persisted), formats it, and uses it as the state overlays' upper layer — so
`/var` and the other state directories gain the space transparently.
Undeclared paths—including `/usr` and most of `/etc` in hardened
profiles—remain read-only. The opt-in [general-purpose profiles](docs/GENERAL-PURPOSE.md)
also overlays `/boot`, `/etc`, `/opt` and `/usr`; runtime changes are not
launch-measured. Its persistent `user-data` disk is separate from this
ephemeral encrypted scratch mechanism: the tenant supplies its key over SSH
after each boot, or the host attaches it as a plaintext filesystem, which the
host can read and change.

The disk is **ephemeral**: the initrd rekeys and reformats it on every boot.
Under SNP or TDX, guest-memory protection hides the ephemeral key, so the host
sees only ciphertext and cannot recover the contents after shutdown. A
plain-VM run provides neither guarantee because the host can inspect guest
memory. In production, attach your own block device with
`serial=confai-scratch` on the virtio-blk device instead of using `--scratch` (see
[Deploying](docs/DEPLOYING.md#storage) for the QEMU arguments).

Everything else in the guest is measured and read-only or ephemeral. Only the
general-purpose images have a persistent disk, either encrypted with a tenant
key but without integrity protection, or plaintext. On other images, a workload that needs durable
state must attach its own disk and bring its own encryption and integrity
protection. See [Deploying](docs/DEPLOYING.md#persistent-data).

### `confos kernel` — (re)build the custom kernel

Usually called transparently by `confos build`. Run directly when you've edited a fragment or bumped the kernel version. (It's a maintenance helper, hidden from `confos --help`, but stable enough to document here.)

```bash
confos kernel [OPTIONS]
```

| Arg / flag | Default | Purpose |
|---|---|---|
| `-o, --output <DIR>` | `output/kernel` | Where the resulting `vmlinuz`, `manifest.json`, build cache live. |
| `--kernel-config-fragment <PATH>` | (none) | Extra config fragment merged after required + hardening + confidential. Omitted → confos's baseline kernel. |
| `--kernel-builder-package <PKG>` | (none) | Extra package installed into the kernel-builder tools tree (where the custom kernel is compiled), not the guest image. Repeatable and comma-separated. Use for build-time tools a fragment needs — e.g. `dwarves` (pahole) when the fragment enables `CONFIG_DEBUG_INFO_BTF`. |
| `-f, --force` | off | Bypass the kernel cache. Forces a full rebuild even if the manifest fingerprint matches. |

Every build rewrites its lineage's snapshot with the resolved `.config` (see [Snapshots](#snapshots)). Typical lifecycle when editing a fragment:
 
 ```bash
# 1. Edit a fragment — confos's own kernel/hardening.config, or a caller's.
$EDITOR kernel/hardening.config

# 2. Rebuild. Resolves the new .config and rewrites the snapshot (~10 min).
#    Add --kernel-config-fragment /path/to/kernel.config for a caller fragment.
sudo -E env "PATH=$PATH" ./target/release/confos kernel
 
# 3. Review the snapshot change and commit it alongside the fragment edit.
git diff kernel/config-x86_64.snapshot
```
 
### `confos push` / `confos pull` — OCI registry transfer

Uses `oras` (must be on PATH).

```bash
confos push [OPTIONS] <DIR>
confos pull <IMAGE> [DIR]
```

Push builds the image reference as `<registry>:<tag>`, so `confos push
output/base` pushes `ghcr.io/confidential-dot-ai/confidential-os-builder:base`. Pull takes a
full image reference and lands in `output/<tag>` unless you pass an explicit
directory: `confos pull ghcr.io/confidential-dot-ai/confidential-os-builder:base` fetches the
CI-published base image into `output/base`.

Push flags:

| Flag | Default | Purpose |
|---|---|---|
| `--registry <URL>` | `ghcr.io/confidential-dot-ai/confidential-os-builder` (env: `CONFOS_OCI_REGISTRY`) | Registry repository — matches where CI publishes `base`. |
| `--cdi` | off | Pack everything into a single `tar+gzip` layer with `disk.raw` under `disk/` — the layout KubeVirt CDI's registry importer expects. |
| `--tag <TAG>` | basename of `<DIR>` | Image tag. |
| `--digest-file <PATH>` | off | After a successful push, write the pushed manifest's digest (`sha256:<hex>`) to `PATH`. |

### `confos igvm` — generate additional IGVM SMP variants

`confos build` already emits one IGVM per `--smp` value. If you later need additional SMP counts for an existing build (each producing a distinct launch digest, since SMP is part of the measurement), `confos igvm` re-renders IGVMs without rebuilding:

```bash
confos igvm output/myimage --smp 1 2 4 8 --firmware output/OVMF.fd
```

## Kernel fragments

Confidential OS Builder ships a hardened guest kernel built from `kernel/version` (Linux 6.18.49) with three **always-applied** fragments, plus an optional caller-supplied one.

| Fragment | What it adds | Applied |
|---|---|---|
| `kernel/required.config` | Filesystems, dm-verity, SEV-SNP guest support, devtmpfs | Always |
| `kernel/hardening.config` | Lockdown LSM, KASLR, stack protector, attack-surface trims (USB / PCI hotplug / DRM off, etc.) | Always |
| `kernel/confidential.config` | Intel TDX guest support, built-in trusted DSDT and mandatory AML loading policy | Always, after hardening |
| `--kernel-config-fragment <PATH>` | Caller-specific additions, or optional shipped fragments such as `kernel/general-purpose-gpu.config` | Only when the flag is passed |

By default, Confidential OS Builder builds only `required + hardening + confidential`: the minimal hardened confidential-microVM kernel. Extra kernel symbols are opt-in through `--kernel-config-fragment`, using a caller-owned fragment or a shipped fragment such as `kernel/general-purpose-gpu.config`. The builder merges it last and checks the resolved configuration; the default remains unchanged.

### Trusted DSDT (host AML exclusion)

Firmware-supplied ACPI tables can contain AML bytecode that Linux interprets
inside the guest kernel. Both the primary DSDT (Differentiated System
Description Table) and secondary tables such as SSDTs can supply AML.
A customer-controlled VMM must not be allowed to select that code.

Confidential OS Builder compiles `kernel/trusted-dsdt.asl` into the kernel
using `iasl` from the snapshot-pinned kernel tools tree. The built-in DSDT
replaces the firmware's primary table without relying on matching OEM IDs
or a higher revision. A kernel patch enforces `CONFIG_ACPI_TRUSTED_AML`:
only the built-in table may enter the AML namespace, with authorization
before parsing. Secondary firmware tables and dynamic loads cannot add
AML. Failure to load the trusted primary table stops boot before userspace.

The builder requires `CONFIG_ACPI_CUSTOM_DSDT` and the loading policy,
checks the exact generated-header path, and disables initrd table upgrade,
configfs injection and EFI SSDT overlays. Consumer config fragments cannot
weaken those invariants. There is no early-initrd ACPI archive.

The trusted table and enforcement code are part of the measured kernel:
  - on TDX, via the UKI sections hash in RTMR[2]
  - on SNP, via the IGVM launch digest

The TDX manifest leaves RTMR[0] unpinned to accommodate host topology data.
Excluding host AML addresses one part of that trust decision: non-AML ACPI
tables, TD HOB data and virtual-device inputs still reach guest parsers.
Their safety and the supported CPU, memory and PCI/GPU layouts require
separate review and boot validation; this policy does not establish
compatibility with every topology.

Kernel and image manifests record `trusted_dsdt_sha256` (the ASL source
hash) and `trusted_aml_patch_sha256`. These are build provenance, not an
independent attestation. Deploying the policy requires
updating consumer builder pins, rebuilding kernels and images, and deriving
and approving new SNP/TDX reference values. Hardware acceptance remains a
release requirement; see [VERIFYING.md](docs/VERIFYING.md).

### Snapshots

Each fragment combination resolves (via `make olddefconfig`) to a complete `.config`. Confidential OS Builder writes that resolved config to a per-lineage **lockfile**: every kernel build rewrites its lineage's snapshot automatically, and `git diff` is how you see what changed. A build never fails on snapshot drift.

After a build, review the snapshot:
- An **expected** change — you edited a fragment or bumped the kernel version — gets committed alongside that edit.
- An **unexpected** change is worth investigating: a kernel version bump can silently enable/disable cascading dependencies, and build-environment differences (mkosi version, toolchain version) between developers can shift the resolved config.

Each lineage has its own lockfile: the bare baseline writes the committed `kernel/config-x86_64.snapshot`, and a `--kernel-config-fragment` build writes `config-x86_64-<fragment stem>.snapshot` beside the fragment (e.g. `-c8s`), in the caller's own tree where it can be committed and reviewed, so fragment builds never clobber the committed baseline.

## Measurement Chain

The attestation model rests on a deterministic chain from source configuration to hardware-signed measurement.

```
cloud-init YAML            (-c flag)
    |
extra/ contents            (-e flag)
    |  copied into image filesystem
    v
erofs root filesystem
    |  dm-verity hash tree
    v
roothash (SHA-256)
    |  embedded in kernel cmdline
    v
UKI (kernel + initrd + cmdline as one EFI binary)
    |  bundled with OVMF firmware
    v
IGVM (measured by SNP hardware on launch)
    |
    v
SNP launch digest (hardware-signed, unforgeable)
```

Change one file in `--extra`, one byte of the cloud-init payload, the kernel cmdline, or the kernel binary — and the roothash changes, which changes the UKI, which changes the IGVM measurement. A remote verifier checks the launch digest against a published expected value and can trust the entire stack.

## Output Artifacts

```
output/<name>/
├── disk.raw         GPT disk image (ESP + erofs root + verity hash partitions)
├── uki.efi          Unified Kernel Image (kernel + initrd + cmdline)
├── roothash         SHA-256 hex string of the verity root
├── manifest.json    Build metadata: input hashes, output hashes, smp/memory,
│                    per-fragment shas, optional SNP measurement
├── OVMF.fd          Firmware (copy of the --firmware input; bundled here so the
│                    output dir is self-contained for `confos run` and `confos push`)
├── OVMF.tdx.fd      TDX firmware (copy of the --tdx-firmware input; present for
│                    --platform tdx/both — its hash is the manifest's TDX `mrtd`)
└── guest-smp<N>.igvm  one IGVM per --smp value (absent when --platform tdx / --skip-igvm)
```

The manifest is the authoritative description of what's in the build. To verify an image you got from elsewhere, compare `manifest.json`'s `outputs.uki.sha256`, the `snp_variants[]` entry matching your vCPU count (`snp_variants[].measurement.snp_launch_digest`), and/or the `tdx` measurement block against the published expected values for the build inputs you trust.


Confidential OS Builder uses `mkosi` to build base image for Ubuntu 26.04 (Resolute Raccoon).
Built images is fully measured (see [Measurement Chain](#measurement-chain)),
and suitable for booting trusted confidential VMs.

Pass `--profile dev` to enable a passwordless root autologin on the serial console,
so `confos run` pops a shell. This changes the image measurement and must not be
used for production images — under the SNP threat model the host controls the
serial port.

## License

Confidential OS Builder is licensed under the [GNU Affero General Public License v3.0](LICENSE).
