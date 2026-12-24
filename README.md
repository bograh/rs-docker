# rsd

rsd is a container engine and command-line tool for Linux, written in Rust, for developers who want to run Docker images with faster startup and less memory use than Docker.

## What it can do

- Pull images from Docker Hub and other registries.
- Run containers in the background or interactively, with a terminal.
- Start, stop, restart, kill and remove containers, and run commands inside running ones.
- Show a container's logs, resource usage, configuration and exit code.
- Isolate each container with its own processes, filesystem and network.
- Limit a container's memory, CPU and number of processes.
- Mount host folders into a container.
- Give containers internet access and publish their ports on the host.
- Keep containers running while the rsd daemon restarts.
- Run on the same machine as Docker.

In [tests on a WSL2 laptop](bench/results-2026-12-24-rounds.md), `run --rm alpine true` took a median of 112 ms with rsd and 366 ms with Docker 29. The idle daemon used 10 MiB of memory, against 175 MiB for Docker.

rsd can't build images from a Dockerfile yet.

## Requirements

| Requirement | Needed for |
|---|---|
| Linux with cgroup v2 and overlayfs | Running containers |
| Root access through `sudo` | Installing rsd and running its daemon, `rsdd` |
| Rust 1.88 or newer | Building rsd |
| A C compiler, such as `gcc` | Building rsd |
| `nft`, from the nftables package | Container networking and published ports. Without it, containers have no network by default. |
| systemd (optional) | Starting the daemon automatically |

## Install

1. Get the code:

   ```sh
   git clone https://github.com/bograh/rs-docker.git
   cd rs-docker
   ```

2. Run the installer as your normal user. It asks for your `sudo` password when it needs root.

   ```sh
   contrib/install.sh --add-user "$USER"
   ```

   It builds rsd, installs it to `/usr/local/bin` and starts the daemon as a systemd service. It also creates an `rsd` group and adds you to it, so you can use rsd without `sudo`. Members of that group effectively have root access to the machine, so add only people you trust.

3. Log out and back in, or run `newgrp rsd`, so the group change takes effect.

4. If you don't use systemd, start the daemon yourself and leave it running:

   ```sh
   sudo /usr/local/bin/rsdd
   ```

5. Start a web server in a container, then open <http://localhost:8080>:

   ```sh
   rsd run -d --name web -p 8080:80 nginx
   ```

   Remove it with `rsd rm -f web`. Run `rsd --help` to see every command.

### Run without installing

1. From the `rs-docker` folder, build rsd and start the daemon:

   ```sh
   cargo build --release -p rsd -p rsdd && cargo build --profile shim -p rsd-shim
   sudo target/release/rsdd --shim "$PWD/target/shim/rsd-shim"
   ```

2. In a second terminal, run commands with `sudo`:

   ```sh
   sudo target/release/rsd run --rm -it alpine sh
   ```

## Website

The landing page, docs and benchmark pages are in [web](web/README.md).

## Licence

MIT or Apache 2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
