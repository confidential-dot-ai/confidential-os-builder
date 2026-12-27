# GPU confidential-computing images — operational notes

Hard-won behaviours of the `gpu` / `attest-gpu` profiles running NVIDIA B200s
under Intel TDX. Read this before debugging a GPU CVM that "won't come up" or
attestation that "won't quote". Each item cites where it's enforced in code.

Companion: the trusted DSDT
(`kernel/trusted-dsdt.asl`), and (on the operator host)
`tdx-checkpoints/030`, `031`.

The GPU observations below predate the mandatory trusted-AML loader gate.
They describe the required PCI layout; they do not establish compatibility
of a newly rebuilt kernel. Repeat GPU enumeration, driver attachment and
attestation checks for each supported layout before approving its new
measurement values.

## 1. CC needs a fresh FLR before the FIRST driver attach — and only one attach per FLR

In confidential-compute mode the GPU refuses to establish an SPDM session
unless the PCI function was **freshly FLR-reset**, and it allows exactly **one**
attach per reset. Two consequences the image must honour:

- **FLR before the driver's first probe.** We do NOT auto-load `nvidia` via
  `modules-load.d`. That alone is not enough: udev coldplug resolves each PCI
  modalias and calls `modprobe -b`, which can probe every GPU before the reset
  unit reaches `multi-user.target`. `nvidia-flr-first.conf` therefore
  blacklists alias-based `nvidia` loads. `nvidia-gpu-flr.service` FLRs every
  GPU via `/sys/bus/pci/.../reset` (no driver bound → clean), *then* explicitly
  modprobes the driver by name; an explicit load is not blocked by the alias
  blacklist, so its first probe lands on freshly reset functions.
- **`nvidia-persistenced` is load-bearing, not an optimisation.** It performs
  and *holds* that one good attach for the life of the VM. If it exits, a
  transient client (`nvidia-smi`) tears the session down and the next attach
  fails — with no way to recover short of another FLR. It also needs
  `libnvidia-cfg.so` staged, or it dies at init (silently, pre-fix).
- **persistenced must start only after ALL GPUs are bound.** The per-GPU SPDM
  attach is slow and staggered; at 8 GPUs, persistenced starting the instant
  `modprobe` returns holds only the early GPUs, and the rest get torn down.
  `nvidia-gpu-flr` therefore blocks until `/proc/driver/nvidia/gpus/` lists all
  reset devices (a teardown-free check — do NOT poll with `nvidia-smi`, which
  opens each device) before it returns, so persistenced (ordered after it)
  enumerates and holds every one.
- **Gotcha — the boot activation window.** Running `nvidia-smi` *before*
  persistenced has finished holding all GPUs can tear down the not-yet-held
  sessions (seen at 8: `nvidia-smi -L` drops 8→2). Once persistenced is
  `active` and holding them, `nvidia-smi` is safe, and the attestation NVML
  collection never tears sessions down. Just don't poke GPUs during early boot.

Failure signature when this is wrong: `NVRM: osInitNvMapping: *** Cannot attach
gpu` → `RmInitAdapter failed! (0x22:0x56:894)`, `nvidia-smi: No devices were
found`. It is **silent at 1 GPU and racy at 8** (the old modules-load ordering
recovered 5/8 and left 3 stuck) — which is why it slipped past single-GPU
validation. Enforced in `etc/modprobe.d/nvidia-flr-first.conf` +
`usr/local/bin/nvidia-gpu-flr` + `nvidia-persistenced.service` +
`bin/confos-fetch-gpu` (stages libnvidia-cfg).

The host-side FLR that vfio does at VM-open does NOT satisfy this by the time
the guest driver attaches — the reset must happen *inside* the guest.

## 2. SPDM needs the kernel crypto API (LKCA)

The driver's SPDM stack links the Linux Kernel Crypto API (ECC/ECDH/ECDSA/KPP).
confos's minimal kernel lacked them, so the driver built libspdm against *stubs*
and CC init failed: `libspdm expects LKCA but found stubs!`. Fixed by
`CONFIG_CRYPTO_ECC/ECDH/ECDSA/KPP=y` in `kernel/gpu.config`. Only visible with a
real GPU (the GPU-less boot never reaches SPDM).

## 3. Multi-GPU BAR mapping — two knobs, only one is in the image

B200 resizable BAR2 is **256 GiB**; the 6.16 kernel keeps it at full size (stock
6.8 guests ran it at 8 GiB, which is why they "just worked" and never exercised
this). Mapping N of them needs:

- **Guest side (in the image): a high 64-bit MMIO `_CRS` window, 2..64 TiB**, in
  the trusted DSDT (`kernel/trusted-dsdt.asl`). OVMF places these BARs at ~56 TiB (default
  aperture) or ~2 TiB (raised aperture); the wide window covers both. Linux
  drops any host-bridge window that overlaps RAM *whole*, so the original low
  32 GiB..1 TiB window vanished on ≥32 GiB-RAM guests. Without this:
  `BAR0 is 0M @ 0x0 / can't claim; no compatible bridge window`.
- **Firmware side (launch config, NOT the image): the OVMF 64-bit aperture.**
  - **Raw QEMU:** the default aperture fits ~2-3 GPUs; for 4+ add
    `-fw_cfg name=opt/ovmf/X-PciMmio64Mb,string=2097152` (2 TiB). Too small →
    OVMF can't map the BARs *and the boot disk* → falls through to PXE. (8 TiB
    is too large — breaks iommufd bind; 46-bit hosts cap at 64 TiB anyway.)
  - **KubeVirt:** virt-launcher's aperture is large enough for **4× 256 GiB with
    no tuning**; the DSDT window alone suffices there. (8-GPU aperture: see the
    validation matrix.)

Also: guest RAM must avoid the low PCI window — `-m 32G` collides at exactly
`0x800000000`; use ≤16 G or ≥64 G (the working multi-GPU launches use 64-96 G).

## 4. Quote path — vsock (fast), not ConfigFS-TSM (slow)

confos's kernel dropped vsock for hardening; ConfigFS-TSM
(`/sys/kernel/config/tsm/report`) works but is ~1 s+/quote. Re-enabled
`CONFIG_VSOCKETS + CONFIG_VIRTIO_VSOCKETS` (`kernel/gpu.config`) and set
`tdx_quote_method = "vsock"`: the attestation service reaches the host QGS at
**CID 2 : 4050** in ~7 ms (CPU quote) / ~130-160 ms (with GPU evidence).

Wiring, per stack:
- **Raw QEMU:** `-device vhost-vsock-pci,guest-cid=N` + `tdx-guest`
  `quote-generation-socket vsock cid 2 port 4050`. The host QGS already listens
  on vsock 4050.
- **KubeVirt:** confai sets `Domain.Devices.AutoattachVSOCK` on TDX VMIs
  (`pkg/confai/build.go`), and the KubeVirt CR needs the **`VSOCK` feature
  gate** (`roles/kubevirt`, TDX clusters). Without both, `/attest` fails
  `vsock connect to CID 2:4050 failed: No such device`.

**Hardening:** vsock is a host↔guest channel, so it's fenced at the unit level.
`attestation-api.service` is the only unit whose `RestrictAddressFamilies=`
includes `AF_VSOCK`; the nvidia-* units are fenced to `AF_UNIX` and sshd (and
everything it spawns — SSH sessions inherit the seccomp filter) to
UNIX/INET/INET6/NETLINK. Precisely stated, units WITHOUT a fence (e.g.
cloud-init and whatever operator userdata runs) can still create vsock
sockets; the residual exposure is bounded by the dm-verity read-only measured
rootfs (no persistent implant), the fixed appliance service set, and the
absence of any vsock LISTENER (nothing to connect *in* to). The per-unit fences
are belt-and-suspenders, not an airtight sandbox — systemd has no clean global
knob to deny a whole address family image-wide.

## 5. Attestation shape

`POST /attest {platform:"tdx", nvidia_gpu:true, report_data:"<≥16-byte b64>"}`
→ TDX v4 quote (report_data == the caller nonce, verbatim) + one evidence entry
per GPU. `POST /verify` (+ `params.nvidia_gpu_user_nonce`) →
`signature_valid:true` via NVIDIA NRAS. The verifier's clock must be roughly
sane (NRAS JWTs have a tight `nbf`; the minimal guest has no NTP — collection is
clock-independent, verification is not).

## 6. GPU metrics on port 9400 (`general-purpose-gpu` only)

The `general-purpose-gpu` recipe, the plain GPU VM, runs NVIDIA's
`dcgm-exporter` 4.8.4 with an embedded DCGM 4.6.1 host engine as
`dcgm-exporter.service`. `mkosi.sync` fetches the exporter, the DCGM
libraries and their licenses from NVIDIA's image by blob digest into
`/usr/local/bin/dcgm-exporter` and `/opt/dcgm`, inside the measured root.
It serves Prometheus text on **TCP 9400, `GET /metrics`**: on loopback, or on
every address when the launch-bound `pubkey` file asks for it.

- **Series:** the fields in `/etc/dcgm-exporter/counters.csv`, which is
  confidential-inference's `images/sglang/dcgm-counters.csv`, so a GPU VM and
  an inference worker report the same `DCGM_FI_DEV_*` series. The profiling
  (`DCGM_FI_PROF_*`) fields and per-link NVLink errors are off: DCGM's
  profiling module does not load in CC mode, and the guest sees no NVLink
  fabric.
- **Boot order:** pulls in and waits for `nvidia-persistenced` and
  `nvidia-cc-ready`. A `BindsTo` dependency prevents exporter startup when
  persistence fails and stops the exporter if persistence disappears.
  Dependencies point toward GPU services only. Exporter failure does not stop
  the GPUs or SSH. After recovering persistence, restart the exporter.
  It runs as a `DynamicUser` with only the NVIDIA device nodes, no
  capabilities and no `AF_VSOCK`.
- **Exposure:** it binds loopback only, unless the `pubkey` file of the
  `opkeydata` disk carries the line `# confos-gpu-metrics/v1`, in which case it
  binds every address so that a collector outside the guest can scrape it
  (`/usr/lib/confai/dcgm-exporter-start`). The initrd binds that file's exact
  bytes into RTMR[3] or checks them against HOSTDATA, so a verifier that
  recomputes the launch binding knows whether the guest serves its GPU
  metrics beyond itself; without the line nothing outside the guest reaches
  them. There is no endpoint authentication: with the line, anything that
  reaches the guest's 9400, the host included, reads the series, and the
  launcher's network policy decides who that is. Confidential Cloud writes
  the line for an instance whose `gpuMetrics` is on. Workloads, including a
  `--network host` container, must not bind 9400.
- **Other GPU images** run nothing for metrics. A Kubernetes node image leaves
  GPU metrics to the cluster's own dcgm-exporter (for example
  confidential-inference's), as other managed Kubernetes services do.

## Validation matrix (real B200, this session)

| GPUs | Raw QEMU / iommufd | KubeVirt / confai |
|------|--------------------|-------------------|
| 1 | ✅ CC Ready, attest | ✅ CC Ready, attest |
| 2 | ✅ NVLE, attest ×2 | ✅ NVLE, attest ×2, vsock |
| 4 | ✅ NVLE, attest ×4 (needs fw_cfg aperture) | ✅ NVLE, attest ×4, vsock (no aperture tuning) |
| 8 | (not run) | ✅ NVLE, attest ×8, vsock (no aperture tuning) |

**8-GPU** was the acid test for item 1. The first attempt attached 5/8 (the
FLR-ordering race) and then dropped held sessions (persistenced starting before
all 8 bound). Both are fixed: FLR-before-modprobe + wait-for-all-bound. Result:
all 8 attach cleanly (0 `RmInitAdapter` failures), persistenced holds all 8, and
`POST /attest {nvidia_gpu:true}` returns 8 evidence entries in ~0.33s with no
teardown. Aperture is NOT the limiter at 8 — KubeVirt's virt-launcher maps 8×
256 GiB fine (the failures were CC/FLR, not `BAR0 is 0`).

## KubeVirt parity checklist (for `confai launch` on TDX+GPU)

- [x] Multi-GPU BAR window — in the image (DSDT), no per-launch tuning ≤4 GPU.
- [x] vsock — `autoattachVSOCK` (confai) + `VSOCK` gate (KubeVirt CR).
- [x] 8-GPU FLR ordering + session retention — fixed (FLR-before-modprobe + wait-for-all-bound); all 8 attest.
- [x] Publish `attestation-api-gpu` + pin its digest in `attest-gpu/mkosi.sync`
      (`confos-fetch-attest-gpu` stays as the optional local pre-stage path).
- [ ] Guest time source (NTP or host-time) so in-guest `/verify` isn't skewed.
