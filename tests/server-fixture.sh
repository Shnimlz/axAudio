#!/usr/bin/env bash
# Smoke test for the compiled server. All data files are isolated from the workspace.
set -euo pipefail
work=$(mktemp -d)
export AXAUDIO_GUILD_SETTINGS_FILE="$work/settings.json"
export AXAUDIO_PRESETS_FILE="$work/presets.json"
export AXAUDIO_CACHE_FILE="$work/cache.json"
export AXAUDIO_PASSWORD
AXAUDIO_PASSWORD=$(openssl rand -hex 24)
export PORT=$((30000 + RANDOM))
base="http://127.0.0.1:$PORT"
pid=
cleanup() {
    if [[ -n "$pid" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
start_server() {
    "${1:-target/debug/axAudio}" >"$work/log" 2>&1 &
    pid=$!
    for _ in {1..100}; do
        if ! kill -0 "$pid" 2>/dev/null; then break; fi
        if curl -fs --max-time 1 "$base/health" >/dev/null; then return; fi
        sleep 0.05
    done
    cat "$work/log"
    exit 1
}
stop_server() {
    kill -TERM "$pid"
    wait "$pid"
    pid=
}
