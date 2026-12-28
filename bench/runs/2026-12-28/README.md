# Run 2026-12-28

The output of `bench/suite/thorough.sh` on a 4-vCPU KVM virtual machine. [results-2026-12-28.md](../../results-2026-12-28.md) gives the findings and method. `summary.md` and `summary.json` come from `bench/suite/summarize.py`.

The main run was stopped when the time on the machine ran out, so it differs from a complete run:

- `workload/` has 2 rounds instead of 3.
- `ready/` and `restart/` have one round each, run at the end with the idle check off. The machine was 99% idle.
- `cpu/`, `network/`, `pulls/du.txt` and `pulls/disk.json` come from a check of the suite on the same machine and build, run shortly before the main run. Their lines in `conditions.jsonl` are the last two.
- `scale/` was not reached.
- `final-idle.json` was measured just after the daemon-start rounds had restarted both daemons, so the summary leaves it out.
- `session.txt` is the CLI session recorded on 2026-12-24 for the website.
