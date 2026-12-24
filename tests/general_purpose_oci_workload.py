#!/usr/bin/env python3
"""The general-purpose profile's launch-bound OCI workload, run offline
against a stand-in for docker."""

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
UNITS = EXTRA / "usr/lib/systemd/system"
PRESET = EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset"

KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN3rqB042NenyM+fGqjpQ19oA+lo1FMJ+R4K9hwwfyw/ alice@example.com"
IMAGE = "ghcr.io/stefanprodan/podinfo@sha256:" + "a" * 64


CONTAINERD_CONFIG = 'version = 2\nroot = "/var/lib/user-data/containerd"\nstate = "/run/containerd"\n\n[plugins."io.containerd.grpc.v1.cri"]\n  root = "untouched"\n'


class RunnerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.pubkey = self.dir / "operator-pubkey"
        self.daemon = self.dir / "etc/docker/daemon.json"
        self.daemon.parent.mkdir(parents=True)
        self.daemon.write_text('{"data-root": "/var/lib/user-data/docker", "mtu": 1420}\n')
        self.containerd = self.dir / "etc/containerd/config.toml"
        self.containerd.parent.mkdir(parents=True)
        self.containerd.write_text(CONTAINERD_CONFIG)
        self.device = self.dir / "scratch-device"  # absent: a guest without a scratch disk
        self.scratch = self.dir / "run/general-purpose-oci-workload/scratch"
        self.ready = self.scratch.parent / "ready"
        self.data_root = self.dir / "var/lib/docker-scratch"
        self.mount = self.dir / "mount"
        self.mount.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> {self.dir}/mounts\n[ ! -e {self.dir}/mount-fails ] || exit 1\n'
                              f'[ "$1" != --bind ] || [ ! -e {self.dir}/bind-fails ]\n')
        self.mount.chmod(0o755)
        self.calls = self.dir / "calls"
        self.docker = self.dir / "docker"
        self.docker.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> {self.calls}\n[ "$1" != pull ] || [ ! -e {self.dir}/pull-fails ]\n')
        self.docker.chmod(0o755)
        self.gpu = self.dir / "nvidia.yaml"
        self.socket = self.dir / "docker.sock"
        self.socket.touch()

    def bundle(self, *workloads, keys=(KEY,)):
        lines = list(keys) + ["# confos-oci-workload/v1 " + (w if isinstance(w, str) else json.dumps(w)) for w in workloads]
        self.pubkey.write_text("".join(line + "\n" for line in lines))

    def run_step(self, step, prepared=True, scratch=None, data_root=None):
        if step == "start" and prepared:  # as at boot: prepare runs first
            self.run_step("prepare")
        # data_root=False: no flag, as the units run it.
        flag = [] if data_root is False else ["--data-root", str(data_root or self.data_root)]
        return subprocess.run(
            [sys.executable, "-I", str(RUNNER), step, "--pubkey", str(self.pubkey), "--daemon-json", str(self.daemon),
             "--containerd-config", str(self.containerd), "--scratch-device", str(self.device),
             "--scratch-mount", str(scratch or self.scratch), *flag,
             "--mount", str(self.mount), "--ready", str(self.ready),
             "--docker", str(self.docker), "--gpu-cdi-spec", str(self.gpu), "--docker-socket", str(self.socket)],
            capture_output=True, text=True)

    def docker_calls(self):
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_no_workload_changes_nothing(self):
        for keys in ((KEY,), ()):
            self.bundle(keys=keys)
            for step in ("prepare", "start"):
                self.assertEqual(self.run_step(step).returncode, 0)
        self.pubkey.unlink()
        self.assertEqual(self.run_step("start").returncode, 0)
        self.assertEqual(self.docker_calls(), [])
        self.assertIn("/var/lib/user-data/docker", self.daemon.read_text())
        self.assertEqual(self.containerd.read_text(), CONTAINERD_CONFIG)
        self.assertFalse(self.ready.exists())

    def test_prepare_moves_only_the_two_stores(self):
        self.bundle({"image": IMAGE})
        for _ in range(2):  # a second run changes nothing more
            result = self.run_step("prepare")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(self.daemon.read_text()), {"data-root": str(self.data_root), "mtu": 1420})
            self.assertEqual(self.containerd.read_text(),
                             CONTAINERD_CONFIG.replace("/var/lib/user-data/containerd", f"{self.scratch}/containerd"))
        self.assertEqual(self.docker_calls(), [])
        # No scratch disk: /run itself, and Docker's data root stays on /var.
        self.assertFalse((self.dir / "mounts").exists())
        self.assertFalse(self.data_root.exists())
        self.assertEqual(self.scratch.stat().st_mode & 0o777, 0o700)
        self.assertTrue(self.ready.exists())

    def test_the_shipped_data_root_is_the_one_its_users_check(self):
        # The path is an interface: a workload that verifies where Docker
        # keeps its data compares it with this one. No scratch device, so
        # nothing is made or mounted at the real path.
        self.bundle({"image": IMAGE})
        result = self.run_step("prepare", data_root=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.daemon.read_text())["data-root"], "/var/lib/docker-scratch")

    def test_prepare_mounts_the_scratch_disk_and_start_needs_it_mounted(self):
        self.bundle({"image": IMAGE})
        self.device.touch()
        self.assertEqual(self.run_step("prepare").returncode, 0)
        # The disk, then a directory of it at Docker's data root: a volume on
        # the /var overlay cannot hold a nested runtime's overlays.
        self.assertEqual((self.dir / "mounts").read_text(),
                         f"{self.device} {self.scratch}\n--bind {self.scratch}/docker {self.data_root}\n")
        self.assertTrue((self.scratch / "docker").is_dir())
        self.assertTrue(self.data_root.is_dir())
        # The stand-in mounted nothing, as when the mount is gone at start.
        result = self.run_step("start", prepared=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("is not mounted", result.stderr)
        self.assertEqual(self.docker_calls(), [])

    def test_start_needs_the_data_root_on_the_scratch_filesystem(self):
        self.bundle({"image": IMAGE})
        self.device.touch()
        # /dev stands in for the mounted scratch filesystem: a mount point
        # whose filesystem is not the temporary directory's.
        mounted = Path("/dev")
        self.assertTrue(os.path.ismount(mounted))
        self.assertNotEqual(mounted.stat().st_dev, self.dir.stat().st_dev)
        self.containerd.write_text(CONTAINERD_CONFIG.replace("/var/lib/user-data/containerd", f"{mounted}/containerd"))
        for data_root, on_scratch in ((self.dir / "unbound", False), (self.dir / "absent/root", False), (mounted, True)):
            with self.subTest(data_root=str(data_root)):
                if data_root.name == "unbound":
                    data_root.mkdir()
                self.daemon.write_text(json.dumps({"data-root": str(data_root)}))
                result = self.run_step("start", prepared=False, scratch=mounted, data_root=data_root)
                self.assertEqual(result.returncode, 0 if on_scratch else 1, result.stderr)
                if not on_scratch:
                    self.assertIn("Docker's data root is not on encrypted scratch itself", result.stderr)
                    self.assertEqual(self.docker_calls(), [])
        self.assertEqual(self.docker_calls()[0], f"pull {IMAGE}")

    def test_a_failed_mount_leaves_both_stores(self):
        self.bundle({"image": IMAGE})
        self.device.touch()
        (self.dir / "mount-fails").touch()
        result = self.run_step("prepare")
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot mount", result.stderr)
        self.assertFalse(self.ready.exists())
        self.assertEqual(self.containerd.read_text(), CONTAINERD_CONFIG)
        self.assertIn("/var/lib/user-data/docker", self.daemon.read_text())

    def test_a_failed_bind_leaves_both_stores(self):
        self.bundle({"image": IMAGE})
        self.device.touch()
        (self.dir / "bind-fails").touch()
        result = self.run_step("prepare")
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot bind", result.stderr)
        self.assertFalse(self.ready.exists())
        self.assertEqual(self.containerd.read_text(), CONTAINERD_CONFIG)
        self.assertIn("/var/lib/user-data/docker", self.daemon.read_text())

    def test_prepare_leaves_both_stores_when_containerd_has_no_single_root(self):
        self.bundle({"image": IMAGE})
        for config in ("version = 2\n", CONTAINERD_CONFIG.replace("state =", 'root = "/elsewhere"\nstate ='),
                       'version = 2\n[plugins]\nroot = "/var/lib/user-data/containerd"\n', None):
            with self.subTest(config=config):
                if config is None:
                    self.containerd.unlink()
                else:
                    self.containerd.write_text(config)
                result = self.run_step("prepare")
                self.assertEqual(result.returncode, 1)
                self.assertIn("containerd", result.stderr)
                self.assertIn("/var/lib/user-data/docker", self.daemon.read_text())
                self.assertFalse(self.ready.exists())

    def test_start_refuses_unless_both_stores_were_moved(self):
        self.bundle({"image": IMAGE})
        self.assertEqual(self.run_step("prepare").returncode, 0)
        moved = {self.daemon: self.daemon.read_text(), self.containerd: self.containerd.read_text()}
        before = {self.daemon: '{"data-root": "/var/lib/user-data/docker"}\n', self.containerd: CONTAINERD_CONFIG}
        for unmoved in ([self.daemon], [self.containerd], [self.daemon, self.containerd]):
            with self.subTest(unmoved=[path.name for path in unmoved]):
                for path in moved:
                    path.write_text(before[path] if path in unmoved else moved[path])
                result = self.run_step("start", prepared=False)
                self.assertEqual(result.returncode, 1)
                self.assertIn("not on encrypted scratch", result.stderr)
        self.assertEqual(self.docker_calls(), [])

    def test_start_pulls_by_digest_and_runs_on_the_host_network(self):
        self.bundle({"image": IMAGE, "command": ["serve", "--port", "8080"], "env": {"B": "2", "A": "x y"}})
        result = self.run_step("start")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.docker_calls(), [
            "pull " + IMAGE,
            "rm --force confos-workload",
            "run --detach --name confos-workload --network host --restart unless-stopped --env A=x y --env B=2 -- " + IMAGE + " serve --port 8080",
        ])

    def test_start_passes_gpus_when_the_guest_has_them(self):
        self.gpu.write_text("cdiVersion: 0.5.0\n")
        self.bundle({"image": IMAGE})
        self.assertEqual(self.run_step("start").returncode, 0)
        self.assertIn("--device nvidia.com/gpu=all", self.docker_calls()[-1])

    def test_start_gives_the_docker_socket_only_when_the_line_asks(self):
        for workload in ({"image": IMAGE}, {"image": IMAGE, "docker": False}):
            self.bundle(workload)
            self.assertEqual(self.run_step("start").returncode, 0)
            self.assertNotIn("docker.sock", self.docker_calls()[-1])
            self.assertNotIn("--group-add", self.docker_calls()[-1])
        self.bundle({"image": IMAGE, "docker": True, "env": {"A": "1"}})
        self.assertEqual(self.run_step("start").returncode, 0)
        self.assertEqual(
            self.docker_calls()[-1],
            "run --detach --name confos-workload --network host --restart unless-stopped"
            f" --volume {self.socket}:{self.socket} --group-add {self.socket.stat().st_gid} --env A=1 -- " + IMAGE)

    def test_a_missing_docker_socket_fails_the_unit_and_says_so(self):
        self.socket.unlink()
        self.bundle({"image": IMAGE, "docker": True})
        result = self.run_step("start")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(str(self.socket), result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertFalse(any(call.startswith("run ") for call in self.docker_calls()))

    def test_a_failed_pull_fails_the_unit(self):
        (self.dir / "pull-fails").touch()
        self.bundle({"image": IMAGE})
        self.assertNotEqual(self.run_step("start").returncode, 0)
        self.assertEqual(self.docker_calls(), ["pull " + IMAGE])

    def test_refuses_what_is_not_bound_exactly(self):
        bad = [
            {"image": "ghcr.io/stefanprodan/podinfo:6.9.2"},
            {"image": "podinfo@sha256:" + "a" * 64},
            {"image": "ghcr.io/Stefan/podinfo@sha256:" + "a" * 64},
            {"image": IMAGE + "; rm -rf /"},
            {"image": IMAGE, "command": "serve"},
            {"image": IMAGE, "env": {"1A": "x"}},
            {"image": IMAGE, "privileged": True},
            {"image": IMAGE, "docker": "true"},
            {"image": IMAGE, "docker": 1},
            "not json",
        ]
        for workload in bad:
            with self.subTest(workload=workload):
                self.bundle(workload)
                for step in ("prepare", "start"):
                    self.assertNotEqual(self.run_step(step).returncode, 0)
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
        prepare = (UNITS / "general-purpose-oci-workload-prepare.service").read_text()
        start = (UNITS / "general-purpose-oci-workload.service").read_text()
        # docker.socket, containerd and docker check the ready file it writes.
        self.assertIn("DefaultDependencies=no", prepare)
        self.assertIn("Before=sockets.target docker.socket containerd.service docker.service", prepare)
        for daemon in ("containerd", "docker"):  # neither starts when prepare fails
            drop_in = (EXTRA / f"etc/systemd/system/{daemon}.service.d/10-general-purpose-persistent-state.conf").read_text()
            self.assertIn("Requires=general-purpose-oci-workload-prepare.service", drop_in)
            self.assertIn("After=general-purpose-oci-workload-prepare.service", drop_in)
        self.assertIn("After=general-purpose-oci-workload-prepare.service docker.service", start)
        self.assertIn("ConditionPathExists=/run/confai/operator-pubkey", prepare)
        self.assertIn("ConditionPathExists=/run/general-purpose-oci-workload/ready", start)
        preset = PRESET.read_text().splitlines()
        self.assertIn("enable general-purpose-oci-workload-prepare.service", preset)
        self.assertIn("enable general-purpose-oci-workload.service", preset)
        self.assertTrue(RUNNER.stat().st_mode & 0o111)

    @unittest.skipUnless(shutil.which("systemd-analyze"), "needs systemd-analyze")
    def test_boot_has_no_ordering_cycle(self):
        # Docker's own units, as packaged, beside ours: a cycle makes systemd
        # drop a job at boot, which can take docker and the workload with it.
        with tempfile.TemporaryDirectory() as tmp:
            units = Path(tmp)
            for name in ("general-purpose-oci-workload-prepare.service", "general-purpose-oci-workload.service",
                         "general-purpose-docker-mtu.service"):
                text = (UNITS / name).read_text()
                (units / name).write_text("\n".join(
                    "ExecStart=/bin/true" if line.startswith("ExecStart=") else line for line in text.splitlines()) + "\n")
            (units / "docker.socket").write_text(
                "[Socket]\nListenStream=/run/docker.sock\n[Install]\nWantedBy=sockets.target\n")
            # The daemons as packaged, with the [Unit] lines of the drop-ins that ship.
            for daemon, packaged in (("containerd", "After=network.target local-fs.target\n"),
                                     ("docker", "After=network-online.target docker.socket containerd.service\n"
                                                "Wants=network-online.target containerd.service\nRequires=docker.socket\n")):
                drop_in = (EXTRA / f"etc/systemd/system/{daemon}.service.d/10-general-purpose-persistent-state.conf").read_text()
                shipped = drop_in.split("[Unit]\n", 1)[1].split("\n[", 1)[0]
                self.assertIn("general-purpose-oci-workload-prepare.service", shipped)
                (units / f"{daemon}.service").write_text(
                    f"[Unit]\n{packaged}{shipped}\n[Service]\nExecStart=/bin/true\n")
            for target, unit in (("multi-user.target", "docker.service"), ("multi-user.target", "containerd.service"),
                                 ("sockets.target", "docker.socket"),
                                 ("multi-user.target", "general-purpose-oci-workload-prepare.service"),
                                 ("multi-user.target", "general-purpose-oci-workload.service"),
                                 ("multi-user.target", "general-purpose-docker-mtu.service")):
                wants = units / f"{target}.wants"
                wants.mkdir(exist_ok=True)
                (wants / unit).symlink_to(units / unit)
            result = subprocess.run(
                ["systemd-analyze", "verify", "--man=no", str(units / "general-purpose-oci-workload.service"),
                 "multi-user.target"],
                capture_output=True, text=True, env={**os.environ, "SYSTEMD_UNIT_PATH": f"{units}:"})
            self.assertNotIn("ordering cycle", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
