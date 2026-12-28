#!/usr/bin/env bash
# Deletes the test's project.
set -euo pipefail
[[ -f .forkrail-project ]] || exit 0
$FORKRAIL_CLI rm --project "$(cat .forkrail-project)" --yes >&2 || true
