param(
    [Parameter(Mandatory = $true)][int]$OldPid,
    [Parameter(Mandatory = $true)][string]$Installer,
    [Parameter(Mandatory = $true)][string]$TargetExe,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Status
)

function Write-Status([string]$Text) {
    try {
        Set-Content -LiteralPath $Status -Value $Text -Encoding ASCII
    } catch {
    }
}

$deadline = (Get-Date).AddSeconds(60)
while ((Get-Date) -lt $deadline) {
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 200
}

try {
    $process = Start-Process -FilePath $Installer -PassThru -Wait -ArgumentList @(
        '/SILENT', '/NORESTART', '/SP-', '/CLOSEAPPLICATIONS', '/FORCECLOSEAPPLICATIONS'
    )
    if ($process.ExitCode -ne 0) {
        throw "installer exited with $($process.ExitCode)"
    }
    if (-not (Test-Path -LiteralPath $TargetExe)) {
        throw 'installed bamdad.exe is missing'
    }
    Write-Status "ok $Version"
    Start-Process -FilePath $TargetExe -WorkingDirectory (Split-Path -Parent $TargetExe)
    exit 0
} catch {
    Write-Status "failed $Version`: $($_.Exception.Message)"
    if (Test-Path -LiteralPath $TargetExe) {
        Start-Process -FilePath $TargetExe -WorkingDirectory (Split-Path -Parent $TargetExe)
    }
    exit 1
}
