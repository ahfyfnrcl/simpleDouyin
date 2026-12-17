; Inno Setup 6 installer script for simpleDouyin (Windows x86_64)
; Invoked by scripts/package-windows.ps1 and .github/workflows/release.yml

#ifndef MyAppName
  #define MyAppName "simpleDouyin"
#endif
#ifndef MyAppVersion
  #define MyAppVersion "0.1.10"
#endif
#ifndef MyAppFileVersion
  #define MyAppFileVersion "0.1.10.0"
#endif
#ifndef MyAppExeName
  #define MyAppExeName "simpleDouyin.exe"
#endif
#ifndef MyAppPublisher
  #define MyAppPublisher "simpleDouyin"
#endif
#ifndef MyAppURL
  #define MyAppURL "https://github.com/ahfyfnrcl/simpleDouyin"
#endif
#ifndef StageDir
  #define StageDir "..\dist\simpleDouyin-v0.1.10-windows-x86_64"
#endif
#ifndef OutputDirPath
  #define OutputDirPath "..\dist"
#endif
#ifndef OutputBaseName
  #define OutputBaseName "simpleDouyin-v0.1.10-windows-x86_64-setup"
#endif

[Setup]
AppId={{7E8B5F4C-9D3A-4C62-A2B1-6F8E3D2C1A90}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
VersionInfoVersion={#MyAppFileVersion}
VersionInfoProductName={#MyAppName}
VersionInfoDescription={#MyAppName} Installer
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableWelcomePage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no
OutputDir={#OutputDirPath}
OutputBaseFilename={#OutputBaseName}
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#MyAppName}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{autoprograms}\{#MyAppName}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\{#MyAppExeName}"

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
