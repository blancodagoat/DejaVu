<#
.SYNOPSIS
Compiles the DejaVu per-user setup from an exe and a version.

.DESCRIPTION
Output: <OutDir>\DejaVu-Setup-<version>.exe (a test build: DejaVuTest-<id>-Setup.exe).
The version defaults to Cargo.toml's [workspace.package] version. FileVersion follows
version::file_version: X.Y.Z -> X.Y.Z.0, 2.0.0-<pre>.N -> 1.99.N.0; any other
prerelease is refused. Runs on Windows PowerShell 5.1 and pwsh 7.

Signing is off by default. With -Sign, -SignCommand (or $env:DEJAVU_SIGN_COMMAND) is a
command template with $f for the file, for example
  <your signing tool> sign ... $f
The input exe is signed first, in a temp copy (never in place), then the setup and its
uninstaller are signed by ISCC through the same template. See installer\README.md.

Exit codes: 0 ok, 1 bad input or compile failure, 2 ISCC.exe not found,
3 -Sign without a command template.
#>
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$Version,
    [string]$CargoToml,
    [string]$OutDir,
    [string]$Test,
    [string]$Iscc,
    [switch]$Sign,
    [string]$SignCommand
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$repo = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$script = Join-Path $repo 'installer\dejavu.iss'

function Fail([string]$Message, [int]$Code) {
    [Console]::Error.WriteLine("build.ps1: $Message")
    exit $Code
}

function In-Repo([string]$Path, [string]$Default) {
    if (-not $Path) { $Path = $Default }
    if ([IO.Path]::IsPathRooted($Path)) { return $Path }
    return (Join-Path $repo $Path)
}

# [workspace.package] version: the first version = "..." after the header, before the next header.
function Read-CargoVersion([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { Fail "no Cargo.toml at $Path" 1 }
    $inside = $false
    foreach ($line in Get-Content -LiteralPath $Path) {
        $t = $line.Trim()
        if ($t.StartsWith('[')) {
            if ($inside) { break }
            $inside = ($t -eq '[workspace.package]')
            continue
        }
        if ($inside -and $t -match '^version\s*=\s*"([^"]+)"') { return $Matches[1] }
    }
    Fail "no [workspace.package] version in $Path" 1
}

# The same rule as version::file_version, limited to what a release may use.
function Get-FileVersion([string]$V) {
    if ($V -match '^(\d+)\.(\d+)\.(\d+)$') {
        foreach ($p in 1..3) { if ([int64]$Matches[$p] -gt 65535) { Fail "version part over 65535: $V" 1 } }
        return "$([int]$Matches[1]).$([int]$Matches[2]).$([int]$Matches[3]).0"
    }
    if ($V -match '^2\.0\.0-[0-9A-Za-z][0-9A-Za-z.]*$') {
        $last = $V.Split('.')[-1]
        $n = 0
        if ($last -match '^\d+$' -and [int64]$last -le 65535) { $n = [int]$last }
        return "1.99.$n.0"
    }
    if ($V -match '^\d+\.\d+\.\d+-') {
        Fail "prereleases other than 2.0.0-* are not supported by the file-version mapping: $V" 1
    }
    Fail "not a version: $V" 1
}

function Find-Iscc([string]$Given) {
    $candidates = @()
    if ($Given) { $candidates += $Given }
    if ($env:LOCALAPPDATA) { $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe') }
    foreach ($pf in @(${env:ProgramFiles(x86)}, $env:ProgramFiles)) {
        if ($pf) { $candidates += (Join-Path $pf 'Inno Setup 6\ISCC.exe') }
    }
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c -PathType Leaf) { return (Resolve-Path -LiteralPath $c).Path }
    }
    $cmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

if ($Sign) {
    if (-not $SignCommand) { $SignCommand = $env:DEJAVU_SIGN_COMMAND }
    if (-not $SignCommand) { Fail 'signing asked for but no -SignCommand or DEJAVU_SIGN_COMMAND' 3 }
}

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { Fail "no exe at $Exe" 1 }
$exePath = (Resolve-Path -LiteralPath $Exe).Path

if (-not $Version) { $Version = Read-CargoVersion (In-Repo $CargoToml 'Cargo.toml') }
$fileVersion = Get-FileVersion $Version

if ($Test -and $Test -notmatch '^[A-Za-z0-9-]{1,32}$') { Fail "test id must be 1 to 32 letters, digits or '-': $Test" 1 }

$out = In-Repo $OutDir 'target\installer'
New-Item -ItemType Directory -Force -Path $out | Out-Null
$out = (Resolve-Path -LiteralPath $out).Path

$compiler = Find-Iscc $Iscc
if (-not $compiler) {
    Fail ("ISCC.exe (Inno Setup 6) not found. Install it per-user without admin: " +
        "download innosetup-6.x.exe from https://jrsoftware.org/isdl.php and run it with " +
        "/CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART, or pass -Iscc <path>.") 2
}

$isccArgs = @('/Q', "/DAppVersion=$Version", "/DFileVersion=$fileVersion", "/DSourceExe=$exePath", "/O$out")
if ($Test) { $isccArgs += "/DTestId=$Test" }
$signTemp = $null
if ($Sign) {
    # Sign a temp copy of the exe, never the input. Inno's own $f is filled in by ISCC.
    $signTemp = Join-Path ([IO.Path]::GetTempPath()) ("dejavu-sign-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $signTemp | Out-Null
    $signedExe = Join-Path $signTemp 'DejaVu.exe'
    Copy-Item -LiteralPath $exePath -Destination $signedExe
    $line = $SignCommand.Replace('$f', '"' + $signedExe + '"')
    & cmd.exe /d /c ('"' + $line + '"')
    if ($LASTEXITCODE -ne 0) {
        Remove-Item -LiteralPath $signTemp -Recurse -Force -ErrorAction SilentlyContinue
        Fail "signing the exe failed with exit code $LASTEXITCODE" 1
    }
    $srcAt = [array]::FindIndex($isccArgs, [Predicate[object]]{ param($a) $a -like '/DSourceExe=*' })
    $isccArgs[$srcAt] = "/DSourceExe=$signedExe"
    $isccArgs += '/DSign=1'
    $isccArgs += "/SDejaVuSign=$SignCommand"
}
$isccArgs += $script

try {
    & $compiler @isccArgs
    $isccExit = $LASTEXITCODE
} finally {
    if ($signTemp) { Remove-Item -LiteralPath $signTemp -Recurse -Force -ErrorAction SilentlyContinue }
}
if ($isccExit -ne 0) { Fail "ISCC failed with exit code $isccExit" 1 }

if ($Test) { $name = "DejaVuTest-$Test-Setup.exe" } else { $name = "DejaVu-Setup-$Version.exe" }
$setup = Join-Path $out $name
if (-not (Test-Path -LiteralPath $setup -PathType Leaf)) { Fail "ISCC did not write $setup" 1 }
Write-Output $setup
