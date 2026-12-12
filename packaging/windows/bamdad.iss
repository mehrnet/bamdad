; Unsigned per-user installer for Bamdad on Windows.
;
; ISCC is invoked with /DAppVersion, /DSourceDir and /DOutputDir so the same
; script works for local test installs and the release job.
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "package"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif

#define AppName "Bamdad"
#define AppPublisher "Mehrnet"
#define AppURL "https://github.com/mehrnet/bamdad"
#define AppExe "bamdad.exe"

[Setup]
AppId={{8B6A9E2A-7C9E-4B3A-9E55-3B1B3B0E0C21}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir={#OutputDir}
OutputBaseFilename=bamdad-{#AppVersion}-windows-x86_64-setup
SetupIconFile=..\..\assets\icons\bamdad.ico
UninstallDisplayIcon={app}\bamdad.ico
UninstallDisplayName={#AppName}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
LicenseFile=..\..\LICENSE

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\bamdad.ico"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\bamdad.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Installed files only. Profiles and settings stay in %APPDATA%\bamdad.
Type: filesandordirs; Name: "{app}"

[Code]
// Force-close every process whose executable lives under {app}: the app itself,
// the bundled cores and the tunnel helper. Inno's Restart Manager only asks
// windowed applications to close, and tools like xray.exe/sing-box.exe are
// console children that can keep the installer waiting on a file lock.
procedure StopInstalledProcesses();
var
  ResultCode: Integer;
  Script: String;
  PowerShell: String;
  Quote: String;
  AppPath: String;
begin
  PowerShell := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  if not FileExists(PowerShell) then
    Exit;

  // Inno Pascal escapes a single quote inside a string by doubling it.
  Quote := '''';
  AppPath := ExpandConstant('{app}');
  StringChangeEx(AppPath, Quote, Quote + Quote, True);
  Script :=
    '$root = [System.IO.Path]::GetFullPath(' + Quote + AppPath + Quote + '); ' +
    'Get-Process -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Path -and $_.Path.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase) -and $_.ProcessName -notlike ''unins*'' } | ' +
    'Stop-Process -Force -ErrorAction SilentlyContinue';
  Exec(PowerShell,
    '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -Command "' + Script + '"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  // Let Windows release the image file locks before [Files] replaces them.
  Sleep(800);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopInstalledProcesses();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopInstalledProcesses();
end;
