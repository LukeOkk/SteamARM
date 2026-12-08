#!/bin/bash
# scripts/audio.sh with a real PulseAudio server: one server, one socket per
# guest root (the Steam root and the ARM64 root are separate trees, and each
# guest looks for unix:/tmp/pulse/native inside its own root).
#
# Needs pulseaudio + pactl (Linux: the pulseaudio and pulseaudio-utils
# packages; macOS: brew install pulseaudio). The Mac's CoreAudio output is
# swapped for a null sink so the test plays nothing and runs anywhere.
#
#   tests/audio/run.sh
set -u
cd "$(dirname "$0")/../.." || exit 1
REAL="$(dirname "$(command -v pulseaudio 2>/dev/null || echo /opt/homebrew/opt/pulseaudio/bin/pulseaudio)")"
[ -x "$REAL/pulseaudio" ] && [ -x "$REAL/pactl" ] || { echo "SKIP: pulseaudio/pactl not found"; exit 0; }

W="$(mktemp -d "${TMPDIR:-/tmp}/audio-test.XXXXXX")"
pass=0 fail=0
ok()  { pass=$((pass + 1)); echo "  ok    $1"; }
bad() { fail=$((fail + 1)); echo "  FAIL  $1"; }

# audio.sh finds PulseAudio at $BREW/opt/pulseaudio/bin: wrappers there run the
# real one, with module-coreaudio-detect replaced by a null sink
# (AUDIO_TEST_COREAUDIO=1: the real module, for the start-up case below).
B="$W/brew/opt/pulseaudio/bin"
mkdir -p "$B" "$W/state" "$W/steamroot" "$W/arm64root" "$W/xdg"
chmod 700 "$W/xdg"
cat > "$B/pulseaudio" <<EOF
#!/bin/bash
args=()
while [ \$# -gt 0 ]; do
    if [ "\$1" = -F ] && [ "\${AUDIO_TEST_COREAUDIO:-0}" != 1 ]; then
        sed 's/^load-module module-coreaudio-detect\$/load-module module-null-sink/' "\$2" > "\$2.test"
        args+=(-F "\$2.test"); shift 2; continue
    fi
    args+=("\$1"); shift
done
exec "$REAL/pulseaudio" "\${args[@]}"
EOF
for tool in pactl pacat; do
    printf '#!/bin/bash\nexec "%s/%s" "$@"\n' "$REAL" "$tool" > "$B/$tool"
done
chmod +x "$B/pulseaudio" "$B/pactl" "$B/pacat"

# STEAMARM_BREW_PULSE: the wrappers, not SteamARM's own build of the server.
# STEAMARM_VOICE_SOURCE=tone: the voice daemon plays a 440 Hz tone where the
# Mac's microphone would be; no test here opens the real microphone.
export BREW="$W/brew" STEAMARM_STATE="$W/state" XDG_RUNTIME_DIR="$W/xdg" STEAMARM_BREW_PULSE=1
export STEAMARM_VOICE_SOURCE=tone STEAMARM_VOICE_LINGER_MS=600
a() { scripts/audio.sh "$@"; }
cleanup() { LXRT_ROOT="$W/steamroot" a stop >/dev/null 2>&1; pkill -f "pulseaudio.*$W" 2>/dev/null; rm -rf "$W"; }
trap cleanup EXIT

npa() { pgrep -f "pulseaudio.*$W/state" | wc -l | tr -d ' '; }
live() { "$REAL/pactl" -s "unix:$1" info >/dev/null 2>&1; }

echo "== one server, a socket per root"
if LXRT_ROOT="$W/steamroot" a start 50 >"$W/log1" 2>&1; then ok "start for the Steam root"
else bad "start for the Steam root"; cat "$W/log1"; tail -5 "$W/state/logs/pulseaudio.log" 2>/dev/null; exit 1; fi
live "$W/steamroot/tmp/pulse/native" && ok "socket in the Steam root" || bad "Steam root socket"
LXRT_ROOT="$W/arm64root" a start 50 >"$W/log2" 2>&1 && ok "start for the ARM64 root" || { bad "start for the ARM64 root"; cat "$W/log2"; }
live "$W/arm64root/tmp/pulse/native" && ok "socket in the ARM64 root" || bad "ARM64 root socket"
[ "$(npa)" = 1 ] && ok "still one PulseAudio server" || bad "servers: $(npa)"
LXRT_ROOT="$W/arm64root" a start 50 >/dev/null 2>&1 && [ "$(npa)" = 1 ] && ok "start again: idempotent" || bad "second start"

echo "== a server of another build is replaced, other roots' sockets kept"
# What audio.sh writes down for the server it started is another binary
# (Homebrew's, before SteamARM's own build existed): with nothing connected
# the next start replaces it, and the ARM64 root's socket survives the swap.
pid_before="$(pgrep -f "pulseaudio.*$W/state" | head -1)"
echo "/elsewhere/pulseaudio" > "$W/state/launcher/pulse.bin"
LXRT_ROOT="$W/steamroot" a start 50 >/dev/null 2>&1 && [ -n "$pid_before" ] &&
    [ "$(pgrep -f "pulseaudio.*$W/state" | head -1)" != "$pid_before" ] &&
    ok "start replaces the other build's server" || bad "start after the swap (server not replaced)"
[ "$(npa)" = 1 ] && ok "one server after the swap" || bad "servers after the swap: $(npa)"
live "$W/steamroot/tmp/pulse/native" && ok "Steam root socket on the new server" || bad "Steam root socket after the swap"
live "$W/arm64root/tmp/pulse/native" && ok "ARM64 root socket made again on the new server" || bad "ARM64 root socket lost in the swap"
[ "$(cat "$W/state/launcher/pulse.bin")" = "$W/brew/opt/pulseaudio/bin/pulseaudio" ] && ok "pulse.bin names the new server's binary" || bad "pulse.bin: $(cat "$W/state/launcher/pulse.bin")"

echo "== a root without a socket reaches the server"
# The Steam root's socket is gone (as after an ARM64-only session started the
# server): volume/status must use the server, not start a second one.
LXRT_ROOT="$W/steamroot" a stop >/dev/null 2>&1
LXRT_ROOT="$W/arm64root" a start 40 >/dev/null 2>&1
LXRT_ROOT="$W/steamroot" a volume 30 >/dev/null 2>&1
[ "$(npa)" = 1 ] && ok "volume with another root's socket: no second server" || bad "servers after volume: $(npa)"
case "$(LXRT_ROOT="$W/steamroot" a status)" in *"running ($W/arm64root/tmp/pulse/native)"*) ok "status names the server's socket" ;;
    *) bad "status: $(LXRT_ROOT="$W/steamroot" a status)" ;; esac

echo "== voice: the Mac's microphone through VoiceProcessingIO (a test tone here)"
# Games record steamarm_voice, a source over a null sink that the voice daemon
# (steamarm-audio voice-daemon) plays the microphone into, only while
# somebody records (tools/audio/src/voice.rs).
if [ "$(uname -s)" = Darwin ]; then
    SOCK="$W/arm64root/tmp/pulse/native"
    p() { "$REAL/pactl" -s "unix:$SOCK" "$@"; }
    has() { p list short "$1" | cut -f2 | grep -qx "$2"; }
    vstate() { cat "$W/state/launcher/voice.state" 2>/dev/null; }
    npacat() { pgrep -f "pacat --playback -s unix:$W/" | wc -l | tr -d ' '; }
    rec() { # rec FILE SECONDS: what a game recording the default source gets
        "$REAL/parecord" -s "unix:$SOCK" --raw --format=float32le --rate=48000 --channels=1 \
            --latency-msec=20 > "$1" 2>/dev/null &
        local rp=$!
        sleep "$2"; kill "$rp" 2>/dev/null; wait "$rp" 2>/dev/null
    }
    pcm() { # pcm FILE: frames, frames that are not silence, the longest
        # unbroken stretch of sound (frames) and its frequency (Hz). The first
        # pacat of a server starts cold: what came before it is silence.
        python3 -I -c '
import struct, sys
d = open(sys.argv[1], "rb").read(); n = len(d) // 4
s = struct.unpack("<%df" % n, d[:n * 4])
best, start = (0, 0), None
for i, v in enumerate(s + (0.0,) * 3):
    quiet = abs(v) <= 1e-6 and all(abs(x) <= 1e-6 for x in s[i:i + 3])
    if not quiet and start is None:
        start = i
    elif quiet and start is not None:
        best = max(best, (i - start, start)); start = None
length, at = best
seg = s[at:at + length]
zc = sum(1 for a, b in zip(seg, seg[1:]) if a < 0 <= b)
print(n, sum(1 for v in s if abs(v) > 1e-6), length, round(zc * 48000 / length) if length else 0)' "$1"
    }
    has sources steamarm_voice && ok "steamarm_voice on the server" || bad "no steamarm_voice source"
    [ "$(p get-default-source)" = steamarm_voice ] && ok "it is the default source" || bad "default source: $(p get-default-source)"
    case "$(LXRT_ROOT="$W/arm64root" a status)" in *"voice: steamarm_voice "*", daemon "[0-9]*) ok "status names the voice daemon" ;;
        *) bad "status: $(LXRT_ROOT="$W/arm64root" a status | tail -1)"; tail -5 "$W/state/logs/voice.log" 2>/dev/null ;; esac
    [ "$(vstate)" = cerrado ] && [ "$(npacat)" = 0 ] && ok "nothing open while nobody records" || bad "before recording: $(vstate), $(npacat) pacat"
    rec "$W/voice.raw" 2.5 &
    recjob=$!
    sleep 0.5
    case "$(vstate)" in abierto*) ok "a recording opens it ($(vstate))" ;; *) bad "while recording: $(vstate)" ;; esac
    wait "$recjob"
    read -r frames sound run freq <<<"$(pcm "$W/voice.raw")"
    [ "${frames:-0}" -ge 96000 ] && ok "the recording gets data in real time ($frames frames in 2.5 s)" || bad "frames in 2.5 s: ${frames:-none}"
    [ "${run:-0}" -ge 48000 ] && [ "${freq:-0}" -ge 430 ] && [ "${freq:-0}" -le 450 ] &&
        ok "what the daemon plays is what the game records ($run frames unbroken of a $freq Hz tone)" ||
        bad "tone: ${sound:-0} frames, ${run:-0} unbroken, ${freq:-0} Hz"
    sleep 1.6
    [ "$(vstate)" = cerrado ] && [ "$(npacat)" = 0 ] && ok "closed again once nobody records" || bad "after recording: $(vstate), $(npacat) pacat"
    rec "$W/voice2.raw" 2
    read -r frames sound run freq <<<"$(pcm "$W/voice2.raw")"
    [ "${run:-0}" -ge 72000 ] && [ "${freq:-0}" -ge 430 ] && [ "${freq:-0}" -le 450 ] &&
        ok "a second recording: the tone without a gap within 0.5 s ($run of $frames frames)" ||
        bad "second recording: ${frames:-0} frames, ${run:-0} unbroken, ${freq:-0} Hz"
    sleep 1.6

    echo "== voice: silence, not a stall, while the microphone brings nothing; off and on at run time"
    voice_pid="$(cat "$W/state/launcher/voice.lock" 2>/dev/null)"
    STEAMARM_VOICE_PROCESSING=0 LXRT_ROOT="$W/arm64root" a start >/dev/null 2>&1
    ! has sources steamarm_voice && ! has sinks steamarm_voice_input && [ "$(p get-default-source)" != steamarm_voice ] &&
        ok "STEAMARM_VOICE_PROCESSING=0 takes it away" || bad "voice still there when turned off"
    [ -n "$voice_pid" ] && ! kill -0 "$voice_pid" 2>/dev/null && ok "and stops the daemon" || bad "daemon ${voice_pid:-?} still running"
    STEAMARM_VOICE_SOURCE=silent LXRT_ROOT="$W/arm64root" a start >/dev/null 2>&1
    [ "$(p get-default-source)" = steamarm_voice ] && ok "turned on again on the running server" || bad "default source after turning on: $(p get-default-source)"
    rec "$W/silent.raw" 1.5
    read -r frames sound run freq <<<"$(pcm "$W/silent.raw")"
    [ "${frames:-0}" -ge 48000 ] && [ "${sound:-1}" = 0 ] && ok "silence keeps coming ($frames frames in 1.5 s)" ||
        bad "microphone with nothing: ${frames:-none} frames, ${sound:-?} not silent"
else
    echo "  skip  not macOS: no VoiceProcessingIO"
fi

echo "== stop"
voice_pid="$(cat "$W/state/launcher/voice.lock" 2>/dev/null)"
LXRT_ROOT="$W/arm64root" a stop >/dev/null 2>&1
sleep 0.5
[ "$(npa)" = 0 ] && ok "stop ends the server" || bad "servers after stop: $(npa)"
[ ! -e "$W/state/launcher/pulse.socket" ] && ok "stop forgets the server's socket" || bad "pulse.socket left"
{ [ -z "$voice_pid" ] || ! kill -0 "$voice_pid" 2>/dev/null; } && ok "stop ends the voice daemon" || bad "voice daemon $voice_pid left"

echo "== started as the SteamARM app starts it: no locale, CoreAudio loaded"
# What the app starts gets no LANG (Launch Services sets none). With
# --daemonize, PulseAudio forked a parent that libintl had made multithreaded
# (setlocale asks CoreFoundation for the locale when LANG is unset) and
# module-coreaudio-detect aborted in the fork child: no server after every
# restart of the Mac, and Steam's client never opened its window (MEASURED
# 2026-10-15, benchmarks/stage63-pulseaudio-fork.txt). The real CoreAudio
# module here: it plays nothing, it only lists the Mac's devices.
if [ "$(uname -s)" = Darwin ]; then
    rm -f "$W/state/logs/pulseaudio.log"
    if env -i HOME="$HOME" PATH=/usr/bin:/bin:/usr/sbin:/sbin TMPDIR="${TMPDIR:-/tmp}" \
           BREW="$BREW" STEAMARM_STATE="$STEAMARM_STATE" XDG_RUNTIME_DIR="$XDG_RUNTIME_DIR" \
           STEAMARM_BREW_PULSE=1 AUDIO_TEST_COREAUDIO=1 LXRT_ROOT="$W/arm64root" \
           STEAMARM_VOICE_SOURCE="$STEAMARM_VOICE_SOURCE" \
           scripts/audio.sh start >"$W/log3" 2>&1 && live "$W/arm64root/tmp/pulse/native"; then
        ok "starts without LANG, CoreAudio loaded"
    else
        bad "no server without LANG (CoreAudio loaded)"; cat "$W/log3"
        tail -3 "$W/state/logs/pulseaudio.log" 2>/dev/null
    fi
    # The server is no child of whoever asked for it: a stop of the app's
    # session (its process group) must not take the sound down.
    pid="$(pgrep -f "pulseaudio.*$W/state" | head -1)"
    [ -n "$pid" ] && [ "$(ps -o pgid= -p "$pid" | tr -d ' ')" = "$pid" ] &&
        ok "the server leads a process group of its own" || bad "server process group (pid ${pid:-none})"
    LXRT_ROOT="$W/arm64root" a stop >/dev/null 2>&1
    sleep 0.5
    [ "$(npa)" = 0 ] && ok "stop ends it" || bad "servers after stop: $(npa)"
else
    echo "  skip  not macOS: no CoreAudio"
fi

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
