#!/usr/bin/env bash
# The thorough tug vs Docker suite. It runs every comparison in alternating rounds and writes raw
# JSON for summarize.py.
#
# Usage (as root, on an otherwise idle machine): bench/suite/thorough.sh OUT_DIR [PHASE...]
# Phases: env harness pulls lifecycle burst run-images stream workload cpu network ready restart scale final
# With no phases, all of them run in that order. Phases skip work whose output already exists, so an
# interrupted run can be resumed with the same OUT_DIR.
#
# Needs: tug and tugd installed as a systemd service, Docker, hyperfine, wrk, iperf3, jq, curl.
# SMOKE=1 cuts every count down, to check the phases work.
# Overrides: TUG, DOCKER, BENCH (tug-bench), TUG_ROOT, MIN_IDLE, BURST_NS, SCALE_NS, and the round
# counts R_LAT, R_MEM, R_PULL, R_NET, R_X.
set -uo pipefail

[ $# -ge 1 ] || { sed -n '2,11p' "$0" >&2; exit 2; }
out=$(realpath -m "$1"); shift
repo=$(cd "$(dirname "$0")/../.." && pwd)
TUG=${TUG:-/usr/local/bin/tug}
DOCKER=${DOCKER:-/usr/bin/docker}
BENCH=${BENCH:-$repo/target/release/tug-bench}
TUG_ROOT=${TUG_ROOT:-/var/lib/tug}
R_LAT=${R_LAT:-10}    # harness latency+logs rounds
R_MEM=${R_MEM:-5}     # harness memory rounds (50 containers)
R_PULL=${R_PULL:-5}   # cold pull rounds
R_X=${R_X:-3}         # rounds of every other comparison
R_NET=${R_NET:-5}     # network rounds (iperf3 over veth varies more)
IMG=alpine:latest
PULL_IMAGES=(nginx:latest python:3-slim redis:latest node:22-slim)
RUN_IMAGES=(alpine:latest nginx:latest python:3-slim node:22-slim)
IPERF_IMG=networkstatic/iperf3:latest
MIN_IDLE=${MIN_IDLE:-85}
if [ -n "${SMOKE:-}" ]; then R_LAT=1 R_MEM=1 R_PULL=1 R_X=1 R_NET=1 MIN_IDLE=0; fi
NIC=$(ip -4 route show default | awk '{print $5; exit}')
HOST_IP=$(ip -4 -o addr show "$NIC" | awk '{split($4, a, "/"); print a[1]; exit}')

mkdir -p "$out"
log() { echo "[$(date +%T)] $*" | tee -a "$out/progress.log" >&2; }
cli() { case $1 in tug) echo "$TUG" ;; docker) echo "$DOCKER" ;; esac; }
# Odd rounds measure tug first, even rounds Docker first.
order() { if (( $1 % 2 )); then echo tug docker; else echo docker tug; fi; }
now() { date +%s.%N; }
elapsed() { awk -v a="$1" -v b="$2" 'BEGIN{printf "%.6f", b - a}'; }

# Total and idle (idle + iowait) jiffies.
cpu_jiffies() { awk '/^cpu /{t=0; for (i=2; i<=9; i++) t+=$i; print t, $5+$6; exit}' /proc/stat; }
# Waits until the CPU was at least MIN_IDLE% idle over 10 s. Records each check.
wait_idle() {
    local tag=$1 tries=0 t0 i0 t1 i1 idle
    while :; do
        read -r t0 i0 < <(cpu_jiffies); sleep 10; read -r t1 i1 < <(cpu_jiffies)
        idle=$(( 100 * (i1 - i0) / (t1 - t0) ))
        printf '{"tag":"%s","cpuIdlePct":%d,"load1":%s,"at":"%s"}\n' "$tag" "$idle" \
            "$(cut -d' ' -f1 /proc/loadavg)" "$(date -u +%FT%TZ)" >> "$out/conditions.jsonl"
        (( idle >= MIN_IDLE )) && return 0
        tries=$((tries + 1))
        log "busy (${idle}% idle) before $tag; waiting (attempt $tries)"
        (( tries < 30 )) || { log "machine stayed busy; measuring anyway"; return 0; }
        sleep 20
    done
}

running_count() { "$(cli "$1")" ps -q 2>/dev/null | grep -c . || true; }
# Removes every container of both engines whose name starts with tb-, and checks none are left.
cleanup() {
    local e c names
    for e in tug docker; do
        c=$(cli "$e")
        names=$("$c" ps -a --format json 2>/dev/null | jq -r 'if type=="array" then .[] else . end | (.Names // .names // .name // empty) | if type=="array" then .[] else . end' 2>/dev/null | tr -d / | grep '^tb-' || true)
        [ -z "$names" ] || "$c" rm -f $names >/dev/null 2>&1 || true
    done
}
container_ip() {
    if [ "$1" = tug ]; then "$TUG" inspect "$2" | jq -r '.[0].state.ip_address'
    else "$DOCKER" inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$2"; fi
}
# Marks a hyperfine round done, so a resumed run skips it, unless one of its runs failed.
round_done() { [ -n "${HF_FAILED:-}" ] || touch "$1/.done"; HF_FAILED=; }

# hyperfine for one engine: hf FILE NAME CMD [hyperfine options...]
hf() {
    local file=$1 name=$2 cmd=$3; shift 3
    [ -e "$file" ] && return 0
    # -N: no shell around the command, so even 1 ms commands time accurately. hyperfine then splits
    # the command into words itself, and runs --prepare the same way, so that goes through bash.
    local keep=() a
    while [ $# -gt 0 ]; do a=$1; shift
        case $a in
            --runs|--warmup) if [ -n "${SMOKE:-}" ]; then shift; else keep+=("$a" "$1"); shift; fi ;;
            --prepare) keep+=(--prepare "bash -c $(printf %q "$1")"); shift ;;
            *) keep+=("$a") ;;
        esac
    done
    [ -z "${SMOKE:-}" ] || keep+=(--runs 2 --warmup 0)
    set -- "${keep[@]}"
    hyperfine -N --style none --export-json "$file" -n "$name" "$@" "$cmd" > /dev/null 2>> "$out/hyperfine.err" \
        || { log "hyperfine failed: $name ($file)"; rm -f "$file"; HF_FAILED=1; }
}

phase_env() {
    log "env"
    {
        echo "date: $(date -u +%FT%TZ)"
        echo "kernel: $(uname -r)"
        grep PRETTY_NAME /etc/os-release
        echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
        echo "vcpus: $(nproc)"
        free -h | sed -n 2p
        echo "virt: $(systemd-detect-virt 2>/dev/null || echo unknown)"
        echo "nic: $NIC $HOST_IP"
        echo "tug: $("$TUG" version 2>/dev/null | awk '/Version/{print $2; exit}') (commit $(cat "$repo/.commit" 2>/dev/null || echo unknown))"
        "$DOCKER" version --format 'docker: {{.Server.Version}}' 2>/dev/null
        "$DOCKER" info --format 'docker storage: {{.Driver}}, cgroup {{.CgroupDriver}} v{{.CgroupVersion}}, logging {{.LoggingDriver}}'
        containerd --version 2>/dev/null; runc --version 2>/dev/null | head -1
        hyperfine --version; wrk -v 2>&1 | head -1; iperf3 --version | head -1
        echo "other processes using CPU or memory:"
        ps -eo rss,pcpu,comm --sort=-rss | head -8
    } > "$out/env.txt" 2>&1
}

phase_harness() {
    local r e1 e2 f
    for (( r = 1; r <= R_LAT; r++ )); do
        f=$out/harness/latency-$r.json; [ -e "$f" ] && continue
        mkdir -p "$out/harness"; read -r e1 e2 < <(order "$r")
        wait_idle "latency-$r"; log "harness latency+logs round $r ($e1 first)"
        "$BENCH" --engines "$e1,$e2" --scenarios run,logs --runs 30 --json "$f" --tug-cli "$TUG" --tug-root "$TUG_ROOT" \
            >> "$out/harness.log" 2>&1 || log "harness latency round $r failed"
    done
    for (( r = 1; r <= R_MEM; r++ )); do
        f=$out/harness/memory-$r.json; [ -e "$f" ] && continue
        read -r e1 e2 < <(order "$r"); cleanup
        wait_idle "memory-$r"; log "harness memory round $r ($e1 first)"
        "$BENCH" --engines "$e1,$e2" --scenarios idle,per-container --containers 50 --json "$f" --tug-cli "$TUG" --tug-root "$TUG_ROOT" \
            >> "$out/harness.log" 2>&1 || log "harness memory round $r failed"
    done
}

# Cold pulls, with the bytes received on the NIC as a check that nothing came from a cache.
phase_pulls() {
    local r e c img f t0 t1 rx0 rx1 ok
    mkdir -p "$out/pulls"
    for (( r = 1; r <= R_PULL; r++ )); do
        f=$out/pulls/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "pull-$r"; log "pull round $r"
        for img in "${PULL_IMAGES[@]}"; do
            for e in $(order "$r"); do
                c=$(cli "$e")
                # Remove all of them: they share base layers, and a shared layer would not download.
                "$c" rmi -f "${PULL_IMAGES[@]}" >/dev/null 2>&1 || true
                sync; sleep 2
                rx0=$(cat "/sys/class/net/$NIC/statistics/rx_bytes"); t0=$(now)
                if "$c" pull "$img" >/dev/null 2>&1; then ok=true; else ok=false; fi
                t1=$(now); rx1=$(cat "/sys/class/net/$NIC/statistics/rx_bytes")
                printf '{"engine":"%s","image":"%s","seconds":%s,"rxBytes":%d,"ok":%s}\n' \
                    "$e" "$img" "$(elapsed "$t0" "$t1")" $((rx1 - rx0)) "$ok" >> "$f.tmp"
                # Warm pull: the image is present, so this is the no-op cost.
                t0=$(now); "$c" pull "$img" >/dev/null 2>&1; t1=$(now)
                printf '{"engine":"%s","image":"%s","warmSeconds":%s}\n' "$e" "$img" "$(elapsed "$t0" "$t1")" >> "$f.tmp"
            done
        done
        mv "$f.tmp" "$f"
    done
    # Leave every image present for the later phases; record the disk use of each engine.
    for e in tug docker; do for img in "${RUN_IMAGES[@]}" "$IPERF_IMG"; do "$(cli "$e")" pull "$img" >/dev/null 2>&1; done; done
    if [ ! -e "$out/pulls/disk.json" ]; then
        "$BENCH" --engines tug,docker --scenarios disk --pull-images "$(IFS=,; echo "${PULL_IMAGES[*]}")" \
            --json "$out/pulls/disk.json" --tug-cli "$TUG" --tug-root "$TUG_ROOT" >> "$out/harness.log" 2>&1
        { du -sb "$TUG_ROOT" ; du -sb /var/lib/containerd /var/lib/docker; } > "$out/pulls/du.txt" 2>&1
    fi
}

# Each container operation on its own, timed by hyperfine with the setup done in --prepare.
phase_lifecycle() {
    local r e c d
    for (( r = 1; r <= R_X; r++ )); do
        d=$out/lifecycle/$r; [ -e "$d/.done" ] && continue; mkdir -p "$d"
        wait_idle "lifecycle-$r"; log "lifecycle round $r"
        for e in $(order "$r"); do
            c=$(cli "$e"); cleanup
            local rmq="$c rm -f tb-l >/dev/null 2>&1 || true"
            local term="trap 'exit 0' TERM; while :; do sleep 0.05; done"
            hf "$d/version-$e.json"  "$e" "$c version" --warmup 5 --runs 100
            hf "$d/images-$e.json"   "$e" "$c images" --warmup 5 --runs 100
            hf "$d/create-$e.json"   "$e" "$c create --name tb-l $IMG sleep 3600" --warmup 3 --runs 40 --prepare "$rmq"
            hf "$d/start-$e.json"    "$e" "$c start tb-l" --warmup 3 --runs 40 --prepare "$rmq; $c create --name tb-l $IMG sleep 3600 >/dev/null"
            hf "$d/stop-$e.json"     "$e" "$c stop tb-l" --warmup 3 --runs 40 --prepare "$rmq; $c run -d --name tb-l $IMG sh -c \"$term\" >/dev/null; sleep 0.3"
            hf "$d/kill-$e.json"     "$e" "$c kill tb-l" --warmup 3 --runs 40 --prepare "$rmq; $c run -d --name tb-l $IMG sleep 3600 >/dev/null"
            hf "$d/restart-$e.json"  "$e" "$c restart -t 1 tb-l" --warmup 3 --runs 30 --prepare "$rmq; $c run -d --name tb-l $IMG sh -c \"$term\" >/dev/null; sleep 0.3"
            hf "$d/rm-stopped-$e.json" "$e" "$c rm tb-l" --warmup 3 --runs 40 --prepare "$rmq; $c create --name tb-l $IMG true >/dev/null"
            hf "$d/rm-running-$e.json" "$e" "$c rm -f tb-l" --warmup 3 --runs 40 --prepare "$rmq; $c run -d --name tb-l $IMG sleep 3600 >/dev/null"
            hf "$d/run-detach-$e.json" "$e" "$c run -d --name tb-l $IMG sleep 3600" --warmup 3 --runs 40 --prepare "$rmq"
            # Operations on a running container.
            $c rm -f tb-l >/dev/null 2>&1; $c run -d --name tb-l $IMG sh -c 'i=0; while [ $i -lt 1000 ]; do echo line $i; i=$((i+1)); done; sleep 3600' >/dev/null; sleep 1
            hf "$d/exec-$e.json"     "$e" "$c exec tb-l true" --warmup 5 --runs 60
            hf "$d/inspect-$e.json"  "$e" "$c inspect tb-l" --warmup 5 --runs 100
            hf "$d/logs-1k-$e.json"  "$e" "$c logs tb-l" --warmup 5 --runs 100
            hf "$d/logs-tail-$e.json" "$e" "$c logs --tail 10 tb-l" --warmup 5 --runs 100
            hf "$d/stats-$e.json"    "$e" "$c stats --no-stream tb-l" --warmup 2 --runs 20
            hf "$d/ps-1-$e.json"     "$e" "$c ps" --warmup 5 --runs 100
            $c rm -f tb-l >/dev/null 2>&1
            # ps and inspect with 100 containers present.
            for i in $(seq 1 100); do $c run -d --name "tb-p$i" $IMG sleep 3600 >/dev/null; done
            hf "$d/ps-100-$e.json"   "$e" "$c ps" --warmup 5 --runs 100
            hf "$d/ps-a-100-$e.json" "$e" "$c ps -a" --warmup 5 --runs 100
            hf "$d/run-rm-at-100-$e.json" "$e" "$c run --rm $IMG true" --warmup 3 --runs 40
            cleanup
        done
        round_done "$d"
    done
}

# N containers started at once with `run -d`, then removed in one `rm -f`.
phase_burst() {
    local r e c n f t0 t1 t2 up
    mkdir -p "$out/burst"
    for (( r = 1; r <= R_X; r++ )); do
        f=$out/burst/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "burst-$r"; log "burst round $r"
        for n in ${BURST_NS:-10 25 50 100}; do
            for e in $(order "$r"); do
                c=$(cli "$e"); cleanup; sleep 2
                t0=$(now)
                seq 1 "$n" | xargs -P "$n" -I{} "$c" run -d --name tb-b{} "$IMG" sleep 3600 >/dev/null 2>>"$out/burst/errors.log"
                t1=$(now); up=$(running_count "$e")
                # Sequential start of the same number, for comparison.
                "$c" rm -f $(seq -f 'tb-b%g' 1 "$n") >/dev/null 2>&1
                t2=$(now)
                printf '{"engine":"%s","n":%d,"parallelStartS":%s,"running":%d,"rmAllS":%s}\n' \
                    "$e" "$n" "$(elapsed "$t0" "$t1")" "$up" "$(elapsed "$t1" "$t2")" >> "$f.tmp"
                sleep 2
                t0=$(now)
                for i in $(seq 1 "$n"); do "$c" run -d --name "tb-s$i" "$IMG" sleep 3600 >/dev/null 2>>"$out/burst/errors.log"; done
                t1=$(now)
                printf '{"engine":"%s","n":%d,"sequentialStartS":%s}\n' "$e" "$n" "$(elapsed "$t0" "$t1")" >> "$f.tmp"
                cleanup
            done
        done
        mv "$f.tmp" "$f"
    done
}

# run --rm true on images of different sizes and layer counts, to show the cost of preparing a rootfs.
phase_run_images() {
    local r e c d img
    for (( r = 1; r <= R_X; r++ )); do
        d=$out/run-images/$r; [ -e "$d/.done" ] && continue; mkdir -p "$d"
        wait_idle "run-images-$r"; log "run-images round $r"
        for img in "${RUN_IMAGES[@]}"; do
            for e in $(order "$r"); do
                c=$(cli "$e")
                hf "$d/${img//[:\/]/_}-$e.json" "$e" "$c run --rm --network none --entrypoint true $img" --warmup 3 --runs 30
            done
        done
        round_done "$d"
    done
}

# Output streamed through an attached `run`.
phase_stream() {
    local r e c d
    for (( r = 1; r <= R_X; r++ )); do
        d=$out/stream/$r; [ -e "$d/.done" ] && continue; mkdir -p "$d"
        wait_idle "stream-$r"; log "stream round $r"
        for e in $(order "$r"); do
            c=$(cli "$e")
            hf "$d/stdout-256m-$e.json" "$e" "$c run --rm --network none $IMG head -c 268435456 /dev/zero" --warmup 1 --runs 10
            hf "$d/stdout-lines-$e.json" "$e" "$c run --rm --network none $IMG sh -c 'seq 1 200000'" --warmup 1 --runs 10
            hf "$d/stdin-64m-$e.json" "$e" "bash -c 'head -c 67108864 /dev/zero | $c run --rm -i --network none $IMG wc -c'" --warmup 1 --runs 10
        done
        round_done "$d"
    done
}

# Work inside the container. Both engines use namespaces and cgroups, so these should match; a gap
# would point at the rootfs or cgroup setup.
phase_workload() {
    local r e c d
    for (( r = 1; r <= R_X; r++ )); do
        d=$out/workload/$r; [ -e "$d/.done" ] && continue; mkdir -p "$d"
        wait_idle "workload-$r"; log "workload round $r"
        for e in $(order "$r"); do
            c=$(cli "$e")
            hf "$d/cpu-sha256-$e.json" "$e" "$c run --rm --network none $IMG sh -c 'head -c 1073741824 /dev/zero | sha256sum'" --warmup 1 --runs 10
            hf "$d/rootfs-write-$e.json" "$e" "$c run --rm --network none $IMG dd if=/dev/zero of=/big bs=1M count=1024 conv=fsync" --warmup 1 --runs 10
            hf "$d/rootfs-smallfiles-$e.json" "$e" "$c run --rm --network none $IMG sh -c 'cp -a /usr /u1 && cp -a /u1 /u2 && cp -a /u2 /u3 && rm -rf /u1 /u2 /u3'" --warmup 1 --runs 10
            hf "$d/rootfs-read-$e.json" "$e" "$c run --rm --network none node:22-slim sh -c 'tar -cf - /usr /opt 2>/dev/null | wc -c'" --warmup 1 --runs 10
            hf "$d/fork-1000-$e.json" "$e" "$c run --rm --network none $IMG sh -c 'i=0; while [ \$i -lt 1000 ]; do /bin/true; i=\$((i+1)); done'" --warmup 1 --runs 10
        done
        round_done "$d"
    done
}

# Whole-machine CPU time spent per container run (client, daemons, shims and kernel), and the
# daemons' own share.
proc_cpu_ticks() { local p s=0; for p in $(pgrep -x "$1"); do s=$(( s + $(awk '{print $14 + $15}' "/proc/$p/stat" 2>/dev/null || echo 0) )); done; echo $s; }
daemon_ticks() { if [ "$1" = tug ]; then proc_cpu_ticks tugd; else echo $(( $(proc_cpu_ticks dockerd) + $(proc_cpu_ticks containerd) )); fi; }
phase_cpu() {
    local r e c f n=100 b0 b1 d0 d1 t0 t1 tot0 tot1 idle0 idle1 net
    mkdir -p "$out/cpu"
    for (( r = 1; r <= R_X; r++ )); do
        f=$out/cpu/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "cpu-$r"; log "cpu round $r"
        for net in none bridge; do
            for e in $(order "$r"); do
                c=$(cli "$e"); sleep 3
                read -r tot0 idle0 < <(cpu_jiffies); d0=$(daemon_ticks "$e"); t0=$(now)
                for i in $(seq 1 $n); do "$c" run --rm --network $net "$IMG" true >/dev/null; done
                t1=$(now); sleep 1; read -r tot1 idle1 < <(cpu_jiffies); d1=$(daemon_ticks "$e")
                printf '{"engine":"%s","net":"%s","runs":%d,"wallS":%s,"busyCpuS":%s,"daemonCpuS":%s}\n' "$e" "$net" $n \
                    "$(elapsed "$t0" "$t1")" "$(awk -v a=$(( (tot1-idle1) - (tot0-idle0) )) -v h="$(getconf CLK_TCK)" 'BEGIN{print a/h}')" \
                    "$(awk -v a=$((d1 - d0)) -v h="$(getconf CLK_TCK)" 'BEGIN{print a/h}')" >> "$f.tmp"
            done
        done
        # Idle CPU: daemons with 50 sleeping containers, over 60 s.
        for e in $(order "$r"); do
            c=$(cli "$e"); cleanup
            for i in $(seq 1 50); do "$c" run -d --name "tb-i$i" "$IMG" sleep 3600 >/dev/null; done
            sleep 5; d0=$(daemon_ticks "$e"); sleep 60; d1=$(daemon_ticks "$e")
            printf '{"engine":"%s","idle50DaemonCpuS60":%s}\n' "$e" "$(awk -v a=$((d1 - d0)) -v h="$(getconf CLK_TCK)" 'BEGIN{print a/h}')" >> "$f.tmp"
            cleanup
        done
        mv "$f.tmp" "$f"
    done
}

# Data path: iperf3 to a container over the bridge and through a published port, and HTTP through
# a published port with wrk.
phase_network() {
    local r e c f ip target port dir
    mkdir -p "$out/network"
    for (( r = 1; r <= R_NET; r++ )); do
        f=$out/network/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "network-$r"; log "network round $r"
        for e in $(order "$r"); do
            c=$(cli "$e"); cleanup
            "$c" run -d --name tb-iperf -p 5201:5201 "$IPERF_IMG" -s >/dev/null; sleep 2
            ip=$(container_ip "$e" tb-iperf)
            for target in "bridge:$ip" "published-loopback:127.0.0.1" "published-hostip:$HOST_IP"; do
                for dir in up down; do
                    local rev=""; [ $dir = down ] && rev=-R
                    local bps
                    bps=$(iperf3 -c "${target#*:}" -t 10 -O 1 $rev -J 2>/dev/null | jq '.end.sum_received.bits_per_second // empty')
                    printf '{"engine":"%s","test":"iperf3","path":"%s","dir":"%s","gbps":%s}\n' "$e" "${target%%:*}" "$dir" \
                        "$(awk -v b="${bps:-0}" 'BEGIN{printf "%.3f", b/1e9}')" >> "$f.tmp"
                    sleep 1
                done
            done
            "$c" rm -f tb-iperf >/dev/null
            "$c" run -d --name tb-web -p 8080:80 nginx:latest >/dev/null
            until curl -sf -o /dev/null http://127.0.0.1:8080/; do sleep 0.1; done
            ip=$(container_ip "$e" tb-web)
            for target in "bridge:$ip:80" "published-loopback:127.0.0.1:8080" "published-hostip:$HOST_IP:8080"; do
                local w rps p50 p99
                wrk -t2 -c50 -d5s "http://${target#*:}/" >/dev/null 2>&1   # warm-up
                w=$(wrk -t2 -c50 -d15s --latency "http://${target#*:}/" 2>&1)
                rps=$(awk '/Requests\/sec/{print $2}' <<<"$w")
                p50=$(awk '$1=="50%"{print $2}' <<<"$w"); p99=$(awk '$1=="99%"{print $2}' <<<"$w")
                printf '{"engine":"%s","test":"wrk","path":"%s","rps":%s,"p50":"%s","p99":"%s"}\n' "$e" "${target%%:*}" "${rps:-0}" "$p50" "$p99" >> "$f.tmp"
                sleep 1
            done
            # Connection setup cost: one new TCP connection and request per curl.
            local t0 t1
            t0=$(now); for i in $(seq 1 500); do curl -s -o /dev/null http://127.0.0.1:8080/; done; t1=$(now)
            printf '{"engine":"%s","test":"curl500","path":"published-loopback","seconds":%s}\n' "$e" "$(elapsed "$t0" "$t1")" >> "$f.tmp"
            "$c" rm -f tb-web >/dev/null
        done
        mv "$f.tmp" "$f"
    done
}

# Time from `run -d -p` to the first HTTP 200 from nginx, the usual "is my service up" wait.
phase_ready() {
    local r e c f t0 t1 i
    mkdir -p "$out/ready"
    for (( r = 1; r <= R_X; r++ )); do
        f=$out/ready/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "ready-$r"; log "ready round $r"
        for e in $(order "$r"); do
            c=$(cli "$e"); cleanup
            for i in $(seq 1 15); do
                t0=$(now)
                "$c" run -d --name tb-ready -p 8081:80 nginx:latest >/dev/null
                until curl -sf -o /dev/null --max-time 1 http://127.0.0.1:8081/; do sleep 0.002; done
                t1=$(now)
                printf '{"engine":"%s","readyS":%s}\n' "$e" "$(elapsed "$t0" "$t1")" >> "$f.tmp"
                "$c" rm -f tb-ready >/dev/null; sleep 0.5
            done
        done
        mv "$f.tmp" "$f"
    done
}

# Polls CLI version until it answers, for at most 60 s.
wait_answer() {
    local deadline=$(( $(date +%s) + 60 ))
    until "$1" version >/dev/null 2>&1; do
        (( $(date +%s) < deadline )) || { log "$1 did not answer within 60 s"; return 1; }
        sleep 0.005
    done
}

# Daemon start: from `systemctl start` to the first successful `version`, with no containers.
# Docker's unit allows 3 starts a minute, so the failure counters are reset before each start.
phase_restart() {
    local r e f t0 t1 i
    mkdir -p "$out/restart"
    for (( r = 1; r <= R_X; r++ )); do
        f=$out/restart/round-$r.jsonl; [ -e "$f" ] && continue
        wait_idle "restart-$r"; log "restart round $r"
        cleanup
        for e in $(order "$r"); do
            for i in 1 2 3 4 5; do
                if [ "$e" = tug ]; then
                    systemctl stop tugd; systemctl reset-failed tugd 2>/dev/null; sleep 1
                    t0=$(now); systemctl start tugd
                    wait_answer "$TUG" || continue; t1=$(now)
                    printf '{"engine":"tug","what":"tugd","startS":%s}\n' "$(elapsed "$t0" "$t1")" >> "$f.tmp"
                else
                    systemctl stop docker.socket docker; systemctl reset-failed docker docker.socket 2>/dev/null; sleep 2
                    t0=$(now); systemctl start docker
                    wait_answer "$DOCKER" || continue; t1=$(now)
                    printf '{"engine":"docker","what":"dockerd","startS":%s}\n' "$(elapsed "$t0" "$t1")" >> "$f.tmp"
                    systemctl stop docker.socket docker containerd; systemctl reset-failed docker docker.socket containerd 2>/dev/null; sleep 2
                    t0=$(now); systemctl start containerd docker
                    wait_answer "$DOCKER" || continue; t1=$(now)
                    printf '{"engine":"docker","what":"containerd+dockerd","startS":%s}\n' "$(elapsed "$t0" "$t1")" >> "$f.tmp"
                fi
                # First container after a fresh start.
                local c; c=$(cli "$e")
                t0=$(now); "$c" run --rm --network none "$IMG" true >/dev/null; t1=$(now)
                printf '{"engine":"%s","firstRunS":%s}\n' "$e" "$(elapsed "$t0" "$t1")" >> "$f.tmp"
            done
        done
        mv "$f.tmp" "$f"
    done
    systemctl reset-failed docker docker.socket containerd tugd 2>/dev/null
    systemctl start containerd docker.socket docker tugd >/dev/null 2>&1 || true
}

# Memory per container at other counts, and the daemons' memory after the whole suite has run.
phase_scale() {
    local r n e1 e2 f
    mkdir -p "$out/scale"
    for n in ${SCALE_NS:-10 100 200}; do
        for (( r = 1; r <= R_X; r++ )); do
            f=$out/scale/memory-$n-$r.json; [ -e "$f" ] && continue
            read -r e1 e2 < <(order "$r"); cleanup
            wait_idle "scale-$n-$r"; log "memory with $n containers, round $r"
            "$BENCH" --engines "$e1,$e2" --scenarios per-container --containers "$n" --json "$f" --tug-cli "$TUG" --tug-root "$TUG_ROOT" \
                >> "$out/harness.log" 2>&1 || log "scale $n round $r failed"
        done
    done
}

phase_final() {
    [ -e "$out/final-idle.json" ] && return 0
    cleanup; sleep 5; log "idle memory after the suite"
    "$BENCH" --engines tug,docker --scenarios idle --json "$out/final-idle.json" --tug-cli "$TUG" --tug-root "$TUG_ROOT" >> "$out/harness.log" 2>&1
    # And after a fresh restart of every daemon.
    systemctl reset-failed docker docker.socket containerd tugd 2>/dev/null
    systemctl restart tugd; systemctl restart containerd docker; sleep 15
    "$TUG" version >/dev/null; "$DOCKER" version >/dev/null
    "$BENCH" --engines tug,docker --scenarios idle --json "$out/fresh-idle.json" --tug-cli "$TUG" --tug-root "$TUG_ROOT" >> "$out/harness.log" 2>&1
}

phases=("$@")
[ ${#phases[@]} -gt 0 ] || phases=(env harness pulls lifecycle burst run-images stream workload cpu network ready restart scale final)
trap 'cleanup; log "interrupted"; exit 130' INT TERM
log "suite start: ${phases[*]}"
for p in "${phases[@]}"; do
    "phase_${p//-/_}"
done
cleanup
log "suite done"
