#!/usr/bin/env bash
# Run the real REST handler with a controlled substitute for the external extractor.
set -euo pipefail
source "$(dirname "$0")/server-fixture.sh"
export PATH="$work:$PATH" AX_CALLS="$work/calls"
export AXAUDIO_RESOLVE_TIMEOUT_SECS=2 AXAUDIO_MAX_CONCURRENT_RESOLVES=1 AXAUDIO_SPONSORBLOCK=0
cat >"$work/yt-dlp" <<'STUB'
#!/usr/bin/env bash
echo call >>"$AX_CALLS"
case "$*" in
    *--flat-playlist*) jq -nc '{entries:[range(0;5000)|{url:("https://example.invalid/"+tostring)}]}'; exit 0 ;;
    *slow*) exec sleep 20 ;;
    *custom-test*) title=private ;;
    *) title=public; sleep 0.4 ;;
esac
printf '{"title":"%s","url":"file:///fixture.opus"}\n' "$title"
STUB
chmod +x "$work/yt-dlp"
start_server "$@"
resolve() {
    curl -sS --max-time 5 -H "Authorization: Bearer $AXAUDIO_PASSWORD" \
      -H 'Content-Type: application/json' -d "$1" "$base/v1/tracks/resolve"
}
resolve '{"guild_id":1,"query":"https://example.invalid/song","format":"custom-test"}' | jq -e '.data.title=="private"' >/dev/null
pids=()
for n in {1..20}; do
    resolve "{\"guild_id\":$n,\"query\":\"https://example.invalid/song\"}" >"$work/$n.json" &
    pids+=("$!")
done
for child in "${pids[@]}"; do wait "$child"; done
for n in {1..20}; do jq -e '.data.title=="public"' "$work/$n.json" >/dev/null; done
[[ $(wc -l < "$AX_CALLS") == 2 ]]
resolve '{"guild_id":1,"query":"https://example.invalid/slow"}' | jq -e '.success==false and (.message|contains("agotado"))' >/dev/null
resolve '{"guild_id":1,"query":"https://example.invalid/recovery"}' | jq -e '.data.title=="public"' >/dev/null
curl -fsS --max-time 5 -H "Authorization: Bearer $AXAUDIO_PASSWORD" -H 'Content-Type: application/json' \
    -d '{"guild_id":1,"query":"large","source":"soundcloud","limit":7}' "$base/v1/tracks/search" | jq -e '.data.tracks | length == 7' >/dev/null
curl -fsS "$base/metrics" >"$work/metrics"
grep -E '^axaudio_resolver_joined_total [1-9]' "$work/metrics"
grep -x 'axaudio_resolver_timeouts_total 1' "$work/metrics"
stop_server
jq -e 'length==2 and all(.[]; .track.title=="public")' "$AXAUDIO_CACHE_FILE" >/dev/null
echo 'Resolver isolation, concurrency, timeout and recovery passed'
