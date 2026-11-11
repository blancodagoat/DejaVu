<#
.SYNOPSIS
  Scans files for strings that name the build PC. Exit 0 and "clean: <file>" per file when none
  are found, exit 1 with the matches and byte offsets otherwise.
.DESCRIPTION
  Run on DejaVu.exe before it is packaged (the setup is LZMA-compressed, so scanning it proves
  little). Looks for the user name (4+ characters, not a generic word, whole word only), "Users\" and "Users/", "dejavu-dev", an absolute
  .cargo\registry path, the forbidden assistant and vendor names, and an absolute .pdb path.
  Text is searched as ASCII and as UTF-16LE.
#>
param(
    [Parameter(Mandatory = $true)][string[]]$Path
)
$ErrorActionPreference = 'Stop'

# The forbidden names are held hex-encoded only, so this file does not contain them.
$forbiddenHex = @('636c61756465', '616e7468726f706963')
function Unhex([string]$h) {
    $b = for ($i = 0; $i -lt $h.Length; $i += 2) { [Convert]::ToByte($h.Substring($i, 2), 16) }
    [Text.Encoding]::ASCII.GetString([byte[]]$b)
}

# Each entry: label, literal text (matched as ASCII and UTF-16LE) or a raw ASCII regex.
$literals = New-Object System.Collections.Generic.List[object]
function AddLiteral([string]$label, [string]$text, [bool]$ignoreCase, [bool]$wholeWord = $false) {
    if ([string]::IsNullOrEmpty($text)) { return }
    $literals.Add([pscustomobject]@{ Label = $label; Text = $text; IgnoreCase = $ignoreCase; Whole = $wholeWord })
}
# A short or generic account name ('user', 'admin', 'runner') would flag clean files, so the
# name is only checked when it is 4+ characters, not a common word, and stands as a whole word.
$genericNames = @('user', 'users', 'admin', 'administrator', 'runner', 'default', 'public', 'builder', 'system', 'guest', 'build')
if ($env:USERNAME -and $env:USERNAME.Length -ge 4 -and ($genericNames -notcontains $env:USERNAME.ToLowerInvariant())) {
    AddLiteral 'user name' $env:USERNAME $true $true
}
AddLiteral 'Users\' 'Users\' $false
AddLiteral 'Users/' 'Users/' $false
AddLiteral 'dejavu-dev' 'dejavu-dev' $true
foreach ($h in $forbiddenHex) { AddLiteral 'forbidden name' (Unhex $h) $true }

$regexes = @(
    @{ Label = 'absolute .cargo registry path'; Pattern = '(?:[A-Za-z]:|/)[^\x00\r\n]{0,260}?\.cargo[\x5c/]registry' },
    @{ Label = 'absolute .pdb path'; Pattern = '[A-Za-z]:[\x5c/][^\x00\r\n]{0,260}?\.pdb' }
)

function Wide([string]$s) { ($s.ToCharArray() | ForEach-Object { [regex]::Escape([string]$_) + '\x00' }) -join '' }
function Word([string]$pattern, [bool]$wide) {
    if ($wide) { return '(?<![A-Za-z0-9]\x00)' + $pattern + '(?![A-Za-z0-9]\x00)' }
    '(?<![A-Za-z0-9])' + $pattern + '(?![A-Za-z0-9])'
}

$failed = $false
foreach ($file in $Path) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { Write-Host "missing: $file"; $failed = $true; continue }
    $bytes = [IO.File]::ReadAllBytes($file)
    $text = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
    $hits = New-Object System.Collections.Generic.List[string]
    $add = {
        param($label, $pattern, $opts)
        $n = 0
        foreach ($m in [regex]::Matches($text, $pattern, $opts)) {
            $n++
            if ($n -le 5) {
                $shown = ($m.Value -replace '\x00', '') -replace '[^\x20-\x7e]', '?'
                if ($shown.Length -gt 120) { $shown = $shown.Substring(0, 120) }
                $hits.Add(('  {0} at offset {1}: {2}' -f $label, $m.Index, $shown))
            }
        }
    }
    foreach ($l in $literals) {
        $opts = if ($l.IgnoreCase) { 'IgnoreCase' } else { 'None' }
        $ascii = [regex]::Escape($l.Text)
        $wide = Wide $l.Text
        if ($l.Whole) { $ascii = Word $ascii $false; $wide = Word $wide $true }
        & $add $l.Label $ascii $opts
        & $add ($l.Label + ' (UTF-16)') $wide $opts
    }
    foreach ($r in $regexes) { & $add $r.Label $r.Pattern 'None' }
    if ($hits.Count -gt 0) {
        Write-Host "FOUND build-PC strings in ${file}:"
        $hits | ForEach-Object { Write-Host $_ }
        $failed = $true
    } else {
        Write-Host "clean: $file"
    }
}
if ($failed) { exit 1 }
exit 0
