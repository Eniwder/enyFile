$ErrorActionPreference = 'Stop'
$cleanup = Join-Path $PSScriptRoot 'Remove-OldDeleteTraces.ps1'
$temp = (Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName
$root = (New-Item -ItemType Directory -Path (Join-Path $temp ('enyfile-retention-' + [guid]::NewGuid()))).FullName

function New-Run([string]$Name, [string[]]$Status) {
    $path = (New-Item -ItemType Directory -Path (Join-Path $root $Name)).FullName
    Set-Content -LiteralPath (Join-Path $path 'file-io.etl') -Value 'fixture'
    if ($Status) {
        Set-Content -LiteralPath (Join-Path $path 'trace-status.txt') -Value $Status
    }
    $path
}

function Assert-Present($Paths) {
    foreach ($path in $Paths) {
        if (!(Test-Path -LiteralPath $path)) { throw "Expected to retain $path" }
    }
}

try {
    $saved = @(1..5 | ForEach-Object { New-Run ('20261212-0000{0:00}-deadbeef' -f $_) @('Recording', 'Saved') })
    $untouched = @(
        New-Run '20261212-000000-11111111' @('Recording')
        New-Run '20261212-000000-22222222' @()
        New-Run '20261212-000000-33333333' @('Recording', 'Stop error')
        New-Run '20261212-000000-44444444' @('Trace error', 'Saved')
        New-Run 'unrelated' @('Recording', 'Saved')
    )
    $unrelated = Join-Path $root 'keep.txt'
    Set-Content -LiteralPath $unrelated -Value 'fixture'
    $untouched += $unrelated
    $mixed = New-Run '20261212-000000-55555555' @('Recording', 'Saved')
    $foreignFile = Join-Path $mixed 'keep.txt'
    Set-Content -LiteralPath $foreignFile -Value 'fixture'
    $untouched += $foreignFile

    & $cleanup -Root $root
    Assert-Present ($saved + $untouched)

    $saved += @(6..7 | ForEach-Object { New-Run ('20261212-0000{0:00}-deadbeef' -f $_) @('Recording', 'Saved') })
    $warnings = & {
        function Remove-Item { throw 'simulated access denied' }
        & $cleanup -Root $root
    } 3>&1
    if ("$warnings" -notmatch 'simulated access denied') { throw 'Expected a warning for cleanup failure' }
    Assert-Present ($saved + $untouched)

    # Simulate a previous capture finishing while the next app instance launches.
    $fixtureApp = (New-Item -ItemType Directory -Path (Join-Path $root 'app')).FullName
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Start-DeleteTrace.ps1') -Destination $fixtureApp
    $launchWarnings = & {
        function Start-Process($FilePath, $ArgumentList, $Verb, $WindowStyle, [switch]$PassThru) {
            if ($Verb -eq 'RunAs') {
                $run = Get-ChildItem -LiteralPath (Join-Path $root 'results\delete-trace') -Directory
                Set-Content -LiteralPath (Join-Path $run.FullName 'trace-status.txt') -Value 'Recording'
                function Remove-Item { throw 'simulated access denied during capture cleanup' }
                $warning = & $cleanup -Root $root 3>&1
                if ("$warning" -notmatch 'simulated access denied during capture cleanup') {
                    throw 'Expected the previous capture cleanup to fail'
                }
                return @{ HasExited = $false }
            }
            if ($FilePath -ne (Join-Path $fixtureApp 'target\release\enyfile.exe')) {
                throw "Unexpected process: $FilePath"
            }
            return @{ Id = 12345 }
        }
        & (Join-Path $fixtureApp 'Start-DeleteTrace.ps1')
    } 3>&1
    if ("$launchWarnings" -match 'Starting enyFile without the delete trace') {
        throw "Expected capture startup to succeed. $launchWarnings"
    }
    $run = Get-ChildItem -LiteralPath (Join-Path $root 'results\delete-trace') -Directory
    if ((Get-Content -LiteralPath (Join-Path $run.FullName 'app.pid')) -ne '12345') {
        throw 'Expected the app to launch after a cleanup failure'
    }

    & $cleanup -Root $root
    Assert-Present ($saved[2..6] + $untouched)
    foreach ($path in $saved[0..1]) {
        if (Test-Path -LiteralPath $path) { throw "Expected to remove $path" }
    }
    Write-Host 'PASS delete trace retention'
} finally {
    $resolved = (Get-Item -LiteralPath $root).FullName
    if ([IO.Path]::GetDirectoryName($resolved) -eq $temp.TrimEnd('\', '/') -and
        [IO.Path]::GetFileName($resolved) -match '^enyfile-retention-[0-9a-f-]{36}$') {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
