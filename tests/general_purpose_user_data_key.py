#!/usr/bin/env python3
"""The user-data key fetcher's launch line, report data and signature check,
against the golden vectors of confos-user-data-key/v1."""

import base64
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
EXTRA = ROOT / "mkosi/base/mkosi.profiles/general-purpose/mkosi.extra"
FETCHER = EXTRA / "usr/lib/confai/general-purpose-user-data-key"
UNIT = EXTRA / "usr/lib/systemd/system/general-purpose-user-data-key.service"
PRESET = EXTRA / "usr/lib/systemd/system-preset/20-general-purpose.preset"
VECTORS = json.loads((ROOT / "tests/fixtures/user-data-key/vectors.json").read_text())
URL = "https://keys.example.com/v1/release"
KEY = VECTORS["releaseKey"]
OTHER_KEY = base64.b64encode(bytes(range(32))).decode()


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
    def test_vector_line(self):
        got = fetcher.launch_line(base64.b64decode(VECTORS["pubkeyFile"]).decode())
        want = {"url": URL, "key": "prod-db", "release_keys": [base64.b64decode(KEY)], "init": True}
        self.assertEqual(got, want, f"launch_line(vector pubkeyFile) = {got}, want {want}")
        self.assertEqual(line(VECTORS["document"]), VECTORS["line"])

    def test_accepts(self):
        cases = {
            "without init": f'{{"url":"{URL}","key":"prod-db","releaseKeys":["{KEY}"]}}',
            "port and path": f'{{"url":"https://10.0.0.1:8443/a/b-c_d~e","key":"a.b_c-D9","releaseKeys":["{KEY}"]}}',
            "four keys": json.dumps({"url": URL, "key": "k", "releaseKeys": [
                base64.b64encode(bytes([i]) * 32).decode() for i in range(4)]}, separators=(",", ":")),
        }
        for name, document in cases.items():
            with self.subTest(name):
                got = fetcher.parse_document(document)
                self.assertEqual(got["url"], json.loads(document)["url"])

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
                with self.assertRaises(fetcher.Invalid, msg=f"parse_document({refused!r}) accepted"):
                    fetcher.parse_document(refused)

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
        }
        for name, text in refused.items():
            with self.subTest(name):
                with self.assertRaises(fetcher.Invalid):
                    fetcher.launch_line(text)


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


class UnitTests(unittest.TestCase):
    def test_unit(self):
        text = "\n".join(line for line in UNIT.read_text().splitlines() if not line.startswith("#"))
        self.assertIn("enable general-purpose-user-data-key.service", PRESET.read_text().splitlines())
        self.assertIn("ExecStart=/usr/lib/confai/general-purpose-user-data-key", text)
        self.assertIn("Type=exec", text)
        self.assertIn("KillMode=mixed", text)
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
