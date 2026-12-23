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

; Everything that decides a path, a key, a process or the mutex comes from this one name.
#ifndef MyAppName
  #define MyAppName "Synk"
#endif
#define AppExe LowerCase(MyAppName) + "-windows.exe"
#define HelperExe LowerCase(MyAppName) + "-helper.exe"
; Must match the AppUserModelID and the notification class in crates/synk-windows.
#define AppUserModelId "EphremTil17." + MyAppName
#if MyAppName == "Synk"
  #define ActivatorClsid "6D1C2B0E-5A7F-4E0B-9C43-8E2F7A61D9B4"
  #define HelperRoot "HKLM64"
  #define AdminVerb "runas"
#else
  ; The copy scripts/test-installer.ps1 tries out: it never asks for administrator rights.
  #define ActivatorClsid "6D1C2B0E-5A7F-4E0B-9C43-000000000000"
  #define HelperRoot "HKCU"
  #define AdminVerb "open"
#endif

[Setup]
AppId={#MyAppName}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=EphremTil17
AppPublisherURL=https://github.com/EphremTil17/synk
AppSupportURL=https://github.com/EphremTil17/synk/issues
AppUpdatesURL=https://github.com/EphremTil17/synk/releases
DefaultDirName={autopf}\{#MyAppName}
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
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#MyAppName}
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no
OutputDir={#OutputDir}
OutputBaseFilename={#MyAppName}-{#MyAppVersion}-setup
VersionInfoVersion={#MyAppVersion}.0
VersionInfoTextVersion={#MyAppVersion}
VersionInfoCompany=EphremTil17
VersionInfoProductName={#MyAppName}
VersionInfoDescription=Synk Setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
; Inno Setup always asks this first; AskWhatToRemove follows it.
ConfirmUninstall=Uninstall %1? Next, you can choose what else to remove.
; Also follows the message about what could not be removed, so it has to be true then too.
UninstalledAll=%1 has been uninstalled, and everything else you chose is gone too.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#BuildDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
; Installed as a service only when the user turns on "Control administrator windows and UAC prompts".
Source: "{#BuildDir}\{#HelperExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; Windows shows Synk's notifications under the Start menu shortcut's ID, and a click on one starts the
; class below.
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#AppExe}"; AppUserModelID: "{#AppUserModelId}"; AppUserModelToastActivatorCLSID: "{#ActivatorClsid}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#AppExe}"; AppUserModelID: "{#AppUserModelId}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Classes\CLSID\{{{#ActivatorClsid}}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\CLSID\{{{#ActivatorClsid}}\LocalServer32"; ValueType: string; ValueData: """{app}\{#AppExe}"""

[UninstallDelete]
; Created dynamically by Synk when the "Explorer Send to menu" setting is enabled.
Type: files; Name: "{usersendto}\{#MyAppName}.lnk"
Type: filesandordirs; Name: "{localappdata}\{#MyAppName}\updates"

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,Synk}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\{#AppExe}"; Check: ShouldSilentRelaunch; Flags: nowait skipifnotsilent

[Code]
const
  SynkMutexName = 'Local\{#MyAppName}WindowsDaemon_SingleInstance_v1';
  // A launch made while Synk exits waits and starts in its place within 350 ms (EXITING_RETRY plus
  // CONNECT_SLICE in crates/synk-windows/src/single_instance.rs), so Synk counts as gone only once
  // its mutex has stayed free for longer than that.
  SynkGoneMs = 500;
  // Must match crates/synk-windows/src/autostart/mod.rs:20-23,37-41.
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  ApprovedRunKey = 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run';
  StartupValueName = '{#MyAppName}';
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppName}_is1';
  // Must match crates/synk-windows/tauri.conf.json:5 ("identifier": "aa.synk.windows").
  WebViewDataFolderName = 'aa.{#LowerCase(MyAppName)}.windows';
  // Microsoft-documented Evergreen WebView2 Runtime detection registry keys:
  // https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/distribution
  WebView2ClientKeyWow64 = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WebView2ClientKey = 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  // Must match the state key and the folder in crates/synk-helper.
  HelperStateKey = 'SOFTWARE\{#MyAppName} Helper';
  HelperInstalledExe = '{commonpf64}\{#MyAppName} Helper\{#HelperExe}';
  TrayIconsKey = 'Control Panel\NotifyIconSettings';
  // The Start menu's records, one key per program: its AppUserModelID or its path.
  StartMenuRecord = 'Software\Microsoft\Windows\CurrentVersion\Start\TileProperties\W~';
  WebView2DownloadUrl = 'https://developer.microsoft.com/en-us/microsoft-edge/webview2/';

var
  IsSilentSetup: Boolean;
  RelaunchAfterSilentInstall: Boolean;
  InstallSucceeded: Boolean;
  PrevInstalledExe: String;
  OldSynkPaths: TStringList;
  // What the user chose to remove as well; a silent uninstall leaves all three False.
  RemoveData: Boolean;
  RemoveFirewallRule: Boolean;
  RemoveHelper: Boolean;
  NotRemoved: String;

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
    Result := AddBackslash(InstallLoc) + '{#AppExe}';
  end
  else
  begin
    Result := ExpandConstant('{autopf}\{#MyAppName}\{#AppExe}');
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
// 1. Ask Synk to quit gracefully via `--quit` (single-instance pipe, bounded to 2 s) and wait up
//    to 5 seconds. When `PathsFile` is non-empty, `--quit` also records running copies' paths.
// 2. If still running after 5 seconds (e.g. 0.4.0 from a zip folder which drops unknown pipe
//    request kinds), terminate this user's `synk-windows.exe` processes regardless of folder and
//    wait for handles to close.
// 3. Repeat 1 and 2 for a Synk that starts in the place of the closed one (a launch the user made
//    while it exited), up to three times.
function CloseRunningSynk(GracefulExe: String; PathsFile: String): Boolean;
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
        '/F /FI "USERNAME eq ' + GetUserNameString + '" /IM {#AppExe}',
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
    if not WizardSilent then
    begin
      MsgBox('Synk is currently running and will be closed so setup can continue.', mbInformation, MB_OK);
    end;
    ExtractTemporaryFile('{#AppExe}');
    HelperExe := ExpandConstant('{tmp}\{#AppExe}');
    PathsFile := ExpandConstant('{tmp}\running-synk-paths.txt');
    if not CloseRunningSynk(HelperExe, PathsFile) then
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
        '"' + ExpandConstant('{app}\{#AppExe}') + '" --minimized'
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

// AddText and AddCheckBox put the next line on the form at `Y` and move `Y` below it.
procedure AddText(Form: TSetupForm; var Y: Integer; Text: String; Indent, SpaceBelow: Integer; Bold: Boolean);
var
  Line: TNewStaticText;
begin
  Line := TNewStaticText.Create(Form);
  Line.Parent := Form;
  Line.AutoSize := False;
  Line.WordWrap := True;
  Line.SetBounds(ScaleX(20 + Indent), Y, Form.ClientWidth - ScaleX(40 + Indent), 0);
  if Bold then
    Line.Font.Style := [fsBold];
  Line.Caption := Text;
  Line.AdjustHeight;
  Y := Y + Line.Height + ScaleY(SpaceBelow);
end;

function AddCheckBox(Form: TSetupForm; var Y: Integer; Text: String; Checked: Boolean): TNewCheckBox;
begin
  Result := TNewCheckBox.Create(Form);
  Result.Parent := Form;
  Result.SetBounds(ScaleX(20), Y, Form.ClientWidth - ScaleX(40), ScaleY(20));
  Result.Caption := Text;
  Result.Checked := Checked;
  Y := Y + ScaleY(24);
end;

function AddButton(Form: TSetupForm; Text: String; FromRight, ModalResult: Integer): TNewButton;
begin
  Result := TNewButton.Create(Form);
  Result.Parent := Form;
  Result.SetBounds(Form.ClientWidth - ScaleX(FromRight), Form.ClientHeight - ScaleY(41), ScaleX(80), ScaleY(25));
  Result.Caption := Text;
  Result.ModalResult := ModalResult;
end;

// The one window of an interactive uninstall. Returns False when the user cancels.
function AskWhatToRemove(): Boolean;
var
  Form: TSetupForm;
  DataBox, FirewallBox, HelperBox: TNewCheckBox;
  HelperInstalled: Boolean;
  Height, Y: Integer;
begin
  HelperInstalled := RegKeyExists({#HelperRoot}, HelperStateKey);
  Height := 336;
  if HelperInstalled then
    Height := 360;
  // Scales the size itself; ScaleX and ScaleY here, as Inno Setup's older examples have it, would scale twice.
  Form := CreateCustomForm(560, Height, True, True);
  try
    Form.Caption := 'Uninstall Synk';
    Y := ScaleY(18);
    AddText(Form, Y, 'Synk cleans up after itself.', 0, 8, True);
    AddText(Form, Y,
      'It closes if it is running, and these always go:' + #13#10 +
      '  •  the program, its shortcuts and its Send to entry' + #13#10 +
      '  •  its startup entry and everything else it added to the registry' + #13#10 +
      '  •  what Windows noted about its icons and notifications' + #13#10 +
      '  •  downloaded updates', 0, 14, False);
    AddText(Form, Y, 'The rest is up to you:', 0, 6, False);
    DataBox := AddCheckBox(Form, Y, 'Also remove my Synk data: settings, paired phones, logs and half-received files', False);
    FirewallBox := AddCheckBox(Form, Y, 'Also remove Synk''s Windows Firewall rule', False);
    if HelperInstalled then
    begin
      HelperBox := AddCheckBox(Form, Y, 'Also remove the admin helper, for everyone on this PC', True);
      AddText(Form, Y, 'Windows asks for administrator permission for each of the last two.', 18, 14, False);
    end
    else
      AddText(Form, Y, 'Windows asks for administrator permission for the firewall rule.', 18, 14, False);
    AddText(Form, Y,
      'The files you received are never deleted. They stay in Downloads\Synk, or in the folder you chose for them.',
      0, 0, False);
    Form.ActiveControl := AddButton(Form, 'Uninstall', 186, mrOk);
    AddButton(Form, 'Cancel', 96, mrCancel).Cancel := True;

    Result := Form.ShowModal = mrOk;
    RemoveData := DataBox.Checked;
    RemoveFirewallRule := FirewallBox.Checked;
    RemoveHelper := HelperInstalled and HelperBox.Checked;
  finally
    Form.Free;
  end;
end;

procedure NoteNotRemoved(What: String);
begin
  NotRemoved := NotRemoved + #13#10 + '  •  ' + What;
end;

// Windows asks the user for administrator permission; a refusal counts as not done.
function RunAsAdministrator(Exe: String; Args: String): Boolean;
var
  ResultCode: Integer;
begin
  Result :=
    ShellExec('{#AdminVerb}', Exe, Args, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0);
end;

// The helper's own installed copy removes it, so the program that gets administrator rights is one
// only administrators can change; the copy beside Synk serves when that one is missing.
function UninstallHelper(): Boolean;
var
  Exe: String;
begin
  Exe := ExpandConstant(HelperInstalledExe);
  if not FileExists(Exe) then
    Exe := ExpandConstant('{app}\{#HelperExe}');
  Result := RunAsAdministrator(Exe, '--uninstall');
end;

// What Windows keeps for notifications sent under `Id`.
procedure RemoveNotificationRecords(Id: String);
begin
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\AppUserModelId\' + Id);
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\' + Id);
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Microsoft\Windows\CurrentVersion\PushNotifications\Backup\' + Id);
end;

// Windows numbers every tray icon and names the notifications of older Synk versions after that number.
procedure RemoveTrayIconRecords();
var
  Numbers: TArrayOfString;
  Exe: String;
  I: Integer;
begin
  if not RegGetSubkeyNames(HKCU, TrayIconsKey, Numbers) then
    Exit;
  for I := 0 to GetArrayLength(Numbers) - 1 do
  begin
    if RegQueryStringValue(HKCU, TrayIconsKey + '\' + Numbers[I], 'ExecutablePath', Exe) and
       (CompareText(Exe, ExpandConstant('{app}\{#AppExe}')) = 0) then
    begin
      RegDeleteKeyIncludingSubkeys(HKCU, TrayIconsKey + '\' + Numbers[I]);
      RemoveNotificationRecords('NotifyIconGeneratedAumid_' + Numbers[I]);
    end;
  end;
end;

procedure RemoveStartMenuRecords();
begin
  RegDeleteKeyIncludingSubkeys(HKCU, StartMenuRecord + '{#AppUserModelId}');
  RegDeleteKeyIncludingSubkeys(HKCU, StartMenuRecord + ExpandConstant('{app}\{#AppExe}'));
  RegDeleteKeyIfEmpty(HKCU, StartMenuRecord + ExpandConstant('{app}'));
end;

function DownloadsFolder(): String;
var
  Shell: Variant;
begin
  Shell := CreateOleObject('Shell.Application');
  Result := Shell.NameSpace('shell:Downloads').Self.Path;
end;

procedure RemoveFolder(Folder: String);
begin
  if DirExists(Folder) and not DelTree(Folder, True, True, True) then
    NoteNotRemoved(Folder);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  // Uninstall raises usAppMutexCheck after the user confirmed ConfirmUninstall and before anything is
  // removed. Abort here stops the uninstall.
  if CurUninstallStep = usAppMutexCheck then
  begin
    if not UninstallSilent and not AskWhatToRemove then
      Abort;
    if not CloseRunningSynk(ExpandConstant('{app}\{#AppExe}'), '') then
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
    if RemoveFirewallRule and not RunAsAdministrator(ExpandConstant('{app}\{#AppExe}'), '--fix-firewall remove') then
      NoteNotRemoved('Synk''s Windows Firewall rule. You can delete it in Windows Defender Firewall, under Inbound Rules.');
    if RemoveHelper and not UninstallHelper then
      NoteNotRemoved('The admin helper. You can remove it in Settings > Apps > Synk Helper.');
    RegDeleteValue(HKEY_CURRENT_USER, RunKey, StartupValueName);
    RegDeleteValue(HKEY_CURRENT_USER, ApprovedRunKey, StartupValueName);
    RemoveTrayIconRecords;
    RemoveNotificationRecords('{#AppUserModelId}');
    RemoveStartMenuRecords;
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    if RemoveData then
    begin
      RemoveFolder(ExpandConstant('{localappdata}\{#MyAppName}'));
      RemoveFolder(ExpandConstant('{localappdata}\') + WebViewDataFolderName);
      // Where versions before 0.2.0 kept their data.
      RemoveFolder(ExpandConstant('{userappdata}\{#MyAppName}'));
      // Files that arrived only in part (`PARTIAL_DIR` in files/receiver.rs). The finished ones beside it stay.
      RemoveFolder(DownloadsFolder + '\{#MyAppName}\.synk-partial');
    end;
    if NotRemoved <> '' then
      MsgBox('This could not be removed and is still on this PC:' + #13#10 + NotRemoved, mbInformation, MB_OK);
  end;
end;
