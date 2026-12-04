#!/usr/bin/env python3
"""The general-purpose profile's container store and launch-bound OCI
workload, run offline against stand-ins for mount and docker."""

import json
import os
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
EXTRA = ROOT / "mkosi/base/mkosi.profiles/general-purpose/mkosi.extra"
RUNNER = EXTRA / "usr/lib/confai/general-purpose-oci-workload"
STORE = EXTRA / "usr/lib/confai/general-purpose-container-store"
UNITS = EXTRA / "usr/lib/systemd/system"
DROP_INS = EXTRA / "etc/systemd/system"
GPU_UNITS = ROOT / "mkosi/base/mkosi.profiles/gpu/mkosi.extra/etc/systemd/system"
PRESET = EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset"

KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN3rqB042NenyM+fGqjpQ19oA+lo1FMJ+R4K9hwwfyw/ alice@example.com"
IMAGE = "ghcr.io/stefanprodan/podinfo@sha256:" + "a" * 64
DOCKER_INFO = "info --format {{.DockerRootDir}}"


def mountinfo_line(path):
    escaped = str(path).replace("\\", "\\134").replace(" ", "\\040")
    return f"36 35 98:0 / {escaped} rw,relatime shared:1 - ext4 /dev/dm-0 rw\n"


class StoreTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.store = self.dir / "var/lib/container-store"
        self.sys_block = self.dir / "sys/block"
        self.sys_block.mkdir(parents=True)
        self.run_dir = self.dir / "run"
        self.run_dir.mkdir()
        self.mountinfo = self.dir / "mountinfo"
        self.mountinfo.write_text(mountinfo_line("/"))
        self.calls = self.dir / "calls"
        # The umount stand-in drops what the scratch filesystem would have held.
        for name, then in (("mount", ""), ("umount", 'rm -rf "$1/container-store"\n')):
            stub = self.dir / name
            stub.write_text(f'#!/bin/sh\nprintf "{name} %s\\n" "$*" >> {self.calls}\n'
                            f'[ ! -e {self.dir}/{name}-fails ] || exit 1\n{then}')
            stub.chmod(0o755)

    def dm(self, index, name):
        (self.sys_block / f"dm-{index}/dm").mkdir(parents=True)
        (self.sys_block / f"dm-{index}/dm/name").write_text(name + "\n")

    def run_store(self):
        return subprocess.run(
            [sys.executable, "-I", str(STORE), "--store", str(self.store), "--sys-block", str(self.sys_block),
             "--run", str(self.run_dir), "--mountinfo", str(self.mountinfo),
             "--mount", str(self.dir / "mount"), "--umount", str(self.dir / "umount")],
            capture_output=True, text=True)

    def mount_calls(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_mounts_the_encrypted_scratch_filesystem_below_its_top_level(self):
        self.dm(0, "root")
        self.dm(3, "scratch")
        result = self.run_store()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.mount_calls()
        self.assertEqual(len(calls), 3, calls)
        staging = calls[0].split()[-1]
        self.assertEqual(calls[0], f"mount /dev/dm-3 {staging}")
        self.assertEqual(Path(staging).parent, self.run_dir)
        self.assertEqual(calls[1], f"mount --bind {staging}/container-store {self.store}")
        self.assertEqual(calls[2], f"umount {staging}")
        self.assertFalse(Path(staging).exists())

    def test_falls_back_to_an_executable_tmpfs_without_a_scratch_disk(self):
        self.dm(0, "root")
        result = self.run_store()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.mount_calls(), [f"mount -t tmpfs -o mode=0711 tmpfs {self.store}"])
        self.assertTrue(self.store.is_dir())

    def test_a_mounted_store_is_left_alone(self):
        self.dm(3, "scratch")
        self.mountinfo.write_text(mountinfo_line("/") + mountinfo_line(self.store))
        self.assertEqual(self.run_store().returncode, 0)
        self.assertEqual(self.mount_calls(), [])

    def test_a_failed_scratch_mount_fails_instead_of_using_ram(self):
        self.dm(3, "scratch")
        (self.dir / "mount-fails").touch()
        self.assertNotEqual(self.run_store().returncode, 0)
        self.assertNotIn("tmpfs", "".join(self.mount_calls()))



class RunnerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.pubkey = self.dir / "operator-pubkey"
        self.store = self.dir / "store"
        self.containerd_root = self.store / "containerd"
        (self.containerd_root / "io.containerd.metadata.v1.bolt").mkdir(parents=True)
        (self.containerd_root / "io.containerd.metadata.v1.bolt/meta.db").touch()
        self.containerd_config = self.dir / "etc/containerd/config.toml"
        self.containerd_config.parent.mkdir(parents=True)
        self.containerd_config.write_text(f'version = 2\nroot = "{self.containerd_root}"\nstate = "/run/containerd"\n')
        self.mountinfo = self.dir / "mountinfo"
        self.mountinfo.write_text(mountinfo_line("/") + mountinfo_line(self.store))
        self.docker_root = self.dir / "docker-root"
        self.docker_root.write_text(f"{self.store}/docker\n")
        self.calls = self.dir / "calls"
        self.docker = self.dir / "docker"
        self.docker.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> {self.calls}\n'
                               f'[ "$1" != info ] || exec cat {self.docker_root}\n'
                               f'[ "$1" != pull ] || [ ! -e {self.dir}/pull-fails ]\n')
        self.docker.chmod(0o755)
        self.gpu = self.dir / "nvidia.yaml"

    def bundle(self, *workloads, keys=(KEY,)):
        lines = list(keys) + ["# confos-oci-workload/v1 " + (w if isinstance(w, str) else json.dumps(w)) for w in workloads]
        self.pubkey.write_text("".join(line + "\n" for line in lines))

    def run_step(self, step="start"):
        return subprocess.run(
            [sys.executable, "-I", str(RUNNER), step, "--pubkey", str(self.pubkey), "--store", str(self.store),
             "--containerd-config", str(self.containerd_config), "--mountinfo", str(self.mountinfo),
             "--docker", str(self.docker), "--gpu-cdi-spec", str(self.gpu)],
            capture_output=True, text=True)

    def docker_calls(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_no_workload_runs_nothing(self):
        for keys in ((KEY,), ()):
            self.bundle(keys=keys)
            self.assertEqual(self.run_step().returncode, 0)
        self.pubkey.unlink()
        self.assertEqual(self.run_step().returncode, 0)
        self.assertEqual(self.docker_calls(), [])

    def test_start_refuses_a_store_off_encrypted_scratch(self):
        self.bundle({"image": IMAGE})
        cases = {
            "store not mounted": lambda: self.mountinfo.write_text(mountinfo_line("/")),
            "containerd config on user-data": lambda: self.containerd_config.write_text(
                'version = 2\nroot = "/var/lib/user-data/containerd"\n'),
            "containerd not started on the store": lambda: shutil.rmtree(self.containerd_root),
            "docker root on user-data": lambda: self.docker_root.write_text("/var/lib/user-data/docker\n"),
            "docker not answering": lambda: self.docker_root.unlink(),
        }
        for name, break_store in cases.items():
            with self.subTest(name):
                self.setUp()
                self.bundle({"image": IMAGE})
                break_store()
                result = self.run_step()
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("general-purpose-oci-workload: ", result.stderr)
                self.assertNotIn("pull " + IMAGE, self.docker_calls())

    def test_start_pulls_by_digest_and_runs_on_the_host_network(self):
        self.bundle({"image": IMAGE, "command": ["serve", "--port", "8080"], "env": {"B": "2", "A": "x y"}})
        result = self.run_step("start")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.docker_calls(), [
            DOCKER_INFO,
            "pull " + IMAGE,
            "rm --force confos-workload",
            "run --detach --name confos-workload --network host --restart unless-stopped --env A=x y --env B=2 -- " + IMAGE + " serve --port 8080",
        ])

    def test_start_passes_gpus_when_the_guest_has_them(self):
        self.gpu.write_text("cdiVersion: 0.5.0\n")
        self.bundle({"image": IMAGE})
        self.assertEqual(self.run_step("start").returncode, 0)
        self.assertIn("--device nvidia.com/gpu=all", self.docker_calls()[-1])

    def test_a_failed_pull_fails_the_unit(self):
        (self.dir / "pull-fails").touch()
        self.bundle({"image": IMAGE})
        self.assertNotEqual(self.run_step("start").returncode, 0)
        self.assertEqual(self.docker_calls(), [DOCKER_INFO, "pull " + IMAGE])

    def test_refuses_what_is_not_bound_exactly(self):
        bad = [
            {"image": "ghcr.io/stefanprodan/podinfo:6.9.2"},
            {"image": "podinfo@sha256:" + "a" * 64},
            {"image": "ghcr.io/Stefan/podinfo@sha256:" + "a" * 64},
            {"image": IMAGE + "; rm -rf /"},
            {"image": IMAGE, "command": "serve"},
            {"image": IMAGE, "env": {"1A": "x"}},
            {"image": IMAGE, "privileged": True},
            "not json",
        ]
        for workload in bad:
            with self.subTest(workload=workload):
                self.bundle(workload)
                self.assertNotEqual(self.run_step().returncode, 0)
        self.bundle({"image": IMAGE}, {"image": IMAGE})
        self.assertNotEqual(self.run_step("start").returncode, 0)
        self.assertEqual(self.docker_calls(), [])

    def test_accepts_registry_ports_and_nested_repositories(self):
        for image in ("localhost:5000/a/b@sha256:" + "b" * 64, "registry.example.com:443/org/team/app@sha256:" + "c" * 64,
                      "docker.io/library/nginx@sha256:" + "d" * 64):
            with self.subTest(image=image):
                self.bundle({"image": image})
                self.assertEqual(self.run_step("start").returncode, 0)


class UnitTests(unittest.TestCase):
    def test_units_are_ordered_around_docker_and_enabled(self):
        start = (UNITS / "general-purpose-oci-workload.service").read_text()
        self.assertIn("After=docker.service network-online.target", start)
        self.assertIn("Requires=docker.service", start)
        self.assertIn("ConditionPathExists=/run/confai/operator-pubkey", start)
        self.assertFalse((UNITS / "general-purpose-oci-workload-prepare.service").exists())
        preset = PRESET.read_text().splitlines()
        self.assertFalse([line for line in preset if "prepare" in line])
        self.assertIn("enable general-purpose-oci-workload.service", preset)
        for script in (RUNNER, STORE):
            self.assertTrue(script.stat().st_mode & 0o111, script)

    @unittest.skipUnless(shutil.which("systemd-analyze"), "needs systemd-analyze")
    def test_boot_has_no_ordering_cycle(self):
        # Docker's own units, as packaged, beside ours and the GPU latch: a
        # cycle makes systemd drop a job at boot, which can take docker and
        # the workload with it.
        with tempfile.TemporaryDirectory() as tmp:
            units = Path(tmp)
            sources = [UNITS / "general-purpose-oci-workload.service", UNITS / "general-purpose-container-store.service",
                       GPU_UNITS / "nvidia-modules-latch.service"]
            for source in sources:
                (units / source.name).write_text("\n".join(
                    "ExecStart=/bin/true" if line.startswith("ExecStart=") else line
                    for line in source.read_text().splitlines()) + "\n")
            for name in ("docker", "containerd"):
                drop_ins = units / f"{name}.service.d"
                drop_ins.mkdir()
                for source in (DROP_INS / f"{name}.service.d/10-general-purpose-container-store.conf",
                               GPU_UNITS / f"{name}.service.d/10-modules-latch.conf"):
                    shutil.copy(source, drop_ins / source.name)
            (units / "docker.socket").write_text(
                "[Socket]\nListenStream=/run/docker.sock\n[Install]\nWantedBy=sockets.target\n")
            (units / "docker.service").write_text(
                "[Unit]\nAfter=network-online.target docker.socket firewalld.service containerd.service time-set.target\n"
                "Wants=network-online.target containerd.service\nRequires=docker.socket\n[Service]\nExecStart=/bin/true\n")
            (units / "containerd.service").write_text(
                "[Unit]\nAfter=network.target local-fs.target dbus.service\n[Service]\nExecStart=/bin/true\n")
            for target, unit in (("multi-user.target", "docker.service"), ("sockets.target", "docker.socket"),
                                 ("multi-user.target", "containerd.service"),
                                 ("multi-user.target", "nvidia-modules-latch.service"),
                                 ("multi-user.target", "general-purpose-oci-workload.service")):
                wants = units / f"{target}.wants"
                wants.mkdir(exist_ok=True)
                (wants / unit).symlink_to(units / unit)
            result = subprocess.run(
                ["systemd-analyze", "verify", "--man=no", str(units / "general-purpose-oci-workload.service"),
                 "multi-user.target"],
                capture_output=True, text=True, env={**os.environ, "SYSTEMD_UNIT_PATH": f"{units}:"})
            self.assertNotIn("ordering cycle", result.stdout + result.stderr)
            self.assertNotIn("general-purpose-container-store.service: ", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
