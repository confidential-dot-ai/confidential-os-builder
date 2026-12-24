#!/usr/bin/env python3
"""Boot systemd with the general-purpose user-data units and run
confos-user-data against real LUKS2 and plaintext disks.

systemd runs as PID 1 in a container, with the shipped drop-ins, OCI-workload
units and otelcol unit around stub container runtimes. The user-data disk is
a loop device over a sparse file. confos-user-data finds the disk by its
serial in /sys/block, so a tmpfs over /sys/block shows the loop device with a
SCSI unit serial page, as virtio-scsi gives it, a virtio-blk serial file, or
no serial. The disks are attached before sysinit.target, as the kernel does.
A seccomp rule takes AF_ALG away, as the image kernel has no userspace crypto
API, so cryptsetup must work without it.

Loop and device-mapper devices are global to the host: each case detaches
what it made. The container is not privileged; it gets the loop and
device-mapper devices and CAP_SYS_ADMIN for mount and dm ioctls.
"""

import contextlib
import json
from pathlib import Path
import os
import re
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
PROFILES = ROOT / "mkosi/base/mkosi.profiles"
EXTRA = PROFILES / "general-purpose/mkosi.extra"
OTELCOL = PROFILES / "observability/mkosi.extra/etc/systemd/system/otelcol.service"
IMAGE = "confos-user-data-test"
# ubuntu:26.04, the release the images are built from.
BASE = "ubuntu@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db"
DOCKERFILE = f"""FROM {BASE}
RUN apt-get update -qq \\
 && apt-get install -y -qq --no-install-recommends systemd cryptsetup-bin e2fsprogs jq python3 util-linux >/dev/null \\
 && rm -rf /var/lib/apt/lists/*
"""
FAKE_BLOCK = "/run/fake-sys-block"
# The layout confos-user-data init pins.
LAYOUT = "--cipher aes-xts-plain64 --key-size 512 --sector-size 4096 --offset 32768"
# What a host can do to a header without the key: move the data offset and the
# IV together, which shifts the plaintext, and fix the header checksums.
SHIFT_HEADER = """
import hashlib, json, sys
with open(sys.argv[1], "r+b") as disk:
    for start in (0, 16384):
        disk.seek(start)
        header = bytearray(disk.read(16384))
        area = json.loads(header[4096:].rstrip(b"\\0"))
        area["segments"]["0"].update(offset=str((16 << 20) + (1 << 20)), iv_tweak="2048")
        header[4096:] = json.dumps(area, separators=(",", ":")).encode().ljust(12288, b"\\0")
        header[448:512] = bytes(64)
        header[448:480] = hashlib.sha256(header).digest()
        disk.seek(start)
        disk.write(header)
"""
MOUNT_UNIT = "general-purpose-user-data.service"
PLAINTEXT = "mkfs.ext4 -q -L user-data"
# One Linux partition from sector 2048, beside the filesystem's own superblock.
WRITE_MBR = """
import struct, sys
with open(sys.argv[1], "r+b") as disk:
    disk.seek(446)
    disk.write(struct.pack("<B3sB3sII", 0, bytes(3), 0x83, bytes(3), 2048, 8192) + bytes(48) + b"\\x55\\xaa")
"""
RUNTIME = ("containerd.service", "docker.socket", "docker.service", "otelcol.service")
OCI_SCRATCH = "/run/general-purpose-oci-workload/scratch"
WORKLOAD = 'ghcr.io/stefanprodan/podinfo@sha256:' + "a" * 64
# What container-runtime-check asks of Docker. The stub containerd below makes
# the real socket.
DOCKER_INFO = '{"MemoryLimit":true,"SwapLimit":true,"CpuCfsQuota":true,"PidsLimit":true}'
AF_ALG = 38
EAFNOSUPPORT = 97
# Stands in for the docker CLI in otelcol.service. /run/fake-docker/mode is how
# far the collector's container got when the unit stops, as Docker 29 behaves:
# pulling (docker stop fails, the CLI exits 143 on SIGTERM), created (docker
# stop does nothing and the forwarded SIGTERM is lost), starting (PID 1 ignores
# SIGTERM, so it is killed: 137) or go-start (Go exits 2 on SIGTERM).
FAKE_DOCKER = """#!/bin/bash
state=/run/fake-docker
mode=$(cat $state/mode 2>/dev/null || echo running)
case $1 in
run)
    mkdir -p $state
    rm -f $state/exit
    if [[ $mode == pulling ]]; then trap 'exit 143' TERM; else trap '' TERM; fi
    touch $state/running
    until [[ -e $state/exit ]]; do sleep 0.1; done
    exit "$(cat $state/exit)" ;;
stop)
    case $mode in
    pulling) echo "Error response from daemon: No such container: $4" >&2; exit 1 ;;
    created) echo starting > $state/mode ;;
    starting) echo 137 > $state/exit ;;
    go-start) echo 2 > $state/exit ;;
    *) echo 0 > $state/exit ;;
    esac ;;
esac
"""
# Stands in for the initrd with a confai-scratch disk: a plain dm-crypt
# mapping named scratch, formatted ext4 and mounted under the state overlays.
STAGE_SCRATCH = """#!/bin/sh
set -e
device=$(losetup -f)
test -b $device || mknod $device b 7 ${device#/dev/loop}
losetup $device /disk/scratch.raw
echo $device > /run/scratch-loop
cryptsetup open --batch-mode --type plain --cipher aes-xts-plain64 --key-size 512 \\
    --key-file /dev/urandom --keyfile-size 64 $device scratch
mkfs.ext4 -q /dev/mapper/scratch
mkdir -p /state
mount /dev/mapper/scratch /state
"""


def docker(*args, **kwargs):
    return subprocess.run(["docker", *args], capture_output=True, **kwargs)


def device_major(name):
    for line in Path("/proc/devices").read_text().splitlines():
        fields = line.split()
        if len(fields) == 2 and fields[1] == name:
            return fields[0]
    raise unittest.SkipTest(f"the kernel has no {name} driver")


def mapped(sys_block=Path("/sys/block")):
    """The names of the host's device-mapper devices, which every container shares."""
    names = set()
    for block in sys_block.glob("dm-*"):
        # Another run may close its device between the glob and the read.
        with contextlib.suppress(OSError):
            names.add((block / "dm/name").read_text().strip())
    return names


def strip_exec(text, command="/bin/sleep infinity"):
    """The unit with its commands replaced by one stub command."""
    lines = [line for line in text.splitlines() if not re.match(r"Exec(Start|StartPre|Stop)=", line)]
    service = lines.index("[Service]")
    lines.insert(service + 1, f"ExecStart={command}")
    return "\n".join(lines) + "\n"


class MappedTests(unittest.TestCase):
    def test_skips_a_device_that_disappears(self):
        with tempfile.TemporaryDirectory() as tmp:
            sys_block = Path(tmp)
            (sys_block / "dm-0/dm").mkdir(parents=True)
            (sys_block / "dm-0/dm/name").write_text("user-data\n")
            (sys_block / "dm-1").mkdir()
            self.assertEqual({"user-data"}, mapped(sys_block))


class UserDataTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not shutil.which("docker") or docker("info").returncode:
            raise unittest.SkipTest("needs a running Docker daemon")
        if not Path("/dev/loop-control").exists():
            raise unittest.SkipTest("needs loop devices")
        cls.majors = (device_major("loop"), device_major("device-mapper"))
        build = docker("build", "-q", "-t", IMAGE, "-", input=DOCKERFILE.encode())
        if build.returncode:
            raise RuntimeError(build.stderr.decode())
        cls.tmp = tempfile.TemporaryDirectory()
        cls.seccomp = Path(cls.tmp.name) / "seccomp.json"
        cls.seccomp.write_text(json.dumps({"defaultAction": "SCMP_ACT_ALLOW", "syscalls": [{
            "names": ["socket"], "action": "SCMP_ACT_ERRNO", "errnoRet": EAFNOSUPPORT,
            "args": [{"index": 0, "value": AF_ALG, "op": "SCMP_CMP_EQ"}]}]}))

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.disk = self.dir / "disk"
        self.disk.mkdir()
        self.key = os.urandom(64)
        self.loops = {}
        self.scratch = False

    def rootfs(self, workload):
        root = self.dir / "rootfs"
        if root.exists():
            shutil.rmtree(root)
        system = root / "etc/systemd/system"
        system.mkdir(parents=True)

        def enable(target, name):
            wants = system / f"{target}.wants"
            wants.mkdir(exist_ok=True)
            (wants / name).symlink_to(f"../{name}")

        (system / "containerd.service").write_text(
            "[Service]\nRuntimeDirectory=containerd\nExecStart=/bin/sleep infinity\n"
            "ExecStartPre=/usr/bin/python3 -c "
            "\"import socket; socket.socket(socket.AF_UNIX).bind('/run/containerd/containerd.sock')\"\n")
        (system / "docker.socket").write_text("[Socket]\nListenStream=/run/docker.sock\n")
        # Docker stops its containers through containerd, so it has to stop first.
        (system / "docker.service").write_text(
            # Docker's own unit limits starts as this does.
            "[Unit]\nRequires=docker.socket\nAfter=docker.socket\nStartLimitBurst=3\nStartLimitIntervalSec=60\n"
            "[Service]\nExecStart=/bin/sleep infinity\n"
            "ExecStop=-/bin/sh -c 'systemctl is-active -q containerd.service && touch /run/docker-stopped-first'\n")
        for unit in ("containerd.service", "docker.service", "docker.socket"):
            shutil.copytree(EXTRA / f"etc/systemd/system/{unit}.d", system / f"{unit}.d")
        shutil.copy2(OTELCOL, system / "otelcol.service")
        (root / "usr/bin").mkdir(parents=True)
        (root / "usr/bin/docker").write_text(FAKE_DOCKER)
        (root / "usr/bin/docker").chmod(0o755)
        units = EXTRA / "usr/lib/systemd/system"
        (system / "general-purpose-oci-workload-prepare.service").write_text(
            (units / "general-purpose-oci-workload-prepare.service").read_text())
        (system / "general-purpose-oci-workload.service").write_text(
            strip_exec((units / "general-purpose-oci-workload.service").read_text(), "/bin/true"))
        (system / MOUNT_UNIT).write_text((units / MOUNT_UNIT).read_text())
        (system / "disks-attached.service").write_text(
            "[Unit]\nDefaultDependencies=no\nBefore=sysinit.target\n[Service]\nType=oneshot\n"
            "ExecStart=/bin/sh -c 'until test -e /run/disks-attached; do sleep 0.1; done'\n")
        # Stands in for the initrd, which stages the launch-bound bundle.
        (system / "stage-pubkey.service").write_text(
            "[Unit]\nDefaultDependencies=no\nConditionPathExists=/pubkey\n"
            "Before=general-purpose-oci-workload-prepare.service\n"
            "[Service]\nType=oneshot\nExecStart=/bin/sh -c 'mkdir -p /run/confai && cp /pubkey /run/confai/operator-pubkey'\n")
        # As the presets enable them.
        for target, name in (("multi-user.target", "containerd.service"), ("multi-user.target", "docker.service"),
                             ("sockets.target", "docker.socket"), ("docker.service", "otelcol.service"),
                             ("multi-user.target", "general-purpose-oci-workload-prepare.service"),
                             ("multi-user.target", "general-purpose-oci-workload.service"),
                             ("multi-user.target", MOUNT_UNIT),
                             ("sysinit.target", "disks-attached.service"),
                             ("sysinit.target", "stage-pubkey.service")):
            enable(target, name)
        (system / "default.target").symlink_to("/usr/lib/systemd/system/multi-user.target")
        for masked in ("systemd-modules-load.service", "systemd-udevd.service", "systemd-udev-trigger.service",
                       "systemd-sysctl.service", "systemd-remount-fs.service", "console-getty.service"):
            (system / masked).symlink_to("/dev/null")
        for path in ("usr/local/bin/confos-user-data", "usr/local/bin/container-runtime-check",
                     "usr/lib/confai/general-purpose-oci-workload", "etc/docker/daemon.json", "etc/containerd/config.toml"):
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(EXTRA / path, root / path)
        for path, script in (("usr/local/bin/docker", f"echo '{DOCKER_INFO}'"), ("usr/bin/runc", "exit 0")):
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(f"#!/bin/sh\n{script}\n")
            (root / path).chmod(0o755)
        (root / "etc/confos/observability").mkdir(parents=True)
        (root / "etc/confos/observability/otelcol.yaml").write_text("")
        (root / "var/lib/user-data").mkdir(parents=True)
        if self.scratch:
            (root / "usr/local/sbin").mkdir(parents=True)
            (root / "usr/local/sbin/stage-scratch").write_text(STAGE_SCRATCH)
            (root / "usr/local/sbin/stage-scratch").chmod(0o755)
            (system / "stage-scratch.service").write_text(
                "[Unit]\nDefaultDependencies=no\nBefore=general-purpose-oci-workload-prepare.service\n"
                "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/usr/local/sbin/stage-scratch\n")
            enable("sysinit.target", "stage-scratch.service")
        if workload:
            (root / "pubkey").write_text("# confos-oci-workload/v1 " + json.dumps({"image": WORKLOAD}) + "\n")
        return root

    def boot(self, workload=False, disks=(("user-data.raw", "scsi", None),), scratch=False):
        """Start a container, attach each (file, bus, command that formats it) and wait for the boot to finish."""
        self.scratch = scratch
        # Another run's mapping of the same name would be taken for this one's.
        deadline = time.monotonic() + 300
        while busy := {"user-data", "scratch"} & mapped():
            if time.monotonic() > deadline:
                self.fail(f"another run still maps {busy}")
            time.sleep(1)
        loop, dm = self.majors
        container = docker(
            "create", "--cap-add", "SYS_ADMIN", "--security-opt", f"seccomp={self.seccomp}",
            "--security-opt", "apparmor=unconfined", "--cgroupns=host", "-v", "/sys/fs/cgroup:/sys/fs/cgroup:rw",
            "--tmpfs", "/run", "--tmpfs", "/run/lock", "--tmpfs", "/tmp",
            "--device", "/dev/loop-control", "--device", "/dev/mapper/control",
            "--device-cgroup-rule", f"b {loop}:* rwm", "--device-cgroup-rule", f"b {dm}:* rwm",
            "-v", f"{self.disk}:/disk", IMAGE, "/lib/systemd/systemd").stdout.decode().strip()
        self.assertTrue(container)
        self.addCleanup(self.poweroff, container)
        self.assertEqual(0, docker("cp", f"{self.rootfs(workload)}/.", f"{container}:/").returncode)
        self.assertEqual(0, docker("start", container).returncode)
        self.container = container
        self.loops[container] = []
        self.sh(f"mkdir -p {FAKE_BLOCK} && mount --bind {FAKE_BLOCK} /sys/block")
        if scratch:
            # stage-scratch picks a free loop device too.
            self.sh("until test -e /run/scratch-loop; do sleep 0.1; done", timeout=60)
        devices = [self.attach(*disk) for disk in disks]
        self.device = devices[0] if devices else None
        self.sh("touch /run/disks-attached")
        result = self.sh("until test -S /run/systemd/private; do sleep 0.2; done; systemctl is-system-running --wait",
                         check=False, timeout=120)
        self.assertEqual("running", result.stdout.strip(), result.stderr + self.sh(
            "systemctl --failed --no-legend", check=False).stdout + docker("logs", container).stderr.decode()[-2000:])
        self.assert_no_ordering_cycle()
        return container

    def assert_no_ordering_cycle(self):
        verify = self.sh("systemd-analyze verify --man=no default.target 2>&1", check=False).stdout
        self.assertNotIn("ordering cycle", verify)

    def attach(self, name, bus, make=None):
        """Attach /disk/<name> as a loop device that sysfs shows with serial user-data, or without one if bus is None."""
        if not (self.disk / name).exists():
            self.sh(f"truncate -s 256M /disk/{name}")
            if make:
                self.sh(f"{make} /disk/{name}")
        # The container's /dev holds no node for a loop device the host
        # has not used yet.
        device = self.sh(
            "device=$(losetup -f | cut -d' ' -f1) && { test -b $device || mknod $device b 7 ${device#/dev/loop}; } "
            f"&& losetup --show $device /disk/{name}").stdout.strip()
        self.loops[self.container].append(device)
        entry = f"{FAKE_BLOCK}/{device.removeprefix('/dev/')}"
        if bus == "scsi":
            # Header, then the serial padded as QEMU may pad it.
            self.sh(f"mkdir -p {entry}/device && printf '\\0\\200\\0\\012user-data ' > {entry}/device/vpd_pg80")
        elif bus == "virtio":
            self.sh(f"mkdir -p {entry}/device && echo user-data > {entry}/serial")
        else:
            self.sh(f"mkdir -p {entry}/device")
        return device

    def hide(self, device):
        """Take a device out of sysfs, as an unplugged disk."""
        self.sh(f"rm -r {FAKE_BLOCK}/{device.removeprefix('/dev/')}")

    def poweroff(self, container=None):
        """Remove the container, first detaching the host-global devices it made."""
        container = container or self.container
        if container in self.loops:
            devices = " ".join(self.loops.pop(container))
            self.sh(f"umount /var/lib/user-data; cryptsetup close user-data; umount /sys/block; losetup -d {devices}; "
                    # The boot may still be mounting it when a test fails early.
                    "if test -e /run/scratch-loop; then for i in $(seq 20); do "
                    "awk '$(NF-1) == \"/dev/mapper/scratch\" {print $5}' /proc/self/mountinfo | xargs -r umount; "
                    "{ ! test -e /dev/mapper/scratch || cryptsetup close scratch; } && break; sleep 0.5; done; "
                    "losetup -d $(cat /run/scratch-loop); fi",
                    check=False, container=container)
        docker("rm", "-f", container)

    def sh(self, script, check=True, stdin=b"", timeout=300, container=None):
        result = docker("exec", "-i", container or self.container, "bash", "-c", script,
                        input=stdin, timeout=timeout)
        result.stdout, result.stderr = result.stdout.decode(), result.stderr.decode()
        if check:
            self.assertEqual(0, result.returncode, f"{script}: {result.stderr}")
        return result

    def tool(self, *args, key=None):
        return self.sh("confos-user-data " + " ".join(args), check=False, stdin=key if key is not None else b"")

    def succeeds(self, result):
        self.assertEqual(0, result.returncode, result.stderr)

    def status(self):
        return self.sh("confos-user-data status").stdout.strip()

    def active(self, units):
        result = self.sh("systemctl is-active " + " ".join(units), check=False)
        return dict(zip(units, result.stdout.split()))

    def assert_runtime(self, state):
        self.assertEqual({unit: state for unit in RUNTIME}, self.active(RUNTIME))
        self.assertEqual("", self.sh("systemctl --failed --no-legend").stdout.strip())

    def mounts(self, target):
        """Root, type and source of every mount on target, stacked ones included."""
        return self.sh(f"awk '$5 == \"{target}\" {{print $4, $(NF-2), $(NF-1)}}' /proc/self/mountinfo").stdout.splitlines()

    def assert_prepare_reruns(self):
        """A second run of the prepare step mounts nothing more and keeps containerd's data."""
        mounted = self.mounts(OCI_SCRATCH)
        self.sh(f"touch {OCI_SCRATCH}/kept")
        self.sh("systemctl restart general-purpose-oci-workload-prepare.service docker.service")
        self.assertEqual(mounted, self.mounts(OCI_SCRATCH))
        self.sh(f"test -e {OCI_SCRATCH}/kept")
        self.assert_runtime("active")

    def assert_not_mounted(self):
        self.assertNotEqual(0, self.sh("test -b /dev/mapper/user-data", check=False).returncode)
        self.assertNotEqual(0, self.sh("mountpoint -q /var/lib/user-data", check=False).returncode)
        self.assert_runtime("inactive")

    def assert_plaintext(self, device):
        self.assertEqual("plaintext", self.status())
        self.assertEqual(device, self.sh("findmnt -n -o SOURCE /var/lib/user-data").stdout.strip())
        for args in (("init",), ("init", "--wipe"), ("unlock",), ("lock",)):
            refused = self.tool(*args, key=self.key)
            self.assertNotEqual(0, refused.returncode, args)
            self.assertIn("the disk is plaintext and mounted by the image itself", refused.stderr)
            self.assertEqual(1, len(refused.stderr.splitlines()), refused.stderr)

    def runtime_check(self):
        return self.sh("container-runtime-check", check=False)

    def test_locked_boot_init_unlock_lock_and_reboot(self):
        self.boot()
        self.assert_runtime("inactive")
        self.assertNotEqual(0, self.sh("test -e /run/docker.sock", check=False).returncode)
        no_af_alg = self.sh("python3 -c 'import socket; socket.socket(38, socket.SOCK_SEQPACKET)'", check=False)
        self.assertIn("Address family not supported", no_af_alg.stderr)
        self.assertEqual("uninitialised", self.status())

        self.assertNotEqual(0, self.tool("unlock", key=self.key).returncode)
        short = self.tool("init", key=b"x" * 31)
        self.assertNotEqual(0, short.returncode)
        self.assertIn("32 to 4096 bytes", short.stderr)
        self.assertNotEqual(0, self.tool("init", key=b"").returncode)
        self.assertEqual("uninitialised", self.status())

        result = self.tool("init", key=self.key)
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual("unlocked", self.status())
        self.assertEqual("/dev/mapper/user-data", self.sh("findmnt -n -o SOURCE /var/lib/user-data").stdout.strip())
        self.assert_runtime("active")
        self.assertEqual("running", self.sh("systemctl is-system-running").stdout.strip())
        self.succeeds(self.runtime_check())
        self.assertEqual("", self.sh("ls /run | grep confos-user-data || true").stdout.strip(), "the key must not outlive the command")
        dump = json.loads(self.sh(f"cryptsetup luksDump --dump-json-metadata {self.device}").stdout)
        self.assertEqual("aes-xts-plain64", dump["segments"]["0"]["encryption"])
        self.assertEqual(64, dump["keyslots"]["0"]["key_size"])
        self.assertEqual("argon2id", dump["keyslots"]["0"]["kdf"]["type"])
        self.sh("echo kept > /var/lib/user-data/file")
        # otelcol follows Docker through a restart, as after a crash.
        self.sh("systemctl restart docker.service")
        self.assert_runtime("active")
        # An unlock of an unlocked disk brings a stopped runtime back.
        self.sh("systemctl stop docker.socket containerd.service")
        self.succeeds(self.tool("unlock"))
        self.assert_runtime("active")
        self.sh("rm -f /run/docker-stopped-first")
        self.assertNotEqual(0, self.tool("init", "--wipe", key=self.key).returncode)

        self.succeeds(self.tool("lock"))
        self.assertEqual("locked", self.status())
        self.assert_runtime("inactive")
        self.assertEqual(0, self.sh("test -e /run/docker-stopped-first", check=False).returncode,
                         "lock stopped containerd before Docker")
        refused = self.tool("init", key=self.key)
        self.assertNotEqual(0, refused.returncode)
        self.assertIn("--wipe", refused.stderr)

        wrong = self.tool("unlock", key=os.urandom(64))
        self.assertNotEqual(0, wrong.returncode)
        self.assertIn("wrong key", wrong.stderr)
        self.assertEqual("locked", self.status())
        self.assert_runtime("inactive")
        self.assertNotEqual(0, self.tool("unlock", key=self.key + b"\n").returncode)

        self.succeeds(self.tool("unlock", key=self.key))
        self.assertEqual("kept\n", self.sh("cat /var/lib/user-data/file").stdout)
        self.assert_runtime("active")
        self.succeeds(self.tool("lock"))
        self.poweroff()

        # A fresh boot over the same disk: nothing survives but the disk.
        self.boot()
        self.assert_runtime("inactive")
        self.assertEqual("locked", self.status())
        check = self.runtime_check()
        self.assertNotEqual(0, check.returncode)
        self.assertIn("user-data is not unlocked (locked)", check.stderr)
        self.succeeds(self.tool("unlock", key=self.key))
        self.assertEqual("kept\n", self.sh("cat /var/lib/user-data/file").stdout)
        self.assert_runtime("active")

        # The documented header backup: the key alone does not open the disk.
        self.sh("cryptsetup luksHeaderBackup \"$(cryptsetup status user-data | awk '$1 == \"device:\" { print $2 }')\" "
                "--header-backup-file /run/user-data.header")
        self.succeeds(self.tool("lock"))
        self.sh(f"dd if=/dev/zero of={self.device} bs=1M count=16 conv=fsync status=none")
        self.assertEqual("uninitialised", self.status())
        self.assertNotEqual(0, self.tool("unlock", key=self.key).returncode)
        self.sh(f"cryptsetup luksHeaderRestore -q {self.device} --header-backup-file /run/user-data.header")
        self.succeeds(self.tool("unlock", key=self.key))
        self.assertEqual("kept\n", self.sh("cat /var/lib/user-data/file").stdout)

    def unlock_collector(self):
        """Unlock, then wait for otelcol's docker run, which starts after unlock returns."""
        self.sh("rm -f /run/fake-docker/running")
        self.succeeds(self.tool("unlock", key=self.key))
        self.sh("until test -e /run/fake-docker/running; do sleep 0.1; done", timeout=60)

    def test_lock_right_after_unlock_leaves_no_failed_unit(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        self.succeeds(self.tool("lock"))
        for mode in ("pulling", "created", "starting", "go-start"):
            with self.subTest(mode):
                self.sh(f"mkdir -p /run/fake-docker && echo {mode} > /run/fake-docker/mode")
                self.unlock_collector()
                self.succeeds(self.tool("lock"))
                self.assertEqual("locked", self.status())
                self.assert_runtime("inactive")
                self.sh("rm /run/fake-docker/mode; systemctl reset-failed")
        # A collector that exits 2 on its own still restarts.
        self.unlock_collector()
        self.sh("echo 2 > /run/fake-docker/exit; "
                "until [ $(systemctl show -P NRestarts otelcol.service) = 1 ] && systemctl is-active -q otelcol.service; "
                "do sleep 0.5; done", timeout=60)
        self.assert_runtime("active")

    def test_unlocks_again_within_docker_start_limit(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        for attempt in range(4):
            with self.subTest(attempt=attempt):
                self.succeeds(self.tool("lock"))
                self.succeeds(self.tool("unlock", key=self.key))
                self.assert_runtime("active")

    def test_never_mounts_what_it_did_not_format(self):
        self.boot()
        cases = {
            "ext4 with another label": (f"mkfs.ext4 -q -L data {self.device}", "neither a LUKS2 header"),
            "ext2 with the label": (f"mkfs.ext2 -q -L user-data {self.device}", "neither a LUKS2 header"),
            "partition table": (f"{PLAINTEXT} {self.device} && python3 -c '{WRITE_MBR}' {self.device}",
                                "neither a LUKS2 header"),
            "LUKS1": (f"cryptsetup luksFormat -q --type luks1 --pbkdf-force-iterations 1000 --key-file /tmp/key {self.device}",
                      "neither a LUKS2 header"),
            # Opened with the right key, this would map the disk as plaintext.
            "null cipher": (f"cryptsetup luksFormat -q --type luks2 --cipher cipher_null-ecb --key-size 0 "
                            f"--pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /tmp/key {self.device}",
                            "refusing a LUKS2 header"),
            "discards": (f"cryptsetup luksFormat -q --type luks2 {LAYOUT} "
                          f"--pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /tmp/key {self.device} && "
                          f"cryptsetup open --allow-discards --persistent --key-file /tmp/key {self.device} t && cryptsetup close t",
                          "refusing a LUKS2 header"),
            "shifted data": (f"cryptsetup luksFormat -q --type luks2 {LAYOUT} "
                             f"--pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /tmp/key {self.device} && "
                             f"python3 -c '{SHIFT_HEADER}' {self.device} && "
                             # The key still opens it.
                             f"cryptsetup open --test-passphrase --key-file /tmp/key {self.device} && "
                             f"cryptsetup luksDump {self.device} | grep -q 'offset: 17825792'",
                             "refusing a LUKS2 header"),
            "aes-cbc": (f"cryptsetup luksFormat -q --type luks2 --cipher aes-cbc-essiv:sha256 --key-size 256 "
                        f"--pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /tmp/key {self.device}",
                        "refusing a LUKS2 header"),
        }
        for name, (make, refusal) in cases.items():
            with self.subTest(name):
                self.sh(f"wipefs -qa {self.device}; dd if=/dev/zero of={self.device} bs=1M count=17 status=none; "
                        f"head -c 64 /dev/urandom > /tmp/key; {make} && cp /tmp/key /tmp/disk-key")
                result = self.sh("confos-user-data unlock < /tmp/disk-key", check=False)
                self.assertNotEqual(0, result.returncode)
                self.assertIn(refusal, result.stderr)
                self.assertNotEqual(0, self.sh("confos-user-data init < /tmp/disk-key", check=False).returncode)
                # More starts than systemd's rate limit allows.
                self.sh(f"systemctl reset-failed {MOUNT_UNIT}; systemctl start {MOUNT_UNIT}")
                self.assert_not_mounted()
        self.assertEqual(0, self.sh("confos-user-data init --wipe < /tmp/disk-key", check=False).returncode)
        self.assertEqual("unlocked", self.status())

    def test_finds_the_disk_on_either_bus_and_refuses_two(self):
        self.boot(disks=())
        self.assertEqual("absent", self.status())
        self.assert_runtime("inactive")
        self.attach("blk.raw", "virtio")
        self.succeeds(self.tool("init", key=self.key))
        self.succeeds(self.tool("lock"))
        self.attach("scsi.raw", "scsi")
        for args in (("status",), ("unlock",)):
            result = self.tool(*args, key=self.key)
            self.assertNotEqual(0, result.returncode)
            self.assertIn("more than one disk has serial user-data", result.stderr)
        self.assert_not_mounted()

    def test_a_plaintext_disk_is_mounted_at_every_boot(self):
        for bus in (None, "scsi", "virtio"):
            with self.subTest(bus=bus):
                name = f"{bus}.raw"
                for boot in range(2):
                    self.boot(disks=((name, bus, PLAINTEXT),))
                    self.assert_runtime("active")
                    self.assert_plaintext(self.device)
                    check = self.runtime_check()
                    self.succeeds(check)
                    self.assertIn("plaintext user-data", check.stdout)
                    self.sh("echo kept > /var/lib/user-data/file" if boot == 0 else "grep -qx kept /var/lib/user-data/file")
                    self.sh(f"systemctl start {MOUNT_UNIT}")
                    self.assert_runtime("active")
                    self.poweroff()

    def test_a_mounted_plaintext_disk_shows_after_the_host_swaps_it(self):
        self.boot(disks=(("plain.raw", None, PLAINTEXT),))
        self.hide(self.device)
        self.assert_plaintext(self.device)
        self.attach("blank.raw", "scsi")
        self.assert_plaintext(self.device)

    def test_boot_leaves_every_other_disk_alone(self):
        luks = f"head -c 64 /dev/urandom > /tmp/key; cryptsetup luksFormat -q --type luks2 {LAYOUT} --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file /tmp/key"
        for state, make in (("uninitialised", None), ("locked", luks), ("foreign", "mkfs.ext4 -q -L data")):
            with self.subTest(state):
                self.boot(disks=((f"{state}.raw", "scsi", make),))
                self.assertEqual(state, self.status())
                self.assert_not_mounted()
                self.poweroff()

    def test_boot_refuses_two_candidates(self):
        for name, disks in {
            "two labels": (("a.raw", None, PLAINTEXT), ("b.raw", None, PLAINTEXT)),
            "label and blank serial": (("a.raw", None, PLAINTEXT), ("blank.raw", "scsi", None)),
            "two serials": (("blank.raw", "scsi", None), ("blank2.raw", "virtio", None)),
        }.items():
            with self.subTest(name):
                self.boot(disks=disks)
                self.assert_not_mounted()
                self.assertIn("more than one disk", self.sh(f"journalctl -u {MOUNT_UNIT}").stdout)
                for args in (("status",), ("init", "--wipe"), ("unlock",), ("lock",)):
                    refused = self.tool(*args, key=self.key)
                    self.assertNotEqual(0, refused.returncode, args)
                    self.assertIn("more than one disk", refused.stderr)
                self.poweroff()

    def test_a_plaintext_disk_attached_after_boot_waits_for_a_start_by_hand(self):
        self.boot(disks=())
        self.assert_runtime("inactive")
        device = self.attach("late.raw", None, PLAINTEXT)
        self.assertEqual("plaintext", self.status())
        self.assert_not_mounted()
        self.sh(f"systemctl start {MOUNT_UNIT}")
        self.sh("timeout 60 sh -c 'until systemctl is-active -q otelcol.service; do sleep 0.2; done'")
        self.assert_runtime("active")
        self.assert_plaintext(device)

    def test_the_tenants_own_use_of_the_label_is_not_a_candidate(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        self.sh("e2label /dev/mapper/user-data user-data")
        loop = self.attach("loop.raw", None, PLAINTEXT)
        self.sh(f"rmdir {FAKE_BLOCK}/{loop.removeprefix('/dev/')}/device; mkdir {FAKE_BLOCK}/mapper")
        self.assertEqual("unlocked", self.status())

    def test_workload_mounts_a_plaintext_disk_and_keeps_the_runtime_on_scratch(self):
        self.boot(workload=True, disks=(("plain.raw", None, PLAINTEXT),))
        self.assert_runtime("active")
        self.assert_plaintext(self.device)
        self.assertEqual("/var/lib/docker-scratch", json.loads(self.sh("cat /etc/docker/daemon.json").stdout)["data-root"])
        self.assertIn('root = "/run/general-purpose-oci-workload/scratch/containerd"',
                      self.sh("cat /etc/containerd/config.toml").stdout)
        check = self.runtime_check()
        self.succeeds(check)
        self.assertIn("scratch storage", check.stdout)

    def test_workload_runs_with_user_data_absent_or_locked(self):
        for disk in (False, True):
            with self.subTest(disk=disk):
                self.boot(workload=True, disks=(("user-data.raw", "scsi", None),) if disk else ())
                if disk:
                    self.succeeds(self.tool("init", key=self.key))
                    self.succeeds(self.tool("lock"))
                    self.poweroff()
                    self.boot(workload=True)
                    self.assertEqual("locked", self.status())
                else:
                    self.assertEqual("absent", self.status())
                self.assert_runtime("active")
                self.assertEqual("active", self.active(["general-purpose-oci-workload.service"])["general-purpose-oci-workload.service"])
                daemon = json.loads(self.sh("cat /etc/docker/daemon.json").stdout)
                self.assertEqual("/var/lib/docker-scratch", daemon["data-root"])
                self.assertIn(f'root = "{OCI_SCRATCH}/containerd"', self.sh("cat /etc/containerd/config.toml").stdout)
                self.assertEqual([], self.mounts(OCI_SCRATCH))
                self.assert_prepare_reruns()
                self.assertNotEqual(0, self.sh("mountpoint -q /var/lib/user-data", check=False).returncode)
                self.succeeds(self.runtime_check())
                self.sh("systemctl stop containerd.service")
                self.assertNotEqual(0, self.runtime_check().returncode, "the check passed without containerd")
                self.poweroff()

    def test_workload_roots_on_the_scratch_disk_survive_a_rerun(self):
        (self.disk / "scratch.raw").write_bytes(b"")
        os.truncate(self.disk / "scratch.raw", 256 << 20)
        self.boot(workload=True, scratch=True)
        self.assert_runtime("active")
        # A second mount of the initrd's filesystem, which stays mounted.
        for target in (OCI_SCRATCH, "/state"):
            self.assertEqual(["/ ext4 /dev/mapper/scratch"], self.mounts(target))
        self.assert_prepare_reruns()
        self.poweroff()
        self.assertNotIn("scratch", mapped(), "the scratch mapping must not outlive the test")


if __name__ == "__main__":
    unittest.main()
