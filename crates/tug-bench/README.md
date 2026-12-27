# tug-bench

Runs the same benchmark scenarios against `tug` and `docker` on one machine and prints a Markdown
table. Both engines are driven through their CLIs.

## Build

```sh
cargo build --release -p tug-bench
```

## Prerequisites

- `tugd` running as root, and `dockerd` running. The harness never starts or stops a daemon.
- The user running `tug-bench` can talk to both: run it as root, or be in the `docker` group and
  have access to the tug socket (`/run/tug/tug.sock` by default, `--tug-host` for another).
- `tug` and `docker` on `PATH`, or `--tug-cli` / `--docker-cli`. An engine that is not available
  is left out with a warning and shows as `n/a`.

## Run

```sh
sudo ./target/release/tug-bench --tug-cli "$PWD/target/release/tug" --json results.json
```

A shorter run of some scenarios:

```sh
./target/release/tug-bench --scenarios run,logs --runs 20
```

`--scenarios` takes `all`, `run`, `idle`, `per-container`, `pull`, `disk` and `logs`. See
`--help` for the other options.

## What it changes on the machine

- Containers are named `tugbench-*` and force-removed afterwards, including after errors. A run
  that is interrupted or killed cleans up nothing.
- `--image` (default `alpine:latest`) is pulled for the scenarios that start containers, and kept.
- `pull` skips any `--pull-images` image you already have, so your images are never touched.
  With `--replace-present-images` it removes such an image (`rmi -f`) and downloads it again
  instead; if that download fails, the image stays removed.
- Images that were absent before `pull` or `disk` downloaded them are removed again at the end.

## Metrics

| Scenario | Metric | Meaning |
|---|---|---|
| run | `run --rm true` p50, p95, mean (ms) | Wall time to create, start, wait for and remove a container, with the default network and with `--network none`. |
| idle | daemon RSS (MiB), daemon processes | Resident memory and process count of `tugd`, or of `dockerd` plus `containerd`. |
| per-container | memory and removal time | Memory the engine's own processes add per running container, shim RSS, and the time to remove all containers. |
| pull | cold pull (s) | Wall time of `pull` for an image that is not present. |
| disk | image size (MiB) | The size the engine reports. `tug images` rounds to three digits. |
| disk | storage root (MiB) | Allocated blocks under `/var/lib/tug` or Docker's root directory, hardlinks counted once. Needs root, otherwise `n/a`. |
| logs | logs read 64 MiB (MiB/s) | Throughput of `logs` on a finished container that wrote 64 MiB. |
| logs | bytes read | Bytes `logs` returned by that read, as a sanity check. |
| logs | logs read 100k lines p50 (ms) | Wall time of `logs` for a container that wrote 100,000 lines of 64 bytes one at a time, median of 5 reads. |

## Caveats

- Everything is CLI-driven, so client startup is part of every timing.
- Docker numbers include its overlay snapshotter and whatever else its configuration enables.
- Pulls are bound by the network and the registry, and may hit registry rate limits.
- Images are pulled in the order given. An image whose base layers are already stored, from an
  earlier image in the list or from anything else on the machine, pulls faster.
- The storage root holds everything the engine stores, not only the benchmark's images. Compare it
  only between engines holding the same images and containers. A custom `tugd --root` is not
  detected.
- Run on an idle machine.

## Interpreting sizes

`image size` is what each engine reports. tug reports the unpacked size; Docker with the containerd
image store (the default since Docker 29) reports the compressed size, so the two are not
comparable. `storage root` (root only; pass `--tug-root` if tugd does not use `/var/lib/tug`)
counts everything under the root, including images that were there before the run.
