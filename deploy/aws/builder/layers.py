#!/usr/bin/env python3
"""The builder image's own layers, as tar files, for deploy/aws/builder.sh:

  layers.py node OUT.tar
      Node 24, npm and corepack, from a flattened image on stdin (`crane export` of AWS's Lambda
      Node 24 image), where that image has them: /var/lang, beside the Python image's own files
      (no file is in both).
  layers.py forkrail OUT.tar BUILDER RUNTIME
      forkrail's builder and runtime in /opt/forkrail, and in /opt/forkrail/bin shims that run pnpm
      and yarn through corepack (Lambda's /var/lang is read-only, so `corepack enable` can't).
  layers.py python VERSION OUT.tar
      Another Python (3.12, 3.14) from a flattened Lambda Python image on stdin: its versioned files
      in /var/lang (python3.12, lib/python3.12, libpython3.12), beside the base image's 3.13.
  layers.py node MAJOR OUT.tar
      Another Node (22) from a flattened Lambda Node image on stdin, moved to /opt/node<MAJOR>.
  layers.py go OUT.tar GO.tar.gz
      Go's official release in /opt/go.
  layers.py bun OUT.tar BUN.zip LICENSE.md
      Bun's official release (bun-linux-aarch64.zip) in /opt/bun/bin, with bunx beside it, as
      Bun's installer makes it: for projects whose lockfile is Bun's (`bun install`). Its release
      zip holds the program alone, so its licence file (the release tag's LICENSE.md: MIT, and the
      LGPL-2 of the JavaScriptCore it links) goes beside it in /opt/bun.
  layers.py rust OUT.tar RUSTC.tar.xz CARGO.tar.xz RUST_STD.tar.xz ZIG.tar.xz CARGO_ZIGBUILD.tar.xz
      Rust (rustc, cargo and the standard library for aarch64 Linux) in /opt/rust, zig in /opt/zig
      and cargo-zigbuild beside cargo: zig links, and compiles C, which Lambda's images can't.
  layers.py gcc OUT.tar IMAGE.tar MAKE_SPAWN.so IMAGE_NAME
      GCC (C and C++), binutils and make in /opt/gcc, from a flattened Amazon Linux 2023 build image
      (`crane export` of AWS's SAM build image IMAGE_NAME, by digest): for Node packages with
      native code and no ready binary for arm64 Linux, which npm compiles with node-gyp.
      MAKE_SPAWN.so is make-spawn.c, which make needs to start anything in Lambda. The licences of
      every package it takes files from go in /opt/gcc/licenses, and /opt/gcc/SOURCE.txt names
      each package's version and where its source is (GCC, binutils and make are GPL).
  layers.py commands OUT.tar PACKAGES.txt FOLDER
      The everyday commands Vercel's build image has and Lambda's images don't (tar, git, find,
      unzip, which ...), from Amazon Linux 2023's own packages, where those have them: the ones
      PACKAGES.txt names (commands-aarch64.txt), downloaded to FOLDER and kept there. Only git is
      in a folder of its own, /opt/git/bin. Each package's licence comes too, and
      /usr/share/licenses/forkrail-commands/SOURCE.txt says where their source is (most are GPL).
      Unpacking them needs Python 3.14 or the `zstd` command.

Every entry is owned by root, with one fixed time, so the same input makes the same layer: the
same digest, which ECR then has already.

The layers are for arm64, which the builder is; deploy/server/tools.py makes some of them for a
server's processor (`machine`).
"""

import hashlib
import io
import os
import re
import sqlite3
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile

MTIME = 315532800  # 1980-01-01
NODE_FILES = {"var/lang/bin/node", "var/lang/bin/npm", "var/lang/bin/npx", "var/lang/bin/corepack"}
NODE_TREES = ("var/lang/lib/node_modules", "var/lang/include/node")
# Folders the Python image has already: left as it has them.
BASE_DIRS = {"var", "var/lang", "var/lang/bin", "var/lang/lib", "var/lang/include", "opt"}
SHIMS = ("pnpm", "pnpx", "yarn", "yarnpkg")
# The processor, as Amazon Linux names it, and how its ELF files are marked.
MACHINE = "aarch64"
ELF = {"aarch64": 183, "x86_64": 62}


def machine(name):
    """Make what follows for processor `name`."""
    global MACHINE
    if name not in ELF:
        sys.exit(f"not a processor: {name}")
    MACHINE = name


def is_program(data):
    """Whether `data` is a Linux program or library for MACHINE."""
    return data[:4] == b"\x7fELF" and data[18:20] == ELF[MACHINE].to_bytes(2, "little")


def normalized(info):
    info.uid = info.gid = 0
    info.uname = info.gname = "root"
    info.mtime = MTIME
    info.pax_headers = {}
    return info


def wanted(name):
    if name in BASE_DIRS:
        return False
    return name in NODE_FILES or any(name == t or name.startswith(t + "/") for t in NODE_TREES)


def node(out):
    taken = set()
    with tarfile.open(fileobj=sys.stdin.buffer, mode="r|") as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for member in src:
            name = member.name.removeprefix("./").rstrip("/")
            if not wanted(name):
                continue
            if member.islnk():
                target = member.linkname.removeprefix("./")
                if target not in taken:
                    sys.exit(f"{name} is a hard link to {target}, which the layer doesn't have")
                member.linkname = target
            member.name = name
            dst.addfile(normalized(member), src.extractfile(member) if member.isfile() else None)
            taken.add(name)
    missing = NODE_FILES - taken
    if missing:
        sys.exit(f"the Node image has no {', '.join(sorted(missing))}")
    print(f"{len(taken)} entries", file=sys.stderr)


def entry(name, mode, kind=tarfile.REGTYPE, size=0):
    info = tarfile.TarInfo(name)
    info.type, info.mode, info.size = kind, mode, size
    return normalized(info)


def forkrail(out, builder, runtime):
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for folder in ("opt/forkrail", "opt/forkrail/bin"):
            dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
        for name, path in (("forkrail-builder", builder), ("forkrail-runtime", runtime)):
            with open(path, "rb") as f:
                data = f.read()
            if not is_program(data):
                sys.exit(f"{path} isn't a Linux {MACHINE} executable")
            dst.addfile(entry(f"opt/forkrail/{name}", 0o755, size=len(data)), io.BytesIO(data))
        for tool in SHIMS:
            script = f'#!/bin/sh\nexec corepack {tool} "$@"\n'.encode()
            dst.addfile(entry(f"opt/forkrail/bin/{tool}", 0o755, size=len(script)), io.BytesIO(script))


def copy_member(src, dst, member, name, taken):
    """`member` of the tar `src` into `dst` as `name`: a hard link only to what's in the layer."""
    if member.islnk():
        target = taken.get(member.linkname.removeprefix("./"))
        if target is None:
            sys.exit(f"{name} is a hard link to {member.linkname}, which the layer doesn't have")
        member.linkname = target
    member.name = name
    dst.addfile(normalized(member), src.extractfile(member) if member.isfile() else None)


# What a build never needs of another Python: its own tests, the static library for embedding it,
# its IDE and Tk, and the image's preinstalled packages (boto3: a build's venv starts empty).
PYTHON_LEFT_OUT = ("/test/", "/config-", "/idlelib/", "/tkinter/", "/turtledemo/", "/site-packages/")


def python(version, out):
    """The files of Python `version` in a Lambda Python image: none shared with another version."""
    wanted = (f"var/lang/bin/python{version}", f"var/lang/lib/python{version}", f"var/lang/include/python{version}", f"var/lang/lib/libpython{version}")
    taken = {}
    with tarfile.open(fileobj=sys.stdin.buffer, mode="r|") as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for member in src:
            name = member.name.removeprefix("./").rstrip("/")
            if not any(name == w or name.startswith(w + "/") or (w.endswith(version) and w.split("/")[-1].startswith("libpython") and name.startswith(w)) for w in wanted):
                continue
            if any(part in name + "/" for part in PYTHON_LEFT_OUT):
                continue
            copy_member(src, dst, member, name, taken)
            taken[name] = name
    if f"var/lang/bin/python{version}" not in taken:
        sys.exit(f"the image has no python{version}")
    print(f"python {version}: {len(taken)} entries", file=sys.stderr)


def node_major(major, out):
    """Node, npm and corepack from a Lambda Node image, moved from /var/lang to /opt/node<major>.
    Their symlinks are relative, so they still point at the right files."""
    home = f"opt/node{major}"
    taken = {}
    with tarfile.open(fileobj=sys.stdin.buffer, mode="r|") as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for folder in (home, f"{home}/bin", f"{home}/lib", f"{home}/include"):
            dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
        for member in src:
            name = member.name.removeprefix("./").rstrip("/")
            if not wanted(name):
                continue
            moved = home + name.removeprefix("var/lang")
            if member.islnk():
                member.linkname = home + member.linkname.removeprefix("./").removeprefix("var/lang")
            copy_member(src, dst, member, moved, taken)
            taken[moved] = moved
    if f"{home}/bin/node" not in taken:
        sys.exit("the image has no node")
    print(f"node {major}: {len(taken)} entries", file=sys.stderr)


def unpack(dst, archive, place, taken):
    """Every entry of `archive` whose `place(name)` is a path, there."""
    with tarfile.open(archive, "r:*") as src:
        for member in src:
            name = place(member.name.removeprefix("./").rstrip("/"))
            if not name or name in taken:
                continue
            if member.islnk():
                member.linkname = place(member.linkname.removeprefix("./"))
            copy_member(src, dst, member, name, {v: v for v in taken})
            taken.add(name)


def go(out, archive):
    taken = set()
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        dst.addfile(entry("opt", 0o755, tarfile.DIRTYPE))
        # Its own tests and API notes aren't needed to build.
        left_out = ("go/test/", "go/api/", "go/doc/")
        unpack(dst, archive, lambda n: "opt/" + n if (n == "go" or n.startswith("go/")) and not n.startswith(left_out) else None, taken)
    if "opt/go/bin/go" not in taken:
        sys.exit(f"{archive} has no go/bin/go")
    print(f"go: {len(taken)} entries", file=sys.stderr)


def bun(out, archive, licence):
    """The one file of Bun's release zip, `bun-linux-aarch64/bun`, as /opt/bun/bin/bun, and bunx, a
    link to it (Bun runs as bunx when it's called that); its licence as /opt/bun/LICENSE.md."""
    with open(licence, "rb") as f:
        licence_text = f.read()
    if b"MIT" not in licence_text:
        sys.exit(f"{licence} isn't Bun's licence")
    with zipfile.ZipFile(archive) as src:
        names = [n for n in src.namelist() if n.split("/")[-1] == "bun" and not n.endswith("/")]
        if len(names) != 1:
            sys.exit(f"{archive} has {len(names)} bun files, not one")
        data = src.read(names[0])
    if not is_program(data):
        sys.exit(f"{archive}'s bun isn't a Linux {MACHINE} executable")
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for folder in ("opt", "opt/bun", "opt/bun/bin"):
            dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
        dst.addfile(entry("opt/bun/LICENSE.md", 0o644, size=len(licence_text)), io.BytesIO(licence_text))
        dst.addfile(entry("opt/bun/bin/bun", 0o755, size=len(data)), io.BytesIO(data))
        link = entry("opt/bun/bin/bunx", 0o777, tarfile.SYMTYPE)
        link.linkname = "bun"
        dst.addfile(link)
    print(f"bun: {len(data)} bytes", file=sys.stderr)


def rust(out, rustc, cargo, rust_std, zig=None, zigbuild=None):
    """A component's files are under `<package>/<component>/`; rustc finds its sysroot from its own
    place, so they all go in /opt/rust. Without zig, whoever builds has another C compiler."""
    taken = set()

    def component(n):
        parts = n.split("/")
        if len(parts) == 2 and parts[1].startswith(("LICENSE", "COPYRIGHT")):
            return f"opt/rust/{parts[1]}"
        if len(parts) < 3 or parts[-1] in ("manifest.in",) or parts[2] == "share":
            return None
        return "opt/rust/" + "/".join(parts[2:])

    def zig_place(n):
        parts = n.split("/", 1)
        return "opt/zig/" + parts[1] if len(parts) == 2 and parts[1] else None

    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for folder in ("opt", "opt/rust", "opt/rust/bin", "opt/rust/lib") + (("opt/zig",) if zig else ()):
            dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
            taken.add(folder)
        for archive in (rustc, cargo, rust_std):
            unpack(dst, archive, component, taken)
        if zig:
            unpack(dst, zig, zig_place, taken)
            unpack(dst, zigbuild, lambda n: "opt/rust/bin/cargo-zigbuild" if n.split("/")[-1] == "cargo-zigbuild" else None, taken)
            # Cargo links build scripts with the host's `cc`, which the image hasn't got: zig's, in a
            # folder the builder puts first on PATH for Cargo alone (FORKRAIL_RUST_CC), so that nothing
            # else (pip) finds a C compiler it never had.
            dst.addfile(entry("opt/rust/cc-bin", 0o755, tarfile.DIRTYPE))
            # Through cargo-zigbuild's own `zig cc`, which leaves out the flags zig refuses (rustc's
            # `--fix-cortex-a53-843419` on arm64).
            for tool in ("cc", "c++", "ar"):
                script = f'#!/bin/sh\nexec /opt/rust/bin/cargo-zigbuild zig {tool} -- "$@"\n'.encode()
                dst.addfile(entry(f"opt/rust/cc-bin/{tool}", 0o755, size=len(script)), io.BytesIO(script))
                taken.add(f"opt/rust/cc-bin/{tool}")
    for need in ("opt/rust/bin/rustc", "opt/rust/bin/cargo") + (("opt/zig/zig", "opt/rust/bin/cargo-zigbuild") if zig else ()):
        if need not in taken:
            sys.exit(f"the Rust layer has no {need}")
    print(f"rust: {len(taken)} entries", file=sys.stderr)


# The compiler's folder: its own sysroot, so no file of it is where another tool looks for one.
GCC_HOME = "opt/gcc"
GCC_LIB = "usr/lib/gcc/{}-amazon-linux/"
GCC_EXEC = "usr/libexec/gcc/{}-amazon-linux/"
# Its programs, by the name node-gyp and make call them, and the file each one is.
GCC_TOOLS = {
    "cc": "gcc", "gcc": "gcc", "c++": "g++", "g++": "g++", "make": "make", "as": "as", "ld": "ld.bfd",
    "ar": "ar", "ranlib": "ranlib", "nm": "nm", "strip": "strip", "objcopy": "objcopy",
}
# The packages whose headers, objects and compiler passes are taken, where they have them.
GCC_TREES = re.compile(r"gcc|gcc-c\+\+|cpp|glibc-devel|glibc-headers-x86|libstdc\+\+-devel|kernel[0-9.]*-headers")
# The packages whose shared libraries the programs themselves need, and Lambda's images don't have.
GCC_OWN_LIBS = {"binutils", "libmpc", "jansson", "guile22", "gc", "libtool-ltdl", "libxcrypt"}
# What a program is linked with, from the C library's own package.
GCC_LINKED = {"usr/lib64/libc.so.6", "usr/lib64/libm.so.6", "usr/lib64/libresolv.so.2"}
# And what a processor's linker script of one of those names besides (`usr/lib64/libm.so`).
GCC_LINKED_ON = {"x86_64": {"usr/lib64/libmvec.so.1"}}
GCC_LOADER = {"aarch64": "usr/lib/ld-linux-aarch64.so.1", "x86_64": "usr/lib64/ld-linux-x86-64.so.2"}
# Not for building an addon: the sanitizers, the profiler, GCC's plugin headers and its loop optimizer.
GCC_LEFT_OUT = re.compile(r"/lib(asan|tsan|lsan|ubsan|gprofng|isl)[._]|/plugin(/|$)|/g\+\+-mapper-server$")


def rpm_files(image):
    """{path: package} of every file in `image` (a flattened image's tar), and {package: version}
    (`VERSION-RELEASE`), from its RPM database: each row is a package's header, an index of (tag,
    type, offset, count) and its data."""
    name, version, release, dir_of, base, dirs = 1000, 1001, 1002, 1116, 1117, 1118
    with tarfile.open(image) as src:
        rows = src.extractfile("var/lib/rpm/rpmdb.sqlite").read()
    owner, versions = {}, {}
    with tempfile.NamedTemporaryFile(suffix=".sqlite") as db:
        db.write(rows)
        db.flush()
        for (blob,) in sqlite3.connect(f"file:{db.name}?mode=ro&immutable=1", uri=True).execute("SELECT blob FROM Packages"):
            entries, _ = struct.unpack(">II", blob[:8])
            data = blob[8 + 16 * entries :]
            tags = {}
            for at in range(8, 8 + 16 * entries, 16):
                tag, _, offset, count = struct.unpack(">IIII", blob[at : at + 16])
                if tag == dir_of:
                    tags[tag] = struct.unpack(f">{count}I", data[offset : offset + 4 * count])
                elif tag in (name, version, release, base, dirs):
                    tags[tag] = [v.decode() for v in data[offset:].split(b"\0", count)[:count]]
            for file, folder in zip(tags.get(base, []), tags.get(dir_of, [])):
                owner[(tags[dirs][folder] + file).lstrip("/")] = tags[name][0]
            if version in tags:
                versions[tags[name][0]] = "-".join(tags[version] + tags.get(release, []))
    return owner, versions


def gcc_place(path, package):
    """Where the layer has `path` of the build image, or None: not in it."""
    if package is None or GCC_LEFT_OUT.search(path):
        return None
    if path in GCC_LINKED | GCC_LINKED_ON.get(MACHINE, set()) or path == GCC_LOADER[MACHINE]:
        return f"{GCC_HOME}/{path}"
    if path.startswith("usr/bin/"):
        # GCC's drivers are hard links to the first of their names.
        file = path.removeprefix("usr/bin/")
        return f"{GCC_HOME}/{path}" if file in GCC_TOOLS.values() or file in (f"{MACHINE}-amazon-linux-gcc", f"{MACHINE}-amazon-linux-c++") else None
    if package in GCC_OWN_LIBS:
        return f"{GCC_HOME}/own/{path.removeprefix('usr/lib64/')}" if re.fullmatch(r"usr/lib64/lib[^/]+\.so[^/]*", path) else None
    if GCC_TREES.fullmatch(package) and path.startswith(("usr/include/", "usr/lib64/", GCC_LIB.format(MACHINE), GCC_EXEC.format(MACHINE))):
        return f"{GCC_HOME}/{path}"
    return None


def gcc_script(file, make_spawn=True):
    """The script in cc-bin that runs the program `file`. `make` keeps the script's name, which is
    what a makefile's own `$(MAKE)` runs."""
    run = f'exec -a "$0" /{GCC_HOME}/usr/bin/make' if file == "make" else f"exec /{GCC_HOME}/usr/bin/{file}"
    preload = f"LD_PRELOAD=/{GCC_HOME}/own/make-spawn.so " if file == "make" and make_spawn else ""
    sysroot = f" --sysroot=/{GCC_HOME}" if file in ("gcc", "g++", "ld.bfd") else ""
    return f'#!/bin/bash\n{preload}LD_LIBRARY_PATH=/{GCC_HOME}/own {run}{sysroot} "$@"\n'


GCC_LICENCES = "usr/share/licenses/"


def gcc_source(image_name, packages, make_spawn=True):
    """/opt/gcc/SOURCE.txt: what the folder is, each package it holds with its version, and where
    their source is, for the GPL's and LGPL's terms."""
    lines = [
        "The files in /opt/gcc are taken unchanged from Amazon Linux 2023 packages, as AWS's build",
        f"image {image_name} has them:",
        "",
        *(f"  {name}-{version}" for name, version in sorted(packages.items())),
        "",
        "Their licences are in /opt/gcc/licenses. GCC, binutils and make are GPL, glibc LGPL. The",
        "source of each is Amazon Linux 2023's source package of the same version: on Amazon Linux",
        "2023, `dnf download --source NAME-VERSION`. The forkrail authors also provide it on request,",
        "for three years from each forkrail release that carries them.",
    ]
    if make_spawn:
        lines += ["", "/opt/gcc/own/make-spawn.so is forkrail's own (deploy/aws/builder/make-spawn.c, Apache-2.0)."]
    return "\n".join(lines) + "\n"


def gcc(out, image, make_spawn, image_name):
    """/opt/gcc is the compiler's sysroot (`--sysroot`), and /opt/gcc/cc-bin its programs, which the
    builder puts on PATH for a Node project's package install alone (FORKRAIL_NODE_CC): pip, and
    everything else, finds no C compiler, as before. /opt/gcc/own has the libraries only these
    programs need; /opt/gcc/licenses the licences of every package it takes files from. `make_spawn`
    is None where make can start its commands as it is."""
    owner, versions = rpm_files(image)
    # The packages the layer takes files from: their licences come too.
    used = {package for path, package in owner.items() if gcc_place(path, package)}
    taken, moved = {}, {}
    with tarfile.open(image) as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        folders = set()

        def under(place):
            """The folders `place` is in, each before what's in it: Lambda refuses an image with a
            file whose folder isn't there."""
            parts = place.split("/")[:-1]
            for folder in ("/".join(parts[: n + 1]) for n in range(len(parts))):
                if folder not in folders:
                    dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
                    folders.add(folder)

        under(f"{GCC_HOME}/usr/lib/")
        under(f"{GCC_HOME}/usr/lib64/")
        # libc.so names the C library by its path from the root, which is the sysroot's.
        for name in ("lib", "lib64"):
            link = entry(f"{GCC_HOME}/{name}", 0o777, tarfile.SYMTYPE)
            link.linkname = f"usr/{name}"
            dst.addfile(link)
        licences = set()
        for member in src:
            path = member.name.removeprefix("./").rstrip("/")
            place = gcc_place(path, owner.get(path))
            if place is None and path.startswith(GCC_LICENCES) and owner.get(path) in used and member.isfile():
                place = f"{GCC_HOME}/licenses/{path.removeprefix(GCC_LICENCES)}"
                licences.add(owner[path])
            if place is None or member.isdir():
                continue
            under(place)
            copy_member(src, dst, member, place, moved)
            taken[place] = member.type
            moved[path] = place
        for tool, file in GCC_TOOLS.items():
            script = gcc_script(file, make_spawn).encode()
            under(f"{GCC_HOME}/cc-bin/{tool}")
            dst.addfile(entry(f"{GCC_HOME}/cc-bin/{tool}", 0o755, size=len(script)), io.BytesIO(script))
        if make_spawn:
            with open(make_spawn, "rb") as f:
                data = f.read()
            if not is_program(data):
                sys.exit(f"{make_spawn} isn't a Linux {MACHINE} library")
            under(f"{GCC_HOME}/own/make-spawn.so")
            dst.addfile(entry(f"{GCC_HOME}/own/make-spawn.so", 0o755, size=len(data)), io.BytesIO(data))
        source = gcc_source(image_name, {p: versions.get(p, "?") for p in used}, make_spawn).encode()
        dst.addfile(entry(f"{GCC_HOME}/SOURCE.txt", 0o644, size=len(source)), io.BytesIO(source))
    needed = [f"usr/bin/{file}" for file in GCC_TOOLS.values()] + sorted(GCC_LINKED | GCC_LINKED_ON.get(MACHINE, set())) + [GCC_LOADER[MACHINE], "usr/lib64/libc.so", "usr/lib64/crti.o", "usr/include/stdio.h", "usr/include/linux/types.h"]
    missing = [f for f in needed if f"{GCC_HOME}/{f}" not in taken]
    for part in ("/cc1", "/cc1plus", "/collect2", "/crtbeginS.o", "/libstdc++.so", "/include/stddef.h"):
        if not any(t.startswith(f"{GCC_HOME}/usr/lib") and t.endswith(part) for t in taken):
            missing.append(f"GCC's {part[1:]}")
    # The programs that are GPL go nowhere without their licence.
    missing += [f"{package}'s licence" for package in ("gcc", "binutils", "make") if package in used and package not in licences]
    if missing:
        sys.exit(f"the build image has no {', '.join(missing)}")
    print(f"gcc: {len(taken)} entries, licences of {len(licences)} packages", file=sys.stderr)


# What a package's files are taken for: its programs, the libraries they need, git's own programs
# and the template of a new repository, and the licences. Not manuals, translations or settings, nor
# the modules that would change how names are looked up (libnss_).
COMMANDS_KEPT = re.compile(r"usr/bin/[^/]+|usr/lib64/lib(?!nss_|udev)[^/]+\.so[^/]*|usr/libexec/git-core/.+|usr/share/git-core/templates/.+|usr/share/licenses/.+")
# Folders Lambda's images have already: left as they have them.
COMMANDS_BASE_DIRS = {"usr", "usr/bin", "usr/lib64", "usr/libexec", "usr/share", "usr/share/licenses"}
# Where git's own programs are, instead of /usr/bin: on PATH only while a project's dependencies are
# installed (`with_git`, crates/cli/src/framework.rs says why).
GIT_BIN = "opt/git/bin/"
# What builds call: a layer without one of these isn't made.
COMMANDS_NEEDED = [f"usr/bin/{c}" for c in "tar gzip gunzip bzip2 xz zstd zip unzip find xargs which diff cmp patch openssl ps".split()] + [
    GIT_BIN + "git", "usr/libexec/git-core/git-remote-https",
]  # fmt: skip


# Amazon Linux 2023's packages, each under its SHA-256.
AL2023_BLOBS = "https://al2023-repos-us-east-1-de612dc2.s3.dualstack.us-east-1.amazonaws.com/blobstore"


def commands_packages(names, folder):
    """The packages the file `names` lists (`SHA-256 NAME.rpm` a line), in `folder`: downloaded
    unless they're there already, and each what its SHA-256 says."""
    os.makedirs(folder, exist_ok=True)
    paths = []
    with open(names) as f:
        lines = [line.split() for line in f if line.strip() and not line.startswith("#")]
    for sha, name in lines:
        path = os.path.join(folder, name)
        if not os.path.exists(path):
            with urllib.request.urlopen(f"{AL2023_BLOBS}/{sha}/{name}", timeout=120) as r, open(f"{path}.part", "wb") as w:
                w.write(r.read())
            os.replace(f"{path}.part", path)
        with open(path, "rb") as f:
            found = hashlib.sha256(f.read()).hexdigest()
        if found != sha:
            os.remove(path)
            sys.exit(f"{name}: not the package that was asked for")
        paths.append(path)
    return paths


def unzstd(data):
    try:
        from compression import zstd  # Python 3.14 and newer
    except ImportError:
        return subprocess.run(["zstd", "-dc"], input=data, stdout=subprocess.PIPE, check=True).stdout
    return zstd.decompress(data)


def rpm_header(data, at):
    """The end of the RPM header that starts at `at`."""
    if data[at : at + 3] != b"\x8e\xad\xe8":
        raise ValueError("no RPM header")
    entries, size = struct.unpack(">II", data[at + 8 : at + 16])
    return at + 16 + 16 * entries + size


def rpm_payload(path):
    """(name, mode, content) of everything in the package `path`, and for a hard link the name of
    the file it is instead of its content: a lead of 96 bytes, the signatures (padded to 8 bytes),
    the header, then a cpio archive ("newc") compressed with zstd, as Amazon Linux 2023's are."""
    with open(path, "rb") as f:
        data = f.read()
    try:
        body = data[rpm_header(data, (rpm_header(data, 96) + 7) // 8 * 8) :]
    except (ValueError, struct.error):
        sys.exit(f"{path} isn't an RPM package")
    if body[:4] != b"\x28\xb5\x2f\xfd":
        sys.exit(f"{path} isn't compressed with zstd")
    body, at = unzstd(body), 0
    # Of a file with several names only the last has the content: the others wait for it.
    waiting, found = {}, []
    while True:
        if body[at : at + 6] != b"070701":
            sys.exit(f"{path}: not a cpio archive at {at}")
        inode, mode, _, _, links, _, size, *_, length, _ = (int(body[at + 6 + 8 * n : at + 14 + 8 * n], 16) for n in range(13))
        name = body[at + 110 : at + 110 + length - 1].decode()
        start = (at + 110 + length + 3) // 4 * 4
        content = body[start : start + size]
        at = (start + size + 3) // 4 * 4
        if name == "TRAILER!!!":
            break
        name = name.removeprefix("./").lstrip("/")
        if stat.S_ISREG(mode) and links > 1:
            waiting.setdefault(inode, []).append((name, mode, content))
        else:
            found.append((name, mode, content))
    for names in waiting.values():
        names.sort(key=lambda n: not n[2])
        first = names[0][0]
        found += [names[0]] + [(name, mode, first) for name, mode, _ in names[1:]]
    return found


def commands_source(packages):
    """What the layer's packages are and where their source is, for the GPL's and LGPL's terms."""
    lines = [
        "These Amazon Linux 2023 packages' programs, libraries and licences are here unchanged (git's",
        "programs in /opt/git/bin):",
        "",
        *(f"  {name}" for name in sorted(re.sub(r"(\.[^.]+)?\.rpm$", "", package.rpartition("/")[2]) for package in packages)),
        "",
        "Their licences are in /usr/share/licenses. The source of each is Amazon Linux 2023's source",
        "package of the same version: on Amazon Linux 2023, `dnf download --source NAME-VERSION`. The",
        "forkrail authors also provide it on request, for three years from each forkrail release that",
        "carries them.",
    ]
    return "\n".join(lines) + "\n"


def commands(out, packages):
    """In the image's own /usr, where a build's shell and its programs look for them."""
    taken, folders = set(), COMMANDS_BASE_DIRS | BASE_DIRS
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for package in packages:
            files = [f for f in rpm_payload(package) if COMMANDS_KEPT.fullmatch(f[0]) and not stat.S_ISDIR(f[1])]
            git = any(name.startswith("usr/libexec/git-core/") for name, _, _ in files)
            if not any(name.startswith(GCC_LICENCES) for name, _, _ in files):
                sys.exit(f"{package} has no licence")
            for name, mode, content in files:
                if git:
                    name = re.sub("^usr/bin/", GIT_BIN, name)
                if name in taken:
                    sys.exit(f"{name} is in two packages, the second {package}")
                # Each folder before what's in it, which Lambda insists on.
                parts = name.split("/")[:-1]
                for folder in ("/".join(parts[: n + 1]) for n in range(len(parts))):
                    if folder not in folders:
                        dst.addfile(entry(folder, 0o755, tarfile.DIRTYPE))
                        folders.add(folder)
                if stat.S_ISLNK(mode):
                    link = entry(name, 0o777, tarfile.SYMTYPE)
                    link.linkname = content.decode()
                    if git:
                        link.linkname = re.sub(r"^\.\./\.\./bin/", "../../../" + GIT_BIN, link.linkname)
                    dst.addfile(link)
                elif isinstance(content, str):
                    if content not in taken:
                        sys.exit(f"{name} is a hard link to {content}, which the layer doesn't have")
                    link = entry(name, mode & 0o777, tarfile.LNKTYPE)
                    link.linkname = content
                    dst.addfile(link)
                else:
                    if content[:4] == b"\x7fELF" and not is_program(content):
                        sys.exit(f"{package}'s {name} isn't for {MACHINE}")
                    # Without setuid and the like: nothing in a build becomes root.
                    dst.addfile(entry(name, mode & 0o777, size=len(content)), io.BytesIO(content))
                taken.add(name)
        source = commands_source(packages).encode()
        dst.addfile(entry(f"{GCC_LICENCES}forkrail-commands", 0o755, tarfile.DIRTYPE))
        dst.addfile(entry(f"{GCC_LICENCES}forkrail-commands/SOURCE.txt", 0o644, size=len(source)), io.BytesIO(source))
    missing = [c for c in COMMANDS_NEEDED if c not in taken]
    if missing:
        sys.exit(f"the packages have no {', '.join(missing)}")
    print(f"commands: {len(taken)} entries", file=sys.stderr)


if __name__ == "__main__":
    match sys.argv[1:]:
        case ["node", out]:
            node(out)
        case ["forkrail", out, builder, runtime]:
            forkrail(out, builder, runtime)
        case ["python", version, out]:
            python(version, out)
        case ["node", major, out]:
            node_major(major, out)
        case ["go", out, archive]:
            go(out, archive)
        case ["bun", out, archive, licence]:
            bun(out, archive, licence)
        case ["rust", out, rustc, cargo, rust_std, zig, zigbuild]:
            rust(out, rustc, cargo, rust_std, zig, zigbuild)
        case ["gcc", out, image, make_spawn, image_name]:
            gcc(out, image, make_spawn, image_name)
        case ["commands", out, names, folder]:
            commands(out, commands_packages(names, folder))
        case _:
            sys.exit(__doc__)
