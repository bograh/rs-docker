#!/usr/bin/env python3
"""Summarize a thorough.sh run: OUT_DIR/summary.json and OUT_DIR/summary.md.

Usage: summarize.py OUT_DIR

Each row gives, per engine, the median across rounds and the lowest and highest round. Hyperfine
rows use each round's median, and also pool every timed run for a 95th percentile.
"""
import glob
import json
import os
import re
import statistics
import sys
from collections import defaultdict

ENGINES = ("tug", "docker")


def files(pattern):
    """Matching paths in round order: latency-2 before latency-10."""
    return sorted(glob.glob(pattern), key=lambda p: [int(x) if x.isdigit() else x for x in re.split(r"(\d+)", p)])


def load(path):
    with open(path) as f:
        return json.load(f)


def jsonl(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def round_of(path):
    m = re.search(r"(\d+)(?:\.jsonl?)?$", os.path.splitext(path)[0]) or re.search(r"/(\d+)/", path)
    return int(m.group(1)) if m else 0


def pct(values, p):
    s = sorted(values)
    if not s:
        return None
    k = (len(s) - 1) * p / 100
    lo, hi = int(k), min(int(k) + 1, len(s) - 1)
    return s[lo] + (s[hi] - s[lo]) * (k - lo)


class Table:
    def __init__(self):
        self.sections = {}  # section -> {metric -> row}

    def add(self, section, metric, unit, engine, value, better="lower", note=None):
        if value is None:
            return
        rows = self.sections.setdefault(section, {})
        row = rows.setdefault(metric, {"metric": metric, "unit": unit, "better": better, "rounds": defaultdict(list)})
        row["rounds"][engine].append(value)
        if note:
            row["note"] = note

    def add_pooled(self, section, metric, engine, samples):
        row = self.sections[section][metric]
        row.setdefault("pooled", defaultdict(list))[engine].extend(samples)

    def finish(self):
        out = []
        for section, rows in self.sections.items():
            done = []
            for row in rows.values():
                r = {"metric": row["metric"], "unit": row["unit"], "better": row["better"]}
                if "note" in row:
                    r["note"] = row["note"]
                for e in ENGINES:
                    vals = row["rounds"].get(e, [])
                    if vals:
                        r[e] = {"median": statistics.median(vals), "min": min(vals), "max": max(vals), "rounds": len(vals), "values": vals}
                        pooled = row.get("pooled", {}).get(e)
                        if pooled:
                            r[e]["p95"] = pct(pooled, 95)
                            r[e]["samples"] = len(pooled)
                t, d = r.get("tug"), r.get("docker")
                if t and d and t["median"] and d["median"] and row["better"] in ("lower", "higher"):
                    ratio = d["median"] / t["median"] if row["better"] == "lower" else t["median"] / d["median"]
                    r["tugAdvantage"] = ratio
                    # Rounds overlap: the ranges of the two engines intersect.
                    r["overlap"] = not (t["max"] < d["min"] or d["max"] < t["min"])
                done.append(r)
            out.append({"section": section, "rows": done})
        return out


def harness(t, out):
    for f in files(f"{out}/harness/*.json"):
        for row in load(f):
            sec = {"run": "Startup (tug-bench, 30 runs a round)", "logs": "Logs (tug-bench)",
                   "idle": "Memory (tug-bench, 50 containers)", "per-container": "Memory (tug-bench, 50 containers)"}[row["scenario"]]
            better = "higher" if row["unit"] == "MiB/s" else ("info" if row["metric"] in ("daemon processes", "bytes read") else "lower")
            for e, v in row["values"].items():
                t.add(sec, row["metric"], row["unit"], e, v, better)
    for f in files(f"{out}/scale/memory-*-*.json"):
        n = re.search(r"memory-(\d+)-", f).group(1)
        for row in load(f):
            for e, v in row["values"].items():
                metric = row["metric"] if row["metric"].startswith("rm -f") else f"{row['metric']}, {n} containers"
                t.add("Memory at other container counts", metric, row["unit"], e, v)
    # final-idle.json is left out: the daemon start rounds just before it restart both daemons.
    for name, label in (("fresh-idle", "after restarting the daemons"),):
        p = f"{out}/{name}.json"
        if os.path.exists(p):
            for row in load(p):
                if row["metric"] == "daemon RSS":
                    for e, v in row["values"].items():
                        t.add("Idle daemon memory", f"daemon RSS, {label}", "MiB", e, v)


def pulls(t, out):
    for f in files(f"{out}/pulls/round-*.jsonl"):
        cold_ok = {}
        for r in jsonl(f):
            if "seconds" in r:
                cold_ok[(r["engine"], r["image"])] = r.get("ok", False)
            if "seconds" in r and r.get("ok"):
                t.add("Image pulls (cold, network-bound)", f"pull {r['image']}", "s", r["engine"], r["seconds"])
                t.add("Image pulls (cold, network-bound)", f"downloaded for {r['image']}", "MB", r["engine"], r["rxBytes"] / 1e6, "info")
            # A warm pull right after a failed cold one fails at once; it measures nothing.
            if "warmSeconds" in r and cold_ok.get((r["engine"], r["image"])):
                t.add("Image pulls (already present)", f"pull {r['image']} again", "ms", r["engine"], r["warmSeconds"] * 1000)
    p = f"{out}/pulls/disk.json"
    if os.path.exists(p):
        for row in load(p):
            if row["metric"] == "storage root":
                continue  # Docker 29 keeps images under /var/lib/containerd, which this misses; see du.txt
            for e, v in row["values"].items():
                t.add("Disk use", f"{row['metric']} (as each engine reports it)", row["unit"], e, v, "info")
    p = f"{out}/pulls/du.txt"
    if os.path.exists(p):
        du = {}
        for line in open(p):
            parts = line.split()
            if len(parts) == 2 and parts[0].isdigit():
                du[parts[1]] = int(parts[0])
        tug = sum(v for k, v in du.items() if "tug" in k)
        docker = sum(v for k, v in du.items() if "containerd" in k or "docker" in k)
        label = "storage on disk, the same 6 images (du)"
        t.add("Disk use", label, "MiB", "tug", tug / 2**20, "lower")
        t.add("Disk use", label, "MiB", "docker", docker / 2**20, "lower")


HF_SECTIONS = {
    "lifecycle": "Container and CLI operations (hyperfine)",
    "run-images": "run --rm by image (hyperfine, no network)",
    "stream": "Streaming through an attached run (hyperfine)",
    "workload": "Work inside the container (hyperfine, includes startup)",
}
HF_LABELS = {
    "version": "version", "images": "images", "create": "create", "start": "start", "stop": "stop (container exits on SIGTERM)",
    "kill": "kill", "restart": "restart -t 1", "rm-stopped": "rm a stopped container", "rm-running": "rm -f a running container",
    "run-detach": "run -d", "exec": "exec true", "inspect": "inspect", "logs-1k": "logs (1,000 lines)", "logs-tail": "logs --tail 10",
    "stats": "stats --no-stream", "ps-1": "ps, 1 container", "ps-100": "ps, 100 containers", "ps-a-100": "ps -a, 100 containers",
    "run-rm-at-100": "run --rm true with 100 containers running",
    "stdout-256m": "256 MiB to stdout", "stdout-lines": "200,000 lines to stdout", "stdin-64m": "64 MiB through stdin",
    "cpu-sha256": "SHA-256 of 1 GiB", "rootfs-write": "write 1 GiB to the rootfs (fsync)", "rootfs-smallfiles": "copy /usr 3 times in the rootfs",
    "rootfs-read": "read node:22-slim's /usr and /opt", "fork-1000": "1,000 process spawns",
}


def hyperfine(t, out):
    for kind, sec in HF_SECTIONS.items():
        for f in files(f"{out}/{kind}/*/*.json"):
            base = os.path.basename(f)[:-5]
            name, engine = base.rsplit("-", 1)
            res = load(f)["results"][0]
            label = HF_LABELS.get(name, name.replace("_", ":"))
            if kind == "run-images":
                label = f"run --rm {name.replace('_latest', ':latest').replace('_3-slim', ':3-slim').replace('_22-slim', ':22-slim')}"
            t.add(sec, label, "ms", engine, res["median"] * 1000)
            t.add_pooled(sec, label, engine, [x * 1000 for x in res["times"]])


def burst(t, out):
    for f in files(f"{out}/burst/round-*.jsonl"):
        for r in jsonl(f):
            sec = "Many containers at once"
            if "parallelStartS" in r:
                t.add(sec, f"start {r['n']} in parallel (run -d)", "s", r["engine"], r["parallelStartS"])
                t.add(sec, f"rm -f {r['n']} in one command", "s", r["engine"], r["rmAllS"])
                if r["running"] != r["n"]:
                    t.add(sec, f"containers missing after parallel start of {r['n']}", "", r["engine"], r["n"] - r["running"], "info")
            if "sequentialStartS" in r:
                t.add(sec, f"start {r['n']} one after another (run -d)", "s", r["engine"], r["sequentialStartS"])


def cpu(t, out):
    for f in files(f"{out}/cpu/round-*.jsonl"):
        for r in jsonl(f):
            sec = "CPU cost"
            if "runs" in r:
                n, net = r["runs"], r["net"]
                nets = {"none": "no network", "bridge": "bridge network"}
                t.add(sec, f"machine CPU per run --rm ({nets[net]})", "ms", r["engine"], r["busyCpuS"] / n * 1000)
                t.add(sec, f"daemon CPU per run --rm ({nets[net]})", "ms", r["engine"], r["daemonCpuS"] / n * 1000)
                t.add(sec, f"wall time per run --rm, 100 in a row ({nets[net]})", "ms", r["engine"], r["wallS"] / n * 1000)
            if "idle50DaemonCpuS60" in r:
                t.add(sec, "daemon CPU over 60 s with 50 idle containers", "ms", r["engine"], r["idle50DaemonCpuS60"] * 1000)


def wrk_ms(s):
    m = re.match(r"([\d.]+)(us|ms|s)$", s or "")
    if not m:
        return None
    return float(m.group(1)) * {"us": 0.001, "ms": 1, "s": 1000}[m.group(2)]


def network(t, out):
    paths = {"bridge": "to the container's IP", "published-loopback": "published port on 127.0.0.1", "published-hostip": "published port on the host IP"}
    for f in files(f"{out}/network/round-*.jsonl"):
        for r in jsonl(f):
            p = paths.get(r.get("path"), r.get("path"))
            if r["test"] == "iperf3":
                d = "host to container" if r["dir"] == "up" else "container to host"
                t.add("Network throughput (iperf3, 10 s)", f"{d}, {p}", "Gbit/s", r["engine"], r["gbps"] or None, "higher")
            elif r["test"] == "wrk":
                sec = "HTTP to nginx (wrk, 2 threads, 50 connections, 15 s)"
                t.add(sec, f"requests a second, {p}", "req/s", r["engine"], float(r["rps"]) or None, "higher")
                t.add(sec, f"median latency, {p}", "ms", r["engine"], wrk_ms(r["p50"]))
                t.add(sec, f"99th percentile latency, {p}", "ms", r["engine"], wrk_ms(r["p99"]))
            elif r["test"] == "curl500":
                t.add("HTTP to nginx (wrk, 2 threads, 50 connections, 15 s)", "500 sequential curl requests, new connection each", "s", r["engine"], r["seconds"])


def ready(t, out):
    sec = "Service ready time"
    for f in files(f"{out}/ready/round-*.jsonl"):
        by = defaultdict(list)
        for r in jsonl(f):
            by[r["engine"]].append(r["readyS"] * 1000)
        for e, v in by.items():
            t.add(sec, "run -d -p nginx until the first HTTP 200", "ms", e, statistics.median(v))
            t.add_pooled(sec, "run -d -p nginx until the first HTTP 200", e, v)


def restart(t, out):
    sec = "Daemon start"
    for f in files(f"{out}/restart/round-*.jsonl"):
        by = defaultdict(list)
        for r in jsonl(f):
            if "startS" in r:
                # tugd is the whole engine: compare it with dockerd alone and with containerd too.
                names = {"tugd": ["daemon start until the CLI answers", "daemon start, Docker including containerd"],
                         "dockerd": ["daemon start until the CLI answers"],
                         "containerd+dockerd": ["daemon start, Docker including containerd"]}[r["what"]]
                for name in names:
                    by[(r["engine"], name)].append(r["startS"] * 1000)
            if "firstRunS" in r:
                by[(r["engine"], "first run --rm after a start")].append(r["firstRunS"] * 1000)
        for (e, m), v in by.items():
            t.add(sec, m, "ms", e, statistics.median(v))
            t.add_pooled(sec, m, e, v)


def fmt(v, unit):
    if v is None:
        return "n/a"
    a = abs(v)
    s = f"{v:.0f}" if a >= 100 else f"{v:.1f}" if a >= 10 else f"{v:.2f}" if a >= 1 else f"{v:.3f}"
    return f"{s} {unit}".strip()


def markdown(sections):
    lines = []
    for s in sections:
        lines += [f"## {s['section']}", "", "| Measurement | tug | Docker | tug advantage |", "|---|---:|---:|---:|"]
        for r in s["rows"]:
            cells = []
            for e in ENGINES:
                x = r.get(e)
                if not x:
                    cells.append("n/a")
                    continue
                c = fmt(x["median"], r["unit"])
                if x["rounds"] > 1:
                    c += f" ({fmt(x['min'], '')}–{fmt(x['max'], '')})"
                cells.append(c)
            adv = r.get("tugAdvantage")
            if adv is None:
                a = ""
            elif adv >= 1:
                a = f"{adv:.2f}×" if adv < 10 else f"{adv:.0f}×"
            else:
                a = f"Docker {1 / adv:.2f}×"
            if adv is not None and r.get("overlap"):
                a += " (ranges overlap)"
            lines.append(f"| {r['metric']} | {cells[0]} | {cells[1]} | {a} |")
        lines.append("")
    return "\n".join(lines)


def main():
    out = sys.argv[1]
    t = Table()
    for step in (harness, pulls, hyperfine, burst, cpu, network, ready, restart):
        try:
            step(t, out)
        except Exception as exc:  # one broken file must not lose the rest
            print(f"warning: {step.__name__}: {exc!r}", file=sys.stderr)
    sections = t.finish()
    with open(f"{out}/summary.json", "w") as f:
        json.dump(sections, f, indent=1)
    with open(f"{out}/summary.md", "w") as f:
        f.write(markdown(sections))
    print(markdown(sections))


if __name__ == "__main__":
    main()
