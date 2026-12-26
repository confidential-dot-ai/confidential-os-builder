# General-purpose images

`general-purpose` and `general-purpose-gpu` are opt-in, operator-managed CVM
environments for CPU/GPU applications and containers. They contain no customer
keys, models, IPs or GPU counts. These images are distinct from
the hardened base and the serial-autologin `dev` profile.

## Contents and policy

- Both images: Docker, containerd, runc, Git, Python, package installs and SSH.
- Memory/swap, CPU-quota and PID-limit support; configure limits per container.
  `container-runtime-check` rejects runtimes missing these capabilities.
- GPU only: NVIDIA CDI, open driver `595.112.13` (from `gpu`), CUDA `13.2.2`, NCCL `2.29.7`,
  OpenMPI and checksum-pinned `nccl-tests`.
- Git, Python pip/venv, build tools and normal package-manager metadata.
- Key-only SSH, including the launch-bound `opkeydata` public-key bundle.
- CPU attestation from `attest`; GPU attestation from `attest-gpu`. The attest
  port (8400) takes a nonce only and answers with the SSH host keys and a
  quote over both; `attestation-api` itself listens on `127.0.0.1:8401`. See
  [SSH host keys of a general-purpose guest](VERIFYING.md#ssh-host-keys-of-a-general-purpose-guest).
- Docker bridge/host networking, DNS, forwarding and NAT. No guest egress
  allowlist or inbound firewall policy is installed. Host/provider networking
  and KubeVirt port exposure remain separate responsibilities. Authenticate
  and encrypt application traffic; prefer localhost-bound services plus SSH
  tunnels until an application access policy is configured.

The shared kernel policy enables privileged cgroup BPF, user namespaces, veth,
bridges, netfilter and io_uring. CRIU, kcmp, userfaultfd, FUSE and TUN stay off;
system-mapping sealing stays on. The CPU kernel keeps modules and vsock off.
GPU adds the existing signed-module/latch and vsock policy. Lockdown, trusted
AML, measured boot and lower-root dm-verity remain. Unprivileged BPF is disabled.
See the [baseline kernel security policy](KERNEL-SECURITY.md) and the
[CPU](../mkosi/base/mkosi.profiles/general-purpose/README.md) and
[GPU](../mkosi/base/mkosi.profiles/general-purpose-gpu/README.md) profile READMEs
for exact changes, reasons and limitations. Each candidate requires fresh
acceptance against its own manifest.

**Runtime installs are not launch-measured.** `/boot`, `/etc`, `/opt` and `/usr`
have writable ephemeral overlays; software and configuration there can change
after attestation. The measured lower filesystem remains verity protected.
Attestation identifies that lower image and its launch, not current application
code, Docker layers, SSH configuration or installed packages. Guest root is
trusted to administer those. See [the threat model](THREAT_MODEL.md).

Without an encrypted scratch disk, all overlays share the initrd's 2 GiB RAM
backing store. Use `/var/lib/user-data`, once mounted, for large model caches,
Docker data and Python virtual environments; see
[Persistent user-data](#persistent-user-data). Ephemeral package installs do
not survive reboot.
Additional unsigned/DKMS kernel modules still cannot be installed or loaded.

## Build and publish

On a Linux build host with `bin/setup` prerequisites:

```bash
bin/build-image general-purpose
bin/build-image general-purpose-gpu
```

GPU builds need `MODULE_SIG_KEY` or `MODULE_SIG_KEY_PEM` matching the committed
public certificate. A local test certificate can be selected with
`--module-signing-cert /path/to/test.crt`; it changes the image measurements.
Never commit or bake the private key. CPU builds require no signing secret.
Recipes, profile composition, platform and build-time memory are registered in
[`ci/images.json`](../ci/images.json); local and CI builds use the same wrapper.

Sync/post-install hooks fetch verified CUDA/NCCL inputs and automatically
compile MPI and non-MPI tests. The build memory setting is not a GPU-count
setting. TDX CPU, memory and device layouts still need hardware acceptance.

The `Build General-Purpose Images` workflow selects recipes affected by changed
profiles. Shared configuration edits rebuild all affected recipes. It uses the
large runner and shared caches for tools, kernel sources and distro packages;
compiled kernels remain input/lineage-specific. GPU downloads, unsigned modules
and CUDA/NCCL inputs are reused where their compilation/checksum inputs match.
Unsigned modules are always copied and freshly signed before image staging.
The [cache/selection design](IMAGE-CI.md) explains cache scope and trust.
Cached downloads are checksum-checked again. Two builds must have identical
manifests (excluding the report timestamp) and verity hashes before publication.
This is same-input reproducibility, not proof of hardware compatibility or
cross-host reproduction. The resolved kernel snapshot is uploaded for review.

CI publishes to `ghcr.io/confidential-dot-ai/confidential-os-builder`:

| Tag | Purpose |
|---|---|
| `general-purpose-<commit>`, `general-purpose-gpu-<commit>` | confos artifacts with disk, firmware and manifest |
| `<image>-<commit>-cdi` | KubeVirt CDI import representation |
| `<image>-latest`, `<image>-cdi-latest` | Main-branch aliases only |

Feature branch builds do not publish by default. A manual dispatch with
`publish=true` enables commit-tagged candidate publication after CI checks and
reproducibility comparison, allowing retrieval for hardware acceptance.
Publication alone does not approve stable release or customer handoff; complete
the profile's runtime and review gates first. Only main updates latest aliases.
Deploy by OCI digest, not a moving tag. Download the matching manifest
with `confos pull <artifact-reference> output/general-purpose-gpu`; compare attestation
against `output/general-purpose-gpu/manifest.json`. CDI and confos representations have
different OCI digests. Do not reuse a different image's reference values.

## Launch contract

GPU counts are detected at runtime; qualify supported hardware layouts
individually. The image can also boot without GPUs for SSH/container diagnostics;
GPU checks and NCCL fail explicitly then.

For KubeVirt, attach:

- The read-only OS image from the matching `-cdi` artifact.
- An Intel TDX domain. GPU images also need selected PCI devices and VSOCK
  for host QGS; the CPU image uses the ConfigFS TSM quote path without vsock.
- A public-key Secret disk with `volumeLabel: opkeydata` and a file named
  `pubkey`. Put one OpenSSH public key per line; supply customer and operator
  keys here, not in the image. The initrd binds the exact bundle into RTMR[3].
  It may also carry one workload line; see [OCI workloads](#oci-workloads).
  It may carry one `# confos-user-data-key/v1` line, which has the guest
  fetch its user-data key at boot; see
  [User-data key release](USER-DATA-KEY-RELEASE.md).
  On `general-purpose-gpu` it may carry `# confos-gpu-metrics/v1`, which
  serves the GPUs' metrics on 9400 beyond loopback; see
  [GPU metrics](GPU-CC-OPERATIONS.md#6-gpu-metrics-on-port-9400-general-purpose-gpu-only).
- Optionally, one persistent user-data disk. When replacing the VM, reattach
  the same disk unchanged: never zero, repartition or reformat a retained
  disk. The guest follows what the disk holds:
  - An encrypted disk has the serial `user-data`, on virtio-scsi (as
    Confidential Cloud attaches it) or virtio-blk; the guest finds it by that
    serial in sysfs. Attach a new disk as zeros: no filesystem, no label, no
    partition table. The guest encrypts it with a key from the tenant; see
    [Persistent user-data](#persistent-user-data). Allow at least 1 GiB: LUKS2
    takes the first 16 MiB. Keep the size a multiple of 4 KiB.
  - A plaintext disk is formatted once by the host, as ext4 with filesystem
    label `user-data` on the whole disk, without a partition table. The serial
    is optional. The guest mounts it at every boot, and the host can read and
    change it; see [Plaintext disks](#plaintext-disks).

  The guest uses neither disk if two carry the serial or the label.

SSH listens on guest port 22; the operator supplies a Service or public port
forward. There is no host-root handover or serial-root autologin. Host keys
regenerate with the ephemeral `/etc` overlay at every boot; fetch them with a
quote from the attest port and verify them again after a restart or a
replacement. sshd can accept connections before attestation-api answers, so
retry the attest port for a few seconds after boot. Docker's bridge MTU ships as
1420, for the tested KubeVirt network. At each boot
`general-purpose-docker-mtu.service` lowers it, before
Docker starts, to the smallest MTU of the guest's physical interfaces when
that is smaller (1400 on a NIC capped there). It never raises it.
Docker applies it to the default bridge and to networks created afterwards; it
stores each network's MTU when it creates it. A user-defined or Compose network
kept on the user-data disk from an earlier boot keeps its old MTU: recreate it
(for example `docker compose down` then `up`) to pick up the new value.

## Persistent user-data

The user-data disk survives reboots. It is encrypted, as this section
describes, or [plaintext](#plaintext-disks). The guest follows what the disk
holds at each boot, so the host chooses the kind: check it before you send a
key.

With an encrypted disk, the host sees only ciphertext of
what you write to it after `init`. Neither TDX nor SNP gives the guest a
sealing key the operator cannot reproduce, so the key comes from the tenant
after each boot: over SSH, or from a key-release service the tenant runs (see
[Unattended unlock](#unattended-unlock)). The key is never on the launch
disk, which the host can read.

Until it is unlocked, or when no disk is attached, containerd, Docker and the
metrics collector stay down, unless the guest runs an
[OCI workload](#oci-workloads), which keeps Docker on scratch. SSH and the
attest port do not wait for the key, and the boot finishes without failed
units.

To set up and use an encrypted disk:

1. Verify the guest as in
   [SSH host keys of a general-purpose guest](VERIFYING.md#ssh-host-keys-of-a-general-purpose-guest):
   check the quote against the manifest and the key binding against a
   `pubkey` bundle that holds only your keys. Anyone whose key is in the
   bundle can log in as root and read the unlocked disk.
2. Write the attested host keys to a `known_hosts` file for this guest and use
   it with `StrictHostKeyChecking=yes`.
3. Run `confos-user-data status` over that SSH connection. If it prints
   `plaintext`, stop: the host attached a disk it can read and change, and
   Docker may already run from it.
4. Once, format the disk with a new key. The key is the exact bytes on stdin,
   32 to 4096 of them, or 32 to 256 for a disk that a
   [key-release service](#unattended-unlock) unlocks. Keep the key file safe,
   as losing it loses the data:

   ```bash
   (umask 077; openssl rand 64 > user-data.key)
   ssh -o UserKnownHostsFile=guest.known_hosts -o StrictHostKeyChecking=yes root@"$GUEST" confos-user-data init < user-data.key
   ```

5. After every boot, unlock it:

   ```bash
   ssh -o UserKnownHostsFile=guest.known_hosts -o StrictHostKeyChecking=yes root@"$GUEST" confos-user-data unlock < user-data.key
   ```

Every boot makes new host keys, and the host can attach another disk, so
verify the guest and check the status again (steps 1 to 3) before each unlock.
If SSH reports a changed host key, stop and verify; never accept the new key on
trust.

Unlocking needs the key and the LUKS2 header, which is in the first 16 MiB of
the disk. The host can overwrite the header, and the key alone does not
recover the data. To keep a copy of the header, run these commands in a root
SSH session while the disk is unlocked:

```bash
disk=$(cryptsetup status user-data | awk '$1 == "device:" { print $2 }')
cryptsetup luksHeaderBackup "$disk" --header-backup-file /run/user-data.header
```

Copy `/run/user-data.header` off the guest, then delete it there. The copy
opens nothing without the key.

If a disk that `init` formatted later reports `uninitialised` or `foreign`,
its header is damaged or gone. Restore the backup and do not run `init`: it
writes a new header and filesystem over the data, and the backup then no
longer recovers it. A guest whose launch line has `"init":true` does the same at boot to an
`uninitialised` disk, so remove that field once the disk is formatted; see
[Unattended unlock](#unattended-unlock).

To restore the header, stop `general-purpose-user-data-key` so that it cannot
format the disk meanwhile. Check that `confos-user-data status` prints
`locked`, `uninitialised` or `foreign`, copy the backup to `/run` and run the
following command, then `unlock`. Do not restore over a `plaintext` disk: it
is not the disk `init` formatted, or the host overwrote it.

```bash
cryptsetup luksHeaderRestore DISK --header-backup-file /run/user-data.header
```

`DISK` is the device node of the disk with serial `user-data`. The name can
change between boots, so check it first, for example by size with `lsblk`.

`confos-user-data status` prints `absent`, `uninitialised`, `locked`,
`unlocked`, `open` (mapped, not mounted), `foreign` (none of the kinds the
guest uses) or `plaintext` (see [Plaintext disks](#plaintext-disks)).
`uninitialised` means the first 16 MiB are zeros; the command does
not read the rest of the disk. `confos-user-data lock` stops the container runtime and closes the
disk. With an [OCI workload](#oci-workloads), the runtime is on scratch, and
`init`, `unlock` and `lock` leave it alone.

The command keeps the key in guest RAM and out of process arguments and logs.
The disk is LUKS2, aes-xts-plain64 with a 512-bit key and an Argon2id keyslot.
`unlock` checks a copy of the header held in RAM and opens with that copy, so
a header with other settings than `init` writes is refused: another cipher, a
moved data offset or IV, another sector size, or discards. A
wrong key fails without touching the disk: only `init` makes a filesystem, and
`init` refuses a disk whose first 16 MiB are not zeros unless given `--wipe`.
Even with `--wipe`, it refuses an unlocked or open disk: run `lock` first.

`init`, with or without `--wipe`, writes a header and a filesystem and erases
nothing else: on a reused disk, the old data stays readable by the host until
new writes cover it. To leave no old plaintext, start from a new disk.

Limits:

- No integrity. XTS without dm-integrity lets the host corrupt sectors, which
  then read as garbage, or roll back the disk, or single sectors, to older
  ciphertext, without the guest noticing. Encryption does not authenticate
  what you read back, including images and programs you run from the disk. The
  host also sees which sectors are written and when.
- A rebooted guest waits for the tenant, unless its `pubkey` file names a
  key-release service; see [Unattended unlock](#unattended-unlock).
- Guest root sees the unlocked data, as with any runtime state (see
  [the threat model](THREAT_MODEL.md)).

### Plaintext disks

A plaintext disk is an ext4 filesystem with label `user-data` on a whole disk,
without a partition table, on any serial. The guest mounts it at
`/var/lib/user-data` at every boot, before containerd, Docker and the metrics
collector start, so they need no action from you. SSH waits up to 90 s for the
mount. The guest does not mount a disk attached after boot: reboot, or run
`systemctl start general-purpose-user-data`, which also starts the runtime.

The host controls a plaintext disk:

- The host can read and write it, Docker's state included, so the host controls
  what Docker runs from it. Attestation does not cover its contents.
- The host can attach a plaintext disk where you expected your encrypted one.
  Your data stays encrypted on the encrypted disk, but the guest then runs
  Docker from the host's disk. If you rely on the encrypted disk, run
  `confos-user-data status` after you verify the quote and before you send a
  key, and treat `plaintext` as a refusal.
- That check is not proof. A container the host put on a plaintext disk can run
  as guest root before you log in, and can then change what the command prints
  and read a key you send. The key-release line prevents this.

A `# confos-user-data-key/v1` line in the `pubkey` file (see
[Unattended unlock](#unattended-unlock)) removes the host's choice. The
measured line says that this guest uses an encrypted disk, so the guest never
mounts a plaintext one: Docker stays down, `status` prints `plaintext`, and
`general-purpose-user-data.service` logs why.

`init`, `unlock` and `lock` refuse a plaintext disk, also with `--wipe`. The
guest does not convert one kind to the other. To move to an encrypted disk,
copy the data off, have the host attach a new blank disk instead, run `init`
and copy the data back.

Any other disk with the serial `user-data` reads as `foreign` and is not
mounted: another filesystem, ext4 with another label, or a partition table. If
two disks have the serial or the label, the guest mounts neither.
`journalctl -u general-purpose-user-data` and `confos-user-data status` name
both.

### Unattended unlock

To have the guest unlock the disk at boot by itself, run a key-release
service next to your HashiCorp Vault, cloud KMS or other key store, and add
one line to the `pubkey` file:

```text
# confos-user-data-key/v1 {"url":"https://keys.example.com/v1/release","key":"prod-db","releaseKeys":["<base64>"],"init":true}
```

`general-purpose-user-data-key` then sends a quote to the service, which
checks the image and the launch binding of the `pubkey` file and answers
with the key wrapped to a key only this guest holds and signed by a release
key the line names. The guest pipes the key into `confos-user-data unlock`,
or `init` for a blank disk when the line has `"init":true`. It retries while
the service is down or refuses, and a manual unlock over SSH keeps working.
It sends CPU evidence only, also on `general-purpose-gpu`.

Use `"init":true` only for the first launch with a new disk. A retained disk
whose first 16 MiB the host zeroed also reads as blank, and the guest would
format it before you can restore the
[header backup](#persistent-user-data). Once the disk is formatted, remove
the field from the `pubkey` file, replace the service's copy of the file, and
launch the next guest with the new file.

The service can release only a key of 32 to 256 bytes. A disk formatted with
a longer key still unlocks by hand, but not unattended. To switch such a disk
to key release:

1. Unlock the disk and copy its data off.
2. Run `confos-user-data lock`.
3. Run `confos-user-data init --wipe` with a key of 32 to 256 bytes.
4. Copy the data back.

If the service's certificate does not chain to a public CA, put your CA
certificate in the line as `ca`, the base64 of its DER form; the guest then
trusts only that certificate for the service:

```text
# confos-user-data-key/v1 {"url":"https://keys.internal.example:8443/v1/release","key":"prod-db","releaseKeys":["<base64>"],"ca":"<base64 DER certificate>"}
```

[User-data key release](USER-DATA-KEY-RELEASE.md) defines the line and the
exchange, and what the service must check.

## OCI workloads

A general-purpose guest can run one OCI image of the launcher's choosing, so
an instance is "this container image" without anyone logging in. Add one
line to the `pubkey` file of the `opkeydata` disk, after any SSH key lines:

```text
# confos-oci-workload/v1 {"image":"ghcr.io/org/app@sha256:<64 hex>","command":["serve"],"env":{"PORT":"8080"}}
```

A workload that manages containers adds the field inside the same object:

```text
# confos-oci-workload/v1 {"image":"ghcr.io/org/builder@sha256:<64 hex>","docker":true}
```

`image` is required and names the image by registry, repository and digest;
a tag alone is refused. `command` (arguments after the image) and `env` are
optional. sshd reads the line as a comment, and the file may hold no SSH key
at all, in which case nobody can log in.

`"docker": true` mounts the guest's Docker socket into the container and adds
the socket's group to it, so an image that runs as another user than root can
use it too. It is for a workload that builds images or starts other containers. Access to the socket
is guest-root-equivalent: through it the container can start another with any
device, such as the TEE's quote device, or any mount. Leave it out for a workload that
only serves. The field is part of the bound line, so a verifier that checks
the line knows whether the workload was given it.

Early in boot, `general-purpose-oci-workload-prepare` moves Docker's data root,
which holds its volumes, to `/var/lib/docker-scratch` and containerd's root,
where Docker keeps images and containers' filesystems, to
`/run/general-purpose-oci-workload/scratch/containerd` before either starts.
With a scratch disk both are on the encrypted scratch filesystem itself,
mounted at `/run/general-purpose-oci-workload/scratch`, with its `docker`
directory bound at the data root. `/var` is an overlay and cannot hold
containers' own overlays, nor those of a container runtime that keeps its
store in a volume, as a Kubernetes node run in a container does. Without a
scratch disk containerd's root is on the RAM tmpfs `/run`: images
and containers' filesystems then share its 20% of the guest's memory, and
because `/run` is mounted `nosuid,nodev`, setuid programs in a container gain
nothing. Docker's data root is then still moved to `/var/lib/docker-scratch`,
but that path is a directory of the `/var` overlay, itself in
memory, where a nested runtime's overlays cannot be mounted. A guest that
runs large images, ones that rely on setuid programs, or a container runtime
inside a container needs the scratch disk. In this mode the runtime starts
without the user-data disk, which may be absent or locked. A
[plaintext disk](#plaintext-disks) is still mounted at `/var/lib/user-data`,
for your own files: Docker and containerd do not use it.

Both daemons require that step, also after an unlock. When it fails (the
mount, the bind of the data root, which leaves both configurations untouched, or a containerd
configuration without exactly one top-level `root`), neither starts for that
boot, the workload does not run, and the failure to read is
`general-purpose-oci-workload-prepare.service`'s; the same holds for a
workload line the guest refuses. `general-purpose-oci-workload` checks again
that both stores are so, in case either changed after that step, then
pulls the image by digest and runs it as the container `confos-workload`
with `--network host --restart unless-stopped`, adding
`--device nvidia.com/gpu=all` on a GPU guest and the Docker socket with its
group when the line asks for it. A failed pull is retried every
10 s. Each boot starts from empty Docker and containerd state and pulls again, so
Docker checks the digest on every boot and no image layer or container
filesystem lives on the user-data disk.

**What the quote proves.** The initrd binds the exact bytes of `pubkey`, the
workload line included, into RTMR[3] on TDX and checks them against HOSTDATA
on SNP. A verifier that recomputes the launch binding from the exact file it
expects, any key-release or metrics line included, has checked which image the
guest was told to run, by digest. As with any general-purpose guest,
attestation covers the launch, not what a logged-in root does afterwards.

The line is on a host-visible disk: never put a secret in `env`. Images are
pulled anonymously, so private registries need credentials delivered some
other way (for example over attested SSH).

## Acceptance checks

After launch, run `confos-user-data init` on a new encrypted disk or `unlock` on
a retained one. A plaintext disk needs neither. Then, from a root SSH session:

```bash
confos-user-data status
container-runtime-check
findmnt /var/lib/user-data
df -h /var/lib/user-data
# GPU image only:
general-purpose-gpu-check
gpu-container-check
run-nccl-smoke /var/lib/user-data/results/$(date -u +%Y%m%dT%H%M%SZ)
```

With an [OCI workload](#oci-workloads), `container-runtime-check` and
`gpu-container-check` do not need user-data. If the disk is absent or locked,
skip `findmnt` and `df`, and run `run-nccl-smoke` without a path.

`general-purpose-gpu-check` compares B200/B300 PCI devices to initialized GPUs,
requires CC ON and Ready, rejects devtools and requires NVLE for multi-GPU
guests. `CONFOS_EXPECTED_GPUS=8 general-purpose-gpu-check` adds an explicit allocation
check. Diagnostics are not cryptographic attestation. The NCCL matrix uses every
initialized GPU in native and MPI paths; success requires zero validation errors.

Also verify nonce-bound CPU/GPU attestation externally against this image's
manifest: launch measurements, TCB status, GPU policy and operator-key binding.
Test a digest-pinned GPU container through CDI, Docker bridge DNS/HTTPS, a
package install and small Git/PyPI downloads. Reprovision with the retained
data disk, unlock it and repeat; check that a wrong key fails and leaves it
`locked`. Also boot with a plaintext disk and check that Docker runs from it. CI tests configuration and mocked GPU counts; it does not
replace 2-GPU and 8-GPU hardware acceptance runs.

For a release that carries the `docker` field of [OCI workloads](#oci-workloads),
also boot a candidate with `"docker": true` and an image that runs as another
user than root, and check from that container that the socket is mounted,
that `docker version` answers, and that a container it starts runs. CI checks
only the `docker run` arguments.

For a release that changes where an OCI workload's stores are kept, also boot
a candidate with a workload line and a scratch disk and check on the guest
that `findmnt --target /var/lib/docker-scratch` names the scratch device and
that `stat -c %d` differs between `/var/lib` and that directory, so the start
step would refuse an unbound one. Then run a container whose volume holds a
nested runtime's store, such as a Kubernetes node in a container, and see it
start a pod. Boot once without a scratch disk and see Docker start with its
data root on `/var`. CI runs the script against a stand-in for `mount`.
