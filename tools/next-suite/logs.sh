#!/usr/bin/env bash
# The build's log, with the lines the harness reads its ids from (BUILD_ID: …).
set -euo pipefail
sed -E 's/^ *[0-9.]+s  //' .forkrail-build.log
