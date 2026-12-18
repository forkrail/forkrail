"""Offline checks for the optional static build layer: python3 deploy/aws/builder/test_layers.py."""

import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

import layers


class Node27(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.archive = Path(work.name) / "node.tar.xz"
        self.out = Path(work.name) / "layer.tar"
        self.lib = Path(work.name) / "libatomic.so.1"
        self.lib.write_bytes(b"\x7fELF" + bytes(14) + (183).to_bytes(2, "little"))

    def distribution(self, *, skip=None, target=None):
        root = "node-v27.0.0-alpha.1-linux-arm64"
        with tarfile.open(self.archive, "w:xz") as src:
            for name in ("bin/node", "lib/node_modules/npm/bin/npm-cli.js", "lib/node_modules/npm/bin/npx-cli.js", "share/man/man1/node.1"):
                if name != skip:
                    src.addfile(layers.entry(f"{root}/{name}", 0o755, size=1), io.BytesIO(b"x"))
            for tool in ("npm", "npx"):
                link = layers.entry(f"{root}/bin/{tool}", 0o777, tarfile.SYMTYPE)
                link.linkname = target or f"../lib/node_modules/npm/bin/{tool}-cli.js"
                src.addfile(link)
        return hashlib.sha256(self.archive.read_bytes()).hexdigest()

    def test_reproducible_and_separate_from_the_default_node(self):
        checksum = self.distribution()
        layers.node27(self.out, self.archive, checksum, self.lib)
        first = self.out.read_bytes()
        with tarfile.open(self.out) as layer:
            self.assertEqual(layer.getmember("opt/node27/bin/npm").linkname, "../lib/node_modules/npm/bin/npm-cli.js")
            self.assertEqual(layer.extractfile("usr/lib64/libatomic.so.1").read(), self.lib.read_bytes())
            self.assertIn("opt/node27/bin/node", layer.getnames())
            self.assertFalse(any(name.startswith("var/lang/") or "/share/" in name for name in layer.getnames()))
        layers.node27(self.out, self.archive, checksum, self.lib)
        self.assertEqual(self.out.read_bytes(), first)

    def test_refuses_unverified_or_incomplete_tools(self):
        self.distribution()
        with self.assertRaisesRegex(SystemExit, "SHA256"):
            layers.node27(self.out, self.archive, "0" * 64, self.lib)
        for skip in ("bin/node", "lib/node_modules/npm/bin/npm-cli.js"):
            with self.assertRaisesRegex(SystemExit, "has no"):
                layers.node27(self.out, self.archive, self.distribution(skip=skip), self.lib)
        with self.assertRaisesRegex(SystemExit, "unexpected link"):
            layers.node27(self.out, self.archive, self.distribution(target="/bin/npm"), self.lib)
        self.lib.write_bytes(b"wrong architecture")
        with self.assertRaisesRegex(SystemExit, "arm64"):
            layers.node27(self.out, self.archive, self.distribution(), self.lib)


if __name__ == "__main__":
    unittest.main()
