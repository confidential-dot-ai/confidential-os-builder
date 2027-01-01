#!/usr/bin/python3
"""Boot initrd regressions; run through boot-initrd.sh's disposable chroot."""

import contextlib
import ctypes
import errno
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import stat
import subprocess
import threading
import time
import unittest

TDX_RTMR3 = Path("/sys/devices/virtual/misc/tdx_guest/measurements/rtmr3:sha384")
SNP_KMR0 = Path("/sys/class/misc/sev-guest/measurements/mr0:sha384")
INITRAMFS_RTLOG = Path("/run/confai-rtlog/rtlog.json")
SYSROOT_RTLOG = Path("/sysroot/run/confai-rtlog/rtlog.json")
SYSRQ = Path("/proc/sysrq-trigger")
SWITCH_ROOT = Path("/switch-root-args")
ROOT_HASH = "9f2b" + "0" * 56 + "c104"
OTHER_HASH = "4a10" + "0" * 56 + "88e1"
ROOTFS_EVENT = ("rootfs", f"sha256:{ROOT_HASH}")
LIBC = ctypes.CDLL(None, use_errno=True)
MNT_DETACH = 2
SHIM_FILES = ("/veritysetup-calls", "/mount-calls", "/veritysetup-fails", "/erofs-mount-fails", "/run-move-fails")
BOOT_TIMEOUT_SECONDS = 60
HOSTILE_BASH_ENV = Path("/tmp/hostile-bash-env")
HOSTILE_ENVIRONMENT = {"BASH_FUNC_dd%%": "() { echo dd replaced from the environment; }",
                       "BASH_ENV": str(HOSTILE_BASH_ENV), "SHELLOPTS": "xtrace"}


def root_hash_partition(hex_digest):
    return hex_digest.encode() + bytes(4032)


def event_digest(kind, value):
    return hashlib.sha384(f"confos-rtlog/v1\0{kind}\0{value}".encode()).digest()


def jcs_rtlog(*events):
    document = {"schema": "confos-rtlog/v1",
                "events": [{"kind": kind, "value": value} for kind, value in events]}
    return json.dumps(document, sort_keys=True, separators=(",", ":")).encode()


ROOTFS_WRITES = [(jcs_rtlog(ROOTFS_EVENT), [event_digest(*ROOTFS_EVENT)])]
ROOT_P3 = root_hash_partition(ROOT_HASH)
REJECTED_P3 = "root disk partition 3 is not 64 lowercase hex bytes and 4032 zeros"


def read_or_none(path):
    return path.read_bytes() if path.exists() else None


def detach(mountpoint):
    not_mounted = (errno.EINVAL, errno.ENOENT)
    if LIBC.umount2(mountpoint.encode(), MNT_DETACH) != 0 and ctypes.get_errno() not in not_mounted:
        raise OSError(ctypes.get_errno(), f"umount {mountpoint}")


def power_off_requested():
    return SYSRQ.read_text() == "o\n"


def wait_for_exit_or_power_off(init):
    deadline = time.monotonic() + BOOT_TIMEOUT_SECONDS
    while init.poll() is None and not power_off_requested() and time.monotonic() < deadline:
        time.sleep(0.05)


def run_init(env):
    """Runs the init; kills its session 1 s after it requests power off or the boot timeout ends."""
    init = subprocess.Popen(["/init-under-test"], env=env, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, start_new_session=True)
    wait_for_exit_or_power_off(init)
    if init.poll() is None:
        time.sleep(1)
        os.killpg(init.pid, signal.SIGKILL)
    stdout, _ = init.communicate()
    return subprocess.CompletedProcess(init.args, init.returncode, stdout)


class FakeRegister:
    """An extend node recording the bytes of each open with the journal as it was at that open."""

    def __init__(self, path):
        self.path = path
        self.path.parent.mkdir(parents=True, exist_ok=True)
        os.mkfifo(path)
        self.writes = []
        self.stopping = False
        self.thread = threading.Thread(target=self.serve)
        self.thread.start()

    def serve(self):
        while True:
            # Blocks until the init opens the register, so the journal is read after that open.
            with open(self.path, "rb", buffering=0) as fifo:
                if self.stopping:
                    return
                journal = read_or_none(INITRAMFS_RTLOG)
                chunks = list(iter(lambda: fifo.read(4096), b""))
            self.writes.append((journal, chunks))

    def stop(self):
        self.stopping = True
        while self.thread.is_alive():
            # Fails with ENXIO until the server is back in its blocking open.
            with contextlib.suppress(OSError):
                os.close(os.open(self.path, os.O_WRONLY | os.O_NONBLOCK))
            self.thread.join(0.1)


class BootInitrdTests(unittest.TestCase):
    def setUp(self):
        Path("/proc/cmdline").write_text("console=ttyS0 roothash=measured\n")
        SYSRQ.write_text("")
        Path("/image/run").mkdir(parents=True, exist_ok=True)
        self.registers = []

    def tearDown(self):
        for register in self.registers:
            register.stop()
        detach("/sysroot")
        detach("/run")
        for directory in ("/sysroot", "/run", "/image", "/sys"):
            shutil.rmtree(directory, ignore_errors=True)
        for device in Path("/dev").glob("vd*"):
            device.unlink()
        for record in (*SHIM_FILES, SWITCH_ROOT, "/root-hash-partition", "/rtlog-digest.bin"):
            Path(record).unlink(missing_ok=True)

    def reset(self):
        self.tearDown()
        self.setUp()

    def register(self, path):
        register = FakeRegister(path)
        self.registers.append(register)
        return register

    def attach(self, name, serial, p3=None):
        sysfs = Path("/sys/block", name)
        sysfs.mkdir(parents=True)
        (sysfs / "serial").write_text(f"{serial}\n")
        if p3 is not None:
            Path(f"/dev/{name}1").write_bytes(b"erofs")
            Path(f"/dev/{name}2").write_bytes(b"verity")
            Path(f"/dev/{name}3").write_bytes(p3)

    def boot(self, env=None):
        booted = run_init(env)
        for register in self.registers:
            register.stop()
        return booted

    def observe(self, booted):
        records = (Path("/veritysetup-calls"), Path("/mount-calls"), INITRAMFS_RTLOG, SYSROOT_RTLOG, SWITCH_ROOT, SYSRQ)
        return (booted.returncode, booted.stdout, [read_or_none(path) for path in records],
                [register.writes for register in self.registers])

    def attach_tdx_disks(self):
        self.attach("vda", "", root_hash_partition(OTHER_HASH))
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.attach("vdc", "confai-scratch", root_hash_partition(OTHER_HASH))

    def assert_booted(self, booted):
        self.assertEqual(booted.returncode, 0, booted.stdout)
        self.assertEqual(SYSRQ.read_text(), "")
        self.assertEqual(SWITCH_ROOT.read_text(), "/sysroot\n/sbin/init\n")

    def test_tdx_boot_journals_then_measures_the_root_disk_found_by_serial(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        self.assert_booted(self.boot())
        self.assertEqual(Path("/veritysetup-calls").read_text(),
                         f"open /dev/vdb1 root /dev/vdb2 {ROOT_HASH}\n")
        self.assertEqual(Path("/mount-calls").read_text().splitlines(), [
            "-t proc proc /proc",
            "-t sysfs sysfs /sys",
            "-t devtmpfs devtmpfs /dev",
            "-t tmpfs tmpfs /run -o mode=0755,size=20%,nr_inodes=800k,strictatime,nosuid,nodev",
            "-t erofs -o ro /dev/mapper/root /sysroot",
            "--move /run /sysroot/run",
        ])
        self.assertEqual(SYSROOT_RTLOG.read_bytes(), jcs_rtlog(ROOTFS_EVENT))
        self.assertEqual(stat.S_IMODE(SYSROOT_RTLOG.stat().st_mode), 0o644)
        self.assertEqual(stat.S_IMODE(SYSROOT_RTLOG.parent.stat().st_mode), 0o755)
        self.assertFalse(INITRAMFS_RTLOG.exists())
        self.assertEqual(rtmr3.writes, ROOTFS_WRITES)

    def test_snp_boot_extends_kmr0_with_the_root_disk_on_vda(self):
        kmr0 = self.register(SNP_KMR0)
        self.attach("vda", "confai-rootfs", ROOT_P3)
        self.attach("vdb", "confai-scratch")
        self.assert_booted(self.boot())
        self.assertEqual(Path("/veritysetup-calls").read_text(),
                         f"open /dev/vda1 root /dev/vda2 {ROOT_HASH}\n")
        self.assertEqual(kmr0.writes, ROOTFS_WRITES)

    def test_kernel_command_line_and_environment_do_not_change_the_boot(self):
        HOSTILE_BASH_ENV.write_text("echo BASH_ENV was sourced\n")
        self.addCleanup(HOSTILE_BASH_ENV.unlink)
        observed = []
        for cmdline, env in (
            ("console=ttyS0 roothash=measured\n", None),
            (f"roothash={OTHER_HASH} snp_measurement_registers=off root=/dev/vda1\n",
             {**os.environ, **HOSTILE_ENVIRONMENT}),
        ):
            self.reset()
            Path("/proc/cmdline").write_text(cmdline)
            self.register(TDX_RTMR3)
            self.attach_tdx_disks()
            observed.append(self.observe(self.boot(env)))
        self.assertEqual(observed[1], observed[0])
        self.assertEqual(observed[0][0], 0)

    def assert_powered_off(self, booted, register, expected_writes, partitions, failed_step):
        self.assertEqual(booted.returncode, -signal.SIGKILL)
        self.assertEqual(booted.stdout.splitlines()[-1], f"FATAL: {failed_step}; powering off")
        self.assertEqual(SYSRQ.read_text(), "o\n")
        self.assertFalse(SWITCH_ROOT.exists())
        self.assertEqual(register.writes if register else [], expected_writes)
        for p3 in partitions:
            self.assertNotIn(p3[:16].decode().lower(), booted.stdout.lower())

    def assert_root_disk_not_opened(self):
        self.assertFalse(Path("/veritysetup-calls").exists())
        self.assertFalse(INITRAMFS_RTLOG.exists())
        self.assertFalse(SYSROOT_RTLOG.exists())

    def test_failed_boot_steps_power_off_before_switch_root(self):
        cases = (  # name, p3 of each disk with serial confai-rootfs, shim made to fail, register writes, failed step
            ("no root disk", [], None, [], "no disk with serial confai-rootfs"),
            ("two root disks", [ROOT_P3, ROOT_P3], None, [], "not exactly one disk with serial confai-rootfs"),
            ("p3 of 4,095 bytes", [ROOT_P3[:-1]], None, [], REJECTED_P3),
            ("p3 of 8,192 bytes", [ROOT_P3 + bytes(4096)], None, [], REJECTED_P3),
            ("uppercase hex", [ROOT_P3.upper()], None, [], REJECTED_P3),
            ("63 hex characters", [ROOT_HASH[1:].encode() + bytes(4033)], None, [], REJECTED_P3),
            ("sha256: prefix", [b"sha256:" + ROOT_P3[:-7]], None, [], REJECTED_P3),
            ("nonzero padding byte", [ROOT_P3[:-1] + b"\x01"], None, [], REJECTED_P3),
            ("dm-verity open fails", [ROOT_P3], "/veritysetup-fails", ROOTFS_WRITES, "dm-verity open of the root disk"),
            ("root mount fails", [ROOT_P3], "/erofs-mount-fails", ROOTFS_WRITES, "mount the verity root"),
            ("/run move fails", [ROOT_P3], "/run-move-fails", ROOTFS_WRITES, "move /run into the root"),
        )
        for case, partitions, failing_shim, writes, failed_step in cases:
            with self.subTest(case):
                self.reset()
                rtmr3 = self.register(TDX_RTMR3)
                self.attach("vda", "confai-scratch", ROOT_P3)
                for name, p3 in zip(("vdb", "vdc"), partitions):
                    self.attach(name, "confai-rootfs", p3)
                if failing_shim:
                    Path(failing_shim).touch()
                self.assert_powered_off(self.boot(), rtmr3, writes, [ROOT_P3, *partitions], failed_step)
                if writes == []:
                    self.assert_root_disk_not_opened()

    def test_missing_register_powers_off_before_switch_root(self):
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), None, [], [ROOT_P3], "no writable TDX RTMR[3] or SNP KMR[0]")
        self.assert_root_disk_not_opened()

    def test_register_that_cannot_be_opened_powers_off_before_switch_root(self):
        TDX_RTMR3.mkdir(parents=True)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), None, [], [ROOT_P3], f"extend {TDX_RTMR3} with the rootfs event")
        self.assertFalse(Path("/veritysetup-calls").exists())
        self.assertEqual(INITRAMFS_RTLOG.read_bytes(), jcs_rtlog(ROOTFS_EVENT))

    def test_switch_root_that_cannot_be_executed_powers_off(self):
        shim = Path("/usr/sbin/switch_root")
        self.addCleanup(shim.write_bytes, shim.read_bytes())
        shim.write_bytes(b"\0")
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), rtmr3, ROOTFS_WRITES, [ROOT_P3], "exec switch_root")


if __name__ == "__main__":
    if not Path("/confos-test-root").is_file():
        raise SystemExit("Run tests/boot-initrd.sh; these tests need its isolated root")
    unittest.main(verbosity=2)
