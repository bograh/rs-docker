#!/bin/sh
# Install tug from a GitHub release.
#
#   curl -fsSL https://github.com/bograh/tug/releases/latest/download/install.sh | sh
#
# Pass options after `sh -s --`, for example:
#   curl -fsSL .../install.sh | sh -s -- --version v0.1.0 --no-service
#
# Options (each also has an environment variable):
#   --version TAG     release to install, such as v0.1.0 (TUG_VERSION, default: latest)
#   --prefix DIR      where the binaries go (TUG_PREFIX, default: /usr/local/bin)
#   --add-user USER   user to add to the tug group (TUG_ADD_USER, default: you)
#   --no-add-user     don't add anyone to the tug group
#   --no-service      don't install or start the systemd service (TUG_NO_SERVICE=1)
#
# Members of the tug group can use the daemon without sudo, which is
# effectively root access to the machine.
set -eu

REPO="bograh/tug"

say() { printf 'tug-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

# Everything runs from main, so a download cut short can't run half a script.
main() {
    version="${TUG_VERSION:-latest}"
    prefix="${TUG_PREFIX:-/usr/local/bin}"
    no_service="${TUG_NO_SERVICE:-0}"
    if [ "$(id -u)" -eq 0 ]; then
        add_user="${TUG_ADD_USER:-${SUDO_USER:-}}"
    else
        add_user="${TUG_ADD_USER:-$(id -un)}"
    fi

    while [ $# -gt 0 ]; do
        case "$1" in
            --version) version="${2:?--version needs a tag}"; shift ;;
            --prefix) prefix="${2:?--prefix needs a directory}"; shift ;;
            --add-user) add_user="${2:?--add-user needs a user name}"; shift ;;
            --no-add-user) add_user="" ;;
            --no-service) no_service=1 ;;
            -h|--help) sed -n '2,18p' "$0" 2>/dev/null || true; exit 0 ;;
            *) die "unknown option: $1" ;;
        esac
        shift
    done

    [ "$(uname -s)" = Linux ] || die "tug runs on Linux only (on Windows, use install.ps1 to install it in WSL)"

    case "$(uname -m)" in
        x86_64|amd64) target=x86_64-unknown-linux-musl ;;
        aarch64|arm64) target=aarch64-unknown-linux-musl ;;
        *) die "no release build for $(uname -m); build from source instead" ;;
    esac

    if [ "$(id -u)" -eq 0 ]; then
        sudo=""
    elif command -v sudo >/dev/null 2>&1; then
        sudo="sudo"
    else
        die "need root: run as root or install sudo"
    fi

    if command -v curl >/dev/null 2>&1; then
        fetch() { curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$2" "$1"; }
    elif command -v wget >/dev/null 2>&1; then
        fetch() { wget -q --https-only -O "$2" "$1"; }
    else
        die "need curl or wget"
    fi

    if [ "$version" = latest ]; then
        base="https://github.com/$REPO/releases/latest/download"
    else
        case "$version" in v*) ;; *) version="v$version" ;; esac
        base="https://github.com/$REPO/releases/download/$version"
    fi

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT INT TERM

    archive="tug-$target.tar.gz"
    say "downloading $archive ($version)"
    fetch "$base/$archive" "$tmp/$archive" || die "download failed: $base/$archive"
    fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "download failed: $base/SHA256SUMS"

    expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || die "$archive is missing from SHA256SUMS"
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$tmp/$archive" | awk '{print $1}')
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 "$tmp/$archive" | awk '{print $1}')
    else
        die "need sha256sum or shasum to check the download"
    fi
    [ "$expected" = "$actual" ] || die "checksum mismatch for $archive"

    tar -C "$tmp" -xzf "$tmp/$archive"
    src="$tmp/tug-$target"

    say "installing tug, tugd and tug-shim to $prefix"
    $sudo mkdir -p "$prefix"
    $sudo install -m 0755 "$src/tug" "$src/tugd" "$src/tug-shim" "$prefix/"

    if ! getent group tug >/dev/null 2>&1; then
        $sudo groupadd --system tug
    fi
    if [ -n "$add_user" ] && [ "$add_user" != root ]; then
        if id -nG "$add_user" 2>/dev/null | tr ' ' '\n' | grep -qx tug; then
            :
        else
            $sudo usermod -aG tug "$add_user"
            say "added $add_user to the tug group; log out and back in, or run 'newgrp tug'"
        fi
    fi

    if [ "$no_service" = 1 ]; then
        say "skipped the systemd service; start the daemon with: sudo $prefix/tugd"
    elif [ -d /run/systemd/system ]; then
        sed "s|/usr/local/bin/tugd|$prefix/tugd|" "$src/tugd.service" > "$tmp/tugd.service"
        $sudo install -m 0644 "$tmp/tugd.service" /etc/systemd/system/tugd.service
        $sudo systemctl daemon-reload
        $sudo systemctl enable tugd.service >/dev/null 2>&1
        $sudo systemctl restart tugd.service
        say "tugd is running (systemctl status tugd)"
    else
        say "no systemd; start the daemon with: sudo $prefix/tugd"
    fi

    [ -f /sys/fs/cgroup/cgroup.controllers ] \
        || say "warning: cgroup v2 not found; tug needs it to run containers"
    command -v nft >/dev/null 2>&1 \
        || say "warning: nft not found; install nftables for container networking"

    say "installed $("$prefix/tug" --version 2>/dev/null || echo tug). Try: tug run --rm -it alpine sh"
}

main "$@"
