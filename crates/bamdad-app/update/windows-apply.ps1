param(
    [Parameter(Mandatory = $true)][string]$Target,
    [Parameter(Mandatory = $true)][string]$Stage,
    [Parameter(Mandatory = $true)][string]$Launch,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Status,
    [Parameter(Mandatory = $true)][int]$OldPid,
    [Parameter(Mandatory = $true)][string]$Cleanup
)

function Write-Status([string]$Text) {
    try {
        Set-Content -LiteralPath $Status -Value $Text -Encoding ASCII
    } catch {
    }
}

# Wait for the old app to finish graceful shutdown and flush its store.
$deadline = (Get-Date).AddSeconds(60)
while ((Get-Date) -lt $deadline) {
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 200
}

$backup = Join-Path $env:TEMP ("bamdad-update-backup-" + [guid]::NewGuid().ToString('N'))
$backedUp = @()
$created = @()
$failed = $null
$targetRoot = (Resolve-Path -LiteralPath $Target).Path.TrimEnd('\', '/')
$stageRoot = (Resolve-Path -LiteralPath $Stage).Path.TrimEnd('\', '/')
$exe = Join-Path $targetRoot $Launch

try {
    New-Item -ItemType Directory -Path $backup -Force | Out-Null
    $files = Get-ChildItem -LiteralPath $stageRoot -Recurse -File
    foreach ($file in $files) {
        $rel = $file.FullName.Substring($stageRoot.Length).TrimStart('\', '/')
        $dst = Join-Path $targetRoot $rel
        $dir = Split-Path -Parent $dst
        if (-not (Test-Path -LiteralPath $dir)) {
            New-Item -ItemType Directory -Path $dir -Force | Out-Null
        }
        if (Test-Path -LiteralPath $dst) {
            $bak = Join-Path $backup $rel
            $bakDir = Split-Path -Parent $bak
            if (-not (Test-Path -LiteralPath $bakDir)) {
                New-Item -ItemType Directory -Path $bakDir -Force | Out-Null
            }
            Copy-Item -LiteralPath $dst -Destination $bak -Force -ErrorAction Stop
            $backedUp += $rel
        } else {
            $created += $rel
        }
        Copy-Item -LiteralPath $file.FullName -Destination $dst -Force -ErrorAction Stop
    }

    $reported = (& $exe --version 2>$null | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $reported -notmatch [regex]::Escape($Version)) {
        throw "installed binary reported '$reported'"
    }
} catch {
    $failed = $_.Exception.Message
}

if (-not $failed) {
    Remove-Item -LiteralPath $backup -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $Cleanup -Recurse -Force -ErrorAction SilentlyContinue
    Write-Status "ok $Version"
    Start-Process -FilePath $exe -WorkingDirectory $targetRoot
    exit 0
}

foreach ($rel in $backedUp) {
    try {
        $src = Join-Path $backup $rel
        $dst = Join-Path $targetRoot $rel
        $dir = Split-Path -Parent $dst
        if (-not (Test-Path -LiteralPath $dir)) {
            New-Item -ItemType Directory -Path $dir -Force | Out-Null
        }
        Copy-Item -LiteralPath $src -Destination $dst -Force -ErrorAction Stop
    } catch {
    }
}
foreach ($rel in $created) {
    try {
        Remove-Item -LiteralPath (Join-Path $targetRoot $rel) -Force -ErrorAction SilentlyContinue
    } catch {
    }
}
Remove-Item -LiteralPath $backup -Recurse -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $Cleanup -Recurse -Force -ErrorAction SilentlyContinue
Write-Status "failed $Version`: $failed"
if (Test-Path -LiteralPath $exe) {
    Start-Process -FilePath $exe -WorkingDirectory $targetRoot
}
exit 1
