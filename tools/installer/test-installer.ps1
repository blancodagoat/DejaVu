<#
.SYNOPSIS
Sandboxed install, upgrade and uninstall tests for the DejaVu setup.

.DESCRIPTION
Builds two test setups (build.ps1 -Test <id>) from a fake DejaVu.exe (a copy of a small
system exe, never run) and runs them silently. Test builds use their own AppId, a sandbox
Run key under HKCU\Software\DejaVuInstallerTest-<id>, their own mutex and quit event, and an
install folder under a temp dir, so the real Run value, mutex, quit event and user data are
never read-modify-written, signalled or taken. A real (non-test) setup is never run.

Exit code 0 when every check passed. A SKIP line is a check that did not run.
#>
param(
    [string]$Id,
    [string]$Iscc,
    [string]$OldExe = 'D:\Projects\dejavu-1.5\publish\v1.5.2\DejaVu.exe'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

if (-not $Id) { $Id = ([guid]::NewGuid().ToString('N')).Substring(0, 8) }
if ($Id -notmatch '^[A-Za-z0-9-]{1,32}$') { throw "bad -Id: $Id" }

$build = Join-Path $PSScriptRoot 'build.ps1'
$fakeInstance = Join-Path $PSScriptRoot 'fake-instance.ps1'
$root = Join-Path ([IO.Path]::GetTempPath()) "dejavu-installer-test-$Id"
$app = Join-Path $root 'app'
$appExe = Join-Path $app 'DejaVu.exe'
$sandboxRoot = "HKCU:\Software\DejaVuInstallerTest-$Id"
$runKey = "$sandboxRoot\Run"
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\DejaVuTest-${Id}_is1"
$group = Join-Path ([Environment]::GetFolderPath('Programs')) "DejaVu Test $Id"
$shortcut = Join-Path $group "DejaVu Test $Id.lnk"
$mutexName = "Local\DejaVuTest-$Id.SingleInstance"
$quitName = "Local\DejaVuTest-$Id.Quit"
$realRunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

$script:failures = 0
$script:skips = @()
$script:fakes = @()
$script:logN = 0

function Check([bool]$Ok, [string]$What) {
    if ($Ok) { Write-Output "  ok   $What" } else { Write-Output "  FAIL $What"; $script:failures++ }
}
function Skip([string]$What) { Write-Output "  SKIP $What"; $script:skips += $What }

# Live state: read only. Run data, config hash, DejaVu processes (whoever owns the real mutex).
function Live-State {
    $run = '<absent>'
    $p = Get-ItemProperty -LiteralPath $realRunKey -Name DejaVu -ErrorAction SilentlyContinue
    if ($p) { $run = [string]$p.DejaVu }
    $cfg = Join-Path $env:APPDATA 'DejaVu\config.json'
    $hash = '<absent>'
    if (Test-Path -LiteralPath $cfg) { $hash = (Get-FileHash -LiteralPath $cfg -Algorithm SHA256).Hash }
    $procs = @(Get-Process -Name 'DejaVu*' -ErrorAction SilentlyContinue | ForEach-Object {
            $start = ''
            try { $start = $_.StartTime.ToString('o') } catch { }
            "$($_.Id)@$start"
        })
    [pscustomobject]@{ Run = $run; Config = $hash; Procs = $procs }
}

function Sandbox-Run {
    $p = Get-ItemProperty -LiteralPath $runKey -Name DejaVu -ErrorAction SilentlyContinue
    if ($p) { return [string]$p.DejaVu }
    return $null
}
function Set-SandboxRun([string]$Data) {
    if (-not (Test-Path -LiteralPath $runKey)) { New-Item -Path $runKey -Force | Out-Null }
    Set-ItemProperty -LiteralPath $runKey -Name DejaVu -Value $Data -Type String
}
function Clear-SandboxRun {
    if (Test-Path -LiteralPath $runKey) { Remove-ItemProperty -LiteralPath $runKey -Name DejaVu -ErrorAction SilentlyContinue }
}

function Snapshot {
    $files = ''
    if (Test-Path -LiteralPath $app) {
        $files = (Get-ChildItem -LiteralPath $app -Recurse -File | Sort-Object FullName | ForEach-Object {
                "$($_.FullName)|$($_.Length)|$($_.LastWriteTimeUtc.Ticks)"
            }) -join "`n"
    }
    $ver = ''
    $u = Get-ItemProperty -LiteralPath $uninstallKey -ErrorAction SilentlyContinue
    if ($u) { $ver = [string]$u.DisplayVersion }
    "files:$files`nrun:$(Sandbox-Run)`nentry:$ver`nshortcut:$(Test-Path -LiteralPath $shortcut)"
}

function Run-Setup([string]$Setup, [string[]]$Extra) {
    if ((Split-Path -Leaf $Setup) -notlike "DejaVuTest-$Id-Setup.exe") { throw "refusing to run a non-test setup: $Setup" }
    $script:logN++
    $log = Join-Path $root "setup-$($script:logN).log"
    $argv = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/DIR=`"$app`"", "/LOG=`"$log`"") + $Extra
    $p = Start-Process -FilePath $Setup -ArgumentList $argv -PassThru -Wait
    [pscustomobject]@{ Code = $p.ExitCode; Log = $log }
}

function Run-Uninstall([string[]]$Extra) {
    $unins = Join-Path $app 'unins000.exe'
    if (-not (Test-Path -LiteralPath $unins)) { return -1 }
    $script:logN++
    $log = Join-Path $root "uninstall-$($script:logN).log"
    $argv = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=`"$log`"") + $Extra
    $p = Start-Process -FilePath $unins -ArgumentList $argv -PassThru -Wait
    # The uninstaller hands over to a copy of itself in %TEMP%; wait for it to finish.
    $deadline = (Get-Date).AddSeconds(60)
    while ((Get-Date) -lt $deadline) {
        if (-not (Test-Path -LiteralPath $unins)) { break }
        if (@(Get-Process -Name '_iu*' -ErrorAction SilentlyContinue).Count -eq 0 -and
            ((Get-Date) - $p.ExitTime).TotalSeconds -gt 5) { break }
        Start-Sleep -Milliseconds 250
    }
    return $p.ExitCode
}

function Start-Fake([switch]$IgnoreQuit) {
    $ready = Join-Path $root ("ready-" + [guid]::NewGuid().ToString('N') + '.txt')
    $argv = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$fakeInstance`"",
        '-Mutex', $mutexName, '-QuitEvent', $quitName, '-ReadyFile', "`"$ready`"", '-TimeoutSec', '120')
    if ($IgnoreQuit) { $argv += '-IgnoreQuit' }
    $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $argv -WindowStyle Hidden -PassThru
    $script:fakes += $p
    $deadline = (Get-Date).AddSeconds(30)
    while (-not (Test-Path -LiteralPath $ready)) {
        if ((Get-Date) -gt $deadline -or $p.HasExited) { throw 'fake instance did not start' }
        Start-Sleep -Milliseconds 100
    }
    return $p
}

function Log-Has([string]$Log, [string]$Text) {
    (Test-Path -LiteralPath $Log) -and ((Get-Content -LiteralPath $Log -Raw).Contains($Text))
}

$before = Live-State
Write-Output "test id $Id, temp $root"
Write-Output "live before: Run=$($before.Run) config=$($before.Config) procs=$($before.Procs -join ',')"

try {
    if (Test-Path -LiteralPath $sandboxRoot) { throw "sandbox key already exists: $sandboxRoot" }
    New-Item -ItemType Directory -Force -Path $root | Out-Null
    $fakeDir = Join-Path $root 'fake'
    New-Item -ItemType Directory -Force -Path $fakeDir | Out-Null
    $fakeExe = Join-Path $fakeDir 'DejaVu.exe'
    Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\where.exe') -Destination $fakeExe
    # A data dir like %APPDATA%\DejaVu; setup is never told about it.
    $data = Join-Path $root 'data\DejaVu'
    New-Item -ItemType Directory -Force -Path $data | Out-Null
    Set-Content -LiteralPath (Join-Path $data 'config.json') -Value '{"hotkey":"Alt+F10"}' -Encoding Ascii
    $dataHash = (Get-FileHash -LiteralPath (Join-Path $data 'config.json')).Hash

    $isccArg = @()
    if ($Iscc) { $isccArg = @('-Iscc', $Iscc) }
    $setup1 = & $build -Exe $fakeExe -Version '2.0.0-beta.1' -Test $Id -OutDir (Join-Path $root 'out1') @isccArg | Select-Object -Last 1
    if ($LASTEXITCODE -ne 0) { throw "build 1 failed ($LASTEXITCODE)" }
    $setup2 = & $build -Exe $fakeExe -Version '2.0.0-beta.2' -Test $Id -OutDir (Join-Path $root 'out2') @isccArg | Select-Object -Last 1
    if ($LASTEXITCODE -ne 0) { throw "build 2 failed ($LASTEXITCODE)" }

    Write-Output '1. fresh install, autostart off'
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($setup1))
    Check ($text -match 'requestedExecutionLevel\s+level="asInvoker"') 'setup manifest is asInvoker (no UAC)'
    Check ($text -notmatch 'level="(requireAdministrator|highestAvailable)"') 'setup manifest never asks for admin'
    $r = Run-Setup $setup1 @()
    Check ($r.Code -eq 0) "setup exit 0 (got $($r.Code))"
    Check (Test-Path -LiteralPath $appExe) 'DejaVu.exe installed'
    Check (Test-Path -LiteralPath (Join-Path $app 'LICENSE')) 'LICENSE installed'
    Check ($null -eq (Sandbox-Run)) 'sandbox Run value absent'
    Check (Test-Path -LiteralPath $shortcut) 'Start Menu shortcut in the test group'
    $u = Get-ItemProperty -LiteralPath $uninstallKey -ErrorAction SilentlyContinue
    Check ($null -ne $u) 'HKCU uninstall entry for the test AppId'
    Check (Log-Has $r.Log 'autostart: no Run value, left off') 'log says autostart stays off'

    Write-Output '5. upgrade 2.0 to 2.0.x'
    $r = Run-Setup $setup2 @()
    Check ($r.Code -eq 0) "setup exit 0 (got $($r.Code))"
    $entries = @(Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' | Where-Object {
            (Get-ItemProperty -LiteralPath $_.PSPath -ErrorAction SilentlyContinue).PSObject.Properties['DisplayName'] -and
            (Get-ItemProperty -LiteralPath $_.PSPath).DisplayName -eq "DejaVu Test $Id"
        })
    Check ($entries.Count -eq 1) "one uninstall entry (got $($entries.Count))"
    $u = Get-ItemProperty -LiteralPath $uninstallKey -ErrorAction SilentlyContinue
    Check ($u -and $u.DisplayVersion -eq '2.0.0-beta.2') 'uninstall entry has the new version'
    Check ($null -eq (Sandbox-Run)) 'sandbox Run value still absent'

    Write-Output '3. running instance, consent'
    Set-SandboxRun "`"$appExe`""
    $fake = Start-Fake
    $snap = Snapshot
    $r = Run-Setup $setup1 @()
    Check ($r.Code -ne 0) "silent setup without /CLOSEDEJAVU stops (exit $($r.Code))"
    Check (-not $fake.HasExited) 'the instance was not closed'
    Check ((Snapshot) -eq $snap) 'app folder, sandbox Run value and entry unchanged'
    $r = Run-Setup $setup1 @('/CLOSEDEJAVU')
    Check ($r.Code -eq 0) "setup with /CLOSEDEJAVU completes (exit $($r.Code))"
    Check ($fake.WaitForExit(5000)) 'the instance quit on the quit event'
    Check (Log-Has $r.Log 'quit event set') 'log shows the quit event was set'
    $u = Get-ItemProperty -LiteralPath $uninstallKey -ErrorAction SilentlyContinue
    Check ($u -and $u.DisplayVersion -eq '2.0.0-beta.1') 'install went through'

    Write-Output '4. running instance that ignores the quit event'
    $fake = Start-Fake -IgnoreQuit
    $snap = Snapshot
    $t0 = Get-Date
    $r = Run-Setup $setup2 @('/CLOSEDEJAVU')
    $secs = ((Get-Date) - $t0).TotalSeconds
    Check ($r.Code -ne 0) "setup gives up (exit $($r.Code))"
    Check ($secs -ge 14 -and $secs -lt 40) ("waited about 15 s ({0:N1} s)" -f $secs)
    Check (-not $fake.HasExited) 'the instance was never killed'
    Check ((Snapshot) -eq $snap) 'nothing changed'
    Check (Log-Has $r.Log 'Quit DejaVu from its tray icon, then run setup again.') 'log has the tray message'

    Write-Output '6c. uninstall while the instance runs, silent without /CLOSEDEJAVU'
    $snap = Snapshot
    [void](Run-Uninstall @())
    Check ((Snapshot) -eq $snap) 'uninstall stopped, nothing removed'
    $fake.Kill(); [void]$fake.WaitForExit(5000)

    Write-Output '6a. uninstall, Run value pointing elsewhere'
    $elsewhere = '"C:\Elsewhere\DejaVu.exe"'
    Set-SandboxRun $elsewhere
    [void](Run-Uninstall @())
    Check (-not (Test-Path -LiteralPath $app)) 'app folder gone'
    Check (-not (Test-Path -LiteralPath $shortcut)) 'shortcut gone'
    Check (-not (Test-Path -LiteralPath $uninstallKey)) 'uninstall entry gone'
    Check ((Sandbox-Run) -eq $elsewhere) 'Run value pointing elsewhere kept'
    Check ((Get-FileHash -LiteralPath (Join-Path $data 'config.json')).Hash -eq $dataHash) 'fake data dir untouched'

    Write-Output '2. upgrade from 1.x, autostart on'
    $oldDir = Join-Path $root 'old'
    New-Item -ItemType Directory -Force -Path $oldDir | Out-Null
    $old = Join-Path $oldDir 'DejaVu.exe'
    $sibling = Join-Path $oldDir 'DejaVu (2).exe'
    $decoyName = Join-Path $oldDir 'DejaVu (3).exe'
    $decoyOther = Join-Path $oldDir 'DejaVu-notes.exe'
    $haveOld = (Test-Path -LiteralPath $OldExe) -and
        ((Get-Item -LiteralPath $OldExe).VersionInfo.ProductName.Trim() -eq 'DejaVu') -and
        ((Get-Item -LiteralPath $OldExe).VersionInfo.ProductMajorPart -lt 2)
    if ($haveOld) {
        Copy-Item -LiteralPath $OldExe -Destination $old
        Copy-Item -LiteralPath $OldExe -Destination $sibling
    } else {
        Copy-Item -LiteralPath $fakeExe -Destination $old
    }
    # Same name pattern but not DejaVu inside, and a DejaVu-ish name outside the pattern.
    Copy-Item -LiteralPath $fakeExe -Destination $decoyName
    if ($haveOld) { Copy-Item -LiteralPath $OldExe -Destination $decoyOther } else { Copy-Item -LiteralPath $fakeExe -Destination $decoyOther }
    $oldRun = "`"$old`""
    Set-SandboxRun $oldRun
    $r = Run-Setup $setup2 @()
    Check ($r.Code -eq 0) "setup exit 0 (got $($r.Code))"
    Check ((Sandbox-Run) -ceq "`"$appExe`"") 'Run value moved to the installed exe (quoted)'
    Check (Log-Has $r.Log "autostart: old Run data: $oldRun") 'log records the old Run data'
    Check (Test-Path -LiteralPath $old) 'without /REMOVEOLD the old exe stays'
    Set-SandboxRun $oldRun
    $r = Run-Setup $setup2 @('/REMOVEOLD')
    Check ($r.Code -eq 0) "setup /REMOVEOLD exit 0 (got $($r.Code))"
    Check ((Sandbox-Run) -ceq "`"$appExe`"") 'Run value moved again'
    if ($haveOld) {
        Check (-not (Test-Path -LiteralPath $old)) 'with /REMOVEOLD the old 1.x exe is deleted'
        Check (-not (Test-Path -LiteralPath $sibling)) 'its 1.x sibling DejaVu (2).exe is deleted'
        Check (Test-Path -LiteralPath $decoyOther) 'a 1.x exe under another name (DejaVu-notes.exe) stays'
    } else {
        Skip "no 1.x exe at ${OldExe}: the delete-old-copy check did not run"
        Check (Test-Path -LiteralPath $old) 'a DejaVu.exe that is not 1.x stays even with /REMOVEOLD'
    }
    Check (Test-Path -LiteralPath $decoyName) 'DejaVu (3).exe that is not DejaVu stays'
    Check ((Get-FileHash -LiteralPath (Join-Path $data 'config.json')).Hash -eq $dataHash) 'fake data dir untouched'

    Write-Output '6b. uninstall, Run value pointing at the app (other case)'
    Set-SandboxRun ("`"$appExe`"").ToUpperInvariant()
    [void](Run-Uninstall @())
    Check (-not (Test-Path -LiteralPath $app)) 'app folder gone'
    Check ($null -eq (Sandbox-Run)) 'Run value that pointed at the app deleted'
    Check (-not (Test-Path -LiteralPath $shortcut)) 'shortcut gone'
    Check ((Get-FileHash -LiteralPath (Join-Path $data 'config.json')).Hash -eq $dataHash) 'fake data dir untouched'
} catch {
    Write-Output "  FAIL $($_.Exception.Message) at line $($_.InvocationInfo.ScriptLineNumber)"
    $script:failures++
} finally {
    foreach ($f in $script:fakes) { if (-not $f.HasExited) { try { $f.Kill(); [void]$f.WaitForExit(5000) } catch { } } }
    if (Test-Path -LiteralPath (Join-Path $app 'unins000.exe')) { [void](Run-Uninstall @('/CLOSEDEJAVU')) }
    if (Test-Path -LiteralPath $sandboxRoot) { Remove-Item -LiteralPath $sandboxRoot -Recurse -Force }
    if (Test-Path -LiteralPath $uninstallKey) { Remove-Item -LiteralPath $uninstallKey -Recurse -Force }
    if (Test-Path -LiteralPath $group) { Remove-Item -LiteralPath $group -Recurse -Force }
    for ($i = 0; $i -lt 20 -and (Test-Path -LiteralPath $root); $i++) {
        try { Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction Stop } catch { Start-Sleep -Milliseconds 500 }
    }
    if (Test-Path -LiteralPath $root) { Write-Output "  FAIL temp dir left behind: $root"; $script:failures++ }
}

Write-Output '7. live state'
$after = Live-State
Write-Output "live after:  Run=$($after.Run) config=$($after.Config) procs=$($after.Procs -join ',')"
Check ($after.Run -ceq $before.Run) 'real Run value data unchanged'
Check ($after.Config -eq $before.Config) 'real config.json hash unchanged'
$gone = @($before.Procs | Where-Object { $after.Procs -notcontains $_ })
Check ($gone.Count -eq 0) "every DejaVu process (the real mutex owner) still running ($($gone -join ',') gone)"

foreach ($s in $script:skips) { Write-Output "SKIP: $s" }
if ($script:failures -gt 0) { Write-Output "FAILED: $($script:failures) check(s)"; exit 1 }
Write-Output 'PASSED'
exit 0
