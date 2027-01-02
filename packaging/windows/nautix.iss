; Inno Setup 6 installer script for Nautix (Windows x86_64)
; Build with:
;   ISCC.exe /DMyAppVersion=0.1.8 packaging\windows\nautix.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.8"
#endif
#ifndef MyAppVersionNumeric
  #define MyAppVersionNumeric MyAppVersion
#endif

#define MyAppName "Nautix"
#define MyAppPublisher "Mimogu"
#define MyAppURL "https://github.com/Mimogu/nautix"
#define MyAppExeName "nautix.exe"

[Setup]
AppId={{7E4D8C1A-9B32-4F5A-A6D0-2C8E1B4F9A31}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DisableDirPage=no
DisableWelcomePage=no
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist
OutputBaseFilename=Nautix-{#MyAppVersion}-windows-x86_64-setup
SetupIconFile=..\..\assets\nautix.ico
UninstallDisplayIcon={app}\{#MyAppExeName},0
UninstallDisplayName={#MyAppName}
VersionInfoVersion={#MyAppVersionNumeric}.0
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription=Nautix Setup
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppVersionNumeric}.0
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
WizardSizePercent=110
WizardImageFile=wizard-sidebar.bmp
WizardSmallImageFile=wizard-small.bmp
WizardImageStretch=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
ChangesEnvironment=yes
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
MinVersion=10.0

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
WelcomeLabel1=Welcome to {#MyAppName} Setup
WelcomeLabel2=This wizard will install {#MyAppName} {#MyAppVersion} on your computer.%n%n{#MyAppName} is a fast, lightweight, keyboard-first native file manager written in Rust — with zero background indexers and zero telemetry.%n%nClick Next to continue, or Cancel to exit Setup.
FinishedHeadingLabel={#MyAppName} is Ready
FinishedLabelNoIcons={#MyAppName} {#MyAppVersion} has been installed on your computer.
FinishedLabel={#MyAppName} {#MyAppVersion} has been installed on your computer. You can launch it from the Start Menu or immediately below.

[Tasks]
Name: "startmenuicon"; Description: "Create a &Start Menu shortcut"; GroupDescription: "{cm:AdditionalIcons}"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "addtopath"; Description: "Add Nautix to &PATH (allows running 'nautix' from any terminal)"; GroupDescription: "System integration:"; Flags: unchecked
Name: "contextmenu"; Description: "Add ""&Open with Nautix"" to Windows Explorer folder and drive context menus"; GroupDescription: "System integration:"; Flags: unchecked

[Files]
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\assets\nautix.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "Nautix File Manager"; Tasks: startmenuicon
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "Nautix File Manager"; Tasks: desktopicon

[Registry]
; Register App Paths so Win+R -> "nautix" works cleanly even without adding to PATH
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName}"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueName: "Path"; ValueData: "{app}"

; Windows Explorer context menus (folders, folder background, and drives)
Root: HKA; Subkey: "Software\Classes\Directory\shell\Nautix"; ValueType: string; ValueName: ""; ValueData: "Open with Nautix"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Directory\shell\Nautix"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Directory\shell\Nautix\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: contextmenu

Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\Nautix"; ValueType: string; ValueName: ""; ValueData: "Open with Nautix"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\Nautix"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\Nautix\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%V."""; Tasks: contextmenu

Root: HKA; Subkey: "Software\Classes\Drive\shell\Nautix"; ValueType: string; ValueName: ""; ValueData: "Open with Nautix"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Drive\shell\Nautix"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\Drive\shell\Nautix\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%V."""; Tasks: contextmenu

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure GetEnvLocation(var RootKey: Integer; var SubKey: String);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKEY_LOCAL_MACHINE;
    SubKey := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  end
  else
  begin
    RootKey := HKEY_CURRENT_USER;
    SubKey := 'Environment';
  end;
end;

function NormalizePathEntry(const P: String): String;
begin
  Result := Trim(P);
  if (Length(Result) >= 2) and (Result[1] = '"') and (Result[Length(Result)] = '"') then
    Result := Trim(Copy(Result, 2, Length(Result) - 2));
  if Result <> '' then
    Result := RemoveBackslashUnlessRoot(Result);
end;

procedure EnvAddPath(const DirPath: String);
var
  RootKey: Integer;
  SubKey, Paths, Target, Rest, Entry, NormEntry: String;
  SepPos: Integer;
begin
  Target := NormalizePathEntry(DirPath);
  if Target = '' then
    Exit;

  GetEnvLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Paths := '';

  Rest := Paths;
  while Rest <> '' do
  begin
    SepPos := Pos(';', Rest);
    if SepPos > 0 then
    begin
      Entry := Copy(Rest, 1, SepPos - 1);
      Rest := Copy(Rest, SepPos + 1, Length(Rest) - SepPos);
    end
    else
    begin
      Entry := Rest;
      Rest := '';
    end;
    NormEntry := NormalizePathEntry(Entry);
    if CompareText(NormEntry, Target) = 0 then
      Exit;
  end;

  Paths := TrimRight(Paths);
  if (Paths <> '') and (Copy(Paths, Length(Paths), 1) <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Target;

  if not RegWriteExpandStringValue(RootKey, SubKey, 'Path', Paths) then
    Log('Failed to update PATH in registry.');
end;

procedure EnvRemovePath(const DirPath: String);
var
  RootKey: Integer;
  SubKey, Paths, Target, Rest, Entry, NormEntry, NewPaths: String;
  SepPos: Integer;
  Changed: Boolean;
begin
  Target := NormalizePathEntry(DirPath);
  if Target = '' then
    Exit;

  GetEnvLocation(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Exit;

  Rest := Paths;
  NewPaths := '';
  Changed := False;
  while Rest <> '' do
  begin
    SepPos := Pos(';', Rest);
    if SepPos > 0 then
    begin
      Entry := Copy(Rest, 1, SepPos - 1);
      Rest := Copy(Rest, SepPos + 1, Length(Rest) - SepPos);
    end
    else
    begin
      Entry := Rest;
      Rest := '';
    end;

    NormEntry := NormalizePathEntry(Entry);
    if CompareText(NormEntry, Target) = 0 then
    begin
      Changed := True;
    end
    else if Entry <> '' then
    begin
      if NewPaths <> '' then
        NewPaths := NewPaths + ';';
      NewPaths := NewPaths + Entry;
    end;
  end;

  if Changed then
  begin
    if not RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPaths) then
      Log('Failed to remove Nautix from PATH in registry.');
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    EnvAddPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    EnvRemovePath(ExpandConstant('{app}'));
end;
