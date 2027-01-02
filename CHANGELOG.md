# Changelog

All notable changes to Confidential OS Builder are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
the policy in [docs/VERSIONING.md](docs/VERSIONING.md) — in particular,
entries call out changes that **alter measurements** of otherwise-identical
build configs, since those invalidate published reference values. Such an
entry says **Alters measurements** or **Changes measurements** in those
words: the release tooling looks for them to open the release's section with
a warning.

## [Unreleased]

### Changed
- `confos build` accepts only a single directory name other than `kernel` as
  `NAME`, so a build cannot clear a directory outside `output/` or the kernel
  cache.
- After a build is killed, interrupted or fails to clean up, the next
  `confos build` refuses to start until `mkosi/base/mkosi.local` and
  `.confos-build-staged` are removed. The error prints the clean-up command.

### Fixed
- `confos build` fails when neither `SUDO_USER` nor `USER` is set, instead of
  leaving its output owned by root.

### Security
- The `attest` profile's `attestation-api.service` gets the sandbox the
  `attest-gpu` unit already has: `RestrictAddressFamilies=` (UNIX, INET,
  INET6, NETLINK, VSOCK), `NoNewPrivileges=`, `ProtectHome=`, `PrivateTmp=`,
  `LockPersonality=` and `RestrictRealtime=`. It still runs as root, now with
  only `CAP_CHOWN`.
  **Alters measurements** of every image built with `--profile attest`.
- Images built without `--profile dev` do not start a getty:
  `mkosi.finalize` masks `systemd-getty-generator` and the `getty@` (with
  its alias `autovt@`), `serial-getty@`, `console-getty` and
  `container-getty@` units.
  The host does not get a `login:` prompt on hvc0 and cannot type into
  `agetty` on hvc0, tty1 or a serial console. Dev images keep their gettys
  and autologin.
  **Alters measurements** of every image except dev images.

## [0.10.0] — 2026-12-27

Driver 595.112.13 for GPU images (fixes GSP-RM heap exhaustion that left B200/B300 GPUs unusable after days of NVML polling), with the NVIDIA attestation SDK 2026.11.23 runtime (attestation-api-gpu 2.0.1, NRAS v4), and kernels that support up to 512 vCPUs (was 64). Also the general-purpose user-data disk encryption, key release and plaintext-disk support since v0.9.0. Alters measurements of every image; see the entries below.

### Added
- The general-purpose images mount a plaintext user-data disk again: an ext4
  filesystem with label `user-data` on a whole disk, with or without the
  serial `user-data`. `general-purpose-user-data.service` mounts it at boot,
  and Docker, containerd and otelcol start without an unlock. The host can read and change this disk. `confos-user-data status`
  prints `plaintext` for it, and `init`, `unlock` and `lock` refuse it. The guest
  refuses two disks when each has the serial or the label. A guest whose
  `pubkey` file has a `# confos-user-data-key/v1` line never mounts a plaintext
  disk. Without that line the host chooses the kind of disk, so check the
  status before you send a key. See
  [Plaintext disks](docs/GENERAL-PURPOSE.md#plaintext-disks).
  **Alters measurements** of the `general-purpose`, `general-purpose-snp`
  and `general-purpose-gpu` images.
- The general-purpose images can unlock the user-data disk at boot without
  anyone logging in. A `# confos-user-data-key/v1` line in the `pubkey` file
  names a key-release service the tenant runs, for example in front of
  HashiCorp Vault or a cloud KMS. `general-purpose-user-data-key.service`
  sends it a quote over a fresh RSA key, checks the answer's Ed25519
  signature against the line's release keys, and pipes the unwrapped key
  into `confos-user-data unlock`, or `init` when the line has
  `"init":true`. An optional `ca` in the line names the one certificate the
  guest trusts for the service, for a service behind a private CA. The
  released key is 32 to 256 bytes; a disk with a longer key, up to 4096
  bytes, still unlocks by hand only. Without the line nothing changes. It uses
  python3 and the `openssl` CLI already in the image; no package is added. See
  [User-data key release](docs/USER-DATA-KEY-RELEASE.md).
  **Alters measurements** of the `general-purpose`, `general-purpose-snp`
  and `general-purpose-gpu` images.
- A launch-bound OCI workload may ask for the guest's Docker socket:
  `"docker": true` in the `# confos-oci-workload/v1` line mounts
  `/var/run/docker.sock` into `confos-workload` and adds the socket's group
  to it, for a workload that builds images or starts other containers.
  Access to the socket is guest-root-equivalent. The field is inside the
  bytes bound into RTMR[3]/HOSTDATA, so a verifier that checks the exact
  line it expects accepts or refuses a launch by it. Lines without the
  field run as before. **Alters measurements** of the `general-purpose` and
  `general-purpose-gpu` images.

### Fixed
- The `attest-gpu` profile pins `attestation-api-gpu` 2.0.1 (attestation-rs
  v0.12.1). It fixes GPU attestation for driver 595.112.13: GPU evidence goes
  to NRAS's v4 endpoint, which accepts it, instead of v3, which refuses it.
  **Alters measurements** of every image built with the `attest-gpu` profile.
- Docker's bridge MTU fits the guest's network: `general-purpose-docker-mtu.service`
  lowers the shipped 1420 in `/etc/docker/daemon.json` to the smallest MTU of
  the guest's physical interfaces when that is smaller, before Docker starts.
  On a NIC capped at 1400, bridged containers sent packets the NIC could not
  carry, so TLS from them reset. Guests whose NIC allows 1420 or more are
  unchanged. Networks kept on the user-data disk from an earlier boot keep
  their MTU until recreated. **Alters measurements** of the `general-purpose` and
  `general-purpose-gpu` images.
- A launch-bound OCI workload's Docker volumes are on the encrypted scratch
  filesystem itself: with a scratch disk, `general-purpose-oci-workload-prepare`
  binds a directory of it at `/var/lib/docker-scratch`, Docker's data root,
  whose path is unchanged. On the `/var` overlay a volume could not hold the
  overlays of a container runtime nested in a container, so a Kubernetes node
  run as a container started no pod. The workload refuses to start when the
  data root is not on that filesystem. Without a scratch disk nothing changes.
  **Alters measurements** of the `general-purpose`, `general-purpose-snp` and
  `general-purpose-gpu` images.
- `tdx-measure extract-platform` fails on a CCEL boot variable whose name
  is not `BootOrder` or `Boot####` (upper-case hex), instead of using that
  name as a file name under `boot-vars/`.
- Update the Rust dependencies in all three lockfiles to their latest
  semver-compatible versions. `serde_json` 1.0.157 fixes RUSTSEC-2026-0649,
  RUSTSEC-2026-0650 and RUSTSEC-2026-0659, and the yanked `pin-project-lite`
  0.2.17 becomes 0.2.19.

### Changed
- The kernel supports up to 512 CPUs (`CONFIG_NR_CPUS=512`, was the x86_64
  default of 64), so a VM with more than 64 vCPUs uses all of them.
  **Alters measurements** of every image.
- The `gpu` profile ships NVIDIA open driver `595.112.13` (was `595.71.05`):
  kernel modules, userspace libraries and GSP firmware. It fixes GSP-RM heap
  exhaustion that made Blackwell GPUs unusable after days of NVML polling.
  The `attest-gpu` runtime moves to NVIDIA attestation SDK 2026.11.23
  (`libnvat.so.2.1.0`), which this driver needs; libnvat no longer links
  libxml2 or ICU, so they are no longer bundled.
  **Alters measurements** of every image built with the `gpu` or
  `attest-gpu` profile, including `general-purpose-gpu`.
- The general-purpose images can encrypt the persistent user-data disk with a
  key the tenant supplies after each boot. The host attaches a new disk blank,
  with serial `user-data` on virtio-scsi or virtio-blk; the guest refuses two
  such disks. An existing plaintext disk keeps working unencrypted; see the
  entry on plaintext disks under Added. After verifying the quote and
  SSH host keys, the tenant runs `confos-user-data init` once and
  `confos-user-data unlock` after every boot, with the key on stdin. The disk
  is LUKS2 aes-xts-plain64 without integrity protection. Until it is
  unlocked, containerd, Docker and otelcol stay down without failing the
  boot, unless an OCI workload runs: it needs no user-data disk. otelcol now
  starts and stops with Docker, and a lock that stops it while its container
  is still starting leaves no failed unit. An unlock resets Docker's start
  limit, so locking and unlocking again within a minute no longer fails Docker.
  The images now install `cryptsetup-bin`, `dmsetup` (for its udev rules)
  and `e2fsprogs`.
  See [Persistent user-data](docs/GENERAL-PURPOSE.md#persistent-user-data).
  **Alters measurements** of the `general-purpose`, `general-purpose-snp`
  and `general-purpose-gpu` images.
- The general-purpose CPU and GPU kernels also enable the xtables `REJECT`
  target for IPv4 and IPv6 (`IP_NF_TARGET_REJECT`, `IP6_NF_TARGET_REJECT`)
  and the nftables `reject` expression (`NFT_REJECT`), so a ruleset can
  refuse a connection instead of dropping it, and the xtables `statistic`
  match (`NETFILTER_XT_MATCH_STATISTIC`). Without them kube-proxy's
  ruleset failed to load in a Kubernetes node run as a container, and no
  Service address worked. The base kernel is unchanged. **Alters
  measurements** of the `general-purpose`, `general-purpose-snp` and
  `general-purpose-gpu` images.
- The general-purpose CPU and GPU kernels also enable the nftables socket
  expression (`NFT_SOCKET`) and tc's `clsact` and `prio` qdiscs, `matchall`
  classifier and generic action (`NET_SCH_INGRESS`, `NET_SCH_PRIO`,
  `NET_CLS_MATCHALL`, `NET_ACT_GACT`), so a workload can match rules on a
  packet's socket and attach tc filters to its links. The base kernel is
  unchanged. **Alters measurements** of the `general-purpose`,
  `general-purpose-snp` and `general-purpose-gpu` images.
- The general-purpose CPU and GPU kernels enable the nftables `fib` expression
  (`NFT_FIB_INET`, `NFT_FIB_IPV4`, `NFT_FIB_IPV6`), dummy network links
  (`DUMMY`) and fs-verity (`FS_VERITY`, without built-in signatures), so a
  workload can install rulesets that match on the route lookup and create
  dummy links, and fs-verity works on an ext4 filesystem made with the
  `verity` feature. The base kernel is unchanged. **Alters measurements** of
  the `general-purpose`, `general-purpose-snp` and `general-purpose-gpu`
  images.
- Base and initrd apt snapshots advance from `20261206T000000Z` to
  `20261215T000000Z`, picking up `dbus` 1.16.2-2ubuntu4.1 (CVE-2026-143951),
  `glibc` 2.43-2ubuntu2.8 (CVE-2026-136270), `shadow` 1:4.17.4-2ubuntu3.1
  (CVE-2023-29383), `expat` 2.7.4-1ubuntu0.5 (CVE-2026-139881),
  `rust-coreutils` 0.10.0-1ubuntu2~26.04.2 (CVE-2026-35370), `binutils`
  2.46-3ubuntu2.2 (CVE-2026-140038) and `libarchive` 3.8.5-1ubuntu2.4
  (CVE-2026-17591). Host build deps follow the base pin. **Alters
  measurements** of every image.
- The initrd computes the binding of the `pubkey` bundle from the copy it
  stages for the guest (`/run/confai/operator-pubkey`). The digest is over
  the same bytes, so reference values for the binding do not change.
  **Alters measurements** of every image, as the initrd changes.
- Bump the shared guest kernel from Linux 6.18.65 to 6.18.67 for the base,
  general-purpose CPU and general-purpose GPU images. The trusted-AML and
  SEV-SNP measurement-register patches apply unchanged; 6.18.66 and 6.18.67
  touch no ACPICA source. The resolved kernel configs differ only in the
  version header, the new "Live Update and Kexec HandOver" menu
  (`KEXEC_HANDOVER` stays off) and, for the base and general-purpose CPU
  images, `ARCH_HAS_EXECMEM_ROX`, which 6.18.67 also selects with
  `STRICT_KERNEL_RWX`. **Alters measurements**: rebuild images and signed
  GPU modules, publish new manifests and update verifier reference values
  before rollout.
- Base and initrd apt snapshots advance from `20261126T000000Z` to
  `20261206T000000Z`, picking up `ca-certificates` 20261130ubuntu0.26.04.1
  (USN-9225-1), `python3-jwt` 2.10.1-4ubuntu1.5 (CVE-2026-103001),
  `binutils` 2.46-3ubuntu2.1 and `libnghttp2-14` 1.68.0-2ubuntu0.3
  (USN-8495-2). Host build deps follow the base pin. **Alters
  measurements** of every image.
- GPU images start `ssh.service`, `containerd.service` and `docker.service`
  only after `nvidia-modules-latch.service` has set
  `kernel.modules_disabled=1`, and power off if the latch command fails.
  Before, those services could start while GPU bring-up was still running
  and module loading was still open. SSH and Docker now become available
  after the whole bring-up sequence, not alongside it. Its stages time out
  one after another (device reset 600 s, `nvidia-persistenced` 300 s,
  CC-ready 300 s), so a hung bring-up delays SSH by up to 20 minutes.
  A GPU guest that refuses SSH within that time may still be bringing up
  its GPUs; one that powered off did so because the latch command failed or
  timed out.
  The power-off follows a latch command that fails or has not returned
  after 30 seconds, is immediate and leaves no failed unit to inspect.
  A missing or unloadable latch unit does not power the guest off: those
  services stay down, with at most systemd's own unit-load error logged.
  `attestation-api.service` does not wait for the latch.
  The latch also waits for `nvidia-imex-channel.service`, which calls
  `nvidia-modprobe` and was not ordered against it, and that unit's start is
  now bounded at 60 s. It runs alongside CC-ready, so the 20 minutes above
  are unchanged. The latch pulls that unit in, so it is started on
  every boot that starts the latch; without a GPU it skips itself. If it
  fails or times out the latch still runs.
  **Alters measurements** of
  the `general-purpose-gpu` image and of any image using the `gpu` profile.

### Removed
- The `crates/rtmr3-hook` OCI hook crate. No image, workflow or release
  built or shipped it. `tdx-measure rtmr3` stays as an encoding helper; its
  help text no longer claims that a guest hook performs the extend.
  `bin/lint` now fails on a crate under `crates/` that the root
  `Cargo.toml` does not depend on.

## [0.9.0] — 2026-11-30

**Changes measurements.** Images built from this release have new
measurements; the entries below that alter or change measurements say which
images and why. Rebuild images, publish their manifests and update verifier
reference values before rollout. See
[Versioning](https://github.com/confidential-dot-ai/confidential-os-builder/blob/main/docs/VERSIONING.md) for the migration policy.

### Changed
- The `attest` profile pins attestation-api from attestation-rs `e967531` to
  release v0.7.0 (`sha256:9c6f21ee…8c3c`, tag `v0.7.0`). `/attest` answers
  carry a top-level `collateral` field the service fetches from the vendors;
  a guest that cannot reach them answers without it. `/verify` takes
  `policies` and refuses unknown fields. A request with `params` and no
  `policies` is still verified against the values it gives, under the
  current verifier's rules; the baked config leaves that on. One with both
  is refused. `/certs/status` and `/certs/refresh` are
  gone. The image is now an OCI index; the sync script
  takes its one linux/amd64 image. `attest-gpu` keeps its own pin. **Alters
  measurements** of every image built with `attest`.

### Fixed
- The `attest` and `attest-gpu` attestation-api configs no longer carry a
  `[certs]` table. attestation-api since attestation-rs `92816f10` rejects
  unknown fields and has no `[certs]`, so it refused the baked config and
  never started. The older build `attest-gpu` pins fills the table with
  defaults, so its behaviour is unchanged. **Alters measurements** of every
  image built with either profile.

## [0.8.0] — 2026-11-27

**Changes measurements.** Images built from this release have new
measurements; the entries below that alter or change measurements say which
images and why. Rebuild images, publish their manifests and update verifier
reference values before rollout. See
[Versioning](https://github.com/confidential-dot-ai/confidential-os-builder/blob/main/docs/VERSIONING.md) for the migration policy.

### Added
- `confos push --digest-file <PATH>` writes the digest of the manifest it
  pushed, as `sha256:<hex>`, taken from the push rather than from a tag.

### Changed
- Bump the shared guest kernel from Linux 6.18.62 to 6.18.65 for the base,
  general-purpose CPU and general-purpose GPU images. Linux 6.18.65 carries
  ACPICA's parser-bound initialization in `acpi_install_method`, so the
  trusted-AML patch drops its copy of that hunk; its enforcement hunks and
  the SEV-SNP measurement-register patch apply unchanged. The resolved
  kernel configs lose `CONFIG_SATA_INIC162X`, which 6.18.65 removes, and
  are otherwise identical apart from the version header. **Alters
  measurements**: rebuild images and signed GPU modules, publish new
  manifests and update verifier reference values before rollout.
- Base and initrd apt snapshots advance from `20261109T000000Z` to
  `20261126T000000Z`, picking up `krb5` 1.22.1-2ubuntu4.3, `glibc`
  2.43-2ubuntu2.7, `perl` 5.40.1-7ubuntu0.4, `libexpat1` 2.7.4-1ubuntu0.3,
  `libsqlite3-0` 3.46.1-9ubuntu0.4, `cloud-init` 26.2-0ubuntu1~26.04.2,
  `python3-jwt` 2.10.1-4ubuntu1.4 and `python3-oauthlib` 3.3.1-1ubuntu0.1.
  Host build deps follow the base pin. **Alters measurements** of every
  image.
- Replace the `chrono` dependency, which RUSTSEC-2026-0543 marks
  unmaintained, with `jiff`. `build.timestamp` and the kernel manifest's
  `built_at` keep their format. `igvm-tools`' `generated_at` is now whole
  seconds with a `Z` suffix, as its README documents, instead of
  nanoseconds with `+00:00`.

## [0.7.0] — 2026-11-16

**Changes measurements.** Every image built from this release has new
launch digests, RTMRs and root hashes: the shared guest kernel moves to
Linux 6.18.62 and the base and initrd apt snapshots advance to
`20261109T000000Z`. The `general-purpose-gpu` image also serves dcgm-exporter
beyond loopback only when the launch asks for it. Rebuild images, publish
their manifests and update verifier reference values before rollout. See
[Versioning](docs/VERSIONING.md) for the migration policy.

### Changed
- The `general-purpose-gpu` image's dcgm-exporter listens on TCP 9400 on
  every address only when the launch-bound `pubkey` file carries the line
  `# confos-gpu-metrics/v1`, and on loopback otherwise, so the choice to serve
  GPU metrics beyond the guest is measured. This replaces the unconditional
  every-address listener of #193. The local OpenTelemetry Collector still
  reads `127.0.0.1:9400`. **Alters measurements** of the
  `general-purpose-gpu` image.
- Bump the shared guest kernel from Linux 6.18.60 to 6.18.62 for the base,
  general-purpose CPU and general-purpose GPU images. Both kernel patches
  apply unchanged and the resolved kernel configs are identical apart from
  the version header. **Alters measurements**: rebuild images and signed
  GPU modules, publish new manifests and update verifier reference values
  before rollout.
- Base and initrd apt snapshots advance from `20261030T000000Z` to
  `20261109T000000Z`, picking up `ca-certificates`
  20260816ubuntu0.26.04.2, `apt`/`libapt-pkg7.0` 3.2.1ubuntu0.1 and
  `libpcre2-8-0` 10.46-1ubuntu0.1. Host build deps follow the base pin.
  **Alters measurements** of every image.

## [0.6.0] — 2026-11-02

**Changes measurements.** Every image built from this release has new
launch digests, RTMRs and root hashes: the shared guest kernel moves to
Linux 6.18.60, the base and initrd apt snapshots advance, OVMF is rebuilt,
and the SEV-SNP kernel carries the measurement registers (#170). Whether a
report commits to them is the profile's choice: a measured command line with
`snp_measurement_registers=off` keeps `REPORT_DATA` plain, as `general-purpose`
does below, and the choice is visible in the launch digest. Rebuild images,
publish their manifests and update verifier reference values before rollout.
See [Versioning](docs/VERSIONING.md) for the migration policy.

### Fixed
- Backport ACPICA's parser-bound initialization in `acpi_install_method`
  for Linux 6.18.60. This fixes the trusted-AML test's unhardened positive
  control. Trusted kernels still reject dynamic method installation.
- `general-purpose` images no longer boot with an ordering cycle between
  `general-purpose-oci-workload-prepare.service` and `docker.socket`, which
  systemd broke by dropping a job and could leave Docker and the OCI workload
  stopped. **Alters measurements** of `general-purpose` images.
- `general-purpose` images set `snp_measurement_registers=off`, so an SNP
  quote from `/attest` carries the `REPORT_DATA` the endpoint documents
  instead of the measurement-register commitment, which no verifier of that
  endpoint replays yet. **Alters measurements** of `general-purpose` images.
- `output/OVMF.fd` is rebuilt with a `VirtioSerialDxe` fix: the driver tested
  the ring mapping with the condition inverted and never unmapped it, so when
  the console was stopped `IoMmuDxe` still held a mapping onto a freed bounce
  buffer and copied into it at ExitBootServices. On SEV-SNP guests with a
  virtio console this corrupted the DXE memory map and the RELEASE firmware
  died with `#UD` in `CoreFindFreePagesI` before the kernel ran. **Alters
  measurements**: every SNP launch digest changes; rebuild images and re-pin.

### Security
- Bump the shared guest kernel from Linux 6.18.49 to 6.18.60, including the
  IPv4 TCP use-after-free fix for CVE-2026-98432 (first fixed in 6.18.56).
  This applies to the base, general-purpose CPU and general-purpose GPU
  images without changing their hardening or networking policy.
  **Alters measurements**: rebuild images and signed GPU modules, publish
  new manifests and update verifier reference values before rollout.
  Existing guests must boot the updated image. Updating containers alone
  does not replace their guest kernel, and physical host kernels require
  separate updates.
- Base and initrd apt snapshots advance from `20261011T000000Z` to
  `20261030T000000Z`, picking up `ca-certificates` 20260816ubuntu0.26.04.1,
  which distrusts the [compromised eMudhra intermediate CAs](https://emudhra.we-have-a-problem.com/).
  **Alters measurements** of every image.
- `output/OVMF.fd` is rebuilt from upstream edk2 plus a fix: when the IGVM
  carries the UKI, OVMF no longer passes the host's fw_cfg command line or
  initrd to it (which let the host replace the measured `.cmdline`, e.g. the
  dm-verity `roothash`), no longer boots a host fw_cfg kernel via the legacy
  loader, and shuts down instead of falling through to the disk or the UEFI
  Shell if the UKI returns. **Alters measurements**: every SNP launch digest
  changes; rebuild images and re-pin.

### Added
- Local CPU metrics and a digest-pinned OpenTelemetry Collector in the
  general-purpose TDX and SNP recipes. The GPU recipe also aggregates its
  native DCGM exporter. All telemetry listeners bind to loopback, with no
  customer export destination configured. **Alters measurements** of these
  general-purpose images. The collector container is pulled at runtime and
  is not part of the measured root filesystem.
- The `general-purpose-gpu` recipe runs NVIDIA's dcgm-exporter 4.8.4 (DCGM
  4.6.1), staged by blob digest from NVIDIA's image, as `dcgm-exporter.service`.
  It serves Prometheus GPU metrics on loopback TCP 9400 with confidential-inference's
  counters file. The `gpu` profile and the other GPU images are unchanged.
  **Alters measurements** of `general-purpose-gpu` images.
- **Changes measurements.** The SEV-SNP guest kernel keeps sixteen SHA-384
  measurement registers and an event log (`/sys/class/misc/sev-guest/measurements/`,
  `event_log`) and commits to them in every report's `REPORT_DATA`:
  `H ‖ SHA-384("snp-kmr-v1" ‖ H ‖ R[0..15] ‖ caller_data)`, `H` the event
  count. Verifiers that compare `REPORT_DATA` to the caller's bytes must adopt
  the commitment or set the switch below. Every SNP launch digest changes;
  rebuild images and re-pin. See [docs/VERIFYING.md](docs/VERIFYING.md#sev-snp-measurement-registers).
- **Changes measurements.** `snp_measurement_registers=off` on the kernel
  command line turns that commitment off for consumers whose verifiers do not
  check it yet: reports carry `REPORT_DATA` unchanged and `measurements/` and
  `event_log` are not exposed. Set it in a profile's `KernelCommandLine=`
  (mkosi appends to the base command line); it then shows in the measured
  UKI. Default on, so confos behaviour is unchanged, but the patch changes:
  every SNP launch digest changes; rebuild images and re-pin.
- `confos run --smp <N>` selects an SNP variant or sets the vCPU count on
  KVM/emulated tiers. Runner-only; measurements are unchanged.
- Repeatable `confos run --cdrom <ISO>` attaches read-only launch media.
  Runner-only; measurements are unchanged.
- `confos run --host-data <HEX>` sets the 32-byte SEV-SNP HOST_DATA field.
  Runner-only; measurements are unchanged.
- Opt-in `general-purpose` CPU and `general-purpose-gpu` GPU image recipes:
  writable package/configuration overlays, key-only SSH, persistent user-data,
  Docker/containerd with bridge networking, GPU CDI and dynamic-count NCCL
  diagnostics. Uses its own kernel fragment and measurements; hardened base
  and `gpu` defaults are unchanged. Runtime-installed software and persistent
  disk contents are not covered by launch attestation.
- `general-purpose` images run a launch-bound OCI image. A
  `# confos-oci-workload/v1 {"image":"<registry>/<repo>@sha256:<digest>"}`
  line in the `opkeydata` `pubkey` bundle (a comment to sshd) makes the guest
  pull that image by digest and run it as `confos-workload` on the host
  network, with Docker state on encrypted scratch. The line is inside the
  bytes already bound into RTMR[3]/HOSTDATA, so the launch binding covers the
  workload. Bundles without the line boot as before. Alters measurements.
- `general-purpose` images vouch for their SSH host keys. The attest port
  (8400) is served by `general-purpose-attest`, which takes a 32-byte nonce
  and nothing else and answers with the guest's host public keys and a quote
  whose report data commits to both. `attestation-api` listens on
  `127.0.0.1:8401` in these images, so no caller outside the guest chooses
  what a quote covers. See [docs/VERIFYING.md](docs/VERIFYING.md).
  A `GET /attest` answers 405 with `Allow: POST` and says what to send,
  instead of 404.
- Shared cross-profile package/source/tools caches, input-keyed unsigned
  NVIDIA module reuse, and changed-profile image selection. Fix package-cache
  directories and explicit mkosi output paths; keep final image assembly fresh.

### Fixed
- **Changes measurements.** The initrd matches the `confai-scratch` serial over
  every attached virtio disk except the image disk, instead of only
  `/dev/vdb`-`/dev/vdd`, so a scratch disk that enumerates behind the other
  launch disks still backs the writable state. Rebuild images and approve new
  reference values (every SNP launch digest, TDX RTMR[1] and RTMR[2]).
- Preserve the empty extra-package field when checking compiler-tool cache
  stamps, so restored tools are reused by ordinary builds.
- Honor an explicitly staged registry-auth file when fetching CPU attestation
  artifacts, matching the GPU attestation hook.

### Changed
- **Changes measurements for `attest-gpu` builds.** Pin the published GPU
  attestation runtime instead of the unpublished-artifact sentinel and stage
  its versioned libnvat/ICU dependencies. The CPU-only base is unaffected.
- **Changes measurements.** The trusted DSDT is compiled into the measured
  kernel with the pinned kernel tools tree. A mandatory kernel gate admits
  only that table before AML namespace parsing and rejects secondary tables,
  dynamic loads, method installation and table unloading. Missing trusted
  AML stops boot before init. Host definition blocks are dropped while the
  root table is parsed, so a healthy boot logs no ACPI errors, and the
  patch's Kconfig refuses the alternate table loaders. The early-initrd
  DSDT archive is removed; consumer fragments cannot disable the policy.
  Rebuild consumer kernels and images and approve new reference values
  after hardware acceptance.
- **Breaking for readers of older manifests.** `trusted_dsdt_sha256` and
  `trusted_aml_patch_sha256` are required in `inputs.kernel`; `confos pull`
  and `confos run` reject manifests from builders without the gate.
- The ACPI harness runs in its own tools tree beside the production one
  (`confos kernel-source --acpi-harness`), so QEMU and Python leave the
  measured kernel-builder tree and its digest.

## [0.5.0] — 2026-09-14

**Breaking upgrade; changes measurements.** Rebuild images, publish their
new manifests, and update verifier allowlists. Upgrade build hosts to mkosi
v27 and declare every required writable state directory before deploying.
See [Versioning](docs/VERSIONING.md) for the measurement migration policy.

### Changed
- **Changes measurements.** Base and initrd apt snapshots advance from
  `20260430T000000Z` to `20260906T000000Z` (#130), picking up package and
  security updates. Host build dependencies follow the base pin; the
  kernel-builder tools tree retains its separate snapshot.
- **Changes measurements.** The guest kernel moves from the EOL 6.16.12 line
  to the maintained 6.18.49 LTS release. The kernel.org checksum is verified
  through the repository-pinned autosigner key. The roll also adopts 6.18's
  `CONFIG_KSTACK_ERASE` control without runtime disablement and pins
  `hash_pointers=always` on the measured command line. The new legacy-xtables
  gate and default-on deprecated tracefs alias/event-probe interfaces are
  pinned off; downstreams that require `iptables-legacy` must opt in through
  their own kernel fragment.
- **Changes measurements (once).** mkosi is bumped v26 → v27 (#116):
  `bin/setup` and CI install exactly `mkosi.git@v27`, and `MinimumVersion=27`
  fails stale hosts closed. mkosi's own behavior shapes measured bytes, so
  the bump rolls measurements once. v27's `ToolsTreeSnapshot=` is banned by
  `bin/lint` alongside `Snapshot=` (#115) — it rides apt's fail-open deb822
  `Snapshot:` field, so the sandbox-tree URI pinning (#96) stays the only
  mechanism. Existing installs don't self-upgrade: run
  `uv tool install --force git+https://github.com/systemd/mkosi.git@v27`.
- **Changes measurements. Breaking for images that mutate the root at
  runtime.** The initrd now runs directly from the read-only dm-verity root.
  The previous whole-root overlay allowed a root-owned write to shadow a
  measured binary, configuration file, or unit—including attestation-api—
  while the launch measurement remained valid.

  Writable state is now limited to directories declared by the measured image
  in `/usr/lib/confai/state.d/`: the base declares `/var`, `/home`, `/root`,
  and `/tmp`; the ssh profile adds `/etc/ssh`; external profiles can add
  their own files. `/run` remains a tmpfs. Missing declared directories fail
  the boot instead of being silently skipped. Each distinct path receives
  separate overlay backing, so names such as `opt/a-b` and `opt/a/b` cannot
  accidentally share writable data.

  There is no mutable-root opt-out, including for `--profile dev`. Runtime
  `apt install` and cloud-init writes to undeclared `/etc` paths no longer
  work. Bake packages, configuration, and accounts with `--package` and
  `--extra`. The Caddy tutorial now follows this model. Before upgrading, the
  c8s node-image profile
  must declare `/etc/rancher`, which rke2 writes at runtime.

  Supporting changes adapt cloud-init, hostname handling, DNS, machine-id, and
  operator-key staging to a read-only `/etc`. A login shell prints the
  writable set and points at `state.d`, so "Read-only file system" is
  explained where it is hit. Cloud-init's user-data source is restricted to
  the baked seed: only NoCloud is enabled, its `seedfrom` is pinned to the
  local seed directory, and probing for attached `cidata` disks is disabled.
  Host-supplied SMBIOS URLs and other datasources cannot replace the payload.
  Missing or incomplete seed files disable cloud-init, while an existing
  profile disable marker is preserved. NoCloud still parses SMBIOS metadata,
  including instance ID and datasource mode; those values remain untrusted.
  Measured runtime user-data is future work. The dev profile now appends to
  the base kernel command line instead of replacing it.

### Fixed
- External profiles can use image-relative symlinks inside drop-in-local
  `mkosi.extra` and `mkosi.skeleton` trees (#117).
- GPU attestation fetching fails closed when libnvat's dependencies cannot
  resolve on the build host (#122).
- Kernel tarball downloads retry on any curl error (#113).
- `tdx-measure verify` read RTMR[0..3] from the wrong TDREPORT offsets
  (720/768/816/864 instead of 584/632/680/728 — TDINFO begins at byte 256,
  not 512, and the register block follows ten fields, not four), so CCEL
  replay verification reported a mismatch against every genuine TDREPORT.
  RTMR[3] is additionally no longer treated as a replay failure: runtime
  extends (e.g. the initrd's operator-key extend) never appear in the CCEL,
  matching attestation-rs's `verify_ccel_against_rtmrs`. Verification-path
  only; **no change to build outputs or measurements**
- **Changes measurements (once).** Host build deps are snapshot-pinned
  (#36): `bin/host-deps` installs them from snapshot.ubuntu.com at a
  committed timestamp with a fail-closed live-mirror guard, closing the
  unpinned host-toolchain input (iasl compiles the trusted DSDT; ovmf
  supplies the published firmware). The host pin is the base image's
  `mkosi.sources` timestamp, including this release's September snapshot
  update. Changes to that pin can change firmware and toolchain bytes
  and therefore measurements.

### Added
- Automated kernel and apt snapshot update proposals, with signed kernel
  checksum verification, plus GitHub Actions dependency updates (#121,
  #128).

### Known limitations
- Host-supplied ACPI AML is not fully excluded: the initrd DSDT override
  depends on host-controlled table identifiers and revision, and does not
  exclude secondary AML tables. The kernel enforcement proposed in
  [#132](https://github.com/confidential-dot-ai/confidential-os-builder/pull/132)
  is deferred to a later release.

## [0.4.3] — 2026-08-18

### Added
- **Changes measurements (once).** SNP arm of the initrd operator-key
  binding (#106, c8s#331): with no runtime-extend register on SEV-SNP, the
  initrd reads its own report via ConfigFS-TSM and fails closed unless
  HOSTDATA equals sha256 of the staged operator pubkey. A keyless launch
  carries all-zero HOSTDATA and is caught. The initrd change rolls both
  platforms' measurements once
- Per-lineage kernel config snapshots (#105, #66): fragment builds write
  `config-x86_64-<stem>.snapshot` beside their fragment, in the caller's own
  tree; the committed bare-baseline lockfile was regenerated from the exact
  CI-resolved bytes (kernel bit-identical, verified `0cf18191…` before and
  after)

### Fixed
- CDI tarballs are byte-reproducible: tar headers no longer carry the source
  files' mtime/uid/gid, so identical artifacts produce an identical layer and
  image digest. Changes the CDI image digest once (measurements unaffected —
  the digest wraps the measured bytes, it is not itself measured)
- attest-gpu profile serves SNP requests and can open `/dev/sev-guest`,
  matching the attest profile (#102, #103)
- CI base builds reuse the kernel cache instead of rebuilding every push
  (#104; build time 13-16m to ~3m, no artifact change)

## [0.4.2] — 2026-08-15

### Fixed
- **Changes measurements (once).** The apt security pocket was live and
  unpinned (#96): `Mirror=` snapshot URLs pin only main/updates — mkosi
  hardcodes `security.ubuntu.com` — so 74/478 kernel-builder tools-tree
  packages could drift between builds. mkosi's `Snapshot=` is no fix either:
  it never reaches the tools tree, and apt's deb822 `Snapshot:` field keeps
  the live repo active alongside the snapshot. Build-time apt sources now
  ship whole as `mkosi.sandbox` deb822 files pinning every pocket to
  snapshot.ubuntu.com by URI (no apt snapshot support needed), handed to the
  tools tree via `ToolsTreeSandboxTrees=`. confos also scans every mkosi
  run's apt log and fails on any live-mirror fetch — config presence is not
  proof, the log is.

## [0.4.1] — 2026-08-13

### Fixed
- **Changes measurements of module-signing kernels (once).** The #85 fix in
  v0.4.0 was incomplete: with `CONFIG_MODULE_SIG=y`, leaving
  `CONFIG_MODULE_SIG_KEY` at its default (`certs/signing_key.pem`) makes
  `certs/Makefile` GENKEY a fresh keypair every build and bake its
  certificate into the system keyring — nonreproducible regardless of
  `MODULE_SIG_ALL`. `kernel/gpu.config` now sets `CONFIG_MODULE_SIG_KEY=""`
  and the builder rejects any resolved config that enables module signing
  without it
- BTF encoding pinned to one thread (`pahole -j1` in the staged tree):
  parallel BTF dedup is order-nondeterministic; hardening alongside the fix
  above
- apt retries (`Acquire::Retries` via `mkosi.sandbox/` trees): a transient
  snapshot.ubuntu.com 503 killed the v0.4.0 base-image build on the first
  failed fetch

## [0.4.0] — 2026-08-13

### Changed
- **Changes measurements (once, GPU images).** The steep → confos rename is
  finished (#88): `bin/steep-fetch-{gpu,attest-gpu}` are now
  `bin/confos-fetch-{gpu,attest-gpu}`, and the NVIDIA module build stamps
  `KBUILD_BUILD_USER`/`KBUILD_BUILD_HOST` change `steep` → `confos`, matching
  the kernel's own stamps at last — the stamps are baked into the module
  bytes, so the rootfs and RTMR[2] roll once alongside this release's other
  measurement changes. Historical changelog entries keep the old name

### Removed
- The `c8s` mkosi profile, `bin/build-c8s`, and the `c8s`/`c8s-dev`
  kernel fragments: the node-image definition now lives in the c8s repo
  (`node-guest-image/`) and is staged at build time via `--profile-dir`
  ([c8s#264](https://github.com/confidential-dot-ai/c8s/issues/264)).
  No measurement change for images built from the moved copy — it is
  byte-identical and CI-enforced against this repo until this removal.

### Fixed
- **Changes measurements (once).** The guest kernel now builds bit-reproducibly. Two KSPP hardening plugins seeded
  themselves from `/dev/urandom` per build: `CONFIG_RANDSTRUCT_FULL`, so every
  rebuild produced a different `vmlinuz` and rolled all downstream measurements
  on any cache miss (#85). confos now stages a committed public seed
  (`kernel/randstruct.seed`) for RANDSTRUCT and passes
  `-frandom-seed` (derived from it) to pin `latent_entropy`, whose sha256
  joins the kernel fingerprint; the seed is public by design (it makes the layout predictable),
  same posture as the module-signing certificate. The KSPP hardening is kept —
  per-build randomization gave nothing to an image every guest runs identically
- **Changes measurements (once).** Kernel builds are bit-reproducible: the
  module-signing trust anchor is now a committed public certificate
  (`kernel/module-signing.crt`), built into the system keyring, instead of a
  certificate the kernel build generated per run — which made vmlinuz, and
  every measurement downstream of it, differ on each kernel cache miss (#85).
  `CONFIG_MODULE_SIG_ALL` is off and enforced against the resolved `.config`,
  so no private key exists at kernel-build time; `bin/steep-fetch-gpu` signs
  the NVIDIA modules with the matching key from `MODULE_SIG_KEY_PEM` /
  `MODULE_SIG_KEY` and refuses a key that does not match the certificate.
  `confos build --module-signing-cert` overrides the default for consumers
  that own their image's trust anchor (docs/module-signing.md)

### Added
- `confos build --profile-dir <dir>`: enable an mkosi profile from an
  out-of-tree directory (copied under `mkosi.profiles/<basename>` for the
  build's duration, enabled like `--profile <basename>`), so a consumer
  repo can own its image profile while this repo stays the builder. The
  directory must be self-contained — symlinks and `Include=` paths in its
  config tree pointing outside it are rejected, since staging re-parents
  them (links under its own `mkosi.extra/` are exempt, being image-relative)
  ([c8s#264](https://github.com/confidential-dot-ai/c8s/issues/264))
- `confos build --sync-input NAME=VALUE`: stage a value as
  `mkosi.local/.confos-sync-inputs/<NAME>` for profile sync hooks — the
  sanctioned tunnel for consumer inputs (sudo strips the environment mkosi
  runs under), replacing hand-written files in this repo's tree

### Changed
- `confos build` takes an exclusive whole-checkout lock (`.confos-build.lock`)
  for the duration of the run. Builds already could not overlap — they share
  `mkosi.local/`, `mkosi.profiles/`, `mkosi.output/` and `output/` — but the
  second one raced silently instead of saying so; it now fails immediately.
  The kernel releases the lock on process death, hard kills included, which
  is what lets the recovery below tell "abandoned" from "in use" without
  guessing

### Fixed
- A hard-killed build no longer leaks staged inputs into the next one. Both
  staging paths run cleanup on the way *in* as well as out: the
  `--sync-input` directory is cleared (so a later build that passes none of
  its own can't silently inherit, say, the wrong component ref), and orphaned
  `--profile-dir` copies are swept from `mkosi.profiles/` on every build —
  previously one could be picked up by a plain `--profile <name>`, or
  committed into this repo by `git add -A`

## [0.3.0] — 2026-08-07

### Added
- GPU confos profile (#68)
- `bin/lint` gates apt mirrors: every mirror must be a time-pinned
  `snapshot.ubuntu.com` URL, and every package-installing image (and
  configured tools tree) must declare one — an outage workaround can no
  longer outlive the outage (#79)

### Changed
- **Changes measurements.** Apt mirrors re-pinned to `snapshot.ubuntu.com`
  (base + tools `20260430T000000Z`, kernel-builder `20260405T000000Z`),
  removing the TEMP(2026-07-06) `archive.ubuntu.com` outage workaround, and
  the verity initrd — previously never mirror-pinned — now builds from the
  base snapshot. The next build of an otherwise-unchanged config rolls its
  measurement once, after which rebuilds stop drifting with build date (#79)
- c8s profile: default `C8S_REF` is the pinned published c8s commit
  `3a2517b` (the deployed release) instead of tracking `main`; CI still
  overrides per build (#79)

### Fixed
- GPU: udev probe held until FLR completes (#76); slow or degraded GPU
  bring-up no longer fails boot (#77)
- attestation-api: per-GPU nvidia char devices allowed (#73)
- c8s profile: node-image admission inventory and a reproducible GPU
  module build (#74); nested cluster networking kept reachable (#75)
- Boot: 120s wait-online stall from the phantom `dummy0` link (#78)
- Build manifests record the `image.raw` checksum (#55)

## [0.2.0] — 2026-07-13

**Steep is renamed to ConfidentialOS Builder**

Breaking changes for existing users:
  - Binary renamed: `steep` is now `confos`
  - Repository moved to [confidential-dot-ai/confidential-os-builder](https://github.com/confidential-dot-ai/confidential-os-builder)
  - Crate renamed to `confidential-os-builder`
  - Env vars renamed: `STEEP_QEMU_BIN`, `STEEP_FIRMWARE`, `STEEP_TDX_FIRMWARE`,
    `STEEP_OCI_REGISTRY` → `CONFOS_QEMU_BIN`, `CONFOS_FIRMWARE`,
    `CONFOS_TDX_FIRMWARE`, `CONFOS_OCI_REGISTRY`
  - Default registry and published base images move to
    `ghcr.io/confidential-dot-ai/confidential-os-builder`; existing
    `ghcr.io/confidential-dot-ai/steep` tags remain but are frozen.
  - OCI artifact media types updated:
    - `application/vnd.steep.image.v1` →
    `application/vnd.confos.image.v1`
  - **Changes measurements.** The baked-in guest hostname and the cloud-init
    seed (`instance-id`, `local-hostname`) are renamed `steep` → `confos`,
    along with the kernel build stamps (`KBUILD_BUILD_USER`/`KBUILD_BUILD_HOST`)
    and comments in measured image-input files, so every published 0.1.x
    measurement is invalid for 0.2.0 builds.

## [0.1.1] — 2026-07-13

- Add direct-kernel boot mode for running inside Kata Containers (#42)
- Add workload measurement hook to TDX attestations and verifications (#43)

## [0.1.0] — 2026-07-13

Initial public release.

### Added

- `steep build` — reproducible dm-verity + UKI image pipeline on mkosi, with
  cloud-init/`--extra`/`--package`/`--script` content injection.
- Hardened pinned guest kernel (Linux 6.16.x) with fragment-based
  configuration and a committed resolved-config snapshot lockfile.
- Manifest schema v3, supporting images for AMD SEV-SNP and Intel TDX.
- Intel TDX support: offline MRTD/RTMR computation and attestation
  verification tooling (`crates/tdx-measure`).
- AMD SEV-SNP support: per-SMP IGVM generation and offline launch-digest
  computation (`crates/igvm-tools`), QEMU+KVM semantics.
- `steep run` (SNP → KVM → emulated tier autodetection, port forwarding,
  ephemeral encrypted scratch disks)
- `steep push` / `steep pull` (OCI via oras)
- CI publishes base image as `ghcr.io/confidential-dot-ai/steep:base`

[Unreleased]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.4.3...v0.5.0
[0.4.3]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/confidential-dot-ai/confidential-os-builder/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/confidential-dot-ai/confidential-os-builder/releases/tag/v0.1.0
