# Architecture

A map of the codebase for contributors: what lives where, and how a
`confos build` flows through it. For the *domain* concepts (UKI, dm-verity,
IGVM, measured boot) read [CONCEPTS.md](CONCEPTS.md) first — this document
assumes them.

## Bird's eye view

Confidential OS Builder is a Rust CLI that orchestrates external tools (mkosi,
QEMU, oras, systemd's ukify/repart machinery via mkosi; iasl runs inside the
pinned kernel tools tree) plus two in-repo
Rust crates that do the measurement math. The CLI's job is deterministic
assembly; the crates' job is predicting, offline, exactly what the TEE
hardware will measure at launch.

```
bin/confos build
   │
   ├─ 1. kernel + DSDT src/commands/kernel.rs + src/kernel/*    (cached)
   ├─ 2. initrd        mkosi/initrd/ + gzip-header normalization
   ├─ 3. image         mkosi/base/ via mkosi (reproducible rootfs
   │                   + erofs + verity + ukify)       → disk.raw, uki.efi, roothash
   ├─ 4. SNP measure   src/igvm/ → crates/igvm-tools   → guest-smp<N>.igvm + digests
   ├─ 5. TDX measure   crates/tdx-measure (library)    → mrtd/rtmr1/rtmr2
   └─ 6. manifest      src/manifest.rs                 → manifest.json
```

## Repository layout

### `src/` — the confos CLI

| Path | Role |
|---|---|
| `main.rs` | clap entry point; subcommand dispatch |
| `lib.rs` | Shared argument structs and `BuildPlatform` (snp/tdx/both) |
| `commands/build.rs` | `confos build`: picks the disk or root-disk build; the mkosi arguments both share |
| `commands/build/disk.rs` | The pipeline above. The mkosi initrd has its gzip timestamp normalized and is written as `initrd.img`, whose exact bytes feed the UKI and both measurement paths |
| `commands/build/staging.rs` | Staging both builds share, under the checkout's build lock. Per-build file injections (cloud-init, `--extra`, dev-profile console) go into a temporary `mkosi.local/` overlay removed by an RAII guard; `--profile-dir` copies are staged under `mkosi.profiles/` |
| `commands/build/root_disk.rs` | `--root-disk`: runs steps 1 and 3 with mkosi `--format=directory --bootable=no` and packs the tree into `rootfs.raw` with `confos rootfs` |
| `commands/kernel.rs` | Kernel build orchestration and cache check; compile the trusted ASL with the pinned tools tree and apply the version-specific AML enforcement patch before kernel configuration/compilation |
| `commands/kernel/tools_tree.rs` | The kernel-builder tools tree: rebuild stamp, input digest and mkosi call. CI's tools cache keys hash this file, not `kernel.rs` |
| `commands/run.rs` | Boot an output dir in QEMU |
| `commands/igvm.rs` | Re-render IGVM SMP variants for an existing build |
| `commands/push.rs`, `commands/pull.rs` | OCI transfer via `oras` |
| `kernel/` | `version.rs` parses `kernel/version`; `fetch.rs` downloads the pinned tarball (SHA-256-checked); `config.rs` merges fragments and maintains the snapshot lockfile; `compile.rs` drives the mkosi kernel-builder; `manifest.rs` fingerprints inputs for caching |
| `kernel_cache.rs` | Thin cache-aware accessor `commands/build.rs` uses to get a kernel artifact |
| `igvm/invoke.rs` | Bridges to the `igvm-tools` crate to emit IGVMs and capture digests |
| `manifest.rs` | Manifest schema (v3), hashing helpers, version-gated reader — see [MANIFEST.md](MANIFEST.md) |
| `qemu.rs` | QEMU invocation: tier probing (SNP → KVM → emulated), argument construction, scratch-disk attachment (virtio-blk serial number `confai-scratch`), memory-string validation |
| `tools.rs` | External-tool discovery and subprocess error handling |

### Kernel configuration model

`kernel/` holds a version pin (`version`: LINUX_VERSION + tarball SHA) and
config fragments merged in order:

```
x86_64_defconfig → required.config → hardening.config → confidential.config → [caller fragment] → mod2yesconfig → olddefconfig
```

Later fragments win during merging, but mandatory builder invariants are
checked afterward: a consumer cannot disable the built-in DSDT or trusted
AML gate, change its header path, or enable alternate table loaders. The resolved
`.config` is written to `kernel/config-x86_64.snapshot`, a committed
lockfile — every build rewrites it and `git diff` reveals config drift. The
build fails if `olddefconfig` silently dropped any `=y` a fragment
requested (unmet dependency), rather than shipping a weaker kernel.

`kernel/trusted-dsdt.asl` is compiled to `include/confos-trusted-dsdt.h`
inside the kernel source tree. `kernel/patches/` supplies the kernel
restriction that authorizes only this built-in table before namespace
parsing, rejects dynamic AML additions, and stops boot if the trusted
primary table did not load. ASL and patch hashes join the existing kernel
cache inputs and appear in provenance metadata; legacy cache manifests
cannot satisfy the new fingerprint.

### `crates/` — measurement engines

Both are usable as standalone CLIs and are confos's only in-repo library
dependencies. They deliberately have no dependency on confos itself, so
verifiers can `cargo install` just the measurement tool.

- **`igvm-tools`** — builds IGVM files (firmware + UKI + VMSA layout) and
  computes SNP launch digests. QEMU+KVM-specific by design: page ordering
  and VMSA contents replicate that VMM exactly, because the digest only
  matches hardware reports if the simulation matches the VMM. Vendored from
  the original igvm-tools repo, developed in-tree since.
- **`tdx-measure`** — computes MRTD (TDVF simulation), RTMR[1]/RTMR[2] (UKI
  Authenticode + section chain), parses/replays CCEL event logs, and
  verifies live TDREPORTs. Modules: `tdvf`, `rtmr`, `pe`, `ccel`, `esp`.

### `mkosi/` — image definitions

| Dir | Produces |
|---|---|
| `base/` | Builds the Ubuntu root into an erofs+verity disk and UKI. Its configuration defines the filesystem content, GPT layout, and shipped `dev`, `attest`, `attest-gpu`, `gpu`, and `ssh` profiles. |
| `boot-initrd/` | Early-boot environment for the `boot-ta` and `boot-worker` UKIs. `mkosi.extra/init` finds the `confai-rootfs` disk, records its root hash as the first runtime-log event, stages the launch files from the `opkeydata` ISO read-only in `/run/confai` and records the staged trust anchor as the second, then opens its verity root. It then mounts the declared state overlays on an encrypted `confai-scratch` disk or a 2G tmpfs, and, when the initramfs carries a GPU overlay, mounts read-only copies of its modules and firmware onto the root's module and firmware mountpoints. |
| `initrd/` | Builds the minimal early-boot environment. `mkosi.extra/init` opens the verity root, mounts declared state overlays, and detects and encrypts an optional scratch disk. |
| `kernel-builder/` | A tools-tree image in which the guest kernel is compiled, isolating the toolchain from the host for reproducibility |

Reproducibility work (`SOURCE_DATE_EPOCH`, mtime normalization, etc.) is
documented in [REPRODUCIBILITY.md](REPRODUCIBILITY.md).

### Everything else

- `bin/` — `setup` (host deps), `confos` (cargo-build-and-run wrapper),
  `test` (cargo-nextest), `lint` (rustfmt + clippy). CI runs both, plus a
  `cargo deny check` gate (licenses/advisories) and a release build that
  `test`/`lint` don't cover locally.
- `tests/` — integration tests: CLI surface (`cli.rs`), manifest round-trips
  (`manifest.rs`), kernel config resolution (`kernel.rs`), QEMU argument
  construction and scratch behavior (`qemu.rs`, `qemu_scratch.rs`), tool
  discovery (`tools.rs`), plus `e2e.sh` for full build-and-boot runs that
  need a capable host.
- `.github/workflows/` — `test.yml` (bin/test on Linux x86/arm + macOS;
  bin/lint, cargo-deny, and a build job on Linux); `base.yml` (builds the
  base image on every push to `main` and publishes it to GHCR via oras as
  `ghcr.io/confidential-dot-ai/confidential-os-builder:base`, plus a pinned `base-<short SHA>`
  tag).
- `output/OVMF.fd` — the one committed binary: confos's IGVM-aware OVMF built
  from the [edk2 fork](https://github.com/confidential-dot-ai/edk2). It's
  checked in (despite `output/` being gitignored) so builds work without
  compiling edk2; `crates/igvm-tools/README.md` documents rebuilding it.

## Design principles

Worth internalizing before changing the build pipeline:

1. **Everything that executes in the guest is measured.** Any new way of
   getting content into an image must land in the verity root, the UKI, or
   the IGVM — never in an unmeasured side channel.
2. **Builds are reproducible.** New pipeline steps must be deterministic
   (no timestamps, no randomness, stable file ordering); `build.timestamp`
   in the manifest is the only sanctioned nondeterminism.
3. **Measurement simulations must match the VM memory byte-for-byte.** Changes to
   IGVM layout or UKI assembly usually require matching changes in
   `igvm-tools`/`tdx-measure`, and vice versa. Validate against hardware
   when possible.
4. **The manifest is versioned and strict.** Schema changes bump
   `MANIFEST_VERSION`; readers reject other versions rather than migrate
   (measurements must be recomputed, never translated).
5. **CLI flags and README stay in sync** — enforced by convention (see
   [CONTRIBUTING.md](../CONTRIBUTING.md)).
