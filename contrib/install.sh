#!/bin/sh
# Build and install rsd system-wide:
# - /usr/local/bin/{rsd,rsdd,rsd-shim}
# - an `rsd` group that may use the daemon socket
# - the rsdd systemd service
#
# Usage: contrib/install.sh [--no-build] [--add-user USER]
# Run as your normal user; it calls sudo for the steps that need root.
set -eu

cd "$(dirname "$0")/.."
build=1
add_user=""
while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) build=0 ;;
        --add-user) add_user="${2:?--add-user needs a user name}"; shift ;;
        -h|--help) sed -n '2,9p' "$0"; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

if [ "$build" = 1 ]; then
    cargo build --release -p rsd -p rsdd
    cargo build --profile shim -p rsd-shim
fi

for bin in target/release/rsd target/release/rsdd target/shim/rsd-shim; do
    [ -x "$bin" ] || { echo "missing $bin; build first" >&2; exit 1; }
done

command -v nft >/dev/null || echo "warning: nft not found; bridge networking will be unavailable (install nftables)" >&2

sudo install -m 0755 target/release/rsd target/release/rsdd target/shim/rsd-shim /usr/local/bin/
getent group rsd >/dev/null || sudo groupadd --system rsd
if [ -n "$add_user" ]; then
    sudo usermod -aG rsd "$add_user"
    echo "added $add_user to group rsd (log out and back in, or run 'newgrp rsd')"
fi

if [ -d /run/systemd/system ]; then
    sudo install -m 0644 contrib/rsdd.service /etc/systemd/system/rsdd.service
    sudo systemctl daemon-reload
    sudo systemctl enable --now rsdd.service
    sudo systemctl restart rsdd.service
    echo "rsdd is running: systemctl status rsdd"
else
    echo "no systemd; start the daemon with: sudo /usr/local/bin/rsdd"
fi
