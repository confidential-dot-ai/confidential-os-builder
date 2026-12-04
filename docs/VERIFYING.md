# Verifying a Confidential OS Builder Build

This guide is for the **relying party**: someone who wants to confirm that a
VM they are talking to (or an image they were handed) is exactly what a
trusted `confos build` produced. It covers three independent layers of
verification, from cheapest to most thorough:

1. [Artifact verification](#1-artifact-verification-offline) — offline hash
   checks against `manifest.json`.
2. [Launch attestation](#2-launch-attestation-runtime) — comparing a
   hardware-signed attestation report from a *running* guest against the
   manifest's reference measurements.
3. [Build reproduction](#3-build-reproduction-audit) — rebuilding the image
   from source to confirm the publisher's toolchain is honest.

## What you need, and what you must already trust

Every check below compares something against `manifest.json`. The manifest is
**reference data, not proof** — you must obtain it through a channel you trust
(the publisher's repository, a registry you trust, or your own build). If an
attacker can substitute the manifest, they can substitute the expected values
too. Confidential OS Builder does not currently sign published manifests; if
you republish builds, sign the manifest with your own infrastructure (e.g.
cosign) so downstream verifiers get a stronger anchor.

See [MANIFEST.md](MANIFEST.md) for the full schema. The fields for verification are:

| Field | What it pins |
|---|---|
| `outputs.uki.sha256`, `outputs.disk_image.sha256` | The exact boot artifact bytes |
| `snp_variants[].measurement.snp_launch_digest` | SEV-SNP launch digest, one per vCPU count |
| `snp_variants[].igvm.sha256` | The IGVM file that produces that digest |
| `tdx.mrtd`, `tdx.rtmr1`, `tdx.rtmr2` | TDX reference registers |
| `tdx.firmware.sha256` | File hash of the TDVF/OVMF binary that `mrtd` was computed from (the two values are different: `mrtd` measures the firmware's measured regions, not the whole file) |

## 1. Artifact verification (offline)

Confirms that files you received match the manifest. No hardware needed.

```bash
cd output/myimage   # or wherever `confos pull` placed the artifacts

# Compare each artifact hash against the manifest
jq -r '.outputs.uki.sha256 + "  uki.efi",
       .outputs.disk_image.sha256 + "  disk.raw"' manifest.json | sha256sum -c
```

You can also recompute the measurements from the artifacts, without trusting
the manifest's precomputed values:

```bash
# SNP: recompute the launch digest from the IGVM file itself
igvm-tools measure guest-smp4.igvm
# → must equal .snp_variants[] entry with smp == 4 → .measurement.snp_launch_digest

# TDX: recompute MRTD/RTMR values from firmware + UKI + disk
tdx-measure measure --firmware OVMF.tdx.fd --uki uki.efi --disk disk.raw
```

Both tools live in this repository (`crates/igvm-tools`,
`crates/tdx-measure`) and can be installed with
`cargo install --path crates/<name>`, so a verifier needs only the Rust
toolchain — not a full confos build host.

## 2. Launch attestation (runtime)

This is the real guarantee: the CPU signs a report of what was actually
loaded and measured at launch. A verifier compares the signed measurement
against the manifest and validates the signature chain up to the CPU vendor.

### AMD SEV-SNP

**Inside the guest**, fetch an attestation report. Confidential OS Builder's
kernel builds the guest driver in (`CONFIG_SEV_GUEST=y`), so `/dev/sev-guest`
is always available. Using [`snpguest`](https://github.com/virtee/snpguest):

The anti-replay property depends on the **verifier** choosing the nonce:
generate 64 random bytes on the verifier, send them to the guest, and later
check they round-tripped through the signed report. A nonce the guest picks
for itself proves nothing about freshness to you.

```bash
# On the verifier: generate the nonce and get it to the guest
head -c 64 /dev/urandom > request.bin
scp request.bin guest:   # or however you talk to your workload

# In the guest: request a report over the verifier's nonce
snpguest report report.bin request.bin
```

**On the verifier side**, validate and compare:

```bash
# 1. Fetch the AMD certificate chain (ARK → ASK → VCEK) for the chip
snpguest fetch ca pem ./certs --report report.bin   # or: snpguest fetch ca pem ./certs milan
snpguest fetch vcek pem ./certs report.bin

# 2. Verify the chain and the report signature
snpguest verify certs ./certs
snpguest verify attestation ./certs report.bin

# 3. Check the nonce round-tripped. The kernel commits its measurement
#    registers into REPORT_DATA (see below); only with
#    snp_measurement_registers=off in the measured cmdline is
#    REPORT_DATA == your request.bin
# 4. Compare the measurement against the manifest
snpguest display report report.bin | grep -A2 "Measurement"
jq -r '.snp_variants[] | select(.smp == 4) | .measurement.snp_launch_digest' manifest.json
```

The two 48-byte SHA-384 values must be identical. **Match the `smp` variant
to the guest's actual vCPU count** — SMP count is part of the SNP launch
measurement, so a 4-vCPU guest only ever matches the `smp: 4` entry.

Also inspect the report's **policy** field (debug bit must be off for
production) and **platform info** (verify TSME/SMT state matches your
requirements). A correct measurement with `DEBUG=1` in the policy is not a
trustworthy guest.

#### SEV-SNP measurement registers

The guest kernel keeps sixteen SHA-384 measurement registers and a log of
every extend, exposed at `/sys/class/misc/sev-guest/measurements/mrN:sha384`
and `event_log` (49-byte entries: `u8 index ‖ 48-byte digest`). Every report
it requests carries, in place of the caller's 64 bytes,
`H ‖ SHA-384("snp-kmr-v1" ‖ H ‖ R[0] ‖ … ‖ R[15] ‖ caller_data)`, where `H` is
the little-endian `u32` event count padded to 16 bytes. A verifier replays the
first `H` entries of the log from zero registers, recomputes the hash with its
own nonce, and compares. Registers start at zero and extend as
`R[i] = SHA-384(R[i] ‖ d)`.

An image whose verifiers do not check the commitment yet sets
`KernelCommandLine=snp_measurement_registers=off` in its profile (mkosi
appends it to the base command line). Reports then carry the caller's bytes
unchanged and the sysfs files are absent. The switch is part of the measured
UKI `.cmdline`, so read it from the UKI you approved, not from the report:
the two `REPORT_DATA` forms are indistinguishable on their own.

### Intel TDX

**Inside the guest**, obtain a TD quote. Confidential OS Builder's kernel
enables `CONFIG_TDX_GUEST_DRIVER`, exposing `/dev/tdx_guest`; on 6.7+ kernels
the generic `configfs-tsm` report interface also works. Any quote-generation
client works (e.g. Intel's `trustauthority-cli`, `go-tdx-guest`, or a
`configfs-tsm` reader), as long as it passes a fresh verifier nonce as
`REPORTDATA`.

**On the verifier side:**

1. Verify the quote's signature chain with Intel DCAP's Quote Verification
   Library, Intel Trust Authority, or an equivalent QVL service. This proves
   the quote came from a genuine TDX module on genuine hardware.
2. Compare the quote's measurement registers against the manifest:
   - `MRTD` must equal `tdx.mrtd` — the measurement of the TDVF firmware's
     measured regions (`OVMF.tdx.fd`; the *file's* SHA-256 is recorded
     separately in `tdx.firmware.sha256`).
   - `RTMR[1]` must equal `tdx.rtmr1` — UKI PE image identity + GPT + boot
     service constants.
   - `RTMR[2]` must equal `tdx.rtmr2` — the UKI section measurement chain
     (kernel, cmdline, initrd, os-release).
3. Check the debug attributes in the quote body are cleared.

**RTMR[0] is deliberately not pinned.** It mixes VMM-supplied data (TD-HOB
and ACPI tables) that varies with memory size and vCPU topology; pinning it
would force one manifest entry per (smp × memory) combination. The measured
kernel contains a trusted DSDT and a mandatory policy that admits only that
built-in table before AML namespace parsing. It rejects secondary host
tables and dynamic AML additions, and stops boot before userspace if the
trusted primary table did not load. Verifying the approved kernel through
RTMR[2] binds that table and policy; SNP binds them through its launch digest.
Non-AML topology data still reaches guest parsers, so this does not remove
all host-controlled firmware input or establish arbitrary topology support.
See the "Trusted DSDT" section of the [README](../README.md).

You can additionally cross-check from inside a booted TDX guest:

```bash
# Replay the CC event log against a TDREPORT and check UKI digests
tdx-measure verify --ccel /sys/firmware/acpi/tables/data/CCEL \
                   --tdreport tdreport.bin --uki uki.efi

# Diagnostic: confirm the built-in DSDT was loaded
dmesg | grep -F "ACPI: Trusted AML: built-in DSDT loaded"
```

The success log is a local diagnostic, not evidence a remote verifier
should accept in place of a hardware quote. The old `Table Upgrade:
override` message establishes neither secondary-table exclusion nor the
new policy. Rejected inputs log `Trusted AML:` messages; a missing or
invalid trusted primary table is fatal before userspace.

### Deploying the trusted-AML policy

Update each consumer's builder pin, regenerate its kernel configuration,
and rebuild its kernel and image. Check `inputs.kernel.trusted_dsdt_sha256`
and `trusted_aml_patch_sha256` match the sources you reviewed; confos
refuses a manifest that lacks them, so an image from a pre-gate builder
cannot pass as gated. These fields describe the build and must come from
the same trusted provenance channel as the artifact measurements. The ASL source
hash is not the hash of the compiled table in guest sysfs.

Before approving the new reference values, validate the actual patched
kernel against changed host DSDT identifiers/revisions, secondary and
dynamic AML, and missing/disabled ACPI. Use inert marker fixtures: rejected
AML must not enter the namespace or execute, and failure to establish the
trusted primary table must not reach userspace. Then validate supported
CPU/memory/PCI layouts, RKE2 and GPU operation, and SNP/TDX attestation on
hardware. Source tests or non-TEE QEMU runs do not establish those hardware
properties. Only retire older measurements once the rebuilt deployment
passes its acceptance checks.

The [ACPI test harness](../tests/acpi/run.py) builds test kernels and
exercises table selection under QEMU TCG without `/dev/kvm`. Its wrapper
runs `confos kernel-source --acpi-harness`: the builder prepares the source
(the pinned, checksum-verified tarball, the enforcement patch and the
compiled trusted DSDT header, exactly as `confos kernel` stages them) and
boots the harness inside a tools tree built beside the production one with
QEMU and Python added, so the tested kernels come from the production
source and toolchain while the measured tree stays free of test packages.
It needs the same host setup as a kernel build (mkosi, `systemd-nspawn`,
sudo). Enforcing boots must log no `ACPI Error`: host definition blocks
are dropped while the root table is parsed, in either order relative to
the FADT, rather than failing at namespace load.

```bash
tests/acpi/run.sh --jobs 8
```

Results land in `output/acpi/results`: per-case serial logs,
`results.json` and kernel hashes. The harness tests the actual patched kernel, but uses a reduced
test configuration and marker tables; passing it does not certify a
consumer's production image or TEE isolation. Dynamic API tests add a
diagnostic kernel probe. Its direct-method injection fixture contains a
single `Method` (`tests/acpi/fixtures/method.asl`), as required by
`acpi_install_method()`. With enforcement disabled, the positive control
must install and execute `\TSTI`, returning the marker `0xcfa132`. With
enforcement enabled, the same installation must return `AE_ACCESS`,
evaluation must return `AE_NOT_FOUND`, and no method-value marker may
appear. These assertions check that the method is absent from the namespace
and that the fixture can execute when enforcement permits it.
The test configuration enables `KEXEC` to supply
a replacement ACPI root through `acpi_rsdp=`; production keeps it disabled.
The `Test kernel AML enforcement` CI job runs this harness on
checksum-verified source and uploads its logs,
resolved test configurations and result files.

### Operator-key binding

A launcher can attach an `opkeydata` disk whose `pubkey` file the guest
trusts, for example for SSH logins. The host delivers that disk, and neither
the manifest nor the launch measurement covers it. The guest's initrd ties
the file it staged to a separate field of the same signed evidence, and it
powers the guest off when it cannot:

| Platform | Field | Guest staged a `pubkey` file | Guest staged no file |
|---|---|---|---|
| SEV-SNP | `HOST_DATA` | `SHA-256(pubkey)` | 32 zero bytes |
| TDX | `RTMR[3]` after the initrd | `SHA-384(48 zero bytes ‖ SHA-384(pubkey))` | 48 zero bytes |

`RTMR[3]` starts at 48 zero bytes, and extending it with 48 bytes `d` sets it
to `SHA-384(RTMR[3] ‖ d)`. When the initrd stages a `pubkey` file it extends
the register once, with `d = SHA-384(pubkey)`, before anything else does;
without a file it does not extend it. To compute the expected value for a
`pubkey` file:

```sh
python3 -c 'import hashlib, sys
key = open(sys.argv[1], "rb").read()
print(hashlib.sha384(bytes(48) + hashlib.sha384(key).digest()).hexdigest())' pubkey
```

No image this repository builds extends `RTMR[3]` after the initrd, so the
table's value is the one a quote reports. The OCI workload line of a
`general-purpose` guest is part of the `pubkey` file and adds no extend of
its own. If you add software that extends `RTMR[3]` at runtime, the quote
reports the table's value with those extends applied in order.
`tdx-measure rtmr3` does not compute that: it starts from 48 zero bytes and
models only the workload-image extends of `rtmr3-hook`, without the
initrd's key extend.

On SEV-SNP the host sets `HOST_DATA` at launch (QEMU `host-data=`). The
launch digest and the manifest do not cover it.

This shows which file the guest uses. It does not show that the file is the
one its publisher meant: the host chooses the disk and, on SEV-SNP,
`HOST_DATA`. Compute the table's value for the `pubkey` file you expect, or
take the value for no file, and compare the field against it. Obtain that
expectation as you obtain the manifest, through a channel the host cannot
alter.

### SSH host keys of a general-purpose guest

A `general-purpose` guest makes its SSH host keys at every boot, in its
ephemeral `/etc` overlay, which is guest RAM or a scratch disk encrypted
under a key that never leaves guest RAM. No manifest can name them, so the
guest vouches for them itself. Its attest port
(8400) takes a nonce and nothing else:

```bash
nonce=$(head -c 32 /dev/urandom | base64)
curl -s "http://$GUEST:8400/attest" -H 'Content-Type: application/json' \
    -d "{\"nonce\": \"$nonce\"}" > answer.json
```

The answer lists the guest's host public keys and carries a quote from
`attestation-api`:

```json
{
  "version": "confos/ssh-host-keys/v1",
  "ssh_host_keys": ["ecdsa-sha2-nistp256 AAAA...", "ssh-ed25519 AAAA..."],
  "attestation": {"platform": "tdx", "evidence": {}}
}
```

`attestation` is attestation-api's answer as it gave it. On `attest`
images it also carries a `collateral` object when the guest could fetch one.

The quote's report data is

    SHA-384( LP("confos/ssh-host-keys/v1") || LP(nonce) || LP(key_1) || ... || LP(key_n) )

`LP(x)` is the length of `x` as a 32-bit big-endian integer followed by `x`.
The nonce is its 32 raw bytes. `key_i` is the base64 field of the i-th listed
key, decoded, which is that key's SSH wire encoding, and the keys are taken
in the order listed. The 48-byte digest is zero-extended to the platform's
report-data size.

A verifier:

1. recomputes that digest from its own nonce and the keys in the answer;
2. verifies the quote as described above (signature chain, measurements
   against the manifest, debug off) and checks that its report data is the
   digest;
3. only then writes the keys to a `known_hosts` file kept for that guest and
   connects with `StrictHostKeyChecking=yes`.

For a GPU image, send `"nvidia_gpu": true` as well. `attestation-api` derives
the GPU nonce from the report data it is given, so the GPU evidence is bound
to the same digest.

The endpoint refuses every other field, `report_data` included. Nobody
outside the guest chooses what one of its quotes covers, so a quote over a
host key can only have come from the guest that holds the key. In these
images `attestation-api` listens on `127.0.0.1:8401`, where software inside
the guest uses it as before.

This shows that the keys were those of a genuine guest, with the measured
image and launch, when the quote was made. It does not follow the guest
afterwards: guest root can replace the keys or the endpoint, as it can any
runtime state (see [the threat model](THREAT_MODEL.md)). Every boot makes new
keys, so verify again after a restart and after a replacement.

The quote names the image and the launch's key bundle, not one VM. Two guests
launched from the same image with the same `pubkey` file are alike to a
verifier.

## 3. Build reproduction (audit)

The strongest check: rebuild the image yourself and confirm the publisher
isn't shipping a tampered toolchain.

A caveat on scope first. What [REPRODUCIBILITY.md](REPRODUCIBILITY.md)
establishes today is that the **base image** (same roothash and UKI SHA-256)
is bit-identical across **consecutive builds with the same pinned
toolchain**. Reproduction across independent hosts is the goal and requires
matching the publisher's environment exactly — same confos commit, same
`bin/setup`-installed tool versions (mkosi in particular), same Ubuntu
package snapshot state. It has not been validated as broadly as the
consecutive-build case, so treat a mismatch as a signal to bisect, not as
proof of tampering.

```bash
git clone https://github.com/confidential-dot-ai/confidential-os-builder.git && cd confidential-os-builder
git checkout <the commit the publisher built from>
bin/setup
bin/confos build
diff <(jq -S 'del(.build.timestamp)' output/base/manifest.json) \
     <(jq -S 'del(.build.timestamp)' /path/to/published/manifest.json)
```

If everything matches (`outputs.*.sha256` and the measurement values), the
published artifacts are exactly what the source at that commit produces. If
something differs, compare the `inputs.*` hashes in the two manifests first
— they bisect the divergence to a specific input (kernel binary, config
fragments, initrd, firmware, base image) rather than leaving you staring at
two different launch digests.

## Verification checklist

For a production deployment, all of these should hold:

- [ ] `manifest.json` obtained via a trusted channel
- [ ] Attestation report signature chain validates to the CPU vendor root
- [ ] Fresh nonce round-tripped through the report/quote
- [ ] Measurement matches the manifest (correct `smp` variant on SNP)
- [ ] Debug policy bits are off
- [ ] The [operator-key binding](#operator-key-binding) is the one for the `pubkey` file you expect, or the one for no file
- [ ] Image was **not** built with `--profile dev` (its marker in the measured cmdline: `console=ttyS0`)
- [ ] The measured cmdline carries `snp_measurement_registers=off` only if your verifier expects a plain `REPORT_DATA`
- [ ] Approved artifacts include the mandatory trusted-AML kernel policy
- [ ] Consumer kernel/image rebuild and supported-topology acceptance are complete
- [ ] As a local diagnostic, `dmesg` shows `ACPI: Trusted AML: built-in DSDT loaded`
