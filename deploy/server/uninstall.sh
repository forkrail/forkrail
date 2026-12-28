#!/usr/bin/env bash
# Take Forkrail off this server, with its apps, their versions, settings and logs: what setup.sh
# and the services made, and nothing else. `forkrail uninstall`, on the server, runs it after
# asking. Run again, it carries on with what's left.
set -uo pipefail
LIB=/usr/local/lib/forkrail
DATA=/var/lib/forkrail
ETC=/etc/forkrail
RUN=/run/forkrail
say() { echo "==> $*"; }
[ "$(id -u)" = 0 ] || { echo "forkrail: run it as root: put sudo before it" >&2; exit 1; }

say "stopping the apps and Forkrail"
systemctl disable -q --now forkrail-geoip.timer 2>/dev/null
systemctl stop forkrail-geoip.service 2>/dev/null
systemctl disable -q --now forkrail-router.service forkrail-server.service 2>/dev/null
# The boxes while the helper is there, which takes their network and disks down with them.
systemctl stop 'forkrail-box-*.service' 2>/dev/null
systemctl disable -q --now forkrail-helper.service 2>/dev/null
systemctl stop forkrail-apps.slice forkrail-builds.slice forkrail-data.slice forkrail-core.slice forkrail.slice 2>/dev/null
rm -f /etc/systemd/system/forkrail{-helper,-server,-router,-geoip}.service /etc/systemd/system/forkrail-geoip.timer /etc/systemd/system/forkrail{,-core,-apps,-data,-builds}.slice
systemctl daemon-reload
systemctl reset-failed 'forkrail*' 2>/dev/null

say "taking down the boxes' network"
for space in /run/netns/frb*; do
  [ -e "$space" ] || continue
  ip link delete "${space##*/}" 2>/dev/null
  ip netns delete "${space##*/}"
done
ip link delete forkrail0 2>/dev/null
nft delete table inet forkrail 2>/dev/null
# What another firewall was told of the boxes (the helper's network.rs).
if command -v iptables > /dev/null; then
  for rule in "INPUT -i" "FORWARD -i" "FORWARD -o"; do
    # shellcheck disable=SC2086
    while iptables -w 5 -D $rule frb+ -m comment --comment forkrail -j ACCEPT 2>/dev/null; do :; done
  done
fi

# Deepest first. A folder something is still mounted in isn't deleted: that would empty the mount.
mounted() { awk -v run="$RUN/" -v data="$DATA/" 'index($5, run) == 1 || index($5, data) == 1 {print $5}' /proc/self/mountinfo | sort -r; }
mounted | while read -r mount; do umount "$mount" || umount -l "$mount"; done
if [ -n "$(mounted)" ]; then
  echo "forkrail: still in use, so nothing was deleted: $(mounted | tr '\n' ' ')" >&2
  exit 1
fi

say "deleting its files"
if [ -e "$ETC/made-swap" ]; then
  swapoff /swapfile 2>/dev/null
  if ! swapon --show=NAME --noheadings | grep -qx /swapfile; then
    rm -f /swapfile
    sed -i '\#^/swapfile none swap sw 0 0$#d' /etc/fstab
  else
    echo "    the swap file stays: there's no memory left for what's in it" >&2
  fi
fi
rm -rf "$DATA" "$ETC" "$RUN" "$RUN-setup.lock" "$LIB" /usr/local/bin/forkrail
# Only the users setup.sh made: their home is its folder.
for user in forkrail-control forkrail; do
  case "$(getent passwd "$user" | cut -d: -f6)" in "$DATA"*) userdel "$user" ;; esac
done
# And those that the server's Postgres and projects' disks had, which only the helper makes.
getent passwd forkrail-postgres > /dev/null && userdel forkrail-postgres
getent passwd | awk -F: '$1 ~ /^forkrail-disk-[0-9]+$/ && $3 > 66000 && $3 < 70000 {print $1}' | while read -r user; do userdel "$user"; done
say "Forkrail is off this server"
