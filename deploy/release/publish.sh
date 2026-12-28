#!/usr/bin/env bash
# Publishes a forkrail release where users download it, as a GitHub release of REPO tagged
# v<version>: the release folder deploy/aws/bundle.sh made, as one tar file that `forkrail
# install` downloads for its own version (crates/cli/src/install/download.rs); the CLI for macOS
# and Linux, which install.sh fetches, and for Windows, which install.ps1 fetches; and the two
# scripts themselves; and the files servers install forkrail from, with their script. Each file has a
# .sha256 beside it.
# REPO is also where forkrail's source is published, so its README is this repository's README.md.
# GitHub serves the downloads, so a release costs nothing to host.
#
#   deploy/release/publish.sh DIR            build the CLIs, pack DIR, and publish them
#   deploy/release/publish.sh DIR --dry-run  everything but publishing: the files are in DIR.out
#   deploy/release/publish.sh DIR --windows  only the Windows CLIs and install.ps1 (in DIR.windows),
#                                            added to the version's release that's out already
#   deploy/release/publish.sh DIR --pack     only the release file, its .sha256 (signed, with
#                                            FORKRAIL_RELEASE_SIGNING_KEY) and forkrail-latest.json, in
#                                            DIR.out: a release to try upgrades with from a bucket
#
# Everything but --pack and --windows takes the servers' files from DIR.server, which
# deploy/release/server.sh made from the same commit. The packs that servers' builds fetch are a
# release of their own, `tools`, whose files are named by what's in them: those that aren't there yet
# are added first.
#
# Only the files manifest.json names are packed, and the dashboard's build is checked first: no
# source (bundle.sh builds it without), no source maps or .env files, nothing that looks like a key.
# The release is packed before the CLIs are built, and each CLI is built with its SHA-256
# (FORKRAIL_RELEASE_SHA256), so `forkrail install` takes that release and no other: run this
# script whole for every change to the release, never `gh release upload` a new tar by hand.
#
# REPO (default forkrail/forkrail) must be public for strangers to download from it.
# Needs gh (signed in, allowed to make releases in REPO), cargo, cargo-zigbuild, the Rust targets
# below (rustup target add ...), tar, zip and shasum. The version is crates/cli/Cargo.toml's: the CLI
# downloads the release of its own version, so publish a new version for every release.
#
# On a Mac it also builds the Mac app, Forkrail.dmg (deploy/macos/build-app.sh).
#
# Installs upgrade themselves (Settings > Updates, crates/cli/src/install/upgrade.rs) only to a
# release whose .sha256 is signed with forkrail's release key, the private half of
# deploy/release/release-key.pub (made once with `forkrail release-key new DIR`, kept off GitHub):
# publishing needs its file in FORKRAIL_RELEASE_SIGNING_KEY, and adds the .sha256.sig and
# forkrail-latest.json (this version, with deploy/release/release.json: its notes, monthly cost
# and the oldest CLI that may change an install running it), which installs read daily.
#
# The macOS CLIs are signed with the Developer ID Application identity FORKRAIL_SIGN_IDENTITY
# (`security find-identity -v -p codesigning` lists them) and notarized by Apple with the
# notarytool keychain profile FORKRAIL_NOTARY_PROFILE (`xcrun notarytool store-credentials`), so
# macOS opens them even when they're downloaded in a browser. Publishing needs both; a dry run
# without them builds the CLIs unsigned (`deploy/release/sign-macos.sh` signs a published one).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
REPO="${REPO:-forkrail/forkrail}"
MAC_TARGETS="aarch64-apple-darwin x86_64-apple-darwin"
LINUX_TARGETS="x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu"
# Windows on Intel and AMD, and on Arm. Built with zig like Linux's, as .zip files (Windows opens
# those itself). Unsigned: Windows says so the first time someone runs forkrail.exe it downloaded
# in a browser; install.ps1's download isn't marked as from the internet, so it isn't asked about.
WINDOWS_TARGETS="x86_64-pc-windows-gnu aarch64-pc-windows-gnullvm"

log() { echo "==> $*" >&2; }
die() { echo "$*" >&2; exit 1; }

usage="usage: $0 DIR [--dry-run] [--windows] [--pack]"
[ $# -ge 1 ] || die "$usage"
DIR="$(cd "$1" && pwd)"
DRY=""
ONLY=""
shift
for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY=--dry-run ;;
    --windows) ONLY=windows ;;
    --pack) ONLY=pack DRY=--dry-run ;;
    *) die "$usage" ;;
  esac
done
[ -f "$DIR/manifest.json" ] || die "$DIR has no manifest.json: make it with deploy/aws/bundle.sh"
grep -q '"web_built"' "$DIR/manifest.json" || die "$DIR has no built dashboard: make it again with this checkout's bundle.sh"
! grep -q '"web":' "$DIR/manifest.json" || die "$DIR has the dashboard's source (web): make it again with this checkout's bundle.sh"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/crates/cli/Cargo.toml" | head -1)"
grep -q "\"version\": \"$version\"" "$DIR/manifest.json" || die "$DIR isn't version $version"
grep -q '"notices"' "$DIR/manifest.json" && [ -f "$DIR/LICENSE" ] && [ -f "$DIR/NOTICE" ] || die "$DIR has no LICENSE, NOTICE and notices: make it again with this checkout's bundle.sh"
for tool in cargo tar shasum; do command -v "$tool" >/dev/null || die "needs $tool"; done
[ "$ONLY" = pack ] || for tool in cargo-zigbuild zip; do command -v "$tool" >/dev/null || die "needs $tool"; done
# As bundle.sh: no paths of this machine's in the binaries.
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$HOME=~"
[ "$DRY" = --dry-run ] || command -v gh >/dev/null || die "needs gh"
SIGN="${FORKRAIL_SIGN_IDENTITY:-}"
NOTARY="${FORKRAIL_NOTARY_PROFILE:-}"
if [ "$(uname -s)" = Darwin ] && [ "$DRY" != --dry-run ] && [ -z "$ONLY" ] && { [ -z "$SIGN" ] || [ -z "$NOTARY" ]; }; then
  die "set FORKRAIL_SIGN_IDENTITY and FORKRAIL_NOTARY_PROFILE: macOS CLIs are published signed and notarized"
fi

SIGNING_KEY="${FORKRAIL_RELEASE_SIGNING_KEY:-}"
if [ "$DRY" != --dry-run ] && [ "$ONLY" != windows ] && [ ! -f "$SIGNING_KEY" ]; then
  die "set FORKRAIL_RELEASE_SIGNING_KEY to the release key's file: installs upgrade only to a signed release"
fi
# A published release trusts forkrail's own key only: its CLIs (built here) and its upgrader (the
# control function in DIR, built by bundle.sh) must not have been built with a test key.
if [ "$DRY" != --dry-run ]; then
  [ -z "${FORKRAIL_RELEASE_KEY:-}" ] || die "FORKRAIL_RELEASE_KEY is set (a test key): unset it to publish, and make DIR again with bundle.sh without it"
  own_key="$(grep -v '^#' "$ROOT/deploy/release/release-key.pub" | grep -m1 . | tr -d '[:space:]')"
  dir_key="$(sed -n 's/^ *"release_key": "\([^"]*\)".*/\1/p' "$DIR/manifest.json")"
  [ -n "$own_key" ] && [ "$dir_key" = "$own_key" ] || die "$DIR was built to trust another release key ($dir_key), not deploy/release/release-key.pub's: make it again with bundle.sh, without FORKRAIL_RELEASE_KEY"
fi
SERVER="$DIR.server"
SERVER_ARCHS="x86_64 aarch64"
if [ -z "$ONLY" ]; then
  said() { sed -n "s/^ *\"$2\": \"\([^\"]*\)\".*/\1/p" "$1"; }
  how="make them with deploy/release/server.sh WEB_DIR $SERVER"
  [ -f "$SERVER/server.json" ] || die "$SERVER has no files for servers: $how"
  for what in version commit release_key; do
    [ "$(said "$SERVER/server.json" "$what")" = "$(said "$DIR/manifest.json" "$what")" ] || die "$SERVER isn't of the same $what as $DIR: $how"
  done
  for arch in $SERVER_ARCHS; do
    file="forkrail-server-linux-$arch.tar.gz"
    # Its .sha256 names it with the version (deploy/server/pack.sh), which is what gets signed.
    [ "$(cat "$SERVER/$file.sha256" 2>/dev/null)" = "$(shasum -a 256 "$SERVER/$file" | cut -d' ' -f1)  forkrail-server-$version-linux-$arch.tar.gz" ] || die "$SERVER/$file isn't what its .sha256 says: $how"
    # Every pack it names is there, as it was made.
    python3 - "$SERVER/tools/tools-$arch.json" <<'PY' || die "$SERVER/tools isn't what $file fetches from: $how"
import hashlib, json, os, sys
folder = os.path.dirname(sys.argv[1])
for pack in json.load(open(sys.argv[1]))["packs"].values():
    with open(f"{folder}/{pack['file']}", "rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != pack["sha256"]:
            sys.exit(f"{pack['file']} isn't what tools-*.json says")
PY
    tar -xzOf "$SERVER/$file" ./tools.json | cmp -s - "$SERVER/tools/tools-$arch.json" || die "$SERVER/$file names other packs than $SERVER/tools has: $how"
  done
fi
min_cli="$(sed -n 's/^ *"min_cli": "\([^"]*\)".*/\1/p' "$ROOT/deploy/release/release.json")"
printf '%s\n%s\n' "$min_cli" "$version" | sort -C -V || [ "$min_cli" = "$version" ] || die "deploy/release/release.json's min_cli ($min_cli) is newer than this version ($version)"

# A Windows-only run keeps its files apart, so the whole release's DIR.out stays as it was.
OUT="$DIR.out"
[ "$ONLY" != windows ] || OUT="$DIR.windows"
rm -rf "$OUT"
mkdir -p "$OUT"
# macOS tar keeps files' extended attributes (com.apple.provenance) and ._ files otherwise,
# which other tars warn about.
export COPYFILE_DISABLE=1
sum() { (cd "$(dirname "$1")" && shasum -a 256 "$(basename "$1")") > "$1.sha256"; }

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

if [ "$ONLY" != windows ]; then
log "checking the dashboard's build"
mkdir -p "$stage/web"
tar -xzf "$DIR/web-built.tar.gz" -C "$stage/web"
found="$(find "$stage/web" \( -name source.zip -o -name '*.map' -o -name '.env*' -o -name '*.pem' \) -print)"
[ -z "$found" ] || die "the dashboard's build has files that mustn't be published:
$found"
keys='AKIA[0-9A-Z]{16}|ASIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY-----|sk_live_[0-9A-Za-z]{10,}|gh[pousr]_[0-9A-Za-z]{30,}|github_pat_[0-9A-Za-z_]{20,}|xox[abprs]-[0-9A-Za-z-]{10,}'
found="$(grep -rlE "$keys" "$stage/web" || true)"
[ -z "$found" ] || die "the dashboard's build has what looks like a key:
$found"
rm -rf "$stage/web"

# The manifest and the files it names, nothing else the folder has.
log "packing the release (version $version)"
mkdir -p "$stage/forkrail-release-$version"
ln -s "$DIR/manifest.json" "$stage/forkrail-release-$version/manifest.json"
sed -n 's/^ *"\([a-z_]*\)": "\([^"]*\)",\{0,1\}$/\1 \2/p' "$DIR/manifest.json" | grep -Ev '^(version|commit|release_key) ' | cut -d' ' -f2 |
  while IFS= read -r file; do
    case "$file" in */* | .*) die "manifest.json names $file, which isn't a file in $DIR" ;; esac
    [ -e "$DIR/$file" ] || die "$DIR has no $file"
    ln -s "$DIR/$file" "$stage/forkrail-release-$version/$file"
  done
# The folder's own time is the manifest's, so the same DIR packs to the same SHA-256 every time:
# after a --dry-run, publishing finds its CLIs built already.
touch -r "$DIR/manifest.json" "$stage/forkrail-release-$version"
tar --no-xattrs -C "$stage" -chf "$OUT/forkrail-release-$version.tar" "forkrail-release-$version"
sum "$OUT/forkrail-release-$version.tar"
log "packed: $(tar -tf "$OUT/forkrail-release-$version.tar" | grep -c .) entries, $(du -h "$OUT/forkrail-release-$version.tar" | cut -f1)"
fi
# Every CLI built below installs this release and no other (crates/cli/src/install/download.rs
# `pinned`): the .sha256 published beside it is only as trustworthy as the release itself. With
# --windows, the Windows CLIs install the release this version already published.
if [ "$ONLY" = windows ]; then
  FORKRAIL_RELEASE_SHA256="$(gh release download "v$version" --repo "$REPO" --pattern "forkrail-release-$version.tar.sha256" --output - | cut -d' ' -f1)"
else
  FORKRAIL_RELEASE_SHA256="$(cut -d' ' -f1 "$OUT/forkrail-release-$version.tar.sha256")"
fi
printf '%s' "$FORKRAIL_RELEASE_SHA256" | grep -Eq '^[0-9a-f]{64}$' || die "the release's SHA-256 isn't one: $FORKRAIL_RELEASE_SHA256"
export FORKRAIL_RELEASE_SHA256

build() {
  local target="$1" tool="$2"
  log "building the CLI for $target"
  case "$tool-$target" in
    # aws-lc's extra CPU-jitter entropy source needs POSIX headers that zig's MinGW doesn't have;
    # without it aws-lc seeds from Windows' own generator, as BoringSSL does everywhere.
    zig-*-windows-*) (cd "$ROOT" && AWS_LC_SYS_NO_JITTER_ENTROPY=1 cargo zigbuild --release --target "$target" -p forkrail-cli >&2) ;;
    zig-*) (cd "$ROOT" && cargo zigbuild --release --target "$target.2.17" -p forkrail-cli >&2) ;;
    *) (cd "$ROOT" && cargo build --release --target "$target" -p forkrail-cli >&2) ;;
  esac
  mkdir -p "$stage/$target"
  case "$target" in
    *-windows-*)
      cp "$ROOT/target/$target/release/forkrail.exe" "$DIR/LICENSE" "$DIR/NOTICE" "$DIR/THIRD-PARTY-NOTICES.txt" "$stage/$target/"
      rm -f "$OUT/forkrail-$target.zip"
      (cd "$stage/$target" && zip -q -X "$OUT/forkrail-$target.zip" forkrail.exe LICENSE NOTICE THIRD-PARTY-NOTICES.txt)
      sum "$OUT/forkrail-$target.zip"
      ;;
    *)
      cp "$ROOT/target/$target/release/forkrail" "$DIR/LICENSE" "$DIR/NOTICE" "$DIR/THIRD-PARTY-NOTICES.txt" "$stage/$target/"
      case "$target" in *-apple-darwin) [ -z "$SIGN" ] || "$ROOT/deploy/release/sign-macos.sh" "$stage/$target/forkrail" ;; esac
      tar --no-xattrs -C "$stage/$target" -czf "$OUT/forkrail-$target.tar.gz" forkrail LICENSE NOTICE THIRD-PARTY-NOTICES.txt
      sum "$OUT/forkrail-$target.tar.gz"
      ;;
  esac
}
if [ "$ONLY" = pack ]; then
  # Only this machine's CLI, to sign with: built with the release key it was given
  # (FORKRAIL_RELEASE_KEY), like the control function in DIR.
  (cd "$ROOT" && cargo build --release -p forkrail-cli >&2)
  mkdir -p "$ROOT/target/$(rustc -vV | sed -n 's/^host: //p')/release"
  cp "$ROOT/target/release/forkrail" "$ROOT/target/$(rustc -vV | sed -n 's/^host: //p')/release/forkrail"
elif [ "$ONLY" = windows ]; then
  log "only Windows: the release's other files stay as they are"
elif [ "$(uname -s)" = Darwin ]; then
  for t in $MAC_TARGETS; do build "$t" cargo; done
  # The Mac app, with both CLIs in it, as Forkrail.dmg (signed and notarized when they are).
  lipo -create -output "$stage/forkrail-universal" "$stage/aarch64-apple-darwin/forkrail" "$stage/x86_64-apple-darwin/forkrail"
  FORKRAIL_CLI="$stage/forkrail-universal" "$ROOT/deploy/macos/build-app.sh" "$stage/app"
  cp "$stage/app/Forkrail.dmg" "$stage/app/Forkrail.dmg.sha256" "$OUT/"
else
  log "not on a Mac: no macOS CLI in this release"
fi
[ -n "$ONLY" ] || for t in $LINUX_TARGETS; do build "$t" zig; done
[ "$ONLY" = pack ] || for t in $WINDOWS_TARGETS; do build "$t" zig; done

# macOS's /bin/sh (bash 3.2) misreads non-ASCII text next to a variable, and Windows PowerShell
# reads a script with no byte order mark in the system's code page: keep both scripts ASCII.
scripts="install.sh install.ps1"
[ "$ONLY" != windows ] || scripts=install.ps1
[ "$ONLY" != pack ] || scripts=""
for script in $scripts; do
  ! LC_ALL=C grep -n '[^[:print:][:space:]]' "$ROOT/deploy/release/$script" || die "$script has non-ASCII characters"
  cp "$ROOT/deploy/release/$script" "$OUT/$script"
  sum "$OUT/$script"
done
if [ -z "$ONLY" ]; then
  for arch in $SERVER_ARCHS; do cp "$SERVER/forkrail-server-linux-$arch.tar.gz" "$SERVER/forkrail-server-linux-$arch.tar.gz.sha256" "$OUT/"; done
  ! LC_ALL=C grep -n '[^[:print:][:space:]]' "$ROOT/deploy/server/install.sh" || die "deploy/server/install.sh has non-ASCII characters"
  cp "$ROOT/deploy/server/install.sh" "$OUT/server-install.sh"
  sum "$OUT/server-install.sh"
fi
[ "$ONLY" = windows ] || cp "$DIR/LICENSE" "$DIR/NOTICE" "$DIR/THIRD-PARTY-NOTICES.txt" "$OUT/"

if [ "$ONLY" != windows ]; then
  # What an install's daily look for a new release reads (crates/cli/src/install/upgrade.rs `Latest`).
  python3 - "$ROOT/deploy/release/release.json" "$version" "$OUT" > "$OUT/forkrail-latest.json" <<'PY'
import glob, json, sys
about = json.load(open(sys.argv[1]))
servers = bool(glob.glob(sys.argv[3] + "/forkrail-server-linux-*.tar.gz"))
print(json.dumps({"version": sys.argv[2], "notes": about.get("notes", []), "monthly_usd": about.get("monthly_usd", 0), "min_cli": about.get("min_cli", sys.argv[2]), "servers": servers}, indent=2))
PY
  # Signed by this machine's own CLI, which refuses a key that isn't the one it was built with.
  signer="$ROOT/target/$(rustc -vV | sed -n 's/^host: //p')/release/forkrail"
  if [ -f "$SIGNING_KEY" ]; then
    [ -x "$signer" ] || die "no CLI for this machine at $signer to sign the release with"
    for signed in "$OUT/forkrail-release-$version.tar.sha256" "$OUT"/forkrail-server-linux-*.tar.gz.sha256; do
      # --pack has none for servers.
      [ ! -f "$signed" ] || "$signer" release-key sign --key "$SIGNING_KEY" "$signed"
    done
  else
    log "dry run without FORKRAIL_RELEASE_SIGNING_KEY: the release isn't signed"
  fi
fi

log "the release's files, in $OUT:"
ls -l "$OUT" >&2
if [ "$DRY" = --dry-run ]; then
  log "dry run: nothing published"
  exit 0
fi

tag="v$version"
commit="$(sed -n 's/.*"commit": "\([0-9a-f]*\)".*/\1/p' "$DIR/manifest.json")"
notes="forkrail $version, from commit ${commit:-unknown}. Install the CLI on macOS or Linux with:

    curl -fsSL https://forkrail.com/install | sh

or on Windows, in PowerShell:

    irm https://forkrail.com/install.ps1 | iex

then run \`forkrail install\`, which puts forkrail in your AWS account. To run it on a server of your own instead, without AWS (Debian 12 or newer, Ubuntu 24.04 or newer), run there:

    curl -fsSL https://forkrail.com/server | sudo sh

On a Mac you can use the app instead: https://forkrail.com/download/mac (Forkrail.dmg). forkrail is open source under the Apache License 2.0.

Already installed? Upgrade from the dashboard (Settings > Updates), or update the CLI as above and run \`forkrail upgrade\`."
if [ -z "$ONLY" ]; then
  # Before the release that names them. Never the newest release, which the downloads' addresses mean.
  gh release view tools --repo "$REPO" >/dev/null 2>&1 ||
    gh release create tools --repo "$REPO" --latest=false --title "Tools for servers" --notes "What forkrail on a server of your own fetches when a build or a database first needs it: languages, compilers and Postgres, as their makers publish them. Each file has its licences inside. Servers fetch these themselves, checked against the SHA-256 their release names."
  there="$(gh release view tools --repo "$REPO" --json assets --jq '.assets[].name')"
  for pack in "$SERVER"/tools/*.tar.gz; do
    grep -qxF "$(basename "$pack")" <<< "$there" || { log "adding $(basename "$pack") to the tools"; gh release upload tools --repo "$REPO" "$pack"; }
  done
fi
if gh release view "$tag" --repo "$REPO" >/dev/null 2>&1; then
  log "updating the release $tag in $REPO"
  gh release upload "$tag" --repo "$REPO" --clobber "$OUT"/*
  # Its notes name every system the release has a CLI for.
  [ "$ONLY" != windows ] || gh release edit "$tag" --repo "$REPO" --notes "$notes" >/dev/null
elif [ "$ONLY" = windows ]; then
  die "$REPO has no release $tag to add Windows to: publish the whole release first (without --windows)"
else
  log "publishing $tag in $REPO"
  gh release create "$tag" --repo "$REPO" --title "forkrail $version" --notes "$notes" "$OUT"/*
fi
log "published: https://github.com/$REPO/releases/tag/$tag"
