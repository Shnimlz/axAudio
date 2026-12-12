#!/usr/bin/env bash
# Smoke test for the compiled server. All data files are isolated from the workspace.
set -euo pipefail
source "$(dirname "$0")/server-fixture.sh"
post() {
    curl -fsS --max-time 5 -H "Authorization: Bearer $AXAUDIO_PASSWORD" \
        -H 'Content-Type: application/json' -d "$2" "$base/v1/$1" | jq -e '.success' >/dev/null
}
start_server "$@"
post player/dsp/timescale '{"guild_id":7,"bot_id":9,"speed":1.25}'
post presets '{"guild_id":7,"bot_id":9,"name":"restart-check"}'
stop_server
jq -e '.["7:9"].dsp_params.timescale.speed == 1.25' "$AXAUDIO_GUILD_SETTINGS_FILE" >/dev/null
start_server "$@"
post presets/apply '{"guild_id":7,"bot_id":10,"preset":"restart-check"}'
stop_server
jq -e '(.["7:9"].dsp_params.timescale.speed == 1.25) and (.["7:10"].dsp_params.timescale.speed == 1.25)' "$AXAUDIO_GUILD_SETTINGS_FILE" >/dev/null
echo "Server restart and preset restoration passed"
