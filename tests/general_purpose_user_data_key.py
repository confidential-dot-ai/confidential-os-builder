#!/usr/bin/env python3
"""The user-data key fetcher's launch line, report data and signature check,
against the golden vectors of confos-user-data-key/v1."""

import argparse
import base64
import contextlib
import hashlib
import http.client
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unittest.mock

ROOT = Path(__file__).resolve().parents[1]
EXTRA = ROOT / "mkosi/base/mkosi.profiles/general-purpose/mkosi.extra"
FETCHER = EXTRA / "usr/lib/confai/general-purpose-user-data-key"
UNIT = EXTRA / "usr/lib/systemd/system/general-purpose-user-data-key.service"
PRESET = EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset"
VECTORS = json.loads((ROOT / "tests/fixtures/user-data-key/vectors.json").read_text())
URL = "https://keys.example.com/v1/release"
KEY = VECTORS["releaseKey"]
OTHER_KEY = base64.b64encode(bytes(range(32))).decode()
WITH_CA = VECTORS["withCA"]
CA = base64.b64decode(WITH_CA["caCertificate"])


def load():
    # A __pycache__ beside the helper would end up in the image.
    sys.dont_write_bytecode = True
    loader = importlib.machinery.SourceFileLoader("user_data_key", str(FETCHER))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(module)
    return module


fetcher = load()


def line(document):
    return "# confos-user-data-key/v1 " + document


class LineTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # A valid certificate that only the size limit refuses.
        cls.big_certificate = None
        if not shutil.which("openssl"):
            return
        with tempfile.TemporaryDirectory() as tmp:
            names = ",".join(f"DNS:host{i}.example.com" for i in range(120))
            subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                            "-nodes", "-subj", "/CN=big", "-days", "1", "-addext", f"subjectAltName={names}",
                            "-keyout", f"{tmp}/key", "-outform", "DER", "-out", f"{tmp}/cert"],
                           check=True, capture_output=True)
            cls.big_certificate = Path(f"{tmp}/cert").read_bytes()
        assert len(cls.big_certificate) > 2048, len(cls.big_certificate)

    def assert_file_digests(self, vector):
        pubkey = base64.b64decode(vector["pubkeyFile"])
        digests = {
            "pubkeyFileSHA256": hashlib.sha256(pubkey).hexdigest(),
            "pubkeyFileSHA384": hashlib.sha384(pubkey).hexdigest(),
            "tdxRTMR3": hashlib.sha384(bytes(48) + hashlib.sha384(pubkey).digest()).hexdigest(),
            "snpHostData": hashlib.sha256(pubkey).hexdigest(),
        }
        for name, got in digests.items():
            self.assertEqual(got, vector[name], f"{name} = {got}, want {vector[name]}")

    def test_vector_line(self):
        got = fetcher.launch_line(base64.b64decode(VECTORS["pubkeyFile"]).decode())
        want = {"url": URL, "key": "prod-db", "release_keys": [base64.b64decode(KEY)], "ca": None, "init": True}
        self.assertEqual(got, want, f"launch_line(vector pubkeyFile) = {got}, want {want}")
        self.assertEqual(line(VECTORS["document"]), VECTORS["line"])
        self.assert_file_digests(VECTORS)

    def test_vector_line_with_ca(self):
        pubkey = base64.b64decode(WITH_CA["pubkeyFile"])
        got = fetcher.launch_line(pubkey.decode())
        want = {"url": "https://keys.internal.example:8443/v1/release", "key": "prod-db",
                "release_keys": [base64.b64decode(KEY)], "ca": CA, "init": False}
        self.assertEqual(got, want, f"launch_line(withCA pubkeyFile) = {got}, want {want}")
        self.assertEqual(line(WITH_CA["document"]), WITH_CA["line"])
        self.assertEqual(hashlib.sha256(CA).hexdigest(), WITH_CA["caCertificateSHA256"])
        self.assert_file_digests(WITH_CA)

    def test_accepts(self):
        cases = {
            "without init": f'{{"url":"{URL}","key":"prod-db","releaseKeys":["{KEY}"]}}',
            "port and path": f'{{"url":"https://10.0.0.1:8443/a/b-c_d~e","key":"a.b_c-D9","releaseKeys":["{KEY}"]}}',
            "four keys": json.dumps({"url": URL, "key": "k", "releaseKeys": [
                base64.b64encode(bytes([i]) * 32).decode() for i in range(4)]}, separators=(",", ":")),
        }
        for name, document in cases.items():
            with self.subTest(name):
                got, want = fetcher.parse_document(document)["url"], json.loads(document)["url"]
                self.assertEqual(got, want, f"parse_document({document!r})[url] = {got!r}, want {want!r}")

    def test_refuses(self):
        def document(**fields):
            spec = {"url": URL, "key": "prod-db", "releaseKeys": [KEY], "init": True}
            spec.update(fields)
            return json.dumps({k: v for k, v in spec.items() if v is not None}, separators=(",", ":"))

        five = [base64.b64encode(bytes([i]) * 32).decode() for i in range(5)]
        cases = {
            "reordered fields": f'{{"key":"prod-db","url":"{URL}","releaseKeys":["{KEY}"],"init":true}}',
            "extra field": VECTORS["document"][:-1] + ',"note":"x"}',
            "duplicate field": VECTORS["document"][:-1] + ',"url":"' + URL + '"}',
            "space after colon": VECTORS["document"].replace('"url":', '"url": '),
            "leading space": " " + VECTORS["document"],
            "trailing space": VECTORS["document"] + " ",
            "carriage return": VECTORS["document"] + "\r",
            "escaped slash": VECTORS["document"].replace("https://", "https:\\/\\/"),
            "http": document(url="http://keys.example.com/v1/release"),
            "no host": document(url="https:///v1/release"),
            "user info": document(url="https://user@keys.example.com/v1/release"),
            "query": document(url=URL + "?a=b"),
            "fragment": document(url=URL + "#x"),
            "ampersand": document(url=URL + "&x"),
            "bad port": document(url="https://keys.example.com:99999/"),
            "empty port": document(url="https://keys.example.com:/v1"),
            "zero port": document(url="https://keys.example.com:0/v1"),
            "upper-case scheme": document(url="HTTPS://keys.example.com/v1"),
            "unclosed IPv6 bracket": document(url="https://[::1/v1"),
            "bracketed name": document(url="https://[x]/v1"),
            "non-ASCII url": document(url="https://kéys.example.com/v1"),
            "lone surrogate in url": VECTORS["document"].replace("keys.", "\\ud800keys."),
            "lone surrogate field": VECTORS["document"][:-1] + ',"\\ud800":1}',
            "non-ASCII release key": document(releaseKeys=["é"]),
            "deep nesting": "[" * 100000 + "]" * 100000,
            "long url": document(url="https://keys.example.com/" + "a" * 500),
            "empty key name": document(key=""),
            "dot": document(key="."),
            "dot dot": document(key=".."),
            "slash in key name": document(key="a/b"),
            "long key name": document(key="a" * 129),
            "no release keys": document(releaseKeys=[]),
            "five release keys": document(releaseKeys=five),
            "duplicate release keys": document(releaseKeys=[KEY, KEY]),
            "short release key": document(releaseKeys=[base64.b64encode(b"x" * 31).decode()]),
            "url-safe base64": document(releaseKeys=[base64.urlsafe_b64encode(b"\xfb" * 32).decode()]),
            "unpadded release key": document(releaseKeys=[KEY.rstrip("=")]),
            "release key not a string": document(releaseKeys=[1]),
            "init false": document(init=False),
            "init string": document(init="true"),
            "missing url": document(url=None),
            "array": "[]",
            "not JSON": "{",
        }
        for name, refused in cases.items():
            with self.subTest(name):
                with self.assertRaises(fetcher.Invalid, msg=f"parse_document({refused[:200]!r}) = accepted, want Invalid"):
                    fetcher.parse_document(refused)

    def test_ca(self):
        def document(ca, after_init=False):
            fields = '"url":"' + URL + '","key":"prod-db","releaseKeys":["' + KEY + '"]'
            ca = json.dumps(ca)
            return "{" + fields + (f',"init":true,"ca":{ca}}}' if after_init else f',"ca":{ca},"init":true}}')

        encoded = WITH_CA["caCertificate"]
        # 442 bytes encode with "==", so the last character before it carries
        # four padding bits; setting one is a second spelling of the same bytes.
        padded = base64.b64encode(CA + b"\0").decode()
        loose_bits = padded[:-3] + chr(ord(padded[-3]) + 1) + "=="
        self.assertEqual(base64.b64decode(loose_bits), CA + b"\0")
        spki = base64.b64encode(base64.b64decode(VECTORS["ephemeralPublicKey"])).decode()
        cases = {
            "url-safe alphabet": (encoded.replace("+", "-").replace("/", "_"), "standard base64"),
            "line break": (encoded[:64] + "\n" + encoded[64:], "standard base64"),
            "unpadded": (padded.rstrip("="), "standard base64"),
            "padding bits set": (loose_bits, "standard base64"),
            "empty": ("", "standard base64"),
            "not a string": (1, "standard base64"),
            "null": (None, "standard base64"),
            "two certificates": (base64.b64encode(CA + CA).decode(), "exactly one"),
            "trailing byte": (padded, "exactly one"),
            "truncated": (base64.b64encode(CA[:-1]).decode(), "exactly one"),
            "long-form length not minimal": (base64.b64encode(b"\x30\x81\x01\x00").decode(), "exactly one"),
            "public key, not a certificate": (spki, "not an X.509 certificate"),
            "empty sequence": (base64.b64encode(b"\x30\x00").decode(), "not an X.509 certificate"),
            "over 2048 bytes": (base64.b64encode(b"\x30\x82\x08\x00" + bytes(2048)).decode(), "at most 2048"),
        }
        if self.big_certificate:
            cases["valid certificate over 2048 bytes"] = (base64.b64encode(self.big_certificate).decode(), "at most 2048")
        for name, (ca, want) in cases.items():
            with self.subTest(name):
                refused = document(ca)
                with self.assertRaises(fetcher.Invalid, msg=f"parse_document(ca {name}) = accepted, want Invalid") as caught:
                    fetcher.parse_document(refused)
                self.assertIn(want, str(caught.exception), f"parse_document(ca {name}) = {caught.exception}, want {want!r}")
        with self.assertRaises(fetcher.Invalid, msg="parse_document(ca after init) = accepted, want Invalid"):
            fetcher.parse_document(document(encoded, after_init=True))
        before_keys = '{"url":"' + URL + '","key":"prod-db","ca":"' + encoded + '","releaseKeys":["' + KEY + '"]}'
        with self.assertRaises(fetcher.Invalid, msg="parse_document(ca before releaseKeys) = accepted, want Invalid"):
            fetcher.parse_document(before_keys)
        got = fetcher.parse_document(document(encoded))
        self.assertEqual((got["ca"], got["init"]), (CA, True), f"parse_document(ca and init) = {got}")

    def test_tls_context(self):
        system = fetcher.tls_context(None)
        self.assertEqual(system.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(system.check_hostname)
        pinned = fetcher.tls_context(CA)
        stats = pinned.cert_store_stats()
        self.assertEqual(stats["x509"], 1, f"tls_context(ca).cert_store_stats() = {stats}, want only the ca")
        self.assertEqual(pinned.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(pinned.check_hostname)
        self.assertTrue(pinned.verify_flags & ssl.VERIFY_X509_PARTIAL_CHAIN)

    def test_lines_in_the_file(self):
        ssh = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN3rqB042NenyM+fGqjpQ19oA+lo1FMJ+R4K9hwwfyw/ alice@example.com"
        workload = '# confos-oci-workload/v1 {"image":"ghcr.io/org/app@sha256:' + "a" * 64 + '"}'
        self.assertIsNone(fetcher.launch_line(f"{ssh}\n{workload}\n"))
        self.assertIsNotNone(fetcher.launch_line(f"{ssh}\n{workload}\n{VECTORS['line']}\n"))
        refused = {
            "two lines": f"{VECTORS['line']}\n{VECTORS['line']}\n",
            "no space after the marker": VECTORS["line"].replace("/v1 ", "/v1"),
            "two spaces after the marker": VECTORS["line"].replace("/v1 ", "/v1  "),
            "no space after the hash": VECTORS["line"].replace("# ", "#"),
            "indented": "  " + VECTORS["line"],
        }
        for name, text in refused.items():
            with self.subTest(name):
                with self.assertRaises(fetcher.Invalid, msg=f"launch_line({text!r}) = accepted, want Invalid"):
                    fetcher.launch_line(text)

    def test_file_bytes(self):
        ssh = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN3rqB042NenyM+fGqjpQ19oA+lo1FMJ+R4K9hwwfyw/ c"
        cases = {
            "LF": (f"{ssh}\n{VECTORS['line']}\n".encode(), "line"),
            "CRLF": (f"{ssh}\r\n{VECTORS['line']}\r\n".encode(), "Invalid"),
            # sshd reads this as one key line with a comment; so does the guest.
            "bare CR before the line": (f"{ssh}\r{VECTORS['line']}\n".encode(), "none"),
            "not UTF-8": (f"{VECTORS['line']}\n".encode() + b"\xff\n", "UnicodeDecodeError"),
        }
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "pubkey"
            for name, (data, want) in cases.items():
                with self.subTest(name):
                    path.write_bytes(data)
                    try:
                        line = fetcher.pubkey_line(str(path))
                        got = "none" if line is None else "line"
                    except (fetcher.Invalid, UnicodeDecodeError) as err:
                        got = "Invalid" if isinstance(err, fetcher.Invalid) else type(err).__name__
                    self.assertEqual(got, want, f"pubkey_line({data!r}) = {got}, want {want}")


class WireTests(unittest.TestCase):
    def setUp(self):
        self.public_key = base64.b64decode(VECTORS["ephemeralPublicKey"])
        self.wrapped = base64.b64decode(VECTORS["wrappedKey"])
        self.message = base64.b64decode(VECTORS["signedMessage"])
        self.signature = base64.b64decode(VECTORS["signature"])
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name

    def test_report_data(self):
        got = fetcher.report_data(VECTORS["keyName"], self.public_key).ljust(64, b"\0").hex()
        self.assertEqual(got, VECTORS["reportData"], f"report_data(vector) = {got}, want {VECTORS['reportData']}")

    def test_signed_message(self):
        got = fetcher.signed_message(VECTORS["keyName"], self.public_key, self.wrapped)
        self.assertEqual(got, self.message)

    @unittest.skipUnless(shutil.which("openssl"), "needs the openssl CLI")
    def test_signature(self):
        keys = [base64.b64decode(KEY)]
        self.assertTrue(fetcher.verify(keys, self.message, self.signature, self.dir))
        self.assertTrue(fetcher.verify([base64.b64decode(OTHER_KEY), *keys], self.message, self.signature, self.dir))
        self.assertFalse(fetcher.verify([base64.b64decode(OTHER_KEY)], self.message, self.signature, self.dir))
        flipped_signature = bytearray(self.signature)
        flipped_signature[10] ^= 1
        self.assertFalse(fetcher.verify(keys, self.message, bytes(flipped_signature), self.dir))
        flipped_message = bytearray(self.message)
        flipped_message[-1] ^= 0x80
        self.assertFalse(fetcher.verify(keys, bytes(flipped_message), self.signature, self.dir))

    def test_refusal_reason_is_cut_and_printable(self):
        got = fetcher.printable("\x1b[31mred\n" + "é" * 200)
        self.assertLessEqual(len(got.encode()), 256)
        self.assertTrue(got.isprintable(), got)
        self.assertTrue(got.startswith("?[31mred?"), got)


def serve_once(answer):
    """A loopback server that reads one request and calls answer(connection)."""
    listener = socket.create_server(("127.0.0.1", 0))

    def serve():
        with listener:
            connection, _ = listener.accept()
            with connection:
                data = b""
                while b"\r\n\r\n" not in data:
                    chunk = connection.recv(4096)
                    if not chunk:
                        return
                    data += chunk
                with contextlib.suppress(OSError):
                    answer(connection)

    threading.Thread(target=serve, daemon=True).start()
    return listener.getsockname()[1]


class PostTests(unittest.TestCase):
    def test_deadline_covers_the_exchange(self):
        def trickle(connection):
            connection.sendall(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            for _ in range(50):
                connection.sendall(b"x")
                time.sleep(0.1)

        def prompt(connection):
            connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")

        class SlowConnect(http.client.HTTPConnection):
            def connect(self):
                time.sleep(3)
                super().connect()

        cases = {
            "body trickled after Connection: close": (http.client.HTTPConnection, trickle),
            "slow connect": (SlowConnect, prompt),
        }
        for name, (connection_type, answer) in cases.items():
            with self.subTest(name):
                connection = connection_type("127.0.0.1", serve_once(answer), timeout=2)
                start = time.monotonic()
                with self.assertRaises(fetcher.Unavailable, msg=f"post({name}) = an answer, want Unavailable"):
                    fetcher.post(connection, "/", b"{}", 1 << 16, 0.5)
                elapsed = time.monotonic() - start
                self.assertLess(elapsed, 1, f"post({name}) took {elapsed:.1f} s, want the 0.5 s deadline")

    def test_later_address_answers(self):
        def prompt(connection):
            connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")

        create_connection = socket.create_connection

        def first_address_drops_syns(address, timeout, *args, **kwargs):
            time.sleep(timeout)
            return create_connection(address, timeout, *args, **kwargs)

        with unittest.mock.patch("socket.create_connection", first_address_drops_syns):
            connection = http.client.HTTPConnection("127.0.0.1", serve_once(prompt), timeout=1.5)
            got = fetcher.post(connection, "/", b"{}", 1 << 16, 1.5)
        self.assertEqual(got, (200, b"{}"), "post(first address drops SYNs) = an error, want the second's answer")


class WaitListeningTests(unittest.TestCase):
    def test_returns_once_listening(self):
        probe = socket.create_server(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        listeners = []
        timer = threading.Timer(0.5, lambda: listeners.append(socket.create_server(("127.0.0.1", port))))
        timer.start()
        start = time.monotonic()
        fetcher.wait_listening("127.0.0.1", port, 5)
        elapsed = time.monotonic() - start
        timer.join()
        for listener in listeners:
            listener.close()
        self.assertTrue(0.4 < elapsed < 2, f"wait_listening(listening after 0.5 s) took {elapsed:.1f} s, want about 0.5 s")

    def test_gives_up_after_the_wait(self):
        probe = socket.create_server(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        start = time.monotonic()
        fetcher.wait_listening("127.0.0.1", port, 0.5)
        elapsed = time.monotonic() - start
        self.assertLess(elapsed, 1.5, f"wait_listening(nothing listening, 0.5 s) took {elapsed:.1f} s")


    def test_quote_waits_for_a_late_attestation_api(self):
        probe = socket.create_server(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()

        def late_server():
            time.sleep(0.5)
            with socket.create_server(("127.0.0.1", port)) as listener:
                # The first connection is wait_listening's probe, which sends nothing.
                while True:
                    connection, _ = listener.accept()
                    with connection:
                        data = b""
                        while chunk := connection.recv(65536):
                            data += chunk
                            if b"\r\n\r\n" in data:
                                connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n"
                                                   b"Connection: close\r\n\r\n{}")
                                return

        threading.Thread(target=late_server, daemon=True).start()
        args = argparse.Namespace(attestation_api=f"http://127.0.0.1:{port}/attest", quote_timeout=5)
        self.assertEqual(fetcher.quote(args, bytes(48)), {}, "quote(attestation-api listening after 0.5 s) failed")


class StopTests(unittest.TestCase):
    def setUp(self):
        fetcher.Stop.pending = fetcher.Stop.busy = False
        self.addCleanup(setattr, fetcher.Stop, "pending", False)

    def test_idle_stop_exits_at_once(self):
        with self.assertRaises(SystemExit):
            fetcher.Stop.handle()

    def test_stop_waits_for_the_command(self):
        ran = []
        with self.assertRaises(SystemExit):
            with fetcher.Stop.deferred():
                fetcher.Stop.handle()
                ran.append("after the signal")
        self.assertEqual(ran, ["after the signal"], f"deferred() body = {ran}, want it to finish")
        self.assertFalse(fetcher.Stop.busy)


FAKE_TOOL = """#!/bin/sh
echo "$*" >> "$0.calls"
[ "$1" = status ] || exit 0
n=$(grep -c '^status' "$0.calls")
state=$(sed -n "${n}p" "$0.states")
[ -n "$state" ] || state=$(tail -n 1 "$0.states")
[ "$state" = fail ] && { echo boom >&2; exit 1; }
echo "$state"
"""


class RunTests(unittest.TestCase):
    """run() through the pubkey file, with a stand-in confos-user-data."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.tool = self.dir / "confos-user-data"
        self.tool.write_text(FAKE_TOOL)
        self.tool.chmod(0o755)
        self.attempts = []
        original = fetcher.attempt
        fetcher.attempt = lambda args, line, command: self.attempts.append(command) or False
        self.addCleanup(setattr, fetcher, "attempt", original)

    def run_fetcher(self, pubkey: bytes, states: list[str]):
        (self.dir / "pubkey").write_bytes(pubkey)
        (self.dir / "confos-user-data.states").write_text("\n".join(states) + "\n")
        args = argparse.Namespace(pubkey=str(self.dir / "pubkey"), confos_user_data=str(self.tool),
                                  run_dir=str(self.dir), initial_backoff=0.001, max_backoff=0.001)
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = fetcher.run(args)
        self.log = stderr.getvalue()
        calls = self.dir / "confos-user-data.calls"
        return code, calls.read_text().split("\n")[:-1] if calls.exists() else []

    def test_invalid_lines_are_refused_without_a_crash(self):
        bad = {
            "unclosed IPv6 bracket": VECTORS["line"].replace("keys.example.com", "[::1"),
            "non-ASCII release key": VECTORS["line"].replace(KEY, "é"),
            "deep nesting": "# confos-user-data-key/v1 " + "[" * 100000,
            "CRLF": VECTORS["line"] + "\r",
        }
        for name, text in bad.items():
            with self.subTest(name):
                got = self.run_fetcher(text.encode() + b"\n", ["locked"])
                self.assertEqual(got, (0, []), f"run({name}) = {got}, want (0, []): refused, nothing run")

    def test_states(self):
        n, m = fetcher.MAX_WAITS, fetcher.MAX_OPEN_WAITS
        cases = {
            "unlocked": (["unlocked"], ["status"], []),
            "locked, then unlocked by hand": (["locked", "locked", "unlocked"], ["status"] * 3, ["unlock", "unlock"]),
            "blank, init": (["uninitialised", "unlocked"], ["status"] * 2, ["init"]),
            "foreign": (["foreign"], ["status"], []),
            # A manual unlock is between open and mount: wait, run nothing.
            "open, then unlocked": (["open"] * m + ["unlocked"], ["status"] * (m + 1), []),
            # Left open by a failed command: give up, never lock it.
            "open for good": (["open"], ["status"] * (m + 1), []),
            "open waits reset": (["open"] * m + ["locked"] + ["open"] * m + ["unlocked"],
                                 ["status"] * (2 * m + 2), ["unlock"]),
            "disk shows up late": (["absent", "fail", "locked", "unlocked"], ["status"] * 4, ["unlock"]),
            "disk never shows up": (["absent"], ["status"] * (n + 1), []),
            "status keeps failing": (["fail"], ["status"] * (n + 1), []),
            "waits reset between failures": (["fail"] * n + ["locked"] + ["fail"] * n + ["unlocked"],
                                             ["status"] * (2 * n + 2), ["unlock"]),
        }
        for name, (states, want_calls, want_attempts) in cases.items():
            with self.subTest(name):
                (self.dir / "confos-user-data.calls").unlink(missing_ok=True)
                self.attempts.clear()
                got = self.run_fetcher(VECTORS["line"].encode() + b"\n", states)
                self.assertEqual(got, (0, want_calls), f"run({states}) = {got}, want {(0, want_calls)}")
                self.assertEqual(self.attempts, want_attempts,
                                 f"run({states}) attempts = {self.attempts}, want {want_attempts}")

    def test_open_for_good_says_how_to_recover(self):
        self.run_fetcher(VECTORS["line"].encode() + b"\n", ["open"])
        self.assertIn("still open but not mounted; giving up", self.log)
        self.assertIn("confos-user-data lock", self.log)

    def test_stale_attempt_directories_are_removed(self):
        stale = self.dir / "user-data-key.abc"
        stale.mkdir()
        (stale / "ephemeral.pem").write_text("x")
        self.run_fetcher(VECTORS["line"].encode() + b"\n", ["unlocked"])
        self.assertFalse(stale.exists(), f"run() left {stale}")


@unittest.skipUnless(shutil.which("openssl"), "needs the openssl CLI")
class ReleaseTests(unittest.TestCase):
    """release() against an in-process key-release service."""

    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.signer = os.path.join(cls.tmp.name, "release.pem")
        subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", cls.signer], check=True)
        der = subprocess.run(["openssl", "pkey", "-in", cls.signer, "-pubout", "-outform", "DER"],
                             check=True, capture_output=True).stdout
        cls.line = {"url": URL, "key": "prod-db", "release_keys": [der[-32:]], "ca": None, "init": False}

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def setUp(self):
        for name, stand_in in (("quote", lambda args, digest: {}), ("post", self.post)):
            self.addCleanup(setattr, fetcher, name, getattr(fetcher, name))
            setattr(fetcher, name, stand_in)
        workdir = tempfile.TemporaryDirectory()
        self.addCleanup(workdir.cleanup)
        self.workdir = workdir.name
        self.answer = None

    def openssl(self, *args, input=None):
        return subprocess.run(["openssl", *args], input=input, check=True, capture_output=True).stdout

    def post(self, connection, path, body, limit, deadline):
        request = json.loads(body)
        der = base64.b64decode(request["publicKey"])
        public = os.path.join(self.workdir, "service-public")
        message = os.path.join(self.workdir, "service-message")
        Path(public).write_bytes(der)
        wrapped = self.openssl("pkeyutl", "-encrypt", "-pubin", "-keyform", "DER", "-inkey", public,
                               "-pkeyopt", "rsa_padding_mode:oaep", "-pkeyopt", "rsa_oaep_md:sha256",
                               "-pkeyopt", "rsa_mgf1_md:sha256", input=self.disk_key)
        Path(message).write_bytes(fetcher.signed_message(request["key"], der, wrapped))
        signature = self.openssl("pkeyutl", "-sign", "-inkey", self.signer, "-rawin", "-in", message)
        answer = {"version": fetcher.RELEASE_VERSION, "wrappedKey": base64.b64encode(wrapped).decode(),
                  "signature": base64.b64encode(signature).decode()}
        answer = self.edit(answer) if self.edit else answer
        return 200, json.dumps(answer).encode()[:limit + 1]

    def test_answers(self):
        cases = {
            "32-byte key": (32, None, "released"),
            "256-byte key": (256, None, "released"),
            "16-byte key": (16, None, "the disk key must be"),
            "257-byte key": (257, None, "the disk key must be"),
            "short wrappedKey": (32, lambda a: {**a, "wrappedKey": a["wrappedKey"][:-8]}, "wrong length"),
            "short signature": (32, lambda a: {**a, "signature": base64.b64encode(
                base64.b64decode(a["signature"])[:63]).decode()}, "wrong length"),
            "non-ASCII signature": (32, lambda a: {**a, "signature": "é"}, "must be base64"),
            "valid but over 64 KiB": (32, lambda a: {**a, "pad": "x" * (64 << 10)}, "more than 65536 bytes"),
        }
        for name, (size, edit, want) in cases.items():
            with self.subTest(name):
                self.disk_key, self.edit = os.urandom(size), edit
                try:
                    key = bytes(fetcher.release(argparse.Namespace(timeout=1), self.line, self.workdir))
                    got = "released" if key == self.disk_key else f"another key {key.hex()[:16]}"
                except fetcher.Unavailable as err:
                    got = str(err)
                self.assertIn(want, got, f"release({name}) = {got!r}, want {want!r}")


@unittest.skipUnless(shutil.which("openssl"), "needs the openssl CLI")
class DestinationTests(unittest.TestCase):
    """The host and port release() and quote() connect to."""

    def destinations(self, url, attestation_api):
        got = []

        def post(connection, path, *_):
            got.append((connection.host, connection.port, path))
            return (200, b"{}") if len(got) == 1 else (500, b"")

        args = argparse.Namespace(attestation_api=attestation_api, quote_timeout=1, timeout=1)
        line = {"url": url, "key": "prod-db", "release_keys": [bytes(32)], "ca": None, "init": False}
        with (tempfile.TemporaryDirectory() as workdir,
              unittest.mock.patch.object(fetcher, "post", post),
              unittest.mock.patch.object(fetcher, "wait_listening") as wait_listening):
            with self.assertRaisesRegex(fetcher.Unavailable, "answered 500"):
                fetcher.release(args, line, workdir)
        self.assertEqual(wait_listening.call_args.args[:2], got[0][:2])
        return got

    def test_destinations(self):
        cases = {
            "name": ("keys.example.com", ("keys.example.com", None)),
            "name and port": ("keys.example.com:8443", ("keys.example.com", 8443)),
            "IPv6 ending in digits": ("[2001:db8::1]", ("2001:db8::1", None)),
            "IPv6 ending in letters": ("[2001:db8::abcd]", ("2001:db8::abcd", None)),
            "IPv6 and port": ("[2001:db8::1]:8443", ("2001:db8::1", 8443)),
        }
        for name, (netloc, (host, port)) in cases.items():
            with self.subTest(name):
                got = self.destinations(f"https://{netloc}/v1/release", f"http://{netloc}/attest")
                want = [(host, port or 80, "/attest"), (host, port or 443, "/v1/release")]
                self.assertEqual(got, want, f"release({netloc}) connects to {got}, want {want}")


class UnitTests(unittest.TestCase):
    def test_unit(self):
        text = "\n".join(line for line in UNIT.read_text().splitlines() if not line.startswith("#"))
        self.assertIn("enable general-purpose-user-data-key.service", PRESET.read_text().splitlines())
        self.assertIn("ExecStart=/usr/lib/confai/general-purpose-user-data-key", text)
        self.assertIn("Type=exec", text)
        self.assertIn("KillMode=mixed", text)
        self.assertIn("TimeoutStopSec=infinity", text)
        self.assertIn("RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6", text.splitlines())
        # A unit that the runtime waits for would deadlock confos-user-data's
        # systemctl start; a mount namespace would hide the mount.
        for word in ("Before=", "ProtectSystem", "PrivateTmp", "PrivateDevices", "ProtectHome", "PrivateMounts",
                     "ReadOnlyPaths", "TemporaryFileSystem"):
            self.assertNotIn(word, text)
        source = FETCHER.read_text()
        self.assertNotIn("--wipe", source)
        self.assertNotIn("urllib.request", source)


if __name__ == "__main__":
    unittest.main()
