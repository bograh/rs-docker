# Memory rounds only, 2026-12-26 (incomplete)

Three memory rounds of tug at `d1e23c6` against Docker 29.1.3, on the machine and with the method of [the 2026-12-24 rounds](../../results-2026-12-24-rounds.md). The run was stopped before any startup, log or pull round completed, so it is kept out of `bench/runs/`, which the website reads, and does not replace the published results.

Each cell is the median of 3 rounds, with the lowest and highest in brackets.

| Measurement | tug | Docker |
|---|---:|---:|
| Daemon, idle | 10.6 MiB (9.45 to 10.8) | 178 MiB (157 to 179) |
| Engine, per running container | 1.28 MiB (1.28 to 1.29) | 11.2 MiB (11.1 to 11.3) |
| Remove 50 running containers | 1.83 s (0.80 to 3.06) | 5.77 s (4.53 to 5.80) |

- Removal time varied almost fourfold between tug's rounds, so it supports no exact ratio.
- Other programs used 0 to 3% of the CPU during these rounds.
- Two attempts at the first startup round were discarded, unread, because other programs used 57% and 65% of the CPU. The limit, 10%, was set before the run.
- In round 3 the untimed `alpine` pull before the scenario failed on the network; tug used the copy it already had.
