#!/usr/bin/env python3
"""The general-purpose profile's Docker MTU fit, run offline against a stand-in sysfs."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
EXTRA = ROOT / "mkosi/base/mkosi.profiles/general-purpose/mkosi.extra"
FIT = EXTRA / "usr/lib/confai/general-purpose-docker-mtu"
UNIT = EXTRA / "usr/lib/systemd/system/general-purpose-docker-mtu.service"
DOCKER_DROPIN = EXTRA / "etc/systemd/system/docker.service.d/10-general-purpose-persistent-state.conf"
PRESET = EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset"
SHIPPED = (EXTRA / "etc/docker/daemon.json").read_text()


class FitTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.daemon = self.dir / "daemon.json"
        self.daemon.write_text(SHIPPED)
        self.net = self.dir / "net"
        self.net.mkdir()
        self.link("lo", 65536)
        self.link("docker0", 1420)

    def link(self, name, mtu, physical=False):
        path = self.net / name
        path.mkdir()
        (path / "mtu").write_text(f"{mtu}\n")
        if physical:
            (path / "device").mkdir()

    def fit(self):
        result = subprocess.run([sys.executable, "-I", str(FIT), "--daemon-json", str(self.daemon),
                                 "--sys-class-net", str(self.net)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(self.daemon.read_text())

    def test_a_smaller_nic_lowers_both_settings_and_keeps_the_rest(self):
        self.link("enp1s0", 1400, physical=True)
        config = self.fit()
        self.assertEqual(config["mtu"], 1400)
        self.assertEqual(config["default-network-opts"]["bridge"]["com.docker.network.driver.mtu"], "1400")
        shipped = json.loads(SHIPPED)
        for key in shipped.keys() - {"mtu", "default-network-opts"}:
            self.assertEqual(config[key], shipped[key])

    def test_the_smallest_physical_interface_wins_and_virtual_ones_are_ignored(self):
        self.link("eth0", 1450, physical=True)
        self.link("eth1", 1380, physical=True)
        self.link("wg0", 1280)  # no device: a tunnel, not the underlay
        self.assertEqual(self.fit()["mtu"], 1380)

    def test_a_nic_that_allows_the_shipped_value_changes_nothing(self):
        self.link("enp1s0", 1500, physical=True)
        self.fit()
        self.assertEqual(self.daemon.read_text(), SHIPPED)

    def test_no_physical_interface_changes_nothing(self):
        self.fit()
        self.assertEqual(self.daemon.read_text(), SHIPPED)

    def test_an_unreadable_file_is_left_alone_and_docker_still_starts(self):
        self.link("enp1s0", 1400, physical=True)
        self.daemon.write_text("{not json")
        result = subprocess.run([sys.executable, "-I", str(FIT), "--daemon-json", str(self.daemon),
                                 "--sys-class-net", str(self.net)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0)
        self.assertIn("unchanged", result.stderr)
        self.assertEqual(self.daemon.read_text(), "{not json")


class UnitTests(unittest.TestCase):
    def test_it_runs_between_the_workload_prepare_step_and_docker(self):
        unit = UNIT.read_text()
        self.assertIn("After=general-purpose-oci-workload-prepare.service", unit.splitlines())
        self.assertIn("Before=docker.service", unit.splitlines())
        self.assertIn("ExecStart=/usr/lib/confai/general-purpose-docker-mtu", unit)
        dropin = DOCKER_DROPIN.read_text()
        self.assertIn("general-purpose-docker-mtu.service", [w for line in dropin.splitlines()
                      if line.startswith("Wants=") for w in line[6:].split()])
        self.assertIn("enable general-purpose-docker-mtu.service", PRESET.read_text().splitlines())
        self.assertTrue(FIT.stat().st_mode & 0o111)


if __name__ == "__main__":
    unittest.main()
