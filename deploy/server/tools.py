#!/usr/bin/env python3
"""Make the packs a server fetches when the first build needs one, which the release doesn't bring
(crates/server/src/tools.rs), and the list of them that it does bring:

    python3 deploy/server/tools.py WORK_DIR OUT_DIR x86_64|aarch64 [NAME...]

    node22, python3.12, python3.14   the languages' other versions, as AWS's Lambda images have
                                     them: builds and apps use the same files
    go, rust, bun, gcc               what builds need alone; the versions are the builder image's
                                     (deploy/aws/builder.sh)
    postgres18                       the server's own Postgres, for its first database

OUT_DIR gets `forkrail-tool-NAME-<first digits of its SHA-256>-linux-<arch>.tar.gz` for each, and
`tools-<arch>.json`, which pack.sh takes. The same input makes the same bytes.
"""

import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import urllib.request
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import base  # noqa: E402
from base import layers  # noqa: E402

# Where the packs are published: a release of their own, as they change less often than forkrail.
FROM = "https://github.com/forkrail/forkrail/releases/download/tools"
GO, RUST, BUN = "1.27.4", "1.100.0", "1.4.5"
# Postgres's official image with pgvector in it, by pgvector's makers.
POSTGRES, PGVECTOR = "18", "1.0.0"
POSTGRES_IMAGE = "pgvector/pgvector"
RUST_DIST = "https://static.rust-lang.org/dist/2026-11-12"
BUN_RELEASE = f"https://github.com/oven-sh/bun/releases/download/bun-v{BUN}"
BUN_LICENCE = (f"https://raw.githubusercontent.com/oven-sh/bun/bun-v{BUN}/LICENSE.md", "362fe32c954ec829240bd7429c53d705eef08c6bfa45ffc2d02005f857cba4dd")
# Go's own release as its module mirror has it, the same files as go.dev's.
GO_MODULE = "https://proxy.golang.org/golang.org/toolchain/@v"
PINS = {
    "x86_64": {
        "go": (f"{GO_MODULE}/v0.0.1-go{GO}.linux-amd64.zip", "7ecd542f86ccbbb5017de33ac529872bc48c71f4edb658d63a18d2206f482b9b"),
        "rustc": "f1d0b1dec81dab6f523cd098507763487b0d4bd7fd2c87582f154128719be03b",
        "cargo": "7e29ce07d7c6e92d1826870575ba27d57fff6cb3e754aa57d99099cb88fab35d",
        "rust-std": "4591b6486594ded52ecd6135db95bf9355bbd3ca7a380888b141528bbcf9a5d4",
        # The build for processors without AVX2, which small servers can have.
        "bun": (f"{BUN_RELEASE}/bun-linux-x64-baseline.zip", "dcb23a18a1c2fff12d57bcef696dbbb42eb67fde29f43816ecb595459a24c463"),
        # AWS SAM's build image for Amazon Linux 2023, 1.176.0.
        "gcc": "sha256:3b2ef1fe8fd1d9446ea66c05f62f2ad981b64839c1d9f97972a21d8aee7c50e2",
        # 1.0.0-pg18-bookworm.
        "postgres": "sha256:5dd824e828f15a8df602de3bcb9c420bb46ad6f6fcb1a2fbe8ddd078dd405b8e",
        "lambda": "x86_64",
    },
    "aarch64": {
        "go": (f"{GO_MODULE}/v0.0.1-go{GO}.linux-arm64.zip", "7088ab020c533c258eef3c8ba2a30f13749eec2f559d5d452bd0ddd4eafb51d8"),
        "rustc": "fcbfa5b8a0cb28f0c4edfb6dda6910ee910993db31f05258613f5cd5b851263a",
        "cargo": "d07ee80eb6ba3c5845c554ac88086e1ff5d63f83d99c3c09cb32504cbedd6844",
        "rust-std": "c73f62fbe5d837f9807ed9e0076575dd8d3475c79af2b30e3570d328e6713f8f",
        "bun": (f"{BUN_RELEASE}/bun-linux-aarch64.zip", "18656a3bf0ea5641f5796ae4213b75255579a70a0fded2f337933785568cdf84"),
        "gcc": "sha256:cfe481dcf5eacb93c39dedb90c0a9b8ca76ce4902f7a2e387b59bbb598c24231",
        "postgres": "sha256:2f85844676dce7a95c731cb05df5392691d3695029f364282c2f34791e561315",
        "lambda": "arm64",
    },
}


def fetch(work, url, sha256):
    path = f"{work}/{sha256[:16]}-{url.rsplit('/', 1)[1]}"
    if not os.path.exists(path):
        with urllib.request.urlopen(url, timeout=120) as r, open(path + ".part", "wb") as w:
            shutil.copyfileobj(r, w)
        with open(path + ".part", "rb") as f:
            found = hashlib.file_digest(f, "sha256").hexdigest()
        if found != sha256:
            sys.exit(f"{url} isn't the one pinned: {found}")
        os.rename(path + ".part", path)
    return path


def language(work, pins, repo, version, out):
    """`/var/lang` of a Lambda image: what a box has there."""
    folder = f"{work}/image"
    shutil.rmtree(folder, ignore_errors=True)
    base.image(work, repo, f"{version}-{pins['lambda']}", folder)
    shutil.rmtree(f"{folder}/var/lang/share", ignore_errors=True)
    base.lean(f"{folder}/var/lang")
    base.from_folder(f"{folder}/var/lang", out)
    shutil.rmtree(folder)


def go(work, pins, out):
    """The module's zip has the files of go.dev's under one folder, and doesn't say which run."""
    with zipfile.ZipFile(fetch(work, *pins["go"])) as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        made = set()
        for name in sorted(src.namelist()):
            rel = name.split("/", 2)[2]
            # Its own tests and API notes aren't needed to build.
            if not rel or rel.endswith("/") or rel.startswith(("test/", "api/", "doc/")):
                continue
            # A module can't have another's go.mod in it: they're called this there.
            rel = "/".join(rel.split("/")[:-1] + ["go.mod"]) if rel.split("/")[-1] == "_go.mod" else rel
            parts = rel.split("/")[:-1]
            for folder in ("/".join(parts[: n + 1]) for n in range(len(parts))):
                if folder not in made:
                    made.add(folder)
                    dst.addfile(layers.entry(folder, 0o755, tarfile.DIRTYPE))
            runs = rel.startswith(("bin/", "pkg/tool/"))
            size = src.getinfo(name).file_size
            with src.open(name) as f:
                dst.addfile(layers.entry(rel, 0o755 if runs else 0o644, size=size), f)
        if not {"bin", "pkg/tool"} <= made:
            sys.exit("Go's module isn't laid out as it was")


def under(root, layer, out):
    """What `layer` has in /opt/<root>, as a pack."""
    with tarfile.open(layer) as src, tarfile.open(out, "w", format=tarfile.PAX_FORMAT) as dst:
        for member in src:
            rel = member.name.removeprefix(f"opt/{root}/")
            if rel == member.name:
                continue
            if member.islnk():
                member.linkname = member.linkname.removeprefix(f"opt/{root}/")
            # A long name is in the header too, which goes before this one.
            member.name, member.pax_headers = rel, {}
            dst.addfile(member, src.extractfile(member) if member.isfile() else None)


def rust(work, pins, out):
    layer = f"{work}/rust.layer"
    layers.rust(layer, *(fetch(work, f"{RUST_DIST}/{part}-{RUST}-{layers.MACHINE}-unknown-linux-gnu.tar.xz", pins[part]) for part in ("rustc", "cargo", "rust-std")))
    under("rust", layer, out)


def bun(work, pins, out):
    layer = f"{work}/bun.layer"
    layers.bun(layer, fetch(work, *pins["bun"]), fetch(work, *BUN_LICENCE))
    under("bun", layer, out)


def gcc(work, pins, out):
    """The compiler, from the image as it is, but with every name of a file a file of its own."""
    folder, layer = f"{work}/image", f"{work}/gcc.layer"
    shutil.rmtree(folder, ignore_errors=True)
    base.image(work, "sam/build-provided.al2023", pins["gcc"], folder, base.AWS)
    base.from_folder(folder, f"{work}/gcc-image.tar", ["usr/bin", "usr/lib", "usr/lib64", "usr/include", "usr/libexec", "usr/share/licenses", "var/lib/rpm"])
    shutil.rmtree(folder)
    # A box refuses the calls make needs this for, as Lambda does.
    spawn = f"{work}/make-spawn.so"
    subprocess.run(["cargo-zigbuild", "zig", "cc", "--", "-target", f"{layers.MACHINE}-linux-gnu.2.34", "-shared", "-fPIC", "-O2", "-s", "-o", spawn, f"{HERE}/../aws/builder/make-spawn.c"], check=True)
    layers.gcc(layer, f"{work}/gcc-image.tar", spawn, f"public.ecr.aws/sam/build-provided.al2023@{pins['gcc']}")
    under("gcc", layer, out)


# What a server runs of it, and what someone who looks after a database does.
POSTGRES_BIN = "postgres initdb pg_basebackup pg_controldata pg_ctl pg_dump pg_dumpall pg_resetwal pg_restore pg_upgrade pg_amcheck vacuumdb psql"


def linked(path):
    """The names of the libraries that the program at `path` is linked to (64 bits, little-endian)."""
    with open(path, "rb") as f:
        elf = f.read()
    if elf[:6] != b"\x7fELF\x02\x01":
        sys.exit(f"{path} isn't a program for 64 bits")
    at, size, count = struct.unpack_from("<Q", elf, 32)[0], *struct.unpack_from("<HH", elf, 54)
    # Each part's kind, and where it is in the file, in memory, and how long.
    parts = [struct.unpack_from("<I4xQQ8xQ", elf, at + n * size) for n in range(count)]
    dynamic = next(((offset, length) for kind, offset, _, length in parts if kind == 2), None)
    if dynamic is None:
        return []
    said = [struct.unpack_from("<QQ", elf, dynamic[0] + n) for n in range(0, dynamic[1], 16)]
    said = said[: said.index((0, 0))]
    names = dict(said)[5]
    names = next(offset + names - address for kind, offset, address, length in parts if kind == 1 and address <= names < address + length)
    return [elf[names + name : elf.index(b"\0", names + name)].decode() for tag, name in said if tag == 1]


def needs(root, file, libraries):
    """The libraries `file` is linked to, and theirs, as paths in `root`."""
    for name in linked(f"{root}/{file}"):
        if name in libraries:
            continue
        places = [f"usr/lib/{layers.MACHINE}-linux-gnu", "usr/lib64", "usr/lib", f"usr/lib/postgresql/{POSTGRES}/lib"]
        at = next((f"{p}/{name}" for p in places if os.path.exists(f"{root}/{p}/{name}")), None)
        if at is None:
            sys.exit(f"{file} needs {name}, which the image doesn't have")
        libraries[name] = at
        needs(root, at, libraries)


def debian_source(root, digest):
    """Which packages the files are from, and where their source is, for the GPL's and LGPL's terms."""
    with open(f"{root}/var/lib/dpkg/status", encoding="utf-8") as f:
        packages = [dict(re.findall(r"^(Package|Version): (.*)$", said, re.MULTILINE)) for said in f.read().split("\n\n") if said.strip()]
    return "\n".join([
        "The files here are taken unchanged from Debian packages, as the image",
        f"{POSTGRES_IMAGE}@{digest} has them; its packages are:",
        "",
        *sorted(f"  {p['Package']} {p['Version']}" for p in packages),
        "",
        "Their licences are in usr/share/doc. The source of each is Debian's source package of the same",
        "version, which https://snapshot.debian.org keeps, and for Postgres's own packages",
        "https://apt.postgresql.org. The forkrail authors also provide it on request, for three years",
        "from each forkrail release that names this pack.",
        "",
    ])


def postgres(work, pins, out):
    """A system of its own with Postgres and nothing it doesn't use: what its box has as `/`
    (crates/helper/src/postgres.rs). Without the compiler for queries, which is larger than all the
    rest and only pays for hours of analytics."""
    image, folder = f"{work}/image", f"{work}/postgres"
    for old in (image, folder):
        shutil.rmtree(old, ignore_errors=True)
    base.image(work, POSTGRES_IMAGE, pins["postgres"], image)
    home, share = f"usr/lib/postgresql/{POSTGRES}", f"usr/share/postgresql/{POSTGRES}"
    files = [f"{home}/bin/{name}" for name in POSTGRES_BIN.split()]
    files += [f"{home}/lib/{name}" for name in sorted(os.listdir(f"{image}/{home}/lib")) if name.endswith(".so") and not name.startswith("llvmjit")]
    # Its tools start one another through a shell.
    files.append("usr/bin/dash")
    libraries = {}
    for file in files:
        needs(image, file, libraries)
    for file in files + sorted(libraries.values()):
        os.makedirs(os.path.dirname(f"{folder}/{file}"), exist_ok=True)
        # What a library's name leads to, under that name.
        shutil.copy(os.path.realpath(f"{image}/{file}"), f"{folder}/{file}")
    loader = {"x86_64": "lib64/ld-linux-x86-64.so.2", "aarch64": "lib/ld-linux-aarch64.so.1"}[layers.MACHINE]
    os.makedirs(os.path.dirname(f"{folder}/usr/{loader}"), exist_ok=True)
    shutil.copy(os.path.realpath(f"{image}/usr/{loader}"), f"{folder}/usr/{loader}")
    for name in ("usr/share/zoneinfo", "usr/lib/locale/C.utf8"):
        shutil.copytree(f"{image}/{name}", f"{folder}/{name}", symlinks=True)
    shutil.copytree(f"{image}/{share}", f"{folder}/{share}")
    shutil.rmtree(f"{folder}/{share}/man", ignore_errors=True)
    # A database's owner may turn it on, as at every provider: `CREATE EXTENSION vector`.
    with open(f"{folder}/{share}/extension/vector.control", "a") as control:
        control.write("trusted = true\n")
    for name in sorted(os.listdir(f"{image}/usr/share/doc")):
        if os.path.exists(f"{image}/usr/share/doc/{name}/copyright"):
            os.makedirs(f"{folder}/usr/share/doc/{name}")
            shutil.copy(os.path.realpath(f"{image}/usr/share/doc/{name}/copyright"), f"{folder}/usr/share/doc/{name}/copyright")
    with open(f"{folder}/usr/share/doc/SOURCE.txt", "w") as f:
        f.write(debian_source(image, pins["postgres"]))
    os.symlink("dash", f"{folder}/usr/bin/sh")
    for name in ("bin", "lib", "lib64"):
        os.makedirs(f"{folder}/usr/{name}", exist_ok=True)
        os.symlink(f"usr/{name}", f"{folder}/{name}")
    # What its box mounts something on.
    for name in ("proc", "sys", "dev", "run", "tmp", "var/tmp", "mnt", "etc/postgresql"):
        os.makedirs(f"{folder}/{name}")
    for name in ("passwd", "group", "hosts", "resolv.conf"):
        open(f"{folder}/etc/{name}", "w").close()
    shutil.rmtree(image)
    base.from_folder(folder, out)
    shutil.rmtree(folder)


PACKS = {
    "node22": ("Node 22", lambda work, pins, out: language(work, pins, "amazon/aws-lambda-nodejs", "22", out)),
    "python3.12": ("Python 3.12", lambda work, pins, out: language(work, pins, "amazon/aws-lambda-python", "3.12", out)),
    "python3.14": ("Python 3.14", lambda work, pins, out: language(work, pins, "amazon/aws-lambda-python", "3.14", out)),
    "go": (f"Go {GO}", go),
    "rust": (f"Rust {RUST}", rust),
    "bun": (f"Bun {BUN}", bun),
    "gcc": ("a C compiler, GCC 11", gcc),
    f"postgres{POSTGRES}": (f"Postgres {POSTGRES}", postgres),
}


def main():
    if len(sys.argv) < 4 or sys.argv[3] not in PINS:
        sys.exit(__doc__)
    work, out, arch = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2]), sys.argv[3]
    os.makedirs(work, exist_ok=True)
    os.makedirs(out, exist_ok=True)
    layers.machine(arch)
    listed = f"{out}/tools-{arch}.json"
    packs = json.load(open(listed))["packs"] if os.path.exists(listed) else {}
    for name in sys.argv[4:] or PACKS:
        shows, make = PACKS[name]
        tar, packed = f"{work}/{name}.tar", f"{work}/{name}.tar.gz"
        make(work, PINS[arch], tar)
        base.packed(tar, packed)
        with open(packed, "rb") as f:
            sha256 = hashlib.file_digest(f, "sha256").hexdigest()
        file = f"forkrail-tool-{name}-{sha256[:12]}-linux-{arch}.tar.gz"
        shutil.move(packed, f"{out}/{file}")
        print(f"{name}: {os.path.getsize(tar) >> 20} MB, {os.path.getsize(f'{out}/{file}') >> 20} MB packed", file=sys.stderr)
        os.remove(tar)
        packs[name] = {"file": file, "sha256": sha256, "bytes": os.path.getsize(f"{out}/{file}"), "shows": shows}
        with open(listed, "w") as f:
            json.dump({"from": FROM, "packs": dict(sorted(packs.items()))}, f, indent=1)
            f.write("\n")


if __name__ == "__main__":
    main()
