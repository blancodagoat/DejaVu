<#
.SYNOPSIS
  Regenerates THIRD-PARTY-NOTICES.txt from Cargo.lock.

.DESCRIPTION
  Runs `cargo metadata --format-version 1 --locked --offline --filter-platform
  x86_64-pc-windows-msvc` (no network). Only packages in the resolve for that target are
  listed: DejaVu.exe is a Windows build, so the macOS, Linux and other-target crates it never
  contains are left out, and the last section of the file names them. The output starts with the hand-written THIRD-PARTY-NOTICES.md verbatim (it stays the source
  for SVT-AV1). Then, for each package outside the workspace, in order of name and version:
  a "name version" heading, its license, its repository and the full text of every LICENSE*,
  LICENCE*, COPYING* and NOTICE* file in the crate's own directory. A crate that ships no
  such file gets its SPDX expression and a note, and is listed again at the end.

  A second run on the same Cargo.lock and the same cargo registry cache gives the same bytes:
  UTF-8 without BOM, LF line endings, no timestamps. Works in Windows PowerShell 5.1 and 7.
  Crates must already be in the local registry cache (run `cargo fetch --locked` once).

  Run it after any Cargo.lock change and commit the result.

.PARAMETER Out
  Output file. Default: THIRD-PARTY-NOTICES.txt in the repo root.
#>
[CmdletBinding()]
param(
  [string]$Out
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
if (-not $Out) { $Out = Join-Path $root 'THIRD-PARTY-NOTICES.txt' }
elseif (-not [System.IO.Path]::IsPathRooted($Out)) { $Out = Join-Path (Get-Location).Path $Out }

$utf8 = New-Object System.Text.UTF8Encoding($false)

function Read-Lf([string]$path) {
  $text = [System.IO.File]::ReadAllText($path, $utf8)
  if ($text.Length -gt 0 -and $text[0] -eq [char]0xFEFF) { $text = $text.Substring(1) }
  return ($text -replace "`r`n", "`n" -replace "`r", "`n").TrimEnd("`n")
}

Push-Location $root
try {
  $json = & cargo metadata --format-version 1 --locked --offline --filter-platform x86_64-pc-windows-msvc
  if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed (exit $LASTEXITCODE)" }
}
finally { Pop-Location }
$meta = ($json -join "`n") | ConvertFrom-Json

$workspace = @{}
foreach ($id in $meta.workspace_members) { $workspace[$id] = $true }

# `packages` and `resolve.nodes` of the filtered run hold only what the target builds. A second,
# unfiltered run names every locked package, so the ones left out can be listed.
Push-Location $root
try {
  $allJson = & cargo metadata --format-version 1 --locked --offline
  if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed (exit $LASTEXITCODE)" }
}
finally { Pop-Location }
$allMeta = ($allJson -join "`n") | ConvertFrom-Json
$resolved = @{}
foreach ($n in $meta.resolve.nodes) { $resolved[$n.id] = $true }

$pkgs = New-Object 'System.Collections.Generic.List[object]'
$leftOut = New-Object 'System.Collections.Generic.List[string]'
foreach ($p in $allMeta.packages) {
  if ($workspace.ContainsKey($p.id)) { continue }
  if ($resolved.ContainsKey($p.id)) { $pkgs.Add($p) }
  else { $leftOut.Add(('{0} {1}' -f $p.name, $p.version)) }
}
$leftOutArr = $leftOut.ToArray()
[System.Array]::Sort($leftOutArr, [System.StringComparer]::Ordinal)

$keys = New-Object 'string[]' $pkgs.Count
$items = $pkgs.ToArray()
for ($i = 0; $i -lt $items.Length; $i++) { $keys[$i] = '{0}|{1}' -f $items[$i].name, $items[$i].version }
[System.Array]::Sort($keys, $items, [System.StringComparer]::Ordinal)

$rule = '=' * 78
$sb = New-Object System.Text.StringBuilder
$null = $sb.Append((Read-Lf (Join-Path $root 'THIRD-PARTY-NOTICES.md'))).Append("`n`n")
$null = $sb.Append($rule).Append("`n")
$null = $sb.Append("Rust crates`n")
$null = $sb.Append($rule).Append("`n`n")
$null = $sb.Append("The crates below are compiled into DejaVu (or into the tools that build it) for`n")
$null = $sb.Append("x86_64-pc-windows-msvc, as listed in Cargo.lock. Each section gives the license named in the crate's manifest and the`n")
$null = $sb.Append("license files shipped inside the crate, verbatim.`n`n")

$noText = New-Object 'System.Collections.Generic.List[string]'
foreach ($p in $items) {
  $heading = '{0} {1}' -f $p.name, $p.version
  $license = if ($p.license) { $p.license } elseif ($p.license_file) { 'see ' + $p.license_file } else { 'not stated' }
  $repo = if ($p.repository) { $p.repository } else { 'not stated' }
  $null = $sb.Append($rule).Append("`n").Append($heading).Append("`n").Append($rule).Append("`n")
  $null = $sb.Append("License: $license`n")
  $null = $sb.Append("Repository: $repo`n`n")

  $dir = Split-Path -Parent $p.manifest_path
  $files = @()
  if (Test-Path -LiteralPath $dir) {
    $files = @(Get-ChildItem -LiteralPath $dir -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^(LICENSE|LICENCE|COPYING|NOTICE)' } |
        ForEach-Object { $_.Name })
  }
  if ($files.Count -gt 0) {
    [System.Array]::Sort($files, [System.StringComparer]::Ordinal)
    foreach ($name in $files) {
      $null = $sb.Append("--- $name ---`n`n")
      $null = $sb.Append((Read-Lf (Join-Path $dir $name))).Append("`n`n")
    }
  }
  else {
    $null = $sb.Append("License expression: $license`n")
    $null = $sb.Append("licence text not shipped by the crate`n`n")
    $noText.Add($heading)
  }
}

$null = $sb.Append($rule).Append("`n")
$null = $sb.Append("Crates that ship no license text`n")
$null = $sb.Append($rule).Append("`n`n")
if ($noText.Count -eq 0) { $null = $sb.Append("None.`n") }
else {
  foreach ($h in $noText) { $null = $sb.Append("- $h`n") }
}

$null = $sb.Append("`n").Append($rule).Append("`n")
$null = $sb.Append("Crates left out: not built for x86_64-pc-windows-msvc`n")
$null = $sb.Append($rule).Append("`n`n")
if ($leftOutArr.Length -eq 0) { $null = $sb.Append("None.`n") }
else {
  foreach ($h in $leftOutArr) { $null = $sb.Append("- $h`n") }
}

[System.IO.File]::WriteAllText($Out, $sb.ToString(), $utf8)
Write-Host ("Wrote {0}: {1} crates, {2} without license text, {3} left out" -f $Out, $items.Length, $noText.Count, $leftOutArr.Length)
