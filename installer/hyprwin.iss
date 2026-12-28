; Inno Setup script for hyprwin. Build it with installer\build.ps1, which
; compiles hyprwin in release mode and passes the version from Cargo.toml.
;
; The installer is per-user (no administrator prompt): it installs into
; %LOCALAPPDATA%\Programs\hyprwin, adds a Start menu entry, optionally starts
; hyprwin at sign-in (listed in Task Manager > Startup apps), and registers an
; uninstaller under Settings > Apps.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\target\release\hyprwin.exe"
#endif

[Setup]
; Never change AppId: it is how upgrades (also from gromak, the old name)
; and the uninstaller find hyprwin.
AppId={{BAE55915-B860-400F-9733-5F7D2B688ABF}
AppName=hyprwin
AppVersion={#AppVersion}
AppVerName=hyprwin {#AppVersion}
AppPublisher=hyprwin
AppPublisherURL=https://github.com/BreezyHQ/hyprwin
AppSupportURL=https://github.com/BreezyHQ/hyprwin/issues
AppUpdatesURL=https://github.com/BreezyHQ/hyprwin/releases
DefaultDirName={localappdata}\Programs\hyprwin
DisableDirPage=auto
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
LicenseFile=..\LICENSE
SetupIconFile=..\assets\hyprwin.ico
UninstallDisplayIcon={app}\hyprwin.exe
UninstallDisplayName=hyprwin
OutputDir=..\target\installer
OutputBaseFilename=hyprwin-{#AppVersion}-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; hyprwin is stopped cleanly with --quit (see [Code]); the Restart Manager
; would kill it instead and skip restoring hidden windows.
CloseApplications=no
RestartApplications=no

[Tasks]
Name: startup; Description: "Start hyprwin when I sign in"; GroupDescription: "Startup:"
Name: desktopicon; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\config\default.toml"; DestDir: "{app}"; DestName: "default-config.toml"; Flags: ignoreversion

[InstallDelete]
; Shortcuts from when hyprwin was called gromak.
Type: files; Name: "{userprograms}\gromak.lnk"
Type: files; Name: "{userdesktop}\gromak.lnk"

[Icons]
Name: "{userprograms}\hyprwin"; Filename: "{app}\hyprwin.exe"; Comment: "Tiling window manager"
Name: "{userdesktop}\hyprwin"; Filename: "{app}\hyprwin.exe"; Comment: "Tiling window manager"; Tasks: desktopicon

[Registry]
; The Run key is what Task Manager's Startup apps page lists and toggles.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "hyprwin"; ValueData: """{app}\hyprwin.exe"""; Flags: uninsdeletevalue; Tasks: startup
; Unticking the task on an upgrade removes the entry.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "hyprwin"; ValueType: none; Flags: deletevalue; Tasks: not startup

; hyprwin's previous name: do not start both at sign-in.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "gromak"; ValueType: none; Flags: deletevalue

[Run]
Filename: "{app}\hyprwin.exe"; Description: "Start hyprwin now"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; Restores hidden windows and Windows Snap before the files go away.
Filename: "{app}\hyprwin.exe"; Parameters: "--quit"; Flags: runhidden waituntilterminated; RunOnceId: "QuitHyprwin"

[Code]
// Where gromak, hyprwin's previous name, is installed ('' if it is not).
var
  GromakDir: String;

// Upgrading from gromak: Setup suggests its folder, because the AppId is the
// same. Install into a "hyprwin" folder next to it instead.
procedure InitializeWizard();
var
  Dir: String;
begin
  Dir := RemoveBackslashUnlessRoot(WizardDirValue);
  if not FileExists(AddBackslash(Dir) + 'gromak.exe') then
    exit;
  GromakDir := Dir;
  if (CompareText(ExtractFileName(Dir), 'gromak') = 0) and (ExpandConstant('{param:DIR|}') = '') then
    WizardForm.DirEdit.Text := AddBackslash(ExtractFileDir(Dir)) + 'hyprwin';
end;

// Removes what the gromak installer put in its folder, and the folder if
// nothing else is in it.
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep <> ssPostInstall) or (GromakDir = '') then
    exit;
  DeleteFile(AddBackslash(GromakDir) + 'gromak.exe');
  if CompareText(GromakDir, RemoveBackslashUnlessRoot(ExpandConstant('{app}'))) = 0 then
    exit;
  DeleteFile(AddBackslash(GromakDir) + 'LICENSE.txt');
  DeleteFile(AddBackslash(GromakDir) + 'default-config.toml');
  DeleteFile(AddBackslash(GromakDir) + 'unins000.exe');
  DeleteFile(AddBackslash(GromakDir) + 'unins000.dat');
  RemoveDir(GromakDir);
end;

// Stop a running hyprwin or gromak (any version: they all honour the quit
// message) before its exe is replaced. The new exe is extracted to {tmp} to
// send it.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  ExtractTemporaryFile('hyprwin.exe');
  Exec(ExpandConstant('{tmp}\hyprwin.exe'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;
