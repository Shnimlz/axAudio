#!/usr/bin/env bash
# Exercise real file decoding and DSP without a sound card, Discord or external services.
set -euo pipefail
bin="${1:-target/debug/axAudio}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export AXAUDIO_GUILD_SETTINGS_FILE="$work/settings.json"
export AXAUDIO_PRESETS_FILE="$work/presets.json"
export AXAUDIO_CACHE_FILE="$work/cache.json"
ffmpeg -nostdin -v error -f lavfi -i 'sine=frequency=440:duration=2:sample_rate=48000' -ac 2 "$work/input song.wav"
"$bin" musica --wav "$work/flat.wav" "$work/input song.wav"
"$bin" musica --preset nightcore --wav "$work/fast.wav" "$work/input song.wav"
for mode in flat fast; do
    ffprobe -v error -show_streams -of json "$work/$mode.wav" | jq -e --arg mode "$mode" '
        .streams[0] | .channels == 2 and .sample_rate == "48000"
        and ((.duration | tonumber) - (if $mode == "flat" then 2 else 1.6 end) | fabs < 0.01)' >/dev/null
done
if "$bin" musica --wav "$work/flat.wav" "$work/input song.wav" 2>/dev/null; then
    echo 'Existing WAV should never be overwritten' >&2
    exit 1
fi
[[ ! -e "$AXAUDIO_GUILD_SETTINGS_FILE" && ! -e "$AXAUDIO_PRESETS_FILE" && ! -e "$AXAUDIO_CACHE_FILE" ]]

# Reproduce a stream that passes the one-byte probe but refuses playback.
export AX_FIXTURE="$work" PATH="$work:$PATH" AXAUDIO_SPONSORBLOCK=0
cat > "$work/yt-dlp" <<'STUB'
#!/usr/bin/env bash
echo call >> "$AX_FIXTURE/calls"
n=$(wc -l < "$AX_FIXTURE/calls")
printf '{"title":"test","url":"http://127.0.0.1:%s/%s","filesize_approx":42}\n' "$(cat "$AX_FIXTURE/port")" "$n"
STUB
chmod +x "$work/yt-dlp"
node <<'JS' &
const fs = require('node:fs');
const dir = process.env.AX_FIXTURE;
const wav = fs.readFileSync(dir + '/input song.wav');
const server = require('node:http').createServer((req,res)=>{
    if (req.headers.range === 'bytes=0-0') return res.writeHead(206).end(wav.subarray(0,1));
    if (req.url !== '/2' || req.headers.range || fs.existsSync(dir + '/deny')) return res.writeHead(403).end();
    res.writeHead(200,{'Content-Type':'audio/wav','Content-Length':wav.length}).end(wav);
});
server.listen(0,'127.0.0.1',()=>fs.writeFileSync(dir+'/port',String(server.address().port)));
JS
server=$!
trap 'kill "$server" 2>/dev/null || true; wait "$server" || true; rm -rf "$work"' EXIT
for _ in {1..100}; do [[ -s "$work/port" ]] && break; sleep 0.05; done
test -s "$work/port"
timeout 15 "$bin" musica --wav "$work/recovered.wav" https://example.invalid/song
[[ $(wc -l < "$work/calls") == 2 ]]
cmp "$work/flat.wav" "$work/recovered.wav"
touch "$work/deny"
if timeout 15 "$bin" musica --wav "$work/denied.wav" https://example.invalid/song 2>"$work/error"; then exit 1; fi
grep -F 'HTTP 403 Forbidden' "$work/error"
[[ $(wc -l < "$work/calls") == 4 ]]
