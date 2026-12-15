param(
    [Parameter(Mandatory = $true)][string]$Target,
    [Parameter(Mandatory = $true)][string]$NewBinary,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Work
)

$ErrorActionPreference = 'Stop'
$exe = Join-Path $Target 'bamdad.exe'
$appdata = Join-Path $Work 'appdata'
$homeDir = Join-Path $Work 'home'
$stage = Join-Path $Work 'stage'
$asset = Join-Path $Work 'asset.zip'
$result = Join-Path $appdata 'bamdad\updates\last-result'
$log = Join-Path $appdata 'bamdad\updates\update-apply.log'
Remove-Item -LiteralPath $appdata, $homeDir, $stage, $asset -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Path $appdata, $homeDir, $stage -Force | Out-Null
Copy-Item -LiteralPath $NewBinary -Destination $exe -Force
Set-Content -LiteralPath (Join-Path $Target 'keep.txt') -Value 'keep'

New-Item -ItemType Directory -Path (Join-Path $stage 'bin') -Force | Out-Null
Copy-Item -LiteralPath $NewBinary -Destination (Join-Path $stage 'bamdad.exe') -Force
Set-Content -LiteralPath (Join-Path $stage 'updated-marker.txt') -Value 'updated'
Compress-Archive -Force -Path (Join-Path $stage '*') -DestinationPath $asset

$env:APPDATA = $appdata
$env:USERPROFILE = $homeDir
$env:LOCALAPPDATA = $appdata
$env:BAMDAD_E2E_UPDATE_ASSET = $asset
$env:BAMDAD_E2E_UPDATE_VERSION = $Version
$env:BAMDAD_E2E_EXIT_IMMEDIATELY = '1'

$process = Start-Process -FilePath $exe -Wait -PassThru -NoNewWindow
if ($process.ExitCode -ne 0) { throw "updater handoff exited with $($process.ExitCode)" }

$deadline = (Get-Date).AddSeconds(40)
while ((Get-Date) -lt $deadline) {
    if (Test-Path -LiteralPath $result) {
        $text = (Get-Content -LiteralPath $result -Raw).Trim()
        if ($text -eq "ok $Version") { break }
    }
    Start-Sleep -Milliseconds 250
}
$text = if (Test-Path -LiteralPath $result) { (Get-Content -LiteralPath $result -Raw).Trim() } else { '<missing>' }
if ($text -ne "ok $Version") {
    Get-Content -LiteralPath $log -ErrorAction SilentlyContinue | Write-Host
    throw "expected ok result, got: $text"
}
$reported = (& $exe --version 2>$null | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $reported -notmatch [regex]::Escape($Version)) {
    throw "updated binary reported '$reported'"
}
if (-not (Test-Path -LiteralPath (Join-Path $Target 'updated-marker.txt'))) { throw 'updated marker missing' }
if (-not (Test-Path -LiteralPath (Join-Path $Target 'keep.txt'))) { throw 'unrelated file missing' }
if (-not (Test-Path -LiteralPath $log)) { throw 'update log missing' }
Write-Host 'windows-self-update-e2e-ok'
