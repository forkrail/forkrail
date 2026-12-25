#!/usr/bin/env python3
"""Tests of layers.py's GCC layer, on a small made-up build image, and its Bun layer:

  python3 deploy/aws/builder/test_layers.py
"""

import contextlib
import io
import os
import sqlite3
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import layers  # noqa: E402

LIB = "usr/lib/gcc/aarch64-amazon-linux/11"
EXEC = "usr/libexec/gcc/aarch64-amazon-linux/11"
ELF = b"\x7fELF" + bytes(14) + (183).to_bytes(2, "little")
PACKAGES = {
    "gcc": ["usr/bin/aarch64-amazon-linux-gcc", "usr/bin/gcc", "usr/bin/lto-dump", f"{EXEC}/collect2", f"{LIB}/crtbeginS.o", f"{LIB}/include/stddef.h", f"{LIB}/libasan.so.6.0.0", "usr/share/man/man1/gcc.1.gz"],
    "gcc-c++": ["usr/bin/aarch64-amazon-linux-c++", "usr/bin/g++", f"{EXEC}/cc1plus"],
    "cpp": [f"{EXEC}/cc1"],
    "binutils": [f"usr/bin/{t}" for t in ("as", "ld.bfd", "ar", "ranlib", "nm", "strip", "objcopy", "gprof")] + ["usr/lib64/libbfd-2.41.so"],
    "make": ["usr/bin/make"],
    "guile22": ["usr/lib64/libguile-2.2.so.1", "usr/lib64/guile/2.2/ccache/boot-9.go", "usr/bin/guile"],
    "glibc": ["usr/lib64/libc.so.6", "usr/lib64/libm.so.6", "usr/lib64/libresolv.so.2", "usr/lib/ld-linux-aarch64.so.1", "usr/lib64/libnss_dns.so.2"],
    "glibc-devel": ["usr/lib64/libc.so", "usr/lib64/crti.o", "usr/include/stdio.h"],
    "libstdc++-devel": [f"{LIB}/libstdc++.so", "usr/include/c++/11/vector"],
    "kernel6.18-headers": ["usr/include/linux/types.h"],
    "openssl-devel": ["usr/include/openssl/ssl.h", "usr/lib64/libssl.so", "usr/share/licenses/openssl-devel/LICENSE.txt"],
}
# Each package the layer takes files from has its licence there, as Amazon Linux's packages do.
for _name in ("gcc", "binutils", "make", "glibc", "libstdc++-devel"):
    PACKAGES[_name] = PACKAGES[_name] + [f"usr/share/licenses/{_name}/COPYING"]
IMAGE_NAME = "public.ecr.aws/sam/build-provided.al2023@sha256:0123"


def header(name, files):
    """An RPM header as the database keeps it: the package's name and its files' names and folders."""
    folders = sorted({os.path.dirname(f) for f in files})
    strings = lambda values: b"".join(v.encode() + b"\0" for v in values)
    numbers = struct.pack(f">{len(files)}I", *(folders.index(os.path.dirname(f)) for f in files))
    parts = [
        (1000, 6, strings([name]), 1),
        (1001, 6, strings(["11.5.0"]), 1),
        (1002, 6, strings(["5.amzn2023.0.5"]), 1),
        (1116, 4, numbers, len(files)),
        (1117, 8, strings(os.path.basename(f) for f in files), len(files)),
        (1118, 8, strings(f"/{d}/" for d in folders), len(folders)),
    ]
    index, data = b"", b""
    for tag, kind, value, count in parts:
        index += struct.pack(">IIII", tag, kind, len(data), count)
        data += value
    return struct.pack(">II", len(parts), len(data)) + index + data


def image(path, packages):
    with tempfile.TemporaryDirectory() as folder:
        file = os.path.join(folder, "rpmdb.sqlite")
        db = sqlite3.connect(file)
        db.execute("CREATE TABLE Packages (hnum INTEGER PRIMARY KEY, blob BLOB)")
        db.executemany("INSERT INTO Packages (blob) VALUES (?)", [(header(n, f),) for n, f in packages.items()])
        db.commit()
        db.close()
        with open(file, "rb") as f:
            rows = f.read()
    with tarfile.open(path, "w") as dst:
        for name in [f for files in packages.values() for f in files] + ["usr/bin/nobodys"]:
            info = tarfile.TarInfo(name)
            # g++ and gcc are hard links, as AWS's image has them.
            if name in ("usr/bin/gcc", "usr/bin/g++"):
                info.type = tarfile.LNKTYPE
                info.linkname = "usr/bin/aarch64-amazon-linux-" + {"gcc": "gcc", "g++": "c++"}[name.split("/")[-1]]
                dst.addfile(info)
                continue
            info.size, info.mode = 1, 0o755
            dst.addfile(info, io.BytesIO(b"x"))
        info = tarfile.TarInfo("var/lib/rpm/rpmdb.sqlite")
        info.size = len(rows)
        dst.addfile(info, io.BytesIO(rows))


class Gcc(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.image, self.out, self.spawn = (os.path.join(folder.name, f) for f in ("image.tar", "gcc.tar", "make-spawn.so"))
        with open(self.spawn, "wb") as f:
            f.write(ELF)

    def layer(self, packages):
        image(self.image, packages)
        with contextlib.redirect_stderr(io.StringIO()):
            layers.gcc(self.out, self.image, self.spawn, IMAGE_NAME)
        with tarfile.open(self.out) as src:
            return {m.name: (m, src.extractfile(m).read().decode(errors="replace") if m.isfile() else None) for m in src}

    def test_the_compiler_is_apart_from_everything_else(self):
        made = self.layer(PACKAGES)
        # Not one file where pip, Cargo or a shell looks for a compiler, a header or a library.
        self.assertEqual({n.split("/")[0] for n in made}, {"opt"})
        self.assertTrue(all(n == "opt" or n == "opt/gcc" or n.startswith("opt/gcc/") for n in made))
        for file in (f"{EXEC}/cc1plus", f"{LIB}/libstdc++.so", "usr/include/c++/11/vector", "usr/include/linux/types.h", "usr/lib64/libc.so.6", "own/libbfd-2.41.so", "own/libguile-2.2.so.1"):
            self.assertIn(f"opt/gcc/{file}", made)
        # Other packages' headers and libraries, and what an addon's build doesn't use, stay out.
        for part in ("openssl", "libssl", "libnss", "libasan", "lto-dump", "gprof", "ccache", "bin/guile", "man1", "nobodys"):
            self.assertFalse([n for n in made if part in n], part)
        self.assertEqual(made["opt/gcc/usr/bin/gcc"][0].linkname, "opt/gcc/usr/bin/aarch64-amazon-linux-gcc")
        self.assertEqual(made["opt/gcc/lib64"][0].linkname, "usr/lib64")

    def test_every_folder_comes_before_what_is_in_it(self):
        # Lambda refuses an image otherwise (MissingParentDirectory).
        seen = set()
        for name, (member, _) in self.layer(PACKAGES).items():
            parent = os.path.dirname(name)
            self.assertTrue(not parent or parent in seen, f"{name} before {parent}")
            if member.isdir():
                seen.add(name)

    def test_its_programs_use_its_own_headers_and_libraries(self):
        made = self.layer(PACKAGES)
        self.assertEqual(made["opt/gcc/cc-bin/c++"][1], '#!/bin/bash\nLD_LIBRARY_PATH=/opt/gcc/own exec /opt/gcc/usr/bin/g++ --sysroot=/opt/gcc "$@"\n')
        # make alone gets the library it needs in Lambda, and calls itself by the script's name.
        self.assertEqual(made["opt/gcc/cc-bin/make"][1], '#!/bin/bash\nLD_PRELOAD=/opt/gcc/own/make-spawn.so LD_LIBRARY_PATH=/opt/gcc/own exec -a "$0" /opt/gcc/usr/bin/make "$@"\n')
        self.assertEqual([n for n, (_, text) in made.items() if text and "LD_PRELOAD" in text], ["opt/gcc/cc-bin/make"])
        self.assertIn("opt/gcc/own/make-spawn.so", made)
        self.assertTrue(all(made[f"opt/gcc/cc-bin/{t}"][0].mode == 0o755 for t in layers.GCC_TOOLS))

    def test_the_licences_and_the_source_go_with_it(self):
        made = self.layer(PACKAGES)
        for package in ("gcc", "binutils", "make", "glibc", "libstdc++-devel"):
            self.assertIn(f"opt/gcc/licenses/{package}/COPYING", made)
        # Not the licence of a package none of whose files it takes.
        self.assertNotIn("opt/gcc/licenses/openssl-devel/LICENSE.txt", made)
        source = made["opt/gcc/SOURCE.txt"][1]
        self.assertIn(IMAGE_NAME, source)
        self.assertIn("  gcc-11.5.0-5.amzn2023.0.5\n", source)
        self.assertIn("dnf download --source", source)
        self.assertNotIn("openssl", source)

    def test_no_layer_without_the_gpl_programs_licences(self):
        for package in ("gcc", "binutils", "make"):
            packages = {n: [f for f in files if not (n == package and f.startswith("usr/share/licenses/"))] for n, files in PACKAGES.items()}
            with self.assertRaises(SystemExit) as stopped:
                self.layer(packages)
            self.assertIn(f"{package}'s licence", str(stopped.exception))

    def test_an_image_without_a_needed_file_makes_no_layer(self):
        for package, file in (("make", "usr/bin/make"), ("gcc-c++", f"{EXEC}/cc1plus"), ("glibc-devel", "usr/include/stdio.h")):
            packages = {n: [f for f in files if (n, f) != (package, file)] for n, files in PACKAGES.items()}
            with self.assertRaises(SystemExit) as stopped:
                self.layer({n: f for n, f in packages.items() if f})
            self.assertIn(file.split("/")[-1], str(stopped.exception))


class Bun(unittest.TestCase):
    def test_its_licence_goes_beside_it(self):
        with tempfile.TemporaryDirectory() as folder:
            archive, licence, out = (os.path.join(folder, f) for f in ("bun.zip", "LICENSE.md", "bun.tar"))
            with zipfile.ZipFile(archive, "w") as z:
                z.writestr("bun-linux-aarch64/bun", ELF + b"rest")
            with open(licence, "w") as f:
                f.write("Bun itself is MIT-licensed.\n")
            with contextlib.redirect_stderr(io.StringIO()):
                layers.bun(out, archive, licence)
            with tarfile.open(out) as src:
                names = {m.name: m for m in src}
                self.assertEqual(src.extractfile(names["opt/bun/LICENSE.md"]).read(), b"Bun itself is MIT-licensed.\n")
            self.assertEqual(names["opt/bun/bin/bunx"].linkname, "bun")
            # Something else in its place stops the image.
            with open(licence, "w") as f:
                f.write("404: Not Found")
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                layers.bun(out, archive, licence)


if __name__ == "__main__":
    unittest.main()
