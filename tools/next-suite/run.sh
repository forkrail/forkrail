#!/usr/bin/env bash
# Next.js's own deploy tests against a running install: each test file's app is deployed as a preview
# of a project of its own, and asked and clicked through as Next.js's tests do on Vercel.
#
#   tools/next-suite/run.sh NEXTJS OUT FILE...
#
# NEXTJS is a checkout of vercel/next.js at the version to test (`git clone --depth 1 --branch
# v16.5.3`), with `pnpm install` done and packages/next built, or with the `dist` of the published
# `next` of that version in it. FILE is a test file of it, or @LIST, a file with one a line. OUT gets a
# log and a result for each; one that has passed there before isn't run again.
#
#   FORKRAIL_CLI        the forkrail command that reaches the install (`forkrail`)
#   NEXT_TEST_VERSION   the version of `next` the apps get (the checkout's)
#   JOBS                how many files at once (1)
#   FORKRAIL_NEXT_APP_ENV   env vars for every app, NAME=value a line
#
# Counts at the end, and the files with a failure. Vercel's own results are the measure: what
# test/deploy-tests-manifest.json lists as failing on Vercel isn't counted.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
next=$(cd "$1" && pwd) out=$2
shift 2
mkdir -p "$out"
out=$(cd "$out" && pwd)

files=()
for f in "$@"; do
    case $f in
    @*) while read -r line; do [[ -z $line || $line == \#* ]] || files+=("$line"); done <"${f#@}" ;;
    *) files+=("$f") ;;
    esac
done

cd "$next"
export NEXT_TEST_VERSION=${NEXT_TEST_VERSION:-$(node -p 'require("./packages/next/package.json").version')}
export NEXT_TEST_MODE=deploy NEXT_E2E_TEST_TIMEOUT=${NEXT_E2E_TEST_TIMEOUT:-240000} NEXT_TEST_JOB=1 NEXT_TELEMETRY_DISABLED=1
export IS_TURBOPACK_TEST=1 NEXT_ENABLE_ADAPTER=1 HEADLESS=true
export NEXT_EXTERNAL_TESTS_FILTERS=test/deploy-tests-manifest.json
export NEXT_TEST_DEPLOY_SCRIPT_PATH=$here/deploy.sh NEXT_TEST_DEPLOY_LOGS_SCRIPT_PATH=$here/logs.sh NEXT_TEST_CLEANUP_SCRIPT_PATH=$here/cleanup.sh
export FORKRAIL_CLI=${FORKRAIL_CLI:-forkrail}
export here out
# What was in the environment before a test added its own: the rest is the app's (deploy.sh).
export FORKRAIL_NEXT_BASE=$out/environment
env -0 | cut -z -d= -f1 | tr '\0' '\n' >"$FORKRAIL_NEXT_BASE"

one() {
    local file=$1 name
    name=$(tr '/' '_' <<<"${file#test/}")
    [[ -f $out/$name.json ]] && node -e 'process.exit(require(process.argv[1]).numFailedTests || !require(process.argv[1]).success ? 1 : 0)' "$out/$name.json" && return 0
    rm -f "$out/$name.json"
    node_modules/.bin/jest --runInBand --forceExit --json --outputFile="$out/$name.json" "$file" >"$out/$name.log" 2>&1 || true
    node "$here/counts.mjs" "$out" "$file"
}
export -f one
printf '%s\0' "${files[@]}" | xargs -0 -P "${JOBS:-1}" -I{} bash -c 'one "$1"' _ {}
node "$here/counts.mjs" "$out" "${files[@]}" --all
