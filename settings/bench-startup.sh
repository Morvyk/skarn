#!/usr/bin/env bash
# Private headless startup benchmark; never uses the current desktop.
# Usage: settings/bench-startup.sh [--release] [RUNS]
# Set SKARN_SETTINGS_BENCH_REPORT to write JSON. Default: five warm launches.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
profile=()
if [[ ${1:-} == --release ]]; then profile=(--release); shift; fi
runs=${1:-5}
if [[ ! $runs =~ ^[0-9]+$ ]] || ((runs < 1 || runs > 30)); then
    echo 'RUNS must be between 1 and 30' >&2; exit 2
fi
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/skarn/target/lanes/settings}
"$root/settings/run-isolated.py" cargo build "${profile[@]}" -p skarn -p skarn-e2e -p skarn-settings --bins
export SKARN_E2E=1 SKARN_SETTINGS_BENCH_RUNS=$runs
"$root/settings/run-isolated.py" cargo test "${profile[@]}" -p skarn-e2e --test settings_startup -- --nocapture
