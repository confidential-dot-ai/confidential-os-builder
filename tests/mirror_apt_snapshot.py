#!/usr/bin/env python3
import importlib.machinery
import importlib.util
import lzma
from pathlib import Path
import tempfile
import types
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "bin/mirror-apt-snapshot"
loader = importlib.machinery.SourceFileLoader("mirror_apt_snapshot", str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
module = importlib.util.module_from_spec(spec)
loader.exec_module(module)

OURS = "https://confosaptmirrorae526a.blob.core.windows.net/ubuntu"
SNAPSHOT = "https://snapshot.ubuntu.com/ubuntu"


def sandbox(directory, stamp, suites, types="deb"):
    (directory / "etc/apt/sources.list.d").mkdir(parents=True)
    (directory / "etc/apt/mirrors").mkdir(parents=True)
    (directory / "etc/apt/mirrors/ubuntu.list").write_text(
        f"{OURS}/{stamp}\tpriority:1\n{SNAPSHOT}/{stamp}\tpriority:2\n")
    (directory / "etc/apt/sources.list.d/ubuntu.sources").write_text(
        f"Types: {types}\nURIs: mirror+file:/etc/apt/mirrors/ubuntu.list\nSuites: {suites}\nComponents: main universe\n")


def packages(*entries):
    return "".join(
        f"Package: {name}\nVersion: {version}\nArchitecture: {arch}\n"
        f"Filename: pool/main/{name[0]}/{name}/{name}_{version}_{arch}.deb\nSize: 1\nSHA256: {'0' * 64}\n\n"
        for name, version, arch in entries).encode()


class MirrorAptSnapshotTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        sandbox(self.root / "mkosi/base/mkosi.sandbox", "20261206T000000Z", "resolute resolute-updates", "deb deb-src")
        self.engine = self.root / "mirrors/engine/20261206T000000Z"
        sandbox(self.engine, "20261206T000000Z", "noble noble-updates")

    def test_mirrors_directories_are_their_own_sets(self):
        suites = {(s.group, s.suite): s for s in module.pinned_suites(self.root, "amd64")}
        self.assertEqual(set(suites), {
            ("mkosi", "resolute"), ("mkosi", "resolute-updates"),
            ("mirrors/engine/20261206T000000Z", "noble"), ("mirrors/engine/20261206T000000Z", "noble-updates")})
        noble = suites["mirrors/engine/20261206T000000Z", "noble"]
        self.assertEqual((noble.ours, noble.upstream), (f"{OURS}/20261206T000000Z", f"{SNAPSHOT}/20261206T000000Z"))
        self.assertEqual((noble.components, noble.arches, noble.source), ({"main", "universe"}, {"amd64"}, False))
        self.assertTrue(suites["mkosi", "resolute"].source)

    def test_package_list_takes_exact_entries_of_its_own_set(self):
        (self.engine / "packages").write_text(
            "# closure\ncurl:amd64=8.5.0-2ubuntu10.6\ntzdata:all=2024a-3ubuntu1.1\ngone:amd64=1.0\n")
        indices = {
            "resolute": packages(("curl", "8.14.1-2", "amd64")),
            "resolute-updates": packages(),
            "noble": packages(("curl", "8.5.0-2ubuntu10", "amd64"), ("tzdata", "2024a-3ubuntu1.1", "all")),
            "noble-updates": packages(("curl", "8.5.0-2ubuntu10.6", "amd64"), ("curl", "8.5.0-2ubuntu10.7", "amd64")),
        }
        args = types.SimpleNamespace(root=self.root, arch="amd64", dry_run=True, work=self.root / "work",
                                     jobs=2, cache=[], package=[], keyring=None)
        mirror = module.Mirror(args)
        mirror.uploader.put = lambda url, path: None

        def suite_files(suite):
            staged = mirror.stage(suite.suite, lzma.compress(indices[suite.suite]))
            return ("InRelease", "Release", "Release.gpg"), {"main/binary-amd64/Packages.xz": (staged, "digest")}

        fetched = []
        mirror.suite_files = suite_files
        mirror.fetch_deb = lambda ours, upstream, entry, debs: fetched.append((ours, entry["Package"], entry["Version"]))
        self.assertEqual(mirror.run(), 1)
        self.assertEqual(sorted(fetched), [
            (f"{OURS}/20261206T000000Z", "curl", "8.5.0-2ubuntu10.6"),
            (f"{OURS}/20261206T000000Z", "tzdata", "2024a-3ubuntu1.1")])
        self.assertEqual(mirror.missing, ["gone:amd64=1.0 (mirrors/engine/20261206T000000Z)"])


if __name__ == "__main__":
    unittest.main()
