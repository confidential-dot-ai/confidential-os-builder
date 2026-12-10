# Reproducibility and Attestation Verification

## The Problem

Remote attestation requires a verifier to compare a hardware-signed measurement against an **expected value**. If the same inputs produce different measurements on each build, the verifier has nothing stable to compare against. We have implemented `confos build` so runs with identical config can produce completely identical roothashes, UKIs, and IGVM measurements.

## Our Approach

We achieve **bit-identical base images** from mkosi. The base image (Ubuntu + stock packages) produces the same roothash and UKI SHA256 across consecutive builds. This gives us a reproducible foundation, and is a common approach  for confidential computing deployments.

### Trust model

```
Verifier checks:
  1. SNP attestation report is hardware-signed (AMD VCEK) ✓
  2. IGVM launch measurement matches published measurement ✓
  3. Published measurement obtained via a trusted channel ✓
  4. (Optional) Verifier reproduces base image to confirm our toolchain is honest ✓
```

Confidential OS Builder does not yet sign published measurements
(cosign/sigstore signing is planned); until then step 3 rests entirely on the
channel the verifier fetched `manifest.json` from, e.g. this repository or a
user's own build.

The base image reproducibility serves as an **audit mechanism** — anyone can
rebuild it to verify we aren't shipping a tampered base.

## Config for reproducibility

We use several techniques to ensure the results of our builds are reproducible, including `mkosi` configuration, environment variables, and package management configuration.

### mkosi.conf

| Setting | Value | Purpose |
|---------|-------|---------|
| `Incremental` | `false` | No stale build cache leaking between builds |
| `SourceDateEpoch` | `0` | Clamps all file mtimes to epoch 0 |
| `Seed` | `d4f09d27-7e4e-4b1a-9c3a-deadbeef0001` | Deterministic partition UUIDs, verity salt, GPT metadata |
| `EnvironmentFiles` | `mkosi.env` | Passes env vars to systemd-repart sandbox |
| `ExtraSearchPaths` | `repart-bin` | Sorted `mcopy` wrapper, so the ESP bytes do not depend on the build host's directory order (systemd-repart < 262 copies subdirectories in `readdir()` order; upstream fix f191ca982c) |

### mkosi.env

| Variable | Purpose |
|----------|---------|
| `SOURCE_DATE_EPOCH=0` | Propagated to dpkg/apt for timestamp clamping |
| `SYSTEMD_REPART_MKFS_OPTIONS_EXT4=-E hash_seed=<fixed>` | Deterministic ext4 directory hash seed (undocumented for ext4 but confirmed working on systemd 257) |

### apt mirror pinning

Identical package *versions* across builds are enforced by pinning every
apt pocket to one point-in-time `snapshot.ubuntu.com` timestamp via each
image dir's `mkosi.sandbox/etc/apt/sources.list.d/mkosi.sources` (#96 — the
older `Mirror=`/`ToolsTreeMirror=` mechanism left the security pocket
live and is rejected by `bin/lint`). Bumping that timestamp is the
deliberate act that picks up security updates — and changes the roothash.

The sources read from `mirror+file:/etc/apt/mirrors/ubuntu.list`, which
lists that timestamp twice: our copy on Azure Blob Storage first
(priority 1), `snapshot.ubuntu.com` second (priority 2). apt tries the
second only for a file the first cannot serve. The copy holds Ubuntu's
signed files unchanged under the same paths, filled by
`bin/mirror-apt-snapshot` (the `apt-mirror` workflow: on pin bumps and
after trusted builds on main). `Signed-By:` and the InRelease hashes apply
to both entries, so the copy cannot change what apt installs, only whether
the download succeeds.

Two guards keep this fail-closed: `bin/lint` asserts the config shape
(mirror-list `URIs:` lines, both list entries at the same timestamp, no
`Mirror=`/`Snapshot=`), and confos's
`run_mkosi` scans the apt transcript of every build and fails on any
fetch from a live ubuntu.com mirror — config presence alone has failed
open before.

### OpenSSH

The `ssh` profile does not install Ubuntu's OpenSSH. It builds the Debian
source package named in `mkosi/base/mkosi.profiles/ssh/openssh.version`
inside the image build:

- `mkosi.sync` fetches each file from `deb.debian.org`, falling back to the
  pinned `snapshot.debian.org` timestamp when the pool no longer serves it.
  This fetch is outside `snapshot.ubuntu.com`, the live-Ubuntu-mirror guard,
  and `bin/mirror-apt-snapshot` (the Debian files are not mirrored to Azure
  Blob Storage). Integrity rests on the reviewed `openssh.version` `.dsc`
  SHA-256 and the SHA-256s the `.dsc` lists for the other files, verified in
  `mkosi.sync` and again by `dpkg-source`.
- `mkosi.build.chroot` builds the binaries without network, with build
  dependencies from the pinned Ubuntu snapshot, a fixed build path, and
  `TZ=UTC` / `LC_ALL=C.UTF-8`. `VolatilePackages=` installs them.
- `mkosi.postinst.chroot` fails the build unless `openssh-client`,
  `openssh-common`, `openssh-server` and `openssh-sftp-server` are all at the
  pinned version, runs `sshd -t`, and removes `/etc/ssh/ssh_host_*` for
  reproducibility (matching `mkosi.finalize`).

Snapshot bumps do not update OpenSSH. The `pin watch` workflow runs
`.github/scripts/openssh-source` weekly. When Debian unstable has a newer
upload, the script checks the `.dsc` signature against the tag2upload key
and the upstream tarball signature against the OpenSSH release key, and
verifies that Debian's orig tarball matches upstream, before opening a bump
PR. Both keys live in `.github/keys/`.

**Trust boundary:** the two signatures prove that Debian uploaded the `.dsc`
and that its `.orig` tarball holds the upstream release unchanged; they do
not verify `debian/` against any upstream reference, and the bump PR diff
only changes `openssh.version`. Before merging a bump PR, review the Debian
changelog and `debian/` diff (via `debdiff` or Salsa) and re-check
`BuildPackages=` against `debian/control`. An upload signed with a
maintainer's personal key fails the script and must be verified by hand
with `gpgv` against `debian-keyring`, with the signer noted in the PR (see
`.github/keys/README.md`).

### Host toolchain pinning

The build host's own toolchain shapes measured bytes too (#36): `ovmf`
provides the published SNP firmware. The trusted DSDT compiler (`iasl`
from `acpica-tools`) now runs inside the snapshot-pinned kernel tools
tree, so image assembly does not use the host's compiler.
`bin/host-deps` installs all host
build deps from `snapshot.ubuntu.com` at the base image's committed
pin (read from its `mirrors/ubuntu.list`, so one bump moves image and host
toolchain together), confining apt to a snapshot-only source list
(pinned above priority 1000, so the dep closure moves to the snapshot's
versions even when the runner image is ahead) and scanning the apt
transcript for live-mirror fetches, with the shell scanner and
`is_live_mirror_fetch` tested against one shared vector fixture
(`tests/fixtures/live-mirror-vectors.txt`) so they cannot drift apart.
Its CI deb cache is an optimization, never an authority: a manifest
records the pin, host release, package list, resolved versions, and
deb hashes, and any mismatch falls back to a fresh snapshot install.
CI and `bin/setup` install host deps only through it, and `bin/lint`
rejects raw apt installs elsewhere in `bin/` and `.github/`.

mkosi itself is pinned to v27 — `bin/setup` and CI install exactly
`mkosi.git@v27`, and `mkosi.conf` enforces `MinimumVersion=27` as a
floor — since mkosi's own behavior is part of the build's determinism.
The Rust toolchain that builds the `confos` binary is *not* pinned:
confos's contributions to the measured artifacts (initrd metadata
normalization, the IGVM file, the precomputed measurements) are deterministic data
derived from fixed inputs, so the compiler version doesn't affect
artifact bytes the way a package-set change would.

The kernel cache fingerprints both `kernel/trusted-dsdt.asl` and the
version-specific AML enforcement patch alongside the existing source,
configuration and toolchain inputs. A change to either forces a rebuild;
legacy manifests with absent input hashes miss the cache. The generated
custom-DSDT header is compiled into the kernel, and its source and patch
hashes are recorded in kernel and image metadata. Independent clean-build
reproduction and hardware acceptance must be repeated for this pipeline;
earlier early-initrd results do not validate the new kernel inputs.

### mkosi.finalize

Reproducibility cleanup:
- Truncate `/etc/machine-id` and `/var/lib/dbus/machine-id`
- Delete dpkg/apt/alternatives logs, journal dir
- Delete apt cache, ldconfig aux-cache, man cache
- Delete random seeds, cargo cache
- Delete SSH host keys (regenerated per-VM on first boot)

## Open Questions

**Will adding packages to the base image break reproducibility?**
Adding packages to `Packages=` in mkosi.conf should remain reproducible as long as the same package versions are installed (same apt mirror state). The finalize cleanup handles the logs and caches that package installation creates. This needs testing.

## How Others Solve This

### Constellation (Edgeless Systems)
- Fully baked immutable image with dm-verity, architecturally closest to confos
- Base image built with mkosi, toolchain pinned via Nix
- Default: users fetch signed measurements from Edgeless's registry (cosign + Rekor transparency log)
- Paranoid path: reproduce from source via Bazel + Nix
- Per-deployment config (cluster identity) measured into a separate PCR, not the image
- Project has moved to Contrast (confidential containers)

### Flashbots BuilderNet
- Full image reproducibility required — every operator must produce identical TDX measurements
- Built with Yocto (exploring mkosi migration)
- Strongest trust model: decentralized, no single party trusted
- Reference measurements published at measurements.buildernet.org

### CoCo / Kata Containers (CNCF)
- TEE boot stack measured and requires reference values (small surface)
- Container workloads verified via image signatures (cosign/sigstore), not measurement matching
- Hardware attestation proves the policy enforcement engine is genuine
- Key Broker Service releases secrets only if attestation + signature policy passes

### AWS Nitro Enclaves
- Entire application baked into an immutable EIF
- PCR values computed at build time, explicitly support reproducible builds via Kaniko
- Trust root is AWS's Nitro Hypervisor (not CPU-level TEE)

### Cloud Providers (Azure, GCP)
- vTPM-mediated attestation with proprietary firmware
- Reference values managed internally (Azure MAA, Google Cloud Attestation)
- Firmware is closed-source and not reproducible — users must trust the provider
- Guest OS measurements are the user's responsibility

## References

- [Reproducible Arch images with mkosi — Jelle van der Waa](https://vdwaa.nl/mkosi-reproducible-arch-images.html)
- [edgelesssys/reproducible-mkosi](https://github.com/edgelesssys/reproducible-mkosi)
- [Reproducible builds for confidential computing — Edgeless Systems](https://www.edgeless.systems/blog/reproducible-builds-for-confidential-computing)
- [systemd/systemd#28695 — reproducible verity salt and UUID](https://github.com/systemd/systemd/pull/28695)
- [systemd/mkosi#2957 — reproducible UKI](https://github.com/systemd/mkosi/issues/2957)
- [systemd/mkosi#1112 — reproducible builds tracking](https://github.com/systemd/mkosi/issues/1112)
- [systemd/mkosi#2962 — Environment= space-splitting bug](https://github.com/systemd/mkosi/issues/2962)
- [FOSDEM 2024 — Reproducible Builds for Confidential Computing](https://archive.fosdem.org/2024/schedule/event/fosdem-2024-1769-reproducible-builds-for-confidential-computing-why-remote-attestation-is-worthless-without-it/)
- [Constellation attestation architecture](https://docs.edgeless.systems/constellation/architecture/attestation)
- [CoCo attestation flow](https://confidentialcontainers.org/docs/attestation/)
- [IETF RFC 9334 — RATS Architecture](https://datatracker.ietf.org/doc/rfc9334/)
- [SOURCE_DATE_EPOCH specification](https://reproducible-builds.org/specs/source-date-epoch/)
- [Flashbots BuilderNet v1.3](https://buildernet.org/blog/2025/04/28/buildernet-v1.3)
- [Trail of Bits — Notes on AWS Nitro Enclaves](https://blog.trailofbits.com/2024/02/16/a-few-notes-on-aws-nitro-enclaves-images-and-attestation/)
- [Confidential Computing Transparency Framework](https://arxiv.org/html/2409.03720v2)
