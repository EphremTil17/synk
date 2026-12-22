; Per-user Windows installer for Synk (no UAC prompt, silent upgrade safe).
; Build from the repository root with Inno Setup 6:
;   ISCC.exe /DMyAppVersion=<version> /DBuildDir=..\target\release /DOutputDir=..\dist installer\synk.iss

#ifndef MyAppVersion
  #error Pass the version: /DMyAppVersion=<version>
#endif
#ifndef BuildDir
  #define BuildDir "..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
AppId=Synk
AppName=Synk
AppVersion={#MyAppVersion}
AppVerName=Synk {#MyAppVersion}
AppPublisher=EphremTil17
AppPublisherURL=https://github.com/EphremTil17/synk
AppSupportURL=https://github.com/EphremTil17/synk/issues
AppUpdatesURL=https://github.com/EphremTil17/synk/releases
DefaultDirName={autopf}\Synk
PrivilegesRequired=lowest
; Windows 10 or later: the oldest Windows client that WebView2 (Synk's window) supports is Windows 10
; (2015 LTSC, build 10240), see
; https://learn.microsoft.com/en-us/microsoft-edge/webview2/#supported-windows-versions
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern dynamic
DisableProgramGroupPage=yes
DisableDirPage=auto
SetupIconFile=..\crates\synk-windows\icons\icon.ico
UninstallDisplayIcon={app}\synk-windows.exe
UninstallDisplayName=Synk
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
OutputDir={#OutputDir}
OutputBaseFilename=Synk-{#MyAppVersion}-setup
VersionInfoVersion={#MyAppVersion}.0
VersionInfoTextVersion={#MyAppVersion}
VersionInfoCompany=EphremTil17
VersionInfoProductName=Synk
VersionInfoDescription=Synk Setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BuildDir}\synk-windows.exe"; DestDir: "{app}"; Flags: ignoreversion
; Installed as a service only when the user turns on "Control administrator windows and UAC prompts".
Source: "{#BuildDir}\synk-helper.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Synk"; Filename: "{app}\synk-windows.exe"
Name: "{autodesktop}\Synk"; Filename: "{app}\synk-windows.exe"; Tasks: desktopicon

[UninstallDelete]
; Created dynamically by Synk when the "Explorer Send to menu" setting is enabled.
Type: files; Name: "{usersendto}\Synk.lnk"

[Run]
Filename: "{app}\synk-windows.exe"; Description: "{cm:LaunchProgram,Synk}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\synk-windows.exe"; Check: ShouldSilentRelaunch; Flags: nowait skipifnotsilent

[Code]
const
  SynkMutexName = 'Local\SynkWindowsDaemon_SingleInstance_v1';
  // A launch made while Synk exits waits and starts in its place within 350 ms (EXITING_RETRY plus
  // CONNECT_SLICE in crates/synk-windows/src/single_instance.rs), so Synk counts as gone only once
  // its mutex has stayed free for longer than that.
  SynkGoneMs = 500;
  // Must match crates/synk-windows/src/autostart/mod.rs:20-23,37-41.
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  ApprovedRunKey = 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run';
  StartupValueName = 'Synk';
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Synk_is1';
  // Must match crates/synk-windows/tauri.conf.json:5 ("identifier": "aa.synk.windows").
  WebViewDataFolderName = 'aa.synk.windows';
  // Microsoft-documented Evergreen WebView2 Runtime detection registry keys:
  // https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/distribution
  WebView2ClientKeyWow64 = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2ClientKey = 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  // Must match the state key and the folder in crates/synk-helper.
  HelperStateKey = 'SOFTWARE\Synk Helper';
  HelperInstalledExe = '{commonpf64}\Synk Helper\synk-helper.exe';
  WebView2DownloadUrl = 'https://developer.microsoft.com/en-us/microsoft-edge/webview2/';

var
  IsSilentSetup: Boolean;
  RelaunchAfterSilentInstall: Boolean;
  InstallSucceeded: Boolean;
  PrevInstalledExe: String;
  OldSynkPaths: TStringList;

function HasValidWebView2Version(RootKey: Integer; SubKey: String): Boolean;
var
  Pv: String;
begin
  Result :=
    RegQueryStringValue(RootKey, SubKey, 'pv', Pv) and
    (Trim(Pv) <> '') and
    (Trim(Pv) <> '0.0.0.0');
end;

function IsWebView2Installed(): Boolean;
begin
  Result :=
    HasValidWebView2Version(HKEY_LOCAL_MACHINE, WebView2ClientKeyWow64) or
    HasValidWebView2Version(HKEY_LOCAL_MACHINE, WebView2ClientKey) or
    HasValidWebView2Version(HKEY_CURRENT_USER, WebView2ClientKey);
end;

function ResolveInstalledSynkExe(): String;
var
  InstallLoc: String;
begin
  Result := '';
  if RegQueryStringValue(HKEY_CURRENT_USER, UninstallKey, 'InstallLocation', InstallLoc) and
     (InstallLoc <> '') then
  begin
    Result := AddBackslash(InstallLoc) + 'synk-windows.exe';
  end
  else
  begin
    Result := ExpandConstant('{autopf}\Synk\synk-windows.exe');
  end;
end;

function ExtractExeFromCommand(Cmd: String): String;
var
  Trimmed: String;
  PosEnd: Integer;
begin
  Trimmed := Trim(Cmd);
  if Trimmed = '' then
  begin
    Result := '';
    Exit;
  end;
  if Trimmed[1] = '"' then
  begin
    Delete(Trimmed, 1, 1);
    PosEnd := Pos('"', Trimmed);
    if PosEnd > 0 then
      Result := Copy(Trimmed, 1, PosEnd - 1)
    else
      Result := Trimmed;
  end
  else
  begin
    PosEnd := Pos(' ', Trimmed);
    if PosEnd > 0 then
      Result := Copy(Trimmed, 1, PosEnd - 1)
    else
      Result := Trimmed;
  end;
end;

procedure RecordOldCopyIfOutsideApp(ExePath: String);
var
  CleanPath: String;
  CopyDir: String;
  InstallDir: String;
  I: Integer;
begin
  CleanPath := Trim(ExePath);
  if (CleanPath = '') or (OldSynkPaths = nil) then
  begin
    Exit;
  end;
  CopyDir := RemoveBackslashUnlessRoot(ExtractFileDir(CleanPath));
  InstallDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  if (CopyDir = '') or (CompareText(CopyDir, InstallDir) = 0) then
  begin
    Exit;
  end;
  for I := 0 to OldSynkPaths.Count - 1 do
  begin
    if CompareText(OldSynkPaths[I], CleanPath) = 0 then
    begin
      Exit;
    end;
  end;
  OldSynkPaths.Add(CleanPath);
end;

function InitializeSetup(): Boolean;
var
  ErrorCode: Integer;
begin
  IsSilentSetup := WizardSilent;
  // Relaunch after a silent upgrade when launched by Synk's updater (/SYNKRELAUNCH=1) or when
  // an existing Synk daemon was already running at setup startup.
  RelaunchAfterSilentInstall :=
    (ExpandConstant('{param:SYNKRELAUNCH|0}') = '1') or CheckForMutexes(SynkMutexName);
  InstallSucceeded := False;
  PrevInstalledExe := ResolveInstalledSynkExe();
  OldSynkPaths := TStringList.Create;

  if (not IsSilentSetup) and (not IsWebView2Installed()) then
  begin
    if MsgBox(
      'Synk needs the Microsoft Edge WebView2 Runtime to show its window, and it was not found on this PC.' + #13#10#13#10 +
      'Download the Evergreen WebView2 Runtime from:' + #13#10 +
      WebView2DownloadUrl + #13#10#13#10 +
      'Open that download page now? (You can still continue installing Synk.)',
      mbInformation,
      MB_YESNO or MB_DEFBUTTON1
    ) = IDYES then
    begin
      ShellExec('open', WebView2DownloadUrl, '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode);
    end;
  end;

  Result := True;
end;

function ShouldSilentRelaunch(): Boolean;
begin
  Result := RelaunchAfterSilentInstall;
end;

function WaitForSynkExit(TimeoutMs: Integer): Boolean;
var
  Elapsed: Integer;
begin
  Elapsed := 0;
  while CheckForMutexes(SynkMutexName) and (Elapsed < TimeoutMs) do
  begin
    Sleep(100);
    Elapsed := Elapsed + 100;
  end;
  Result := not CheckForMutexes(SynkMutexName);
end;

// Whether no Synk runs and none takes over: its mutex stays free for SynkGoneMs. Returns False as
// soon as a Synk holds it.
function SynkStaysGone(): Boolean;
var
  Elapsed: Integer;
begin
  Elapsed := 0;
  while (not CheckForMutexes(SynkMutexName)) and (Elapsed < SynkGoneMs) do
  begin
    Sleep(50);
    Elapsed := Elapsed + 50;
  end;
  Result := not CheckForMutexes(SynkMutexName);
end;

// Close any running Synk for the current user:
// 1. In interactive mode, tell the user once that Synk will be closed; in silent mode, say nothing.
// 2. Ask Synk to quit gracefully via `--quit` (single-instance pipe, bounded to 2 s) and wait up
//    to 5 seconds. When `PathsFile` is non-empty, `--quit` also records running copies' paths.
// 3. If still running after 5 seconds (e.g. 0.4.0 from a zip folder which drops unknown pipe
//    request kinds), terminate this user's `synk-windows.exe` processes regardless of folder and
//    wait for handles to close.
// 4. Repeat 2 and 3 for a Synk that starts in the place of the closed one (a launch the user made
//    while it exited), up to three times.
function CloseRunningSynk(GracefulExe: String; IsSilent: Boolean; PromptText: String; PathsFile: String): Boolean;
var
  ResultCode: Integer;
  QuitArgs: String;
  Attempt: Integer;
begin
  Result := SynkStaysGone;
  if Result then
  begin
    Exit;
  end;

  if not IsSilent then
  begin
    MsgBox(PromptText, mbInformation, MB_OK);
  end;

  for Attempt := 1 to 3 do
  begin
    if (GracefulExe <> '') and FileExists(GracefulExe) then
    begin
      QuitArgs := '--quit';
      // The file is written anew each time: keep the paths of the copies that ran at first.
      if (PathsFile <> '') and (Attempt = 1) then
      begin
        QuitArgs := QuitArgs + ' --write-paths="' + PathsFile + '"';
      end;
      Exec(GracefulExe, QuitArgs, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    end;

    if not WaitForSynkExit(5000) then
    begin
      Exec(
        ExpandConstant('{sys}\taskkill.exe'),
        '/F /FI "USERNAME eq ' + GetUserNameString + '" /IM synk-windows.exe',
        '',
        SW_HIDE,
        ewWaitUntilTerminated,
        ResultCode
      );
      if not WaitForSynkExit(2000) then
      begin
        Exit;
      end;
    end;

    Result := SynkStaysGone;
    if Result then
    begin
      Exit;
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  HelperExe: String;
  PathsFile: String;
  ExistingRunCmd: String;
  Lines: TArrayOfString;
  I: Integer;
begin
  Result := '';
  if OldSynkPaths <> nil then
  begin
    OldSynkPaths.Clear;
  end;

  if RegQueryStringValue(HKEY_CURRENT_USER, RunKey, StartupValueName, ExistingRunCmd) then
  begin
    RecordOldCopyIfOutsideApp(ExtractExeFromCommand(ExistingRunCmd));
  end;

  if not SynkStaysGone then
  begin
    ExtractTemporaryFile('synk-windows.exe');
    HelperExe := ExpandConstant('{tmp}\synk-windows.exe');
    PathsFile := ExpandConstant('{tmp}\running-synk-paths.txt');
    if not CloseRunningSynk(
      HelperExe,
      WizardSilent,
      'Synk is currently running and will be closed so setup can continue.',
      PathsFile
    ) then
    begin
      Result := 'Synk is still running and could not be closed. Quit Synk from the system tray and try again.';
    end;
    if FileExists(PathsFile) and LoadStringsFromFile(PathsFile, Lines) then
    begin
      for I := 0 to GetArrayLength(Lines) - 1 do
      begin
        RecordOldCopyIfOutsideApp(Lines[I]);
      end;
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  PathList: String;
  I: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    // If Synk's per-user Run value already exists (for example from a 0.4.0 zip folder), point it
    // at the installed exe. Never create the entry when the user has not enabled autostart.
    if RegValueExists(HKEY_CURRENT_USER, RunKey, StartupValueName) then
    begin
      RegWriteStringValue(
        HKEY_CURRENT_USER,
        RunKey,
        StartupValueName,
        '"' + ExpandConstant('{app}\synk-windows.exe') + '" --minimized'
      );
    end;

    // Interactive setup lists older copies outside the install folder once without deleting them.
    if (not WizardSilent) and (OldSynkPaths <> nil) and (OldSynkPaths.Count > 0) then
    begin
      PathList := '';
      for I := 0 to OldSynkPaths.Count - 1 do
      begin
        PathList := PathList + OldSynkPaths[I] + #13#10;
      end;
      MsgBox(
        'Older copies of Synk were found outside the install folder:' + #13#10#13#10 +
        PathList + #13#10 +
        'Delete them and pin Synk again from the Start menu so Windows does not launch an older version.',
        mbInformation,
        MB_OK
      );
    end;
  end
  else if CurStep = ssDone then
  begin
    InstallSucceeded := True;
  end;
end;

procedure DeinitializeSetup();
var
  ResultCode: Integer;
begin
  // If a silent update failed before completing and Synk is not already running, restart the
  // previously installed Synk with `--update-failed=<version>` so the user sees `failed`.
  if IsSilentSetup and RelaunchAfterSilentInstall and (not InstallSucceeded) and
     (not CheckForMutexes(SynkMutexName)) then
  begin
    if (PrevInstalledExe <> '') and FileExists(PrevInstalledExe) then
    begin
      Exec(
        PrevInstalledExe,
        '--update-failed=' + ExpandConstant('{#MyAppVersion}'),
        '',
        SW_SHOWNORMAL,
        ewNoWait,
        ResultCode
      );
    end;
  end;
  if OldSynkPaths <> nil then
  begin
    OldSynkPaths.Free;
    OldSynkPaths := nil;
  end;
end;

// Offer to remove the admin helper, which is installed for the whole PC and not part of this per-user
// install. Its own installed copy does the removal, so the program that gets administrator rights is
// one only administrators can change; the copy beside Synk serves when that one is missing.
procedure OfferHelperRemoval();
var
  HelperExe: String;
  ResultCode: Integer;
  Removed: Boolean;
begin
  if not RegKeyExists(HKLM64, HelperStateKey) then
  begin
    Exit;
  end;
  Removed := False;
  if MsgBox(
    'Also remove Synk''s helper service? It is removed for every user of this PC.' + #13#10#13#10 +
    '(Windows will ask for administrator permission.)',
    mbConfirmation,
    MB_YESNO or MB_DEFBUTTON1
  ) = IDYES then
  begin
    HelperExe := ExpandConstant(HelperInstalledExe);
    if not FileExists(HelperExe) then
    begin
      HelperExe := ExpandConstant('{app}\synk-helper.exe');
    end;
    Removed :=
      ShellExec('runas', HelperExe, '--uninstall', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and
      (ResultCode = 0);
  end;
  if not Removed then
  begin
    MsgBox(
      'Synk''s helper service is still on this PC. You can remove it in Settings > Apps > Synk Helper.',
      mbInformation,
      MB_OK
    );
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
  WebViewDir: String;
  InstalledExe: String;
  ErrorCode: Integer;
begin
  // Uninstall raises usAppMutexCheck after the user confirmed "Are you sure?" and before
  // anything is removed, so answering No leaves Synk running. Abort here stops the uninstall.
  if CurUninstallStep = usAppMutexCheck then
  begin
    if not CloseRunningSynk(
      ExpandConstant('{app}\synk-windows.exe'),
      UninstallSilent,
      'Synk is currently running and will be closed to uninstall.',
      ''
    ) then
    begin
      if not UninstallSilent then
      begin
        MsgBox(
          'Synk is still running and could not be closed. Quit Synk from the system tray and try again.',
          mbError,
          MB_OK
        );
      end;
      Abort;
    end;
  end
  else if CurUninstallStep = usUninstall then
  begin
    // Ask once on interactive uninstall whether to remove Synk's Windows Firewall rule before
    // removing files (silent uninstall leaves the rule untouched).
    if not UninstallSilent then
    begin
      InstalledExe := ExpandConstant('{app}\synk-windows.exe');
      if FileExists(InstalledExe) then
      begin
        if MsgBox(
          'Do you also want to remove Synk''s Windows Firewall rule?' + #13#10#13#10 +
          '(Windows will ask for administrator permission.)',
          mbConfirmation,
          MB_YESNO or MB_DEFBUTTON2
        ) = IDYES then
        begin
          ShellExec(
            'runas',
            InstalledExe,
            '--fix-firewall remove',
            '',
            SW_HIDE,
            ewWaitUntilTerminated,
            ErrorCode
          );
        end;
      end;
      OfferHelperRemoval();
    end;
    RegDeleteValue(HKEY_CURRENT_USER, RunKey, StartupValueName);
    RegDeleteValue(HKEY_CURRENT_USER, ApprovedRunKey, StartupValueName);
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    // Leave user settings, paired devices, logs, WebView2 data, and received files intact on
    // silent uninstalls and by default on interactive uninstalls unless the user opts in.
    if not UninstallSilent then
    begin
      DataDir := ExpandConstant('{localappdata}\Synk');
      WebViewDir := ExpandConstant('{localappdata}\' + WebViewDataFolderName);
      if DirExists(DataDir) or DirExists(WebViewDir) then
      begin
        if MsgBox(
          'Do you also want to remove Synk''s settings, paired devices, logs, and WebView2 data in:' + #13#10 +
          DataDir + #13#10 +
          WebViewDir + #13#10#13#10 +
          '(Your received files in Downloads\Synk are always kept.)',
          mbConfirmation,
          MB_YESNO or MB_DEFBUTTON2
        ) = IDYES then
        begin
          if DirExists(DataDir) then
            DelTree(DataDir, True, True, True);
          if DirExists(WebViewDir) then
            DelTree(WebViewDir, True, True, True);
        end;
      end;
    end;
  end;
end;
