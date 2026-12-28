#!/usr/bin/env bash
# Build a push to this repository for the Forkrail server at $1, on this machine of GitHub's. The
# repository's workflow runs it (`forkrail project NAME --build-on github` shows that); the server
# sends it. The builds' logs are in the server's dashboard: nothing of them is said here, where a
# public repository's would be everyone's to read.
set -euo pipefail
umask 022
server="${1%/}"
work="${RUNNER_TEMP:-/tmp}/forkrail"
files="$work/files"
mkdir -p "$files"
die() { echo "::error::$*"; exit 1; }
root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }
[ -n "${ACTIONS_ID_TOKEN_REQUEST_URL:-}" ] || die "This job can't say who it is: its workflow needs 'permissions: id-token: write'."

# GitHub's own statement of which repository, branch and commit this is, for this server alone.
statement() {
  curl -fsS --retry 5 --max-time 30 -G -H "Authorization: Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN" \
    --data-urlencode "audience=$server" "$ACTIONS_ID_TOKEN_REQUEST_URL" | sed -n 's/.*"value" *: *"\([^"]*\)".*/\1/p'
}
next() {
  curl -sS --connect-timeout 10 --max-time 60 -o "$work/build" -w '%{http_code}' -X POST \
    -H "Authorization: Bearer $(statement)" "$server/_forkrail/build/next?arch=$(uname -m)" || true
}
said() { sed -n "s/^$1 //p" "$work/build"; }
# What the build runs on, which must be this server's own version.
right() { [ "$(sha256sum "$files/forkrail-server" 2>/dev/null | cut -d' ' -f1)" = "$(said program)" ]; }
fetch() {
  ! right || return 0
  if curl -fsSL --retry 3 --connect-timeout 10 "$(said release)" 2>/dev/null |
    tar -xz -C "$files" ./forkrail-server ./forkrail-builder ./forkrail-runtime ./tools.json ./base.tgz 2>/dev/null && right; then
    tar -xzf "$files/base.tgz" -C "$files" base/os base/build
    rm "$files/base.tgz"
    return 0
  fi
  echo "This server's version isn't published: taking it from the server."
  for _ in 1 2 3; do
    rm -rf "$files" && mkdir -p "$files"
    curl -fsS --connect-timeout 10 -H "x-forkrail-build: $(said key)" "$server/_forkrail/build/$(said slot)/pack" |
      tar -x -C "$files" && right && return 0
    sleep 3
  done
  die "What this server builds with couldn't be fetched."
}

# The server hears of the push from GitHub too, and may still be fetching it.
until=$((SECONDS + 90))
made=0 bad=0
while :; do
  code="$(next)"
  case "$code" in
    200)
      echo "Building $(said deployment). Its log is in the dashboard: $server"
      fetch
      if root "$files/forkrail-server" on-github "$server" "$work/build" "$files"; then echo "Built."; else bad=1; fi
      made=$((made + 1))
      ;;
    204 | 000 | 5??)
      # Once it has built something there's no other to wait for.
      [ "$code" != 204 ] || [ "$made" = 0 ] || break
      [ "$SECONDS" -lt "$until" ] || break
      sleep 3
      ;;
    *) die "$(head -c 500 "$work/build")" ;;
  esac
done
case "$code:$made" in
  204:0) echo "The server has nothing to build for this push." ;;
  204:*) ;;
  *) die "The server at $server doesn't answer." ;;
esac
exit "$bad"
