; Inno Setup 6 Installer Script for SoundMaster Virtual Audio Router & DSP
; Compile with: iscc.exe packaging\windows\soundmaster.iss (optionally pass /DMyAppVersion=<version>)
; (Run scripts\generate-icon.ps1 first if crates\assets\icon.ico does not exist yet.)

#ifndef MyAppVersion
  #define MyAppVersion "0.1.3" ; x-release-please-version
#endif

#define MyAppName "SoundMaster"
#define MyAppPublisher "SoundMaster Project"
#define MyAppDaemonExe "soundmaster-daemon.exe"
#define MyAppUiExe "soundmaster-ui.exe"
#define ReleaseDir "..\..\target\release"
#define AssetsDir "..\..\crates\assets"
#define SignedDriverDir "..\..\drivers\mit-signed-vad"
#define DriverScriptsDir "..\..\drivers\windows-vad\scripts"

[Setup]
AppId={{9C2E1B46-54A0-4821-B190-5586C0E9D401}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
OutputDir=out
OutputBaseFilename=SoundMaster-{#MyAppVersion}-x64-Setup
SetupIconFile={#AssetsDir}\icon.ico
UninstallDisplayIcon={app}\icon.ico
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Always elevate so the signed kernel audio driver and pre-login Windows Service
; are guaranteed to install and start cleanly.
PrivilegesRequired=admin
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "installdriver"; Description: "Install signed kernel-level Virtual Audio Driver (required for full system audio interception)"; GroupDescription: "Virtual Audio Driver:"; Flags: checkedonce
Name: "installservice"; Description: "Start SoundMaster Audio Engine at system boot (Windows Service, runs before user login)"; GroupDescription: "Background Audio Engine:"; Flags: checkedonce
Name: "autostartui"; Description: "Start SoundMaster UI automatically at login (minimized to system tray)"; GroupDescription: "Desktop Control UI:"; Flags: checkedonce
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#ReleaseDir}\{#MyAppDaemonExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ReleaseDir}\{#MyAppUiExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AssetsDir}\icon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "install_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "uninstall_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SignedDriverDir}\VirtualAudioDriver.inf"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#SignedDriverDir}\VirtualAudioDriver.sys"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#SignedDriverDir}\virtualaudiodriver.cat"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#DriverScriptsDir}\install_driver.ps1"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#DriverScriptsDir}\uninstall_driver.ps1"; DestDir: "{app}\driver"; Flags: ignoreversion

[Registry]
; Start SoundMaster UI minimized to the system tray at user sign-in (configurable in UI Settings).
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SoundMasterUI"; ValueData: """{app}\{#MyAppUiExe}"" --minimized"; Flags: uninsdeletevalue; Tasks: autostartui

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"; Parameters: "--show"; IconFilename: "{app}\icon.ico"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"; Parameters: "--show"; IconFilename: "{app}\icon.ico"; Tasks: desktopicon

[Run]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\driver\install_driver.ps1"" -PackageDir ""{app}\driver"""; StatusMsg: "Installing signed kernel Virtual Audio Driver..."; Flags: runhidden waituntilterminated; Tasks: installdriver
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--install-service"; StatusMsg: "Registering SoundMaster Audio Engine Windows Service (starts before login)..."; Flags: runhidden waituntilterminated; Tasks: installservice
Filename: "sc.exe"; Parameters: "start SoundMasterAudio"; StatusMsg: "Starting SoundMaster Audio Engine service..."; Flags: runhidden waituntilterminated; Tasks: installservice
Filename: "{app}\{#MyAppUiExe}"; Parameters: "--minimized"; Description: "Launch {#MyAppName} in system tray"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/F /IM {#MyAppUiExe}"; Flags: runhidden waituntilterminated; RunOnceId: "StopUi"
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-autostart"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveAutostart"
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveService"
Filename: "taskkill.exe"; Parameters: "/F /IM {#MyAppDaemonExe}"; Flags: runhidden waituntilterminated; RunOnceId: "StopDaemon"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  { Stop running service and executables before overwriting files during upgrade }
  Exec('sc.exe', 'stop SoundMasterAudio', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM soundmaster-ui.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /IM soundmaster-daemon.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(400);
end;
