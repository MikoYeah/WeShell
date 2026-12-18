#ifndef MyAppVersion
  #define MyAppVersion "0.1.4"
#endif

[Setup]
AppId={{8E5F2A91-6C4D-4B8E-9A12-3D7E8F90C1B2}
AppName=WeShell
AppVersion={#MyAppVersion}
AppVerName=WeShell {#MyAppVersion}
AppPublisher=MikoYeah
AppPublisherURL=https://github.com/MikoYeah/WeShell
AppSupportURL=https://github.com/MikoYeah/WeShell/issues
AppUpdatesURL=https://github.com/MikoYeah/WeShell/releases
DefaultDirName={autopf}\WeShell
DefaultGroupName=WeShell
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist
OutputBaseFilename=WeShell-windows-x64-setup
SetupIconFile=..\..\assets\AppIcon.ico
UninstallDisplayIcon={app}\weshell.exe
UninstallDisplayName=WeShell
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "..\..\staging\weshell.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\WeShell"; Filename: "{app}\weshell.exe"
Name: "{autodesktop}\WeShell"; Filename: "{app}\weshell.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\weshell.exe"; Description: "{cm:LaunchProgram,WeShell}"; Flags: nowait postinstall skipifsilent
