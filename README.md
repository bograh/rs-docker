# tug

tug is a container engine and command-line tool for Linux, written in Rust, for developers who want to run Docker images with faster startup and less memory use than Docker.

## What it can do

- Pull images from Docker Hub and other registries.
- Run containers in the background or interactively, with a terminal.
- Start, stop, restart, kill and remove containers, and run commands inside running ones.
- Show a container's logs, resource usage, configuration and exit code.
- Limit the size of container logs with `--log-opt max-size` and `max-file` (10 MB × 5 by default).
- Isolate each container with its own processes, filesystem and network.
- Limit a container's memory, CPU and number of processes.
- Block risky system calls with Docker's default seccomp profile (`--security-opt seccomp=unconfined` turns it off).
- Run a small init as PID 1 with `--init`, so signals reach the command and orphaned processes are reaped.
- Let containers use only Docker's default devices, such as `/dev/null` and terminals, so container root can create device nodes, as in Docker, but can't open host disks.
- Mount host folders into a container.
- Keep data in named volumes that outlive containers (`tug volume`, `-v name:/path`).
- Build images from a Dockerfile with `tug build`, including multi-stage builds, build arguments and `.dockerignore`.
- Give containers internet access and publish their ports on the host.
- Keep containers running while the tug daemon restarts.
- Restart containers automatically with `--restart on-failure`, `always` or `unless-stopped`.
- Check container health with `--health-cmd` or the image's `HEALTHCHECK`; `tug ps` shows `(healthy)` or `(unhealthy)`.
- Run on the same machine as Docker.
- Manage containers and images in a full-screen terminal interface with `tug tui`.

In [tests on a 4-vCPU cloud VM](bench/results-2026-12-28.md), `run --rm alpine true` took a median of 39 ms with tug and 192 ms with Docker 29. `ps` and `exec` answered in about a millisecond, against 162 ms and 35 ms for Docker. Each running container cost the engine 1.3 MiB of memory, against 11.3 MiB for Docker, and each container run cost the machine 44 ms of CPU time with bridge networking, against 186 ms. A freshly started daemon used 6.6 MiB. A [re-run on 2026-12-31](bench/results-2026-12-31.md), after fixes to log reads and bridge setup, found the daemon at 12.5 MiB after serving large logs, against 135 MiB for Docker's daemons. In that run `run --rm` with bridge networking took a median of 40 ms against 267 ms, and the daemon used 14.8 ms of CPU time per run against 104 ms.

## Requirements

| Requirement | Needed for |
|---|---|
| Linux with cgroup v2 and overlayfs | Running containers |
| Root access through `sudo` | Installing tug and running its daemon, `tugd` |
| Rust 1.88 or newer | Building tug from source |
| A C compiler, such as `gcc` | Building tug from source |
| WSL 2 | Running tug on Windows |
| `nft`, from the nftables package | Container networking and published ports. Without it, containers have no network by default. |
| systemd (optional) | Starting the daemon automatically |

## Install

### Linux

```sh
curl -fsSL https://github.com/bograh/tug/releases/latest/download/install.sh | sh
```

The installer downloads the latest release for your machine (x86_64 or arm64) and checks its checksum. It installs `tug`, `tugd` and `tug-shim` to `/usr/local/bin` and starts the daemon as a systemd service. It asks for your `sudo` password when it needs root.

It also creates a `tug` group and adds you to it, so you can use tug without `sudo`. Members of that group effectively have root access to the machine, so add only people you trust. Log out and back in, or run `newgrp tug`, for the change to take effect.

Pass options after `sh -s --`:

```sh
curl -fsSL https://github.com/bograh/tug/releases/latest/download/install.sh | sh -s -- --version v0.1.0 --no-service
```

| Option | Effect |
|---|---|
| `--version TAG` | Install that release instead of the latest |
| `--prefix DIR` | Install the binaries to `DIR` instead of `/usr/local/bin` |
| `--add-user USER` / `--no-add-user` | Add a different user to the `tug` group, or nobody |
| `--no-service` | Don't install or start the systemd service |

If you don't use systemd, start the daemon yourself and leave it running:

```sh
sudo /usr/local/bin/tugd
```

### Windows

tug runs inside WSL 2. In PowerShell:

```powershell
irm https://github.com/bograh/tug/releases/latest/download/install.ps1 | iex
```

This installs tug in your default WSL distribution and adds a `tug` command to Windows that runs it there. Set `$env:TUG_DISTRO` first to use another distribution. If your distribution doesn't run systemd, start the daemon with `wsl -u root -e /usr/local/bin/tugd`.

### Try it

Start a web server in a container, then open <http://localhost:8080>:

```sh
tug run -d --name web -p 8080:80 nginx
```

Remove it with `tug rm -f web`. Run `tug tui` to manage containers in a full-screen view, or `tug --help` to see every command.

Build an image from the Dockerfile in the current folder with `tug build -t myapp .`. There is no build cache yet, so every build runs every step.

As in Docker, `-v name:/path` mounts a named volume, created on first use, and `-v ./dir:/path` or `-v /dir:/path` mounts a host folder. Earlier versions of tug treated every `-v` source as a host path.

### Build from source

```sh
git clone https://github.com/bograh/tug.git
cd tug
contrib/install.sh --add-user "$USER"
```

This needs Rust 1.88 or newer and a C compiler. It builds tug and installs it the same way as the release installer.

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
