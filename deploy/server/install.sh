#!/bin/sh
# Installs forkrail on this server, or brings it up to the newest release: checks the server first,
# and changes nothing until the checks pass.
#
#   curl -fsSL https://forkrail.com/server | sudo sh
#   curl -fsSL https://forkrail.com/server | sudo FORKRAIL_BASE_DOMAIN=apps.example.com sh
#
# forkrail.com/server redirects to this script in the newest release. `forkrail install
# root@SERVER`, on a computer of one's own, runs the same script on the server over SSH.
#
#   FORKRAIL_BASE_DOMAIN  the domain apps get names under; kept from the first time
#   FORKRAIL_CLOUD=CODE   connects the server to Forkrail Cloud afterwards; one that has forkrail
#                         already, new enough to connect, is only connected
#   FORKRAIL_CHECK=1      only the checks
#   FORKRAIL_SERVER_RELEASE  a release's file on this server, in place of the download
#   FORKRAIL_VERSION, FORKRAIL_RELEASE_URL  a release by number, or by its file's address
#   FORKRAIL_SHA256       what the file must be
#   FORKRAIL_MARKS=1      lines for a program that shows this to somebody (`::step download`), beside
#                         the ones for people: crates/cli/src/server_setup.rs reads them, setup.sh's too
#
# Plain POSIX sh, ASCII only. Everything is in main, called on the last line: sh runs a piped script
# as it arrives, so a download cut short must run nothing at all. A Mac's sh must be able to read it too, to
# say that it's a Mac: it takes an apostrophe inside "${x:+...}" for a quote.
set -eu

failed=0
ok() { printf '[ok  ] %s\n' "$*"; }
note() { printf '[note] %s\n' "$1"; [ $# -lt 2 ] || printf '       %s\n' "$2"; }
bad() { printf '[FAIL] %s\n' "$1"; [ $# -lt 2 ] || printf '       %s\n' "$2"; failed=1; }
die() { printf 'forkrail: %s\n' "$*" >&2; exit 1; }
mark() { [ -z "${FORKRAIL_MARKS:-}" ] || printf '::%s\n' "$*"; }

# Whether version $1 is $2 or newer.
since() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -n 1)" = "$2" ]; }

# Who listens on port $1, but for forkrail itself: a program's name, or nothing.
holds() {
  ss -Hltnp "sport = :$1" 2>/dev/null | sed -n 's/.*users:((\"\([^\"]*\)\".*/\1/p' | grep -v '^forkrail-router$' | sort -u | head -n 1
}

# What kind of machine this is: whether it can hold forkrail, and whether visitors can count on it.
machine() {
  inside="$(systemd-detect-virt --container 2>/dev/null || true)"
  ! grep -qi microsoft /proc/version 2>/dev/null || inside=wsl
  case "$inside" in
    "" | none) ;;
    wsl) bad "Machine: Linux inside Windows (WSL)" "It stops when Windows does, and visitors can't reach it. Use a server, or a virtual machine that stays on."; return ;;
    *) bad "Machine: a container ($inside)" "Forkrail puts each app in a locked box of its own, which a container can't hold. Use a whole server: a VPS of the KVM kind, or a virtual machine."; return ;;
  esac
  if [ "$(systemd-detect-virt --vm 2>/dev/null || true)" != none ]; then
    ok "Machine: a virtual server"
    return
  fi
  laptop=
  case "$(cat /sys/class/dmi/id/chassis_type 2>/dev/null)" in 8 | 9 | 10 | 11 | 14 | 30 | 31 | 32) laptop=1 ;; esac
  for battery in /sys/class/power_supply/BAT*; do [ ! -e "$battery" ] || laptop=1; done
  from="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1)"
  if [ -n "$laptop" ]; then
    note "Machine: a laptop" "Forkrail runs on it, but your apps are online only while it's open and connected, and visitors from the internet don't get past a home's router by themselves. Good for trying it out; for real visitors, use a server."
  elif printf '%s\n' "$from" | grep -Eq '^(10|127)\.|^169\.254\.|^172\.(1[6-9]|2[0-9]|3[01])\.|^192\.168\.|^100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.'; then
    note "Machine: a computer on a home's or an office's network ($from)" "Your apps are online while it's on. People on the same network reach them as they are; visitors from the internet only once your router passes the ports below on to this computer."
  else
    ok "Machine: a server"
  fi
}

checks() {
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) arch=x86_64; ok "Processor: Intel or AMD, 64 bits" ;;
    Linux-aarch64 | Linux-arm64) arch=aarch64; ok "Processor: ARM, 64 bits" ;;
    *) arch=; bad "Processor: forkrail has no build for $(uname -s) $(uname -m)" ;;
  esac

  name="$(. /etc/os-release 2>/dev/null; echo "${PRETTY_NAME:-this system}")"
  id="$(. /etc/os-release 2>/dev/null; echo "${ID:-}")"
  number="$(. /etc/os-release 2>/dev/null; echo "${VERSION_ID:-0}")"
  systemd="$(systemctl --version 2>/dev/null | sed -n '1s/^systemd \([0-9]*\).*/\1/p')"
  if { [ "$id" = ubuntu ] && since "$number" 24.04; } || { [ "$id" = debian ] && since "$number" 12; }; then
    ok "System: $name"
  elif [ "${systemd:-0}" -ge 252 ]; then
    note "System: $name" "It's tested on Ubuntu 24.04 and Debian 12, and newer ones. Others with systemd 252 or newer may work."
  else
    bad "System: $name" "Use Ubuntu 24.04 or newer, or Debian 12 or newer."
  fi
  [ -d /run/systemd/system ] || bad "Services: this system wasn't started by systemd" "A container can't hold forkrail: use a server or a virtual machine."
  machine
  [ "$(stat -fc %T /sys/fs/cgroup 2>/dev/null)" = cgroup2fs ] || bad "Limits: the kernel's control groups are version 1" "Start the server with systemd.unified_cgroup_hierarchy=1, or use a newer system."

  # What the kernel keeps for itself is missing here: a 1 GB server has about 960 MB.
  mb=$(($(sed -n 's/^MemTotal: *\([0-9]*\) kB/\1/p' /proc/meminfo) / 1024))
  if [ "$mb" -ge 1700 ]; then
    ok "Memory: $mb MB"
  elif [ "$mb" -ge 900 ]; then
    note "Memory: $mb MB" "Enough for a few small apps. Building a large one here may need 2 GB."
  else
    bad "Memory: $mb MB" "It needs 1 GB."
  fi

  here=
  [ ! -f /etc/forkrail/server.env ] || here=1

  free=$(($(df -Pk /var/lib | awk 'NR == 2 {print $4}') / 1024))
  if [ -n "$here" ]; then
    # The download, its files, what apps run on, and the release to go back to: under 2 GB.
    if [ "$free" -ge 2048 ]; then ok "Disk: $((free / 1024)) GB free"; else bad "Disk: $free MB free" "It needs 2 GB free in /var/lib for a new release."; fi
  elif [ "$free" -ge 10240 ]; then
    ok "Disk: $((free / 1024)) GB free"
  elif [ "$free" -ge 5120 ]; then
    note "Disk: $((free / 1024)) GB free" "Enough to start with. Builds and old versions like 10 GB."
  else
    bad "Disk: $((free / 1024)) GB free" "It needs 5 GB free in /var/lib."
  fi

  taken=
  for port in 80 443 4747 4748; do
    by="$(holds "$port")"
    [ -z "$by" ] || taken="${taken:+$taken, }$port ($by)"
  done
  if [ -n "$taken" ]; then
    bad "Ports: in use: $taken" "Forkrail answers visitors on 80 and 443 itself, and its dashboard is on 4747, its file storage on 4748. Stop what has them, or use another server."
  elif [ -n "$here" ]; then
    ok "Ports: 80, 443, 4747 and 4748 are forkrail's or free"
  else
    ok "Ports: 80, 443, 4747 and 4748 are free"
  fi

  if command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q '^Status: active' && ! ufw status | grep -q '^4747.*ALLOW'; then
    note "Firewall: ufw is on, and visitors don't get past it yet" "Let them in: ufw allow 80,443,4747,4748/tcp (without a domain also 5001:5999,20000:29999/tcp)"
  fi

  for user in forkrail forkrail-control; do
    case "$(getent passwd "$user" | cut -d: -f6)" in
      "" | /var/lib/forkrail*) ;;
      *) bad "Users: there's a user named $user already" "Forkrail's own parts run under that name. Rename that user, or use another server." ;;
    esac
  done

  if [ -n "$here" ]; then
    runs="$(/usr/local/bin/forkrail --version 2>/dev/null | cut -d' ' -f2 || true)"
    mark here "${runs:-?}" "$(sed -n 's/^FORKRAIL_BASE_DOMAIN=//p' /etc/forkrail/server.env | head -n 1)"
    # By its number: a release without one here is the newest.
    if [ -n "$runs" ] && [ -n "${FORKRAIL_VERSION:-}" ] && ! since "$FORKRAIL_VERSION" "$runs"; then
      bad "Forkrail: $runs is on this server, newer than the $FORKRAIL_VERSION you'd put there" "Update the forkrail command on your computer first."
    else
      ok "Forkrail: on this server already, so it's brought up to this release; apps and settings stay"
    fi
  fi
}

# Connects the server to Forkrail Cloud, with the code from there. The installed forkrail does it.
cloud() {
  mark step cloud
  /usr/local/bin/forkrail server connect "$FORKRAIL_CLOUD" || die "forkrail is on this server, but it isn't connected to Forkrail Cloud. Try again with: sudo forkrail server connect CODE"
}

fetch() {
  url="${FORKRAIL_RELEASE_URL:-https://github.com/${FORKRAIL_REPO:-forkrail/forkrail}/releases/${FORKRAIL_VERSION:+download/v}${FORKRAIL_VERSION:-latest/download}/forkrail-server-linux-$arch.tar.gz}"
  mark step download
  echo "Downloading forkrail (about 260 MB)..."
  curl -fsSL --retry 3 "$url" -o "$tmp/release.tar.gz" || die "couldn't download ${url%%\?*}"
  want="${FORKRAIL_SHA256:-}"
  [ -n "$want" ] || want="$(curl -fsSL --retry 3 "$url.sha256" | cut -d' ' -f1)"
  [ "$(sha256sum "$tmp/release.tar.gz" | cut -d' ' -f1)" = "$want" ] || die "the download doesn't match its SHA-256; nothing was installed"
}

main() {
  # Before anything that asks for a password there.
  case "$(uname -s)" in
    Linux) ;;
    Darwin) die "this is a Mac, and forkrail needs Linux. \`forkrail install\`, run here, sets up a server of yours over SSH, or your AWS account" ;;
    *) die "this is $(uname -s), and forkrail needs Linux: run this on your server" ;;
  esac
  [ "$(id -u)" = 0 ] || die "run it as root: put sudo before sh"
  if [ -n "${FORKRAIL_CLOUD:-}" ] && [ -z "${FORKRAIL_CHECK:-}${FORKRAIL_SERVER_RELEASE:-}${FORKRAIL_RELEASE_URL:-}${FORKRAIL_VERSION:-}" ] && /usr/local/bin/forkrail server connect --help >/dev/null 2>&1; then
    echo "Forkrail is on this server already."
    cloud
    exit 0
  fi
  checks
  [ "$failed" = 0 ] || die "nothing was changed: fix what's marked FAIL, and run it again"
  [ -z "${FORKRAIL_CHECK:-}" ] || exit 0

  # On the disk: /tmp may be memory.
  tmp="$(mktemp -d /var/tmp/forkrail-install.XXXXXX)"
  trap 'rm -rf "$tmp"' EXIT
  if [ -n "${FORKRAIL_SERVER_RELEASE:-}" ]; then
    release="$FORKRAIL_SERVER_RELEASE"
    [ -z "${FORKRAIL_SHA256:-}" ] || [ "$(sha256sum "$release" | cut -d' ' -f1)" = "$FORKRAIL_SHA256" ] || die "$release isn't the file it should be; nothing was installed"
  else
    command -v curl >/dev/null || die "needs curl: apt-get install curl"
    fetch
    release="$tmp/release.tar.gz"
  fi
  mark step files
  mkdir "$tmp/files"
  tar -xzf "$release" -C "$tmp/files" --no-same-owner --warning=no-unknown-keyword
  bash "$tmp/files/setup.sh" "$tmp/files"
  [ -z "${FORKRAIL_CLOUD:-}" ] || cloud
}

main "$@"
