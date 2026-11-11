<#
.SYNOPSIS
  Sets RUSTFLAGS for the current shell so a shipped build carries no build-PC paths.
  Dot-source it: . tools/release/release-flags.ps1
.DESCRIPTION
  cargo's trim-paths profile setting is still nightly-only on the pinned toolchain
  (checked on rustc 1.99.1: "feature trim-paths is not stabilized"), so the paths are remapped
  here instead. Existing RUSTFLAGS are kept and the new flags are appended. Only the current
  shell is changed; no config file is written.
#>
$ErrorActionPreference = 'Stop'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path.TrimEnd('\')
# rustc sees the workspace path with the case cargo reports, and the prefix match is exact.
$located = & cargo locate-project --workspace --message-format plain 2>$null
if ($LASTEXITCODE -eq 0 -and $located) { $root = Split-Path -Parent ($located | Select-Object -First 1).Trim() }
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$sysroot = (& rustc --print sysroot).Trim()

# RUSTFLAGS is split on spaces, so a path with one would break the remap flags: stop early.
foreach ($pair in @(@('repo root', $root), @('CARGO_HOME', $cargoHome), @('rustc sysroot', $sysroot))) {
    if ($pair[1] -match '\s') { throw "$($pair[0]) contains whitespace, which RUSTFLAGS cannot carry: $($pair[1])" }
}

$flags = @(
    "--remap-path-prefix=$root=/dejavu",
    "--remap-path-prefix=$cargoHome=/cargo",
    "--remap-path-prefix=$sysroot=/rustc",
    '-C', 'link-arg=/PDBALTPATH:%_PDB%',
    # A RUSTFLAGS value replaces the target rustflags of .cargo/config.toml, so repeat them.
    '-C', 'target-feature=+crt-static'
)
$env:RUSTFLAGS = ((@($env:RUSTFLAGS) + $flags) | Where-Object { $_ }) -join ' '
# SVT-AV1 is C built by CMake: its __FILE__ strings carry the checkout path, which rustc's
# remap does not reach. MSVC strips a prefix with /d1trimfile; CFLAGS is how it gets to CMake.
$env:CFLAGS = ((@($env:CFLAGS) + "/d1trimfile:$root\") | Where-Object { $_ }) -join ' '
Write-Host "RUSTFLAGS=$env:RUSTFLAGS"

# On a runner, later steps see the flags through the job's env file.
if ($env:GITHUB_ENV) {
    Add-Content -LiteralPath $env:GITHUB_ENV -Value "RUSTFLAGS=$env:RUSTFLAGS"
    Add-Content -LiteralPath $env:GITHUB_ENV -Value "CFLAGS=$env:CFLAGS"
}
