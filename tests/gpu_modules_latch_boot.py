#!/usr/bin/env python3
"""Boot systemd with the gpu profile's latch unit and drop-ins around stubs.

Checks what the unit text cannot show: that ssh, containerd and docker wait
for the modules latch, do not start without it, and that a failed or hung
latch powers the guest off. It runs systemd as PID 1 in a container, with stub
services writing marks in start order.

The latch's own ExecStart never runs here. Writing kernel.modules_disabled
would latch the host kernel until reboot, so every case replaces the command,
and the container is not privileged, which keeps /proc/sys read-only. Each
boot checks both and fails if either stops holding. The real sysctl write and
real GPU bring-up belong to hardware acceptance.
"""

from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
UNITS = ROOT / "mkosi/base/mkosi.profiles/gpu/mkosi.extra/etc/systemd/system"
LATCH = "nvidia-modules-latch.service"
IMEX = "nvidia-imex-channel.service"
PROTECTED = ("ssh", "containerd", "docker")
IMAGE = "confos-gpu-latch-test"
# ubuntu:26.04, the release the images are built from.
BASE = "ubuntu@sha256:d66b366dac61b575bee2aef07e9c26e8070096fbe84a3d4d3eb0da069b5d76db"
DOCKERFILE = f"""FROM {BASE}
RUN apt-get update -qq \\
 && apt-get install -y -qq --no-install-recommends systemd >/dev/null \\
 && rm -rf /var/lib/apt/lists/*
"""
# systemd needs its own cgroup subtree and unfiltered mount syscalls to boot.
# SYS_BOOT lets a poweroff end the container. None of this makes /proc/sys
# writable.
RUN_FLAGS = [
    "--cap-add", "SYS_ADMIN", "--cap-add", "SYS_BOOT",
    "--security-opt", "seccomp=unconfined", "--security-opt", "apparmor=unconfined",
    "--cgroupns=host", "-v", "/sys/fs/cgroup:/sys/fs/cgroup:rw",
    "--tmpfs", "/run", "--tmpfs", "/run/lock", "--tmpfs", "/tmp",
]
BRING_UP_SECONDS = 3
FINISH_SECONDS = 8
# Above the IMEX unit's 60 s start timeout, which one case waits out.
BOOT_SECONDS = 150


def mark(name, then=""):
    return f"/bin/sh -c 'echo {name} >> /marks{then}'"


def stub(exec_start, after=""):
    return f"[Unit]\n{after}[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart={exec_start}\n"


def docker(*args, **kwargs):
    return subprocess.run(["docker", *args], capture_output=True, text=True, **kwargs)


class LatchBootTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not shutil.which("docker") or docker("info").returncode:
            raise unittest.SkipTest("needs a running Docker daemon")
        build = docker("build", "-q", "-t", IMAGE, "-", input=DOCKERFILE)
        if build.returncode:
            raise RuntimeError(build.stderr)

    def boot(self, latch, imex="ok"):
        """Boot with the latch succeeding ("ok"), failing ("fail"), hanging ("hang") or absent (None).

        The IMEX step finishes late ("ok"), exits non-zero ("fail") or never returns ("hang").
        """
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        system = Path(tmp.name) / "etc/systemd/system"
        wants = system / "multi-user.target.wants"
        wants.mkdir(parents=True)

        def install(name, text):
            (system / name).write_text(text)
            (wants / name).symlink_to(f"../{name}")

        for name in PROTECTED:
            install(f"{name}.service", stub(mark(name)))
            drop_in = UNITS / f"{name}.service.d"
            if drop_in.is_dir():
                shutil.copytree(drop_in, system / drop_in.name)
        # The first stub to run also records how /proc/sys is mounted. It only
        # reads; nothing here ever tries the write.
        install("nvidia-cc-ready.service", stub(mark(
            "cc-ready", f"; findmnt -no OPTIONS /proc/sys > /proc-sys-options; sleep {BRING_UP_SECONDS}")))
        # The shipped IMEX unit, with its GPU check dropped and its command
        # replaced. Its own start timeout stays, and "ok" outlasts CC-ready
        # and marks when it finishes: the latch must not run before that. It
        # is not enabled here, so it starts only because the latch wants it.
        (system / IMEX).write_text((UNITS / IMEX).read_text())
        command = {"ok": mark("imex-channel").replace("echo", f"sleep {BRING_UP_SECONDS + 2}; echo"),
                   "fail": mark("imex-attempt", "; exit 1"),
                   "hang": mark("imex-attempt", "; sleep infinity")}[imex]
        override = system / f"{IMEX}.d"
        override.mkdir()
        (override / "99-test.conf").write_text(f"[Service]\nExecCondition=\nExecStart=\nExecStart={command}\n")
        if latch:
            install(LATCH, (UNITS / LATCH).read_text())
            command = {"ok": mark("latch"), "fail": mark("latch-attempt", "; exit 1"),
                       "hang": mark("latch-attempt", '; trap "" TERM; sleep infinity')}[latch]
            override = system / f"{LATCH}.d"
            override.mkdir()
            (override / "99-test.conf").write_text(f"[Service]\nExecStart=\nExecStart={command}\n")
        # Ends the boot once the protected units have started or failed. The
        # delay leaves a failed latch time to power off first.
        after = "After=" + " ".join(f"{name}.service" for name in PROTECTED) + f" {LATCH}\n"
        install("finish.service", stub(
            mark("finish", "; systemctl poweroff --force --force").replace("echo", f"sleep {FINISH_SECONDS}; echo"), after))
        (system / "default.target").symlink_to("/usr/lib/systemd/system/multi-user.target")
        (system / "systemd-modules-load.service").symlink_to("/dev/null")

        container = docker("create", *RUN_FLAGS, IMAGE, "/lib/systemd/systemd").stdout.strip()
        self.assertTrue(container)
        self.addCleanup(docker, "rm", "-f", container)
        privileged = docker("inspect", "-f", "{{.HostConfig.Privileged}}", container).stdout.strip()
        self.assertEqual("false", privileged, "a privileged container could write the host's sysctls")
        self.assertEqual(0, docker("cp", f"{tmp.name}/.", f"{container}:/").returncode)
        try:
            docker("start", "-a", container, timeout=BOOT_SECONDS)
        except subprocess.TimeoutExpired:
            self.fail("the container did not power off")
        options = Path(tmp.name) / "proc-sys-options"
        docker("cp", f"{container}:/proc-sys-options", str(options))
        self.assertTrue(options.exists(), "the boot did not record how /proc/sys is mounted")
        self.assertIn("ro", options.read_text().strip().split(","), "/proc/sys must be read-only in the test container")
        marks = Path(tmp.name) / "marks"
        docker("cp", f"{container}:/marks", str(marks))
        return marks.read_text().split() if marks.exists() else []

    def test_protected_units_start_after_a_slow_bring_up_and_the_latch(self):
        marks = self.boot("ok")
        self.assertEqual(["cc-ready", "imex-channel", "latch"], marks[:3])
        self.assertEqual(sorted(PROTECTED), sorted(marks[3:6]))
        self.assertEqual(["finish"], marks[6:])

    def test_a_failed_latch_powers_off_before_anything_starts(self):
        self.assertEqual(["cc-ready", "imex-channel", "latch-attempt"], self.boot("fail"))

    def test_a_hung_latch_powers_off_at_the_units_own_timeout(self):
        # Nothing here shortens the timeout: the boot ends only because the
        # shipped unit bounds its start. The stub ignores SIGTERM, as a write
        # stuck in the kernel would.
        self.assertEqual(["cc-ready", "imex-channel", "latch-attempt"], self.boot("hang"))

    def test_a_failed_imex_step_does_not_stop_the_latch(self):
        marks = self.boot("ok", imex="fail")
        self.assertEqual(["cc-ready", "imex-attempt"], sorted(marks[:2]))
        self.assertEqual("latch", marks[2])
        self.assertEqual(sorted(PROTECTED), sorted(marks[3:6]))

    def test_a_hung_imex_step_times_out_and_the_latch_then_runs(self):
        # Nothing here shortens the timeout: the latch runs only because the
        # shipped IMEX unit bounds its own start.
        marks = self.boot("ok", imex="hang")
        self.assertEqual(["cc-ready", "imex-attempt"], sorted(marks[:2]))
        self.assertEqual("latch", marks[2])
        self.assertEqual(sorted(PROTECTED), sorted(marks[3:6]))
        self.assertEqual("finish", marks[-1])

    def test_protected_units_do_not_start_without_the_latch_unit(self):
        # Nothing orders the bring-up stubs against finish here, so only check
        # that the boot got to its end with the protected units still down.
        marks = self.boot(None)
        self.assertEqual("finish", marks[-1])
        self.assertFalse(set(PROTECTED) & set(marks))


if __name__ == "__main__":
    unittest.main()
