#!/usr/bin/python3
"""Boot initrd regressions; run through boot-initrd.sh's disposable chroot."""

import collections
import contextlib
import ctypes
import errno
import functools
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import signal
import stat
import struct
import subprocess
import threading
import time
import unittest

TDX_RTMR3 = Path("/sys/devices/virtual/misc/tdx_guest/measurements/rtmr3:sha384")
SNP_KMR0 = Path("/sys/class/misc/sev-guest/measurements/mr0:sha384")
REGISTER_THAT_REJECTS_WRITES = Path("/dev/full")
INITRAMFS_RTLOG = Path("/run/confai-rtlog/rtlog.json")
SYSROOT_RTLOG = Path("/sysroot/run/confai-rtlog/rtlog.json")
SYSRQ = Path("/proc/sysrq-trigger")
SWITCH_ROOT = Path("/switch-root-args")
SLEEP_SHIM = Path("/usr/sbin/sleep")
INIT_SLEPT = Path("/init-slept")
VECTORS = Path("/rtlog-vectors.json")
VECTORS_SHA256 = "3d8ba83f78bdb5acc173cdbbb1fc1de8782e327630ef914aaa0625268b29021b"
ROOT_HASH = "9f2b" + "0" * 56 + "c104"
OTHER_HASH = "4a10" + "0" * 56 + "88e1"
ROOTFS_EVENT = ("rootfs", f"sha256:{ROOT_HASH}")
LIBC = ctypes.CDLL(None, use_errno=True)
MNT_DETACH = 2
INOTIFY_IN_OPEN = 0x20
INOTIFY_IN_CLOSE_WRITE = 0x08
INOTIFY_EVENT = struct.Struct("iIII")
SHIM_FILES = ("/veritysetup-calls", "/mount-calls", "/veritysetup-fails", "/run-mount-fails", "/erofs-mount-fails",
              "/run-move-fails", "/scratch-calls", "/scratch-key-size-and-sha256", "/cryptsetup-fails", "/mkfs-fails",
              "/state-mount-fails", "/scratch-key-removal-fails", "/overlay-mount-fails",
              "/vdb-serial-after-veritysetup", "/uname-r-output", "/gpu-modules-tmpfs-fails",
              "/gpu-firmware-tmpfs-fails", "/gpu-modules-copy-fails", "/gpu-firmware-copy-fails",
              "/gpu-modules-bind-fails", "/gpu-firmware-bind-fails", "/gpu-modules-read-only-fails",
              "/gpu-firmware-read-only-fails", "/opkeydata-disks", "/opkeydata-mount-fails",
              "/launch-file-copy-fails", "/launch-files-bind-fails", "/launch-files-read-only-fails",
              "/opkeydata-unmount-fails")
BOOT_TIMEOUT_SECONDS = 60
ROOT_HASH_LEAK_PROBE_CHARS = 16
HOSTILE_BASH_ENV = Path("/tmp/hostile-bash-env")
HOSTILE_ENVIRONMENT = {"BASH_FUNC_dd%%": "() { echo dd replaced from the environment; }",
                       "BASH_ENV": str(HOSTILE_BASH_ENV), "SHELLOPTS": "xtrace"}

RegisterOpen = collections.namedtuple("RegisterOpen", "journal chunks")
Observation = collections.namedtuple("Observation", "returncode stdout records register_writes")


def root_hash_partition(hex_digest):
    return hex_digest.encode() + bytes(4032)


def event_digest(kind, value):
    return hashlib.sha384(f"confos-rtlog/v1\0{kind}\0{value}".encode()).digest()


def extend(register, digest):
    return hashlib.sha384(register + digest).digest()


def jcs_rtlog(*events):
    document = {"schema": "confos-rtlog/v1",
                "events": [{"kind": kind, "value": value} for kind, value in events]}
    return json.dumps(document, sort_keys=True, separators=(",", ":")).encode()


ROOTFS_WRITES = [(jcs_rtlog(ROOTFS_EVENT), [event_digest(*ROOTFS_EVENT)])]
OPKEYDATA_DISKS = Path("/opkeydata-disks")
OPKEYDATA_DISK = "/dev/sr0"
OPKEYDATA_ISO = Path("/opkeydata-iso")
OPKEYDATA_MOUNT = Path("/opkeydata")
INITRAMFS_LAUNCH_FILES = Path("/run/confai")
SYSROOT_LAUNCH_FILES = Path("/sysroot/run/confai")
REQUIRED_LAUNCH_FILES = {
    "trust-anchor.json": b'{"trust anchor":"test"}\n',
    "bootstrap.yaml": b"bootstrap: test\n",
    "bootstrap.yaml.sig": b"test signature\n",
}
LAUNCH_FILE_CAPS = {"trust-anchor.json": 65536, "bootstrap.yaml": 1048576, "bootstrap.yaml.sig": 4096,
                    "etcd.yaml": 65536, "bootstrap-token": 16384}
OPTIONAL_LAUNCH_FILE = {"TA": "etcd.yaml", "worker": "bootstrap-token"}
SECRET_VOLUME_DIRECTORIES = ("..data", "..2027_01_01_00_00_00.000000000")
HOST_SUPPLIED_NAMES = ("unlisted-name", "Trust-Anchor.json", ".hidden-name", "unlisted-directory", ".hidden-directory",
                       "..Data", *SECRET_VOLUME_DIRECTORIES)
LAUNCH_FILE_MOUNTS = [
    f"-t iso9660 -o ro,nodev,nosuid,noexec,norock {OPKEYDATA_DISK} /opkeydata",
    "--bind /run/confai /run/confai",
    "-o remount,bind,ro,nosuid,nodev /run/confai",
]


def trust_anchor_event(data):
    return "trust-anchor", f"sha256:{hashlib.sha256(data).hexdigest()}"


TRUST_ANCHOR_EVENT = trust_anchor_event(REQUIRED_LAUNCH_FILES["trust-anchor.json"])
BOOT_EVENTS = (ROOTFS_EVENT, TRUST_ANCHOR_EVENT)
BOOT_WRITES = [*ROOTFS_WRITES, (jcs_rtlog(*BOOT_EVENTS), [event_digest(*TRUST_ANCHOR_EVENT)])]
ROOT_P3 = root_hash_partition(ROOT_HASH)
REJECTED_P3 = "root disk partition 3 is not 64 lowercase hex bytes and 4032 zeros"
STATE_LISTS = Path("/image/usr/lib/confai/state.d")
BASE_IMAGE_STATE_PATHS = ("var", "home", "root", "tmp")
OWNER_OTHER_THAN_ROOT = (123, 456)
SCRATCH_KEY = Path("/scratch.key")
SCRATCH_CALLS = Path("/scratch-calls")
SCRATCH_KEY_SIZE_AND_SHA256 = Path("/scratch-key-size-and-sha256")
VDB_SERIAL_AFTER_VERITYSETUP = Path("/vdb-serial-after-veritysetup")
NOT_A_DIRECTORY = "a state.d path is not a directory in the root"
MOUNTS_UP_TO_THE_VERITY_ROOT = [
    "-t proc proc /proc",
    "-t sysfs sysfs /sys",
    "-t devtmpfs devtmpfs /dev",
    "-t tmpfs tmpfs /run -o mode=0755,size=20%,nr_inodes=800k,strictatime,nosuid,nodev",
    *LAUNCH_FILE_MOUNTS,
    "-t erofs -o ro /dev/mapper/root /sysroot",
]
UNAME_R_OUTPUT = Path("/uname-r-output")
RUNNING_KERNEL = "6.18.62"
OTHER_KERNEL = "6.18.63"
FIRMWARE_VERSION = "580.95.05"
GPU_OVERLAY = Path("/confai-gpu")
GPU_OVERLAY_MODULES = GPU_OVERLAY / "modules" / RUNNING_KERNEL / "extra"
GPU_OVERLAY_FIRMWARE = GPU_OVERLAY / "firmware" / "nvidia"
GPU_MODULES_MOUNTPOINT = f"usr/lib/modules/{RUNNING_KERNEL}/extra"
GPU_FIRMWARE_MOUNTPOINT = "usr/lib/firmware/nvidia"
GPU_MODULES_TARGET = Path("/sysroot", GPU_MODULES_MOUNTPOINT)
GPU_FIRMWARE_TARGET = Path("/sysroot", GPU_FIRMWARE_MOUNTPOINT)
GPU_FILES = (
    GPU_OVERLAY_MODULES / "nvidia.ko",
    GPU_OVERLAY_MODULES / "nvidia-uvm.ko",
    GPU_OVERLAY_FIRMWARE / FIRMWARE_VERSION / "gsp_ga10x.bin",
    GPU_OVERLAY_FIRMWARE / FIRMWARE_VERSION / "gsp_tu10x.bin",
)
READ_ONLY_NOSUID_NODEV_FLAGS = os.ST_RDONLY | os.ST_NOSUID | os.ST_NODEV


def scratch_calls(disk):
    return [
        "cryptsetup open --batch-mode --type plain --cipher aes-xts-plain64 --key-size 512 "
        f"-d {SCRATCH_KEY} {disk} scratch",
        "mkfs.ext4 -q /dev/mapper/scratch",
    ]


def overlay_mount_call(index, path):
    lower, upper, work = f"/sysroot/{path}", f"/state/{index}/upper", f"/state/{index}/work"
    return f"-t overlay overlay -o lowerdir={lower},upperdir={upper},workdir={work} {lower}"


def overlay_mount_calls(*paths):
    return [overlay_mount_call(index, path) for index, path in enumerate(paths, start=1)]


def gpu_mount_calls(target):
    return [
        f"-t tmpfs -o mode=0755,nosuid,nodev tmpfs {target}",
        f"--bind {target} {target}",
        f"-o remount,bind,ro,nosuid,nodev {target}",
    ]


def gpu_file_contents(name):
    return f"{name} from the GPU overlay\n".encode()


def mounts_up_to_the_state_overlays():
    return [
        *MOUNTS_UP_TO_THE_VERITY_ROOT,
        "-t ext4 /dev/mapper/scratch /state",
        *overlay_mount_calls(*BASE_IMAGE_STATE_PATHS),
    ]


def give_every_gpu_overlay_directory_mode_0755():
    for directory, _, _ in os.walk(GPU_OVERLAY):
        Path(directory).chmod(0o755)


def write_the_gpu_overlay():
    UNAME_R_OUTPUT.write_text(f"{RUNNING_KERNEL}\n")
    for path in GPU_FILES:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(gpu_file_contents(path.name))
        path.chmod(0o644)
    give_every_gpu_overlay_directory_mode_0755()


def add_the_gpu_mountpoints_to_the_root():
    Path("/image", GPU_MODULES_MOUNTPOINT).mkdir(parents=True)
    Path("/image", GPU_FIRMWARE_MOUNTPOINT).mkdir(parents=True)


def remove_the_gpu_overlay():
    if GPU_OVERLAY.is_dir() and not GPU_OVERLAY.is_symlink():
        shutil.rmtree(GPU_OVERLAY)
    else:
        GPU_OVERLAY.unlink(missing_ok=True)


def replace_the_gpu_overlay_with_a_file():
    remove_the_gpu_overlay()
    GPU_OVERLAY.write_bytes(b"")


def replace_the_gpu_overlay_with_a_dangling_symlink():
    remove_the_gpu_overlay()
    GPU_OVERLAY.symlink_to("/nonexistent")


def remove_the_overlay_kernel_release():
    shutil.rmtree(GPU_OVERLAY / "modules" / RUNNING_KERNEL)


def add_a_second_overlay_kernel_release():
    (GPU_OVERLAY / "modules" / OTHER_KERNEL / "extra").mkdir(parents=True)


def build_the_overlay_for_another_kernel():
    (GPU_OVERLAY / "modules" / RUNNING_KERNEL).rename(GPU_OVERLAY / "modules" / OTHER_KERNEL)


def remove_the_overlay_module_directory():
    shutil.rmtree(GPU_OVERLAY_MODULES)


def remove_the_overlay_firmware_directory():
    shutil.rmtree(GPU_OVERLAY_FIRMWARE)


def remove_the_root_module_mountpoint():
    Path("/image", GPU_MODULES_MOUNTPOINT).rmdir()


def remove_the_root_firmware_mountpoint():
    Path("/image", GPU_FIRMWARE_MOUNTPOINT).rmdir()


def modes_and_contents(root):
    """Maps each path under root, root included, to its mode and, for files, its bytes."""
    return {path.relative_to(root): (stat.S_IMODE(path.stat().st_mode), path.read_bytes() if path.is_file() else None)
            for path in (root, *root.rglob("*"))}


def write_the_base_image_state_list(*paths):
    STATE_LISTS.mkdir(parents=True)
    (STATE_LISTS / "00-base.conf").write_text("".join(f"{path}\n" for path in paths))
    for path in paths:
        Path("/image", path).mkdir(parents=True)


def write_a_launch_file(name, data):
    (OPKEYDATA_ISO / name).write_bytes(data)


def adding_a_file_named(name):
    return functools.partial(write_a_launch_file, name, b"not a launch file\n")


def attach_the_opkeydata_disk():
    OPKEYDATA_DISKS.write_text(f"{OPKEYDATA_DISK}\n")


def write_the_opkeydata_iso(files):
    OPKEYDATA_ISO.mkdir()
    for name, data in files.items():
        write_a_launch_file(name, data)
    attach_the_opkeydata_disk()


def add_the_secret_volume_directories():
    for directory in SECRET_VOLUME_DIRECTORIES:
        (OPKEYDATA_ISO / directory / "nested").mkdir(parents=True)
        (OPKEYDATA_ISO / directory / "unlisted-name").write_bytes(b"not a launch file\n")
        (OPKEYDATA_ISO / directory / "trust-anchor.json").write_bytes(b"not the top-level trust anchor\n")


def staged(files):
    """The modes_and_contents of /run/confai holding exactly these launch files; only the bootstrap token is 0600."""
    return {Path("."): (0o755, None),
            **{Path(name): (0o600 if name == "bootstrap-token" else 0o644, data) for name, data in files.items()}}


def become_a_gpu_worker():
    write_the_gpu_overlay()
    add_the_gpu_mountpoints_to_the_root()


ROLES = {"TA": remove_the_gpu_overlay, "worker": become_a_gpu_worker}


def add_an_etcd_yaml_to_a_worker():
    become_a_gpu_worker()
    write_a_launch_file("etcd.yaml", b"etcd: test\n")


def add_a_dot_dot_symlink_to_a_directory():
    (OPKEYDATA_ISO / "..2027_01_01_00_00_00.000000000").mkdir()
    (OPKEYDATA_ISO / "..data").symlink_to("..2027_01_01_00_00_00.000000000")


def adding_a_file_beside_a_directory(file_name, directory_name):
    def add():
        write_a_launch_file(file_name, b"not a directory\n")
        (OPKEYDATA_ISO / directory_name).mkdir()
    return add


def replace_the_trust_anchor_with_a_symlink():
    (OPKEYDATA_ISO / "..data").mkdir()
    (OPKEYDATA_ISO / "trust-anchor.json").rename(OPKEYDATA_ISO / "..data" / "trust-anchor.json")
    (OPKEYDATA_ISO / "trust-anchor.json").symlink_to("..data/trust-anchor.json")


def nest_a_secret_volume_directory_in_an_unlisted_directory():
    (OPKEYDATA_ISO / "unlisted-directory" / "..data").mkdir(parents=True)


def replace_the_trust_anchor_with_a_directory():
    (OPKEYDATA_ISO / "trust-anchor.json").unlink()
    (OPKEYDATA_ISO / "trust-anchor.json").mkdir()


def replace_the_trust_anchor_with_a_fifo():
    (OPKEYDATA_ISO / "trust-anchor.json").unlink()
    os.mkfifo(OPKEYDATA_ISO / "trust-anchor.json")


def files_outside_the_host_usr():
    for directory, subdirectories, files in os.walk("/"):
        if directory == "/":
            subdirectories.remove("usr")
        for name in files:
            path = Path(directory, name)
            if path.is_file() and not path.is_symlink():
                yield path


def remove_the_state_lists():
    shutil.rmtree(STATE_LISTS)


def list_a_missing_path():
    (STATE_LISTS / "50-profile.conf").write_text("opt/missing\n")


def list_a_regular_file():
    Path("/image/etc").mkdir()
    Path("/image/etc/hostname").touch()
    (STATE_LISTS / "50-profile.conf").write_text("etc/hostname\n")


def sha256_of(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def read_or_none(path):
    return path.read_bytes() if path.exists() else None


def root_hash_leak_probe(p3):
    return p3[:ROOT_HASH_LEAK_PROBE_CHARS].decode().lower()


def appear_at_once(path, data):
    staged = path.with_name(f"{path.name}.staged")
    staged.write_bytes(data)
    staged.replace(path)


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


def install_sleep_shim_that_marks_the_first_wait():
    SLEEP_SHIM.write_text(f'#!/bin/bash -p\n: > {INIT_SLEPT}\nexec /usr/bin/sleep "$@"\n')
    SLEEP_SHIM.chmod(0o755)


def attach_once_the_init_sleeps(attach, boot_ended):
    while not INIT_SLEPT.exists() and not boot_ended.is_set():
        time.sleep(0.05)
    if INIT_SLEPT.exists():
        attach()


def fill_pipe(fd):
    filled = 0
    with contextlib.suppress(BlockingIOError):
        while True:
            filled += os.write(fd, bytes(4096))
    return filled


def discard(fd, size):
    while size > 0:
        size -= len(os.read(fd, size))


def read_chunks(fd):
    chunks = []
    with contextlib.suppress(BlockingIOError):
        while chunk := os.read(fd, 4096):
            chunks.append(chunk)
    return chunks


def watch_opens_and_closes(path):
    watch = LIBC.inotify_init()
    if watch < 0 or LIBC.inotify_add_watch(watch, os.fsencode(path), INOTIFY_IN_OPEN | INOTIFY_IN_CLOSE_WRITE) < 0:
        raise OSError(ctypes.get_errno(), f"watch opens and closes of {path}")
    return watch


def expect_event(watch, mask):
    _watch, event_mask, _cookie, name_length = INOTIFY_EVENT.unpack(os.read(watch, INOTIFY_EVENT.size))
    if (event_mask, name_length) != (mask, 0):
        raise AssertionError(f"inotify event {event_mask:#x} instead of {mask:#x}")


class FullFifo:
    """A FIFO whose pipe is full, so a write to it waits until release_the_writer drains the pipe."""

    def __init__(self, path):
        os.mkfifo(path)
        self.pipe = os.open(path, os.O_RDWR | os.O_NONBLOCK)
        self.full_size = fill_pipe(self.pipe)
        self.events = watch_opens_and_closes(path)

    def release_the_writer(self):
        discard(self.pipe, self.full_size)
        expect_event(self.events, INOTIFY_IN_CLOSE_WRITE)
        return read_chunks(self.pipe)

    def close(self):
        os.close(self.pipe)
        os.close(self.events)


class FakeRegister:
    """An extend node that swaps in a fresh FullFifo at each open, so every write waits until the journal is read."""

    def __init__(self, path):
        self.path = path
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.fifo = self.put_a_full_fifo_in_place()
        self.stop_reading, self.stop_writing = os.pipe()
        self.writes = []
        self.failure = None
        self.stopping = False
        self.thread = threading.Thread(target=self.serve)
        self.thread.start()

    def put_a_full_fifo_in_place(self):
        staged = self.path.with_name(f"{self.path.name}.staged")
        fifo = FullFifo(staged)
        staged.replace(self.path)
        return fifo

    def serve(self):
        try:
            while self.opened_before_the_stop():
                self.record_the_open()
        except Exception as failure:
            self.failure = failure

    def opened_before_the_stop(self):
        readable, _, _ = select.select([self.fifo.events, self.stop_reading], [], [])
        if self.fifo.events not in readable:
            return False
        expect_event(self.fifo.events, INOTIFY_IN_OPEN)
        return True

    def record_the_open(self):
        journal = read_or_none(INITRAMFS_RTLOG)
        opened, self.fifo = self.fifo, self.put_a_full_fifo_in_place()
        self.writes.append(RegisterOpen(journal, opened.release_the_writer()))
        opened.close()

    def stop(self):
        if self.stopping:
            return
        self.stopping = True
        os.write(self.stop_writing, b"\0")
        self.thread.join()
        self.fifo.close()
        os.close(self.stop_reading)
        os.close(self.stop_writing)
        if self.failure:
            raise self.failure


class BootInitrdTests(unittest.TestCase):
    def setUp(self):
        Path("/proc/cmdline").write_text("console=ttyS0 roothash=measured\n")
        SYSRQ.write_text("")
        Path("/image/run").mkdir(parents=True, exist_ok=True)
        write_the_base_image_state_list(*BASE_IMAGE_STATE_PATHS)
        write_the_opkeydata_iso(REQUIRED_LAUNCH_FILES)
        self.registers = []

    def tearDown(self):
        for register in self.registers:
            register.stop()
        detach("/sysroot")
        detach("/run")
        detach("/state")
        detach(str(OPKEYDATA_MOUNT))
        for directory in ("/sysroot", "/run", "/state", "/image", "/sys", OPKEYDATA_MOUNT, OPKEYDATA_ISO):
            shutil.rmtree(directory, ignore_errors=True)
        for device in Path("/dev").glob("vd*"):
            device.unlink()
        remove_the_gpu_overlay()
        for record in (*SHIM_FILES, SWITCH_ROOT, SLEEP_SHIM, INIT_SLEPT, SCRATCH_KEY, "/root-hash-partition",
                       "/rtlog-digest.bin"):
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
            self.add_partitions(name, p3)

    def add_partitions(self, name, p3):
        appear_at_once(Path(f"/dev/{name}1"), b"erofs")
        appear_at_once(Path(f"/dev/{name}2"), b"verity")
        appear_at_once(Path(f"/dev/{name}3"), p3)

    def boot(self, env=None):
        booted = run_init(env)
        for register in self.registers:
            register.stop()
        return booted

    def boot_attaching_once_the_init_waits(self, attach):
        install_sleep_shim_that_marks_the_first_wait()
        boot_ended = threading.Event()
        attacher = threading.Thread(target=attach_once_the_init_sleeps, args=(attach, boot_ended))
        attacher.start()
        try:
            return self.boot()
        finally:
            boot_ended.set()
            attacher.join()

    def observe(self, booted):
        records = (Path("/veritysetup-calls"), Path("/mount-calls"), INITRAMFS_RTLOG, SYSROOT_RTLOG, SWITCH_ROOT, SYSRQ)
        return Observation(booted.returncode, booted.stdout, [read_or_none(path) for path in records],
                           [register.writes for register in self.registers])

    def attach_disks_without_the_root_serial(self):
        self.attach("vda", "", root_hash_partition(OTHER_HASH))
        self.attach("vdc", "confai-scratch", root_hash_partition(OTHER_HASH))
        self.attach("vdd", "confai-rootfs-old", root_hash_partition(OTHER_HASH))

    def attach_tdx_disks(self):
        self.attach_disks_without_the_root_serial()
        self.attach("vdb", "confai-rootfs", ROOT_P3)

    def observe_tdx_boot_with_every_disk_present(self):
        self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        present = self.observe(self.boot())
        self.assertEqual(present.returncode, 0)
        self.assertEqual(present.register_writes, [BOOT_WRITES])
        self.reset()
        return present

    def assert_booted(self, booted):
        self.assertEqual(booted.returncode, 0, booted.stdout)
        self.assertEqual(SYSRQ.read_text(), "")
        self.assertEqual(SWITCH_ROOT.read_text(), "/sysroot\n/sbin/init\n")

    def assert_without_fixture_bytes_in_the_message(self, holds, check):
        self.assertTrue(holds, f"rtlog-ta {check}")

    def boot_a_gpu_worker(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        write_the_gpu_overlay()
        add_the_gpu_mountpoints_to_the_root()
        self.assert_booted(self.boot())
        self.assertEqual(SYSROOT_RTLOG.read_bytes(), jcs_rtlog(*BOOT_EVENTS))
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def assert_no_gpu_overlay_names_in(self, output):
        for name in (RUNNING_KERNEL, OTHER_KERNEL, FIRMWARE_VERSION, *(path.name for path in GPU_FILES)):
            self.assertNotIn(name, output)

    def assert_gpu_power_off(self, break_the_gpu_handoff, failed_step):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        write_the_gpu_overlay()
        add_the_gpu_mountpoints_to_the_root()
        break_the_gpu_handoff()
        booted = self.boot()
        self.assert_powered_off(booted, failed_step=failed_step, p3s_kept_out_of_output=[ROOT_P3])
        self.assert_no_gpu_overlay_names_in(booted.stdout)
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def assert_the_root_sees_the_gpu_files(self):
        self.assertEqual(modes_and_contents(GPU_MODULES_TARGET), {
            Path("."): (0o755, None),
            Path("nvidia.ko"): (0o644, gpu_file_contents("nvidia.ko")),
            Path("nvidia-uvm.ko"): (0o644, gpu_file_contents("nvidia-uvm.ko")),
        })
        self.assertEqual(modes_and_contents(GPU_FIRMWARE_TARGET), {
            Path("."): (0o755, None),
            Path(FIRMWARE_VERSION): (0o755, None),
            Path(FIRMWARE_VERSION, "gsp_ga10x.bin"): (0o644, gpu_file_contents("gsp_ga10x.bin")),
            Path(FIRMWARE_VERSION, "gsp_tu10x.bin"): (0o644, gpu_file_contents("gsp_tu10x.bin")),
        })

    def test_tdx_boot_journals_then_measures_the_root_disk_found_by_serial(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        self.assert_booted(self.boot())
        self.assertEqual(Path("/veritysetup-calls").read_text(),
                         f"open /dev/vdb1 root /dev/vdb2 {ROOT_HASH}\n")
        self.assertEqual(Path("/mount-calls").read_text().splitlines(), [
            *MOUNTS_UP_TO_THE_VERITY_ROOT,
            "-t ext4 /dev/mapper/scratch /state",
            *overlay_mount_calls(*BASE_IMAGE_STATE_PATHS),
            "--move /run /sysroot/run",
        ])
        self.assertEqual(SYSROOT_RTLOG.read_bytes(), jcs_rtlog(*BOOT_EVENTS))
        self.assertEqual(stat.S_IMODE(SYSROOT_RTLOG.stat().st_mode), 0o644)
        self.assertEqual(stat.S_IMODE(SYSROOT_RTLOG.parent.stat().st_mode), 0o755)
        self.assertFalse(INITRAMFS_RTLOG.exists())
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_snp_boot_extends_kmr0_with_the_root_disk_on_vda(self):
        kmr0 = self.register(SNP_KMR0)
        self.attach("vda", "confai-rootfs", ROOT_P3)
        self.attach("vdb", "confai-scratch")
        self.assert_booted(self.boot())
        self.assertEqual(Path("/veritysetup-calls").read_text(),
                         f"open /dev/vda1 root /dev/vda2 {ROOT_HASH}\n")
        self.assertEqual(kmr0.writes, BOOT_WRITES)

    def test_tdx_rtmr3_takes_precedence_over_snp_kmr0(self):
        rtmr3 = self.register(TDX_RTMR3)
        kmr0 = self.register(SNP_KMR0)
        self.attach_tdx_disks()
        self.assert_booted(self.boot())
        self.assertEqual(rtmr3.writes, BOOT_WRITES)
        self.assertEqual(kmr0.writes, [])

    def test_rootfs_event_replays_to_the_rtlog_ta_vector(self):
        raw = VECTORS.read_bytes()
        self.assert_without_fixture_bytes_in_the_message(hashlib.sha256(raw).hexdigest() == VECTORS_SHA256,
                                                         "vector file digest")
        case = next(c for c in json.loads(raw)["cases"] if c["name"] == "rtlog-ta")
        rootfs, trust_anchor = case["input"]["rtlog"]["events"]
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vda", "confai-rootfs",
                    root_hash_partition(rootfs["value"].removeprefix("sha256:")))
        self.assert_without_fixture_bytes_in_the_message(self.boot().returncode == 0, "boot")
        journal = json.loads(SYSROOT_RTLOG.read_bytes())
        fixture_trust_anchor = {"kind": TRUST_ANCHOR_EVENT[0], "value": TRUST_ANCHOR_EVENT[1]}
        self.assert_without_fixture_bytes_in_the_message(journal["events"] == [rootfs, fixture_trust_anchor],
                                                         "journal")
        rootfs_digest_from_the_init = b"".join(rtmr3.writes[0].chunks)
        vector_trust_anchor_digest = event_digest(trust_anchor["kind"], trust_anchor["value"])
        register = extend(extend(bytes(48), rootfs_digest_from_the_init), vector_trust_anchor_digest)
        self.assert_without_fixture_bytes_in_the_message(register == bytes.fromhex(case["input"]["register"]),
                                                         "replay")

    def test_scratch_disk_is_encrypted_formatted_and_mounted_at_state(self):
        self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        self.assert_booted(self.boot())
        self.assertEqual(SCRATCH_CALLS.read_text().splitlines(), scratch_calls("/dev/vdc"))
        self.assertTrue(Path("/sysroot/run/dbus").is_dir())
        self.assertTrue(Path("/sysroot/var/log/journal").is_dir())

    def test_boot_without_an_exact_scratch_serial_backs_the_state_with_a_tmpfs(self):
        self.register(TDX_RTMR3)
        self.attach("vda", "confai-scratch-old")
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.attach("vdc", "")
        Path("/sys/block/vdd").mkdir(parents=True)
        self.assert_booted(self.boot())
        self.assertEqual(Path("/mount-calls").read_text().splitlines(), [
            *MOUNTS_UP_TO_THE_VERITY_ROOT,
            "-t tmpfs tmpfs /state -o size=2G,nosuid,nodev",
            *overlay_mount_calls(*BASE_IMAGE_STATE_PATHS),
            "--move /run /sysroot/run",
        ])
        self.assertFalse(SCRATCH_CALLS.exists())

    def test_first_scratch_disk_is_used_even_on_vda(self):
        self.register(TDX_RTMR3)
        self.attach("vda", "confai-scratch")
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.attach("vdc", "confai-scratch")
        self.assert_booted(self.boot())
        self.assertEqual(SCRATCH_CALLS.read_text().splitlines(), scratch_calls("/dev/vda"))

    def test_root_disk_that_turns_into_a_scratch_disk_powers_off_before_switch_root(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        VDB_SERIAL_AFTER_VERITYSETUP.write_text("confai-scratch\n")
        self.assert_powered_off(self.boot(), failed_step="the root disk has serial confai-scratch",
                                p3s_kept_out_of_output=[ROOT_P3])
        self.assertFalse(SCRATCH_CALLS.exists())
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_state_tmpfs_that_cannot_be_mounted_powers_off_before_switch_root(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        Path("/state-mount-fails").touch()
        self.assert_powered_off(self.boot(), failed_step="mount a tmpfs at /state", p3s_kept_out_of_output=[ROOT_P3])
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_each_boot_opens_the_scratch_disk_with_a_fresh_64_byte_key_and_leaves_no_copy(self):
        keys_seen = []
        for _ in range(2):
            self.reset()
            self.register(TDX_RTMR3)
            self.attach_tdx_disks()
            self.assert_booted(self.boot())
            size, digest = SCRATCH_KEY_SIZE_AND_SHA256.read_text().split()
            self.assertEqual(size, "64")
            self.assertEqual([path for path in files_outside_the_host_usr() if sha256_of(path) == digest], [])
            keys_seen.append(digest)
        self.assertNotEqual(keys_seen[0], keys_seen[1])

    def test_state_lists_skip_blank_comment_and_repeated_lines_and_accept_crlf_and_an_unterminated_end(self):
        self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        crlf_path, crlf_blank, crlf_comment, comment, repeated_base_path = (
            b"srv\r\n", b"\r\n", b"# a comment\r\n", b"# a comment\n", b"var\n")
        (STATE_LISTS / "50-one.conf").write_bytes(crlf_path + crlf_blank + crlf_comment + comment + repeated_base_path)
        blank, unterminated_path = b"\n", b"opt/app"
        (STATE_LISTS / "60-two.conf").write_bytes(blank + unterminated_path)
        for path in ("srv", "opt/app"):
            Path("/image", path).mkdir(parents=True)
        self.assert_booted(self.boot())
        overlays = [call for call in Path("/mount-calls").read_text().splitlines() if call.startswith("-t overlay ")]
        self.assertEqual(overlays, overlay_mount_calls(*BASE_IMAGE_STATE_PATHS, "srv", "opt/app"))

    def test_each_state_overlay_upper_takes_the_baked_mode_and_owner(self):
        self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        (STATE_LISTS / "50-profile.conf").write_text("opt/app\n")
        Path("/image/opt/app").mkdir(parents=True)
        Path("/image/root").chmod(0o700)
        Path("/image/tmp").chmod(0o1777)
        Path("/image/opt/app").chmod(0o750)
        os.chown("/image/opt/app", *OWNER_OTHER_THAN_ROOT)
        self.assert_booted(self.boot())
        for index, path in enumerate((*BASE_IMAGE_STATE_PATHS, "opt/app"), start=1):
            with self.subTest(path):
                baked, upper = Path("/image", path).stat(), Path(f"/state/{index}/upper").stat()
                self.assertEqual((stat.S_IMODE(upper.st_mode), upper.st_uid, upper.st_gid),
                                 (stat.S_IMODE(baked.st_mode), baked.st_uid, baked.st_gid))

    def test_missing_or_unusable_state_lists_power_off_before_switch_root(self):
        cases = (  # name, change to the root image, failed step
            ("no state.d list", remove_the_state_lists, "no /usr/lib/confai/state.d/*.conf in the root"),
            ("listed path is missing", list_a_missing_path, NOT_A_DIRECTORY),
            ("listed path is a regular file", list_a_regular_file, NOT_A_DIRECTORY),
        )
        for case, change_the_root, failed_step in cases:
            with self.subTest(case):
                self.reset()
                rtmr3 = self.register(TDX_RTMR3)
                self.attach_tdx_disks()
                change_the_root()
                booted = self.boot()
                self.assert_powered_off(booted, failed_step=failed_step, p3s_kept_out_of_output=[ROOT_P3])
                for listed in ("opt/missing", "etc/hostname", "50-profile.conf"):
                    self.assertNotIn(listed, booted.stdout)
                self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_root_disk_that_attaches_late_boots_like_a_present_one(self):
        present = self.observe_tdx_boot_with_every_disk_present()
        self.register(TDX_RTMR3)
        self.attach_disks_without_the_root_serial()
        booted = self.boot_attaching_once_the_init_waits(lambda: self.attach("vdb", "confai-rootfs", ROOT_P3))
        self.assertEqual(self.observe(booted), present)

    def test_root_partitions_that_appear_late_boot_like_present_ones(self):
        present = self.observe_tdx_boot_with_every_disk_present()
        self.register(TDX_RTMR3)
        self.attach_disks_without_the_root_serial()
        self.attach("vdb", "confai-rootfs")
        booted = self.boot_attaching_once_the_init_waits(lambda: self.add_partitions("vdb", ROOT_P3))
        self.assertEqual(self.observe(booted), present)

    def test_second_root_disk_during_the_partition_wait_powers_off(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs")

        def attach_second_root_disk_then_partitions():
            self.attach("vdc", "confai-rootfs", ROOT_P3)
            self.add_partitions("vdb", ROOT_P3)

        booted = self.boot_attaching_once_the_init_waits(attach_second_root_disk_then_partitions)
        self.assert_powered_off(booted, failed_step="disks with serial confai-rootfs changed",
                                p3s_kept_out_of_output=[ROOT_P3])
        self.assertEqual(rtmr3.writes, [])
        self.assert_root_disk_not_opened()

    def test_root_disk_whose_partitions_never_appear_powers_off(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs")
        self.assert_powered_off(self.boot(), failed_step="root disk partitions 1-3 did not appear",
                                p3s_kept_out_of_output=[])
        self.assertEqual(rtmr3.writes, [])
        self.assert_root_disk_not_opened()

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
        self.assertEqual(observed[0].returncode, 0)

    def assert_powered_off(self, booted, *, failed_step, p3s_kept_out_of_output):
        self.assertEqual(booted.returncode, -signal.SIGKILL)
        self.assertEqual(booted.stdout.splitlines()[-1], f"FATAL: {failed_step}; powering off")
        self.assertEqual(SYSRQ.read_text(), "o\n")
        self.assertFalse(SWITCH_ROOT.exists())
        for p3 in p3s_kept_out_of_output:
            self.assertNotIn(root_hash_leak_probe(p3), booted.stdout.lower())

    def assert_root_disk_not_opened(self):
        self.assertFalse(Path("/veritysetup-calls").exists())
        self.assertFalse(INITRAMFS_RTLOG.exists())
        self.assertFalse(SYSROOT_RTLOG.exists())

    def boot_tdx_with_root_disks(self, root_disk_p3s, failing_shim):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vda", "confai-scratch", ROOT_P3)
        for name, p3 in zip(("vdb", "vdc"), root_disk_p3s):
            self.attach(name, "confai-rootfs", p3)
        if failing_shim:
            Path(failing_shim).touch()
        return rtmr3, self.boot()

    def test_failures_before_the_extend_power_off_without_opening_the_root_disk(self):
        cases = (  # name, p3 of each disk with serial confai-rootfs, shim made to fail, failed step
            ("no root disk", [], None, "no disk with serial confai-rootfs"),
            ("two root disks", [ROOT_P3, ROOT_P3], None, "not exactly one disk with serial confai-rootfs"),
            ("p3 of 4,095 bytes", [ROOT_P3[:-1]], None, REJECTED_P3),
            ("p3 of 8,192 bytes", [ROOT_P3 + bytes(4096)], None, REJECTED_P3),
            ("uppercase hex", [ROOT_P3.upper()], None, REJECTED_P3),
            ("non-hex character", [b"g" + ROOT_P3[1:]], None, REJECTED_P3),
            ("NUL in the hash", [ROOT_P3[:10] + b"\0" + ROOT_P3[11:]], None, REJECTED_P3),
            ("63 hex characters", [ROOT_HASH[1:].encode() + bytes(4033)], None, REJECTED_P3),
            ("sha256: prefix", [b"sha256:" + ROOT_P3[:-7]], None, REJECTED_P3),
            ("nonzero padding byte", [ROOT_P3[:-1] + b"\x01"], None, REJECTED_P3),
            ("/run mount fails", [ROOT_P3], "/run-mount-fails", "mount /run"),
        )
        for case, root_disk_p3s, failing_shim, failed_step in cases:
            with self.subTest(case):
                self.reset()
                rtmr3, booted = self.boot_tdx_with_root_disks(root_disk_p3s, failing_shim)
                self.assert_powered_off(booted, failed_step=failed_step,
                                        p3s_kept_out_of_output=[ROOT_P3, *root_disk_p3s])
                self.assertEqual(rtmr3.writes, [])
                self.assert_root_disk_not_opened()

    def test_failures_after_the_extend_power_off_before_switch_root(self):
        cases = (  # name, shim made to fail, failed step
            ("dm-verity open fails", "/veritysetup-fails", "dm-verity open of the root disk"),
            ("root mount fails", "/erofs-mount-fails", "mount the verity root"),
            ("/run move fails", "/run-move-fails", "move /run into the root"),
            ("scratch open fails", "/cryptsetup-fails", "open the scratch disk"),
            ("scratch key removal fails", "/scratch-key-removal-fails", "remove the scratch key"),
            ("scratch format fails", "/mkfs-fails", "format the scratch disk"),
            ("scratch mount fails", "/state-mount-fails", "mount the scratch disk at /state"),
            ("state overlay mount fails", "/overlay-mount-fails", "mount a state overlay"),
        )
        for case, failing_shim, failed_step in cases:
            with self.subTest(case):
                self.reset()
                rtmr3, booted = self.boot_tdx_with_root_disks([ROOT_P3], failing_shim)
                self.assert_powered_off(booted, failed_step=failed_step, p3s_kept_out_of_output=[ROOT_P3])
                self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_missing_register_powers_off_before_switch_root(self):
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), failed_step="no writable TDX RTMR[3] or SNP KMR[0]",
                                p3s_kept_out_of_output=[ROOT_P3])
        self.assert_root_disk_not_opened()

    def test_register_that_cannot_be_opened_powers_off_before_switch_root(self):
        TDX_RTMR3.mkdir(parents=True)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), failed_step=f"extend {TDX_RTMR3} with the rootfs event",
                                p3s_kept_out_of_output=[ROOT_P3])
        self.assertFalse(Path("/veritysetup-calls").exists())
        self.assertEqual(INITRAMFS_RTLOG.read_bytes(), jcs_rtlog(ROOTFS_EVENT))

    def test_register_that_rejects_the_write_powers_off_before_switch_root(self):
        TDX_RTMR3.parent.mkdir(parents=True)
        TDX_RTMR3.symlink_to(REGISTER_THAT_REJECTS_WRITES)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), failed_step=f"extend {TDX_RTMR3} with the rootfs event",
                                p3s_kept_out_of_output=[ROOT_P3])
        self.assertFalse(Path("/veritysetup-calls").exists())
        self.assertEqual(INITRAMFS_RTLOG.read_bytes(), jcs_rtlog(ROOTFS_EVENT))

    def test_switch_root_that_cannot_be_executed_powers_off(self):
        shim = Path("/usr/sbin/switch_root")
        self.addCleanup(shim.write_bytes, shim.read_bytes())
        shim.write_bytes(b"\0")
        rtmr3 = self.register(TDX_RTMR3)
        self.attach("vdb", "confai-rootfs", ROOT_P3)
        self.assert_powered_off(self.boot(), failed_step="exec switch_root", p3s_kept_out_of_output=[ROOT_P3])
        self.assertEqual(rtmr3.writes, BOOT_WRITES)

    def test_gpu_worker_boot_mounts_copies_of_its_gpu_files_after_the_state_overlays(self):
        self.boot_a_gpu_worker()
        self.assertEqual(Path("/mount-calls").read_text().splitlines(), [
            *mounts_up_to_the_state_overlays(),
            *gpu_mount_calls(GPU_MODULES_TARGET),
            *gpu_mount_calls(GPU_FIRMWARE_TARGET),
            "--move /run /sysroot/run",
        ])
        self.assert_the_root_sees_the_gpu_files()

    def test_gpu_files_in_the_root_outlive_the_deleted_gpu_overlay(self):
        self.boot_a_gpu_worker()
        remove_the_gpu_overlay()
        self.assert_the_root_sees_the_gpu_files()

    def test_gpu_files_in_the_root_cannot_be_written(self):
        self.boot_a_gpu_worker()
        for new_file in (GPU_MODULES_TARGET / "added", GPU_FIRMWARE_TARGET / "added",
                         GPU_FIRMWARE_TARGET / FIRMWARE_VERSION / "added"):
            with self.subTest(create=new_file):
                with self.assertRaises(OSError) as refused:
                    new_file.touch()
                self.assertEqual(refused.exception.errno, errno.EROFS)
        for copied_file in (GPU_MODULES_TARGET / "nvidia.ko", GPU_FIRMWARE_TARGET / FIRMWARE_VERSION / "gsp_ga10x.bin"):
            with self.subTest(overwrite=copied_file):
                with self.assertRaises(OSError) as refused:
                    copied_file.write_bytes(b"")
                self.assertEqual(refused.exception.errno, errno.EROFS)

    def test_gpu_file_mounts_are_read_only_nosuid_and_nodev(self):
        self.boot_a_gpu_worker()
        for target in (GPU_MODULES_TARGET, GPU_FIRMWARE_TARGET):
            with self.subTest(target):
                self.assertEqual(os.statvfs(target).f_flag & READ_ONLY_NOSUID_NODEV_FLAGS, READ_ONLY_NOSUID_NODEV_FLAGS)

    def test_unusable_gpu_overlay_or_root_powers_off_before_any_gpu_mount(self):
        cases = (  # name, change to the GPU overlay or the root, failed step
            ("overlay is a file", replace_the_gpu_overlay_with_a_file, "the GPU overlay is not a directory"),
            ("overlay is a dangling symlink", replace_the_gpu_overlay_with_a_dangling_symlink,
             "the GPU overlay is not a directory"),
            ("overlay has no kernel release", remove_the_overlay_kernel_release,
             "the GPU overlay does not hold exactly one kernel release"),
            ("overlay has two kernel releases", add_a_second_overlay_kernel_release,
             "the GPU overlay does not hold exactly one kernel release"),
            ("overlay is for another kernel", build_the_overlay_for_another_kernel,
             "the GPU overlay is not built for the running kernel"),
            ("overlay has no module directory", remove_the_overlay_module_directory,
             "the GPU overlay has no module directory"),
            ("overlay has no firmware directory", remove_the_overlay_firmware_directory,
             "the GPU overlay has no firmware directory"),
            ("root has no module mountpoint", remove_the_root_module_mountpoint,
             "the root has no GPU module mountpoint"),
            ("root has no firmware mountpoint", remove_the_root_firmware_mountpoint,
             "the root has no GPU firmware mountpoint"),
        )
        for case, change_the_overlay_or_root, failed_step in cases:
            with self.subTest(case):
                self.reset()
                self.assert_gpu_power_off(change_the_overlay_or_root, failed_step)
                self.assertEqual(Path("/mount-calls").read_text().splitlines(), mounts_up_to_the_state_overlays())

    def test_gpu_file_mount_or_copy_failures_power_off_before_switch_root(self):
        cases = (  # shim made to fail, failed step
            ("/gpu-modules-tmpfs-fails", "mount a tmpfs for the GPU modules"),
            ("/gpu-firmware-tmpfs-fails", "mount a tmpfs for the GPU firmware"),
            ("/gpu-modules-copy-fails", "copy the GPU modules"),
            ("/gpu-firmware-copy-fails", "copy the GPU firmware"),
            ("/gpu-modules-bind-fails", "bind the GPU modules read-only"),
            ("/gpu-firmware-bind-fails", "bind the GPU firmware read-only"),
            ("/gpu-modules-read-only-fails", "bind the GPU modules read-only"),
            ("/gpu-firmware-read-only-fails", "bind the GPU firmware read-only"),
        )
        for failing_shim, failed_step in cases:
            with self.subTest(failing_shim):
                self.reset()
                self.assert_gpu_power_off(Path(failing_shim).touch, failed_step)

    def boot_tdx(self):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        self.assert_booted(self.boot())
        return rtmr3

    def assert_the_root_sees_the_launch_files(self, files):
        self.assertEqual(modes_and_contents(SYSROOT_LAUNCH_FILES), staged(files))
        for path in (SYSROOT_LAUNCH_FILES, *SYSROOT_LAUNCH_FILES.iterdir()):
            self.assertEqual((path.stat().st_uid, path.stat().st_gid), (0, 0))

    def assert_power_off_before_the_trust_anchor_event(self, break_the_launch_files, failed_step):
        rtmr3 = self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        break_the_launch_files()
        booted = self.boot()
        self.assert_powered_off(booted, failed_step=failed_step, p3s_kept_out_of_output=[ROOT_P3])
        for name in HOST_SUPPLIED_NAMES:
            self.assertNotIn(name, booted.stdout)
        self.assertEqual(rtmr3.writes, ROOTFS_WRITES)
        self.assertFalse(Path("/veritysetup-calls").exists())

    def test_ta_boot_skips_secret_volume_directories_and_measures_the_staged_trust_anchor(self):
        add_the_secret_volume_directories()
        rtmr3 = self.boot_tdx()
        self.assert_the_root_sees_the_launch_files(REQUIRED_LAUNCH_FILES)
        self.assertEqual(SYSROOT_RTLOG.read_bytes(), jcs_rtlog(*BOOT_EVENTS))
        self.assertEqual(rtmr3.writes, BOOT_WRITES)
        self.assertEqual(list(OPKEYDATA_MOUNT.iterdir()), [])

    def test_launch_files_in_the_root_cannot_be_written(self):
        self.boot_tdx()
        self.assertEqual(os.statvfs(SYSROOT_LAUNCH_FILES).f_flag & READ_ONLY_NOSUID_NODEV_FLAGS,
                         READ_ONLY_NOSUID_NODEV_FLAGS)
        with self.assertRaises(OSError) as refused:
            (SYSROOT_LAUNCH_FILES / "added").touch()
        self.assertEqual(refused.exception.errno, errno.EROFS)
        with self.assertRaises(OSError) as refused:
            (SYSROOT_LAUNCH_FILES / "trust-anchor.json").write_bytes(b"")
        self.assertEqual(refused.exception.errno, errno.EROFS)

    def test_opkeydata_disk_that_attaches_late_boots_like_a_present_one(self):
        present = self.observe_tdx_boot_with_every_disk_present()
        self.register(TDX_RTMR3)
        self.attach_tdx_disks()
        OPKEYDATA_DISKS.unlink()
        booted = self.boot_attaching_once_the_init_waits(attach_the_opkeydata_disk)
        self.assertEqual(self.observe(booted), present)

    def test_each_role_stages_its_optional_launch_file(self):
        for role, become_the_role in ROLES.items():
            name, data = OPTIONAL_LAUNCH_FILE[role], f"{OPTIONAL_LAUNCH_FILE[role]} for the test\n".encode()
            with self.subTest(role):
                self.reset()
                become_the_role()
                write_a_launch_file(name, data)
                self.boot_tdx()
                self.assert_the_root_sees_the_launch_files({**REQUIRED_LAUNCH_FILES, name: data})

    def test_missing_required_launch_file_powers_off_before_the_trust_anchor_event(self):
        for role, become_the_role in ROLES.items():
            for name in REQUIRED_LAUNCH_FILES:
                with self.subTest(role, name=name):
                    self.reset()
                    become_the_role()
                    self.assert_power_off_before_the_trust_anchor_event((OPKEYDATA_ISO / name).unlink,
                                                                        f"no {name} on the opkeydata ISO")

    def test_each_launch_file_at_its_cap_boots_and_over_it_powers_off_before_the_trust_anchor_event(self):
        for role, become_the_role in ROLES.items():
            for name in (*REQUIRED_LAUNCH_FILES, OPTIONAL_LAUNCH_FILE[role]):
                for size, boot_and_check in (("cap", self.assert_a_launch_file_at_its_cap_boots),
                                             ("twice the cap", self.assert_a_launch_file_over_its_cap_powers_off)):
                    with self.subTest(role, name=name, size=size):
                        self.reset()
                        become_the_role()
                        boot_and_check(name)

    def assert_a_launch_file_at_its_cap_boots(self, name):
        cap = LAUNCH_FILE_CAPS[name]
        write_a_launch_file(name, bytes(cap))
        self.boot_tdx()
        self.assertEqual((SYSROOT_LAUNCH_FILES / name).read_bytes(), bytes(cap))
        staged_trust_anchor = (SYSROOT_LAUNCH_FILES / "trust-anchor.json").read_bytes()
        self.assertEqual(SYSROOT_RTLOG.read_bytes(), jcs_rtlog(ROOTFS_EVENT, trust_anchor_event(staged_trust_anchor)))

    def assert_a_launch_file_over_its_cap_powers_off(self, name):
        cap = LAUNCH_FILE_CAPS[name]
        self.assert_power_off_before_the_trust_anchor_event(
            functools.partial(write_a_launch_file, name, bytes(2 * cap)), "a launch file is over its size cap")
        self.assertEqual((INITRAMFS_LAUNCH_FILES / name).stat().st_size, cap + 1)

    def test_unusable_opkeydata_iso_powers_off_before_the_trust_anchor_event(self):
        not_accepted = "the opkeydata ISO holds a name the role does not accept"
        not_regular = "a launch file is not a regular file"
        listed_twice = "a name on the opkeydata ISO is listed twice"
        cases = (  # name, change to the ISO, its disk or a shim, failed step
            ("TA with a bootstrap token", adding_a_file_named("bootstrap-token"), not_accepted),
            ("worker with an etcd.yaml", add_an_etcd_yaml_to_a_worker, not_accepted),
            ("unlisted regular file", adding_a_file_named("unlisted-name"), not_accepted),
            ("case variant of a launch file", adding_a_file_named("Trust-Anchor.json"), listed_twice),
            ("hidden regular file", adding_a_file_named(".hidden-name"), not_accepted),
            ("regular file named ..data", adding_a_file_named("..data"), not_accepted),
            ("symlink named ..data", add_a_dot_dot_symlink_to_a_directory, not_accepted),
            ("file ..Data beside directory ..data", adding_a_file_beside_a_directory("..Data", "..data"), listed_twice),
            ("file ..data. beside directory ..data", adding_a_file_beside_a_directory("..data.", "..data"),
             listed_twice),
            ("Latin-1 case variant of a .. directory",
             adding_a_file_beside_a_directory(os.fsdecode(b"..\xc9"), os.fsdecode(b"..\xe9")), listed_twice),
            ("trust-anchor.json beside trust-anchor.json.", adding_a_file_named("trust-anchor.json."), listed_twice),
            ("unlisted directory", (OPKEYDATA_ISO / "unlisted-directory").mkdir, not_accepted),
            ("hidden directory", (OPKEYDATA_ISO / ".hidden-directory").mkdir, not_accepted),
            ("nested secret volume directory", nest_a_secret_volume_directory_in_an_unlisted_directory,
             not_accepted),
            ("launch file is a symlink into ..data", replace_the_trust_anchor_with_a_symlink, not_regular),
            ("launch file is a directory", replace_the_trust_anchor_with_a_directory, not_regular),
            ("launch file is a fifo", replace_the_trust_anchor_with_a_fifo, not_regular),
            ("no opkeydata disk", OPKEYDATA_DISKS.unlink, "no disk labelled opkeydata"),
            ("two opkeydata disks", functools.partial(OPKEYDATA_DISKS.write_text, f"{OPKEYDATA_DISK}\n/dev/sr1\n"),
             "not exactly one disk labelled opkeydata"),
            ("ISO mount fails", Path("/opkeydata-mount-fails").touch, "mount the opkeydata ISO"),
            ("copy fails", Path("/launch-file-copy-fails").touch, "copy a launch file"),
            ("bind fails", Path("/launch-files-bind-fails").touch, "bind the launch files read-only"),
            ("read-only remount fails", Path("/launch-files-read-only-fails").touch,
             "bind the launch files read-only"),
            ("ISO unmount fails", Path("/opkeydata-unmount-fails").touch, "unmount the opkeydata ISO"),
        )
        for case, break_the_launch_files, failed_step in cases:
            with self.subTest(case):
                self.reset()
                self.assert_power_off_before_the_trust_anchor_event(break_the_launch_files, failed_step)

if __name__ == "__main__":
    if not Path("/confos-test-root").is_file():
        raise SystemExit("Run tests/boot-initrd.sh; these tests need its isolated root")
    unittest.main(verbosity=2)
