function Get-SmokeRoot([string]$Path) {
    if ([string]::IsNullOrWhiteSpace($Path) -or ![IO.Path]::IsPathRooted($Path)) {
        throw 'Invalid smoke workspace root'
    }
    $rootItem = Get-Item -LiteralPath $Path -Force -ErrorAction Stop
    if ($rootItem -isnot [IO.DirectoryInfo]) { throw "Not a directory: $Path" }
    for ($item = $rootItem; $null -ne $item; $item = $item.Parent) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Reparse point in smoke workspace path: $($item.FullName)"
        }
    }
    $rootItem
}

function New-SmokeWorkspace([string]$Root) {
    $rootItem = Get-SmokeRoot $Root
    $id = [Guid]::NewGuid().ToString('N')
    $name = 'smoke-' + [DateTime]::Now.ToString('yyyyMMdd-HHmmss') + '-' + $id
    $item = New-Item -Path $rootItem.FullName -Name $name -ItemType Directory -ErrorAction Stop
    try {
        [IO.File]::WriteAllText((Join-Path $item.FullName '.smoke-owner'), $id)
    } catch {
        throw "Could not mark smoke workspace at $($item.FullName). $_"
    }
    @{ Path = $item.FullName; Id = $id }
}

function Remove-SmokeWorkspace([string]$Root, $Workspace) {
    $rootItem = Get-SmokeRoot $Root
    if ($Workspace.Id -cnotmatch '^[0-9a-f]{32}$' -or
        [string]::IsNullOrWhiteSpace($Workspace.Path) -or
        ![IO.Path]::IsPathRooted($Workspace.Path)) {
        throw 'Invalid smoke workspace'
    }
    $item = Get-SmokeRoot $Workspace.Path
    if ($item.FullName -cne $Workspace.Path -or $item.Parent.FullName -cne $rootItem.FullName -or
        $item.Name -cnotmatch ('^smoke-\d{8}-\d{6}-' + $Workspace.Id + '$')) {
        throw "Unexpected smoke workspace path: $($item.FullName)"
    }
    $owner = Get-Item -LiteralPath (Join-Path $item.FullName '.smoke-owner') -Force -ErrorAction Stop
    if ($owner -isnot [IO.FileInfo] -or ($owner.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        [IO.File]::ReadAllText($owner.FullName) -cne $Workspace.Id) {
        throw "Cannot confirm ownership of smoke workspace: $($item.FullName)"
    }

    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push($item.FullName)
    while ($pending.Count) {
        foreach ($child in Get-ChildItem -LiteralPath ($pending.Pop()) -Force -ErrorAction Stop) {
            if ($child.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Reparse point in smoke workspace: $($child.FullName)"
            }
            if ($child.PSIsContainer) { $pending.Push($child.FullName) }
        }
    }
    Remove-Item -LiteralPath $item.FullName -Recurse -Force -ErrorAction Stop
}
