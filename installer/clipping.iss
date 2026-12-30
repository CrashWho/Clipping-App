; Installer di Clipping (Inno Setup 6). La CI passa:
;   /DAppVersion=0.5.N  /DSourceDir=<cartella dist>
; Installazione per l'utente, senza amministratore: l'aggiornamento
; automatico scrive nella cartella dell'exe.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist"
#endif

#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"

[Setup]
AppId={{8C3E2A51-7F4B-4D2C-9B1E-5A6D0C2F4E31}
AppName=Clipping
AppVersion={#AppVersion}
AppVerName=Clipping {#AppVersion}
AppPublisher=Clipping
VersionInfoVersion={#AppVersion}
DefaultDirName={localappdata}\Programs\Clipping
DisableProgramGroupPage=yes
; Cartella fissa per utente: niente installazioni in cartelle condivise.
DisableDirPage=yes
PrivilegesRequired=lowest
OutputDir=..\out
OutputBaseFilename=Clipping-Setup
SetupIconFile=..\app\assets\app.ico
UninstallDisplayIcon={app}\clipping.exe
UninstallDisplayName=Clipping
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Clipping aperto nella tray: setup e disinstallazione chiedono di chiuderlo.
AppMutex=Global\ClippingSingleInstance
ShowLanguageDialog=no

[Languages]
Name: "it"; MessagesFile: "compiler:Languages\Italian.isl"

[Tasks]
Name: "desktopicon"; Description: "Collegamento sul desktop"; Flags: unchecked
Name: "autostart"; Description: "Avvia Clipping con Windows"; Flags: unchecked

[InstallDelete]
; Non servono più dalla 1.0.16: installando sopra una versione vecchia si tolgono.
Type: files; Name: "{app}\ffmpeg.exe"
Type: files; Name: "{app}\avfilter-*.dll"
Type: files; Name: "{app}\avdevice-*.dll"
Type: files; Name: "{app}\probe.exe"
Type: files; Name: "{app}\record10s.exe"
Type: files; Name: "{app}\compositor_proto.exe"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Clipping"; Filename: "{app}\clipping.exe"
Name: "{autodesktop}\Clipping"; Filename: "{app}\clipping.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "{#RunKey}"; ValueType: string; ValueName: "Clipping"; ValueData: """{app}\clipping.exe"""; Tasks: autostart

[Run]
Filename: "{app}\clipping.exe"; Description: "Avvia Clipping"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Anche i file portati dagli aggiornamenti (exe, DLL e *.old dei file
; sostituiti) e le cache (miniature, log, aggiornamenti scaricati). Solo i
; nomi dei file nostri, mai la cartella intera. Le clip non si toccano.
Type: files; Name: "{app}\clipping.exe"
; File delle versioni fino alla 1.0.15.
Type: files; Name: "{app}\ffmpeg.exe"
Type: files; Name: "{app}\probe.exe"
Type: files; Name: "{app}\record10s.exe"
Type: files; Name: "{app}\compositor_proto.exe"
Type: files; Name: "{app}\av*-*.dll"
Type: files; Name: "{app}\sw*-*.dll"
Type: files; Name: "{app}\*.exe.old"
Type: files; Name: "{app}\*.dll.old"
Type: dirifempty; Name: "{app}"
Type: filesandordirs; Name: "{localappdata}\Clipping"

[Code]
var
  DeleteSettings: Boolean;

{ Chi usava lo zip con l'avvio con Windows: l'avvio passa alla copia installata. }
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and not WizardIsTaskSelected('autostart')
    and RegValueExists(HKCU, '{#RunKey}', 'Clipping') then
    RegWriteStringValue(HKCU, '{#RunKey}', 'Clipping',
      '"' + ExpandConstant('{app}\clipping.exe') + '"');
end;

function InitializeUninstall(): Boolean;
var
  Form: TSetupForm;
  Msg: TNewStaticText;
  Check: TNewCheckBox;
  Ok, Cancel: TNewButton;
begin
  Result := True;
  DeleteSettings := False;
  if UninstallSilent then
    Exit;
  Form := CreateCustomForm(ScaleX(400), ScaleY(140), False, False);
  try
    Form.Caption := 'Disinstalla Clipping';
    Msg := TNewStaticText.Create(Form);
    Msg.Parent := Form;
    Msg.Left := ScaleX(16);
    Msg.Top := ScaleY(16);
    Msg.Width := Form.ClientWidth - ScaleX(32);
    Msg.AutoSize := False;
    Msg.WordWrap := True;
    Msg.Height := ScaleY(32);
    Msg.Caption := 'Clipping verrà rimosso. Le clip e i progetti restano dove sono.';
    Check := TNewCheckBox.Create(Form);
    Check.Parent := Form;
    Check.Left := ScaleX(16);
    Check.Top := ScaleY(56);
    Check.Width := Form.ClientWidth - ScaleX(32);
    Check.Caption := 'Cancella anche le impostazioni';
    Ok := TNewButton.Create(Form);
    Ok.Parent := Form;
    Ok.Caption := 'Disinstalla';
    Ok.Width := ScaleX(100);
    Ok.Height := ScaleY(26);
    Ok.Left := Form.ClientWidth - ScaleX(16 + 100 + 8 + 90);
    Ok.Top := Form.ClientHeight - ScaleY(26 + 14);
    Ok.ModalResult := mrOk;
    Ok.Default := True;
    Cancel := TNewButton.Create(Form);
    Cancel.Parent := Form;
    Cancel.Caption := 'Annulla';
    Cancel.Width := ScaleX(90);
    Cancel.Height := ScaleY(26);
    Cancel.Left := Form.ClientWidth - ScaleX(16 + 90);
    Cancel.Top := Ok.Top;
    Cancel.ModalResult := mrCancel;
    Cancel.Cancel := True;
    Result := Form.ShowModal() = mrOk;
    DeleteSettings := Check.Checked;
  finally
    Form.Free();
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  if CurUninstallStep = usUninstall then
    RegDeleteValue(HKCU, '{#RunKey}', 'Clipping');
  if (CurUninstallStep = usPostUninstall) and DeleteSettings then
  begin
    { Impostazioni, indice della libreria e token di Fireshare. }
    DelTree(ExpandConstant('{userappdata}\Clipping'), True, True, True);
    Exec(ExpandConstant('{sys}\cmdkey.exe'), '/delete:Clipping/Fireshare', '',
      SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;
