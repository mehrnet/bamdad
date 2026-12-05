# Creates one Wintun adapter through wintun.dll and dumps how Windows
# registers it. Run this on a Windows runner to diagnose why the helper's
# adapter is not visible to Get-NetAdapter/netsh.
#
# The script expects wintun.dll in ..\target\wintun-probe (fetch it with
# scripts/fetch-wintun.sh target/wintun-probe).

$ErrorActionPreference = 'Stop'

$dllDir = Join-Path $PSScriptRoot '..\target\wintun-probe'
$dll = Join-Path $dllDir 'wintun.dll'
if (-not (Test-Path $dll)) {
    throw "wintun.dll not found at $dll"
}
$env:PATH = "$dllDir;$env:PATH"

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class WintunProbe
{
    [DllImport("wintun.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr WintunCreateAdapter(
        string name, string tunnelType, IntPtr requestedGuid);

    [DllImport("wintun.dll")]
    public static extern void WintunGetAdapterLUID(IntPtr adapter, out ulong luid);

    [DllImport("wintun.dll")]
    public static extern void WintunCloseAdapter(IntPtr adapter);
}
'@

function Show-State([string] $label) {
    Write-Host "=== $label ==="
    Write-Host '--- Get-NetAdapter -IncludeHidden ---'
    Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue |
        Format-Table Name, InterfaceDescription, ifIndex, Status -AutoSize |
        Out-String | Write-Host
    Write-Host '--- Get-NetIPInterface -IncludeAllCompartments ---'
    Get-NetIPInterface -IncludeAllCompartments -ErrorAction SilentlyContinue |
        Format-Table ifIndex, InterfaceAlias, CompartmentId, AddressFamily -AutoSize |
        Out-String | Write-Host
    Write-Host '--- Get-NetCompartment ---'
    Get-NetCompartment -ErrorAction SilentlyContinue |
        Format-Table -AutoSize | Out-String | Write-Host
}

$adapter = [WintunProbe]::WintunCreateAdapter('bamdad-probe', 'BamdadProbe', [IntPtr]::Zero)
if ($adapter -eq [IntPtr]::Zero) {
    $error = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
    Write-Host "WintunCreateAdapter failed, win32 error $error"
    Show-State 'after failed create'
    exit 1
}

try {
    [uint64]$luid = 0
    [WintunProbe]::WintunGetAdapterLUID($adapter, [ref]$luid)
    Write-Host "created bamdad-probe, luid=$luid"
    Show-State 'same process, adapter alive'

    Write-Host '=== child PowerShell process, adapter alive ==='
    $child = @'
Get-NetAdapter -IncludeHidden -ErrorAction SilentlyContinue |
    Format-Table Name, InterfaceDescription, ifIndex, Status -AutoSize
Get-NetIPInterface -IncludeAllCompartments -ErrorAction SilentlyContinue |
    Format-Table ifIndex, InterfaceAlias, CompartmentId, AddressFamily -AutoSize
Get-NetCompartment -ErrorAction SilentlyContinue | Format-Table -AutoSize
'@
    powershell -NoProfile -NonInteractive -Command $child

    Write-Host '=== netsh ==='
    netsh interface show interface
    netsh interface ipv4 show interfaces

    Write-Host '=== pnputil /enum-devices /class Net ==='
    pnputil /enum-devices /class Net

    Write-Host '=== ipconfig /all ==='
    ipconfig /all
}
finally {
    [WintunProbe]::WintunCloseAdapter($adapter)
    Write-Host 'closed bamdad-probe'
}

Show-State 'after close'
