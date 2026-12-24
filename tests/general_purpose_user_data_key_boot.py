#!/usr/bin/env python3
"""Boot systemd with the user-data key fetcher, a stand-in attestation-api
and a stand-in key-release service, around a real LUKS2 device.

This reuses general_purpose_user_data.py's container and disk set-up. The
image adds openssl, a test CA in the system store, a TLS certificate for
localhost and the service's Ed25519 release key, all made when the image is
built. The test makes a private CA, an intermediate and a leaf for localhost
that the system store does not hold; the service serves that chain on 8444.
The stand-in service implements confos-user-data-key/v1 with the openssl CLI
and answers as /broker/mode says.
"""

import base64
import hashlib
import io
import json
from pathlib import Path
import shutil
import sys
import tarfile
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
PRIVATE_URL = "https://localhost:8444/v1/release"
DISK_READY = "/run/test-disk-attached"

# root -> intermediate -> leaf for localhost, and an unrelated root; DER
# copies of each for the line's ca.
PRIVATE_PKI = r"""set -e
mkdir /pki && cd /pki
cat > ext <<EOF
[ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
[leaf]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
EOF
key() { openssl genpkey -algorithm ec -pkeyopt ec_paramgen_curve:P-256 -out "$1.key"; }
root() { key "$1" && openssl req -x509 -new -key "$1.key" -subj "/CN=$1" -days 3650 -out "$1.pem"; }
issue() {
    key "$1" && openssl req -new -key "$1.key" -subj "/CN=$1" -out "$1.csr"
    openssl x509 -req -in "$1.csr" -CA "$2.pem" -CAkey "$2.key" -days 3650 -extfile ext -extensions "$3" -out "$1.pem"
}
root root 2>/dev/null
root other-root 2>/dev/null
issue intermediate root ca 2>/dev/null
issue leaf intermediate leaf 2>/dev/null
cat leaf.pem intermediate.pem > chain.pem
for name in root other-root intermediate leaf; do openssl x509 -in "$name.pem" -outform DER -out "$name.der"; done
tar -c -f - chain.pem leaf.key root.der other-root.der intermediate.der leaf.der
"""

# What the fetcher's unit lets its processes do, seen from ExecStartPre.
FAMILY_PROBE = r'''#!/usr/bin/env python3
import json, socket
result = {}
try:
    socket.socket(socket.AF_NETLINK, socket.SOCK_RAW).close()
    result["netlink"] = "allowed"
except OSError as err:
    result["netlink"] = err.strerror
result["localhost"] = sorted({info[0].name for info in socket.getaddrinfo("localhost", 8443, type=socket.SOCK_STREAM)})
with open("/run/family-probe", "w") as f:
    json.dump(result, f)
'''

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
import base64, hashlib, http.server, json, os, ssl, struct, subprocess, tempfile, threading, time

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

def serve(port, chain, key):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(chain, key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    return server

# 8443 chains to the CA in the system store, 8444 to the test's private CA.
private = serve(8444, "/broker/private/chain.pem", "/broker/private/leaf.key")
threading.Thread(target=private.serve_forever, daemon=True).start()
serve(8443, "/broker/tls.pem", "/broker/tls.key").serve_forever()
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
        pki = base.docker("run", "--rm", base.IMAGE, "sh", "-c", PRIVATE_PKI)
        if pki.returncode:
            raise RuntimeError(pki.stderr.decode())
        with tarfile.open(fileobj=io.BytesIO(pki.stdout)) as tar:
            cls.pki = {member.name: tar.extractfile(member).read() for member in tar.getmembers()}

    def setUp(self):
        super().setUp()
        self.mode = "ok"
        self.line = None

    def document(self, init, url=URL, ca=None):
        ca = f',"ca":"{base64.b64encode(self.pki[ca]).decode()}"' if ca else ""
        return (f'{{"url":"{url}","key":"test-disk","releaseKeys":["{self.release_key}"]{ca}'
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
            f"ExecStartPre=/bin/sh -c 'until test -e {DISK_READY}; do sleep 0.2; done'\n"
            "ExecStartPre=/usr/local/bin/family-probe\n")
        for path, text in (("usr/local/bin/attestation-api", ATTESTATION_API), ("usr/local/bin/stub-broker", BROKER),
                           ("usr/local/bin/family-probe", FAMILY_PROBE)):
            (root / path).write_text(text)
            (root / path).chmod(0o755)
        (system / "attestation-api.service").write_text(stub_unit("stub attestation-api", "/usr/local/bin/attestation-api"))
        (system / "stub-broker.service").write_text(stub_unit(
            "stub key-release service", "/usr/local/bin/stub-broker", "Before=general-purpose-user-data-key.service"))
        wants = system / "multi-user.target.wants"
        for name in ("general-purpose-user-data-key.service", "attestation-api.service", "stub-broker.service"):
            (wants / name).symlink_to(f"../{name}")
        shutil.copy2(EXTRA / "usr/lib/confai/general-purpose-user-data-key", root / "usr/lib/confai/")
        (root / "broker/private").mkdir(parents=True)
        for name in ("chain.pem", "leaf.key"):
            (root / "broker/private" / name).write_bytes(self.pki[name])
        (root / "broker/disk.key").write_bytes(self.key)
        (root / "broker/mode").write_text(self.mode + "\n")
        if self.line is not None:
            with open(root / "pubkey", "a") as f:
                f.write(self.line + "\n")
        return root

    def attach(self, name, bus, make=None):
        device = super().attach(name, bus, make)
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
        # The disk reads as unlocked before the runtime is up.
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assert_runtime("active")
        # The init above ran under the unit's RestrictAddressFamilies: the
        # HTTPS and loopback requests, cryptsetup and systemctl start.
        probe = json.loads(self.sh("cat /run/family-probe").stdout)
        self.assertEqual(probe, {"netlink": "Address family not supported by protocol",
                                 "localhost": ["AF_INET", "AF_INET6"]})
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
        self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
        self.assert_runtime("active")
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

    def test_key_line_keeps_a_plaintext_disk_unmounted(self):
        good = "# confos-user-data-key/v1 " + self.document(init=True)
        # The fetcher refuses the second line; the disk must stay out all the same.
        for name, line, bus in (("label only", good, None), ("serial", good, "scsi"),
                                ("refused line", "#confos-user-data-key/v1 {}", None)):
            with self.subTest(name):
                self.line = line
                self.boot(disks=((f"{name.replace(' ', '-')}.raw", bus, base.PLAINTEXT),))
                self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
                self.assertEqual("plaintext", self.status())
                self.assert_not_mounted()
                self.assertEqual([], self.requests())
                logged = self.sh(f"journalctl -u {base.MOUNT_UNIT} --no-pager").stdout
                self.assertEqual(1, logged.count("the launch line asks for an encrypted one"), logged)
                for args in (("init", "--wipe"), ("unlock",), ("lock",)):
                    refused = self.tool(*args, key=self.key)
                    self.assertNotEqual(0, refused.returncode, args)
                    self.assertIn("the disk is plaintext, but the launch line asks", refused.stderr)
                self.assert_running()
                self.poweroff()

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


    def test_key_private_ca(self):
        self.boot()
        self.succeeds(self.tool("init", key=self.key))
        self.succeeds(self.tool("lock"))
        # Each case rewrites the staged pubkey file and restarts the fetcher.
        cases = {
            "root": (PRIVATE_URL, "root.der", None),
            "intermediate": (PRIVATE_URL, "intermediate.der", None),
            "leaf": (PRIVATE_URL, "leaf.der", None),
            "another CA": (PRIVATE_URL, "other-root.der", "unable to get local issuer certificate"),
            "host-name mismatch": ("https://127.0.0.1:8444/v1/release", "root.der",
                                   "IP address mismatch, certificate is not valid for '127.0.0.1'"),
            "no ca": (PRIVATE_URL, None, "unable to get local issuer certificate"),
            "no ca, system store": (URL, None, None),
        }
        for name, (url, ca, reason) in cases.items():
            with self.subTest(name):
                self.assertEqual("locked", self.status())
                logged = len(self.journal().splitlines())
                seen = len(self.requests())
                line = "# confos-user-data-key/v1 " + self.document(init=False, url=url, ca=ca)
                self.sh("mkdir -p /run/confai && cat > /run/confai/operator-pubkey "
                        "&& systemctl restart general-purpose-user-data-key", stdin=line.encode() + b"\n")
                if reason is None:
                    self.wait(lambda: self.status() == "unlocked", f"the fetcher to unlock with {name}")
                    self.assertEqual(seen + 1, len(self.requests()))
                    self.wait(lambda: self.fetcher() == "inactive", "the fetcher to exit")
                    self.succeeds(self.tool("lock"))
                    continue
                self.wait(lambda: reason in "\n".join(self.journal().splitlines()[logged:]),
                          f"the fetcher to log {reason!r}")
                self.assertIn("SSLCertVerificationError", "\n".join(self.journal().splitlines()[logged:]))
                self.assertEqual(seen, len(self.requests()), "a request got past the TLS handshake")
                self.assertEqual("locked", self.status())
                self.assertEqual("active", self.fetcher())
                self.assert_running()
        self.sh("systemctl stop general-purpose-user-data-key")
        self.assert_running()


def load_tests(loader, tests, pattern):
    names = sorted(name for name in vars(KeyReleaseBootTests) if name.startswith("test_"))
    return unittest.TestSuite(map(KeyReleaseBootTests, names))


if __name__ == "__main__":
    unittest.main()
