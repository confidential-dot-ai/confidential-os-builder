# Deploying Confidential OS Builder Images

`confos run` is a development harness. This guide covers what changes when
you take the artifacts to production hardware: host requirements, moving
images around, attaching disks without `confos run`, and operational policy
around measurements.

## Host requirements

Building and running have different requirements. Any Ubuntu machine that
can run mkosi builds images; only the *deployment* host needs TEE hardware.

### AMD SEV-SNP

- **CPU/firmware**: EPYC Milan or later with SNP enabled in BIOS (SME/SNP
  options), and host SEV firmware recent enough for your kernel's KVM.
- **Host kernel**: Linux 6.11 or later (the first release where KVM can
  *host* SEV-SNP guests; guest-side kernel support is much older), with
  `kvm_amd` loaded with `sev_snp=1` (check
  `/sys/module/kvm_amd/parameters/sev_snp`). `/dev/sev` must exist.
- **QEMU**: a build with SNP *and* IGVM support — the `sev-snp-guest`
  object and the `igvm-cfg` object type (requires QEMU built against
  `libigvm`). `confos run` selects the SNP tier when a single
  `qemu-system-x86_64 -object help` lists both `sev-snp-guest` and
  `igvm-cfg` and `/dev/kvm` exists; you can run the same probe yourself:
  `qemu-system-x86_64 -object help | grep -E 'sev-snp-guest|igvm-cfg'`
  (both lines must appear).
- **Guest artifacts**: the `guest-smp<N>.igvm` matching your vCPU count.
  The firmware is inside the IGVM — do not pass `-bios`/`-drive if=pflash`.

The essential QEMU shape (these are the arguments `confos run` generates,
minus its console plumbing; add your own networking, console, and
management options). The IGVM is supplied as a dedicated `igvm-cfg` object
referenced from the `-machine` line — it is *not* a property of the
`sev-snp-guest` object:

```bash
qemu-system-x86_64 \
  -enable-kvm \
  -cpu EPYC-Genoa \
  -machine q35,confidential-guest-support=sev0,igvm-cfg=igvm0,memory-backend=ram1,kernel-irqchip=split \
  -object igvm-cfg,id=igvm0,file=guest-smp4.igvm \
  -object memory-backend-memfd,id=ram1,size=8G,share=true \
  -object sev-snp-guest,id=sev0,cbitpos=51,reduced-phys-bits=1 \
  -drive file=disk.raw,format=raw,if=none,id=root0,readonly=on \
  -device virtio-blk-pci,drive=root0 \
  -smp 4 -m 8G \
  -nographic
```

For an existing launch ISO (`confos run --cdrom op.iso`), add these arguments
after the root and any scratch disk. Guests discover `opkeydata` and NoCloud
`cidata` volumes by label:

```text
-device virtio-scsi-pci,id=scsi0
-drive file=op.iso,format=raw,if=none,id=cd0,readonly=on
-device scsi-cd,drive=cd0,bus=scsi0.0
```

Keep `-m` and the `memory-backend-memfd` size identical, and attach disks
as explicit `-device virtio-blk-pci` entries (not `-drive if=virtio`) so
PCI slot order — and therefore guest device naming — stays deterministic.
`cbitpos=51` is correct for the Milan/Genoa parts confos targets.

For launch-time HOST_DATA, append `,host-data=<base64>` to the
`sev-snp-guest` object. `confos run --host-data <HEX>` accepts the same 32
bytes as 64 lowercase hex characters. An `opkeydata` launch requires
HOST_DATA to equal `SHA-256(pubkey)` over the exact file bytes on that volume.

**vCPU count must match an IGVM variant** — SMP is part of the launch
measurement. Memory size is not; size it freely. If you need a vCPU count
the build didn't emit, generate it without rebuilding:

```bash
confos igvm output/myimage --smp 12 --firmware output/OVMF.fd
```

### Intel TDX

- **CPU/firmware**: 4th-gen Xeon Scalable (Sapphire Rapids) or later with
  TDX enabled in BIOS, plus a host kernel and QEMU with TDX support (host
  enablement has been merging into mainline over recent kernels; distro
  TDX-enabled stacks — e.g. Ubuntu's intel-tdx builds — are the practical
  path today).
- **Guest artifacts**: `uki.efi` + `disk.raw`, booted with the TDVF-capable
  firmware recorded in the manifest (`OVMF.tdx.fd` in the output dir). The
  manifest's `mrtd` is computed from this firmware's measured regions —
  note it is *not* the file's SHA-256 (that's `tdx.firmware.sha256`) — so
  booting any other firmware binary fails attestation. The IGVM files are
  not used on TDX.
- Memory and vCPU count are both free to vary — the manifest's TDX block is
  topology-invariant by design.

## Moving artifacts

`confos push` / `confos pull` transfer the whole output directory (manifest
included) through any OCI registry via `oras`:

```bash
confos push output/web                             # pushes ghcr.io/confidential-dot-ai/confidential-os-builder:web
confos push output/web --registry ghcr.io/you/imgs --tag v1
confos pull ghcr.io/you/imgs:v1                    # lands in output/v1
confos pull ghcr.io/you/imgs:v1 output/web         # or an explicit directory
```

Verify what you pulled before booting it — hashes in the manifest, then the
manifest against your trusted copy ([VERIFYING.md](VERIFYING.md) §1).

### KubeVirt

`confos push --cdi` packs the artifacts into the single `tar+gzip` layer
layout (with `disk.raw` under `disk/`) that KubeVirt CDI's registry importer
expects, so a `DataVolume` can import the disk straight from the registry:

```yaml
source:
  registry:
    url: "docker://ghcr.io/you/imgs/web:v1"
```

Confidential OS Builder's guest kernel is built for KubeVirt SNP quirks
(KubeVirt forces `iommu_platform=true` on virtio devices; the required kernel
config handles this). You still need a KubeVirt version and node stack with
SEV-SNP + IGVM support to get measured launches; without it the image boots as
a plain VM with no attestation.

## Storage

### Ephemeral scratch (expanded writable space)

Outside `confos run --scratch`, attach any block device as a virtio disk
whose **virtio-block serial is `confai-scratch`** — the initrd matches on
the serial, not a filesystem label, so the device needs no formatting or
partitioning at all:

```bash
-drive file=/dev/nvme1n1,format=raw,if=none,id=scratch0,cache=none \
-device virtio-blk-pci,drive=scratch0,serial=confai-scratch
```

At boot, the initrd generates a random key in RAM, opens the device with
dm-crypt (aes-xts-plain64, 512-bit key), formats it as ext4, and uses it to
back every writable state overlay. Under SNP or TDX, guest-memory protection
keeps the ephemeral key hidden, so the host sees only ciphertext and cannot
recover the contents after shutdown. A plain-VM run provides neither guarantee
because the host can inspect guest memory.
Size the disk for the workload's runtime writes; without it, all writable
overlays share a 2G RAM tmpfs. See [CONCEPTS.md](CONCEPTS.md).

### Persistent data

Everything under `/` is either measured and read-only (the verity root) or
ephemeral (the state overlays). The general-purpose images take one optional
persistent disk, `user-data`, of one of two kinds. After a reboot or a
replacement, the host attaches the same disk again.

For an encrypted disk, the host attaches a new one blank, with serial
`user-data`. The tenant supplies its
key over attested SSH after each boot, or the guest fetches it from a
[key-release service](USER-DATA-KEY-RELEASE.md) the tenant runs. It is encrypted but not
integrity-protected, so the host can corrupt or roll it back undetected.

For a plaintext disk, the host formats the whole disk once as ext4 with label
`user-data`. The guest mounts it at every boot with no action from the tenant,
unless the `pubkey` file has a key-release line. The host can read and change
everything on it, Docker's state included. The guest follows what the disk
holds, so without that line the host chooses the kind.

Without a mounted disk, Docker and containerd stay down unless the guest runs an
OCI workload. See
[Persistent user-data](GENERAL-PURPOSE.md#persistent-user-data).

Other images have no persistent-disk convention. A workload that needs
durable state must manage an additional disk itself. The host can read and
modify that storage, so the workload must provide both encryption and
integrity protection, keyed with a secret released only after attestation. The
shipped kernels have dm-crypt but not dm-integrity, so use authenticated
encryption in the application or build a kernel with dm-integrity. Treat host-visible plaintext storage
as published.

## Operational policy

- **Publish measurements out-of-band.** The manifest travels with the image
  for convenience, but verifiers must get their reference copy from a
  channel the image-hosting registry can't tamper with (your repo, a signed
  release). Consider signing manifests (e.g. cosign) as part of your release
  process.
- **Secrets only after attestation.** Images are world-readable
  ([THREAT_MODEL.md](THREAT_MODEL.md)); the deployment pattern is: boot →
  guest attests to a key broker / secret service → verifier checks the
  launch digest against the current allowlist → secrets released into
  encrypted guest memory.
- **Retire measurements like credentials.** When you ship a fix (kernel CVE,
  workload update), remove the old build's digests from your verifier's
  allowlist — an attacker can keep launching the old, correctly-measured
  image forever.
- **Keep the manifest with the fleet config.** `confos run` reads `memory`
  from it and selects the SNP variant matching `--smp` (the first entry
  by default); your orchestration should similarly treat the manifest as
  the source of truth for how the image expects to be launched, matching
  the deployed vCPU count to the right `snp_variants[]` entry.
