#!/usr/bin/env bash
set -euo pipefail

# Stop everything this script started, however it exits (including a failed start)
trap 'kill $(jobs -p) 2>/dev/null' EXIT

cd "$(dirname "$0")"

# Where to find restate / restate-server; override RESTATE_HOME on other machines.
# The repo root is added so a local steel-browser binary is picked up.
RESTATE_HOME="${RESTATE_HOME:-/nix/store/wdq0c79pa4092ll7vqfj84q4danf6san-restate-1.3.2}"
export PATH="$RESTATE_HOME/bin:$(cd .. && pwd):$PATH"

# State survives restarts by default, so recovery is actually exercised.
# FRESH=1 wipes it; browsers left over from the wiped state are then untracked.
if [[ "${FRESH:-0}" == 1 ]]; then
    rm -rf restate-data
fi

cargo build

# Start Restate
restate-server &

# Wait until Restate is ready
until (echo >/dev/tcp/localhost/9070) >/dev/null 2>&1; do
    sleep 0.2
done

./target/debug/browser-orchestrator &

# Wait until the Restate endpoint and the Axum server are ready
until (echo >/dev/tcp/localhost/4000) >/dev/null 2>&1 &&
    (echo >/dev/tcp/localhost/3000) >/dev/null 2>&1; do
    sleep 0.2
done

restate dp register http://localhost:4000 --force -y

wait
