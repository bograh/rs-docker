# Docker baseline smoke run (2026-12-24)

This is a harness validation run on the development machine (WSL2, kernel 6.18, Docker 29.1.3,
containerd 2.2.1, runc 1.3.4). It used reduced counts (`--runs 10 --containers 5`), so these are not
publication numbers. rsd was not measured because `rsdd` needs root and no sudo session was
available.

    rsd-bench --engines docker --scenarios run,idle,per-container,logs --runs 10 --containers 5

| Scenario | Metric | docker |
|---|---|---:|
| run | run --rm true (bridge net) p50 (ms) | 666.11 |
| run | run --rm true (bridge net) p95 (ms) | 911.92 |
| run | run --rm true (bridge net) mean (ms) | 705.65 |
| run | run --rm true (no net) p50 (ms) | 463.55 |
| run | run --rm true (no net) p95 (ms) | 494.47 |
| run | run --rm true (no net) mean (ms) | 459.64 |
| idle | daemon RSS (MiB) | 231.25 |
| idle | daemon processes | 2 |
| per-container | engine RSS per container (KiB) | 11759.2 |
| per-container | shim RSS (mean) (KiB) | 10935.2 |
| per-container | rm -f 5 containers (s) | 0.61 |
| logs | logs read 64 MiB (MiB/s) | 38.24 |
| logs | bytes read | 67174464 |
