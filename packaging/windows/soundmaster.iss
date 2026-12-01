; Inno Setup 6 Installer Script for SoundMaster Virtual Audio Router & DSP
; Compile with: iscc.exe packaging\windows\soundmaster.iss

#define MyAppName "SoundMaster"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "SoundMaster Project"
#define MyAppDaemonExe "soundmaster-daemon.exe"
#define MyAppUiExe "soundmaster-ui.exe"
#define ReleaseDir "..\..\target\release"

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
Name: "installservice"; Description: "Register SoundMasterAudio Windows Service (auto-start engine)"; GroupDescription: "Background Engine:"; Flags: checkedonce
Name: "autostart"; Description: "Start daemon for current user only (HKCU Run, when not using Service)"; GroupDescription: "Background Engine:"; Flags: unchecked

[Files]
Source: "{#ReleaseDir}\{#MyAppDaemonExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ReleaseDir}\{#MyAppUiExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "install_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
Source: "uninstall_soundmaster.ps1"; DestDir: "{app}"; Flags: ignoreversion
; Uncomment when shipping Microsoft Attestation Signed virtual driver files:
; Source: "..\..\drivers\windows-vad\pkg\x64\soundmaster_vad.inf"; DestDir: "{app}\driver"; Flags: ignoreversion
; Source: "..\..\drivers\windows-vad\pkg\x64\soundmaster_vad.sys"; DestDir: "{app}\driver"; Flags: ignoreversion
; Source: "..\..\drivers\windows-vad\pkg\x64\soundmaster_vad.cat"; DestDir: "{app}\driver"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppUiExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--install-service"; Flags: runhidden waituntilterminated; Tasks: installservice; Check: IsAdminInstallMode
Filename: "sc.exe"; Parameters: "start SoundMasterAudio"; Flags: runhidden waituntilterminated; Tasks: installservice; Check: IsAdminInstallMode
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--install-autostart"; Flags: runhidden waituntilterminated; Tasks: autostart
Filename: "{app}\{#MyAppUiExe}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-autostart"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveAutostart"
Filename: "{app}\{#MyAppDaemonExe}"; Parameters: "--uninstall-service"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveService"; Check: IsAdminInstallMode
