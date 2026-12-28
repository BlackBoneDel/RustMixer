; RustMixer.iss — Inno Setup authoring for the Setup .exe (§0.7, deviation 54).
;
; The classic one-file installer for end users. Unlike the MSI it first
; closes any running RustMixer instance — a windowless zombie left by an
; older build locks rustmixer.exe and would make the file replacement fail
; (the exact failure behind the v0.3.1 "still does not open" report: the
; old binary stayed on disk and kept being launched).
;
; Build (from the repository root, after the binaries are copied to dist\):
;
;     iscc packaging\inno\RustMixer.iss /DVersion=0.3.2 /DSrcDir=%CD%\dist
;
; SrcDir must hold rustmixer.exe, rm-watchdog.exe and LICENSE. The binaries
; are built with the static CRT by the CI, so the setup needs no
; prerequisites at all on Windows 10 1803+/11.

#ifndef SrcDir
  #define SrcDir "..\..\dist"
#endif
#ifndef Version
  #define Version "0.0.0"
#endif

#define MyAppName "RustMixer"
#define MyAppExeName "rustmixer.exe"
#define MyAppPublisher "RustMixer Contributors"
#define MyAppId "{{8D6C2F4A-5B1E-4A7D-9E03-2F7A1C6B5D94}"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#Version}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\RustMixer
DefaultGroupName=RustMixer
DisableProgramGroupPage=yes
OutputDir={#SrcDir}
OutputBaseFilename=RustMixer-Setup-{#Version}-x64
Compression=lzma
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\{#MyAppExeName}
ChangesAssociations=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SrcDir}\rustmixer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\rm-watchdog.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\RustMixer"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"
Name: "{autodesktop}\RustMixer"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,RustMixer}"; Flags: nowait postinstall skipifsilent

[Code]
procedure KillRunningApp;
var
  ResultCode: Integer;
begin
  // A running instance (e.g. a windowless zombie left by an older build)
  // locks rustmixer.exe; close it so the files can be replaced. A missing
  // process makes taskkill exit non-zero, which is fine here.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM rustmixer.exe', '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM rm-watchdog.exe', '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  KillRunningApp;
  Result:= '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    KillRunningApp;
end;
