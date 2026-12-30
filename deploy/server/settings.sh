#!/usr/bin/env bash
# The server's settings and keys, as each service has them in /etc/forkrail. `setup.sh` runs it as a
# part of itself, with what it's given; and `forkrail server restore` by itself, for the domain that
# a backup's server had. What isn't given stays as it is.
set -euo pipefail
ETC=/etc/forkrail
DATA=/var/lib/forkrail
declare -F die >/dev/null || die() { echo "forkrail: $*" >&2; exit 1; }

# A key pair for each part, made here once. Only root can read them: systemd hands each service
# its own.
value() { if [ -f "$1" ]; then sed -n "s/^$2=//p" "$1" | head -1; fi; }
before="$(value "$ETC/server.env" FORKRAIL_BASE_DOMAIN)"
domain="${FORKRAIL_BASE_DOMAIN:-${before:-none}}"
# The names apps have between forkrail's own parts while there's no domain.
[ "$domain" != none ] || domain=forkrail.internal
[[ "$domain" =~ ^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$ ]] || die "not a domain: $domain"
# Where the server is on the internet: the address it sends from, or behind a NAT the one that's
# seen outside. A given one is kept; a found one is looked for again, since a server may move.
public() { [[ ! "$1" =~ ^(0|10|127)\.|^169\.254\.|^172\.(1[6-9]|2[0-9]|3[01])\.|^192\.168\.|^100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.|^198\.1[89]\. ]]; }
tools="${FORKRAIL_TOOLS_FROM:-$(value "$ETC/server.env" FORKRAIL_TOOLS_FROM)}"
given="${FORKRAIL_ADDRESS:-$(value "$ETC/server.env" FORKRAIL_ADDRESS_GIVEN)}"
inside="$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -1)"
address="${given:-$inside}"
if [ -z "$given" ] && [ -n "$inside" ] && ! public "$inside"; then
  outside="$(curl -4 -fsS -m 5 https://1.1.1.1/cdn-cgi/trace 2>/dev/null | sed -n 's/^ip=//p')" || true
  address="${outside:-$inside}"
fi
[[ "$address" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]] || die "this server's address on the internet isn't known: set FORKRAIL_ADDRESS"
staging="${FORKRAIL_ACME_STAGING:-$(value "$ETC/router.env" FORKRAIL_ACME_STAGING)}"
umask 077
if [ ! -s "$ETC/keys.env" ]; then
  for part in CONTROL ROUTER DASHBOARD; do
    echo "FORKRAIL_${part}_KEY_ID=FRK$(openssl rand -hex 8 | tr a-f A-F)"
    echo "FORKRAIL_${part}_KEY=$(openssl rand -hex 32)"
  done > "$ETC/keys.env.new"
  mv "$ETC/keys.env.new" "$ETC/keys.env"
fi
# What the router's rows in the log store are signed with; servers from before it get one too.
grep -q '^FORKRAIL_LOGS_KEY=' "$ETC/keys.env" || echo "FORKRAIL_LOGS_KEY=$(openssl rand -hex 32)" >> "$ETC/keys.env"
key() { value "$ETC/keys.env" "FORKRAIL_$1"; }
STORE=http://198.18.0.1:9003
name="$(hostname -s 2>/dev/null | tr -cd 'a-zA-Z0-9.-')"
# Named as Amazon's are, for the region in them; the store above is what's asked.
QUEUES=https://sqs.us-east-1.amazonaws.com/000000000000
part_env() {
  echo "AWS_REGION=us-east-1"
  echo "AWS_ENDPOINT_URL=$STORE"
  echo "AWS_ACCESS_KEY_ID=$(key "$1_KEY_ID")"
  echo "AWS_SECRET_ACCESS_KEY=$(key "$1_KEY")"
}
{
  cat "$ETC/keys.env"
  echo "FORKRAIL_BASE_DOMAIN=$domain"
  echo "FORKRAIL_ADDRESS=$address"
  echo "FORKRAIL_ROUTER_ID=${name:-server}"
  [ -z "$given" ] || echo "FORKRAIL_ADDRESS_GIVEN=$given"
  [ -z "$tools" ] || echo "FORKRAIL_TOOLS_FROM=$tools"
} > "$ETC/server.env.new" && mv "$ETC/server.env.new" "$ETC/server.env"
{
  part_env ROUTER
  cat <<R
FORKRAIL_DASHBOARD_KEY_ID=$(key DASHBOARD_KEY_ID)
FORKRAIL_DASHBOARD_KEY=$(key DASHBOARD_KEY)
FORKRAIL_STATE_REGION=us-east-1
FORKRAIL_HOME_REGION=us-east-1
FORKRAIL_BASE_DOMAIN=$domain
FORKRAIL_ROUTES=s3://forkrail-artifacts-000000000000/state/routes.json
FORKRAIL_EVENTS_QUEUE=$QUEUES/forkrail-events
FORKRAIL_SPEND_QUEUE=$QUEUES/forkrail-spend
FORKRAIL_SCHEDULE_QUEUE=$QUEUES/forkrail-schedules
FORKRAIL_QUEUE_URL=$QUEUES/forkrail-queue
FORKRAIL_QUEUE_BUCKET=forkrail-queue-000000000000-us-east-1
FORKRAIL_QUEUE_TABLE=forkrail-queue
FORKRAIL_QUEUE_SCHEDULER_ROLE=arn:aws:iam::000000000000:role/forkrail-queue-scheduler
FORKRAIL_WORKFLOW_TABLE=forkrail-workflows
FORKRAIL_ADDRESS=$address
FORKRAIL_PUBLIC_ADDRESSES=$address
FORKRAIL_LISTEN=198.18.0.1:9005
FORKRAIL_TLS_LISTEN=0.0.0.0:443
FORKRAIL_REDIRECT_LISTEN=0.0.0.0:80
FORKRAIL_LISTEN_IPV6=1
FORKRAIL_OWN_LISTEN=198.18.0.1:9007
FORKRAIL_TLS_CERTS=s3://forkrail-artifacts-000000000000/state/certs
FORKRAIL_ACME=1
FORKRAIL_ACME_STAGING=${staging:-0}
FORKRAIL_ROUTER_ID=${name:-server}
FORKRAIL_CLICKHOUSE_URL=http://198.18.0.1:9004
FORKRAIL_CLICKHOUSE_PASSWORD=$(key LOGS_KEY)
FORKRAIL_LOG_ROWS=1
FORKRAIL_LOG_SPILL_DIR=$DATA/spill
FORKRAIL_LOG_SPILL_MB=256
R
  # With a domain, the server answers for the one name that proves it's its own. (127.0.0.53, in
  # the way of 0.0.0.0, is the system's resolver.)
  [ "$domain" = forkrail.internal ] || [ -z "$inside" ] || echo "FORKRAIL_DNS_LISTEN=$inside:53"
} > "$ETC/router.env.new" && mv "$ETC/router.env.new" "$ETC/router.env"
# For `forkrail` on the server itself, as root.
{ part_env CONTROL; echo "FORKRAIL_AWS=1"; echo "FORKRAIL_SERVER=1"; } > "$ETC/cli.env.new" && mv "$ETC/cli.env.new" "$ETC/cli.env"
umask 022
