#!/usr/bin/env python3
"""Make the shared base every box runs on, `base.tgz`: Amazon Linux 2023 with Node 24 and Python
3.13, taken from AWS's own Lambda images on Docker Hub (the same as on public.ecr.aws), so a
package runs on a server as it runs on Lambda; and the builds' tools, as the builder's image has
them (deploy/aws/builder.sh): the everyday commands (tar, git, find ...), both languages in one
folder, pnpm and yarn, and a script for each tool that a server gets with the first build that needs
it (tools.py). Needs Python 3.14 or the `zstd` command.

    python3 deploy/server/base.py WORK_DIR [x86_64|arm64]

The same images make the same bytes, so a release whose base is the last one's leaves a server's as
it is. On a Mac, WORK_DIR must be on a disk that tells `A` from `a` (deploy/release/server.sh makes
one): Linux has files whose names differ in that alone.
"""

import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import threading
import urllib.request

sys.path.insert(0, f"{os.path.dirname(os.path.abspath(__file__))}/../aws/builder")
import layers  # noqa: E402

DOCKER = "registry-1.docker.io"
AWS = "public.ecr.aws"
TYPES = ", ".join(f"application/vnd.{t}+json" for t in ("oci.image.index.v1", "docker.distribution.manifest.list.v2", "docker.distribution.manifest.v2", "oci.image.manifest.v1"))


class NoToken(urllib.request.HTTPRedirectHandler):
    """A layer's download is a redirect to storage that mustn't be sent our token."""

    def redirect_request(self, *args):
        request = super().redirect_request(*args)
        request.remove_header("Authorization")
        return request


OPEN = urllib.request.build_opener(NoToken).open


def get(url, token=None):
    headers = {"Accept": TYPES} | ({"Authorization": f"Bearer {token}"} if token else {})
    return OPEN(urllib.request.Request(url, headers=headers), timeout=120)


def image(work, repo, tag, out, registry=DOCKER):
    """Unpack the image `repo`:`tag` (or its digest) in `out`; its layers are kept in `work`."""
    keys = {DOCKER: f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull", AWS: "https://public.ecr.aws/token/"}
    token = json.load(get(keys[registry]))["token"]
    at = f"https://{registry}/v2/{repo}"
    text = get(f"{at}/manifests/{tag}", token).read()
    if tag.startswith("sha256:") and hashlib.sha256(text).hexdigest() != tag.removeprefix("sha256:"):
        sys.exit(f"{repo}: not the image that was asked for")
    manifest = json.loads(text)
    if "manifests" in manifest:
        digest = next(m["digest"] for m in manifest["manifests"] if m["platform"]["os"] == "linux")
        manifest = json.load(get(f"{at}/manifests/{digest}", token))
    os.makedirs(out)
    for layer in manifest["layers"]:
        digest = layer["digest"].removeprefix("sha256:")
        blob = f"{work}/blob-{digest}"
        if not os.path.exists(blob):
            with get(f"{at}/blobs/{layer['digest']}", token) as r, open(blob + ".part", "wb") as w:
                shutil.copyfileobj(r, w)
            with open(blob + ".part", "rb") as f:
                found = hashlib.file_digest(f, "sha256").hexdigest()
            if found != digest:
                sys.exit(f"{blob}: not what its digest says")
            os.rename(blob + ".part", blob)
        unpack(blob, out)
        # For who isn't root: Amazon's folders let nobody write, and some files nobody read.
        for folder, _, files in os.walk(out):
            os.chmod(folder, os.stat(folder).st_mode | 0o700)
            for file in (f"{folder}/{f}" for f in files):
                if not os.path.islink(file):
                    os.chmod(file, os.stat(file).st_mode | 0o600)
        with tarfile.open(blob) as members:
            for member in members:
                if member.issym():
                    link_inside(out, member.name, member.linkname)


def unpack(blob, out):
    """Unpack a layer in `out`. The folder itself is a member without a name in some of Amazon's, which
    a Mac's tar calls a failure: it never gets to see one."""
    with subprocess.Popen(["tar", "-xf", "-", "-C", out, "--no-same-owner"], stdin=subprocess.PIPE, stderr=subprocess.PIPE) as tar:
        said = []
        reader = threading.Thread(target=lambda: said.append(tar.stderr.read()))
        reader.start()
        try:
            with tarfile.open(blob) as members, tarfile.open(fileobj=tar.stdin, mode="w|", format=tarfile.PAX_FORMAT) as passed:
                for member in members:
                    if member.name.strip("/"):
                        passed.addfile(member, members.extractfile(member) if member.isreg() else None)
            tar.stdin.close()
        except BrokenPipeError:
            pass
        reader.join()
    if tar.returncode:
        sys.exit(f"{blob}: tar: {said[0].decode(errors='replace').strip()[-2000:]}")


def entries(folder, parts):
    """Every file of `folder`, or of `parts` of it, as a tar's entries, in one order."""
    for at, folders, files in (found for part in parts for found in os.walk(f"{folder}/{part}".rstrip("/"))):
        folders.sort()
        links = [f for f in folders if os.path.islink(f"{at}/{f}")]
        for name in ["", *sorted(files + links)]:
            path = f"{at}/{name}".rstrip("/")
            rel = os.path.relpath(path, folder)
            if rel != ".":
                yield path, rel


def from_folder(folder, out, parts=("",), links=False):
    """A tar of `folder`, or of `parts` of it, the same whoever makes it and when. A file with two
    names is there twice, or with `links` once and a link to it."""
    with tarfile.open(out, "w", format=tarfile.PAX_FORMAT, dereference=False) as tar:
        for path, rel in entries(folder, parts):
            info = tar.gettarinfo(path, rel)
            if info.islnk() and not links:
                info.type, info.size = tarfile.REGTYPE, os.path.getsize(path)
            info.mode = 0o755 if info.isdir() or info.mode & 0o111 else 0o644
            time = int(info.mtime)
            layers.normalized(info)
            # Its compiled file names the time: with another, Python compiles it at every start.
            if rel.endswith(".py"):
                info.mtime = time
            with open(path, "rb") if info.isfile() else open(os.devnull, "rb") as f:
                tar.addfile(info, f)


def packed(tar, out):
    """`tar` compressed, with nothing of when or where in it."""
    with open(tar, "rb") as src, open(out, "wb") as raw, gzip.GzipFile("", "wb", 6, raw, 0) as dst:
        shutil.copyfileobj(src, dst, 1 << 20)


def link_inside(root, name, target):
    """Make the image's link `name` one that stays in `root` wherever that is: Amazon's lead from
    the image's `/` (`/etc/pki/tls/openssl.cnf`), which outside a box is the machine's own. So they
    are made relative, and one that climbs past `/` stops there, as in a box."""
    name = os.path.normpath(f"/{name}")
    folder = os.path.dirname(name)
    if os.path.realpath(f"{root}{folder}") != os.path.realpath(root) + folder.rstrip("/"):
        sys.exit(f"{name}: in a folder that is itself a link")
    path = f"{root}{name}"
    if os.path.lexists(path):
        os.unlink(path)
    os.symlink(os.path.relpath(os.path.normpath(os.path.join(folder, target)).replace("//", "/"), folder), path)


# For the terms of the GPL and LGPL.
SOURCE = """The files of this system are taken unchanged from Amazon Linux 2023 packages, as AWS's Lambda images
for Node.js and Python have them. `rpm -qa --root` on this folder lists the packages with their
versions, and their licences are in this folder. The source of each is Amazon Linux 2023's source
package of the same version: on Amazon Linux 2023, `dnf download --source NAME-VERSION`. The forkrail
authors also provide it on request, for three years from each forkrail release that carries them.
"""

SHIMS = ("pnpm", "pnpx", "yarn", "yarnpkg")
# The tools a server fetches (tools.py), by the folder of `/opt/fetched` a build finds them in: the
# tool, where its programs are in it, and which. `bin` is on the builds' PATH, the others where the
# builder wants them (crates/server/src/builds.rs, `variables`).
CC = "cc gcc c++ g++ make as ld ar ranlib nm strip objcopy"
FETCHED = {
    "bin": [
        ("go", "bin", "go gofmt"),
        ("rust", "bin", "cargo rustc rustdoc"),
        ("bun", "bin", "bun bunx"),
        ("python3.12", "bin", "python3.12"),
        ("python3.14", "bin", "python3.14"),
    ],
    "node22": [("node22", "bin", "node npm npx corepack")],
    "cc": [("gcc", "cc-bin", CC)],
}


def lean(lang):
    """Leave out of a Python's folder what no app or build uses, two thirds of it: its own tests,
    the library for programs that have a Python in them, and its editor."""
    lib = f"{lang}/lib"
    for python in (f"{lib}/{n}" for n in os.listdir(lib) if n.startswith("python3.")):
        for name in os.listdir(python):
            if name in ("test", "idlelib", "turtledemo"):
                shutil.rmtree(f"{python}/{name}")
            elif name.startswith("config-"):
                for file in os.listdir(f"{python}/{name}"):
                    if file.endswith(".a"):
                        os.remove(f"{python}/{name}/{file}")


def build_tools(work, base):
    """`base/build`: `lang` is Python's folder with Node's files beside its own, as links to the
    same files where they're the same, and `opt` what builds have beside them."""
    lang = f"{base}/build/lang"
    os.makedirs(f"{base}/build")
    shutil.copytree(f"{base}/python3.13", lang, symlinks=True, copy_function=os.link)
    for part in ("bin", "lib/node_modules", "include"):
        # As `cp -al --update=none` does, which Debian 12's `cp` can't.
        for folder, folders, files in os.walk(f"{base}/node24/{part}"):
            to = f"{lang}/{os.path.relpath(folder, f'{base}/node24')}"
            os.makedirs(to, exist_ok=True)
            for file in files + [f for f in folders if os.path.islink(f"{folder}/{f}")]:
                if not os.path.lexists(f"{to}/{file}"):
                    os.link(f"{folder}/{file}", f"{to}/{file}", follow_symlinks=False)
    bin = f"{base}/build/opt/forkrail/bin"
    os.makedirs(bin)
    for tool in SHIMS:
        script(f"{bin}/{tool}", f'exec corepack {tool} "$@"')
    # A build has the server's tools at `/opt/tools`, also one that comes while it runs, which the
    # builder asks for.
    os.makedirs(f"{base}/build/opt/tools")
    # What is compiled is told where the compiler is.
    os.symlink("tools/gcc", f"{base}/build/opt/gcc")
    for folder, tools in FETCHED.items():
        os.makedirs(f"{base}/build/opt/fetched/{folder}")
        for tool, at, programs in tools:
            for program in programs.split():
                needed = f"[ -e /opt/tools/{tool} ] || /var/runtime/bootstrap tool {tool} || exit 127"
                script(f"{base}/build/opt/fetched/{folder}/{program}", f'{needed}\nexec /opt/tools/{tool}/{at}/{program} "$@"')


def commands(work, base, arch):
    """The everyday commands Lambda's images haven't got, as the builder's image has them: in the
    system, and git in the builds' `/opt/git`, where only the install of a project's dependencies
    looks for it (FORKRAIL_GIT)."""
    layers.machine(arch)
    layers.commands(f"{work}/commands.tar", layers.commands_packages(f"{os.path.dirname(layers.__file__)}/commands-{arch}.txt", f"{work}/packages"))
    with tarfile.open(f"{work}/commands.tar") as tar:
        for member in tar:
            root = f"{base}/build" if member.name.startswith("opt/") else f"{base}/os"
            path = f"{root}/{member.name}"
            if member.isdir():
                os.makedirs(path, exist_ok=True)
            elif os.path.lexists(path):
                sys.exit(f"{member.name}: the image has one already")
            elif member.issym():
                os.symlink(member.linkname, path)
            elif member.islnk():
                os.link(f"{root}/{member.linkname}", path)
            else:
                with open(path, "wb") as f:
                    shutil.copyfileobj(tar.extractfile(member), f)
                os.chmod(path, member.mode)
    os.remove(f"{work}/commands.tar")


def script(path, text):
    with open(path, "w") as f:
        f.write(f"#!/bin/sh\n{text}\n")
    os.chmod(path, 0o755)


def main():
    work = os.path.abspath(sys.argv[1])
    arch = sys.argv[2] if len(sys.argv) > 2 else "x86_64"
    os.makedirs(work, exist_ok=True)
    for name in ("node", "python", "img"):
        shutil.rmtree(f"{work}/{name}", ignore_errors=True)
    image(work, "amazon/aws-lambda-nodejs", f"24-{arch}", f"{work}/node")
    image(work, "amazon/aws-lambda-python", f"3.13-{arch}", f"{work}/python")
    base = f"{work}/img/base"
    os.makedirs(base)
    os.rename(f"{work}/node/var/lang", f"{base}/node24")
    os.rename(f"{work}/python/var/lang", f"{base}/python3.13")
    os.rename(f"{work}/node", f"{base}/os")
    shutil.rmtree(f"{base}/os/var/runtime")
    # Nobody signs in in a box, and `from_folder` lets everyone read every file.
    for file in (f"{base}/os/etc/{name}" for name in ("shadow", "gshadow")):
        if os.path.exists(file):
            os.remove(file)
    lean(f"{base}/python3.13")
    build_tools(work, base)
    commands(work, base, {"arm64": "aarch64"}.get(arch, arch))
    for extra in ("include", "share"):
        shutil.rmtree(f"{base}/node24/{extra}", ignore_errors=True)
    # What the helper mounts over: the base is read-only, so they must be there.
    for folder in ("proc", "sys", "dev", "run", "tmp", "build", "var/lang", "var/task", "var/runtime", "opt"):
        os.makedirs(f"{base}/os/{folder}", exist_ok=True)
    for file in ("var/runtime/bootstrap", "var/runtime/forkrail-runtime", "etc/resolv.conf", "etc/hosts"):
        open(f"{base}/os/{file}", "a").close()
    with open(f"{base}/os/usr/share/licenses/SOURCE.txt", "w") as f:
        f.write(SOURCE)
    from_folder(f"{work}/img", f"{work}/base.tar", links=True)
    packed(f"{work}/base.tar", f"{work}/base.tgz")
    os.remove(f"{work}/base.tar")
    print(f"{work}/base.tgz", os.path.getsize(f"{work}/base.tgz") >> 20, "MB")


if __name__ == "__main__":
    main()
