#!/usr/bin/env bash
# Measure one benchmark round of tug against Docker, and record the machine's state before it.
#
# Usage (as root): bench/run-rounds.sh latency|memory|pull ROUND OUT_DIR
#
# Odd rounds measure tug first and even rounds measure Docker first, so a slow spell on the
# machine does not always hit the same engine. Run rounds one at a time with nothing else running.
# Exits 3 without measuring if the machine is busy.
#
# TUG_CLI, TUG_BENCH, TUG_HOST and TUG_ROOT override the binaries, socket and storage root.
set -euo pipefail

[ $# -eq 3 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
kind=$1 round=$2 out=$3
repo=$(cd "$(dirname "$0")/.." && pwd)
cli=${TUG_CLI:-$repo/target/release/tug}
bench=${TUG_BENCH:-$repo/target/release/tug-bench}
host=${TUG_HOST:-unix:///run/tug-bench/tug.sock}
root=${TUG_ROOT:-/var/tmp/tug-bench}
min_idle=85

[[ $round =~ ^[1-9][0-9]*$ ]] || { echo "bad round: $round" >&2; exit 2; }
case $kind in
    latency) args=(--scenarios run,logs --runs 30) ;;
    memory)  args=(--scenarios idle,per-container --containers 50) ;;
    pull)    args=(--scenarios pull) ;;
    *) echo "unknown kind: $kind" >&2; exit 2 ;;
esac
if (( round % 2 )); then engines=tug,docker; else engines=docker,tug; fi

mkdir -p "$out"
result=$out/$kind-$round.json
[ ! -e "$result" ] || { echo "$result exists; rounds are never overwritten" >&2; exit 2; }

# Total and idle (idle + iowait) jiffies.
cpu() { awk '/^cpu /{t=0; for (i=2; i<=9; i++) t+=$i; print t, $5+$6; exit}' /proc/stat; }
read -r t0 i0 < <(cpu); sleep 10; read -r t1 i1 < <(cpu)
idle=$(( 100 * (i1 - i0) / (t1 - t0) ))
load=$(cut -d' ' -f1 /proc/loadavg)
echo "round $kind-$round: cpu ${idle}% idle, load $load, order $engines"
(( idle >= min_idle )) || { echo "machine is busy (needs ${min_idle}% idle); not measuring" >&2; exit 3; }

"$bench" --engines "$engines" "${args[@]}" --json "$result" \
    --tug-cli "$cli" --tug-host "$host" --tug-root "$root"
printf '{"kind":"%s","round":%d,"order":"%s","cpuIdlePct":%d,"load1":%s,"startedAt":"%s"}\n' \
    "$kind" "$round" "$engines" "$idle" "$load" "$(date -u +%FT%TZ)" >> "$out/conditions.jsonl"
