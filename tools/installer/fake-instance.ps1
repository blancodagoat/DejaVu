<#
.SYNOPSIS
Stands in for a running DejaVu in the installer tests: holds a test single-instance mutex
and exits when the test quit event is set (unless -IgnoreQuit).

.DESCRIPTION
Only test names are accepted (they must contain "DejaVuTest-"), so this can never take the
real Local\DejaVu.SingleInstance or listen on the real Local\DejaVu.Quit.
Writes -ReadyFile once both objects exist. Exits on its own after -TimeoutSec.
#>
param(
    [Parameter(Mandatory = $true)][string]$Mutex,
    [Parameter(Mandatory = $true)][string]$QuitEvent,
    [Parameter(Mandatory = $true)][string]$ReadyFile,
    [switch]$IgnoreQuit,
    [int]$TimeoutSec = 180
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3

foreach ($name in @($Mutex, $QuitEvent)) {
    if ($name -notlike '*DejaVuTest-*') { throw "refusing a non-test name: $name" }
}

$created = $false
$m = New-Object System.Threading.Mutex($true, $Mutex, [ref]$created)
if (-not $created) { throw "mutex already exists: $Mutex" }
$quit = New-Object System.Threading.EventWaitHandle($false, [System.Threading.EventResetMode]::AutoReset, $QuitEvent)
try {
    Set-Content -LiteralPath $ReadyFile -Value $PID -Encoding Ascii
    if ($IgnoreQuit) {
        # The event is there (setup can open and set it); this instance just never acts on it.
        Start-Sleep -Seconds $TimeoutSec
    } else {
        [void]$quit.WaitOne($TimeoutSec * 1000)
    }
} finally {
    $m.ReleaseMutex()
    $m.Dispose()
    $quit.Dispose()
}
