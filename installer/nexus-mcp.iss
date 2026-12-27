; NexusMCP Windows 安装程序脚本（Inno Setup 6）
; 特性：
; - 自动读取上次安装目录（UsePreviousAppDir=yes），覆盖升级无缝保留 config.toml / cloudflared.exe
; - 首次安装默认目录为 D:\NexusMCP；若本机不存在 D 盘则自动回退到 %LOCALAPPDATA%\NexusMCP
; - 免管理员权限（PrivilegesRequired=lowest），确保程序所在目录始终可写
; - 升级安装前自动关闭后台托盘中的 nexus-mcp.exe（并由 Job Object 连带停止 cloudflared.exe）

#ifndef MyAppVersion
  #define MyAppVersion "0.5.2"
#endif
#ifndef MyStageDir
  #define MyStageDir "..\dist\nexus-mcp-win64"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\dist"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "nexus-mcp-v0.5.2-windows-x86_64-setup"
#endif

[Setup]
AppId={{A7C5E8D2-4F31-4B89-9D1A-6E2F8C9B5A01}
AppName=NexusMCP
AppVersion={#MyAppVersion}
AppVerName=NexusMCP v{#MyAppVersion}
AppPublisher=NexusMCP Contributors
AppPublisherURL=https://github.com/myucxy/NexusMCP
AppSupportURL=https://github.com/myucxy/NexusMCP/issues
AppUpdatesURL=https://github.com/myucxy/NexusMCP/releases
DefaultDirName={code:GetDefaultInstallDir}
UsePreviousAppDir=yes
UsePreviousGroup=yes
UsePreviousTasks=yes
DisableDirPage=no
DirExistsWarning=no
AllowNoIcons=yes
DefaultGroupName=NexusMCP
PrivilegesRequired=lowest
SetupIconFile=..\crates\server\assets\app.ico
UninstallDisplayIcon={app}\nexus-mcp.exe
UninstallDisplayName=NexusMCP v{#MyAppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
RestartApplications=no
OutputDir={#MyOutputDir}
OutputBaseFilename={#MyOutputBaseFilename}

[Languages]
Name: "default"; MessagesFile: "compiler:Default.isl"

[Messages]
SetupAppTitle=NexusMCP 安装向导
SetupWindowTitle=NexusMCP v{#MyAppVersion} 安装向导
WelcomeLabel1=欢迎安装 NexusMCP
WelcomeLabel2=即将把 NexusMCP v{#MyAppVersion} 安装到您的计算机。%n%n如您此前安装过旧版本，向导会自动读取上次安装目录并完整保留您的 config.toml、密钥与 cloudflared 配置。%n%n建议先关闭正在运行的 NexusMCP 后继续。
ButtonNext=下一步(&N) >
ButtonBack=< 上一步(&B)
ButtonCancel=取消
ButtonInstall=立即安装(&I)
ButtonFinish=完成(&F)
ButtonBrowse=浏览(&R)...
WizardSelectDir=选择安装位置
SelectDirDesc=您想将 NexusMCP 安装到哪里？
SelectDirLabel3=安装程序将把 NexusMCP 安装到以下文件夹（首次安装默认位于 D:\NexusMCP，升级安装会自动沿用上次安装目录）。
SelectDirBrowseLabel=若要继续，请点击“下一步”。如需更改安装路径，请点击“浏览”。
WizardSelectTasks=选择附加任务
SelectTasksDesc=您希望执行哪些附加任务？
SelectTasksLabel2=选择安装 NexusMCP 时要执行的附加任务，然后点击“下一步”。
WizardReady=准备安装
ReadyLabel1=安装程序已准备好将 NexusMCP 安装到您的计算机。
ReadyLabel2a=点击“立即安装”继续安装，或点击“上一步”查看或更改设置。
WizardInstalling=正在安装
InstallingLabel=正在将 NexusMCP 安装到您的计算机，请稍候...
WizardFinished=安装完成
FinishedHeadingLabel=NexusMCP 安装完成
FinishedLabelNoIcons=NexusMCP 已成功安装到您的计算机。
FinishedLabel=NexusMCP 已成功安装到您的计算机。您可以通过桌面或开始菜单快捷方式启动程序。
ClickFinish=点击“完成”退出安装向导。
ExitSetupTitle=退出安装
ExitSetupMessage=安装尚未完成。如果现在退出，程序将不会被安装。%n%n您确定要退出安装吗？

[CustomMessages]
CreateDesktopIcon=创建桌面快捷方式
LaunchAppAfterInstall=安装完成后立即启动 NexusMCP
UninstallApp=卸载 NexusMCP

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "快捷方式："; Flags: checkedonce

[Files]
; 仅更新程序与示例文档，绝不覆盖用户已有的 config.toml / oauth_tokens.json / cloudflared.exe
Source: "{#MyStageDir}\nexus-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStageDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStageDir}\config.example.toml"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStageDir}\plugins\README.md"; DestDir: "{app}\plugins"; Flags: ignoreversion

[Icons]
Name: "{group}\NexusMCP"; Filename: "{app}\nexus-mcp.exe"; WorkingDir: "{app}"
Name: "{group}\{cm:UninstallApp}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\NexusMCP"; Filename: "{app}\nexus-mcp.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\nexus-mcp.exe"; Description: "{cm:LaunchAppAfterInstall}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent

[Code]
function GetDefaultInstallDir(Param: String): String;
begin
  { 首次安装默认位于 D:\NexusMCP；若机器没有 D 盘则回退到当前用户可写目录 }
  if DirExists('D:\') then
    Result := 'D:\NexusMCP'
  else
    Result := ExpandConstant('{localappdata}\NexusMCP');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  { 覆盖升级时若旧版正驻留在系统托盘，先平稳结束旧进程以便替换 exe（Job Object 会自动结束托管的 cloudflared） }
  Exec('taskkill.exe', '/F /IM nexus-mcp.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(400);
  Result := '';
end;
