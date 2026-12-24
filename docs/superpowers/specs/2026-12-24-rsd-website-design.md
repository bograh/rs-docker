# rsd Website: Design

**Date:** 2026-12-24
**Status:** Built

## Goal

A static Astro site in `web/` that explains what rsd is, gets someone from clone to a first container, and shows an honest, reproducible comparison with Docker. It covers v1 as it exists today. The TUI, `build` and the desktop app appear only as roadmap items.

## Decisions

| Question | Decision |
|---|---|
| Pages | `/`, `/docs`, `/docs/benchmarks`, and a 404 |
| Stack | Plain Astro 7, no UI framework, no Starlight. Three content pages don't need a docs framework. |
| Hosting | Vercel, deployed by the user from `web/`. Static output, no adapter. |
| Benchmarks | Re-measured before publishing (see below) |
| Client JavaScript | Only the hero replay and copy buttons. Every page works without it. |

`web/` must be self-contained. `cd web && vercel` uploads only that directory, so the build never reads files outside it. Benchmark and CLI data are generated from the repo by scripts run locally, and the output is committed under `web/src/data/`.

## Why the benchmarks are re-run

The current numbers are not safe to put on a public page:

1. Docker's `run --rm` p50 was 666 ms in a 10-run test and 1844 ms in the 100-run test, on the same machine on the same day. rsd was measured once, at 304 ms. The advantage is therefore somewhere between about 2× and 6×.
2. The harness runs all rsd samples and then all Docker samples, so a slow period on the machine affects one engine only.
3. The load average was about 20 on 8 threads when this was written.
4. Docker's 234 MiB "idle" figure was taken from a long-running daemon that was serving the user's dev containers. rsdd was fresh and had none.

The new protocol uses several short rounds, alternates which engine goes first, checks that the machine is quiet, and publishes the median and range across rounds. The rules are fixed before measuring, and every round is committed, including unfavourable ones.

### Claim rules

- **Ratio:** computed from the medians across rounds, and rounded down (one decimal below 10×, whole numbers above).
- **Stable:** a metric is stable when max/min across rounds is at most 1.5 for both engines. Only stable metrics may show a multiplier. Others show both ranges and the words "varies between runs".
- **Pull:** never a headline, because the network dominates it.
- **Image size:** not charted. rsd reports unpacked size and Docker reports compressed size.
- **Missed targets are stated.** If idle RSS is over the spec's 10 MB, or shim RSS is over 1 MB, the page says so.

## Content

**Landing (`/`)**
1. Hero: one sentence on what rsd is, the install command, a link to the docs, and the startup race.
2. Measured results: startup, idle memory and memory per container, with the machine named and a link to the benchmarks page.
3. A real terminal session: pull, run, ps, logs, exec.
4. How it works: CLI, daemon, shim, container. Containers outlive daemon restarts.
5. What it doesn't do yet: no seccomp, no user namespaces, root daemon, Linux only, no `build`. This is on the landing page, not buried in the docs.
6. Roadmap and footer.

**Docs (`/docs`)**: requirements, install, first container, networking, configuration, CLI reference (generated from `rsd --help`), architecture, security status, troubleshooting, limitations. Sticky table of contents.

**Benchmarks (`/docs/benchmarks`)**: summary, a chart and table per scenario, method, machine and conditions, how to reproduce, what isn't comparable, and links to the raw rounds.

## Visual direction

The subject is time and memory, so the page is built around measurement drawn to scale.

- **Signature element, the startup race:** two bars that fill in proportion to each engine's measured p50. It plays once, 10× slower and labelled as such, because at real speed it is over in under half a second. Buttons replay it at either speed. The headline itself carries no figures. With reduced motion or no JavaScript, both bars are shown complete with their values.
- **Colour:** cool light grey ground, near-black green-grey ink, vermilion for rsd, neutral slate for Docker. Vermilion is reserved for rsd's data and the primary action. There is a dark theme through `prefers-color-scheme`.
- **Type:** Archivo Variable for headings and text, using its width axis for headings. Martian Mono Variable for commands and figures. Both are self-hosted.
- **Layout:** left-aligned, one strong column with a measurement rule. No card grids, gradients, badges or decorative icons.
- Docker is named in plain text only, without its logo, and the footer has a non-affiliation line.

## Not included

Search, blog, versioned docs, analytics, a CMS, i18n, a custom domain, and an Open Graph image.

## Before going live

- The site tells people to clone the public repo, but `origin/main` lacks 67 local commits (Plans 2–5, README and installer). These must be pushed first, with the user's approval.
- `Cargo.toml` declares `MIT OR Apache-2.0`, but the repo has no licence files. The user decides whether to add them.
