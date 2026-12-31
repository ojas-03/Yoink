; Yoink's installer. `cargo xtask release` builds it with Inno Setup 6.7 and says which version it is and where the
; program lies.
;
; The folder cannot be chosen: only administrators can write to the one for programs. Anywhere else a program of the
; user could take Yoink's place, and would get administrator rights with its next start, without a question.

#ifndef Version
  #error "Say which version it is: /DVersion=1.2.3 /DNumbers=1.2.3.0"
#endif
#ifndef Exe
  #error "Say where the program lies: /DExe=C:\...\yoink-app.exe"
#endif

[Setup]
; With /DTrial it stays in the folder given with /DIR, and Windows learns nothing of it.
#ifdef Trial
AppId=Yoink-Trial
CreateUninstallRegKey=no
UsePreviousAppDir=no
PrivilegesRequired=lowest
#else
AppId={{B1C1A5E2-6C0D-4C55-9A0F-6B1D0E7F42A7}
PrivilegesRequired=admin
#endif
AppName=Yoink
AppVersion={#Version}
AppVerName=Yoink {#Version}
AppPublisher=Yoink
AppPublisherURL=https://github.com/ojas-03/Yoink
AppSupportURL=https://github.com/ojas-03/Yoink/issues
AppUpdatesURL=https://github.com/ojas-03/Yoink/releases
VersionInfoVersion={#Numbers}
VersionInfoDescription=Yoink Setup

DefaultDirName={autopf}\Yoink
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
SetupMutex=YoinkSetup
; A running Yoink is asked to quit (see the code below): it gives back windows and leaves its room.
CloseApplications=no
RestartApplications=no
UninstallDisplayName=Yoink
UninstallDisplayIcon={app}\yoink-app.exe

OutputBaseFilename=Yoink-Setup
Compression=lzma2/max
SolidCompression=yes
SetupIconFile=..\crates\yoink-app\assets\yoink.ico
WizardStyle=modern dark polar hidebevels includetitlebar
WizardBackColor=#090E1B
WizardImageFile=side-202.png,side-403.png
WizardImageBackColor=#090E1B
WizardSmallImageFile=mark-58.png,mark-116.png
WizardSmallImageBackColor=none

[Messages]
WizardSelectTasks=Install Yoink {#Version}
SelectTasksDesc=One mouse and one keyboard for all your PCs.
SelectTasksLabel2=Yoink goes into your folder for programs, and into the start menu. It needs administrator rights, so that your mouse and keyboard also work in the windows of administrators on the other PC.
FinishedHeadingLabel=Yoink is installed
FinishedLabel=Install it on your other PC as well. Then create a room on one of them, and join it from the other.
FinishedLabelNoIcons=Install it on your other PC as well. Then create a room on one of them, and join it from the other.
ClickFinish=

[Tasks]
Name: desktop; Description: "Put an icon on the desktop"; Flags: unchecked

[Files]
Source: "{#Exe}"; DestDir: "{app}"; DestName: "yoink-app.exe"; Flags: ignoreversion
; The new program asks the old one to quit, so it is needed before anything is installed.
Source: "{#Exe}"; DestName: "yoink-app.exe"; Flags: dontcopy
Source: "..\LICENSE-APACHE"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\crates\yoink-app\assets\fonts\OFL-*.txt"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\crates\yoink-app\assets\icons\LICENSE"; DestDir: "{app}\licenses"; DestName: "Material-Symbols.txt"; Flags: ignoreversion

#ifndef Trial
[Icons]
Name: "{autoprograms}\Yoink"; Filename: "{app}\yoink-app.exe"; Comment: "One mouse and one keyboard for all your PCs"
Name: "{autodesktop}\Yoink"; Filename: "{app}\yoink-app.exe"; Tasks: desktop
#endif

[Run]
#ifndef Trial
; For this program and for private networks only. Without it Windows asks at the first start, and whoever clicks that
; away wonders why no PC finds the other one.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Yoink"" program=""{app}\yoink-app.exe"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Yoink"" dir=in action=allow protocol=udp profile=private program=""{app}\yoink-app.exe"""; Flags: runhidden
#endif
Filename: "{app}\yoink-app.exe"; Description: "Start Yoink"; Flags: nowait postinstall skipifsilent runascurrentuser

[UninstallRun]
; It starts with Windows for each user who wants that.
#ifndef Trial
Filename: "{app}\yoink-app.exe"; Parameters: "--remove-all"; RunOnceId: "Tasks"; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Yoink"" program=""{app}\yoink-app.exe"""; RunOnceId: "Firewall"; Flags: runhidden
#endif

[UninstallDelete]
; What an update may have left behind.
Type: files; Name: "{app}\yoink-app.*.exe"
Type: dirifempty; Name: "{app}"

[Code]
const
  StillThere = 'Yoink is still running. If it asks whether to quit in the middle of a copy, answer that first. Then try again.';

{ A copy on trial has its own data and so its own name among those that run. }
function Which: String;
begin
  Result := '';
#ifdef Trial
  Result := ' --data-dir "' + ExpandConstant('{param:Data}') + '"';
#endif
end;

function CanBeReplaced(const Path: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := True;
  if FileExists(Path) then
    try
      Stream := TFileStream.Create(Path, fmOpenReadWrite or fmShareExclusive);
      Stream.Free;
    except
      Result := False;
    end;
end;

{ Asks the running Yoink to quit, and waits until its file is free. }
function QuitsYoink(const Program_: String): Boolean;
var
  Code, Tries: Integer;
begin
  Result := Exec(Program_, '--quit' + Which, '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
  Tries := 0;
  while Result and not CanBeReplaced(ExpandConstant('{app}\yoink-app.exe')) do
  begin
    Sleep(100);
    Tries := Tries + 1;
    Result := Tries < 150;
  end;
end;

{ There is only one page before it begins. }
procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectTasks then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  ExtractTemporaryFile('yoink-app.exe');
  if not QuitsYoink(ExpandConstant('{tmp}\yoink-app.exe')) then
    Result := StillThere;
end;

function InitializeUninstall: Boolean;
begin
  Result := QuitsYoink(ExpandConstant('{app}\yoink-app.exe'));
  if not Result then
    SuppressibleMsgBox(StillThere, mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
#ifndef Trial
  if (CurUninstallStep = usPostUninstall) and not UninstallSilent then
    if MsgBox('Delete the settings and the list of paired devices as well? Without them, all PCs have to be paired again.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
    begin
      DelTree(ExpandConstant('{userappdata}\Yoink'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\Yoink'), True, True, True);
    end;
#endif
end;
