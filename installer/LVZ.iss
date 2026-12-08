; LVZ — Inno Setup 6 Installer Script
; Builds a single self-contained Windows x64 installer in ..\dist\LVZ-Setup-0.7.0-x64.exe

[Setup]
AppId={{8E4C72C4-91D5-4E6B-8A10-37F1C2A9B401}
AppName=LVZ
AppVersion=0.7.0
AppVerName=LVZ 0.7.0
AppPublisher=xomno01
AppPublisherURL=https://github.com/xomno01/LVZ
AppSupportURL=https://github.com/xomno01/LVZ
DefaultDirName={localappdata}\Programs\LVZ
DefaultGroupName=LVZ
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\assets\lvz.ico
UninstallDisplayIcon={app}\LVZ.exe
UninstallDisplayName=LVZ (Zalo Native Client)
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
OutputDir=..\dist
OutputBaseFilename=LVZ-Setup-0.7.0-x64
CloseApplications=yes
DisableProgramGroupPage=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut (Tao bieu tuong LVZ tren Desktop)"; GroupDescription: "Additional icons:"; Flags: checkedonce

[Files]
Source: "..\target\release\LVZ.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\LVZ"; Filename: "{app}\LVZ.exe"; IconFilename: "{app}\LVZ.exe"
Name: "{autoprograms}\LVZ (Account 2)"; Filename: "{app}\LVZ.exe"; Parameters: "--profile acc2"; IconFilename: "{app}\LVZ.exe"
Name: "{autoprograms}\Uninstall LVZ"; Filename: "{uninstallexe}"
Name: "{autodesktop}\LVZ"; Filename: "{app}\LVZ.exe"; IconFilename: "{app}\LVZ.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\LVZ.exe"; Description: "Launch LVZ"; Flags: nowait postinstall skipifsilent
