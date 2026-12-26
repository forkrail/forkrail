#!/usr/bin/env bash
# CloudFront's real-time log stream, for a distribution that answers some requests itself (its
# cache, its redirects to HTTPS, its own errors): one router reads it and counts those requests
# for each host's project (crates/router/src/edge_stream.rs). Needs the distribution of
# deploy/aws/cloudfront.sh and routers that read its secret.
#
#   deploy/aws/edge-stream.sh plan            what is there and what the others would make (reads only)
#   deploy/aws/edge-stream.sh stream          the Kinesis stream forkrail-edge: provisioned, SHARDS shards
#                                             (default 1: 1,000 requests a second), a day of lines kept
#   deploy/aws/edge-stream.sh role            the role CloudFront writes the lines with (that stream only)
#   deploy/aws/edge-stream.sh config          the real-time log configuration: the fields the router reads,
#                                             SAMPLE percent of requests (default 100), made or updated
#   deploy/aws/edge-stream.sh attach [ID]     every cache behavior of the distribution writes its lines
#   deploy/aws/edge-stream.sh detach [ID]     and stops writing them
#   deploy/aws/edge-stream.sh router-env      the lines each router needs to read the stream (prints them)
#   deploy/aws/edge-stream.sh status          who reads it and how far behind (the lease), and what the
#                                             stream took in the last hour
#
# Settings (environment): EXPECT_ACCOUNT (required: the account to work in, checked first),
# AWS_PROFILE (default forkrail), STREAM_REGION (default us-east-1), SHARDS (default 1), SAMPLE
# (default 100), BUCKET (the install's, for status; default forkrail-artifacts-<account>), ROUTERS
# (region=elastic-ip pairs, for router-env), YES=1 (don't ask before a change).
#
# What it costs (us-east-1, December 2026): $0.015 an hour a shard (about $11 a month), $0.014 a
# million lines taken by Kinesis and $0.01 a million written by CloudFront. Reading is free. The
# router counts the per-line part as it reads (meter edge_log_lines); the shard's hours are the
# guard's to count (crates/guard).
#
# Every change is shown and asked for first. Nothing reads the stream until a router's environment
# names it (router-env), and nothing is written to it until attach.
set -euo pipefail

export AWS_PROFILE="${AWS_PROFILE:-forkrail}"
export AWS_PAGER=""
STREAM=forkrail-edge
STREAM_REGION="${STREAM_REGION:-us-east-1}"
SHARDS="${SHARDS:-1}"
SAMPLE="${SAMPLE:-100}"
ROLE=forkrail-edge-logs
CONFIG=forkrail-edge
COMMENT=forkrail-routers
LEASE_KEY=state/spend/edge-stream.json
YES="${YES:-0}"
TAG_KEY=Project
TAG_VALUE=forkrail
# The fields the router reads, as crates/router/src/edge_stream.rs FIELDS_TTFB has them (with
# time-to-first-byte, for the dashboard's CDN page; routers from 0.3.0 read lines with or without
# it, so upgrade them before setting this). CloudFront writes them in its own documented order
# whatever order they are given in.
FIELDS=(timestamp time-to-first-byte sc-status sc-bytes cs-protocol cs-host cs-bytes x-edge-location x-edge-response-result-type x-edge-result-type x-edge-detailed-result-type c-country origin-fbl)

WORK="$(mktemp -d)"
chmod 700 "$WORK"
trap 'rm -rf "$WORK"' EXIT

log() { echo "==> $*" >&2; }
die() { echo "$*" >&2; exit 1; }
usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }

confirm() {
  [ "$YES" = 1 ] && return 0
  { true </dev/tty; } 2>/dev/null || die "no terminal to ask on: set YES=1"
  local answer
  read -r -p "$1 [y/N] " answer </dev/tty
  [[ "$answer" =~ ^[Yy]$ ]] || die "nothing changed"
}

# The account first: a profile's name says nothing about where it points.
check_account() {
  [ -n "${EXPECT_ACCOUNT:-}" ] || die "set EXPECT_ACCOUNT to the account to work in"
  ACCOUNT="$(aws sts get-caller-identity --query Account --output text)"
  [ "$ACCOUNT" = "$EXPECT_ACCOUNT" ] || die "profile $AWS_PROFILE is account $ACCOUNT, not $EXPECT_ACCOUNT: nothing done"
  log "account $ACCOUNT (profile $AWS_PROFILE)"
  [[ "$SHARDS" =~ ^[1-9][0-9]*$ ]] || die "SHARDS: a whole number, 1 or more"
  [[ "$SAMPLE" =~ ^[0-9]+$ && "$SAMPLE" -ge 1 && "$SAMPLE" -le 100 ]] || die "SAMPLE: a whole number from 1 to 100"
}

stream_arn() {
  aws kinesis --region "$STREAM_REGION" describe-stream-summary --stream-name "$STREAM" \
    --query StreamDescriptionSummary.StreamARN --output text 2>/dev/null || true
}

role_arn() {
  aws iam get-role --role-name "$ROLE" --query Role.Arn --output text 2>/dev/null || true
}

config_arn() {
  aws cloudfront list-realtime-log-configs --query "RealtimeLogConfigs.Items[?Name=='$CONFIG'].ARN | [0]" --output text 2>/dev/null | sed 's/^None$//'
}

# The distribution's id: the one given, or the one deploy/aws/cloudfront.sh made.
distribution_id() {
  if [ -n "${1:-}" ]; then echo "$1"; return; fi
  aws cloudfront list-distributions --query "DistributionList.Items[?Comment=='$COMMENT'].Id | [0]" --output text | sed 's/^None$//'
}

cmd_plan() {
  check_account
  local stream role config id
  stream="$(stream_arn)"
  if [ -n "$stream" ]; then
    echo "stream       $STREAM in $STREAM_REGION:"
    aws kinesis --region "$STREAM_REGION" describe-stream-summary --stream-name "$STREAM" \
      --query "StreamDescriptionSummary.{status: StreamStatus, mode: StreamModeDetails.StreamMode, shards: OpenShardCount, hours_kept: RetentionPeriodHours}" --output json | sed 's/^/             /'
  else
    echo "stream       $STREAM in $STREAM_REGION: missing (stream makes it: $SHARDS shard(s), about \$$((SHARDS * 11)) a month)"
  fi
  role="$(role_arn)"
  echo "role         $ROLE: ${role:-missing (role makes it)}"
  config="$(config_arn)"
  if [ -n "$config" ]; then
    echo "config       $CONFIG:"
    aws cloudfront get-realtime-log-config --name "$CONFIG" \
      --query "RealtimeLogConfig.{sample: SamplingRate, fields: Fields, stream: EndPoints[0].KinesisStreamConfig.StreamARN}" --output json | sed 's/^/             /'
  else
    echo "config       $CONFIG: missing (config makes it: ${#FIELDS[@]} fields, $SAMPLE% of requests)"
  fi
  id="$(distribution_id "")"
  if [ -n "$id" ]; then
    echo "distribution $id, behaviors writing lines:"
    aws cloudfront get-distribution-config --id "$id" \
      --query "DistributionConfig.{default: DefaultCacheBehavior.RealtimeLogConfigArn, others: CacheBehaviors.Items[].{path: PathPattern, config: RealtimeLogConfigArn}}" --output json | sed 's/^/             /'
  else
    echo "distribution $COMMENT: missing (deploy/aws/cloudfront.sh distribution makes it)"
  fi
}

cmd_stream() {
  check_account
  if [ -n "$(stream_arn)" ]; then
    log "$STREAM is there already; left as it is (more shards: aws kinesis update-shard-count)"
    return
  fi
  confirm "make the Kinesis stream $STREAM in $STREAM_REGION: provisioned, $SHARDS shard(s) at \$0.015 an hour each, lines kept 24 hours?"
  aws kinesis --region "$STREAM_REGION" create-stream --stream-name "$STREAM" --shard-count "$SHARDS" \
    --stream-mode-details StreamMode=PROVISIONED --tags "$TAG_KEY=$TAG_VALUE,project=forkrail"
  aws kinesis --region "$STREAM_REGION" wait stream-exists --stream-name "$STREAM"
  log "made $(stream_arn)"
}

cmd_role() {
  check_account
  local stream
  stream="$(stream_arn)"
  [ -n "$stream" ] || die "no stream yet: run stream first"
  if [ -z "$(role_arn)" ]; then
    confirm "make the role $ROLE, which CloudFront takes on to write lines to $STREAM and nothing else?"
    # Only for this account's distributions (AWS's guard against the confused deputy).
    aws iam create-role --role-name "$ROLE" --description "CloudFront writes its real-time log lines to the forkrail-edge stream." \
      --assume-role-policy-document "$(jq -n --arg account "$ACCOUNT" '{Version: "2012-10-17", Statement: [
        {Effect: "Allow", Principal: {Service: "cloudfront.amazonaws.com"}, Action: "sts:AssumeRole",
          Condition: {StringEquals: {"aws:SourceAccount": $account}}}]}')" \
      --tags "Key=$TAG_KEY,Value=$TAG_VALUE" >/dev/null
  fi
  aws iam put-role-policy --role-name "$ROLE" --policy-name "$ROLE" --policy-document "$(jq -n --arg stream "$stream" '{Version: "2012-10-17", Statement: [
    {Effect: "Allow", Action: ["kinesis:DescribeStreamSummary", "kinesis:DescribeStream", "kinesis:PutRecord", "kinesis:PutRecords"], Resource: $stream}]}')"
  log "role $(role_arn) may write to $stream"
}

cmd_config() {
  check_account
  local stream role config endpoints
  stream="$(stream_arn)"; role="$(role_arn)"
  [ -n "$stream" ] || die "no stream yet: run stream first"
  [ -n "$role" ] || die "no role yet: run role first"
  endpoints="$(jq -cn --arg stream "$stream" --arg role "$role" '[{StreamType: "Kinesis", KinesisStreamConfig: {RoleARN: $role, StreamARN: $stream}}]')"
  config="$(config_arn)"
  if [ -z "$config" ]; then
    confirm "make the real-time log configuration $CONFIG: ${#FIELDS[@]} fields, $SAMPLE% of requests, to $STREAM?"
    aws cloudfront create-realtime-log-config --name "$CONFIG" --sampling-rate "$SAMPLE" --fields "${FIELDS[@]}" --end-points "$endpoints" \
      --query RealtimeLogConfig.ARN --output text
  else
    confirm "set $CONFIG to ${#FIELDS[@]} fields and $SAMPLE% of requests (the routers must have the same rate: router-env)?"
    aws cloudfront update-realtime-log-config --name "$CONFIG" --sampling-rate "$SAMPLE" --fields "${FIELDS[@]}" --end-points "$endpoints" \
      --query RealtimeLogConfig.ARN --output text
  fi
}

# Set (or with an empty ARN, take off) the log configuration on every behavior of the distribution.
set_behaviors() {
  local id="$1" arn="$2" etag
  aws cloudfront get-distribution-config --id "$id" --output json >"$WORK/dist.json"
  etag="$(jq -r .ETag "$WORK/dist.json")"
  jq --arg arn "$arn" '.DistributionConfig
    | (if $arn == "" then del(.DefaultCacheBehavior.RealtimeLogConfigArn) else .DefaultCacheBehavior.RealtimeLogConfigArn = $arn end)
    | (if (.CacheBehaviors.Items // []) | length > 0
        then .CacheBehaviors.Items |= map(if $arn == "" then del(.RealtimeLogConfigArn) else .RealtimeLogConfigArn = $arn end)
        else . end)' "$WORK/dist.json" >"$WORK/config.json"
  aws cloudfront update-distribution --id "$id" --if-match "$etag" --distribution-config "file://$WORK/config.json" \
    --query "Distribution.{id: Id, status: Status}" --output json
}

cmd_attach() {
  check_account
  local id config
  id="$(distribution_id "${1:-}")"
  [ -n "$id" ] || die "no distribution: give its id, or run deploy/aws/cloudfront.sh distribution"
  config="$(config_arn)"
  [ -n "$config" ] || die "no log configuration yet: run config first"
  confirm "have every cache behavior of $id write its lines to $STREAM (\$0.024 a million requests from now on)?"
  set_behaviors "$id" "$config"
  log "CloudFront takes a few minutes to deploy the change; lines follow"
}

cmd_detach() {
  check_account
  local id
  id="$(distribution_id "${1:-}")"
  [ -n "$id" ] || die "no distribution: give its id"
  confirm "stop $id writing lines to $STREAM? Requests CloudFront answers itself go uncounted from then on"
  set_behaviors "$id" ""
}

cmd_router_env() {
  local stream
  stream="$(stream_arn)"
  [ -n "$stream" ] || die "no stream yet: run stream first"
  echo "On each router (it restarts without a gap; one of them takes the reading, the others stand by):"
  local pair region routers="${ROUTERS:-}"
  for pair in ${routers//,/ }; do
    region="${pair%%=*}"
    echo "  AWS_REGION=$region deploy/aws/test-env.sh router-env FORKRAIL_EDGE_STREAM=$stream FORKRAIL_EDGE_STREAM_SAMPLE=$SAMPLE"
  done
  [ -n "$routers" ] || echo "  deploy/aws/test-env.sh router-env FORKRAIL_EDGE_STREAM=$stream FORKRAIL_EDGE_STREAM_SAMPLE=$SAMPLE   (once for each region: AWS_REGION=...)"
  echo "Their role must allow reading the stream (deploy/aws/test-env.sh roles, or deploy/install/install-roles.yaml)."
}

cmd_status() {
  check_account
  local bucket="${BUCKET:-forkrail-artifacts-$ACCOUNT}" now start
  echo "lease        s3://$bucket/$LEASE_KEY:"
  if aws s3 cp "s3://$bucket/$LEASE_KEY" "$WORK/lease.json" >/dev/null 2>&1; then
    now="$(date +%s)"
    jq --argjson now "$now" '{reader: .holder, wrote_s_ago: ($now - .at), holds_for_s: (.until - $now), behind_ms, lines, edge, bad, shards}' "$WORK/lease.json" | sed 's/^/             /'
  else
    echo "             none: no router has read the stream yet"
  fi
  start="$(date -u -d '1 hour ago' +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -v-1H +%Y-%m-%dT%H:%M:%SZ)"
  echo "stream       $STREAM, the last hour:"
  for metric in IncomingRecords WriteProvisionedThroughputExceeded GetRecords.IteratorAgeMilliseconds; do
    printf '             %s: ' "$metric"
    aws cloudwatch --region "$STREAM_REGION" get-metric-statistics --namespace AWS/Kinesis --metric-name "$metric" \
      --dimensions "Name=StreamName,Value=$STREAM" --start-time "$start" --end-time "$(date -u +%Y-%m-%dT%H:%M:%SZ)" --period 3600 \
      --statistics Sum Maximum --query "Datapoints[0].[Sum, Maximum]" --output text
  done
}

case "${1:-}" in
  plan) cmd_plan ;;
  stream) cmd_stream ;;
  role) cmd_role ;;
  config) cmd_config ;;
  attach) shift; cmd_attach "$@" ;;
  detach) shift; cmd_detach "$@" ;;
  router-env) cmd_router_env ;;
  status) cmd_status ;;
  *) usage ;;
esac
