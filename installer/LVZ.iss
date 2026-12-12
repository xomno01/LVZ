; LVZ — Inno Setup 6 Installer Script
; Builds a single self-contained Windows x64 installer in ..\dist\LVZ-Setup-0.15.0-x64.exe

#define MyAppVersion "0.15.0"

[Setup]
AppId={{8E4C72C4-91D5-4E6B-8A10-37F1C2A9B401}
AppName=LVZ
AppVersion={#MyAppVersion}
AppVerName=LVZ {#MyAppVersion}
AppPublisher=xomno01
AppPublisherURL=https://github.com/xomno01/LVZ
AppSupportURL=https://github.com/xomno01/LVZ
DefaultDirName={localappdata}\Programs\LVZ
DefaultGroupName=LVZ
PrivilegesRequired=lowest
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\assets\lvz.ico
UninstallDisplayIcon={app}\LVZ.exe
UninstallDisplayName=LVZ (Zalo Native Client)
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
OutputDir=..\dist
OutputBaseFilename=LVZ-Setup-{#MyAppVersion}-x64
AppMutex=Local\LVZ_Profile_default
CloseApplications=yes
RestartApplications=no
DisableProgramGroupPage=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut (Tao bieu tuong LVZ tren Desktop)"; GroupDescription: "Additional icons:"; Flags: checkedonce

[Files]
Source: "..\target\release\LVZ.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\LVZ\LVZ"; Filename: "{app}\LVZ.exe"; IconFilename: "{app}\LVZ.exe"
Name: "{autoprograms}\LVZ\LVZ (Account 2)"; Filename: "{app}\LVZ.exe"; Parameters: "--profile acc2"; IconFilename: "{app}\LVZ.exe"
Name: "{autoprograms}\LVZ\Uninstall LVZ"; Filename: "{uninstallexe}"
Name: "{autodesktop}\LVZ"; Filename: "{app}\LVZ.exe"; IconFilename: "{app}\LVZ.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\LVZ.exe"; Description: "Launch LVZ"; Flags: nowait postinstall skipifsilent; Check: not IsAutoUpdate
Filename: "{app}\LVZ.exe"; Parameters: "{code:GetRelaunchParams}"; Flags: nowait postinstall; Check: IsAutoUpdate

[Code]
function IsAutoUpdate(): Boolean;
begin
  Result := (ExpandConstant('{param:LVZ_AUTOUPDATE|0}') = '1');
end;

function GetRelaunchParams(Param: String): String;
var
  Profile: String;
  I: Integer;
  Ch: Char;
begin
  Result := '';
  Profile := Trim(ExpandConstant('{param:LVZ_PROFILE|}'));
  if (Length(Profile) > 0) and (Length(Profile) <= 32) then
  begin
    for I := 1 to Length(Profile) do
    begin
      Ch := Profile[I];
      if not (((Ch >= 'a') and (Ch <= 'z')) or
              ((Ch >= 'A') and (Ch <= 'Z')) or
              ((Ch >= '0') and (Ch <= '9')) or
              (Ch = '_') or (Ch = '-')) then
      begin
        Exit;
      end;
    end;
    Result := '--profile ' + Profile;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    DataDir := ExpandConstant('{app}\data');
    if DirExists(DataDir) then
    begin
      if MsgBox(
        'Do you also want to delete saved LVZ user data (session tokens, chat history, and local cache) in:' + #13#10 +
        DataDir + #13#10#13#10 +
        'Choose No to keep your accounts and chat history.',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
