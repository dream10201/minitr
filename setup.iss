; MiniTranslation 安装包脚本（Inno Setup 6）
; 编译：iscc /DMyAppVersion=x.y.z setup.iss

#ifndef MyAppVersion
#define MyAppVersion "0.0.0"
#endif

[Setup]
AppId={{8A785476-1AF1-47C8-95BB-7153DBAB8CB3}}
AppName=MiniTranslation
AppVersion={#MyAppVersion}
AppPublisher=dream10201
AppPublisherURL=https://github.com/dream10201/minitr
DefaultDirName={autopf}\MiniTranslation
DisableProgramGroupPage=yes
; 默认提权安装到 Program Files；命令行 /CURRENTUSER 可切换为当前用户安装
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline
OutputDir=.
OutputBaseFilename=MiniTranslation-Setup
SetupIconFile=assets\app.ico
UninstallDisplayIcon={app}\MiniTranslation.exe
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes

[Tasks]
Name: "startup"; Description: "开机自动启动"; Flags: unchecked

[Files]
Source: "publish\MiniTranslation.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\MiniTranslation"; Filename: "{app}\MiniTranslation.exe"

[Run]
Filename: "{app}\MiniTranslation.exe"; Description: "启动 MiniTranslation"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\MiniTranslation\update"
Type: files; Name: "{app}\MiniTranslation.exe.old"

[UninstallRun]
Filename: "{app}\MiniTranslation.exe"; Parameters: "--disable-autostart"; Flags: runhidden; RunOnceId: "DelAutostartTask"

[Code]
procedure CurStepChanged(CurStep: TSetupStep);
var
  ExitCode: Integer;
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('startup') then
    if not ExecAsOriginalUser(ExpandConstant('{app}\MiniTranslation.exe'),
      '--enable-autostart', '', SW_HIDE, ewWaitUntilTerminated, ExitCode) or (ExitCode <> 0) then
      SuppressibleMsgBox('设置开机自启动失败，请检查 MiniTranslation 设置和 Windows 启动应用。', mbError, MB_OK, IDOK);
end;
