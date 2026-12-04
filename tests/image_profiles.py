#!/usr/bin/env python3
"""Offline profile regressions; hardware acceptance is a separate gate."""

import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
PROFILE = ROOT / "mkosi/base/mkosi.profiles/general-purpose-gpu"
EXTRA = PROFILE / "mkosi.extra"
COMMON = ROOT / "mkosi/base/mkosi.profiles/general-purpose"
COMMON_EXTRA = COMMON / "mkosi.extra"
READY = "CC State : ON\nMulti-GPU Mode : NVLE\nCC GPUs Ready State : Ready\n"


class WorkloadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.directory = Path(self.tmp.name)
        self.bin = self.directory / "bin"
        self.bin.mkdir()
        self.env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "FAKE_GPUS": "2",
            "FAKE_CC": READY,
            "FAKE_PCI": self.pci(2),
        }
        self.env.pop("CONFOS_EXPECTED_GPUS", None)
        self.shim("lspci", '''
[[ "$*" == '-Dn -d 10de:' ]] || {
    echo 'GPU detection requires numeric-only PCI output' >&2
    exit 1
}
printf '%s\\n' "$FAKE_PCI"
''')
        self.shim("nvidia-smi", '''
case "$*" in
  '--query-gpu=index --format=csv,noheader')
    for ((i=0; i<FAKE_GPUS; i++)); do echo "$i"; done ;;
  'conf-compute -q') printf '%s\\n' "$FAKE_CC" ;;
  *) echo 'GPU diagnostics' ;;
esac
''')

    @staticmethod
    def pci(count):
        return "\n".join(
            f"0000:{i+9:02x}:00.0 0302: 10de:{'2901' if i % 2 else '3182'}"
            for i in range(count)
        ) + "\n0000:01:00.0 0604: 10de:1234"

    def shim(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/bash\nset -eu\n" + body + "\n")
        path.chmod(0o755)

    def run_helper(self, name, *args):
        return subprocess.run(
            ["bash", str(EXTRA / "usr/local/bin" / name), *map(str, args)],
            env=self.env, text=True, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, timeout=30,
        )

    def test_detects_one_two_four_and_eight_blackwell_gpus(self):
        for count in (1, 2, 4, 8):
            with self.subTest(gpus=count):
                self.env.update(FAKE_GPUS=str(count), FAKE_PCI=self.pci(count))
                result = self.run_helper("general-purpose-gpu-check")
                self.assertEqual(result.returncode, 0, result.stdout)
                self.assertIn(f"{count}-GPU visibility", result.stdout)

    def test_uninitialized_or_missing_pci_gpus_fail(self):
        for visible, pci in ((1, self.pci(2)), (0, self.pci(2)), (2, "")):
            with self.subTest(visible=visible, pci=pci):
                self.env.update(FAKE_GPUS=str(visible), FAKE_PCI=pci)
                self.assertNotEqual(self.run_helper("general-purpose-gpu-check").returncode, 0)

    def test_override_is_validated_and_not_a_hardcoded_default(self):
        self.env["CONFOS_EXPECTED_GPUS"] = "2"
        self.env["FAKE_PCI"] = ""
        self.assertEqual(self.run_helper("general-purpose-gpu-check").returncode, 0)
        for invalid in ("0", "-1", "eight", "2;echo injected"):
            self.env["CONFOS_EXPECTED_GPUS"] = invalid
            self.assertNotEqual(self.run_helper("general-purpose-gpu-check").returncode, 0)

    def test_nonconfidential_devtools_and_unencrypted_fabric_fail(self):
        for cc in (
            READY.replace("ON", "OFF"),
            READY.replace("ON", "DEVTOOLS"),
            READY.replace("Ready", "Not Ready"),
            READY.replace("NVLE", "Protected PCIe"),
            READY + "DevTools Mode : ON\n",
            "",
        ):
            with self.subTest(cc=cc):
                self.env["FAKE_CC"] = cc
                self.assertNotEqual(self.run_helper("general-purpose-gpu-check").returncode, 0)

    @unittest.skipIf(os.geteuid() == 0, "NCCL helper intentionally drops root privileges")
    def test_nccl_uses_all_visible_gpus_and_supported_cc_paths(self):
        self.shim("general-purpose-gpu-check", "exit 0")
        self.shim("timeout", '''
printf '%s %s %s %s\\n' "$NCCL_NVLS_ENABLE" "$NCCL_CUMEM_HOST_ENABLE" "$NCCL_ENV_PLUGIN" "$*" >> "$TEST_COMMANDS"
''')
        for count in (2, 4, 8):
            with self.subTest(gpus=count):
                commands = self.directory / f"commands-{count}"
                output = self.directory / f"results-{count}"
                self.env.update(FAKE_GPUS=str(count), TEST_COMMANDS=str(commands))
                result = self.run_helper("run-nccl-smoke", output)
                self.assertEqual(result.returncode, 0, result.stdout)
                calls = commands.read_text().splitlines()
                self.assertEqual(len(calls), 7)
                self.assertTrue(all(call.startswith("0 0 none ") for call in calls))
                self.assertIn(f"-g {count}", calls[0])
                self.assertIn(f"mpirun -np {count}", calls[1])
                self.assertTrue((output / "all-reduce-mpi.txt").exists())

    @unittest.skipIf(os.geteuid() == 0, "NCCL helper intentionally drops root privileges")
    def test_nccl_failure_does_not_report_success(self):
        self.shim("general-purpose-gpu-check", "exit 0")
        self.shim("timeout", "exit 1")
        result = self.run_helper("run-nccl-smoke", self.directory / "failed-results")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("NCCL smoke matrix completed", result.stdout)

    def test_workload_kernel_keeps_gpu_requirements_without_changing_baseline(self):
        workload = (ROOT / "kernel/general-purpose-gpu.config").read_text().splitlines()
        for line in (ROOT / "kernel/gpu.config").read_text().splitlines():
            if line.startswith("CONFIG_") or (line.startswith("# CONFIG_") and line.endswith(" is not set")):
                self.assertIn(line, workload)
        for symbol in ("BPF_SYSCALL", "BPF_JIT_ALWAYS_ON", "BPF_UNPRIV_DEFAULT_OFF", "CGROUP_BPF", "USER_NS", "VETH", "BRIDGE", "NF_TABLES", "IO_URING"):
            self.assertIn(f"CONFIG_{symbol}=y", workload)
        shared = (ROOT / "kernel/general-purpose.config").read_text()
        self.assertTrue((ROOT / "kernel/general-purpose-gpu.config").read_text().endswith(shared))
        for symbol in ("CHECKPOINT_RESTORE", "KCMP", "USERFAULTFD", "FUSE_FS", "TUN"):
            self.assertIn(f"# CONFIG_{symbol} is not set", shared)
        self.assertIn("CONFIG_MSEAL_SYSTEM_MAPPINGS=y", shared)
        self.assertNotIn("CONFIG_MODULES=y", shared)
        self.assertNotIn("CONFIG_VSOCKETS=y", shared)
        baseline = (ROOT / "kernel/hardening.config").read_text()
        self.assertIn("# CONFIG_BPF_SYSCALL is not set", (ROOT / "kernel/config-x86_64.snapshot").read_text())
        self.assertIn("# CONFIG_IO_URING is not set", baseline)

    def test_mutability_persistence_and_container_networking_are_explicit(self):
        state = (COMMON_EXTRA / "usr/lib/confai/state.d/40-general-purpose-package-manager.conf").read_text()
        self.assertEqual([line for line in state.splitlines() if line and not line.startswith("#")], ["boot", "etc", "opt", "usr"])
        docker = json.loads((COMMON_EXTRA / "etc/docker/daemon.json").read_text())
        self.assertEqual(docker["data-root"], "/var/lib/container-store/docker")
        self.assertTrue(docker["features"]["cdi"])
        self.assertEqual(str(docker["mtu"]), docker["default-network-opts"]["bridge"]["com.docker.network.driver.mtu"])
        network = (COMMON_EXTRA / "etc/systemd/network/70-container-veth.network").read_text()
        self.assertIn("Kind=veth bridge", network)
        self.assertIn("Unmanaged=yes", network)
        self.assertIn("What=/dev/disk/by-label/user-data", (COMMON_EXTRA / "etc/systemd/system/var-lib-user\\x2ddata.mount").read_text())
        self.assertNotIn("nvidia", (COMMON_EXTRA / "etc/systemd/system/docker.service.d/10-general-purpose-container-store.conf").read_text())
        ssh = (COMMON_EXTRA / "etc/ssh/sshd_config.d/10-opkey.conf").read_text()
        self.assertIn("AuthorizedKeysFile /run/confai/operator-pubkey .ssh/authorized_keys", ssh)
        self.assertIn("PasswordAuthentication no", ssh)
        self.assertIn("PermitRootLogin prohibit-password", ssh)
        self.assertIn("build-nompi", (PROFILE / "mkosi.postinst").read_text())

    def test_shell_hooks_and_helpers_parse(self):
        paths = [PROFILE / name for name in ("mkosi.sync", "mkosi.finalize", "mkosi.postinst")]
        paths.extend(COMMON / name for name in ("mkosi.finalize", "mkosi.postinst"))
        paths.extend((EXTRA / "usr/local/bin").iterdir())
        paths.extend((COMMON_EXTRA / "usr/local/bin").iterdir())
        for path in paths:
            with self.subTest(script=path.name):
                result = subprocess.run(["bash", "-n", str(path)], timeout=30)
                self.assertEqual(result.returncode, 0)

    @unittest.skipUnless(sys.platform.startswith("linux"), "finalizer uses Linux sed/chroot")
    def test_finalizer_removes_nested_overlay_and_keeps_test_account_locked(self):
        root = self.directory / "root"
        (root / "etc/ld.so.conf.d").mkdir(parents=True)
        state = root / "usr/lib/confai/state.d"
        state.mkdir(parents=True)
        (state / "50-ssh.conf").write_text("etc/ssh\n")
        (root / "etc/shadow").write_text("nccl-test:!:0:0:99999:7:::\n")
        self.shim("chroot", "exit 0")
        result = subprocess.run(
            ["bash", str(PROFILE / "mkosi.finalize")],
            env={**self.env, "BUILDROOT": str(root)}, timeout=30,
        )
        self.assertEqual(result.returncode, 0)
        result = subprocess.run(
            ["bash", str(COMMON / "mkosi.finalize")],
            env={**self.env, "BUILDROOT": str(root)}, timeout=30,
        )
        self.assertEqual(result.returncode, 0)
        self.assertFalse((state / "50-ssh.conf").exists())
        self.assertIn("nccl-test:!:19800:", (root / "etc/shadow").read_text())

    def test_cpu_profile_has_runtime_without_gpu_dependencies(self):
        conf = (COMMON / "mkosi.conf").read_text()
        for package in ("docker.io", "containerd", "runc", "git", "python3-venv"):
            self.assertIn(package, conf)
        packages = conf.split("Packages=", 1)[1].lower()
        self.assertNotIn("nvidia", packages)
        self.assertNotIn("cuda", packages)
        sysctl = (COMMON_EXTRA / "etc/sysctl.d/99-general-purpose.conf").read_text()
        self.assertIn("kernel.unprivileged_bpf_disabled=1", sysctl.replace(" ", ""))
        self.assertIn("net.core.bpf_jit_harden=2", sysctl.replace(" ", ""))
        workflow = (ROOT / ".github/workflows/general-purpose.yml").read_text()
        self.assertIn("fromJSON(needs.validate.outputs.images)", workflow)
        self.assertIn("inputs.publish == true", workflow)
        recipes = json.loads((ROOT / "ci/images.json").read_text())
        self.assertIn("general-purpose", recipes["general-purpose"]["profiles"])
        # SNP quotes from /attest carry the caller's REPORT_DATA, which is what
        # its verifiers check.
        self.assertIn("KernelCommandLine=snp_measurement_registers=off", conf.splitlines())

    def test_observability_profiles_are_loopback_only_and_destination_free(self):
        common = ROOT / "mkosi/base/mkosi.profiles/observability"
        gpu = ROOT / "mkosi/base/mkosi.profiles/gpu-observability"
        otel = (common / "mkosi.extra/etc/confos/observability/otelcol.yaml").read_text()
        node = (common / "mkosi.extra/etc/default/prometheus-node-exporter").read_text()
        dcgm = (EXTRA / "etc/systemd/system/dcgm-exporter.service").read_text()
        self.assertFalse((gpu / "mkosi.extra/etc/systemd/system/dcgm-exporter.service").exists())
        self.assertFalse((gpu / "mkosi.extra/etc/dcgm-exporter/counters.csv").exists())
        self.assertIn("127.0.0.1:9100", node)
        gpu_otel = (gpu / "mkosi.extra/etc/confos/observability/otelcol.yaml").read_text()
        self.assertIn("127.0.0.1:8889", otel)
        self.assertNotIn("9400", otel)
        self.assertIn("127.0.0.1:9400", gpu_otel)
        self.assertIn("ExecStart=/usr/lib/confai/dcgm-exporter-start", dcgm)
        self.assertEqual(otel, gpu_otel.replace(
            "        - job_name: dcgm\n"
            "          static_configs:\n"
            "            - targets: [127.0.0.1:9400]\n", ""))
        service = (common / "mkosi.extra/etc/systemd/system/otelcol.service").read_text()
        for flag in ("--memory=512m", "--memory-swap=512m", "--cpus=1",
                     "--pids-limit=128", "GOMEMLIMIT=256MiB", "--log-driver=local",
                     "--log-opt max-size=10m", "--log-opt max-file=3"):
            self.assertIn(flag, service)
        self.assertNotIn("|overlay|", node)
        self.assertIn("var/lib/container-store/.+", node)
        for config in (otel, gpu_otel):
            self.assertIn("limit_mib: 384", config)
            self.assertIn("spike_limit_mib: 96", config)
            self.assertNotIn("limit_percentage", config)
            self.assertIn("readers:", config)
            self.assertIn("host: 127.0.0.1", config)
            self.assertIn("port: 8888", config)
            self.assertNotIn("address: 127.0.0.1:8888", config)
        for text in (otel, gpu_otel, node, dcgm):
            self.assertNotIn("remote_write", text)
            self.assertNotIn("otlphttp", text)
        recipes = json.loads((ROOT / "ci/images.json").read_text())
        self.assertIn("observability", recipes["general-purpose"]["profiles"])
        self.assertIn("observability", recipes["general-purpose-snp"]["profiles"])
        self.assertIn("gpu-observability", recipes["general-purpose-gpu"]["profiles"])

    def test_snapshot_translation_fix_does_not_change_package_pins(self):
        for tree in ("base", "initrd", "kernel-builder"):
            sandbox = ROOT / "mkosi" / tree / "mkosi.sandbox/etc/apt"
            self.assertIn('Acquire::Languages "none";', (sandbox / "apt.conf.d/81-no-translations").read_text())
            self.assertIn("URIs: mirror+file:/etc/apt/mirrors/ubuntu.list", (sandbox / "sources.list.d/mkosi.sources").read_text())
            self.assertIn("https://snapshot.ubuntu.com/ubuntu/", (sandbox / "mirrors/ubuntu.list").read_text())

    def test_cache_directories_match_shared_actions_paths(self):
        action = (ROOT / ".github/actions/build-cache/action.yml").read_text()
        self.assertIn("mkosi/mkosi.pkgcache", action)
        self.assertNotIn("mkosi/base/mkosi.pkgcache", action)
        for tree in ("base", "initrd", "kernel-builder"):
            conf = (ROOT / "mkosi" / tree / "mkosi.conf").read_text()
            self.assertIn("PackageCacheDirectory=../mkosi.pkgcache", conf)
            self.assertIn("CacheDirectory=mkosi.cache", conf)
            self.assertIn("Incremental=false", conf)
        for tree in ("base", "initrd"):
            self.assertIn("OutputDirectory=mkosi.output", (ROOT / "mkosi" / tree / "mkosi.conf").read_text())


class ContainerStateTests(unittest.TestCase):
    """Container state never lives on the host-supplied user-data disk."""

    PROFILES = ROOT / "mkosi/base/mkosi.profiles"
    STORE_UNIT = "general-purpose-container-store.service"

    def test_runtime_roots_are_on_the_container_store(self):
        docker = json.loads((COMMON_EXTRA / "etc/docker/daemon.json").read_text())
        containerd = tomllib.loads((COMMON_EXTRA / "etc/containerd/config.toml").read_text())
        self.assertEqual(docker["data-root"], "/var/lib/container-store/docker")
        self.assertEqual(containerd["root"], "/var/lib/container-store/containerd")

    def test_runtimes_require_the_store_and_not_user_data(self):
        for name in ("docker", "containerd"):
            drop_in = (COMMON_EXTRA / f"etc/systemd/system/{name}.service.d/10-general-purpose-container-store.conf").read_text().splitlines()
            self.assertIn(f"Requires={self.STORE_UNIT}", drop_in)
            self.assertTrue([line for line in drop_in if line.startswith("After=") and self.STORE_UNIT in line.removeprefix("After=").split()], name)
        drop_ins = list(self.PROFILES.glob("*/mkosi.extra/etc/systemd/system/docker.service.d/*.conf"))
        drop_ins += self.PROFILES.glob("*/mkosi.extra/etc/systemd/system/containerd.service.d/*.conf")
        self.assertTrue(drop_ins)
        for path in drop_ins:
            self.assertNotIn("user-data", path.read_text(), path)

    def test_store_unit_cannot_be_skipped_or_hidden(self):
        # A skipped unit satisfies Requires=, and a private mount namespace
        # would hide the store from the runtimes.
        unit = (COMMON_EXTRA / "usr/lib/systemd/system" / self.STORE_UNIT).read_text().splitlines()
        self.assertIn("Before=containerd.service docker.service", unit)
        self.assertIn("ExecStart=/usr/lib/confai/general-purpose-container-store", unit)
        for prefix in ("Condition", "Assert", "PrivateMounts", "PrivateTmp", "ProtectSystem", "ProtectHome",
                       "ReadOnlyPaths", "ReadWritePaths", "TemporaryFileSystem", "BindPaths", "MountFlags", "RootDirectory"):
            self.assertFalse([line for line in unit if line.startswith(prefix)], prefix)

    def test_only_the_mount_itself_names_user_data(self):
        allowed = {
            "etc/systemd/system/var-lib-user\\x2ddata.mount",
            "etc/systemd/system/var-lib-user\\x2ddata.automount",
            "usr/lib/tmpfiles.d/general-purpose.conf",
            "etc/profile.d/90-immutable-root.sh",
        }
        named = []
        for extra in self.PROFILES.glob("*/mkosi.extra"):
            for path in extra.rglob("*"):
                if path.is_file() and not path.is_symlink() and b"/var/lib/user-data" in path.read_bytes():
                    named.append(str(path.relative_to(extra)))
        self.assertEqual(sorted(set(named) - allowed), [])

    def test_user_data_stays_mounted_as_plain_data(self):
        mount = (COMMON_EXTRA / "etc/systemd/system/var-lib-user\\x2ddata.mount").read_text().splitlines()
        self.assertIn("Options=nodev,nosuid", mount)
        preset = (COMMON_EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset").read_text().splitlines()
        self.assertIn("enable var-lib-user\\x2ddata.automount", preset)

    def test_docs_name_the_ram_store_and_only_digest_pin_the_workload(self):
        # Without a scratch disk the store is a RAM tmpfs, and only the
        # launch-bound workload is pinned by digest.
        docs = [ROOT / "README.md", *(ROOT / "docs").glob("*.md"), *self.PROFILES.glob("*/README.md")]
        state = re.compile(r"container[- ]store|container state|containerd state|docker state|container images", re.I)
        for path in docs:
            text = re.sub(r"\s+", " ", path.read_text())
            for sentence in re.split(r"(?<=\.)\s", text):
                with self.subTest(path=path.name, sentence=sentence):
                    if state.search(sentence) and "scratch" in sentence:
                        self.assertRegex(sentence, r"(?i)\bwithout (an? )?(encrypted )?scratch disk|\bwithout one\b")
                    self.assertNotRegex(sentence, r"\bimages\b[^.]*\bby digest")

    @unittest.skipUnless(shutil.which("systemctl"), "needs systemctl")
    def test_preset_enables_the_user_data_automount(self):
        # Preset lines are globs; check the escaped name really matches.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            system = root / "etc/systemd/system"
            system.mkdir(parents=True)
            for name in ("var-lib-user\\x2ddata.mount", "var-lib-user\\x2ddata.automount"):
                shutil.copy(COMMON_EXTRA / "etc/systemd/system" / name, system / name)
            presets = root / "usr/lib/systemd/system-preset"
            presets.mkdir(parents=True)
            shutil.copy(COMMON_EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset", presets)
            (presets / "99-default.preset").write_text("disable *\n")
            subprocess.run(["systemctl", f"--root={root}", "preset-all"], capture_output=True, check=True)
            self.assertTrue((system / "multi-user.target.wants/var-lib-user\\x2ddata.automount").is_symlink())


class GpuModuleLatchTests(unittest.TestCase):
    def test_logins_and_workloads_wait_for_the_latch(self):
        gpu = ROOT / "mkosi/base/mkosi.profiles/gpu/mkosi.extra"
        preset = (gpu / "usr/lib/systemd/system-preset/10-nvidia.preset").read_text().splitlines()
        self.assertIn("enable nvidia-modules-latch.service", preset)
        text = (gpu / "etc/systemd/system/nvidia-modules-latch.service").read_text()
        unit, service = text.split("[Service]")
        unit = unit.splitlines()
        self.assertIn("After=nvidia-cc-ready.service systemd-modules-load.service", unit)
        before = next(line for line in unit if line.startswith("Before=")).removeprefix("Before=").split()
        for name in ("ssh.service", "containerd.service", "docker.service"):
            self.assertIn(name, before)
        self.assertIn("FailureAction=poweroff-force", unit)
        # Every bring-up step that calls the module loader finishes first, and
        # none of them can hold the latch back without a bound.
        self.assertIn("After=nvidia-imex-channel.service", unit)
        self.assertIn("Wants=nvidia-cc-ready.service nvidia-imex-channel.service", unit)
        imex = (gpu / "etc/systemd/system/nvidia-imex-channel.service").read_text().splitlines()
        self.assertIn("TimeoutStartSec=60", imex)
        for name in ("ssh", "containerd", "docker"):
            drop_in = (gpu / f"etc/systemd/system/{name}.service.d/10-modules-latch.conf").read_text().splitlines()
            self.assertEqual("[Unit]", drop_in[0])
            self.assertIn("Requires=nvidia-modules-latch.service", drop_in)
            self.assertIn("After=nvidia-modules-latch.service", drop_in)
        self.assertIn("ExecStart=/sbin/sysctl -w kernel.modules_disabled=1", service.splitlines())
        self.assertIn("JobRunningTimeoutSec=30", unit)
        self.assertIn("JobTimeoutAction=poweroff-immediate", unit)
        # The latch must still run when GPU bring-up was skipped or failed.
        self.assertFalse([line for line in text.splitlines() if line.startswith(("Requires=", "BindsTo="))])

    def test_attestation_does_not_wait_for_the_latch(self):
        # A verifier may gate CC-ready on GPU evidence, and the latch waits for
        # CC-ready, so ordering attestation after the latch could never finish.
        profiles = ROOT / "mkosi/base/mkosi.profiles"
        for name in ("nvidia-modules-latch.service", "nvidia-cc-ready.service"):
            unit = (profiles / "gpu/mkosi.extra/etc/systemd/system" / name).read_text()
            before = [line for line in unit.splitlines() if line.startswith(("Before=", "RequiredBy=", "WantedBy="))]
            self.assertFalse([line for line in before if "attestation-api.service" in line], name)
        # Nor may it wait for a unit that waits for the latch, in its own file
        # or in a drop-in from any profile. Only dependency lines are read, so
        # a comment naming one of these units does not trip this. A change
        # that needs attestation to depend on one has to change this test.
        held = ("nvidia-modules-latch", "nvidia-cc-ready", "ssh.service", "containerd.service", "docker.service")
        texts = [profiles / "attest-gpu/mkosi.extra/etc/systemd/system/attestation-api.service"]
        texts += profiles.glob("*/mkosi.extra/**/attestation-api.service.d/*.conf")
        for path in texts:
            waits = [line for line in path.read_text().splitlines()
                     if line.startswith(("After=", "Requires=", "Wants=", "BindsTo=", "PartOf="))]
            self.assertFalse([line for line in waits if any(name in line for name in held)], path)


class GpuMetricsTests(unittest.TestCase):
    def test_exporter_runs_unprivileged_after_gpu_bring_up(self):
        preset = (EXTRA / "usr/lib/systemd/system-preset/30-general-purpose-gpu.preset").read_text().splitlines()
        self.assertIn("enable dcgm-exporter.service", preset)
        unit = (EXTRA / "etc/systemd/system/dcgm-exporter.service").read_text().splitlines()
        self.assertIn("ExecStart=/usr/lib/confai/dcgm-exporter-start", unit)
        self.assertIn("Environment=LD_LIBRARY_PATH=/opt/dcgm/lib", unit)
        self.assertIn("After=nvidia-persistenced.service nvidia-cc-ready.service", unit)
        self.assertIn("BindsTo=nvidia-persistenced.service", unit)
        self.assertIn("Wants=nvidia-cc-ready.service", unit)
        self.assertFalse([line for line in unit if line.startswith(("Before=", "User=", "Group="))])
        for setting in ("DynamicUser=yes", "NoNewPrivileges=yes", "ProtectSystem=strict", "CapabilityBoundingSet=", "DevicePolicy=closed"):
            self.assertIn(setting, unit)
        self.assertIn("RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6", unit)

    def test_exporter_leaves_loopback_only_when_the_bound_pubkey_asks(self):
        start = EXTRA / "usr/lib/confai/dcgm-exporter-start"
        self.assertTrue(os.access(start, os.X_OK))
        script = start.read_text()
        self.assertIn("pubkey=/run/confai/operator-pubkey", script)
        self.assertIn("exec /usr/local/bin/dcgm-exporter --collectors=/etc/dcgm-exporter/counters.csv", script)
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            pubkey, exporter = tmp / "pubkey", tmp / "dcgm-exporter"
            exporter.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            exporter.chmod(0o755)
            copy = tmp / "start"
            copy.write_text(script.replace("/run/confai/operator-pubkey", str(pubkey))
                            .replace("/usr/local/bin/dcgm-exporter", str(exporter)))

            def address(content):
                if content is None:
                    pubkey.unlink(missing_ok=True)
                else:
                    pubkey.write_text(content)
                out = subprocess.run(["sh", str(copy)], capture_output=True, text=True, check=True).stdout.split()
                self.assertEqual(out[0], "--collectors=/etc/dcgm-exporter/counters.csv")
                return out[1]
            key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHwcz1ZWdpesQj0g1D1Cdceg8JdZMFFgKA+foafqkkUg a@b\n"
            self.assertEqual(address(None), "--address=127.0.0.1:9400")
            self.assertEqual(address(key), "--address=127.0.0.1:9400")
            self.assertEqual(address(key + "# confos-gpu-metrics/v1\n"), "--address=:9400")
            # Only the exact line: not a prefix, a suffix or an indented copy.
            for near in ("# confos-gpu-metrics/v1 x\n", " # confos-gpu-metrics/v1\n", "# confos-gpu-metrics/v2\n",
                         "ssh-ed25519 AAAA # confos-gpu-metrics/v1\n"):
                self.assertEqual(address(key + near), "--address=127.0.0.1:9400", near)

    def test_exporter_is_staged_by_digest_and_only_in_this_recipe(self):
        sync = (PROFILE / "mkosi.sync").read_text()
        for layer in ("6eec2288f04d592e7a987cae225129b67a5dcad0e8aee5fea156ee31689b628d",
                      "97f08c823d26f6cdddea9994b932ce7dc16d9b61c0441aec31fd6475e498f169",
                      "c58be49ed8afc0e93f37fd7d370d7b23b1e4a2f70e1acd491801480096dc1cfa"):
            self.assertIn(layer, sync)
        self.assertIn('echo "$digest  $output" | sha256sum --check --status', sync)
        gpu = ROOT / "mkosi/base/mkosi.profiles/gpu"
        self.assertFalse([path for path in gpu.rglob("*") if "dcgm" in path.name or "gpu-metrics" in path.name])

    def test_counters_skip_fields_cc_mode_does_not_report(self):
        fields = [line.split(",")[0].strip() for line in (EXTRA / "etc/dcgm-exporter/counters.csv").read_text().splitlines()
                  if line.strip() and not line.startswith("#")]
        self.assertIn("DCGM_FI_DEV_GPU_UTIL", fields)
        self.assertIn("DCGM_FI_DEV_FB_USED", fields)
        self.assertFalse([field for field in fields if field.startswith("DCGM_FI_PROF_")])


if __name__ == "__main__":
    unittest.main()
