#!/usr/bin/env bash
# @vercel/blob and @vercel/edge-config, unchanged, against a router's Files and Edge Config
# (crates/router/src/files.rs, edge_config.rs): the router built from this tree, its bucket a
# local S3 (moto), its image optimizer a stand-in that answers with the width asked.
#
#   tools/files-check/run.sh            # builds the router, runs sdk.test.mjs
#
# Needs: cargo, Node 22+, npm, Python 3 (moto is installed in a venv under $WORK the first time).
# Against an install instead (the stores made with `forkrail files create` and `forkrail
# edge-config create`, their tokens from `token create`, FILES_WEBHOOK_KEY the public store's
# BLOB_WEBHOOK_PUBLIC_KEY as connect sets it), run the test alone:
#
#   FILES_LIVE=1 FILES_API_URL=https://storage.<base>/_api FILES_TOKEN=... FILES_PRIVATE_TOKEN=... FILES_WEBHOOK_KEY=... \
#     EDGE_CONFIG=https://storage.<base>/ecfg_...?token=... node --test tools/files-check/sdk.test.mjs
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
WORK=${WORK:-/tmp/forkrail-files-check}
mkdir -p "$WORK"

[ -d "$here/node_modules/@vercel/blob" ] || (cd "$here" && npm install --no-audit --no-fund)
[ -x "$WORK/venv/bin/moto_server" ] || { python3 -m venv "$WORK/venv" && "$WORK/venv/bin/pip" install -q 'moto[server]'; }
(cd "$root" && cargo build -q -p forkrail-router)

S3_PORT=${S3_PORT:-5590}
ROUTER_PORT=${ROUTER_PORT:-5591}
IMAGE_PORT=${IMAGE_PORT:-5592}
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

"$WORK/venv/bin/moto_server" -H 127.0.0.1 -p "$S3_PORT" >"$WORK/moto.log" 2>&1 &
pids+=($!)
for _ in $(seq 50); do curl -s "http://127.0.0.1:$S3_PORT/" >/dev/null && break; sleep 0.2; done
curl -s -X PUT "http://127.0.0.1:$S3_PORT/files-check" >/dev/null

# The stand-in optimizer: the router's local one (FORKRAIL_IMAGE_URL) takes the event as JSON. It
# keeps what it makes at the key it's given before it answers, as the function does.
node -e '
  require("node:http").createServer((req, res) => {
    let body = "";
    req.on("data", (c) => (body += c)).on("end", async () => {
      const e = JSON.parse(body);
      const source = e.source.url ?? Buffer.from(e.source.body, "base64").byteLength;
      const made = Buffer.from(`webp ${e.width} ${source}`);
      const kept = await fetch(`${process.argv[2]}/${e.store}`, { method: "PUT", body: made });
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({ ok: kept.ok, contentType: e.format ?? "image/webp", maxAge: 60, body: made.toString("base64") }));
    });
  }).listen(Number(process.argv[1]), "127.0.0.1");
' "$IMAGE_PORT" "http://127.0.0.1:$S3_PORT/files-check" &
pids+=($!)

# The key, the stores and the Edge Config the test uses (sdk.test.mjs makes the same tokens).
KEY=$(printf 'files-check-key%.0s' 1 2 3 4 5 | sha256sum | cut -c1-64)
rm -rf "$WORK/static" "$WORK/edge-config" && mkdir -p "$WORK/static"
EDGE_ID=ecfg_filescheck0001
ITEMS='{"flag":true,"greeting":"hello"}'
DIGEST=$(printf '%s' "$ITEMS" | sha256sum | cut -c1-32)
# A local static folder holds what the bucket would, under the same keys (`static/...`).
mkdir -p "$WORK/static/static/edge-config/$EDGE_ID"
printf '%s' "$ITEMS" >"$WORK/static/static/edge-config/$EDGE_ID/$DIGEST.json"
EDGE_TOKEN=00000000-0000-0000-0000-000000000001
EDGE_HASH=$(cd "$here" && node -e 'process.stdout.write(require("node:crypto").createHash("sha256").update(process.argv[1]).digest("hex"))' "$EDGE_TOKEN")
cat >"$WORK/routes.json" <<JSON
{
  "storage_host": "storage.files.test",
  "files": {
    "sdkstore00001": {"access": "public", "tokens": ["tok00001"]},
    "sdkprivate001": {"access": "private", "tokens": ["tok00001"]}
  },
  "edge_configs": {
    "$EDGE_ID": {"digest": "$DIGEST", "bytes": ${#ITEMS}, "tokens": ["$EDGE_HASH"], "updated": 1}
  }
}
JSON

env -i PATH="$PATH" HOME="$HOME" \
  AWS_REGION=us-east-1 AWS_ACCESS_KEY_ID=check AWS_SECRET_ACCESS_KEY=check AWS_ENDPOINT_URL_S3="http://127.0.0.1:$S3_PORT" \
  FORKRAIL_ROUTES="$WORK/routes.json" FORKRAIL_LISTEN="127.0.0.1:$ROUTER_PORT" FORKRAIL_STATIC_DIR="$WORK/static" \
  FORKRAIL_FILES_BUCKET=files-check FORKRAIL_FILES_TOKEN_KEY="$KEY" FORKRAIL_IMAGE_URL="http://127.0.0.1:$IMAGE_PORT/" \
  FORKRAIL_EDGE_CONFIG_DIR="$WORK/edge-config" FORKRAIL_LOG_DIR="$WORK/logs" RUST_LOG=warn \
  "$root/target/debug/forkrail-router" >"$WORK/router.log" 2>&1 &
pids+=($!)
for _ in $(seq 100); do curl -s "http://127.0.0.1:$ROUTER_PORT/_forkrail/health" >/dev/null && break; sleep 0.2; done

FILES_ROUTER="http://127.0.0.1:$ROUTER_PORT" FILES_S3="http://127.0.0.1:$S3_PORT" FILES_BUCKET=files-check FILES_TOKEN_KEY="$KEY" EDGE_CONFIG="https://storage.files.test/$EDGE_ID?token=$EDGE_TOKEN" \
  node --test ${TEST_ONLY:+--test-name-pattern="$TEST_ONLY"} "$here/sdk.test.mjs" || status=$?
# KEEP=1: the router and S3 stay up until a line is read (to look at them).
[ -z "${KEEP:-}" ] || { echo "kept running; press enter"; read -r || true; }
exit "${status:-0}"
