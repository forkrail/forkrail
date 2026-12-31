#!/usr/bin/env python3
"""Tests of layers.py's GCC layer, on a small made-up build image, of its Bun layer, and of its layer
of everyday commands, on small made-up packages (which needs Python 3.14 or the `zstd` command):

  python3 deploy/aws/builder/test_layers.py
"""

import contextlib
import hashlib
import io
import os
import shutil
import sqlite3
import struct
import subprocess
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



def cpio(files):
    """A cpio archive ("newc") of (name, mode, content), as RPM packages have it. Several names in
    place of one are hard links of one file: the last has the content."""
    out = b""
    for inode, (names, mode, content) in enumerate(files + [("TRAILER!!!", 0, b"")], 1):
        names = (names,) if isinstance(names, str) else names
        for name in names:
            body = content if name == names[-1] else b""
            name = (name if name == "TRAILER!!!" else f"./{name}").encode() + b"\0"
            numbers = (inode, mode, 0, 0, len(names), 0, len(body), 0, 0, 0, 0, len(name), 0)
            for part in (b"070701" + b"".join(b"%08x" % n for n in numbers) + name, body):
                out += part + bytes(-len(part) % 4)
    return out


def zstd(data):
    try:
        from compression import zstd
    except ImportError:
        return subprocess.run(["zstd", "-qc"], input=data, stdout=subprocess.PIPE, check=True).stdout
    return zstd.compress(data)


def rpm(path, files):
    magic = b"\x8e\xad\xe8\x01" + bytes(4)
    signatures = magic + header("x", ["usr/x"])
    signatures += bytes(-len(signatures) % 8)
    with open(path, "wb") as f:
        f.write(b"\xed\xab\xee\xdb" + bytes(92) + signatures + magic + header("x", ["usr/lib/xy"]) + zstd(cpio(files)))


FILE, DIR, LINK = 0o100755, 0o040755, 0o120777
LICENCE = ("usr/share/licenses/x/COPYING", 0o100644, b"GPL")
COMMANDS = {
    "tools": [("usr/bin", DIR, b"")]
    + [(c, FILE, ELF) for c in layers.COMMANDS_NEEDED if c.startswith("usr/bin/") and c not in ("usr/bin/unzip", "usr/bin/ps")]
    + [
        ("usr/bin/ps", 0o104755, ELF + b"ps"),
        (("usr/bin/unzip", "usr/bin/zipinfo"), FILE, ELF + b"unzip"),
        ("usr/bin/gtar", LINK, b"tar"),
        ("usr/share/man/man1/tar.1.gz", 0o100644, b"x"),
        ("usr/share/licenses/tar/COPYING", 0o100644, b"GPL"),
        ("etc/tar.conf", 0o100644, b"x"),
    ],
    "git-core": [
        ("usr/bin/git", FILE, ELF + b"git"),
        ("usr/bin/git-upload-pack", LINK, b"git"),
        ("usr/libexec/git-core", DIR, b""),
        ("usr/libexec/git-core/git", LINK, b"../../bin/git"),
        ("usr/libexec/git-core/git-remote-http", FILE, ELF),
        ("usr/libexec/git-core/git-remote-https", LINK, b"git-remote-http"),
        ("usr/share/git-core/templates/info/exclude", 0o100644, b"#"),
        ("usr/share/licenses/git-core/COPYING", 0o100644, b"GPL"),
    ],
    "systemd-libs": [("usr/lib64/libsystemd.so.0", LINK, b"libsystemd.so.0.35.0"), ("usr/lib64/libsystemd.so.0.35.0", FILE, ELF), ("usr/lib64/libnss_resolve.so.2", FILE, ELF), ("usr/share/licenses/systemd-libs/LICENSE.LGPL2.1", 0o100644, b"LGPL")],
}


@unittest.skipUnless(sys.version_info >= (3, 14) or shutil.which("zstd"), "needs Python 3.14 or zstd")
class Commands(unittest.TestCase):
    def layer(self, packages):
        folder = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, folder)
        for name, files in packages.items():
            rpm(os.path.join(folder, name), files)
        out = os.path.join(folder, "out.tar")
        with contextlib.redirect_stderr(io.StringIO()):
            layers.commands(out, [os.path.join(folder, name) for name in packages])
        with tarfile.open(out) as tar:
            return [(m, tar.extractfile(m).read() if m.isfile() else None) for m in tar.getmembers()]

    def test_programs_libraries_and_licences_are_where_the_packages_have_them(self):
        found = {m.name: (m, content) for m, content in self.layer(COMMANDS)}
        self.assertEqual(found["usr/bin/tar"][1], ELF)
        self.assertEqual(found["usr/bin/gtar"][0].linkname, "tar")
        self.assertEqual(found["usr/lib64/libsystemd.so.0"][0].linkname, "libsystemd.so.0.35.0")
        self.assertIn("usr/share/licenses/tar/COPYING", found)
        for name in ("usr/share/man/man1/tar.1.gz", "etc/tar.conf", "usr/lib64/libnss_resolve.so.2", "TRAILER!!!"):
            self.assertNotIn(name, found)
        # One file with two names stays one (the content is with its last name), and nothing is setuid.
        self.assertEqual(sorted((found[n][0].islnk(), found[n][0].linkname, found[n][1] is not None) for n in ("usr/bin/unzip", "usr/bin/zipinfo")), [(False, "", True), (True, "usr/bin/zipinfo", False)])
        self.assertEqual((found["usr/bin/ps"][0].mode, found["usr/bin/ps"][0].uid), (0o755, 0))

    def test_the_licences_and_the_source_go_with_them(self):
        found = {m.name: content for m, content in self.layer(COMMANDS)}
        self.assertEqual(found["usr/share/licenses/git-core/COPYING"], b"GPL")
        source = found["usr/share/licenses/forkrail-commands/SOURCE.txt"].decode()
        self.assertIn("\n  git-core\n  systemd-libs\n  tools\n", source)
        self.assertIn("  tar-1.34-1.amzn2023.0.4\n", layers.commands_source(["/x/tar-1.34-1.amzn2023.0.4.aarch64.rpm"]))

    def test_git_is_in_a_folder_of_its_own(self):
        found = {m.name: (m, content) for m, content in self.layer(COMMANDS)}
        self.assertEqual(found["opt/git/bin/git"][1], ELF + b"git")
        self.assertEqual(found["opt/git/bin/git-upload-pack"][0].linkname, "git")
        self.assertEqual(found["usr/libexec/git-core/git"][0].linkname, "../../../opt/git/bin/git")
        self.assertEqual(found["usr/libexec/git-core/git-remote-https"][0].linkname, "git-remote-http")
        self.assertFalse([n for n in found if n.startswith("usr/bin/git")])

    def test_every_folder_comes_before_what_is_in_it_once(self):
        have, names = {"usr", "usr/bin", "usr/lib64", "usr/libexec", "usr/share", "usr/share/licenses", "opt"}, []
        for member, _ in self.layer(COMMANDS):
            self.assertIn(os.path.dirname(member.name), have, member.name)
            names.append(member.name)
            if member.isdir():
                self.assertNotIn(member.name, have)
                have.add(member.name)
        self.assertEqual(len(names), len(set(names)))

    def test_a_package_is_what_its_sha256_says(self):
        with tempfile.TemporaryDirectory() as folder:
            names, kept = os.path.join(folder, "names.txt"), os.path.join(folder, "kept")
            os.mkdir(kept)
            with open(os.path.join(kept, "a.rpm"), "wb") as f:
                f.write(b"a")
            with open(names, "w") as f:
                f.write(f"# the list\n{hashlib.sha256(b'a').hexdigest()} a.rpm\n")
            self.assertEqual(layers.commands_packages(names, kept), [os.path.join(kept, "a.rpm")])
            with open(names, "w") as f:
                f.write(f"{hashlib.sha256(b'b').hexdigest()} a.rpm\n")
            with self.assertRaisesRegex(SystemExit, "a.rpm: not the package"):
                layers.commands_packages(names, kept)
            self.assertEqual(os.listdir(kept), [])

    def test_both_processors_get_the_same_packages(self):
        lists = []
        for machine in ("aarch64", "x86_64"):
            with open(os.path.join(os.path.dirname(layers.__file__), f"commands-{machine}.txt")) as f:
                rows = [line.split() for line in f if not line.startswith("#")]
            self.assertTrue(all(len(sha) == 64 and name.endswith(f".{machine}.rpm") for sha, name in rows))
            lists.append([name.removesuffix(f".{machine}.rpm") for _, name in rows])
        self.assertEqual(lists[0], lists[1])

    def test_what_makes_no_layer(self):
        without = {**COMMANDS, "tools": [f for f in COMMANDS["tools"] if f[0] != "usr/bin/tar"]}
        with self.assertRaisesRegex(SystemExit, "have no usr/bin/tar$"):
            self.layer(without)
        with self.assertRaisesRegex(SystemExit, "usr/bin/tar is in two packages"):
            self.layer({**COMMANDS, "more": [("usr/bin/tar", FILE, ELF), LICENCE]})
        with self.assertRaisesRegex(SystemExit, "isn't for aarch64"):
            self.layer({**COMMANDS, "more": [("usr/bin/x", FILE, ELF[:18] + b"\x3e\0"), LICENCE]})
        with self.assertRaisesRegex(SystemExit, "more has no licence"):
            self.layer({**COMMANDS, "more": [("usr/bin/x", FILE, ELF)]})
        with tempfile.NamedTemporaryFile(suffix=".rpm") as page, self.assertRaisesRegex(SystemExit, "isn't an RPM package"):
            page.write(b"<html>" * 40)
            page.flush()
            layers.rpm_payload(page.name)


if __name__ == "__main__":
    unittest.main()
