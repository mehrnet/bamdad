param(
    [string]$Root = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = 'Stop'
$work = Join-Path $env:RUNNER_TEMP ("bamdad-windows-updater-test-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work -Force | Out-Null
try {
    function New-FakeLauncher([string]$Path, [string]$Version) {
        $dir = Split-Path -Parent $Path
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        $content = @(
            '@echo off'
            'if "%~1"=="--version" ('
            "  echo bamdad $Version"
            '  exit /b 0'
            ')'
            "echo $Version>""%MARKER%"""
            'exit /b 0'
        )
        Set-Content -LiteralPath $Path -Value $content -Encoding ASCII
    }

    $script = Join-Path $Root 'crates/bamdad-app/update/windows-apply.ps1'
    $target = Join-Path $work 'target'
    $stage = Join-Path $work 'stage'
    $marker = Join-Path $work 'marker.txt'
    $status = Join-Path $work 'status.txt'
    New-FakeLauncher (Join-Path $target 'bamdad.cmd') '1.0.0'
    Set-Content -LiteralPath (Join-Path $target 'keep.txt') -Value 'unrelated'
    New-FakeLauncher (Join-Path $stage 'bamdad.cmd') '2.0.0'
    New-Item -ItemType Directory -Path (Join-Path $stage 'bin') -Force | Out-Null
    Set-Content -LiteralPath (Join-Path $stage 'bin\new-helper') -Value 'new'

    $env:MARKER = $marker
    $sleeper = Start-Process -FilePath powershell.exe -WindowStyle Hidden -PassThru -ArgumentList @(
        '-NoProfile', '-Command', 'Start-Sleep -Milliseconds 100'
    )
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script `
        -Target $target -Stage $stage -Launch 'bamdad.cmd' -Version '2.0.0' `
        -Status $status -OldPid $sleeper.Id -Cleanup $stage | Out-Null
    if ((Get-Content -LiteralPath $status -Raw).Trim() -ne 'ok 2.0.0') {
        throw "expected ok status, got: $(Get-Content -LiteralPath $status -Raw)"
    }
    if ((Get-Content -LiteralPath $marker -Raw).Trim() -ne '2.0.0') {
        throw 'updated launcher was not started'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $target 'keep.txt'))) { throw 'unrelated file was removed' }
    if (-not (Test-Path -LiteralPath (Join-Path $target 'bin\new-helper'))) { throw 'new helper was not copied' }
    if (Test-Path -LiteralPath $stage) { throw 'stage directory was not cleaned' }

    # Force a version mismatch and verify rollback.
    $stageBad = Join-Path $work 'stage-bad'
    New-FakeLauncher (Join-Path $stageBad 'bamdad.cmd') '9.9.9'
    Set-Content -LiteralPath (Join-Path $stageBad 'bad-helper') -Value 'bad'
    Set-Content -LiteralPath $marker -Value ''
    $sleeper = Start-Process -FilePath powershell.exe -WindowStyle Hidden -PassThru -ArgumentList @(
        '-NoProfile', '-Command', 'Start-Sleep -Milliseconds 100'
    )
    $statusBad = Join-Path $work 'status-bad.txt'
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script `
        -Target $target -Stage $stageBad -Launch 'bamdad.cmd' -Version '2.0.0' `
        -Status $statusBad -OldPid $sleeper.Id -Cleanup $stageBad | Out-Null
    $badText = (Get-Content -LiteralPath $statusBad -Raw).Trim()
    if (-not $badText.StartsWith('failed 2.0.0:')) { throw "expected failed status, got: $badText" }
    if ((Get-Content -LiteralPath $marker -Raw).Trim() -ne '1.0.0') {
        throw 'rollback did not relaunch the old version'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $target 'bamdad.cmd'))) { throw 'old launcher was not restored' }
    if (Test-Path -LiteralPath (Join-Path $target 'bad-helper')) { throw 'new file survived rollback' }
    if (-not (Test-Path -LiteralPath (Join-Path $target 'keep.txt'))) { throw 'rollback removed unrelated file' }
    Write-Host 'windows updater tests passed'
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
