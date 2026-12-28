# tug

tug is a container engine and command-line tool for Linux, written in Rust, for developers who want to run Docker images with faster startup and less memory use than Docker.

## What it can do

- Pull images from Docker Hub and other registries.
- Run containers in the background or interactively, with a terminal.
- Start, stop, restart, kill and remove containers, and run commands inside running ones.
- Show a container's logs, resource usage, configuration and exit code.
- Isolate each container with its own processes, filesystem and network.
- Limit a container's memory, CPU and number of processes.
- Mount host folders into a container.
- Give containers internet access and publish their ports on the host.
- Keep containers running while the tug daemon restarts.
- Run on the same machine as Docker.

In [tests on a 4-vCPU cloud VM](bench/results-2026-12-28.md), `run --rm alpine true` took a median of 39 ms with tug and 192 ms with Docker 29. `ps` and `exec` answered in about a millisecond, against 162 ms and 35 ms for Docker. Each running container cost the engine 1.3 MiB of memory, against 11.3 MiB for Docker, and each container run cost the machine 44 ms of CPU time with bridge networking, against 186 ms. A freshly started daemon used 6.6 MiB, but it held on to 126 MiB after serving large logs, close to the 169 MiB Docker's daemons held under the same conditions.

tug can't build images from a Dockerfile yet.

## Requirements

| Requirement | Needed for |
|---|---|
| Linux with cgroup v2 and overlayfs | Running containers |
| Root access through `sudo` | Installing tug and running its daemon, `tugd` |
| Rust 1.88 or newer | Building tug |
| A C compiler, such as `gcc` | Building tug |
| `nft`, from the nftables package | Container networking and published ports. Without it, containers have no network by default. |
| systemd (optional) | Starting the daemon automatically |

## Install

1. Get the code:

   ```sh
   git clone https://github.com/bograh/tug.git
   cd tug
   ```

2. Run the installer as your normal user. It asks for your `sudo` password when it needs root.

   ```sh
   contrib/install.sh --add-user "$USER"
   ```

   It builds tug, installs it to `/usr/local/bin` and starts the daemon as a systemd service. It also creates an `tug` group and adds you to it, so you can use tug without `sudo`. Members of that group effectively have root access to the machine, so add only people you trust.

3. Log out and back in, or run `newgrp tug`, so the group change takes effect.

4. If you don't use systemd, start the daemon yourself and leave it running:

   ```sh
   sudo /usr/local/bin/tugd
   ```

5. Start a web server in a container, then open <http://localhost:8080>:

   ```sh
   tug run -d --name web -p 8080:80 nginx
   ```

   Remove it with `tug rm -f web`. Run `tug --help` to see every command.

### Run without installing

1. From the `tug` folder, build tug and start the daemon:

   ```sh
   cargo build --release -p tug -p tugd && cargo build --profile shim -p tug-shim
   sudo target/release/tugd --shim "$PWD/target/shim/tug-shim"
   ```

2. In a second terminal, run commands with `sudo`:

   ```sh
   sudo target/release/tug run --rm -it alpine sh
   ```

## Website

The landing page, docs and benchmark pages are in [web](web/README.md).

## Licence

MIT or Apache 2.0, at your option. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
