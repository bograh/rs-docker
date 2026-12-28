# Run 2026-12-28

The output of `bench/suite/thorough.sh` on a 4-vCPU KVM virtual machine. [results-2026-12-28.md](../../results-2026-12-28.md) gives the findings and method. `summary.md` and `summary.json` come from `bench/suite/summarize.py`.

The run was done in two sittings on the same machine and daemons, because the machine's time ran out once:

- **02:37 to 03:15 UTC:** startup and logs, memory at 50 containers, pulls, commands, many containers, startup by image, streaming, and work inside the container rounds 1 and 2.
  - At the end, round 1 of `ready/` and `restart/`, with the idle check off. The machine was 99% idle.
  - Then `final-idle.json` and `fresh-idle.json`.
- **03:32 to 04:18 UTC:** CPU, network, memory at 10, 100 and 200 containers (`scale/`), work inside the container round 3, and rounds 2 and 3 of ready time and daemon start.

Other notes:

- `pulls/du.txt` and `pulls/disk.json` come from a check of the suite on the same machine and build, run shortly before. Docker Hub's rate limit stopped the main run from downloading the images again to measure them.
- `final-idle.json` was measured just after the daemon-start rounds had restarted both daemons, so the summary leaves it out.
- `session.txt` is the CLI session recorded on 2026-12-24 for the website.
