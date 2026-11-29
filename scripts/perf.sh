#!/usr/bin/env bash
# Measures the app against the M1 budget: size < 40 MB, cold launch < 1 s, idle RAM < 100 MB,
# idle CPU ~0 %. macOS only (the unified log, top). Needs a linked Hush (launch ends when the chat
# list has loaded): it measures the owner's real data, not a throwaway `HUSH_DATA_DIR`, which isn't
# linked; a caller's own `HUSH_DATA_DIR`, linked, is used as set.
# Usage: scripts/perf.sh [path/to/hush]   (default core/target/release/hush, from make perf)
set -euo pipefail
EXE="${1:-$(cd "$(dirname "$0")/.." && pwd)/core/target/release/hush}"
[ -x "$EXE" ] || { echo "✗ no app at $EXE (make perf builds it)" >&2; exit 1; }
now() { python3 -c 'import time; print(time.time())'; }

echo "size: executable $(du -h "$EXE" | cut -f1)   (budget: < 40 MB)"

# a running Hush may hold the data folder: the GPUI app quits on SIGTERM as on Quit (the core gets
# up to 6 s to stop), an installed Hush.app (this bundle id) through its Quit
pkill -x hush 2>/dev/null || true
osascript -e 'quit app id "dev.pitis.hush"' 2>/dev/null || true
for _ in $(seq 1 50); do pgrep -ix hush >/dev/null || break; sleep 0.2; done
! pgrep -ix hush >/dev/null || { echo "✗ a running Hush didn't quit within 10 s" >&2; exit 1; }
LOG="$(mktemp)"; ERR="$(mktemp)"
# the app logs "conversations: N" (counts only) once its core is open and the chat list is loaded
log stream --style compact --predicate 'subsystem == "dev.pitis.hush" AND eventMessage BEGINSWITH "conversations:"' >"$LOG" &
STREAM=$!
PID=""
trap 'kill $STREAM 2>/dev/null || true; [ -z "$PID" ] || kill $PID 2>/dev/null || true; rm -f "$LOG" "$ERR"' EXIT
gone() { echo "✗ hush exited: $1" >&2; cat "$ERR" >&2; exit 1; }
sleep 1
start=$(now)
"$EXE" >/dev/null 2>"$ERR" &
PID=$!
loaded=""
# this process's line only: the stream's header names the predicate, and tests log to the same
# subsystem
for _ in $(seq 1 500); do
  grep -q "\[$PID:.*conversations: [0-9]" "$LOG" && { loaded=1; break; }
  kill -0 "$PID" 2>/dev/null || gone "at launch"
  sleep 0.02
done
end=$(now)
if [ -z "$loaded" ]; then
  PID="" # left open, to show why
  echo "✗ the chat list didn't load within 10 s; Hush is left open (linked? keychain prompt?)" >&2; exit 1
fi
python3 -c "print(f'cold launch: {($end - $start):.2f} s   (budget: < 1 s; until the chat list is shown)')"

echo "idle: settling 30 s, then sampling for 60 s (leave the Mac alone)…"
sleep 30
mem=0; cpu=0; n=0
for _ in $(seq 1 12); do
  kill -0 "$PID" 2>/dev/null || gone "while idle"
  # top's second sample is the CPU of the last interval (ps %cpu is a slow-decaying average).
  # MEM is the physical footprint, Activity Monitor's Memory (the spec's measure); ps's RSS also
  # counts clean shared pages (code, mapped files), which the system drops at will.
  read -r c m <<<"$(top -l 2 -s 4 -pid "$PID" -stats cpu,mem | tail -1)"
  cpu=$(python3 -c "print($cpu + $c)"); n=$((n + 1))
  mem=$(python3 -c "import sys; v = sys.argv[1].rstrip('+-'); print($mem + float(v[:-1]) * {'K': 1 / 1024, 'M': 1, 'G': 1024}[v[-1]])" "$m")
  sleep 1
done
python3 -c "print(f'idle memory: {$mem / $n:.0f} MB   (budget: < 100 MB; footprint, as in Activity Monitor)')"
python3 -c "print(f'idle CPU: {$cpu / $n:.1f} %   (budget: ~0 %)')"
