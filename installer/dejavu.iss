; DejaVu 2.0 per-user setup (Inno Setup 6).
;
; Built by tools\installer\build.ps1, which passes AppVersion, FileVersion and SourceExe
; (and TestId for the sandboxed test builds). See installer\README.md.
;
; Rules this script keeps (stage 5 Task 2a):
; - Per-user only: no admin, no UAC, never an all-users install.
; - A running DejaVu (1.x or 2.0) is closed only with consent, through its quit event,
;   and if it does not go, setup changes nothing. No process is ever killed.
; - The HKCU Run value moves to the new exe only if it already exists.
; - The shared user data (config, log, library, buffer, clips) is never touched.

#ifndef AppVersion
  #error AppVersion is not defined; build with tools\installer\build.ps1
#endif
#ifndef FileVersion
  #error FileVersion is not defined; build with tools\installer\build.ps1
#endif
#ifndef SourceExe
  #error SourceExe is not defined; build with tools\installer\build.ps1
#endif

; Test builds (build.ps1 -Test <id>) differ from the real one only in these names, so the
; tests never meet the real Run value, mutex, quit event, uninstall entry or Start Menu.
#ifdef TestId
  #define AppIdValue "DejaVuTest-" + TestId
  #define AppNameValue "DejaVu Test " + TestId
  #define RunKey "Software\DejaVuInstallerTest-" + TestId + "\Run"
  #define MutexName "DejaVuTest-" + TestId + ".SingleInstance"
  #define QuitEvent "Local\DejaVuTest-" + TestId + ".Quit"
  #define GroupName "DejaVu Test " + TestId
  #define TaskName "DejaVuTest-" + TestId
#endif

; The AppId is fixed forever: Windows and Inno find an earlier install (upgrade, uninstall
; entry, previous folder) by it. Never change it, or 2.0.x would install as a second app.
#ifndef AppIdValue
  #define AppIdValue "{{D24BCA8A-C415-448E-A7C3-50503B5A2627}"
#endif
#ifndef AppNameValue
  #define AppNameValue "DejaVu"
#endif
; The value 1.x and 2.0 both write (shell::run_value: the quoted exe path).
#ifndef RunKey
  #define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#endif
#ifndef RunName
  #define RunName "DejaVu"
#endif
; Local\DejaVu.SingleInstance, byte for byte 1.4's. Opened below as "Local\" + MutexName.
#ifndef MutexName
  #define MutexName "DejaVu.SingleInstance"
#endif
; 1.2.10 and later (and 2.0) quit when this auto-reset event is set.
#ifndef QuitEvent
  #define QuitEvent "Local\DejaVu.Quit"
#endif
#ifndef GroupName
  #define GroupName "DejaVu"
#endif
; The task an elevated 1.x or 2.0 registers for autostart. Only ever queried.
#ifndef TaskName
  #define TaskName "DejaVu"
#endif

#define NoticesFile AddBackslash(SourcePath) + "..\THIRD-PARTY-NOTICES.txt"

[Setup]
AppId={#AppIdValue}
AppName={#AppNameValue}
AppVersion={#AppVersion}
AppVerName={#AppNameValue} {#AppVersion}
AppPublisher=DejaVu
AppPublisherURL=https://github.com/blancodagoat/DejaVu
AppSupportURL=https://github.com/blancodagoat/DejaVu/issues
AppUpdatesURL=https://github.com/blancodagoat/DejaVu/releases
VersionInfoVersion={#FileVersion}
; Inno takes only numbers here (the fixed-info product version); the ProductVersion string
; that Windows and release.ps1 read is VersionInfoProductTextVersion.
VersionInfoProductVersion={#FileVersion}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoTextVersion={#FileVersion}
VersionInfoProductName=DejaVu
VersionInfoCompany=DejaVu
VersionInfoDescription=DejaVu Setup
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\DejaVu
; A per-user app of 30 MB: the folder page only slows people down. /DIR= still works.
DisableDirPage=yes
; No Ready page and no tasks page: the welcome page ends with Install.
DisableReadyPage=yes
DefaultGroupName={#GroupName}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.19041
SetupIconFile=..\assets\app.ico
UninstallDisplayIcon={app}\DejaVu.exe
UninstallDisplayName={#AppNameValue}
OutputDir=..\target\installer
#ifdef TestId
OutputBaseFilename=DejaVuTest-{#TestId}-Setup
#else
OutputBaseFilename=DejaVu-Setup-{#AppVersion}
#endif
; The app's own look (Inno Setup 6.6+): its dark background, no bevels, a dark title bar.
; One welcome page carries the logo, the text, the shortcut box and Install ([Code]).
WizardStyle=modern dark hidebevels includetitlebar
WizardBackColor=#12100e
WizardImageFile=
WizardSmallImageFile=
DisableWelcomePage=no
Compression=lzma2
SolidCompression=yes
; Restart Manager would close (or in a silent run, end) whatever holds a file in {app}.
; DejaVu is only ever closed through its quit event, with consent, in the code below.
CloseApplications=no
RestartApplications=no
RestartIfNeededByRun=no
; Signing exists only when build.ps1 -Sign defines Sign and passes the DejaVuSign command.
#ifdef Sign
SignTool=DejaVuSign
SignedUninstaller=yes
#endif

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[Messages]
SetupWindowTitle=DejaVu Setup
ClickFinish=
FinishedHeadingLabel=DejaVu is installed
FinishedLabelNoIcons=It runs from the tray and keeps the last few minutes of your screen. Press your save hotkey to keep a clip.
FinishedLabel=It runs from the tray and keeps the last few minutes of your screen. Press your save hotkey to keep a clip.
WizardInstalling=Installing DejaVu
InstallingLabel=This takes a few seconds.

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "DejaVu.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
; The welcome logo, one per DPI step (tools\make-icons.py); setup-only.
Source: "..\assets\installer\logo-*.png"; Flags: dontcopy
#if FileExists(NoticesFile)
Source: "{#NoticesFile}"; DestDir: "{app}"; Flags: ignoreversion
#endif

[Icons]
Name: "{group}\{#AppNameValue}"; Filename: "{app}\DejaVu.exe"
Name: "{autodesktop}\{#AppNameValue}"; Filename: "{app}\DejaVu.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\DejaVu.exe"; Description: "Start DejaVu"; Flags: postinstall skipifsilent nowait

[UninstallDelete]
Type: dirifempty; Name: "{app}"

[Code]
const
  SYNCHRONIZE = $00100000;
  EVENT_MODIFY_STATE = $0002;
  ERROR_ACCESS_DENIED = 5;
  LMEM_ZEROINIT = $0040;
  CloseWaitMs = 15000;
  TrayMessage = 'Quit DejaVu from its tray icon, then run setup again.';
  UninstallTrayMessage = 'Quit DejaVu from its tray icon, then uninstall again.';
  TaskNote = 'DejaVu starts as administrator at sign-in from the old copy. Open the new DejaVu, ' +
    'choose Restart as administrator once, and it moves that to the new copy.';

var
  OldRunData: String;
  RunExisted: Boolean;
  OldCopies: TArrayOfString;
  OldCopyBox: TNewCheckBox;
  TaskExists: Boolean;
  ShortcutBox: TNewCheckBox;
  ShortcutBoxSet: Boolean;

function OpenMutexW(Access: Cardinal; Inherit: Boolean; Name: String): Cardinal;
  external 'OpenMutexW@kernel32.dll stdcall';
function OpenEventW(Access: Cardinal; Inherit: Boolean; Name: String): Cardinal;
  external 'OpenEventW@kernel32.dll stdcall';
function SetEvent(Handle: Cardinal): Boolean;
  external 'SetEvent@kernel32.dll stdcall';
function CloseHandle(Handle: Cardinal): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';
function LocalAlloc(Flags: Cardinal; Bytes: Cardinal): Cardinal;
  external 'LocalAlloc@kernel32.dll stdcall';
function LocalFree(Mem: Cardinal): Cardinal;
  external 'LocalFree@kernel32.dll stdcall';
procedure RtlMoveMemory(var Dest: Cardinal; Src: Cardinal; Len: Cardinal);
  external 'RtlMoveMemory@kernel32.dll stdcall';
function lstrcpynW(Dest: String; Src: Cardinal; MaxLen: Integer): Cardinal;
  external 'lstrcpynW@kernel32.dll stdcall';
function GetFileVersionInfoSizeW(FileName: String; var Handle: Cardinal): Cardinal;
  external 'GetFileVersionInfoSizeW@version.dll stdcall';
function GetFileVersionInfoW(FileName: String; Handle: Cardinal; Len: Cardinal; Data: Cardinal): Boolean;
  external 'GetFileVersionInfoW@version.dll stdcall';
function VerQueryValueW(Block: Cardinal; SubBlock: String; var Buffer: Cardinal; var Len: Cardinal): Boolean;
  external 'VerQueryValueW@version.dll stdcall';

{ 0: not running. 1: running, mutex visible. 2: running elevated (the name exists but a
  normal process is denied it), so it cannot be asked to quit from here. }
function InstanceState(): Integer;
var
  H: Cardinal;
begin
  H := OpenMutexW(SYNCHRONIZE, False, 'Local\{#MutexName}');
  if H <> 0 then begin
    CloseHandle(H);
    Result := 1;
  end else if DLLGetLastError() = ERROR_ACCESS_DENIED then
    Result := 2
  else
    Result := 0;
end;

function HasSwitch(const Name: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), Name) = 0 then
      Result := True;
end;

{ Empty when DejaVu is not running (any more); otherwise the reason to stop. }
function CloseDejaVu(Silent: Boolean; const GiveUp: String): String;
var
  State, Waited, Choice: Integer;
  H: Cardinal;
begin
  Result := '';
  State := InstanceState();
  if State = 0 then
    Exit;
  Log('DejaVu is running (state ' + IntToStr(State) + ')');
  if Silent then begin
    if not HasSwitch('/CLOSEDEJAVU') then begin
      Result := 'DejaVu is running. ' + GiveUp + ' (A silent run closes it only with /CLOSEDEJAVU.)';
      Exit;
    end;
  end else begin
    Choice := TaskDialogMsgBox('DejaVu is running',
      'Setup has to close DejaVu first.' + #13#10#13#10 +
      'DejaVu 2.0 saves its replay buffer as an _emergency clip when it closes. ' +
      'DejaVu 1.x clears its buffer when it closes, so save a clip first if you want to keep it.',
      mbConfirmation, MB_OKCANCEL, ['Close DejaVu', 'Cancel'], 0);
    if Choice <> IDOK then begin
      Result := 'DejaVu is still running, so nothing was changed. ' + GiveUp;
      Exit;
    end;
  end;
  H := OpenEventW(EVENT_MODIFY_STATE, False, '{#QuitEvent}');
  if H = 0 then begin
    Log('quit event not available (error ' + IntToStr(DLLGetLastError()) + ')');
    Result := GiveUp;
    Exit;
  end;
  SetEvent(H);
  CloseHandle(H);
  Log('quit event set; waiting for DejaVu to close');
  Waited := 0;
  while Waited < CloseWaitMs do begin
    if InstanceState() = 0 then begin
      Log('DejaVu closed after ' + IntToStr(Waited) + ' ms');
      Exit;
    end;
    Sleep(250);
    Waited := Waited + 250;
  end;
  if InstanceState() = 0 then
    Exit;
  Log('DejaVu still running after ' + IntToStr(CloseWaitMs) + ' ms');
  Result := GiveUp;
end;

{ A string from the exe's version resource, '' when there is none. }
function VersionString(const FileName, Key: String): String;
var
  Dummy, Size, Block, Ptr, Len, Lang: Cardinal;
  Code: String;
begin
  Result := '';
  Size := GetFileVersionInfoSizeW(FileName, Dummy);
  if Size = 0 then
    Exit;
  Block := LocalAlloc(LMEM_ZEROINIT, Size);
  if Block = 0 then
    Exit;
  try
    if not GetFileVersionInfoW(FileName, 0, Size, Block) then
      Exit;
    if not VerQueryValueW(Block, '\VarFileInfo\Translation', Ptr, Len) or (Len < 4) then
      Exit;
    RtlMoveMemory(Lang, Ptr, 4);
    Code := Format('%.4x%.4x', [Lang and $FFFF, Lang shr 16]);
    if not VerQueryValueW(Block, '\StringFileInfo\' + Code + '\' + Key, Ptr, Len) or (Len = 0) then
      Exit;
    Result := StringOfChar(' ', Len);
    lstrcpynW(Result, Ptr, Len);
    Result := Trim(Result);
  finally
    LocalFree(Block);
  end;
end;

{ ProductName DejaVu and a ProductVersion major below 2. ProductVersion, not the fixed
  file version: a 2.0 prerelease has FileVersion 1.99.N.0 but ProductVersion 2.0.0-... }
function IsOldDejaVu(const FileName: String): Boolean;
var
  Version: String;
  Dot, Major: Integer;
begin
  Result := False;
  if not FileExists(FileName) then
    Exit;
  if VersionString(FileName, 'ProductName') <> 'DejaVu' then
    Exit;
  Version := VersionString(FileName, 'ProductVersion');
  Dot := Pos('.', Version);
  if Dot < 2 then
    Exit;
  Major := StrToIntDef(Copy(Version, 1, Dot - 1), 99);
  Result := Major < 2;
end;

{ The exe path inside Run data: "C:\x\DejaVu.exe" or a bare path. }
function RunDataPath(const Data: String): String;
var
  S: String;
  Q: Integer;
begin
  S := Trim(Data);
  if (Length(S) > 0) and (S[1] = '"') then begin
    Delete(S, 1, 1);
    Q := Pos('"', S);
    if Q > 0 then
      S := Copy(S, 1, Q - 1);
  end;
  Result := S;
end;

function IsInApp(const Path: String): Boolean;
begin
  Result := Pos(Lowercase(AddBackslash(ExpandConstant('{app}'))), Lowercase(Path)) = 1;
end;

{ DejaVu.exe, DejaVu-self-contained.exe, DejaVu (N).exe: the names 1.x shipped or a browser
  gave a second download. }
function IsOldCopyName(const Name: String): Boolean;
var
  L, Inner: String;
  I: Integer;
begin
  L := Lowercase(Name);
  Result := (L = 'dejavu.exe') or (L = 'dejavu-self-contained.exe');
  if Result then
    Exit;
  if (Length(L) > Length('dejavu ().exe')) and (Copy(L, 1, 8) = 'dejavu (') and
     (Copy(L, Length(L) - 4, 5) = ').exe') then begin
    Inner := Copy(L, 9, Length(L) - 13);
    Result := Length(Inner) > 0;
    for I := 1 to Length(Inner) do
      if (Inner[I] < '0') or (Inner[I] > '9') then
        Result := False;
  end;
end;

procedure AddOldCopy(const Path: String);
var
  I: Integer;
begin
  for I := 0 to GetArrayLength(OldCopies) - 1 do
    if CompareText(OldCopies[I], Path) = 0 then
      Exit;
  SetArrayLength(OldCopies, GetArrayLength(OldCopies) + 1);
  OldCopies[GetArrayLength(OldCopies) - 1] := Path;
end;

{ The old portable copy the Run value named, plus its siblings, each passing the check. }
procedure FindOldCopies();
var
  Exe, Dir: String;
  F: TFindRec;
begin
  SetArrayLength(OldCopies, 0);
  if not RunExisted then
    Exit;
  Exe := RunDataPath(OldRunData);
  if (Exe = '') or IsInApp(Exe) then
    Exit;
  if Pos('dejavu', Lowercase(ExtractFileName(Exe))) <> 1 then
    Exit;
  if Lowercase(ExtractFileExt(Exe)) <> '.exe' then
    Exit;
  if not IsOldDejaVu(Exe) then
    Exit;
  AddOldCopy(Exe);
  Dir := ExtractFileDir(Exe);
  if FindFirst(AddBackslash(Dir) + 'DejaVu*.exe', F) then begin
    try
      repeat
        if IsOldCopyName(F.Name) and IsOldDejaVu(AddBackslash(Dir) + F.Name) then
          AddOldCopy(AddBackslash(Dir) + F.Name);
      until not FindNext(F);
    finally
      FindClose(F);
    end;
  end;
  Log('old 1.x copies found: ' + IntToStr(GetArrayLength(OldCopies)));
end;

procedure DeleteOldCopies();
var
  I: Integer;
begin
  for I := 0 to GetArrayLength(OldCopies) - 1 do begin
    if DeleteFile(OldCopies[I]) then
      Log('deleted the old copy ' + OldCopies[I])
    else begin
      Log('could not delete the old copy ' + OldCopies[I]);
      if not WizardSilent() then
        MsgBox('Could not delete ' + OldCopies[I] + '. Delete it by hand.', mbError, MB_OK);
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := CloseDejaVu(WizardSilent(), TrayMessage);
  if Result <> '' then
    Log('setup stops: ' + Result);
end;

const
  { The app's palette (crates\dejavu\ui\theme.slint), as TColor ($BBGGRR). }
  ColText = $e2ecf2;
  ColDim = $7a838b;
  ColBg = $0e1012;

{ The uninstall entry of an earlier 2.0 install: this setup is an update. }
function IsUpdate(): Boolean;
var
  Id: String;
begin
  Id := '{#AppIdValue}';
  StringChangeEx(Id, '{{', '{', True);
  Result := RegKeyExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\' + Id + '_is1');
end;

function NewText(Parent: TWinControl; const Caption: String; Size: Integer; Color: TColor;
  Bold: Boolean): TNewStaticText;
begin
  Result := TNewStaticText.Create(WizardForm);
  Result.Parent := Parent;
  Result.AutoSize := False;
  Result.WordWrap := True;
  Result.Alignment := taCenter;
  Result.Font.Name := 'Segoe UI';
  Result.Font.Size := Size;
  Result.Font.Color := Color;
  if Bold then
    Result.Font.Style := [fsBold];
  Result.Caption := Caption;
  { A measure that wraps into balanced lines, centred. }
  Result.Width := ScaleX(400);
  if Result.Width > Parent.ClientWidth - ScaleX(64) then
    Result.Width := Parent.ClientWidth - ScaleX(64);
  Result.Left := (Parent.ClientWidth - Result.Width) div 2;
end;

{ The smallest generated logo that covers Size pixels, extracted to the temp folder. }
function LogoFile(Size: Integer): String;
var
  Sizes: array of Integer;
  I: Integer;
begin
  Sizes := [88, 110, 132, 154, 176, 220];
  Result := 'logo-220.png';
  for I := 0 to GetArrayLength(Sizes) - 1 do
    if Sizes[I] >= Size then begin
      Result := 'logo-' + IntToStr(Sizes[I]) + '.png';
      Break;
    end;
  ExtractTemporaryFile(Result);
  Result := ExpandConstant('{tmp}\') + Result;
end;

{ The app tile, Size pixels, centred on Page at Top. }
procedure AddLogo(Page: TWinControl; Top, Size: Integer);
var
  Logo: TBitmapImage;
  Png: TPngImage;
begin
  Logo := TBitmapImage.Create(WizardForm);
  Logo.Parent := Page;
  Logo.BackColor := ColBg;
  Logo.Stretch := True;
  Logo.SetBounds((Page.ClientWidth - Size) div 2, Top, Size, Size);
  try
    Png := TPngImage.Create;
    Png.LoadFromFile(LogoFile(Size));
    Logo.PngImage := Png;
  except
    Log('logo not shown: ' + GetExceptionMessage);
  end;
end;

{ Centres a label on its page with NewText's measure. }
procedure Centre(L: TNewStaticText);
begin
  L.AutoSize := False;
  L.WordWrap := True;
  L.Alignment := taCenter;
  L.Width := ScaleX(400);
  if L.Width > L.Parent.ClientWidth - ScaleX(64) then
    L.Width := L.Parent.ClientWidth - ScaleX(64);
  L.Left := (L.Parent.ClientWidth - L.Width) div 2;
end;

procedure InitializeWizard();
var
  Page: TNewNotebookPage;
  Title, Body, Foot: TNewStaticText;
  Size, Y: Integer;
begin
  Page := WizardForm.WelcomePage;
  WizardForm.WizardBitmapImage.Visible := False;
  WizardForm.WelcomeLabel1.Visible := False;
  WizardForm.WelcomeLabel2.Visible := False;

  Size := ScaleY(88);
  Y := (Page.ClientHeight - (Size + ScaleY(176))) div 2;
  AddLogo(Page, Y, Size);
  Y := Y + Size + ScaleY(16);

  Title := NewText(Page, 'DejaVu', 22, ColText, True);
  Title.Top := Y;
  Title.Height := ScaleY(40);
  Y := Y + ScaleY(46);

  if IsUpdate() then
    Body := NewText(Page, 'Updates DejaVu to {#AppVersion}. Your settings, hotkeys and clips stay as they are.',
      10, ColDim, False)
  else
    Body := NewText(Page, 'Keeps the last few minutes of your screen, always. Press your save hotkey ' +
      'and that moment becomes a clip.', 10, ColDim, False);
  Body.Top := Y;
  Body.Height := ScaleY(44);
  Y := Y + ScaleY(58);

  ShortcutBox := TNewCheckBox.Create(WizardForm);
  ShortcutBox.Parent := Page;
  ShortcutBox.Caption := 'Add a desktop shortcut';
  ShortcutBox.Font.Name := 'Segoe UI';
  ShortcutBox.Width := ScaleX(180);
  ShortcutBox.Height := ScaleY(20);
  ShortcutBox.Left := (Page.ClientWidth - ShortcutBox.Width) div 2;
  ShortcutBox.Top := Y;

  Foot := NewText(Page, 'Version {#AppVersion}  ' + #183 + '  Installs for you only, no admin rights needed',
    8, ColDim, False);
  Foot.Width := Page.ClientWidth - ScaleX(64);
  Foot.Left := ScaleX(32);
  Foot.Top := Page.ClientHeight - ScaleY(28);
  Foot.Height := ScaleY(18);

  { The finished page in the welcome page's layout (placed in CurPageChanged, once its
    text is final). }
  WizardForm.WizardBitmapImage2.Visible := False;
  AddLogo(WizardForm.FinishedPage, ScaleY(72), ScaleY(64));
  WizardForm.FinishedHeadingLabel.Font.Name := 'Segoe UI';
  WizardForm.FinishedHeadingLabel.Font.Size := 16;
  WizardForm.FinishedHeadingLabel.Font.Style := [fsBold];
  WizardForm.FinishedHeadingLabel.Font.Color := ColText;
  WizardForm.FinishedLabel.Font.Name := 'Segoe UI';
  WizardForm.FinishedLabel.Font.Size := 10;
  WizardForm.FinishedLabel.Font.Color := ColDim;
end;

{ The welcome page holds the shortcut box: the tasks page never shows. }
function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := PageID = wpSelectTasks;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  NewData: String;
  Code: Integer;
begin
  if CurStep = ssInstall then begin
    RunExisted := RegValueExists(HKCU, '{#RunKey}', '{#RunName}');
    OldRunData := '';
    if RunExisted then
      RegQueryStringValue(HKCU, '{#RunKey}', '{#RunName}', OldRunData);
  end else if CurStep = ssPostInstall then begin
    NewData := '"' + ExpandConstant('{app}\DejaVu.exe') + '"';
    if RunExisted then begin
      Log('autostart: old Run data: ' + OldRunData);
      if RegWriteStringValue(HKCU, '{#RunKey}', '{#RunName}', NewData) then
        Log('autostart: new Run data: ' + NewData)
      else
        Log('autostart: could not write the Run value');
    end else
      Log('autostart: no Run value, left off');
    if Exec(ExpandConstant('{sys}\schtasks.exe'), '/Query /TN "{#TaskName}"', '', SW_HIDE,
            ewWaitUntilTerminated, Code) then
      TaskExists := Code = 0
    else
      TaskExists := False;
    if TaskExists then
      Log('autostart: scheduled task {#TaskName} exists; ' + TaskNote);
    FindOldCopies();
    if WizardSilent() then begin
      if GetArrayLength(OldCopies) > 0 then begin
        if HasSwitch('/REMOVEOLD') then
          DeleteOldCopies()
        else
          Log('old copy kept (a silent run deletes it only with /REMOVEOLD)');
      end;
    end;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
var
  Note: String;
begin
  { No Ready page (DisableReadyPage): the welcome page is the last before installing. Inno
    leaves Next's caption to the script then, so every page sets it (its help's example). }
  if (CurPageID = wpWelcome) and not ShortcutBoxSet then begin
    { An update keeps the earlier choice (UsePreviousTasks). }
    ShortcutBox.Checked := WizardIsTaskSelected('desktopicon');
    ShortcutBoxSet := True;
  end;
  if CurPageID = wpWelcome then
    WizardForm.ActiveControl := WizardForm.NextButton;
  if (CurPageID = wpWelcome) and IsUpdate() then
    WizardForm.NextButton.Caption := '&Update'
  else if (CurPageID = wpWelcome) or (CurPageID = wpSelectTasks) or (CurPageID = wpReady) then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall)
  else if CurPageID = wpFinished then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonFinish)
  else
    WizardForm.NextButton.Caption := SetupMessage(msgButtonNext);
  if CurPageID <> wpFinished then
    Exit;
  Note := '';
  if TaskExists then
    Note := Note + #13#10#13#10 + TaskNote;
  if Note <> '' then
    WizardForm.FinishedLabel.Caption := WizardForm.FinishedLabel.Caption + Note;
  { Under the logo (AddLogo in InitializeWizard: 72 + 64 px), centred like the welcome page. }
  with WizardForm.FinishedHeadingLabel do begin
    Centre(WizardForm.FinishedHeadingLabel);
    Top := ScaleY(72 + 64 + 16);
    Height := ScaleY(32);
  end;
  with WizardForm.FinishedLabel do begin
    Centre(WizardForm.FinishedLabel);
    Top := WizardForm.FinishedHeadingLabel.Top + ScaleY(38);
    AdjustHeight;
  end;
  with WizardForm.RunList do begin
    Width := ScaleX(140);
    Left := (WizardForm.FinishedPage.ClientWidth - Width) div 2;
    { The label ends in a blank line (ClickFinish is empty): it is the gap. }
    Top := WizardForm.FinishedLabel.Top + WizardForm.FinishedLabel.Height;
  end;
  WizardForm.ActiveControl := WizardForm.NextButton;
  { A silent run walks the pages too; it decides by /REMOVEOLD in CurStepChanged instead. }
  if (GetArrayLength(OldCopies) > 0) and (OldCopyBox = nil) and not WizardSilent() then begin
    OldCopyBox := TNewCheckBox.Create(WizardForm);
    OldCopyBox.Parent := WizardForm.FinishedPage;
    OldCopyBox.Left := WizardForm.FinishedLabel.Left;
    OldCopyBox.Width := WizardForm.FinishedLabel.Width;
    OldCopyBox.Top := WizardForm.RunList.Top + WizardForm.RunList.Height + ScaleY(12);
    OldCopyBox.Height := ScaleY(17);
    if GetArrayLength(OldCopies) = 1 then
      OldCopyBox.Caption := 'Delete the old copy at ' + OldCopies[0]
    else
      OldCopyBox.Caption := 'Delete the old copy at ' + OldCopies[0] + ' (and ' +
        IntToStr(GetArrayLength(OldCopies) - 1) + ' more beside it)';
    OldCopyBox.Checked := True;
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpWelcome then begin
    if ShortcutBox.Checked then
      WizardSelectTasks('desktopicon')
    else
      WizardSelectTasks('!desktopicon');
  end;
  if (CurPageID = wpFinished) and (OldCopyBox <> nil) and not WizardSilent() then begin
    if OldCopyBox.Checked then
      DeleteOldCopies()
    else
      Log('old copy kept (unticked)');
  end;
end;

function InitializeUninstall(): Boolean;
var
  Why: String;
begin
  Why := CloseDejaVu(UninstallSilent(), UninstallTrayMessage);
  Result := Why = '';
  if not Result then begin
    Log('uninstall stops: ' + Why);
    if not UninstallSilent() then
      MsgBox(Why, mbError, MB_OK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data, Mine: String;
begin
  if CurUninstallStep = usUninstall then begin
    Mine := '"' + ExpandConstant('{app}\DejaVu.exe') + '"';
    if RegQueryStringValue(HKCU, '{#RunKey}', '{#RunName}', Data) then begin
      if CompareText(Data, Mine) = 0 then begin
        RegDeleteValue(HKCU, '{#RunKey}', '{#RunName}');
        Log('autostart: removed the Run value ' + Data);
      end else
        Log('autostart: Run value points elsewhere, kept: ' + Data);
    end;
  end else if (CurUninstallStep = usDone) and not UninstallSilent() then
    MsgBox('DejaVu was removed. Your clips (Videos\DejaVu, unless you chose another folder in ' +
      'Settings) and your settings (DejaVu in your AppData\Roaming folder) were left in place. ' +
      'Delete them by hand if you no longer want them.', mbInformation, MB_OK);
end;
