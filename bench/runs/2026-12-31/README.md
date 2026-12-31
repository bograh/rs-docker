# Run 2026-12-31

A partial re-run of `bench/suite/thorough.sh`, with the phases `env harness cpu final`, on the same kind of 4-vCPU KVM virtual machine as [2026-12-28](../2026-12-28/README.md). It checks two fixes made after that run. [results-2026-12-31.md](../../results-2026-12-31.md) gives the findings and method. `summary.md` and `summary.json` come from `bench/suite/summarize.py`.

- tugd ran with `TUGD_LOG_MAX_SIZE=0`, set in a systemd drop-in, so that it kept whole logs like Docker's `json-file` default. Without it, tug rotates container logs at 10m × 5.
- The suite ran in one sitting, from 13:09 to 13:29 UTC.
- No daemon-start rounds ran before the final phase, so `final-idle.json` is the daemons' memory after the suite, with no containers. `fresh-idle.json` is after restarting both daemons.
- `meta.json` marks the run as partial. The website's data script uses it for a separate re-run section and keeps the 2026-12-28 run as the main data.
