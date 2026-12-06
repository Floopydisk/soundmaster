; Inno Setup 6 Installer Script for SoundMaster Virtual Audio Router & DSP
; Compile with: iscc.exe /DMyAppVersion=0.1.0 packaging\windows\soundmaster.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.3" ; x-release-please-version
#endif

#define MyAppName "SoundMaster"
#define MyAppPublisher "SoundMaster Project"
#define MyAppDaemonExe "soundmaster-daemon.exe"
#define MyAppUiExe "soundmaster-ui.exe"
#define ReleaseDir "..\..\target\release"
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
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "installdriver"; Description: "Install signed kernel-level Virtual Audio Driver (recommended for full system audio interception)"; GroupDescription: "Virtual Audio Driver:"; Flags: checkedonce
Name: "installservice"; Description: "Register SoundMasterAudio Windows Service (auto-start engine)"; GroupDescription: "Background Engine:"; Flags: checkedonce
Name: "autostart"; Description: "Start daemon for current user only (HKCU Run, when not using Service)"; GroupDescription: "Background Engine:"; Flags: unchecked

[Files]
Source: "{#ReleaseDir}\{#MyAppDaemonExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ReleaseDir}\{#MyAppUiExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "install_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "uninstall_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SignedDriverDir}\VirtualAudioDriver.inf"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#SignedDriverDir}\VirtualAudioDriver.sys"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#SignedDriverDir}\virtualaudiodriver.cat"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#DriverScriptsDir}\install_driver.ps1"; DestDir: "{app}\driver"; Flags: ignoreversion
Source: "{#DriverScriptsDir}\uninstall_driver.ps1"; DestDir: "{app}\driver"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"; Tasks: desktopicon

[Run]
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -File ""{app}\driver\install_driver.ps1"" -PackageDir ""{app}\driver"""; Flags: runhidden waituntilterminated; Tasks: installdriver; Check: IsAdminInstallMode
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--install-service"; Flags: runhidden waituntilterminated; Tasks: installservice; Check: IsAdminInstallMode
Filename: "sc.exe"; Parameters: "start SoundMasterAudio"; Flags: runhidden waituntilterminated; Tasks: installservice; Check: IsAdminInstallMode
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--install-autostart"; Flags: runhidden waituntilterminated; Tasks: autostart
Filename: "{app}\{#MyAppUiExe}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-autostart"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveAutostart"
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveService"; Check: IsAdminInstallMode
