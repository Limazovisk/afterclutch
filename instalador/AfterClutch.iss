; Instalador do AfterClutch. Monte com `monta.ps1`, que abre o FFmpeg e chama o Inno Setup 6.7.
#define Versao GetVersionNumbersString("..\target\rel\release\AfterClutch.exe")
#define Versao Copy(Versao, 1, RPos(".", Versao) - 1)

[Setup]
; Nunca mude o AppId: é por ele que uma versão nova reconhece a antiga.
AppId={{7B0E6C52-3F0B-4C8E-9B1D-2A5D1C7E4F90}
AppName=AfterClutch
AppVersion={#Versao}
AppVerName=AfterClutch {#Versao}
AppPublisher=AfterClutch
VersionInfoVersion={#Versao}
VersionInfoDescription=Instalador do AfterClutch
DefaultDirName={localappdata}\Programs\AfterClutch
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
; Só para este usuário: não pede senha de administrador.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Gravar só o som do jogo e deixar a notificação fora do clipe exigem o Windows 10 2004.
MinVersion=10.0.19041
AppMutex=AfterClutchAberto
CloseApplications=no
OutputDir=saida
OutputBaseFilename=AfterClutch-Instalador
Compression=lzma2/ultra64
SolidCompression=yes
LZMADictionarySize=262144
LZMANumBlockThreads=1
LZMAUseSeparateProcess=yes
SetupIconFile=..\ui\icone.ico
UninstallDisplayIcon={app}\AfterClutch.exe
UninstallDisplayName=AfterClutch
WizardStyle=modern dark
WizardBackColor=#181620
WizardImageFile=imagens\lateral.png
WizardSmallImageFile=imagens\icone.png
WizardSmallImageBackColor=#181620

[Languages]
Name: "br"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Messages]
br.WizardSelectTasks=Instalar o AfterClutch
br.SelectTasksDesc=Guarda os últimos segundos do jogo e corta seus clipes.
br.SelectTasksLabel2=Tudo o que ele precisa já vem junto. Escolha abaixo e clique em Instalar.
br.SetupAppRunningError=O AfterClutch está aberto.%n%nClique com o botão direito no ícone dele, perto do relógio, e escolha "Fechar o AfterClutch". Depois clique em OK para continuar.
br.UninstallAppRunningError=O AfterClutch está aberto.%n%nClique com o botão direito no ícone dele, perto do relógio, e escolha "Fechar o AfterClutch". Depois clique em OK para continuar.
br.FinishedHeadingLabel=O AfterClutch está pronto
br.FinishedLabel=Na primeira vez, clique em "Ligar a gravação". Depois é só jogar e apertar F10 para salvar os últimos segundos. A tecla pode ser trocada em Configurações.
br.ClickFinish=Clique em Concluir para sair.

[Tasks]
Name: "atalho"; Description: "Criar um atalho na área de trabalho"; GroupDescription: "Atalhos:"

[Files]
Source: "..\target\rel\release\AfterClutch.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\ffmpeg\ffmpeg.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\ffmpeg\ffprobe.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "licencas\*"; DestDir: "{app}\licencas"; Flags: ignoreversion
Source: "deps\MicrosoftEdgeWebview2Setup.exe"; Flags: dontcopy

[Icons]
Name: "{userprograms}\AfterClutch"; Filename: "{app}\AfterClutch.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\AfterClutch"; Filename: "{app}\AfterClutch.exe"; WorkingDir: "{app}"; Tasks: atalho

[Registry]
; Abertura junto com o Windows, que o próprio programa liga em Configurações: sai com ele.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "AfterClutch"; Flags: dontcreatekey uninsdeletevalue

[Run]
Filename: "{app}\AfterClutch.exe"; Description: "Abrir o AfterClutch"; Flags: nowait postinstall skipifsilent
Filename: "{app}\AfterClutch.exe"; Flags: nowait; Check: Atualizando

[Code]
const
  WEBVIEW = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';

{ Chamado pelo próprio AfterClutch, que está fechando: espera ele sair e abre a versão nova no fim. }
function Atualizando: Boolean;
begin
  Result := ExpandConstant('{param:atualizar|0}') = '1';
end;

function InitializeSetup: Boolean;
var
  i: Integer;
begin
  Result := True;
  if Atualizando then
    for i := 1 to 600 do
    begin
      if not CheckForMutexes('AfterClutchAberto') then
        break;
      Sleep(100);
    end;
end;

function TemWebView: Boolean;
var
  v: String;
begin
  if not RegQueryStringValue(HKLM32, 'SOFTWARE\' + WEBVIEW, 'pv', v) then
    if not RegQueryStringValue(HKCU, 'Software\' + WEBVIEW, 'pv', v) then
      v := '';
  Result := (v <> '') and (v <> '0.0.0.0');
  Log('WebView2: ' + v);
end;

{ É a última página antes de instalar. }
procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectTasks then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

{ O Windows 11 e o 10 atualizado já trazem o WebView2. Sem ele a janela não abre. }
procedure CurStepChanged(CurStep: TSetupStep);
var
  codigo: Integer;
begin
  if CurStep <> ssPostInstall then
    exit;
  { /testawebview=1 passa por aqui mesmo com ele instalado, para conferir o caminho. }
  if TemWebView and (ExpandConstant('{param:testawebview|0}') <> '1') then
    exit;
  WizardForm.StatusLabel.Caption := 'Instalando o WebView2 da Microsoft, que desenha a janela...';
  ExtractTemporaryFile('MicrosoftEdgeWebview2Setup.exe');
  if not Exec(ExpandConstant('{tmp}\MicrosoftEdgeWebview2Setup.exe'), '/silent /install', '', SW_HIDE, ewWaitUntilTerminated, codigo) then
    codigo := -1;
  Log('Instalador do WebView2 saiu com ' + IntToStr(codigo));
  if not TemWebView then
    SuppressibleMsgBox('O AfterClutch foi instalado, mas o WebView2 da Microsoft não. Sem ele, a janela não abre.' + #13#10#13#10 +
      'Confira a internet e abra este instalador de novo.', mbError, MB_OK, IDOK);
end;

{ Os clipes ficam em Vídeos e nunca são apagados. }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if (CurUninstallStep = usPostUninstall) and DirExists(ExpandConstant('{localappdata}\AfterClutch')) then
    if SuppressibleMsgBox('Apagar também os ajustes do AfterClutch, como a tecla e a qualidade?' + #13#10#13#10 +
      'Seus clipes continuam na pasta Vídeos de qualquer jeito.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
      DelTree(ExpandConstant('{localappdata}\AfterClutch'), True, True, True);
end;
