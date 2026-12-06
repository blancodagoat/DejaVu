<#
.SYNOPSIS
  Publishes a DejaVu 2.x release on GitHub (the public home, the default) or on Forgejo, or
  rehearses it with -DryRun.

.DESCRIPTION
  Assets: DejaVu-Setup-<v>.exe, DejaVu-Setup-<v>.exe.sha256 and THIRD-PARTY-NOTICES.txt.
  Every check runs before the first write. A dry run makes only anonymous GETs (or reads
  -ReleasesJson, with no network at all), never reads a token and prints each write it would
  make as "DRYRUN: <METHOD> <path> <body>". A real run is made by hand, on the owner's go only.

  -Forge github (default): https://api.github.com, repo blancodagoat/DejaVu, token from
  GITHUB_TOKEN. Creates a draft release (a v2.0.0-beta.N tag is flagged prerelease), uploads
  the assets to https://uploads.github.com (-UploadApi) with their Content-Type, verifies every
  asset's name and byte size (and its SHA-256 when GitHub reports a digest), and only then
  publishes it with PATCH draft=false and make_latest: "true" only for a final that is the newest
  final in the list (a hotfix below a newer final or a beta never takes Latest), else "false".
  After publishing a release that should be Latest it reads /releases/latest back. A failure before that leaves an unpublished draft, which
  the next run of the same tag reuses after deleting its assets. A tag that already exists must
  point at the target commit. With -Api set and no -UploadApi, uploads go to -Api too, so the
  token never goes to a host that was not named.

  -Forge forgejo: https://git.blancodagoat.dev/api/v1, repo blancodagoat/DejaVu, token from
  FORGEJO_TOKEN. Creates a draft release, uploads the assets, verifies names and sizes, and
  only then publishes it. Shipped 1.5.x builds read this releases list for their update check.

  The target is a commit on the public branch (e1-public, the PUBLIC=1 rewrite), never a v2-rust
  commit: v2-rust commits do not exist on the public repo and their tree holds private files.
  A real run takes -Target, or GITHUB_SHA (set for tag runs on a runner), and refuses to guess.
  Before any write it checks, with an anonymous GET, that the commit is on -Repo, and that
  -Target is the tip of -PublicBranch: of the local ref when one exists (a manual release from
  an e1-public checkout), else of that branch on -Repo, read with a second anonymous GET. It
  never skips the tip check. A dry run falls back to the local HEAD and only prints the checks a
  real run would make.

  Exit codes: 0 ok; 2 bad tag, unsupported prerelease or unknown -Forge; 3 final without notes;
  4 setup missing; 5 version mismatch; 6 notices missing; 7 asset over 100 MB; 8 tag already
  published; 9 no token (real run); 10 an API call failed, or no -Target in a real run;
  11 the target is not a full commit sha or not on -Repo; 12 the target is not the -PublicBranch
  tip; 13 the tag already exists on -Repo at another commit (GitHub); 14 the release is
  published but GitHub's Latest is another tag (GitHub; fix it with gh release edit <tag> --latest).
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Tag,
    [string]$Forge = 'github',
    [string]$Setup = '',
    [string]$NotesDir = '',
    [string]$Notices = '',
    [string]$CargoToml = '',
    [string]$Api = '',
    [string]$UploadApi = '',
    [string]$Repo = '',
    [string]$Target = '',
    [string]$PublicBranch = 'e1-public',
    [string]$OutDir = '',
    [string]$ReleasesJson = '',
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

$MaxAsset = 104857600
$RepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$Utf8 = New-Object System.Text.UTF8Encoding($false)

function Say([string]$text) { Write-Host $text }

function Stop-With([int]$code, [string]$text) {
    Say $text
    exit $code
}

function Get-Prop($obj, [string]$name, $default) {
    if ($null -eq $obj) { return $default }
    $p = $obj.PSObject.Properties[$name]
    if ($null -eq $p) { return $default }
    return $p.Value
}

# JSON string escaping done by hand so PowerShell 5.1 and 7 print the same text.
function ConvertTo-JsonText([string]$s) {
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.Append('"')
    foreach ($c in $s.ToCharArray()) {
        $n = [int]$c
        if ($c -eq '"') { [void]$sb.Append('\"') }
        elseif ($c -eq '\') { [void]$sb.Append('\\') }
        elseif ($n -eq 10) { [void]$sb.Append('\n') }
        elseif ($n -eq 13) { [void]$sb.Append('\r') }
        elseif ($n -eq 9) { [void]$sb.Append('\t') }
        elseif ($n -lt 32) { [void]$sb.Append(('\u{0:x4}' -f $n)) }
        else { [void]$sb.Append($c) }
    }
    [void]$sb.Append('"')
    return $sb.ToString()
}

function Get-BoolText([bool]$b) { if ($b) { return 'true' } else { return 'false' } }

function Short([string]$s) {
    if ($s.Length -gt 80) { return $s.Substring(0, 80) + '...' }
    return $s
}

# ---------------------------------------------------------------- checks (no writes)

if ($Tag -cnotmatch '^v2\.[0-9]+\.[0-9]+(-[0-9A-Za-z][0-9A-Za-z.]*)?\z') {
    Stop-With 2 "bad tag: $Tag (expected v2.X.Y or v2.0.0-<pre>)"
}
$Version = $Tag.Substring(1)
$IsPre = $Version.Contains('-')
if ($IsPre -and -not $Tag.StartsWith('v2.0.0-')) {
    Stop-With 2 "prerelease tags other than v2.0.0-* are not supported by the file-version mapping: $Tag"
}

if ($Forge -ceq 'github') {
    $IsGitHub = $true
    $TokenName = 'GITHUB_TOKEN'
    if ($Api -eq '') {
        $Api = 'https://api.github.com'
        if ($UploadApi -eq '') { $UploadApi = 'https://uploads.github.com' }
    }
    if ($Repo -eq '') { $Repo = 'blancodagoat/DejaVu' }
    # A custom -Api without -UploadApi: never send the token to uploads.github.com behind its back.
    if ($UploadApi -eq '') { $UploadApi = $Api }
}
elseif ($Forge -ceq 'forgejo') {
    $IsGitHub = $false
    $TokenName = 'FORGEJO_TOKEN'
    if ($Api -eq '') { $Api = 'https://git.blancodagoat.dev/api/v1' }
    if ($Repo -eq '') { $Repo = 'blancodagoat/DejaVu' }
    $UploadApi = $Api
}
else {
    Stop-With 2 "unknown -Forge: $Forge (expected github or forgejo)"
}
$Api = $Api.TrimEnd('/')
$UploadApi = $UploadApi.TrimEnd('/')

if ($ReleasesJson -ne '' -and -not $DryRun) {
    Stop-With 2 '-ReleasesJson is an offline fixture and needs -DryRun'
}

$Token = ''
if (-not $DryRun) {
    $Token = [string][Environment]::GetEnvironmentVariable($TokenName)
    if ($Token -eq '') { Stop-With 9 "$TokenName is not set" }
}

# Returns the commit sha a rev names in the repo this script lives in, or '' when it names none.
function Resolve-Rev([string]$rev) {
    if ($rev -eq '' -or $rev.StartsWith('-')) { return '' }
    $sha = ''
    try {
        $o = & git -C $RepoRoot rev-parse --verify --quiet "$rev^{commit}" 2>$null
        if ($LASTEXITCODE -eq 0) { $sha = ([string]$o).Trim() }
    }
    catch { $sha = '' }
    if ($sha -cnotmatch '^[0-9a-f]{40}\z') { return '' }
    return $sha
}

$TargetFrom = '-Target'
if ($Target -eq '' -and [string]$env:GITHUB_SHA -ne '') {
    $Target = [string]$env:GITHUB_SHA
    $TargetFrom = 'GITHUB_SHA'
}
if ($Target -eq '') {
    if (-not $DryRun) {
        Stop-With 10 'no target commit: pass -Target <sha of the e1-public commit>'
    }
    # Only a rehearsal may guess the target from the local checkout.
    $Target = Resolve-Rev 'HEAD'
    $TargetFrom = 'HEAD; a real run needs -Target'
    if ($Target -eq '') { $Target = 'HEAD' }
}
if ($DryRun) { Say "DRYRUN: forge $Forge, $Api, $Repo" }
if ($DryRun) { Say "DRYRUN: target $Target (from $TargetFrom)" }

$EncTag = [Uri]::EscapeDataString($Tag)
$EncBranch = [Uri]::EscapeDataString($PublicBranch)
$RepoPath = "/repos/$Repo"
$CommitPath = "$RepoPath/git/commits/$Target"
$BranchPath = "$RepoPath/branches/$EncBranch"
# The branches API names the tip commit.sha on GitHub and commit.id on Forgejo.
if ($IsGitHub) { $BranchShaField = 'sha' } else { $BranchShaField = 'id' }

# ---------------------------------------------------------------- HTTP (curl.exe, token in a temp config)

$TempDir = Join-Path ([IO.Path]::GetTempPath()) ('dejavu-release-' + [guid]::NewGuid().ToString('N'))

function Quote-Curl([string]$s) {
    return '"' + $s.Replace('\', '\\').Replace('"', '\"') + '"'
}

function Get-ContentType([string]$name) {
    if ($name.EndsWith('.exe')) { return 'application/octet-stream' }
    return 'text/plain'
}

# Returns @{ Status; Body }. Never prints the token; the config file holds it. A path that is a
# full URL (a GitHub upload) is used as it is; any other path is relative to -Api. With an
# attachment, Forgejo gets a multipart form and GitHub the raw file with its Content-Type.
function Invoke-Curl([string]$method, [string]$path, [string]$jsonBody, [string]$attachName, [string]$attachPath, [bool]$auth) {
    if (-not (Test-Path -LiteralPath $TempDir)) { [void](New-Item -ItemType Directory -Force -Path $TempDir) }
    $id = [guid]::NewGuid().ToString('N')
    $cfg = Join-Path $TempDir "$id.cfg"
    $out = Join-Path $TempDir "$id.out"
    $url = $path
    if ($path -notmatch '^https?://') { $url = $Api + $path }
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('url = ' + (Quote-Curl $url))
    $lines.Add('request = ' + (Quote-Curl $method))
    $lines.Add('output = ' + (Quote-Curl $out))
    $lines.Add('write-out = "%{http_code}"')
    $lines.Add('silent')
    $lines.Add('show-error')
    $lines.Add('max-time = 600')
    if ($IsGitHub) {
        $lines.Add('header = "Accept: application/vnd.github+json"')
        $lines.Add('header = "X-GitHub-Api-Version: 2022-11-28"')
        $lines.Add('header = "User-Agent: DejaVu-release"')
    }
    else {
        $lines.Add('header = "Accept: application/json"')
    }
    if ($auth) {
        if ($IsGitHub) { $lines.Add('header = ' + (Quote-Curl "Authorization: Bearer $Token")) }
        else { $lines.Add('header = ' + (Quote-Curl "Authorization: token $Token")) }
    }
    if ($jsonBody -ne '') {
        $bodyFile = Join-Path $TempDir "$id.json"
        [IO.File]::WriteAllText($bodyFile, $jsonBody, $Utf8)
        $lines.Add('header = "Content-Type: application/json"')
        $lines.Add('data-binary = ' + (Quote-Curl ('@' + $bodyFile)))
    }
    if ($attachName -ne '') {
        if ($IsGitHub) {
            $lines.Add('header = ' + (Quote-Curl ('Content-Type: ' + (Get-ContentType $attachName))))
            $lines.Add('data-binary = ' + (Quote-Curl ('@' + $attachPath)))
        }
        else { $lines.Add('form = ' + (Quote-Curl ('attachment=@' + $attachPath + ';filename=' + $attachName))) }
    }
    [IO.File]::WriteAllText($cfg, ($lines -join "`n") + "`n", $Utf8)
    $status = ''
    try {
        $status = ([string](& curl.exe --config $cfg)).Trim()
    }
    finally {
        Remove-Item -LiteralPath $cfg -Force -ErrorAction SilentlyContinue
    }
    $text = ''
    if (Test-Path -LiteralPath $out) { $text = [IO.File]::ReadAllText($out) }
    return @{ Status = $status; Body = $text }
}

function Fail-Write([string]$what, $r) {
    $b = [string]$r.Body
    if ($b.Length -gt 500) { $b = $b.Substring(0, 500) + '...' }
    Say "API write failed: $what -> HTTP $($r.Status) $b"
    exit 10
}

# ---------------------------------------------------------------- target check (real run, before any write)

if ($DryRun) {
    Say "DRYRUN: a real run checks GET $Api$CommitPath (anonymous) and that -Target is the tip of $PublicBranch (the local ref, else GET $Api$BranchPath)"
}
else {
    if ($Target -cnotmatch '^[0-9a-f]{40}\z') {
        Stop-With 11 "target $Target is not a full commit sha; pass -Target <sha of the e1-public commit>"
    }
    $BranchSha = Resolve-Rev $PublicBranch
    $rb = $null
    try {
        $r = Invoke-Curl 'GET' $CommitPath '' '' '' $false
        if ($r.Status -eq '200' -and $BranchSha -eq '') { $rb = Invoke-Curl 'GET' $BranchPath '' '' '' $false }
    }
    finally {
        if (Test-Path -LiteralPath $TempDir) { Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
    if ($r.Status -ne '200') {
        Stop-With 11 "target $Target is not on $Repo; push e1-public first (GET $CommitPath -> HTTP $($r.Status))"
    }
    if ($null -ne $rb) {
        # No local ref (the runner): the public repo's branch tip decides.
        $RemoteSha = ''
        if ($rb.Status -eq '200') {
            try { $RemoteSha = [string](Get-Prop (Get-Prop (ConvertFrom-Json $rb.Body) 'commit' $null) $BranchShaField '') }
            catch { $RemoteSha = '' }
        }
        if ($RemoteSha -cnotmatch '^[0-9a-f]{40}\z') {
            Stop-With 12 "cannot read the tip of $PublicBranch on $Repo (GET $BranchPath -> HTTP $($rb.Status)); refusing to release an unchecked target"
        }
        if ($RemoteSha -cne $Target) {
            Stop-With 12 "target $Target is not the tip of $PublicBranch on $Repo ($RemoteSha); tag and release the e1-public tip"
        }
        Say "target $Target is on $Repo and is the tip of $PublicBranch there"
    }
    elseif ($BranchSha -cne $Target) {
        Stop-With 12 "target $Target is not the tip of $PublicBranch ($BranchSha); tag and release the e1-public tip"
    }
    else {
        Say "target $Target is on $Repo and is the tip of $PublicBranch"
    }
}

if ($Setup -eq '') { $Setup = Join-Path $RepoRoot "target\installer\DejaVu-Setup-$Version.exe" }
if ($NotesDir -eq '') { $NotesDir = Join-Path $RepoRoot 'docs\release-notes' }
if ($Notices -eq '') { $Notices = Join-Path $RepoRoot 'THIRD-PARTY-NOTICES.txt' }
if ($CargoToml -eq '') { $CargoToml = Join-Path $RepoRoot 'Cargo.toml' }

$NotesFile = Join-Path $NotesDir "$Tag.md"
$HasNotes = Test-Path -LiteralPath $NotesFile -PathType Leaf
if (-not $IsPre -and -not $HasNotes) {
    Stop-With 3 "no release notes for a final tag: $NotesFile"
}

if (-not (Test-Path -LiteralPath $Setup -PathType Leaf)) {
    Stop-With 4 "setup not found: $Setup"
}

# [workspace.package] version, by line scan; stops at the next [ header.
if (-not (Test-Path -LiteralPath $CargoToml -PathType Leaf)) {
    Stop-With 5 "Cargo.toml not found: $CargoToml"
}
$CargoVersion = ''
$inPackage = $false
foreach ($line in [IO.File]::ReadAllLines($CargoToml)) {
    $t = $line.Trim()
    if ($t.StartsWith('[')) {
        $inPackage = ($t -eq '[workspace.package]')
        continue
    }
    if ($inPackage -and $t -match '^version\s*=\s*"([^"]*)"') {
        $CargoVersion = $Matches[1]
        break
    }
}
if ($CargoVersion -ne $Version) {
    Stop-With 5 "tag version $Version differs from Cargo.toml [workspace.package] version '$CargoVersion'"
}

$ProductVersion = ''
$pv = (Get-Item -LiteralPath $Setup).VersionInfo.ProductVersion
if ($null -ne $pv) { $ProductVersion = ([string]$pv).Trim() }
if ($ProductVersion -eq '') {
    if ($DryRun) {
        Say 'setup has no version resource; checked Cargo.toml only'
    }
    else {
        Stop-With 5 "setup has no version resource: $Setup"
    }
}
elseif ($ProductVersion -ne $Version) {
    Stop-With 5 "tag version $Version differs from the setup's ProductVersion '$ProductVersion'"
}

if (-not (Test-Path -LiteralPath $Notices -PathType Leaf)) {
    Stop-With 6 "notices file not found: $Notices"
}

$SetupName = "DejaVu-Setup-$Version.exe"
$ShaName = "$SetupName.sha256"
$NoticesName = 'THIRD-PARTY-NOTICES.txt'

# Forgejo sits behind Cloudflare's 100 MB request cap. GitHub takes more, but a setup this
# large means the build went wrong (2.0's is about 41 MB), so the cap holds for both.
foreach ($pair in @(@($SetupName, $Setup), @($NoticesName, $Notices))) {
    if ((Get-Item -LiteralPath $pair[1]).Length -gt $MaxAsset) {
        if ($IsGitHub) { Stop-With 7 "asset over the 100 MB cap: $($pair[0]); a 2.0 setup is about 41 MB, so check the build first" }
        Stop-With 7 "asset over Cloudflare's 100 MB cap: $($pair[0]); upload it server-side (see the checklist)"
    }
}

# ---------------------------------------------------------------- assets

if ($OutDir -eq '') {
    if ($DryRun) { $OutDir = Join-Path ([IO.Path]::GetTempPath()) ('dejavu-release-dryrun-' + [guid]::NewGuid().ToString('N')) }
    else { $OutDir = '.' }
}
[void](New-Item -ItemType Directory -Force -Path $OutDir)
$OutDir = (Resolve-Path -LiteralPath $OutDir).ProviderPath
if ($DryRun) { Say "DRYRUN: OutDir $OutDir" }

function Copy-Asset([string]$from, [string]$name) {
    $to = Join-Path $OutDir $name
    if ([IO.Path]::GetFullPath($from) -ne [IO.Path]::GetFullPath($to)) {
        Copy-Item -LiteralPath $from -Destination $to -Force
    }
    return $to
}

# Not Get-FileHash: Windows PowerShell started from pwsh 7 can resolve the wrong utility module.
function Get-Sha256([string]$path) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $fs = [IO.File]::OpenRead($path)
    try { return ([BitConverter]::ToString($sha.ComputeHash($fs)).Replace('-', '')).ToLowerInvariant() }
    finally { $fs.Dispose(); $sha.Dispose() }
}

$SetupOut = Copy-Asset $Setup $SetupName
$NoticesOut = Copy-Asset $Notices $NoticesName
$hash = Get-Sha256 $SetupOut
$ShaOut = Join-Path $OutDir $ShaName
[IO.File]::WriteAllText($ShaOut, "$hash  $SetupName`n", $Utf8)

$Assets = @(
    @{ Name = $SetupName; Path = $SetupOut },
    @{ Name = $ShaName; Path = $ShaOut },
    @{ Name = $NoticesName; Path = $NoticesOut }
)
foreach ($a in $Assets) {
    $a.Size = (Get-Item -LiteralPath $a.Path).Length
    $a.Sha256 = Get-Sha256 $a.Path
}

# ---------------------------------------------------------------- release text

$Title = "DejaVu $Version"
if ($HasNotes) { $Body = [IO.File]::ReadAllText($NotesFile) }
else { $Body = "Prerelease $Tag. Betas never show up in the update check." }

$CreateJson = '{"draft":true,"prerelease":' + (Get-BoolText $IsPre) +
    ',"tag_name":' + (ConvertTo-JsonText $Tag) +
    ',"name":' + (ConvertTo-JsonText $Title) +
    ',"target_commitish":' + (ConvertTo-JsonText $Target) +
    ',"body":' + (ConvertTo-JsonText $Body) + '}'

function Read-Releases([string]$text) {
    if ($text.Trim() -eq '') { return @() }
    $parsed = ConvertFrom-Json $text
    $items = @($parsed | Where-Object { $null -ne $_ })
    # PowerShell 7 hands an array back as one object; flatten it.
    $flat = New-Object System.Collections.Generic.List[object]
    foreach ($i in $items) {
        if ($i -is [System.Array]) { foreach ($j in $i) { $flat.Add($j) } } else { $flat.Add($i) }
    }
    return @($flat.ToArray())
}

function Get-PageUrl($release) {
    return [string](Get-Prop $release 'html_url' '')
}

$Base = "$RepoPath/releases"

# GitHub deletes an asset by its own id; Forgejo under its release.
function Get-AssetDeletePath($rid, $aid) {
    if ($IsGitHub) { return "$Base/assets/$aid" }
    return "$Base/$rid/assets/$aid"
}

# GitHub takes uploads on its own host (-UploadApi); Forgejo on -Api.
function Get-UploadPath($rid, [string]$name) {
    $enc = [Uri]::EscapeDataString($name)
    if ($IsGitHub) { return "$UploadApi$Base/$rid/assets?name=$enc" }
    return "$Base/$rid/assets?name=$enc"
}

# ---------------------------------------------------------------- reads (anonymous GETs in a dry run)

$Existing = @()
$Lookup = $null
$Stale = @()
if ($IsGitHub) {
    $TagUrlPath = "$Base/tags/$EncTag"
    $ListPath = "$Base`?per_page=10"
    $WindowQuery = '?per_page=10'
    # GitHub's list shows drafts to a token with push access; it has no draft filter.
    $DraftsPath = "$Base`?per_page=100"
}
else {
    $TagUrlPath = "$Base/tags/$Tag"
    $ListPath = "$Base`?limit=10"
    $WindowQuery = '?limit=10'
    $DraftsPath = "$Base`?draft=true&limit=50"
}
$TagRefPath = "$RepoPath/git/ref/tags/$EncTag"

# GitHub: the commit a tag names, following annotated tag objects; '' when there is no such tag.
function Resolve-RemoteTag([bool]$auth) {
    if ($DryRun) { Say "DRYRUN: GET $Api$TagRefPath" }
    $r = Invoke-Curl 'GET' $TagRefPath '' '' '' $auth
    if ($r.Status -eq '404') { return '' }
    if ($r.Status -ne '200') {
        Say "API read failed: GET $TagRefPath -> HTTP $($r.Status)"
        exit 10
    }
    $obj = $null
    try { $obj = Get-Prop (ConvertFrom-Json $r.Body) 'object' $null } catch { $obj = $null }
    for ($i = 0; $i -lt 5; $i++) {
        $type = [string](Get-Prop $obj 'type' '')
        $sha = [string](Get-Prop $obj 'sha' '')
        if ($sha -cnotmatch '^[0-9a-f]{40}\z') { break }
        if ($type -ceq 'commit') { return $sha }
        if ($type -cne 'tag') { break }
        $p = "$RepoPath/git/tags/$sha"
        if ($DryRun) { Say "DRYRUN: GET $Api$p" }
        $r = Invoke-Curl 'GET' $p '' '' '' $auth
        if ($r.Status -ne '200') {
            Say "API read failed: GET $p -> HTTP $($r.Status)"
            exit 10
        }
        try { $obj = Get-Prop (ConvertFrom-Json $r.Body) 'object' $null } catch { $obj = $null }
    }
    Stop-With 13 "tag $Tag already exists on $Repo but does not name a commit; delete the tag or release its commit"
}

try {
    if ($ReleasesJson -ne '') {
        Say "DRYRUN: reading releases from $ReleasesJson (no network)"
        $Existing = Read-Releases ([IO.File]::ReadAllText($ReleasesJson))
        foreach ($r in $Existing) {
            if ((Get-Prop $r 'tag_name' '') -ceq $Tag) { $Lookup = $r; break }
        }
        if ($IsGitHub) {
            Say "DRYRUN: a real run checks GET $Api$TagRefPath (a tag $Tag that exists must point at the target)"
        }
    }
    else {
        $auth = -not $DryRun
        if ($DryRun) { Say "DRYRUN: GET $Api$TagUrlPath" }
        $r = Invoke-Curl 'GET' $TagUrlPath '' '' '' $auth
        if ($r.Status -eq '200') { $Lookup = (Read-Releases $r.Body) | Select-Object -First 1 }
        elseif ($r.Status -ne '404') {
            Say "API read failed: GET $TagUrlPath -> HTTP $($r.Status)"
            exit 10
        }
        if ($IsGitHub) {
            # Publishing a draft creates its tag at target_commitish, but ignores it when the tag exists.
            $tagSha = Resolve-RemoteTag $auth
            if ($tagSha -ne '') {
                if ($tagSha -cne $Target) {
                    Stop-With 13 "tag $Tag already exists on $Repo at $tagSha, not at the target $Target; delete the tag or release its commit"
                }
                Say "tag $Tag exists on $Repo at the target"
            }
        }
        if ($DryRun) { Say "DRYRUN: GET $Api$ListPath" }
        $r = Invoke-Curl 'GET' $ListPath '' '' '' $auth
        if ($r.Status -ne '200') {
            Say "API read failed: GET $ListPath -> HTTP $($r.Status)"
            exit 10
        }
        $Existing = Read-Releases $r.Body
        if ($null -eq $Lookup -and $DryRun -and $IsGitHub) {
            Say "DRYRUN: (a leftover draft for $Tag is only visible with the token; a real run reuses it and deletes its old assets first)"
        }
        if ($null -eq $Lookup -and -not $DryRun) {
            # A draft has no tag yet, so the tag lookup misses it; the authenticated list shows drafts.
            $r = Invoke-Curl 'GET' $DraftsPath '' '' '' $true
            if ($r.Status -eq '200') {
                foreach ($d in (Read-Releases $r.Body)) {
                    if ((Get-Prop $d 'tag_name' '') -ceq $Tag) { $Lookup = $d; break }
                }
            }
            elseif ($IsGitHub) {
                # Without it a leftover draft would get a twin; GitHub's list must answer.
                Say "API read failed: GET $DraftsPath -> HTTP $($r.Status)"
                exit 10
            }
        }
    }

    $ReuseId = $null
    if ($null -ne $Lookup) {
        if (-not (Get-Prop $Lookup 'draft' $false)) {
            Stop-With 8 "tag $Tag already has a published release: $(Get-PageUrl $Lookup)"
        }
        $ReuseId = Get-Prop $Lookup 'id' 0
        $Stale = @(Get-Prop $Lookup 'assets' @())
        Say "reuse draft release $ReuseId for $Tag"
    }

    # ------------------------------------------------------------ the update-check window (clients read 10)
    $sim = New-Object System.Collections.Generic.List[object]
    $sim.Add(@{ Tag = $Tag; Final = (-not $IsPre) })
    foreach ($r in $Existing) {
        $t = [string](Get-Prop $r 'tag_name' '')
        if ($t -ceq $Tag) { continue }
        $final = (-not (Get-Prop $r 'draft' $false)) -and (-not (Get-Prop $r 'prerelease' $false))
        $sim.Add(@{ Tag = $t; Final = $final })
    }
    $bestIndex = -1
    $bestVer = $null
    for ($i = 0; $i -lt $sim.Count; $i++) {
        $e = $sim[$i]
        if (-not $e.Final) { continue }
        if ($e.Tag -cnotmatch '^v([0-9]+)\.([0-9]+)(\.([0-9]+))?(\.([0-9]+))?$') { continue }
        $third = 0
        if ($Matches[4]) { $third = [int]$Matches[4] }
        $v = New-Object System.Version ([int]$Matches[1]), ([int]$Matches[2]), $third
        if ($null -eq $bestVer -or $v -gt $bestVer) { $bestVer = $v; $bestIndex = $i }
    }
    $window = ''
    if ($bestIndex -ge 0) { $window = "DRYRUN: newest final after publish: $($sim[$bestIndex].Tag)" }
    else { $window = 'DRYRUN: newest final after publish: (none in the list)' }
    $newer = $sim.Count
    if ($bestIndex -ge 0) { $newer = $bestIndex }
    # GitHub's Latest goes to the new release only when it is a final and the newest final.
    $MakeLatest = (-not $IsPre) -and $bestIndex -eq 0
    if ($IsGitHub) { $PublishJson = '{"draft":false,"make_latest":' + (ConvertTo-JsonText (Get-BoolText $MakeLatest)) + '}' }
    else { $PublishJson = '{"draft":false}' }
    $WindowWarning = "$newer releases would be newer than the newest final; update checks read $WindowQuery and would miss it. Publish a final or remove drafts and prereleases first."

    # ------------------------------------------------------------ writes
    if ($DryRun) {
        if ($null -ne $ReuseId) {
            foreach ($a in $Stale) {
                Say ("DRYRUN: DELETE {0} ({1})" -f (Get-AssetDeletePath $ReuseId (Get-Prop $a 'id' 0)), (Get-Prop $a 'name' ''))
            }
            Say ("DRYRUN: PATCH {0}/{1} {2}" -f $Base, $ReuseId, (Short $CreateJson))
            $rid = $ReuseId
        }
        else {
            Say ("DRYRUN: POST {0} {1}" -f $Base, (Short $CreateJson))
            $rid = '<id>'
        }
        foreach ($a in $Assets) {
            if ($IsGitHub) {
                Say ("DRYRUN: POST {0} Content-Type {1}, {2} bytes" -f (Get-UploadPath $rid $a.Name), (Get-ContentType $a.Name), $a.Size)
            }
            else {
                Say ("DRYRUN: POST {0}/{1}/assets?name={2} multipart attachment, {3} bytes" -f $Base, $rid, $a.Name, $a.Size)
            }
        }
        if ($IsGitHub) { Say ("DRYRUN: GET {0}/{1} (verify every asset name, byte size and upload state, and its SHA-256 when GitHub gives a digest)" -f $Base, $rid) }
        else { Say ("DRYRUN: GET {0}/{1} (verify every asset name and byte size)" -f $Base, $rid) }
        Say ("DRYRUN: PATCH {0}/{1} {2}" -f $Base, $rid, $PublishJson)
        Say $window
        if ($newer -ge 10) { Say "DRYRUN: WARNING $WindowWarning" }
        exit 0
    }

    if ($null -ne $ReuseId) {
        foreach ($a in $Stale) {
            $r = Invoke-Curl 'DELETE' (Get-AssetDeletePath $ReuseId (Get-Prop $a 'id' 0)) '' '' '' $true
            if ($r.Status -ne '204' -and $r.Status -ne '200') { Fail-Write "DELETE stale asset $(Get-Prop $a 'name' '')" $r }
        }
        $r = Invoke-Curl 'PATCH' "$Base/$ReuseId" $CreateJson '' '' $true
        if ($r.Status -ne '200') { Fail-Write "PATCH draft $ReuseId" $r }
        $id = $ReuseId
    }
    else {
        $r = Invoke-Curl 'POST' $Base $CreateJson '' '' $true
        if ($r.Status -ne '201' -and $r.Status -ne '200') { Fail-Write 'POST release' $r }
        $id = (Get-Prop (ConvertFrom-Json $r.Body) 'id' 0)
        if (-not $id) { Fail-Write 'POST release (no id in the answer)' $r }
    }
    Say "draft release $id"

    foreach ($a in $Assets) {
        $r = Invoke-Curl 'POST' (Get-UploadPath $id $a.Name) '' $a.Name $a.Path $true
        if ($r.Status -ne '201' -and $r.Status -ne '200') { Fail-Write "POST asset $($a.Name); the draft $id is left unpublished" $r }
        Say "uploaded $($a.Name) ($($a.Size) bytes)"
    }

    $r = Invoke-Curl 'GET' "$Base/$id" '' '' '' $true
    if ($r.Status -ne '200') { Fail-Write "GET release $id" $r }
    $rel = ConvertFrom-Json $r.Body
    $have = @{}
    foreach ($a in @(Get-Prop $rel 'assets' @())) { $have[[string](Get-Prop $a 'name' '')] = $a }
    foreach ($a in $Assets) {
        $f = $null
        if ($have.ContainsKey($a.Name)) { $f = $have[$a.Name] }
        if ($null -eq $f -or [long](Get-Prop $f 'size' -1) -ne [long]$a.Size) {
            Say "verification failed: $($a.Name) is missing or has the wrong size on the draft; the draft $id is left unpublished"
            exit 10
        }
        if ($IsGitHub) {
            $state = [string](Get-Prop $f 'state' '')
            if ($state -cne 'uploaded') {
                Say "verification failed: $($a.Name) is in state '$state', not uploaded; the draft $id is left unpublished"
                exit 10
            }
            $digest = [string](Get-Prop $f 'digest' '')
            if ($digest -ne '' -and $digest -cne "sha256:$($a.Sha256)") {
                Say "verification failed: $($a.Name) has the digest $digest, not sha256:$($a.Sha256); the draft $id is left unpublished"
                exit 10
            }
        }
    }

    $r = Invoke-Curl 'PATCH' "$Base/$id" $PublishJson '' '' $true
    if ($r.Status -ne '200') { Fail-Write "PATCH publish $id" $r }
    $pub = ConvertFrom-Json $r.Body
    Say "published: $(Get-PageUrl $pub)"
    if ($newer -ge 10) { Say "WARNING: $WindowWarning" }
    if ($IsGitHub -and $MakeLatest) {
        $r = Invoke-Curl 'GET' "$Base/latest" '' '' '' $true
        $latest = ''
        if ($r.Status -eq '200') {
            try { $latest = [string](Get-Prop (ConvertFrom-Json $r.Body) 'tag_name' '') } catch { $latest = '' }
        }
        if ($latest -cne $Tag) {
            Say "$Tag is published but GitHub's Latest is '$latest' (GET $Base/latest -> HTTP $($r.Status)); fix it with: gh release edit $Tag --repo $Repo --latest"
            exit 14
        }
        Say "$Tag is GitHub's Latest"
    }
    exit 0
}
finally {
    if (Test-Path -LiteralPath $TempDir) { Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue }
}
