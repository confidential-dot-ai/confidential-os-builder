# General-purpose profile

This profile is an opt-in **single-tenant, guest-administered** environment
for CPU applications and Docker containers. It is not the minimal hardened
base image or a sandbox for mutually untrusted customers inside one VM.
The `general-purpose` recipe composes this profile with `ssh` and `attest`.
The [GPU profile](../general-purpose-gpu/README.md) inherits this container
policy and documents its additional driver and attestation interfaces.

See [image operations](../../../../docs/GENERAL-PURPOSE.md) for builds,
launch requirements and acceptance checks, and
[baseline kernel security](../../../../docs/KERNEL-SECURITY.md) for the policy
these changes extend.

## What changes in the kernel

The table compares requested fragment settings to the committed base kernel
snapshot. A Kconfig request is not proof of its final value: dependency closure
must be reviewed in each resolved `config-x86_64-*.snapshot` before release.
CI checks both required interfaces and the exclusions below after resolution.

| Change | Purpose | Security consequence / mitigation |
|---|---|---|
| `BPF_SYSCALL=n -> y`, `BPF_JIT=n -> y`, `CGROUP_BPF=y` | runc's cgroup-v2 device controller loads/queries/attaches BPF programs. | Adds BPF verifier, program-loading and JIT attack surface. Privileged runtime compromise can reach it. `BPF_UNPRIV_DEFAULT_OFF=y` starts unprivileged access off; `kernel.unprivileged_bpf_disabled=1` latches it off until reboot. `BPF_JIT_ALWAYS_ON=y` removes the interpreter path; `net.core.bpf_jit_harden=2` hardens JIT use for privileged callers too. Neither eliminates verifier/JIT bugs. |
| `USER_NS=n -> y` | OCI user-namespace compatibility, including userns-remapped containers. Not required by every rootful Docker invocation. | Enables namespace-related kernel paths reachable by applications subject to runtime/LSM policy. This profile does not promise supported rootless Docker or impose a guest-wide namespace creation ban. |
| `CFS_BANDWIDTH=n -> y` | Enforce Docker `--cpus` quotas through cgroup-v2 `cpu.max`. | Also selects `GROUP_SCHED_BANDWIDTH=y`, adding scheduler bandwidth-accounting and throttling paths. Prevents a configured container from monopolizing CPU time; it does not impose a default quota or protect against scheduler vulnerabilities. |
| `MEMCG=n -> y` | Enforce container memory and swap limits; Docker otherwise warns and silently discards them. | Adds kernel memory-accounting, reclaim and cgroup OOM paths, with accounting overhead and additional kernel attack surface. Resolves `SLAB_OBJ_EXT=y` and `CGROUP_WRITEBACK=y`; legacy `MEMCG_V1` stays off. Improves resource isolation between containers but is not a confidentiality boundary. Limits must still be configured per container; the readiness check rejects missing memory, swap, CPU-quota or PID-limit capabilities. |
| `VETH=n -> y`, `BRIDGE=n -> y` | Docker bridge networking. | Adds virtual link and bridge processing/control paths. Administrators can create additional networks. VM separation, not a Docker bridge, is the customer trust boundary. |
| `NETFILTER_ADVANCED=n -> y`, `NF_TABLES=n -> y`; `NF_TABLES_INET`, `NF_TABLES_BRIDGE`, `NFT_CT`, `NFT_NAT`, `NFT_MASQ`, `NFT_REDIR`, `NFT_COMPAT`, `NETFILTER_XT_NAT`, `BRIDGE_NETFILTER`, `NF_CONNTRACK_BRIDGE`, `NETFILTER_XT_TARGET_REDIRECT`, `NETFILTER_XT_MATCH_COMMENT`, `NETFILTER_XT_MATCH_MULTIPORT`, `NETFILTER_XT_MATCH_IPRANGE` enabled | nft-backed iptables rules, NAT, published ports and bridge filtering. | More packet parsers and privileged rule-management paths. These are not an ingress or egress policy. Keep Docker's daemon socket private; protect exposed application services. `NETFILTER_XTABLES_LEGACY` remains disabled. |
| `IO_URING=n -> y` | Async-I/O application compatibility, **not needed merely to start Docker**. | Removes the base's compile-time exclusion of an unprivileged syscall family. Docker's default seccomp policy remains applicable but is not a guest-wide fence, and guest root can opt out. Kernel lockdown does not remove this attack surface. This is an explicit compatibility tradeoff requiring approval. |
| `NFT_FIB_INET`, `NFT_FIB_IPV4`, `NFT_FIB_IPV6` enabled (selecting `NFT_FIB`) | nftables rules that match on the route lookup, such as a reverse-path check in a container network policy. | One more nftables expression on the rule-evaluation path, reached through rule management, which needs `CAP_NET_ADMIN`; user namespaces (`USER_NS=y`) grant that inside a new network namespace. Not an ingress or egress policy by itself. |
| `DUMMY=n -> y` | Dummy network links, which workloads and their tests create on demand (`ip link add type dummy`) to stand in for an interface. The base image's `dummy.numdummies=0` still keeps a `dummy0` link from appearing at boot. | Adds a virtual link driver, reachable with `CAP_NET_ADMIN` as above. A dummy link carries no traffic off the guest. |
| `FS_VERITY=n -> y`; `FS_VERITY_BUILTIN_SIGNATURES` stays off | Per-file integrity on ext4 filesystems made with the `verity` feature: a file is sealed once, its digest can be measured (`FS_IOC_MEASURE_VERITY`), and the kernel checks every read against it. | Adds the fs-verity ioctls and Merkle-tree verification on reads, reachable on filesystems that have the feature; sealing needs write access to the file. Unsigned fs-verity only: with no built-in signature support, a file that must carry a kernel-verified fs-verity signature cannot be sealed. |
| `NFT_SOCKET=n -> y` (selecting `NF_SOCKET_IPV4`, `NF_SOCKET_IPV6`) | nftables rules that match on the local socket a packet belongs to, such as whether it is transparent. | One more nftables expression on the rule-evaluation path, reachable with `CAP_NET_ADMIN` as above. |
| `NET_SCH_INGRESS`, `NET_SCH_PRIO`, `NET_CLS_MATCHALL`, `NET_ACT_GACT` `n -> y` | tc on a link: the `clsact` and `prio` qdiscs, the `matchall` classifier and the generic pass/drop action. | A tc filter acts on packets before or after the nftables hooks, so a workload with `CAP_NET_ADMIN` in a network namespace can steer or drop its own traffic outside its nftables rules. It reaches no other namespace's links. |
| `IP_NF_TARGET_REJECT`, `IP6_NF_TARGET_REJECT`, `NFT_REJECT` `n -> y` (the last resolving `NFT_REJECT_INET`, `NFT_REJECT_IPV4`, `NFT_REJECT_IPV6`; `NFT_BRIDGE_REJECT` stays off) | Rules that refuse a connection with a TCP reset or an ICMP error instead of dropping it: the xtables `REJECT` target, which `iptables-nft` loads through `NFT_COMPAT`, and the nftables `reject` expression in the `ip`, `ip6` and `inet` families. kube-proxy writes such a rule for every Service that has no endpoints, and without the target its whole ruleset fails to load, so no Service address works in a Kubernetes node run as a container. | The reject code itself (`NF_REJECT_IPV4`, `NF_REJECT_IPV6`) was already built in; this adds the two ways for a rule to reach it, with `CAP_NET_ADMIN` as above. A reject rule makes the guest send a reset or an ICMP error in answer to a matching packet, only in the namespace whose ruleset holds it. |
| `NETFILTER_XT_MATCH_STATISTIC=n -> y` | The xtables `statistic` match, which lets a rule apply to a random share or to every nth packet. kube-proxy picks an endpoint with it for every Service that has two or more, and its ruleset fails to load without it. | One more match on the rule-evaluation path, reachable with `CAP_NET_ADMIN` as above. |

The shared fragment also restates `NETFILTER`, `NETFILTER_XTABLES`,
`NF_CONNTRACK`, `NF_NAT` and `IP_NF_IPTABLES`, already enabled in the base
snapshot. They are not additional off-to-on relaxations. Kconfig can select
further dependencies; the resolved snapshots, not just this table, are the
release-review record. The resolved configuration is recorded in the
[CPU snapshot](../../../../kernel/config-x86_64-general-purpose.snapshot).
The CPU kernel keeps modules and vsock disabled; `attest` uses ConfigFS TSM.
Their shared dependency closure also enables `BPF_EVENTS`, `NETFILTER_BPF_LINK`,
`IO_WQ`, `IO_URING_ZCRX`, `NET_DEVMEM`, `NET_CRC32C`, `NET_SOCK_MSG`,
`PAGE_POOL`, `STP`, `LLC` and bridge IGMP snooping, plus IPv4/IPv6 nftables
and SCTP/UDPLite conntrack parsing. These are additional kernel paths, not
independent security protections. In particular, io_uring's zero-copy receive
support and BPF tracing/network hooks must be included in the compatibility
tradeoff review; enabling the parent options is not limited to runc's device
controller or ordinary async file I/O. New symbols left disabled by Kconfig
are also visible in the snapshot diffs. These resolved configurations still
require approval before release.

## Interfaces deliberately excluded

Ordinary Docker applications do not require every kernel compatibility
interface. This profile explicitly retains the following restrictions:

| Retained protection | Compatibility excluded |
|---|---|
| `MSEAL_SYSTEM_MAPPINGS=y` | CRIU/system-mapping relocation; gVisor/rr and other runtimes that require it need a separately reviewed policy. Sealing blocks changes to kernel-provided userspace mappings such as vDSO/vvar. |
| `CHECKPOINT_RESTORE=n`, `KCMP=n` | CRIU checkpoint/restore and the kcmp resource-sharing oracle. Ordinary container start/stop and disk reattachment do not require CRIU. |
| `USERFAULTFD=n` | Application-managed page-fault handling and its extra kernel surface. |
| `FUSE_FS=n`, `TUN=n` | FUSE filesystems and in-guest TUN/TAP VPNs. Docker's overlayfs/veth bridge does not need either. `VIRTIO_FS` and 9P remain off. |

Each exact image still needs runtime validation. Successful operation of a
different image is not acceptance of these bytes.

## What changes in userspace

| Change | Ramification |
|---|---|
| Writable overlays for `/boot`, `/etc`, `/opt`, `/usr` | apt/pip and guest-root administration work. The measured, verity-protected lower filesystem stays intact, but runtime code/configuration can shadow it. Launch attestation does **not** assert current applications, service units, SSH policy or package versions. `/boot` changes alone do not replace the launch stack's measured boot artifacts; administrators must reprovision to update the kernel/image. |
| Rootful Docker/containerd/runc installed and enabled | Docker socket access is guest-root-equivalent. Do not give untrusted users that access or expose an unauthenticated TCP daemon. Containers share the guest kernel and are not separate confidential domains. Default OCI seccomp/capability restrictions are not disabled by this profile. No claim is made of an additional AppArmor/SELinux container policy. |
| Package metadata, Git, Python and compilers retained | More binaries and dependencies to patch, plus intentional arbitrary runtime software installation. Builds/downloads must be trusted by the guest administrator; their bytes are not covered by the boot image's manifest. |
| Docker bridge, NAT and published ports; networkd leaves Docker links unmanaged | No egress allowlist or inbound application firewall is added. No existing base allowlist is removed. Host/KubeVirt routing still controls reachability. TLS, API authentication and exposure policy remain operator/application responsibilities. |
| `user-data` disk, encrypted with a tenant key (serial `user-data`, virtio-scsi or virtio-blk) or plaintext (ext4 with label `user-data`); Docker/containerd roots moved there | Data persists only if the disk is retained. The guest follows what the disk holds, so the host chooses the kind. For an encrypted disk, after each boot the tenant verifies the quote and SSH host keys, then supplies the key over SSH (`confos-user-data unlock`); until then the disk stays closed and containerd and Docker stay down. LUKS2 aes-xts-plain64 hides the contents from the host but adds **no integrity protection**: the host can corrupt or roll back sectors undetected. A plaintext disk is mounted at boot with **no encryption or integrity protection**: the host can read and change it, Docker's state included, and so controls what Docker runs from it. A tenant who relies on the encrypted disk treats `plaintext` from `confos-user-data status` as a refusal, or binds a `# confos-user-data-key/v1` line, with which the guest never mounts a plaintext disk. See [Persistent user-data](../../../../docs/GENERAL-PURPOSE.md#persistent-user-data). |
| Optional unattended user-data unlock (`general-purpose-user-data-key`) | A `# confos-user-data-key/v1` line in the bound `pubkey` bundle makes the guest send a quote to the tenant's key-release service at boot and pipe the released key into `confos-user-data`. The guest trusts the system CA store for the service, or only the certificate in the line's optional `ca`, so a private CA needs no custom image. The key arrives wrapped to a per-attempt key held in guest RAM and must be signed by a release key the line names. With the service down or refusing, the boot is unchanged and manual unlock still works. With the line, a plaintext user-data disk is never mounted. Without the line nothing changes. See [User-data key release](../../../../docs/USER-DATA-KEY-RELEASE.md). |
| Optional launch-bound OCI workload (`general-purpose-oci-workload`) | A `# confos-oci-workload/v1` line in the bound `pubkey` bundle makes the guest pull that image by digest and run it on the host network, with Docker's data root and containerd's root moved for that boot to encrypted scratch, or to RAM without a scratch disk, so it runs with user-data locked or absent. A plaintext user-data disk is still mounted, but the runtime does not use it. `"docker": true` in the line also gives the container the Docker socket, which is guest-root-equivalent as the row above says. Without the line nothing changes. The line is bound with the bundle; env values are host-visible. See [OCI workloads](../../../../docs/GENERAL-PURPOSE.md#oci-workloads). |
| `attestation-api` on loopback (`127.0.0.1:8401`); `general-purpose-attest` on the attest port (8400) | A caller outside the guest gets a quote over its own nonce and the guest's SSH host keys, never over bytes it chose, so a quote over a host key can only come from the guest that holds it. Software inside the guest uses `attestation-api` on loopback as before. The endpoint is part of the measured image at launch; guest root can change or stop it afterwards, like any other service. |
| Operator-key SSH plus root public-key login, ephemeral host keys | Administrators can change SSH configuration after boot. Password and keyboard-interactive authentication start disabled; no serial autologin is added. Verify host keys after replacement. Attested operator-key binding identifies the launch bundle, not the current mutable SSH daemon policy. |

All ephemeral overlays share a 2 GiB tmpfs unless an encrypted ephemeral
scratch disk is supplied. Runtime installs do not survive a reboot. The
user-data disk is the one persistent store; attaching and retaining it is the
launch stack's job, keying an encrypted one is the tenant's.

## Protections not removed

CPU TEE isolation, measured boot, dm-verity for the lower root, mandatory
trusted AML and alternate-AML-loader exclusions remain. So do confidentiality
lockdown, stack protectors, hardened usercopy, allocator randomization/zeroing,
RANDSTRUCT, FORTIFY, UBSAN/KFENCE, kernel/stack ASLR, seccomp, Yama/Landlock,
IOMMU policy, panic-on-oops and the existing KSPP sysctls. Raw memory/port/MSR
access, kexec, hibernation, host-shared filesystems and serial-root autologin
are not enabled. Exact resolved enforcement must still pass the builder's
invariant checks; these are not claims that guest-root mutable policies cannot
be changed after boot.

## Approval and release gates

Commit-tagged candidates may be published after CI checks and reproducibility
comparison so the exact artifacts can be retrieved for hardware validation.
Candidate publication is not approval for stable release or customer handoff;
those require the runtime and review gates below.

1. Review resolved CPU/GPU configs and their dependency deltas against the
   base snapshot. Approve BPF, user namespaces, networking (including the
   nftables `fib`, socket and reject expressions, the xtables `REJECT` target
   and `statistic` match,
   dummy links and tc qdiscs,
   classifiers and actions), io_uring and unsigned fs-verity (its limit is in
   the `FS_VERITY` row above) explicitly.
2. Locally boot each exact candidate; validate SSH, CPU attestation against
   its manifest, user-data init and unlock, a plaintext user-data disk, apt/Git/PyPI, Docker bridge DNS/HTTPS and port
   publishing. Enable and measure fs-verity on a file of an ext4 filesystem
   made with `-O verity` (the image has no `fsverity` tool), see the counters of
   an nftables `fib` rule and a `socket` rule in hooked chains count packets,
   add a dummy link, see a connection to a port that an `iptables -j REJECT
   --reject-with tcp-reset` rule and an nftables `reject with tcp reset` rule
   each cover refused at once, add an `iptables -m statistic --mode random` rule,
   and see the counter of a `matchall` filter's `gact`
   action count test traffic on a `clsact` qdisc and on a `prio` qdisc. Do not approve a
   release based on static tests alone.
3. GPU candidate: validate signed-driver load/latch, CC ON/Ready, encrypted
   multi-GPU mode, GPU attestation, CDI containers and NCCL at each supported
   allocation size. Validate the serving workload separately.
4. Recreate a test VM with its retained test disk, unlock it and repeat
   acceptance; a wrong key must fail and leave the disk locked. Do not reuse
   or modify a customer disk. Record the exact image/manifest digests.
5. Release only accepted CPU/GPU artifacts, identified by immutable digest,
   and complete acceptance before stable promotion or customer handoff. If
   release bytes differ from the tested candidate, validate those exact bytes.
   Reproducibility comparison is additional supply-chain evidence, not hardware
   acceptance.

References: [Linux BPF/JIT](https://docs.kernel.org/networking/filter.html),
[BPF sysctl semantics](https://docs.kernel.org/admin-guide/sysctl/kernel.html),
[system-mapping sealing](https://docs.kernel.org/userspace-api/mseal.html),
[Docker security](https://docs.docker.com/engine/security/),
[Docker seccomp](https://docs.docker.com/engine/security/seccomp/),
[confos threat model](../../../../docs/THREAT_MODEL.md).
