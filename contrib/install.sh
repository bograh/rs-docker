#!/bin/sh
# Build and install tug system-wide:
# - /usr/local/bin/{tug,tugd,tug-shim}
# - an `tug` group that may use the daemon socket
# - the tugd systemd service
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
    cargo build --release -p tug -p tugd
    cargo build --profile shim -p tug-shim
fi

for bin in target/release/tug target/release/tugd target/shim/tug-shim; do
    [ -x "$bin" ] || { echo "missing $bin; build first" >&2; exit 1; }
done

command -v nft >/dev/null || echo "warning: nft not found; bridge networking will be unavailable (install nftables)" >&2

sudo install -m 0755 target/release/tug target/release/tugd target/shim/tug-shim /usr/local/bin/
getent group tug >/dev/null || sudo groupadd --system tug
if [ -n "$add_user" ]; then
    sudo usermod -aG tug "$add_user"
    echo "added $add_user to group tug (log out and back in, or run 'newgrp tug')"
fi

if [ -d /run/systemd/system ]; then
    sudo install -m 0644 contrib/tugd.service /etc/systemd/system/tugd.service
    sudo systemctl daemon-reload
    sudo systemctl enable --now tugd.service
    sudo systemctl restart tugd.service
    echo "tugd is running: systemctl status tugd"
else
    echo "no systemd; start the daemon with: sudo /usr/local/bin/tugd"
fi
