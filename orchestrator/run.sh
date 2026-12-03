#!/usr/bin/env bash
set -euo pipefail

export PATH="/nix/store/wdq0c79pa4092ll7vqfj84q4danf6san-restate-1.3.2/bin:/home/xenon/projects/browser-orchestrator:$PATH"

# Clear old state to start fresh
rm -rf restate-data

# Start Restate
restate-server &
RESTATE_PID=$!

# Wait until Restate is ready
until (echo >/dev/tcp/localhost/9070) >/dev/null 2>&1; do
    sleep 0.2
done

./target/debug/browser-orchestrator &
APP_PID=$!

# Wait until Axum application is ready
until (echo >/dev/tcp/localhost/4000) >/dev/null 2>&1; do
    sleep 0.2
done

restate dp register http://localhost:4000 --force -y

# Cleanup on exit
trap 'kill $RESTATE_PID $APP_PID' EXIT

wait
