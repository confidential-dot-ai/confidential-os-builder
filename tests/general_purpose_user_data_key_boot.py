#!/usr/bin/env python3
"""Boot systemd with the user-data key fetcher, a stand-in attestation-api
and a stand-in key-release service, around a real LUKS2 device.

This reuses general_purpose_user_data.py's container and disk set-up. The
image adds openssl, a test CA in the system store, a TLS certificate for
localhost and the service's Ed25519 release key, all made when the image is
built. The stand-in service implements confos-user-data-key/v1 with the
openssl CLI and answers as /broker/mode says.
"""

import base64
import hashlib
from pathlib import Path
import shutil
import sys
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import general_purpose_user_data as base  # noqa: E402

EXTRA = base.EXTRA
base.IMAGE = "confos-user-data-key-test"
base.DOCKERFILE += """RUN apt-get update -qq \\
 && apt-get install -y -qq --no-install-recommends openssl ca-certificates >/dev/null \\
 && rm -rf /var/lib/apt/lists/*
RUN mkdir /broker && cd /broker \\
 && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=test-ca -days 3650 \\
      -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign -keyout ca.key -out ca.pem 2>/dev/null \\
 && openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost \\
      -addext subjectAltName=DNS:localhost -keyout tls.key -out tls.csr 2>/dev/null \\
 && openssl x509 -req -in tls.csr -CA ca.pem -CAkey ca.key -days 3650 -copy_extensions copy -out tls.pem 2>/dev/null \\
 && cp ca.pem /usr/local/share/ca-certificates/test-ca.crt && update-ca-certificates >/dev/null \\
 && openssl genpkey -algorithm ed25519 -out release.pem \\
 && openssl genpkey -algorithm ed25519 -out other.pem \\
 && openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:3072 -out other-rsa.pem
"""
URL = "https://localhost:8443/v1/release"
DISK_READY = "/run/test-disk-attached"

ATTESTATION_API = r'''#!/usr/bin/env python3
# Echoes the report data back as the "evidence".
import http.server, json

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        data = json.dumps({"platform": "stub", "report_data": body["report_data"]}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

http.server.ThreadingHTTPServer(("127.0.0.1", 8401), Handler).serve_forever()
'''

BROKER = r'''#!/usr/bin/env python3
import base64, hashlib, http.server, json, os, ssl, struct, subprocess, tempfile, time

def lp(b):
    return struct.pack(">I", len(b)) + b

def openssl(*args, input=None):
    return subprocess.run(["openssl", *args], input=input, capture_output=True, check=True).stdout

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        with open("/run/broker-requests", "a") as f:
            f.write(self.path + "\n")
        mode = open("/broker/mode").read().strip()
        if self.path == "/elsewhere":
            mode = "ok"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        name, der = request["key"], base64.b64decode(request["publicKey"])
        digest = hashlib.sha384(lp(b"confos/user-data-key/v1") + lp(name.encode()) + lp(der)).digest()
        if request["attestation"].get("report_data") != base64.b64encode(digest).decode():
            return self.answer(403, {"error": "report data mismatch"})
        if mode == "hang":
            time.sleep(3600)
        if mode == "refuse":
            return self.answer(403, {"error": "\x1b[31mpolicy says no " + "x" * 1000})
        if mode == "error":
            return self.answer(500, {"error": "boom"})
        if mode == "redirect":
            self.send_response(307)
            self.send_header("Location", "https://localhost:8443/elsewhere")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        disk_key = open("/broker/disk.key", "rb").read()
        with tempfile.TemporaryDirectory() as tmp:
            pub = os.path.join(tmp, "pub")
            with open(pub, "wb") as f:
                f.write(der)
            if mode == "wrongwrap":
                openssl("pkey", "-in", "/broker/other-rsa.pem", "-pubout", "-outform", "DER", "-out", pub)
            if mode == "wrongkey":
                disk_key = os.urandom(64)
            wrapped = openssl("pkeyutl", "-encrypt", "-pubin", "-keyform", "DER", "-inkey", pub,
                              "-pkeyopt", "rsa_padding_mode:oaep", "-pkeyopt", "rsa_oaep_md:sha256",
                              "-pkeyopt", "rsa_mgf1_md:sha256", input=disk_key)
            message = os.path.join(tmp, "message")
            with open(message, "wb") as f:
                f.write(b"confos-user-data-key-release/v1\0" + lp(name.encode()) + lp(der) + lp(wrapped))
            signer = "/broker/other.pem" if mode == "badsig" else "/broker/release.pem"
            signature = openssl("pkeyutl", "-sign", "-inkey", signer, "-rawin", "-in", message)
        answer = {"version": "confos-user-data-key-release/v1",
                  "wrappedKey": base64.b64encode(wrapped).decode(),
                  "signature": base64.b64encode(signature).decode()}
        if mode == "big":
            # Valid in every other way, so only the size cap refuses it.
            answer["pad"] = "x" * 70000
        self.answer(200, answer)

    def answer(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

server = http.server.ThreadingHTTPServer(("127.0.0.1", 8443), Handler)
server.daemon_threads = True
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain("/broker/tls.pem", "/broker/tls.key")
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
'''


def stub_unit(description, command, before=""):
    return (f"[Unit]\nDescription={description}\n{before}\n[Service]\nExecStart={command}\n"
            "[Install]\nWantedBy=multi-user.target\n")


class KeyReleaseBootTests(base.UserDataTests):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        public = base.docker("run", "--rm", base.IMAGE, "sh", "-c",
                             "openssl pkey -in /broker/release.pem -pubout -outform DER | tail -c 32 | base64")
        if public.returncode:
            raise RuntimeError(public.stderr.decode())
        cls.release_key = public.stdout.decode().strip()

    def setUp(self):
        super().setUp()
        self.mode = "ok"
        self.line = None

    def document(self, init):
        return (f'{{"url":"{URL}","key":"test-disk","releaseKeys":["{self.release_key}"]'
                + (',"init":true}' if init else "}"))

    def rootfs(self, workload):
        root = super().rootfs(workload)
        system = root / "etc/systemd/system"
        shutil.copy2(EXTRA / "usr/lib/systemd/system/general-purpose-user-data-key.service", system)
        dropin = system / "general-purpose-user-data-key.service.d"
        dropin.mkdir()
        (dropin / "test.conf").write_text(
            "[Service]\nExecStart=\nExecStart=/usr/lib/confai/general-purpose-user-data-key "
            "--timeout 3 --initial-backoff 1 --max-backoff 2\n"
            # Start only once the harness has attached the disk.
            f"ExecStartPre=/bin/sh -c 'until test -e {DISK_READY}; do sleep 0.2; done'\n")
        for path, text in (("usr/local/bin/attestation-api", ATTESTATION_API), ("usr/local/bin/stub-broker", BROKER)):
            (root / path).write_text(text)
            (root / path).chmod(0o755)
        (system / "attestation-api.service").write_text(stub_unit("stub attestation-api", "/usr/local/bin/attestation-api"))
        (system / "stub-broker.service").write_text(stub_unit(
            "stub key-release service", "/usr/local/bin/stub-broker", "Before=general-purpose-user-data-key.service"))
        wants = system / "multi-user.target.wants"
        for name in ("general-purpose-user-data-key.service", "attestation-api.service", "stub-broker.service"):
            (wants / name).symlink_to(f"../{name}")
        shutil.copy2(EXTRA / "usr/lib/confai/general-purpose-user-data-key", root / "usr/lib/confai/")
        (root / "broker").mkdir()
        (root / "broker/disk.key").write_bytes(self.key)
        (root / "broker/mode").write_text(self.mode + "\n")
        if self.line is not None:
            with open(root / "pubkey", "a") as f:
                f.write(self.line + "\n")
        return root

    def attach(self, name, bus):
        device = super().attach(name, bus)
        self.sh(f"touch {DISK_READY}")
        return device

    def wait(self, condition, what, timeout=60):
        deadline = time.monotonic() + timeout
        while not condition():
            if time.monotonic() > deadline:
                self.fail(f"timed out waiting for {what}\n{self.journal()[-3000:]}")
            time.sleep(0.5)

    def journal(self):
        return self.sh("journalctl -u general-purpose-user-data-key --no-pager", check=False).stdout

    def requests(self):
        return self.sh("cat /run/broker-requests 2>/dev/null || true").stdout.split()

    def fetcher(self):
        return self.active(["general-purpose-user-data-key.service"])["general-purpose-user-data-key.service"]

    def assert_running(self):
        self.assertEqual("running", self.sh("systemctl is-system-running", check=False).stdout.strip(),
                         self.sh("systemctl --failed --no-legend", check=False).stdout)

    def test_key_unlock_at_boot(self):
        self.line = "# confos-user-data-key/v1 " + self.document(init=True)
        self.boot()
        self.wait(lambda: self.status() == "unlocked", "the fetcher to init the disk")
        self.assert_runtime("active")
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assertEqual("", self.sh("ls /run | grep user-data-key || true").stdout.strip())
        self.assertIn("argon2id", self.sh(f"cryptsetup luksDump {self.device}").stdout)
        self.sh("echo kept > /var/lib/user-data/file")
        self.succeeds(self.tool("lock"))
        self.poweroff()

        # Without "init", the next boot only unlocks.
        self.line = "# confos-user-data-key/v1 " + self.document(init=False)
        self.boot()
        self.wait(lambda: self.status() == "unlocked", "the fetcher to unlock the disk")
        self.assertEqual("kept\n", self.sh("cat /var/lib/user-data/file").stdout)
        self.assert_runtime("active")
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assert_running()

    def test_key_unlock_beside_a_workload(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        self.succeeds(self.tool("lock"))
        self.poweroff()

        self.line = "# confos-user-data-key/v1 " + self.document(init=False)
        self.boot(workload=True)
        self.wait(lambda: self.status() == "unlocked", "the fetcher to unlock the disk")
        self.assert_runtime("active")
        self.assertEqual("/dev/mapper/user-data", self.sh("findmnt -n -o SOURCE /var/lib/user-data").stdout.strip())
        self.assertIn('"data-root": "/var/lib/docker-scratch"', self.sh("cat /etc/docker/daemon.json").stdout)
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assert_running()

    def test_key_no_init_without_the_flag_and_no_line_no_fetch(self):
        for line in (None, "# confos-user-data-key/v1 " + self.document(init=False),
                     "# confos-user-data-key/v1 " + self.document(init=True).replace('"init":true', '"init":false')):
            with self.subTest(line=line):
                self.line = line
                self.boot()
                self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
                self.assertEqual("uninitialised", self.status())
                self.assertEqual([], self.requests())
                self.assert_runtime("inactive")
                self.assert_running()
                self.poweroff()

    def test_key_foreign_disk_is_never_formatted(self):
        raw = self.disk / "user-data.raw"
        with open(raw, "wb") as f:
            f.truncate(256 << 20)
            f.write(b"not a LUKS header" * 4096)
        before = hashlib.sha256(raw.read_bytes()[:32 << 20]).hexdigest()
        self.line = "# confos-user-data-key/v1 " + self.document(init=True)
        self.boot()
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assertEqual("foreign", self.status())
        self.assertEqual([], self.requests())
        self.assert_running()
        self.poweroff()
        self.assertEqual(before, hashlib.sha256(raw.read_bytes()[:32 << 20]).hexdigest())

    def test_key_bad_answers_leave_the_disk_locked(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        self.succeeds(self.tool("lock"))
        self.poweroff()

        self.mode = "badsig"
        self.line = "# confos-user-data-key/v1 " + self.document(init=True)
        self.boot()
        reasons = {
            "badsig": "not signed by a release key of the launch line",
            "wrongwrap": "openssl pkeyutl failed",
            "wrongkey": "confos-user-data unlock: ",
            "refuse": "refused: ?[31mpolicy says no",
            "error": "answered 500",
            "big": "answered more than 65536 bytes",
            "redirect": "answered 307",
            "hang": "no answer from localhost within 3 s",
        }
        for mode, reason in reasons.items():
            with self.subTest(mode=mode):
                logged = len(self.journal().splitlines())
                self.sh(f"echo {mode} > /broker/mode")
                seen = len(self.requests())
                # Two more requests: at least one whole attempt in this mode.
                self.wait(lambda: len(self.requests()) >= seen + 2, f"two requests in mode {mode}")
                self.wait(lambda: reason in "\n".join(self.journal().splitlines()[logged:]),
                          f"the fetcher to log {reason!r} in mode {mode}")
                self.assertEqual("locked", self.status())
                self.assert_runtime("inactive")
                self.assertEqual("active", self.fetcher())
                self.assert_running()
                self.assertNotIn("/elsewhere", self.requests())
        log = self.journal()
        self.assertIn("refused: ?[31mpolicy says no", log)
        self.assertNotIn("x" * 300, log)

        # A tenant unlocks by hand while the service hangs; the fetcher stops.
        self.succeeds(self.tool("unlock", key=self.key))
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assertEqual("unlocked", self.status())
        self.assert_runtime("active")
        self.assert_running()


def load_tests(loader, tests, pattern):
    names = sorted(name for name in vars(KeyReleaseBootTests) if name.startswith("test_"))
    return unittest.TestSuite(map(KeyReleaseBootTests, names))


if __name__ == "__main__":
    unittest.main()
