#!/usr/bin/env bash
# CloudFront in front of the routers (crates/router/src/front.rs): one distribution, uncached, with
# one origin, origin.<base> (latency records to each router), so every app shares the warm
# connections from each edge. An app moves to it when its own DNS name points at the distribution,
# and back when it points at the routers again; nothing here changes an app's DNS.
#
#   deploy/aws/cloudfront.sh plan                what is there and what the others would make (reads only)
#   deploy/aws/cloudfront.sh secret              the origin secret in SSM, made once and never printed
#   deploy/aws/cloudfront.sh origin              origin.<base>: a Route 53 zone (delegate it from the base
#                                                domain's DNS by hand: it prints the name servers), a health
#                                                check per router and a latency record to each
#   deploy/aws/cloudfront.sh function            the viewer-request function (viewer's host, address and JA4
#                                                into x-forkrail-*), made or updated, then published
#   deploy/aws/cloudfront.sh distribution        the distribution, with ALIASES (test names first) on CERT_ARN
#   deploy/aws/cloudfront.sh tags                have the distribution keep each stored copy's tags (the
#                                                routers name every answer's project and deployment) and take
#                                                that header off before an answer reaches a viewer, so a
#                                                pause, a resume or a delete drops a project's copies with one
#                                                call (crates/cli/src/edge.rs); prints what comes next
#   deploy/aws/cloudfront.sh cache [on|off [PATH]]
#                                                have CloudFront keep what the routers say it may (a deployment's
#                                                files, and the answers whose own headers ask for it: the router's
#                                                edge_cache.rs), or stop. Without PATH, for every request (the
#                                                default behavior); with one (/_edge-test/*), only under it, to
#                                                try it first. Alone: what is set now. Turn it on only once every
#                                                router has FORKRAIL_EDGE_CACHE set, and tags is done
#   deploy/aws/cloudfront.sh alias add|remove NAME
#                                                one more (or one less) name on the distribution
#   deploy/aws/cloudfront.sh router-env          the line each router needs to read the secret (prints it)
#   deploy/aws/cloudfront.sh check URL [N]       N requests (default 5) to URL through CloudFront and straight
#                                                to each router, whatever its DNS says: status, timings,
#                                                CloudFront's POP, and whether the bodies match
#   deploy/aws/cloudfront.sh lock-plan           what closing 443 to all but CloudFront would change (prints it)
#
# Settings (environment): EXPECT_ACCOUNT (required: the account to work in, checked first),
# AWS_PROFILE (default forkrail), BASE (default forkrail.com), STATE_REGION (default us-east-1, where
# the secret is), ROUTERS (region=elastic-ip pairs, e.g. us-east-1=203.0.113.1,us-west-1=203.0.113.2),
# CERT_ARN (an ACM certificate in us-east-1 covering every alias), ALIASES (comma-separated),
# ORIGIN_TIMEOUT (default 60 s; up to 120), YES=1 (don't ask before a change).
#
# Every change is shown and asked for first. The routers ignore all of it until their environment
# names the secret (router-env), and an app is untouched until its DNS points at the distribution.
set -euo pipefail

export AWS_PROFILE="${AWS_PROFILE:-forkrail}"
export AWS_PAGER=""
BASE="${BASE:-forkrail.com}"
ORIGIN="origin.$BASE"
STATE_REGION="${STATE_REGION:-us-east-1}"
SECRET_PARAM=/forkrail/router/cloudfront-secret
SECRET_HEADER=x-forkrail-origin-secret
FUNCTION=forkrail-routers-viewer
# The header a router names an answer's project and deployment in (forkrail_common::EDGE_TAG_HEADER).
TAG_HEADER=x-forkrail-edge-tag
# The response headers policy that takes it off answers on their way to a viewer.
TAG_POLICY=forkrail-routers-tags
# The cache policy that keeps what the routers say (cache): for as long as an answer's s-maxage,
# nothing without one, and never an answer marked private.
CACHE_POLICY=forkrail-routers-cache
# What a stored copy is kept apart by, besides the path and the whole query string: the viewer's
# host (the function's x-forkrail-host: every app shares the origin's name), and the headers and
# cookies the routers know copies are kept apart by (forkrail_common::EDGE_KEY_HEADERS and
# EDGE_KEY_COOKIES: a test holds these two lists to those). Ten headers is the most a policy takes.
CACHE_KEY_HEADERS="x-forkrail-host accept authorization origin rsc next-router-state-tree next-router-prefetch next-router-segment-prefetch next-url x-deployment-id"
CACHE_KEY_COOKIES="__vdpl __prerender_bypass __next_preview_data"
# The statuses CloudFront keeps for 10 seconds whatever the answer says, unless told 0 for each.
ERROR_CODES="400 403 404 405 414 416 500 501 502 503 504"
COMMENT=forkrail-routers
ORIGIN_TIMEOUT="${ORIGIN_TIMEOUT:-60}"
YES="${YES:-0}"
# The tag every forkrail resource carries (and the cost allocation tag).
TAG_KEY=project
TAG_VALUE=forkrail
# AWS's managed policies: CachingDisabled, and AllViewerExceptHostHeader (every viewer header but
# Host, so the edge's connections are the origin name's, shared by all apps).
CACHING_DISABLED=4135ea2d-6df8-44a3-9df3-4b5a84be39ad
ALL_VIEWER_EXCEPT_HOST=b689b0a8-53d0-40ab-baf2-68738e2966ac
HEALTH_PATH=/_forkrail/health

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
  local account
  account="$(aws sts get-caller-identity --query Account --output text)"
  [ "$account" = "$EXPECT_ACCOUNT" ] || die "profile $AWS_PROFILE is account $account, not $EXPECT_ACCOUNT: nothing done"
  log "account $account (profile $AWS_PROFILE)"
}

# region=ip pairs from ROUTERS, one per line.
routers() {
  [ -n "${ROUTERS:-}" ] || die "set ROUTERS, e.g. us-east-1=203.0.113.1,us-west-1=203.0.113.2"
  local pair region ip
  for pair in ${ROUTERS//,/ }; do
    region="${pair%%=*}" ip="${pair#*=}"
    [[ "$region" =~ ^[a-z]{2}-[a-z]+-[0-9]$ && "$ip" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "bad ROUTERS entry: $pair"
    echo "$region $ip"
  done
}

secret_exists() {
  aws ssm --region "$STATE_REGION" get-parameter --name "$SECRET_PARAM" --query Parameter.Name --output text >/dev/null 2>&1
}

# The distribution's id, or nothing.
distribution_id() {
  aws cloudfront list-distributions --query "DistributionList.Items[?Comment=='$COMMENT'].Id | [0]" --output text | sed 's/^None$//'
}

zone_id() {
  aws route53 list-hosted-zones-by-name --dns-name "$ORIGIN." --max-items 1 \
    --query "HostedZones[?Name=='$ORIGIN.'].Id | [0]" --output text | sed 's/^None$//; s|/hostedzone/||'
}

function_arn() {
  aws cloudfront describe-function --name "$FUNCTION" --stage LIVE --query FunctionSummary.FunctionMetadata.FunctionARN --output text 2>/dev/null || true
}

cmd_plan() {
  check_account
  if secret_exists; then echo "secret      $SECRET_PARAM in $STATE_REGION: there"; else echo "secret      $SECRET_PARAM in $STATE_REGION: missing (secret makes it)"; fi
  local zone fn id
  zone="$(zone_id)"
  echo "origin      $ORIGIN zone: ${zone:-missing (origin makes it)}"
  if [ -n "$zone" ]; then
    aws route53 list-resource-record-sets --hosted-zone-id "$zone" \
      --query "ResourceRecordSets[?Type=='A'].[Name, Region, ResourceRecords[0].Value, HealthCheckId]" --output text | sed 's/^/            /'
  fi
  fn="$(function_arn)"
  echo "function    $FUNCTION: ${fn:-missing or not published (function makes it)}"
  id="$(distribution_id)"
  if [ -n "$id" ]; then
    aws cloudfront get-distribution --id "$id" --query \
      "Distribution.{id: Id, domain: DomainName, status: Status, aliases: DistributionConfig.Aliases.Items, tags: DistributionConfig.CacheTagConfig.HeaderName, origin: DistributionConfig.Origins.Items[0].DomainName, timeout: DistributionConfig.Origins.Items[0].CustomOriginConfig.OriginReadTimeout, keepalive: DistributionConfig.Origins.Items[0].CustomOriginConfig.OriginKeepaliveTimeout, http: DistributionConfig.Origins.Items[0].CustomOriginConfig.OriginHttpVersion}" \
      --output json | sed 's/^/            /'
  else
    echo "distribution $COMMENT: missing (distribution makes it)"
  fi
  # Whether AllViewerExceptHostHeader passes the viewer's address and JA4 on (the function sends
  # them anyway; the router reads either).
  aws cloudfront get-origin-request-policy --id "$ALL_VIEWER_EXCEPT_HOST" \
    --query "OriginRequestPolicy.OriginRequestPolicyConfig.HeadersConfig" --output json | sed 's/^/policy      /'
}

cmd_secret() {
  check_account
  if secret_exists; then
    log "$SECRET_PARAM is there already; left as it is (a new one needs the distribution's header changed at the same moment)"
    return
  fi
  confirm "make $SECRET_PARAM (SecureString under alias/forkrail-install, 48 random hex characters) in $STATE_REGION?"
  openssl rand -hex 24 | tr -d '\n' | aws ssm --region "$STATE_REGION" put-parameter --name "$SECRET_PARAM" --type SecureString \
    --key-id alias/forkrail-install --value file:///dev/stdin --tags "Key=$TAG_KEY,Value=$TAG_VALUE" >/dev/null
  log "made $SECRET_PARAM"
}

# A Route 53 HTTPS health check of a router by its address, asking for $ORIGIN (SNI and Host);
# prints its id. No latency graphs: each optional feature adds $1 a month to a check's $0.50, and
# HTTPS is the one this needs.
health_check() {
  local ip="$1" id
  id="$(aws route53 list-health-checks --query "HealthChecks[?HealthCheckConfig.IPAddress=='$ip' \
    && HealthCheckConfig.FullyQualifiedDomainName=='$ORIGIN' && HealthCheckConfig.ResourcePath=='$HEALTH_PATH'].Id | [0]" --output text)"
  if [ "$id" = None ]; then
    id="$(aws route53 create-health-check --caller-reference "forkrail-origin-$ip-$(date +%s)" --health-check-config "$(jq -nc \
      --arg ip "$ip" --arg host "$ORIGIN" --arg path "$HEALTH_PATH" '{Type: "HTTPS", IPAddress: $ip, FullyQualifiedDomainName: $host, Port: 443,
        ResourcePath: $path, RequestInterval: 30, FailureThreshold: 3, MeasureLatency: false, EnableSNI: true}')" \
      --query HealthCheck.Id --output text)"
    aws route53 change-tags-for-resource --resource-type healthcheck --resource-id "$id" \
      --add-tags "Key=$TAG_KEY,Value=$TAG_VALUE" "Key=Name,Value=forkrail-origin-$ip"
    log "health check $id: https://$ip$HEALTH_PATH as $ORIGIN"
  fi
  echo "$id"
}

cmd_origin() {
  check_account
  routers >/dev/null
  local plan zone changes region ip
  plan="$(routers)"
  echo "$ORIGIN: latency records, each with a health check of its router:"
  sed 's/^/  /' <<<"$plan"
  confirm "make or update them?"
  zone="$(zone_id)"
  if [ -z "$zone" ]; then
    zone="$(aws route53 create-hosted-zone --name "$ORIGIN" --caller-reference "forkrail-origin-$(date +%s)" \
      --hosted-zone-config "$(jq -nc '{Comment: "CloudFront origin: the routers (deploy/aws/cloudfront.sh)"}')" \
      --query HostedZone.Id --output text | sed 's|/hostedzone/||')"
    aws route53 change-tags-for-resource --resource-type hostedzone --resource-id "$zone" --add-tags "Key=$TAG_KEY,Value=$TAG_VALUE"
    log "made the zone $zone"
  fi
  changes="[]"
  while read -r region ip; do
    local hc
    hc="$(health_check "$ip")"
    changes="$(jq -c --arg name "$ORIGIN" --arg region "$region" --arg ip "$ip" --arg hc "$hc" \
      '. + [{Action: "UPSERT", ResourceRecordSet: {Name: $name, Type: "A", SetIdentifier: $region, Region: $region, TTL: 60,
        HealthCheckId: $hc, ResourceRecords: [{Value: $ip}]}}]' <<<"$changes")"
  done <<<"$plan"
  aws route53 change-resource-record-sets --hosted-zone-id "$zone" \
    --change-batch "$(jq -nc --argjson c "$changes" '{Comment: "routers behind CloudFront", Changes: $c}')" >/dev/null
  log "records upserted. Delegate $ORIGIN from $BASE's DNS with these NS records (until then CloudFront can't reach it):"
  aws route53 get-hosted-zone --id "$zone" --query DelegationSet.NameServers --output text | tr '\t' '\n' | sed "s/^/  $ORIGIN NS /"
}

# The function: the viewer's Host, address and JA4 into headers the router reads (front.rs), and
# whether it sent a User-Agent, set on every request whatever the viewer sent, so none can be made up.
function_code() {
  cat <<'JS'
function handler(event) {
  var request = event.request;
  var headers = request.headers;
  if (headers.host) {
    headers['x-forkrail-host'] = { value: headers.host.value };
  } else {
    delete headers['x-forkrail-host'];
  }
  headers['x-forkrail-viewer'] = { value: event.viewer.ip };
  var ja4 = headers['cloudfront-viewer-ja4-fingerprint'];
  if (ja4) {
    headers['x-forkrail-ja4'] = { value: ja4.value };
  } else {
    delete headers['x-forkrail-ja4'];
  }
  // CloudFront sends its own User-Agent for a viewer that sent none; the router takes it off.
  if (headers['user-agent']) {
    delete headers['x-forkrail-no-ua'];
  } else {
    headers['x-forkrail-no-ua'] = { value: '1' };
  }
  delete headers['x-forkrail-origin-secret'];
  return request;
}
JS
}

cmd_function() {
  check_account
  local dir="$WORK" etag
  function_code >"$dir/viewer.js"
  cat "$dir/viewer.js"
  etag="$(aws cloudfront describe-function --name "$FUNCTION" --query ETag --output text 2>/dev/null || true)"
  if [ -z "$etag" ]; then
    confirm "make and publish $FUNCTION?"
    etag="$(aws cloudfront create-function --name "$FUNCTION" --function-code "fileb://$dir/viewer.js" \
      --function-config "Comment=forkrail routers: viewer host address and JA4,Runtime=cloudfront-js-2.0" --query ETag --output text)"
  else
    confirm "update $FUNCTION to this and publish it (live at once on every behavior using it)?"
    etag="$(aws cloudfront update-function --name "$FUNCTION" --if-match "$etag" --function-code "fileb://$dir/viewer.js" \
      --function-config "Comment=forkrail routers: viewer host address and JA4,Runtime=cloudfront-js-2.0" --query ETag --output text)"
  fi
  # Tried first: a request for an app, as CloudFront hands it over.
  jq -n '{version: "1.0", context: {eventType: "viewer-request"}, viewer: {ip: "203.0.113.9"},
    request: {method: "GET", uri: "/", querystring: {}, cookies: {},
      headers: {host: {value: "app.example.com"}, "x-forkrail-viewer": {value: "1.2.3.4"}, "x-forkrail-origin-secret": {value: "guess"}}}}' >"$dir/event.json"
  aws cloudfront test-function --name "$FUNCTION" --if-match "$etag" --stage DEVELOPMENT --event-object "fileb://$dir/event.json" \
    --query TestResult.FunctionOutput --output text | jq -e '.request.headers["x-forkrail-host"].value == "app.example.com"
      and .request.headers["x-forkrail-viewer"].value == "203.0.113.9" and (.request.headers["x-forkrail-origin-secret"] == null)
      and .request.headers["x-forkrail-no-ua"].value == "1"' >/dev/null \
    || die "the function's test didn't give what the router reads: not published"
  aws cloudfront publish-function --name "$FUNCTION" --if-match "$etag" >/dev/null
  log "published $FUNCTION: $(function_arn)"
}

cmd_distribution() {
  check_account
  [ -n "${CERT_ARN:-}" ] || die "set CERT_ARN (ACM, us-east-1) covering every alias"
  [ -n "${ALIASES:-}" ] || die "set ALIASES (comma-separated), test names first"
  [ -z "$(distribution_id)" ] || die "the distribution is there already (plan shows it; alias adds names)"
  secret_exists || die "no $SECRET_PARAM yet (secret makes it)"
  local fn dir="$WORK" secret
  fn="$(function_arn)"
  [ -n "$fn" ] || die "the function isn't published yet (function does it)"
  # The secret goes from SSM into a file only this user reads, never onto a command line or screen.
  secret="$(aws ssm --region "$STATE_REGION" get-parameter --name "$SECRET_PARAM" --with-decryption --query Parameter.Value --output text)"
  jq -n --arg ref "forkrail-routers-$(date +%s)" --arg comment "$COMMENT" --arg origin "$ORIGIN" --arg cert "$CERT_ARN" \
    --arg aliases "$ALIASES" --arg fn "$fn" --arg header "$SECRET_HEADER" --arg secret "$secret" --argjson timeout "$ORIGIN_TIMEOUT" \
    --arg cache "$CACHING_DISABLED" --arg request "$ALL_VIEWER_EXCEPT_HOST" --arg tk "$TAG_KEY" --arg tv "$TAG_VALUE" '
    ($aliases | split(",") | map(select(. != ""))) as $names |
    {DistributionConfig: {
      CallerReference: $ref, Comment: $comment, Enabled: true,
      Aliases: {Quantity: ($names | length), Items: $names},
      ViewerCertificate: {ACMCertificateArn: $cert, SSLSupportMethod: "sni-only", MinimumProtocolVersion: "TLSv1.2_2021"},
      HttpVersion: "http2and3", IsIPV6Enabled: true, PriceClass: "PriceClass_All",
      Origins: {Quantity: 1, Items: [{
        Id: "routers", DomainName: $origin, OriginPath: "",
        CustomHeaders: {Quantity: 1, Items: [{HeaderName: $header, HeaderValue: $secret}]},
        CustomOriginConfig: {HTTPPort: 80, HTTPSPort: 443, OriginProtocolPolicy: "https-only",
          OriginSslProtocols: {Quantity: 1, Items: ["TLSv1.2"]}, OriginReadTimeout: $timeout,
          OriginKeepaliveTimeout: 300, OriginHttpVersion: "http2", IpAddressType: "ipv4"},
        ConnectionAttempts: 1, ConnectionTimeout: 5, OriginShield: {Enabled: false}}]},
      DefaultCacheBehavior: {
        TargetOriginId: "routers", ViewerProtocolPolicy: "redirect-to-https", Compress: false,
        AllowedMethods: {Quantity: 7, Items: ["GET", "HEAD", "OPTIONS", "PUT", "POST", "PATCH", "DELETE"],
          CachedMethods: {Quantity: 2, Items: ["GET", "HEAD"]}},
        CachePolicyId: $cache, OriginRequestPolicyId: $request,
        FunctionAssociations: {Quantity: 1, Items: [{FunctionARN: $fn, EventType: "viewer-request"}]}}},
     Tags: {Items: [{Key: $tk, Value: $tv}, {Key: "Name", Value: $comment}]}}' >"$dir/config.json"
  unset secret
  jq --arg header "$SECRET_HEADER" '(.DistributionConfig.Origins.Items[0].CustomHeaders.Items[] | select(.HeaderName == $header) | .HeaderValue) = "(from SSM)"' "$dir/config.json"
  confirm "make this distribution? (it serves nothing until a name's DNS points at it)"
  aws cloudfront create-distribution-with-tags --distribution-config-with-tags "file://$dir/config.json" \
    --query "Distribution.[Id, DomainName, Status]" --output text
  log "made. It's deployed when plan says Deployed (a few minutes); then check one alias with: $0 check https://<alias>/"
}

# Whether this AWS CLI knows a distribution's cache tag setting (CloudFront's since April 2026).
# One that doesn't reads a distribution's config without it and writes it back without it: an
# update made with it would switch tags off, and say nothing. Asked of the CLI alone, with no
# call to AWS: the outline of what update-distribution takes. (The outline of an answer is no
# use here: the CLI checks its own sample input first, and CloudFront's fails that check.)
knows_tags() {
  aws cloudfront update-distribution --generate-cli-skeleton input 2>/dev/null | grep -q CacheTagConfig
}

cmd_alias() {
  check_account
  local op="${1:-}" name="${2:-}" id etag dir="$WORK"
  [[ "$op" =~ ^(add|remove)$ && -n "$name" ]] || usage
  knows_tags || [ "${OLD_CLI:-}" = ok ] || die "this AWS CLI is from before cache tags: changing the distribution with it would switch its tag header off (tags). Update it, or set OLD_CLI=ok where tags were never switched on"
  id="$(distribution_id)"
  [ -n "$id" ] || die "no distribution yet"
  aws cloudfront get-distribution-config --id "$id" --output json >"$dir/current.json"
  etag="$(jq -r .ETag "$dir/current.json")"
  jq --arg op "$op" --arg name "$name" '.DistributionConfig | .Aliases.Items = ((.Aliases.Items // []) as $a |
      if $op == "add" then ($a + [$name] | unique) else ($a - [$name]) end) | .Aliases.Quantity = (.Aliases.Items | length)' \
    "$dir/current.json" >"$dir/config.json"
  echo "aliases now: $(jq -c .Aliases.Items "$dir/config.json")"
  confirm "$op $name on $id?"
  aws cloudfront update-distribution --id "$id" --if-match "$etag" --distribution-config "file://$dir/config.json" \
    --query "Distribution.Status" --output text
}

# The response headers policy that takes the tag header off: its id, or nothing.
tag_policy_id() {
  aws cloudfront list-response-headers-policies --type custom \
    --query "ResponseHeadersPolicyList.Items[?ResponseHeadersPolicy.ResponseHeadersPolicyConfig.Name=='$TAG_POLICY'].ResponseHeadersPolicy.Id | [0]" --output text | sed 's/^None$//'
}

# The header CloudFront reads a stored copy's tags from, told to the distribution once, and taken
# off every answer before it reaches a viewer (CloudFront reads it first): the tags name the
# project and the deployment, which are nobody's business outside. Until then CloudFront ignores
# the header. From then on each copy it stores carries its project's tag and its deployment's, and
# once the install knows the distribution (`forkrail --aws spend edge`), a pause, a resume or a
# delete drops the project's copies by tag. It changes what is stored for nobody: that is the
# cache behaviors' business. Do this before the routers that send the header are released.
cmd_tags() {
  check_account
  knows_tags || die "this AWS CLI is from before cache tags (CloudFront's since April 2026): update it"
  local id etag dir="$WORK" policy other
  id="$(distribution_id)"
  [ -n "$id" ] || die "no distribution yet"
  aws cloudfront get-distribution-config --id "$id" --output json >"$dir/current.json"
  etag="$(jq -r .ETag "$dir/current.json")"
  policy="$(tag_policy_id)"
  # A behavior with a response headers policy of its own keeps it: one behavior takes one policy,
  # and that one must take the header off itself.
  other="$(jq -r --arg policy "${policy:-none}" '[.DistributionConfig | (.DefaultCacheBehavior, (.CacheBehaviors.Items // [])[]) | .ResponseHeadersPolicyId // "" | select(. != "" and . != $policy)] | unique | join(" ")' "$dir/current.json")"
  [ -z "$other" ] || die "a behavior of $id has another response headers policy ($other): add 'remove $TAG_HEADER' to it by hand, or take it off, and run this again"
  if [ -z "$policy" ]; then
    confirm "make the response headers policy $TAG_POLICY (it takes $TAG_HEADER off answers to viewers, and nothing else)?"
    policy="$(aws cloudfront create-response-headers-policy --response-headers-policy-config "$(jq -nc --arg name "$TAG_POLICY" --arg header "$TAG_HEADER" \
      '{Name: $name, Comment: "forkrail routers: the tag header stays between the routers and CloudFront", RemoveHeadersConfig: {Quantity: 1, Items: [{Header: $header}]}}')" \
      --query ResponseHeadersPolicy.Id --output text)"
  fi
  jq --arg header "$TAG_HEADER" --arg policy "$policy" '.DistributionConfig | .CacheTagConfig = {HeaderName: $header}
      | .DefaultCacheBehavior.ResponseHeadersPolicyId = $policy
      | if (.CacheBehaviors.Items // []) | length > 0 then .CacheBehaviors.Items |= map(.ResponseHeadersPolicyId = $policy) else . end' \
    "$dir/current.json" >"$dir/config.json"
  if [ "$(jq -S .DistributionConfig "$dir/current.json")" = "$(jq -S . "$dir/config.json")" ]; then
    log "$id keeps tags from $TAG_HEADER and takes it off for viewers already"
  else
    echo "tag header: $(jq -r '.DistributionConfig.CacheTagConfig.HeaderName // "none"' "$dir/current.json") -> $TAG_HEADER; response headers policy on every behavior: $policy ($TAG_POLICY)"
    confirm "have $id keep each stored copy's tags from $TAG_HEADER, and take that header off answers to viewers?"
    aws cloudfront update-distribution --id "$id" --if-match "$etag" --distribution-config "file://$dir/config.json" \
      --query "Distribution.Status" --output text
    aws cloudfront get-distribution-config --id "$id" --output json >"$dir/after.json"
    [ "$(jq -r '.DistributionConfig.CacheTagConfig.HeaderName // ""' "$dir/after.json")" = "$TAG_HEADER" ] \
      || die "the distribution doesn't show $TAG_HEADER as its tag header"
    [ "$(jq -r '.DistributionConfig.DefaultCacheBehavior.ResponseHeadersPolicyId // ""' "$dir/after.json")" = "$policy" ] \
      || die "the distribution's default behavior doesn't show the policy $policy"
  fi
  log "next, in this order:"
  cat >&2 <<NEXT
  1. the control function may drop copies there:  deploy/aws/stack.sh apply control EdgeDistribution=$id   (with its CodeKey)
  2. the install drops them on a pause:           forkrail --aws spend edge $id
  To take it away again: forkrail --aws spend edge none (then nothing of CloudFront's is called).
NEXT
}

# The cache policy that keeps what the routers say: its id, or nothing.
cache_policy_id() {
  aws cloudfront list-cache-policies --type custom \
    --query "CachePolicyList.Items[?CachePolicy.CachePolicyConfig.Name=='$CACHE_POLICY'].CachePolicy.Id | [0]" --output text | sed 's/^None$//'
}

# That policy. No time of its own (DefaultTTL 0, MinTTL 0): a copy is kept for the s-maxage a
# router put on the answer, and one marked private isn't stored at all. Gzip and Brotli are part
# of the key (CloudFront reduces Accept-Encoding to those two, and the routers compress for what
# they are sent).
cache_policy_config() {
  jq -nc --arg name "$CACHE_POLICY" --arg headers "$CACHE_KEY_HEADERS" --arg cookies "$CACHE_KEY_COOKIES" '
    ($headers | split(" ")) as $h | ($cookies | split(" ")) as $c |
    {Name: $name, Comment: "forkrail routers: kept as long as a router says (s-maxage), never what it marks private",
     MinTTL: 0, DefaultTTL: 0, MaxTTL: 31536000,
     ParametersInCacheKeyAndForwardedToOrigin: {
       EnableAcceptEncodingGzip: true, EnableAcceptEncodingBrotli: true,
       HeadersConfig: {HeaderBehavior: "whitelist", Headers: {Quantity: ($h | length), Items: $h}},
       CookiesConfig: {CookieBehavior: "whitelist", Cookies: {Quantity: ($c | length), Items: $c}},
       QueryStringsConfig: {QueryStringBehavior: "all"}}}'
}

# What the distribution's behaviors keep now, and for how long an error at the least.
cache_state() {
  jq -r --arg policy "${2:-none}" --arg off "$CACHING_DISABLED" '
    def says: if . == $policy then "keeps what the routers say" elif . == $off then "keeps nothing" else "another cache policy (\(.))" end;
    (.DistributionConfig // .) |
    "every request (the default behavior): \(.DefaultCacheBehavior.CachePolicyId | says)",
    ((.CacheBehaviors.Items // [])[] | "under \(.PathPattern): \(.CachePolicyId | says)"),
    "an error is kept at least: \([(.CustomErrorResponses.Items // [])[] | "\(.ErrorCode)=\(.ErrorCachingMinTTL)s"] | join(" ") | if . == "" then "10 s, any of them (CloudFront\u0027s own default)" else . end)"' "$1"
}

# Have CloudFront keep what the routers say it may, or stop: one cache policy on the default
# behavior (or on a behavior for PATH alone, to try it), in place of AWS's CachingDisabled. The
# routers decide what is kept and for how long (crates/router/src/edge_cache.rs): with
# FORKRAIL_EDGE_CACHE set, every answer through CloudFront either carries the s-maxage it may be
# kept for or is marked private. A router without it marks every answer private, so CloudFront
# keeps nothing it answers (routers built before that left the apps' own headers for CloudFront to
# read, which stores far more than a router would let it: a browser's max-age, an answer that sets
# a cookie). Every router first, then this; and to go back, this off first.
# Errors: CloudFront keeps a 404 or a 5xx for 10 seconds whatever it says, unless the
# distribution says 0 for each status, which `on` does (a 404 or 410 an app wants kept still is,
# by its s-maxage). `off` for the last behavior that kept anything takes those entries away again.
cmd_cache() {
  check_account
  local op="${1:-}" path="${2:-}" id etag dir="$WORK" policy
  # A `case`, not a pattern with an empty branch: macOS's bash 3.2 can't compile that one.
  case "$op" in "" | on | off) ;; *) usage ;; esac
  [[ -z "$path" || "$path" == /* ]] || die "PATH is a path pattern, such as /_edge-test/*"
  id="$(distribution_id)"
  [ -n "$id" ] || die "no distribution yet"
  aws cloudfront get-distribution-config --id "$id" --output json >"$dir/current.json"
  etag="$(jq -r .ETag "$dir/current.json")"
  policy="$(cache_policy_id)"
  if [ -z "$op" ]; then
    cache_state "$dir/current.json" "$policy"
    return
  fi
  knows_tags || [ "${OLD_CLI:-}" = ok ] || die "this AWS CLI is from before cache tags: changing the distribution with it would switch its tag header off (tags). Update it"
  if [ "$op" = on ]; then
    [ "$(jq -r '.DistributionConfig.CacheTagConfig.HeaderName // ""' "$dir/current.json")" = "$TAG_HEADER" ] \
      || die "$id doesn't keep its copies' tags yet (tags does that): a stored copy couldn't be dropped on a pause or a deploy"
    cache_policy_config >"$dir/policy.json"
    if [ -z "$policy" ]; then
      jq . "$dir/policy.json"
      confirm "make this cache policy?"
      policy="$(aws cloudfront create-cache-policy --cache-policy-config "file://$dir/policy.json" --query CachePolicy.Id --output text)"
    else
      # As this script has it now: what copies are kept apart by may have grown since it was made.
      aws cloudfront get-cache-policy-config --id "$policy" --output json >"$dir/policy-current.json"
      if [ "$(jq -S .CachePolicyConfig "$dir/policy-current.json")" != "$(jq -S . "$dir/policy.json")" ]; then
        diff <(jq -S .CachePolicyConfig "$dir/policy-current.json") <(jq -S . "$dir/policy.json") || true
        confirm "bring the cache policy $CACHE_POLICY ($policy) up to this?"
        aws cloudfront update-cache-policy --id "$policy" --if-match "$(jq -r .ETag "$dir/policy-current.json")" \
          --cache-policy-config "file://$dir/policy.json" --query CachePolicy.Id --output text
      fi
    fi
  fi
  jq --arg op "$op" --arg path "$path" --arg policy "${policy:-}" --arg off "$CACHING_DISABLED" --arg codes "$ERROR_CODES" '
    .DistributionConfig
    | (if $op == "on" then $policy else $off end) as $to
    | if $path == "" then .DefaultCacheBehavior.CachePolicyId = $to
      else ((.CacheBehaviors.Items // []) | map(select(.PathPattern != $path))) as $others
        | (if $op == "on" then $others + [.DefaultCacheBehavior + {PathPattern: $path, CachePolicyId: $policy}] else $others end) as $items
        | .CacheBehaviors = (if ($items | length) == 0 then {Quantity: 0} else {Quantity: ($items | length), Items: $items} end)
      end
    | if $op == "on" then
        ((.CustomErrorResponses.Items // []) | map({key: (.ErrorCode | tostring), value: .}) | from_entries) as $had
        | ($codes | split(" ") | map(. as $code | ($had[$code] // {ErrorCode: ($code | tonumber), ResponsePagePath: "", ResponseCode: ""}) + {ErrorCachingMinTTL: 0})) as $ours
        | (($had | to_entries | map(select(.key as $k | ($codes | split(" ") | index($k)) | not) | .value)) + $ours) as $all
        | .CustomErrorResponses = {Quantity: ($all | length), Items: $all}
      else
        # Off for the last behavior that kept anything: the error entries `on` made go too (one
        # with a page of its own was there before, and stays).
        ([.DefaultCacheBehavior.CachePolicyId] + [(.CacheBehaviors.Items // [])[].CachePolicyId] | index($policy)) as $still
        | if $policy == "" or $still != null then .
          else ((.CustomErrorResponses.Items // []) | map(select(((.ErrorCode | tostring) as $k | ($codes | split(" ") | index($k)) != null) and (.ResponsePagePath // "") == "" and .ErrorCachingMinTTL == 0 | not))) as $left
            | .CustomErrorResponses = (if ($left | length) == 0 then {Quantity: 0} else {Quantity: ($left | length), Items: $left} end)
          end
      end' "$dir/current.json" >"$dir/config.json"
  if [ "$(jq -S .DistributionConfig "$dir/current.json")" = "$(jq -S . "$dir/config.json")" ]; then
    log "$id is that way already:"
    cache_state "$dir/config.json" "$policy" >&2
    return
  fi
  echo "now:"
  cache_state "$dir/current.json" "$policy" | sed 's/^/  /'
  echo "then:"
  cache_state "$dir/config.json" "$policy" | sed 's/^/  /'
  if [ "$op" = on ]; then
    echo "Every router must have FORKRAIL_EDGE_CACHE set already (all, or the projects' names):"
    local region listed=""
    while read -r region _; do
      [ -n "$region" ] || continue
      listed=1
      echo "  AWS_REGION=$region deploy/aws/test-env.sh router-env FORKRAIL_EDGE_CACHE=<all|project,project>"
    done <<<"$(routers 2>/dev/null || true)"
    [ -n "$listed" ] || echo "  AWS_REGION=<each router's region> deploy/aws/test-env.sh router-env FORKRAIL_EDGE_CACHE=<all|project,project>"
    echo "One without it has nothing kept (an older router build leaves CloudFront to store by the apps' own headers)."
    confirm "every router has it, and CloudFront may keep what they say${path:+ under $path}?"
  else
    confirm "have CloudFront keep nothing${path:+ under $path} again?"
  fi
  aws cloudfront update-distribution --id "$id" --if-match "$etag" --distribution-config "file://$dir/config.json" \
    --query "Distribution.Status" --output text
  if [ "$op" = on ]; then
    log "on once plan says Deployed (a few minutes). What it stores is dropped on a pause, a deploy and a rollback only if the install knows the distribution: forkrail --aws spend edge $id, and the control function's EdgeDistribution=$id"
  else
    log "off once plan says Deployed. What it stored is no longer looked at; to drop it as well: aws cloudfront create-invalidation --distribution-id $id --paths '/*'"
  fi
}

cmd_router_env() {
  routers >/dev/null
  echo "On each router (it restarts without a gap; requests without the secret are served as now):"
  while read -r region _; do
    echo "  AWS_REGION=$region deploy/aws/test-env.sh router-env FORKRAIL_CLOUDFRONT_SECRET_PARAM=$SECRET_PARAM"
  done <<<"$(routers)"
  echo "Its role must allow reading $SECRET_PARAM (deploy/aws/test-env.sh roles, or deploy/install/install-roles.yaml)."
}

# curl's timings for URL, sent to ADDRESS (CloudFront's name or a router's IP) whatever DNS says.
probe() {
  local url="$1" to="$2" out="$3" host port
  host="$(sed -E 's|^https://([^/:]+).*|\1|' <<<"$url")"
  port=443
  curl -sS -o "$out" -D "$out.headers" --connect-to "$host:$port:$to:$port" \
    -w '%{http_code} connect=%{time_connect} tls=%{time_appconnect} first_byte=%{time_starttransfer} total=%{time_total} http=%{http_version}' "$url" || true
  printf ' pop=%s cache=%s\n' "$(grep -i '^x-amz-cf-pop:' "$out.headers" | cut -d' ' -f2 | tr -d '\r')" "$(grep -i '^x-cache:' "$out.headers" | cut -d' ' -f2- | tr -d '\r')"
}

cmd_check() {
  routers >/dev/null
  local url="${1:-}" n="${2:-5}" id domain dir="$WORK" i
  [[ "$url" =~ ^https:// && "$n" =~ ^[0-9]+$ ]] || usage
  check_account
  id="$(distribution_id)"
  [ -n "$id" ] || die "no distribution yet"
  domain="$(aws cloudfront get-distribution --id "$id" --query Distribution.DomainName --output text)"
  for i in $(seq 1 "$n"); do
    printf 'cloudfront %s: ' "$i"; probe "$url" "$domain" "$dir/cf.$i"
  done
  while read -r region ip; do
    for i in $(seq 1 "$n"); do
      printf '%s %s: ' "$region" "$i"; probe "$url" "$ip" "$dir/$region.$i"
    done
    if cmp -s "$dir/cf.1" "$dir/$region.1"; then echo "  body: same through CloudFront and $region"; else echo "  body: DIFFERS from $region (could be the app's own: a time or id in it)"; fi
  done <<<"$(routers)"
}

cmd_lock_plan() {
  check_account
  routers >/dev/null
  echo "Once every app is on CloudFront, the routers' security groups would take 443 only from CloudFront's"
  echo "origin-facing prefix list (and keep 80 open for Let's Encrypt's first request), per region:"
  while read -r region _; do
    printf '  %s: prefix list %s\n' "$region" "$(aws ec2 describe-managed-prefix-lists --region "$region" \
      --filters Name=prefix-list-name,Values=com.amazonaws.global.cloudfront.origin-facing --query 'PrefixLists[0].PrefixListId' --output text)"
  done <<<"$(routers)"
  echo "Not done here: it cuts every client that still reaches a router directly."
}

case "${1:-}" in
  plan) cmd_plan ;;
  secret) cmd_secret ;;
  origin) cmd_origin ;;
  function) cmd_function ;;
  distribution) cmd_distribution ;;
  tags) cmd_tags ;;
  cache) shift; cmd_cache "$@" ;;
  alias) shift; cmd_alias "$@" ;;
  router-env) cmd_router_env ;;
  check) shift; cmd_check "$@" ;;
  lock-plan) cmd_lock_plan ;;
  *) usage ;;
esac
