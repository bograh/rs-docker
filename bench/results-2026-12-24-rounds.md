# tug vs Docker in alternating rounds, 2026-12-24

> **Superseded** by [the 2026-12-28 results](results-2026-12-28.md), from a cloud VM with a fuller suite. These laptop figures stay as a record.

These results replace [the first single run](results-2026-12-24.md), which was taken on a busy machine and overstated tug's advantage.

**Machine:** Intel Core i7-10510U (8 threads), 15.5 GiB, Ubuntu 24.04.3 on WSL2 (kernel 6.18.58.1). Docker 29.1.3 (containerd 2.2.1, runc 1.3.4). tug 0.1.0.

Each cell is the median across rounds, with the lowest and highest round in brackets. Startup rows time `run --rm alpine true` through each engine's CLI.

| Measurement | tug | Docker | tug advantage |
|---|---:|---:|---:|
| Bridge network, median | 112 ms (103 ms to 129 ms) | 366 ms (350 ms to 404 ms) | 3.2× |
| Bridge network, 95th percentile | 140 ms (133 ms to 206 ms) | 529 ms (404 ms to 546 ms) | varies between runs |
| No network, median | 53 ms (50 ms to 61 ms) | 276 ms (273 ms to 283 ms) | 5.1× |
| No network, 95th percentile | 79 ms (71 ms to 82 ms) | 337 ms (295 ms to 511 ms) | varies between runs |
| Memory: Daemon, idle | 10.0 MiB (9.34 MiB to 10.2 MiB) | 175 MiB (159 MiB to 178 MiB) | 17× |
| Memory: Engine, per running container | 1.28 MiB (1.28 MiB to 1.30 MiB) | 11.2 MiB (11.2 MiB to 11.3 MiB) | 8.7× |
| Memory: Of which: shim process | 1.28 MiB (1.28 MiB to 1.29 MiB) | 10.7 MiB (10.7 MiB to 10.7 MiB) | 8.3× |
| Remove 50 running containers | 3.42 s (3.12 s to 3.45 s) | 4.47 s (4.20 s to 4.53 s) | 1.3× |
| Read 64 MiB of logs | 158 MiB/s (83.3 MiB/s to 167 MiB/s) | 65.9 MiB/s (56.0 MiB/s to 68.3 MiB/s) | varies between runs |
| Pull nginx:latest | 20.7 s (18.9 s to 21.7 s) | 17.4 s (14.9 s to 17.8 s) | Docker faster |
| Pull python:3-slim | 5.74 s (4.91 s to 7.87 s) | 9.24 s (8.36 s to 11.5 s) | varies between runs |

## Method

- **Rounds:** 5 for startup and logs (30 timed runs per engine and network mode in each), 3 for memory (50 containers) and 3 for pulls. Raw data is in [runs/2026-12-24](runs/2026-12-24).
- **Order:** odd rounds measured tug first, even rounds Docker first.
- **Quiet machine:** a round starts only if the CPU was at least 85% idle over the previous 10 seconds. Three attempts were turned away by this check and retried. No completed round was dropped or repeated.
- **Fresh daemons:** Docker, containerd and tugd were restarted before the first memory round, with no other containers running. The later memory rounds show the daemons after they had run containers.
- **Advantage:** the ratio of the medians, rounded down. It is left out when either engine's highest round is more than 1.5 times its lowest.

Run a round with [run-rounds.sh](run-rounds.sh).

## Against the v1 targets

- **Startup at least 5× faster than Docker: missed** with the default bridge network (3.2×), met without a network (5.1×).
- **Idle daemon under 10 MB: narrowly missed**, at 10.0 MiB (10.5 MB).
- **Shim under 1 MB per container: missed**, at 1.28 MiB.
- **Pulls no slower than Docker: mixed.** Docker was faster for `nginx`. The network dominates pull times.

## Limits

- This is one WSL2 laptop. Bare metal will give different numbers.
- Client startup is part of every timing.
- Image sizes are left out, because tug reports unpacked size and Docker reports compressed size.
