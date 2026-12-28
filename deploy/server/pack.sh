#!/usr/bin/env bash
# Pack the release for servers of one processor: `forkrail-server-linux-<arch>.tar.gz` and its
# SHA-256 beside it, which install.sh takes. In there the file's name has the version too: once that
# is signed (`forkrail release-key sign`), an older release can't be passed off as a newer one.
#
#   deploy/server/pack.sh x86_64|aarch64 BIN_DIR BASE_TGZ TOOLS_JSON WEB_TGZ OUT_DIR
#
# BIN_DIR holds the programs, built for it (`cargo zigbuild --release --target
# <arch>-unknown-linux-gnu.2.34`); BASE_TGZ is base.py's for the same processor, and TOOLS_JSON
# tools.py's, whose packs are published beside; WEB_TGZ is the dashboard, web.sh's. The image
# optimizer is packed here (image.sh), which takes npm.
set -euo pipefail
[ $# = 6 ] || { sed -n '2,12s/^# \{0,1\}//p' "$0" >&2; exit 2; }
arch="$1" bin="$2" base="$3" tools="$4" web="$5" out="$6"
here="$(cd "$(dirname "$0")" && pwd)"
name="forkrail-server-linux-$arch.tar.gz"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
case "$arch" in x86_64) machine='\x3e' ;; aarch64) machine='\xb7' ;; *) echo "not a processor: $arch" >&2; exit 2 ;; esac
for program in forkrail forkrail-{helper,router,runtime,builder,server}; do
  # An ELF file says at byte 18 which processor it's for.
  [ "$(dd if="$bin/$program" bs=1 skip=18 count=1 2>/dev/null | od -An -tx1)" = "$(printf "$machine" | od -An -tx1)" ] || { echo "$bin/$program isn't for $arch" >&2; exit 1; }
  install -m 755 "$bin/$program" "$work/"
done
cp "$base" "$work/base.tgz"
grep -q -- "-linux-$arch\." "$tools" || { echo "$tools isn't for $arch" >&2; exit 1; }
cp "$tools" "$work/tools.json"
# Its package has the runtime in it, for one processor too.
tar -xzOf "$web" forkrail-web-built/package.zip > "$work/web.zip"
unzip -p "$work/web.zip" bootstrap | cmp -s - "$bin/forkrail-runtime" || { echo "$web wasn't built with $bin/forkrail-runtime" >&2; exit 1; }
rm "$work/web.zip"
cp "$web" "$work/web.tgz"
tar -xzOf "$web" THIRD-PARTY-NOTICES.txt > "$work/THIRD-PARTY-NOTICES.txt"
bash "$here/image.sh" "$arch" "$work"
cp "$here/setup.sh" "$here/settings.sh" "$here/uninstall.sh" "$here/geoip.sh" "$here/../../LICENSE" "$here/../../NOTICE" "$work/"
mkdir -p "$out"
tar --no-xattrs -C "$work" -czf "$out/$name" .
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../../crates/cli/Cargo.toml" | head -1)"
sum="$(if command -v sha256sum >/dev/null; then sha256sum "$out/$name"; else shasum -a 256 "$out/$name"; fi | cut -d' ' -f1)"
echo "$sum  forkrail-server-$version-linux-$arch.tar.gz" > "$out/$name.sha256"
ls -l "$out/$name" >&2
