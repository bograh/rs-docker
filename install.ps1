# Install tug on Windows, inside WSL 2.
#
#   irm https://github.com/bograh/tug/releases/latest/download/install.ps1 | iex
#
# tug is a Linux container engine, so this installs it in your WSL distribution
# (the default one, or $env:TUG_DISTRO) and adds a `tug` command to Windows that
# runs it there.
#
# Settings, as environment variables set before running:
#   $env:TUG_VERSION = 'v0.1.0'   release to install (default: latest)
#   $env:TUG_DISTRO  = 'Ubuntu'   WSL distribution to install into (default: the default one)
#   $env:TUG_NO_SHIM = '1'        don't add the Windows `tug` command

$ErrorActionPreference = 'Stop'

function Install-Tug {
    $repo = 'bograh/tug'
    $version = if ($env:TUG_VERSION) { $env:TUG_VERSION } else { 'latest' }

    if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
        throw "WSL is not installed. Run 'wsl --install' as administrator, restart, then run this again."
    }

    $distroArgs = @()
    if ($env:TUG_DISTRO) { $distroArgs = @('-d', $env:TUG_DISTRO) }

    # wsl.exe prints UTF-16 when talking about itself; this checks a distro answers at all.
    & wsl.exe @distroArgs -e true 2>$null
    if ($LASTEXITCODE -ne 0) {
        throw "No working WSL distribution. Install one with 'wsl --install -d Ubuntu', open it once to finish setup, then run this again."
    }

    # WSL 1 has no cgroups or namespaces, so tug can't run there.
    $kernel = (& wsl.exe @distroArgs -e uname -r) -join ''
    if ($kernel -notmatch 'WSL2' -and $kernel -match 'Microsoft') {
        throw "This distribution runs on WSL 1. Convert it with 'wsl --set-version <distro> 2', then run this again."
    }

    if ($version -eq 'latest') {
        $url = "https://github.com/$repo/releases/latest/download/install.sh"
    } else {
        if ($version -notlike 'v*') { $version = "v$version" }
        $url = "https://github.com/$repo/releases/download/$version/install.sh"
    }

    Write-Host "Installing tug ($version) in WSL. You may be asked for your Linux sudo password."
    $script = "set -e; if command -v curl >/dev/null; then curl -fsSL '$url'; else wget -qO- '$url'; fi | sh -s -- --version '$version'"
    & wsl.exe @distroArgs -e sh -c $script
    if ($LASTEXITCODE -ne 0) { throw "The installer inside WSL failed (exit code $LASTEXITCODE)." }

    if ($env:TUG_NO_SHIM -eq '1') { return }

    # A `tug` command for PowerShell and cmd that forwards to tug in WSL.
    $binDir = Join-Path $env:LOCALAPPDATA 'tug\bin'
    New-Item -ItemType Directory -Force -Path $binDir | Out-Null
    $distroFlag = if ($env:TUG_DISTRO) { "-d `"$($env:TUG_DISTRO)`" " } else { '' }
    Set-Content -Path (Join-Path $binDir 'tug.cmd') -Encoding ASCII -Value "@wsl.exe $distroFlag-e tug %*"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = if ($userPath) { $userPath -split ';' } else { @() }
    if ($parts -notcontains $binDir) {
        [Environment]::SetEnvironmentVariable('Path', (($parts + $binDir) | Where-Object { $_ }) -join ';', 'User')
        $env:Path = "$env:Path;$binDir"
        Write-Host "Added $binDir to your PATH. Open a new terminal to use it everywhere."
    }

    Write-Host ''
    Write-Host 'Done. Try: tug run --rm -it alpine sh'
    Write-Host "If tug says permission denied, run 'wsl --shutdown' once so the tug group takes effect."
    Write-Host "Without systemd in WSL, start the daemon first: wsl -u root -e /usr/local/bin/tugd"
}

Install-Tug
