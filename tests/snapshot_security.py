#!/usr/bin/env python3
"""Check snapshot-security against a fake snapshot archive."""

import gzip
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / ".github/scripts/snapshot-security"


def stanza(name, version, depends="", source=None, extra=""):
    lines = [f"Package: {name}", f"Version: {version}"]
    if source:
        lines.append(f"Source: {source}")
    if depends:
        lines.append(f"Depends: {depends}")
    initial = (source or name)[0]
    lines.append(f"Filename: pool/main/{initial}/{source or name}/{name}_{version}_amd64.deb")
    return "\n".join(lines) + extra + "\n"


class SnapshotSecurityTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        self.archive = self.root / "archive"
        self.changelogs = self.root / "changelogs"
        mkosi = self.root / "mkosi/base"
        (mkosi / "mkosi.conf.d").mkdir(parents=True)
        (mkosi / "mkosi.conf").write_text(
            "[Content]\nPackages=\n    # comment\n    curl\n    alt-user\n[Build]\nToolsTree=default\n"
        )
        (mkosi / "mkosi.conf.d/tools.conf").write_text("[Build]\nToolsTreePackages=jq,xz-utils\n")
        (mkosi / "mkosi.extra/etc").mkdir(parents=True)
        (mkosi / "mkosi.extra/etc/ignored.conf").write_text("Packages=unrelated\n")

        release = (
            stanza("curl", "8.0-1", depends="libcurl4t64 (>= 8.0)")
            + "\n" + stanza("libcurl4t64", "8.0-1", source="curl")
            + "\n" + stanza("jq", "1.8-1")
            + "\n" + stanza("xz-utils", "5.6-1")
            + "\n" + stanza("alt-user", "1-1", depends="virtual-thing | other")
            + "\n" + stanza("provider-b", "1-1", extra="\nProvides: virtual-thing")
            + "\n" + stanza("provider-a", "1-1", extra="\nProvides: virtual-thing (= 1)")
            + "\n" + stanza("base-files", "1-1", extra="\nEssential: yes")
            + "\n" + stanza("unrelated", "1-1")
        )
        old_security = stanza("jq", "1.8-1ubuntu0.1")
        new_security = (
            stanza("curl", "8.0-1ubuntu0.1", depends="libcurl4t64")
            + "\n" + stanza("libcurl4t64", "8.0-1ubuntu0.1", source="curl")
            + "\n" + stanza("jq", "1.8-1ubuntu0.1")
            + "\n" + stanza("xz-utils", "5.6-1")
            + "\n" + stanza("provider-a", "1-1ubuntu0.1", extra="\nProvides: virtual-thing")
            + "\n" + stanza("base-files", "1-1ubuntu0.1", extra="\nEssential: yes")
            + "\n" + stanza("unrelated", "1-1ubuntu0.1")
        )
        updates_new = stanza("xz-utils", "5.6-1ubuntu1")
        self.write("OLD", "resolute", release)
        self.write("OLD", "resolute-updates", "")
        self.write("OLD", "resolute-security", old_security)
        self.write("NEW", "resolute", release)
        self.write("NEW", "resolute-updates", updates_new)
        self.write("NEW", "resolute-security", new_security)

        changelog = self.changelogs / "pool/main/c/curl/curl_8.0-1ubuntu0.1/changelog"
        changelog.parent.mkdir(parents=True)
        changelog.write_text(
            "curl (8.0-1ubuntu0.1) resolute-security; urgency=medium\n\n"
            "  * SECURITY UPDATE: CVE-2026-1111 and CVE-2026-2222\n\n"
            "curl (8.0-1) resolute; urgency=medium\n\n  * CVE-2020-0001\n"
        )

    def tearDown(self):
        self.directory.cleanup()

    def write(self, snapshot, suite, text):
        for component in ("main", "universe"):
            path = self.archive / snapshot / "dists" / suite / component / "binary-amd64/Packages.gz"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(gzip.compress(text.encode() if component == "main" else b""))

    def run_script(self, *roots):
        result = subprocess.run(
            [
                sys.executable, str(SCRIPT),
                f"--archive={self.archive.as_uri()}",
                f"--changelogs={self.changelogs.as_uri()}",
                *(f"--root={root}" for root in roots),
                "OLD", "NEW", str(self.root / "mkosi/base"),
            ],
            capture_output=True, text=True, check=True,
        )
        return result.stdout.splitlines()

    def test_reports_only_updates_in_the_closure(self):
        got = self.run_script()
        want = [
            "- `base-files`: `1-1` -> `1-1ubuntu0.1` (changelog unavailable)",
            "- `curl` (`libcurl4t64`): `8.0-1` -> `8.0-1ubuntu0.1` (CVE-2026-1111, CVE-2026-2222)",
            "- `provider-a`: `1-1` -> `1-1ubuntu0.1` (changelog unavailable)",
        ]
        self.assertEqual(got, want)

    def test_extra_root_joins_the_closure(self):
        got = [line for line in self.run_script("unrelated") if "unrelated" in line]
        self.assertEqual(got, ["- `unrelated`: `1-1` -> `1-1ubuntu0.1` (changelog unavailable)"])


class CompareVersionsTests(unittest.TestCase):
    def test_compare_versions(self):
        import importlib.machinery
        import importlib.util

        loader = importlib.machinery.SourceFileLoader("snapshot_security", str(SCRIPT))
        spec = importlib.util.spec_from_loader("snapshot_security", loader)
        module = importlib.util.module_from_spec(spec)
        loader.exec_module(module)
        for a, b, want in [
            ("1.0", "1.0", 0),
            ("1.0~rc1", "1.0", -1),
            ("1:1.0", "2.0", 1),
            ("2.43-2ubuntu2.10", "2.43-2ubuntu2.9", 1),
            ("0.10.0-1ubuntu2~26.04.1", "0.10.0-1ubuntu2~26.04.2", -1),
            ("1.5.7+dfsg-3", "1.5.7+dfsg-3ubuntu0.1", -1),
            ("1.0a", "1.0+", -1),
        ]:
            with self.subTest(a=a, b=b):
                self.assertEqual(module.compare_versions(a, b), want)


if __name__ == "__main__":
    unittest.main()
