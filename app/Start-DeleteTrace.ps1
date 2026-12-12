[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$TraceDirectory,
    [Parameter(Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$AppArguments
)

$ErrorActionPreference = 'Stop'

if ($TraceDirectory) {
    $traceRoot = Join-Path (Split-Path $PSScriptRoot) 'results\delete-trace'
    $session = 'enyFile-Delete-' + [IO.Path]::GetFileName($TraceDirectory)
    $etl = Join-Path $TraceDirectory 'file-io.etl'
    $status = Join-Path $TraceDirectory 'trace-status.txt'
    $appPid = Join-Path $TraceDirectory 'app.pid'
    $providers = Join-Path $TraceDirectory 'providers.txt'
    $logman = Join-Path $env:SystemRoot 'System32\logman.exe'
    $started = $false
    try {
        # Kernel-File keywords: names, file I/O, operation results, create and delete paths.
        @('Microsoft-Windows-Kernel-File 0x4F0 4', 'Microsoft-Windows-Kernel-Process 0x10 4') |
            Set-Content -LiteralPath $providers -Encoding ASCII
        Get-Process | Select-Object Id, ProcessName | Export-Csv -LiteralPath (Join-Path $TraceDirectory 'processes.csv') -NoTypeInformation
        $output = & $logman create trace $session -ets -o $etl -f bincirc -max 256 -ft 00:00:02 -pf $providers
        if ($LASTEXITCODE -ne 0) { throw ($output -join [Environment]::NewLine) }
        $started = $true
        Set-Content -LiteralPath $status -Value 'Recording'
        $deadline = [DateTime]::UtcNow.AddSeconds(30)
        do {
            if (Test-Path -LiteralPath $appPid) {
                $idText = Get-Content -LiteralPath $appPid -Raw
                if ($idText -match '^\d+\s*$') {
                    $app = Get-Process -Id ([int]$idText) -ErrorAction SilentlyContinue
                    if ($app -and $app.ProcessName -eq 'enyfile') { $app.WaitForExit() }
                    break
                }
            }
            Start-Sleep -Milliseconds 200
        } while ([DateTime]::UtcNow -lt $deadline)
    } catch {
        Set-Content -LiteralPath $status -Value "Trace error: $_"
    } finally {
        if ($started) {
            $output = & $logman stop $session -ets
            if ($LASTEXITCODE -eq 0) {
                Add-Content -LiteralPath $status -Value 'Saved'
                & (Join-Path $PSScriptRoot 'Remove-OldDeleteTraces.ps1') -Root $traceRoot
            } else {
                Add-Content -LiteralPath $status -Value "Stop error: $output"
            }
        }
    }
    return
}

function Quote-Argument([string]$Argument) {
    '"' + ($Argument -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
}

$exe = Join-Path $PSScriptRoot 'target\release\enyfile.exe'
$launch = @{ FilePath = $exe; PassThru = $true; ErrorAction = 'Stop' }
if ($AppArguments.Count -gt 0) {
    $launch.ArgumentList = ($AppArguments | ForEach-Object { Quote-Argument $_ }) -join ' '
}

$directory = $null
try {
    $run = (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
    $directory = Join-Path (Split-Path $PSScriptRoot) "results\delete-trace\$run"
    New-Item -ItemType Directory -Path $directory -Force | Out-Null
    $status = Join-Path $directory 'trace-status.txt'
    $workerArgs = '-NoProfile -ExecutionPolicy Bypass -File {0} -TraceDirectory {1}' -f (Quote-Argument $PSCommandPath), (Quote-Argument $directory)
    $worker = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList $workerArgs -Verb RunAs -WindowStyle Hidden -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    $state = $null
    do {
        if (Test-Path -LiteralPath $status) {
            $state = Get-Content -LiteralPath $status -Raw
            if ($state -match '^Recording\s*$') { break }
            if ($state) { throw $state.Trim() }
        }
        if ($worker.HasExited) { throw 'The trace process exited before recording.' }
        Start-Sleep -Milliseconds 200
    } while ([DateTime]::UtcNow -lt $deadline)
    if ($state -notmatch '^Recording\s*$') { throw 'Timed out waiting for the trace.' }
    Write-Host "Delete trace: $directory"
} catch {
    Write-Warning "Starting enyFile without the delete trace. $_"
}

$app = Start-Process @launch
if ($directory) {
    Set-Content -LiteralPath (Join-Path $directory 'app.pid') -Value $app.Id
}
