param(
    [Parameter(Mandatory = $true)]
    [string]$Root
)

try {
    $rootItem = Get-Item -LiteralPath $Root -ErrorAction Stop
    if (!$rootItem.PSIsContainer -or
        ($rootItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        ($rootItem.Parent.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        return
    }

    $traceFiles = @('app.pid', 'providers.txt', 'processes.csv', 'file-io.etl', 'trace-status.txt')
    $saved = foreach ($run in Get-ChildItem -LiteralPath $rootItem.FullName -Directory -Force -ErrorAction Stop) {
        if ($run.Name -cnotmatch '^\d{8}-\d{6}-[0-9a-f]{8}$' -or
            ($run.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            continue
        }
        $files = @(Get-ChildItem -LiteralPath $run.FullName -Force -ErrorAction Stop)
        $unexpected = $files | Where-Object {
            $_.PSIsContainer -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $_.Name -cnotin $traceFiles
        }
        if ($unexpected -or 'file-io.etl' -cnotin $files.Name -or 'trace-status.txt' -cnotin $files.Name) {
            continue
        }
        $status = Get-Content -LiteralPath (Join-Path $run.FullName 'trace-status.txt') -Raw -ErrorAction Stop
        if ($status -cmatch '\ARecording\r?\nSaved\s*\z') {
            $run
        }
    }

    $oldest = $saved | Sort-Object Name
    $removeCount = @($oldest).Count - 5
    if ($removeCount -gt 0) {
        foreach ($run in $oldest | Select-Object -First $removeCount) {
            foreach ($name in $traceFiles) {
                $file = Join-Path $run.FullName $name
                if (Test-Path -LiteralPath $file -PathType Leaf) {
                    Remove-Item -LiteralPath $file -ErrorAction Stop
                }
            }
            # Directory.Delete without recursion leaves any unexpected contents alone.
            [IO.Directory]::Delete($run.FullName)
        }
    }
} catch {
    Write-Warning -WarningAction Continue "Could not remove old delete traces. $_"
}
