#!/usr/bin/env bash
# Make an Ubuntu 24.04 (or newer) or Debian 12 (or newer) server run Forkrail: the users, the
# shared base, the slices that reserve the router's share, swap, keys, and the services. Run again
# with newer files, it brings the server up to them and keeps everything else.
#
#   FORKRAIL_BASE_DOMAIN=apps.example.com setup.sh FILES
#
# FILES holds forkrail-helper, forkrail-router, forkrail-runtime, forkrail-builder, forkrail-server
# and forkrail, built for the server's processor; base.tgz, which base.py makes; tools.json,
# which tools.py does; image.zip, image.sh's; and web.tgz, the dashboard, web.sh's. In a release that
# this server kept (`releases/` below) `base` names the unpacked one instead.
#
# Without a domain, apps are at ports of the server's address, over HTTPS. What's given here is kept,
# so a later run needs none of it; `FORKRAIL_BASE_DOMAIN=none` goes back to no domain.
#   FORKRAIL_BASE_DOMAIN   the domain apps get names under
#   FORKRAIL_ADDRESS       the server's address on the internet, where it isn't the one found
#   FORKRAIL_ACME_STAGING  1: Let's Encrypt's test certificates, which no browser trusts
#   FORKRAIL_TOOLS_FROM    a folder or address that has the tools builds fetch, in place of GitHub's
set -euo pipefail
FILES="${1:?setup.sh FILES}"
LIB=/usr/local/lib/forkrail
DATA=/var/lib/forkrail
ETC=/etc/forkrail
say() { echo "==> $*"; }
# For a program that shows this to somebody (install.sh's FORKRAIL_MARKS).
mark() { [ -z "${FORKRAIL_MARKS:-}" ] || echo "::$*"; }
die() { echo "forkrail: $*" >&2; exit 1; }
trap 'echo "forkrail: setup stopped at its line $LINENO" >&2' ERR

# --- what the server must have ---------------------------------------------------------------
[ "$(id -u)" = 0 ] || die "run as root"
[ -d /run/systemd/system ] || die "needs a server that runs systemd"
[ "$(stat -fc %T /sys/fs/cgroup)" = cgroup2fs ] || die "needs control groups version 2 (Ubuntu 24.04 or Debian 12, or newer)"
# One at a time: a lost connection leaves the first one running.
exec 9> /run/forkrail-setup.lock
flock -n 9 || die "it's being set up right now (a lost connection doesn't stop it): wait a minute, and run this again"
version="$(systemctl --version | awk 'NR == 1 {print $2}' | cut -d. -f1 | tr -cd 0-9)"
[ "${version:-0}" -ge 252 ] || die "needs systemd 252 or newer, and this server has ${version:-none}"
missing=()
for need in curl:curl nft:nftables ip:iproute2 mkfs.ext4:e2fsprogs openssl:openssl; do
  command -v "${need%%:*}" >/dev/null || missing+=("${need##*:}")
done
if [ ${#missing[@]} -gt 0 ]; then
  command -v apt-get >/dev/null || die "needs ${missing[*]}"
  say "installing ${missing[*]}"
  apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -qq -y --no-install-recommends "${missing[@]}" >/dev/null
fi

# Its rules for the apps' network, before anything here changes or stops.
"$FILES/forkrail-helper" check || die "this release's network rules don't work here (why is above)"

# --- the way back --------------------------------------------------------------------------------
# A server keeps the files of the release it runs, and of the one before. A new one that can't be set
# up here, or doesn't start, is undone by setting up the one that ran.
RELEASES="$DATA/releases"
# A release is known by its files, whatever its number says.
PARTS=("$FILES"/{forkrail,forkrail-{helper,router,runtime,builder,server},image.zip,tools.json,web.tgz} "$(dirname "$0")"/{setup,settings,uninstall,geoip}.sh)
release="$(cat "${PARTS[@]}" | sha256sum | cut -c1-16)"
ran="$(basename "$(readlink "$RELEASES/current" 2>/dev/null || true)")"
wrong="couldn't be set up here"
undo() {
  local ended=$?
  [ "$ended" != 0 ] && [ -n "$ran" ] && [ "$ran" != "$release" ] && [ -f "$RELEASES/$ran/setup.sh" ] || return 0
  trap - ERR
  say "This release $wrong (why is above), so the one from before comes back"
  exec 9>&-
  bash "$RELEASES/$ran/setup.sh" "$RELEASES/$ran" || die "the release from before doesn't start either"
  echo "forkrail: this release $wrong, and the one from before runs again" >&2
}

# --- users and folders -----------------------------------------------------------------------
# The router, which faces the internet, is `forkrail`; the store and control are
# `forkrail-control`, whose files the router can't read. Its second group lets it reach the helper.
for user in forkrail forkrail-control; do
  case "$(getent passwd "$user" | cut -d: -f6)" in "" | "$DATA"*) ;; *) die "this server has a user named $user already" ;; esac
done
id forkrail >/dev/null 2>&1 || useradd --system --home-dir "$DATA" --shell /usr/sbin/nologin forkrail
id forkrail-control >/dev/null 2>&1 || useradd --system --home-dir "$DATA/store" --shell /usr/sbin/nologin --groups forkrail forkrail-control
install -d -m 755 "$LIB" "$DATA" "$ETC"
install -d -m 700 -o forkrail-control -g forkrail-control "$DATA/store" "$DATA/deployments" "$DATA/logs"
# What the first build that needs it has fetched: boxes' users read it.
install -d -m 755 -o forkrail-control -g forkrail-control "$DATA/tools"
install -d -m 700 -o forkrail -g forkrail "$DATA"/{pages,keepwarm,bots,edge-config,spill,geoip}
# From here on the server isn't as it was.
trap undo EXIT
# Each into place whole: a program that runs keeps the file it started from.
for file in "$FILES"/forkrail-{helper,router,runtime,builder,server}; do
  install -m 755 "$file" "$LIB/.new" && mv -f "$LIB/.new" "$LIB/$(basename "$file")"
done
for file in image.zip tools.json; do
  install -m 644 "$FILES/$file" "$LIB/.new" && mv -f "$LIB/.new" "$LIB/$file"
done
install -m 755 "$(dirname "$0")"/{uninstall,geoip,settings}.sh "$LIB/"
for file in LICENSE NOTICE THIRD-PARTY-NOTICES.txt; do [ ! -f "$FILES/$file" ] || install -m 644 "$FILES/$file" "$LIB/"; done
install -m 755 "$FILES/forkrail" /usr/local/bin/.forkrail-new && mv -f /usr/local/bin/.forkrail-new /usr/local/bin/forkrail

# --- the shared base ---------------------------------------------------------------------------
# A new one gets a folder of its own, and `base` points to it: boxes that run keep the old one.
if [ -f "$FILES/base.tgz" ]; then wanted="$(sha256sum "$FILES/base.tgz" | cut -c1-16)"; else wanted="$(cat "$FILES/base")"; fi
if [ "$(readlink "$DATA/base" 2>/dev/null)" != "bases/$wanted" ]; then
  if [ -f "$FILES/base.tgz" ]; then
    say "unpacking what apps and builds run on"
    rm -rf "$DATA/bases/.new" && mkdir -p "$DATA/bases/.new"
    tar -xzf "$FILES/base.tgz" -C "$DATA/bases/.new" --strip-components=1 --no-same-owner
    # It's every box's, so nothing in it may run as another user.
    find "$DATA/bases/.new" -perm /6000 -type f -exec chmod ug-s {} +
    rm -rf "$DATA/bases/$wanted" && mv "$DATA/bases/.new" "$DATA/bases/$wanted"
  fi
  [ -d "$DATA/bases/$wanted" ] || die "what apps ran on in this release is gone from the server"
  # What a server has from before the bases had folders of their own.
  [ -L "$DATA/base" ] || rm -rf "$DATA/base"
  ln -sfn "bases/$wanted" "$DATA/base"
fi

# --- swap: where sleeping apps' memory goes ----------------------------------------------------
# Twice the server's memory, 2 to 8 GB, when it has none and the disk has room; half of that, or a
# quarter, where it has less. The more there is, the more apps can sleep before the oldest end.
if [ -z "$(swapon --show)" ]; then
  mb=$(($(awk '/MemTotal/ {print $2}' /proc/meminfo) / 512))
  mb=$((mb < 2048 ? 2048 : mb > 8192 ? 8192 : mb))
  room=$(($(stat -fc '%a * %S' / | sed 's/$/ \/ 1048576/')))
  # At most a fifth of what's free, but 1 GB where there's room for no more.
  while [ "$mb" -gt 1024 ] && [ "$room" -lt $((mb * 5)) ]; do mb=$((mb / 2)); done
  if [ "$room" -gt $((mb + 4096)) ]; then
    say "adding $mb MB of swap"
    rm -f /swapfile
    (umask 077 && fallocate -l "${mb}M" /swapfile) && mkswap -q /swapfile && swapon /swapfile
    # For uninstall.sh, which leaves a swap file that was there before.
    touch "$ETC/made-swap"
    grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
  else
    echo "    no room on the disk for swap: sleeping apps stay in memory" >&2
  fi
fi

# --- settings and keys -------------------------------------------------------------------------
. "$(dirname "$0")/settings.sh"

# --- services ------------------------------------------------------------------------------------
unit() { cat > "/etc/systemd/system/$1"; }
# All of Forkrail and its apps leave the system its own memory, 224 MB or 6 % of a large server's: the
# server can be signed in to whatever they do. In percent, since a server's memory may change.
total="$(awk '/^MemTotal/ {print int($2 / 1024)}' /proc/meminfo)"
kept=$((22400 / total)); [ "$kept" -ge 6 ] || kept=6
unit forkrail.slice <<U
[Unit]
Description=Forkrail
[Slice]
MemoryAccounting=yes
CPUAccounting=yes
IOAccounting=yes
MemoryMin=128M
MemoryMax=$((100 - kept))%
U
# The router and control: 128 MB nothing else may take, and ten times an app's say on a busy
# processor. (`forkrail.slice` holds the promise too: a child's is only good within its parent's.)
unit forkrail-core.slice <<'U'
[Unit]
Description=Forkrail's own parts
[Slice]
MemoryMin=128M
CPUWeight=1000
IOWeight=1000
U
unit forkrail-apps.slice <<'U'
[Unit]
Description=Apps
[Slice]
CPUWeight=100
IOWeight=100
U
unit forkrail-data.slice <<'U'
[Unit]
Description=The server's own Postgres
[Slice]
CPUWeight=300
IOWeight=300
U
unit forkrail-builds.slice <<'U'
[Unit]
Description=Builds
[Slice]
CPUWeight=idle
IOWeight=1
U
unit forkrail-helper.service <<U
[Unit]
Description=Forkrail helper (makes the locked boxes)
After=network-online.target nss-lookup.target
Wants=network-online.target
StartLimitIntervalSec=0
[Service]
# Ready once the boxes' network and the helper's socket are there, which the others need.
Type=notify
ExecStart=$LIB/forkrail-helper
Slice=forkrail-core.slice
Restart=always
RestartSec=1
OOMScoreAdjust=-900
MemoryMin=16M
[Install]
WantedBy=multi-user.target
U
# What the router and control have in common: ordinary users that may write their own folders.
locked() {
  cat <<U
Slice=forkrail-core.slice
Restart=always
RestartSec=1
OOMScoreAdjust=-900
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
ProtectProc=invisible
ProtectClock=yes
ProtectHostname=yes
ProtectControlGroups=yes
ProtectKernelLogs=yes
ProtectKernelModules=yes
ProtectKernelTunables=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
LimitNOFILE=65536
LimitCORE=0
U
}
# (`server-more.env`, like the router's `router-more.env`, is the server's owner's to add to.)
unit forkrail-server.service <<U
[Unit]
Description=Forkrail store, deploys and builds
After=forkrail-helper.service
Wants=forkrail-helper.service
StartLimitIntervalSec=0
# Its apps have moved to another server, which has their data now (\`forkrail server move\`).
ConditionPathExists=!$ETC/moved-to.env
[Service]
Type=notify
User=forkrail-control
ExecStart=$LIB/forkrail-server
# A pool of memory for each of its threads would keep what one deploy needed, ten times over.
Environment=MALLOC_ARENA_MAX=2
# systemd holds its listening sockets while it restarts: the router waits for a file, none is refused.
Environment=FORKRAIL_KEEP_SOCKETS=1
FileDescriptorStoreMax=16
EnvironmentFile=$ETC/server.env
EnvironmentFile=-$ETC/server-more.env
$(locked)
UMask=0077
MemoryMin=32M
CapabilityBoundingSet=
ReadWritePaths=$DATA/store $DATA/deployments $DATA/tools $DATA/logs
[Install]
WantedBy=multi-user.target
U
# The router has no rights but the low ports. `router-more.env` is the server's owner's, to add to
# its settings.
unit forkrail-router.service <<U
[Unit]
Description=Forkrail router
# After SSH, which may have been moved to a port that an app has: it's first to take it.
After=forkrail-helper.service forkrail-server.service ssh.service sshd.service ssh.socket
Wants=forkrail-helper.service forkrail-server.service
# Tried again for as long as it takes.
StartLimitIntervalSec=0
[Service]
Type=notify
User=forkrail
ExecStart=$LIB/forkrail-router
Environment=FORKRAIL_BOXES=/run/forkrail/helper.sock
# systemd holds the listening sockets while the router restarts: visitors wait, none is refused.
Environment=FORKRAIL_KEEP_SOCKETS=1
FileDescriptorStoreMax=4096
Environment=FORKRAIL_TUNNEL_LISTEN=198.18.0.1:7443 FORKRAIL_TUNNEL_ADDR=198.18.0.1:7443
# Awake costs a server nothing but memory: a box is frozen after 10 s, not after Lambda's 30 ms,
# and has no 15 minutes to end within.
Environment=MALLOC_ARENA_MAX=2 FORKRAIL_DEFAULT_POOL=0 FORKRAIL_IDLE_MS=10000 FORKRAIL_MAX_AGE_SECS=2592000 NO_COLOR=1
EnvironmentFile=$ETC/router.env
EnvironmentFile=-$ETC/router-more.env
# Of \`forkrail server move\`: where this server's apps have gone, or where they came from.
EnvironmentFile=-$ETC/moved-to.env
EnvironmentFile=-$ETC/moved-from.env
$(locked)
MemoryMin=64M
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
ReadWritePaths=$DATA/pages $DATA/keepwarm $DATA/bots $DATA/edge-config $DATA/spill
[Install]
WantedBy=multi-user.target
U
# Visitors' countries, networks and cities, from files that are fetched once a month.
unit forkrail-geoip.service <<U
[Unit]
Description=Forkrail: where visitors come from (DB-IP's databases)
After=network-online.target
Wants=network-online.target
[Service]
Type=oneshot
User=forkrail
ExecStart=$LIB/geoip.sh
$(locked | grep -v '^Restart\|^OOMScoreAdjust\|^Slice')
Slice=forkrail-builds.slice
OOMScoreAdjust=1000
Nice=10
CapabilityBoundingSet=
ReadWritePaths=$DATA/geoip
U
unit forkrail-geoip.timer <<'U'
[Unit]
Description=Forkrail: look daily for new databases of where visitors come from
[Timer]
OnCalendar=*-*-* 04:00:00
RandomizedDelaySec=1h
Persistent=true
[Install]
WantedBy=timers.target
U
mark step services
# (Said each time, so whoever follows an upgrade sees that the download is behind it.)
say "starting the services"
systemctl daemon-reload
up() {
  systemctl -q is-active "forkrail-$1.service" || return 1
  # The store answers whoever asks without a key with a 403.
  [ "$1" != server ] || [ "$(curl -s -o /dev/null -m 2 -w '%{http_code}' "$STORE/")" = 403 ]
}
# One after another, each once the one before it is up. The router is the last: until then the one
# that ran serves the visitors, so they notice nothing of a release that doesn't start here.
for service in helper server router; do
  systemctl enable -q "forkrail-$service.service"
  # One that doesn't start is seen below.
  timeout 60 systemctl restart "forkrail-$service.service" 2>/dev/null || true
  for left in $(seq 59 -1 0); do
    ! up "$service" || break
    # Ended five times, it won't start later either.
    if [ "$left" = 0 ] || [ "$(systemctl show -p NRestarts --value "forkrail-$service.service")" -ge 5 ]; then
      journalctl -u "forkrail-$service" -n 20 --no-pager >&2
      wrong="didn't start here"
      die "forkrail-$service didn't start: its last lines are above"
    fi
    sleep 1
  done
done
trap - EXIT
say "Forkrail runs"

# This release's files stay, and those of the one before: `forkrail upgrade --back` sets that one up
# again. The store only gets more from one release to the next, so an older one reads it too.
install -d -m 700 "$RELEASES"
if [ ! -d "$RELEASES/$release" ]; then
  rm -rf "$RELEASES/.new" && mkdir "$RELEASES/.new"
  if cp -p "${PARTS[@]}" "$RELEASES/.new/"; then
    echo "$wanted" > "$RELEASES/.new/base"
    "$FILES/forkrail" --version | awk '{print $2}' > "$RELEASES/.new/version"
    mv "$RELEASES/.new" "$RELEASES/$release"
  else
    rm -rf "$RELEASES/.new"
    echo "    There's no room to keep this release's files, so later there's no way back to it."
  fi
fi
if [ "$ran" != "$release" ] && [ -d "$RELEASES/$release" ]; then
  if [ -n "$ran" ]; then ln -sfn "$ran" "$RELEASES/previous"; fi
  ln -sfn "$release" "$RELEASES/current"
fi
kept="$(readlink "$RELEASES/current" "$RELEASES/previous" || true)"
for old in "$RELEASES"/*/; do
  old="$(basename "$old")"
  [ "$old" = current ] || [ "$old" = previous ] || grep -qx "$old" <<< "$kept" || rm -rf "${RELEASES:?}/$old"
done
bases="$(cat "$RELEASES"/*/base 2>/dev/null || true)"
# 60 MB, which nothing waits for.
systemctl enable -q --now forkrail-geoip.timer
systemctl start --no-block forkrail-geoip.service
# The boxes from before are gone with the services, and what they ran on goes too, once no kept
# release needs it. One that's still in use stays until the next upgrade.
for old in "$DATA"/bases/*/; do
  old="$(basename "$old")"
  [ "$old" = "$wanted" ] || grep -qx "$old" <<< "$bases" || grep -qs "/bases/$old/" /proc/[0-9]*/mountinfo || rm -rf "${DATA:?}/bases/$old"
done
if [ "${FORKRAIL_FOR_MOVE:-}" = 1 ]; then
  # `forkrail server move` brings everything else, the dashboard too.
  echo "    A firewall in front of it must let in what the old server's does."
  exit 0
fi
mark address "$address"
if [ "$domain" = forkrail.internal ]; then
  echo "    Apps are at https://$address, each on a port of its own (production from 5001, previews from 20000)."
  echo "    A firewall in front of the server must let in 80, 443, 4747, 4748, 5001-5999 and 20000-29999."
else
  echo "    The dashboard is at $domain, and apps get names under it. Its DNS needs:"
  printf '      %-34s %-3s %s\n' "$domain" A "$address" "*.$domain" A "$address" "_acme-challenge.$domain" NS "$domain"
  mark dns "$domain" A "$address"
  mark dns "*.$domain" A "$address"
  mark dns "_acme-challenge.$domain" NS "$domain"
  echo "    A firewall in front of the server must let in 80, 443, 4747, 4748, and 53 over UDP and TCP."
fi

if [ -n "$before" ] && [ "$before" != "$domain" ]; then
  echo "    Apps have moved to their new addresses. An app's own settings (VERCEL_URL and the like) say so from its next deploy on."
fi

# --- the dashboard -------------------------------------------------------------------------------
# A deployment like the apps', which this one's own `forkrail` puts online.
mark step dashboard
said="$(mktemp)"
trap 'rm -f "$said"' EXIT
if ! forkrail own-dashboard "$FILES/web.tgz" > "$said" 2>&1; then
  tail -n 20 "$said" >&2
  die "Forkrail runs, but its dashboard couldn't be put online: what it said is above. Run this again."
fi
# Opened from here once, so that it's awake; and until its certificate is a real one, for as long as
# getting one takes. A browser warns before that.
at="https://$address:4747/sign-in"
opens() { curl -sS -o /dev/null -m 10 --connect-to "::${inside:-127.0.0.1}:" "$@" "$at" 2>/dev/null; }
opens -k || true
if ! public "$address"; then
  echo "    A browser will warn about its certificate: only addresses on the internet get real ones."
elif [ "${staging:-0}" != 1 ]; then
  for _ in $(seq 30); do ! opens || break; sleep 1; done
  opens || echo "    It has no certificate yet, so a browser will warn: Let's Encrypt must be able to reach port 80 here."
fi
link="$(forkrail sign-in --first 2>/dev/null)" || die "Forkrail runs, but it couldn't make a link to its dashboard: run \`forkrail sign-in\`"
# At the bare address, which needs no DNS.
case "$link" in *"#"*) mark link "https://$address:4747/sign-in#${link#*#}" ;; *) mark link "https://$address:4747" ;; esac
[ "$domain" = forkrail.internal ] || mark home "https://$domain"
case "$link" in
  *"#"*)
    say "Open your dashboard with this link, within 15 minutes. It signs you in, and works once:"
    echo "    $link"
    [ "$domain" = forkrail.internal ] || echo "    Until $domain works, the same at https://$address:4747/sign-in#${link#*#}"
    echo "    \`forkrail sign-in\` on this server makes another."
    ;;
  *) echo "    The dashboard is at $link" ;;
esac
