; @author kongweiguang
; NNDesk Windows x64 系统级管理员安装脚本（Inno Setup 6）。
; - 统一以 PrivilegesRequired=admin 安装至 {autopf}\nnDesk（C:\Program Files\nnDesk）并写入 HKLM；
; - 通过 AppMutex=Global\nnDesk_Running_Mutex,Local\nnDesk_PerUser_Running_Mutex 兼容感知新版管理员实例与仍在托盘运行的旧版每用户实例；
; - 支持内置虚拟显示器驱动（MttVDD）组件及本机 Steam 官方 WHQL 虚拟声卡按需一键启用；
; - 自动平滑迁移并清理历史 HKCU 每用户安装、旧目录与旧自启项，升级前后优雅启停 NNDeskHostService；
; - 正常安装及静默升级（/RELAUNCH）均严格通过 runasoriginaluser 以普通用户权限启动 nnDesk.exe，避免 UIPI 破坏拖放。

#ifndef MyAppVersion
  #error MyAppVersion must be provided by ISCC
#endif
#ifndef SourceDir
  #error SourceDir must be provided by ISCC
#endif
#ifndef OutputDir
  #error OutputDir must be provided by ISCC
#endif
#ifndef MyAppFileVersion
  #define MyAppFileVersion MyAppVersion
#endif
#ifndef MyAppIdRaw
  #define MyAppIdRaw "{8374C7FE-C4BB-44CF-B535-1F795EB4A7BE}"
#endif
#ifndef MyAppId
  #define MyAppId "{" + MyAppIdRaw
#endif
#ifndef HasBundledVdd
  #if DirExists(SourceDir + "\drivers\vdd")
    #define HasBundledVdd
  #endif
#endif

#define MyAppName "nnDesk"
#define MyAppPublisher "kongweiguang"
#define MyAppExeName "nnDesk.exe"
#define MyHostExeName "nndesk-host.exe"
#define MyHostServiceName "NNDeskHostService"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL=https://github.com/kongweiguang/nndesk
AppSupportURL=https://github.com/kongweiguang/nndesk/issues
AppUpdatesURL=https://github.com/kongweiguang/nndesk/releases
DefaultDirName={autopf}\nnDesk
DefaultGroupName=nnDesk
; Rust 1.98.1 Windows x64 最低要求 Windows 10 / Server 2016（NT 10.0），提前拒绝旧系统避免安装后无法启动。
MinVersion=10.0
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=nnDesk-v{#MyAppVersion}-windows-x86_64-setup
SetupIconFile={#SourceDir}\nndesk.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
CloseApplicationsFilter={#MyAppExeName}
RestartApplications=no
AppMutex=Global\nnDesk_Running_Mutex,Local\nnDesk_PerUser_Running_Mutex
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
VersionInfoVersion={#MyAppFileVersion}
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription=nnDesk Remote Desktop Setup
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#MyAppFileVersion}
LicenseFile={#SourceDir}\LICENSE.txt

[Messages]
WinVersionTooLowError=nnDesk 需要 64 位 Windows 10/11 或 Windows Server 2016 及以上版本，当前系统不受支持。%n%n(nnDesk requires 64-bit Windows 10/11 or Windows Server 2016 and later.)

[Languages]
; 说明：Inno Setup 6.7.1 官方发行包（含 GitHub Actions choco innosetup 6.7.1）默认未内置 ChineseSimplified.isl，
; 为避免依赖外部社区语言文件导致 CI 或本地编译失败，此处保持官方内置 compiler:Default.isl 安全编译。
Name: "english"; MessagesFile: "compiler:Default.isl"

[Components]
Name: "main"; Description: "nnDesk Application & Host Service (Required)"; Types: full compact custom; Flags: fixed
#ifdef HasBundledVdd
Name: "vdd"; Description: "Virtual Display Driver (MttVDD, Recommended)"; Types: full
#endif
Name: "steam_audio"; Description: "Enable Steam WHQL Virtual Audio Driver (Virtual Microphone)"; Types: full; Check: HasSteamAudioDriverInf

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceDir}\{#MyAppExeName}"; DestDir: "{app}"; Components: main; Flags: ignoreversion
Source: "{#SourceDir}\{#MyHostExeName}"; DestDir: "{app}"; Components: main; Flags: ignoreversion; Check: ShouldInstallHostBinary
Source: "{#SourceDir}\LICENSE.txt"; DestDir: "{app}"; Components: main; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Components: main; Flags: ignoreversion
#ifdef HasBundledVdd
Source: "{#SourceDir}\drivers\vdd\*"; DestDir: "{app}\drivers\vdd"; Components: vdd; Flags: ignoreversion recursesubdirs createallsubdirs
#endif

[Icons]
#ifndef SmokeBuild
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon
#endif

[UninstallDelete]
Type: filesandordirs; Name: "{app}\.stale"
Type: filesandordirs; Name: "{app}\drivers"
Type: files; Name: "{app}\{#MyAppExeName}.old"
Type: files; Name: "{app}\{#MyHostExeName}.old"

[Run]
#ifdef HasBundledVdd
Filename: "{app}\{#MyHostExeName}"; Parameters: "--setup-vdd"; Components: vdd; Check: ShouldRunVddSetup; StatusMsg: "Installing virtual display driver..."; Flags: runhidden waituntilterminated
#endif
Filename: "{app}\{#MyHostExeName}"; Parameters: "--setup-steam-audio"; Components: steam_audio; Check: ShouldRunSteamAudioSetup; StatusMsg: "Enabling Steam virtual audio driver..."; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyHostExeName}"; Parameters: "--install-service --config-root ""{commonappdata}\nnDesk\host"""; Check: ShouldSetupHostService; StatusMsg: "Configuring NNDesk background host service..."; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall runasoriginaluser skipifsilent
Filename: "{app}\{#MyAppExeName}"; Flags: nowait runasoriginaluser skipifnotsilent; Check: HasRelaunchSwitch

[Code]
const
  SC_MANAGER_CONNECT = $0001;
  SERVICE_QUERY_STATUS = $0004;
  SERVICE_START = $0010;
  SERVICE_STOP = $0020;
  SERVICE_CONTROL_STOP = $00000001;
  SERVICE_STOPPED = $00000001;
  SERVICE_START_PENDING = $00000002;
  SERVICE_STOP_PENDING = $00000003;
  SERVICE_RUNNING = $00000004;
  ERROR_SERVICE_ALREADY_RUNNING = 1056;
  ERROR_SERVICE_CANNOT_ACCEPT_CTRL = 1061;
  ERROR_SERVICE_NOT_ACTIVE = 1062;

type
  TServiceStatus = record
    dwServiceType: DWORD;
    dwCurrentState: DWORD;
    dwControlsAccepted: DWORD;
    dwWin32ExitCode: DWORD;
    dwServiceSpecificExitCode: DWORD;
    dwCheckPoint: DWORD;
    dwWaitHint: DWORD;
  end;

var
  WasHostServiceRunning: Boolean;
  HadMachineInstallBefore: Boolean;
  SkipHostBinaryInstall: Boolean;

function OpenSCManager(lpMachineName, lpDatabaseName: Longint; dwDesiredAccess: DWORD): THandle;
  external 'OpenSCManagerW@advapi32.dll stdcall';
function OpenService(hSCManager: THandle; lpServiceName: String; dwDesiredAccess: DWORD): THandle;
  external 'OpenServiceW@advapi32.dll stdcall';
function QueryServiceStatus(hService: THandle; var lpServiceStatus: TServiceStatus): Boolean;
  external 'QueryServiceStatus@advapi32.dll stdcall';
function ControlService(hService: THandle; dwControl: DWORD; var lpServiceStatus: TServiceStatus): Boolean;
  external 'ControlService@advapi32.dll stdcall';
function CloseServiceHandle(hSCObject: THandle): Boolean;
  external 'CloseServiceHandle@advapi32.dll stdcall';

// 检查安装或卸载命令行是否显式携带指定开关（大小写不敏感）。
function HasCommandLineSwitch(const SwitchName: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), SwitchName) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

// 判断静默升级是否要求安装完毕后自动以原普通用户身份重启 nnDesk.exe（由更新器传入 /RELAUNCH）。
function HasRelaunchSwitch(): Boolean;
begin
  Result := HasCommandLineSwitch('/RELAUNCH');
end;

// 判断命令行是否传入 /SKIPDRIVERSETUP（供自动化冒烟测试跳过修改宿主机 PnP 驱动库）。
function ShouldSkipDriverSetup(): Boolean;
begin
  Result := HasCommandLineSwitch('/SKIPDRIVERSETUP');
end;

// 判断命令行是否传入 /SKIPHOSTSERVICE（供自动化冒烟测试跳过向宿主机 SCM 注册或卸载系统服务）。
function ShouldSkipHostService(): Boolean;
begin
  Result := HasCommandLineSwitch('/SKIPHOSTSERVICE');
end;

// 判断本次安装是否应在 [Run] 阶段幂等注册/校准并启动 NNDeskHostService：
// - 全新安装或从旧版 HKCU 每用户安装迁移升级：默认自动启用后台系统服务，开箱支持息屏/锁屏/UAC；
// - 已有系统级 HKLM 覆盖升级：仅当升级前服务处于运行态时恢复启用，尊重用户在设置中主动停用服务的意愿；
// - 传入 /SKIPHOSTSERVICE 时彻底跳过。
function ShouldSetupHostService(): Boolean;
begin
  Result := (not ShouldSkipHostService()) and ((not HadMachineInstallBefore) or WasHostServiceRunning);
end;

// 检测本机是否已存在 Steam 官方 WHQL 虚拟麦克风驱动 INF 文件（必须检测到 SteamStreamingMicrophone.inf，
// 优先探测 %CommonProgramFiles(x86)% 再回退 %CommonProgramFiles%，与 win_driver_setup.rs 保持一致），
// 杜绝本机仅有单边 SteamStreamingSpeakers.inf 时展示并触发无效安装。
function HasSteamAudioDriverInf(): Boolean;
var
  CommonFilesX86: String;
  CommonFiles: String;
begin
  CommonFilesX86 := GetEnv('CommonProgramFiles(x86)');
  if (CommonFilesX86 <> '') and
     FileExists(AddBackslash(CommonFilesX86) + 'Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf') then
  begin
    Result := True;
    Exit;
  end;

  CommonFiles := GetEnv('CommonProgramFiles');
  Result := (CommonFiles <> '') and
    FileExists(AddBackslash(CommonFiles) + 'Steam\drivers\Windows10\x64\SteamStreamingMicrophone.inf');
end;

#ifdef HasBundledVdd
// 校验安装目录内确实落地了至少一个虚拟屏驱动 .inf 文件且未跳过驱动安装，避免无载荷时误触发。
function ShouldRunVddSetup(): Boolean;
var
  FindRec: TFindRec;
begin
  Result := False;
  if ShouldSkipDriverSetup() then
    Exit;

  if FindFirst(ExpandConstant('{app}\drivers\vdd\*.inf'), FindRec) then
  begin
    try
      Result := True;
    finally
      FindClose(FindRec);
    end;
  end;
end;
#endif

// 校验满足 Steam WHQL 虚拟声卡激活条件且未跳过驱动安装。
function ShouldRunSteamAudioSetup(): Boolean;
begin
  Result := (not ShouldSkipDriverSetup()) and HasSteamAudioDriverInf();
end;

// 规范化目录路径用于比较（去引号与非根尾反斜杠），防止迁移清理误删当前目标安装目录。
function NormalizeDirForCompare(const RawDir: String): String;
begin
  Result := RemoveBackslashUnlessRoot(Trim(RemoveQuotes(RawDir)));
end;

// 探测 Windows SCM 中是否已注册 NNDeskHostService 服务（供卸载阶段幂等决定是否调用 --uninstall-service）。
function HostServiceExists(): Boolean;
var
  Scm: THandle;
  Svc: THandle;
begin
  Result := False;
  Scm := OpenSCManager(0, 0, SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenService(Scm, '{#MyHostServiceName}', SERVICE_QUERY_STATUS);
    if Svc <> 0 then
    begin
      Result := True;
      CloseServiceHandle(Svc);
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

// 若 NNDeskHostService 系统服务正在运行，则优雅发送停止信号并最多等待 15s（60×250ms）确认落盘退出。
// 设计约束：显式检查 ControlService 返回值与 DLLGetLastError（区分已停止与异常），并记录最终是否达到 SERVICE_STOPPED，
// 防止高负载下过早放弃导致锁文件或升级后立即拉起撞上 STOP_PENDING。
procedure StopHostServiceIfRunning(var WasRunning: Boolean);
var
  Scm: THandle;
  Svc: THandle;
  Status: TServiceStatus;
  Attempt: Integer;
  LastErr: Longint;
  Stopped: Boolean;
begin
  WasRunning := False;
  Scm := OpenSCManager(0, 0, SC_MANAGER_CONNECT);
  if Scm = 0 then
    Exit;
  try
    Svc := OpenService(Scm, '{#MyHostServiceName}', SERVICE_QUERY_STATUS or SERVICE_STOP);
    if Svc = 0 then
      Exit;
    try
      if not QueryServiceStatus(Svc, Status) then
      begin
        Log(Format('Failed to query {#MyHostServiceName} status before stop (err=%d)', [DLLGetLastError]));
        Exit;
      end;

      if (Status.dwCurrentState = SERVICE_RUNNING) or
         (Status.dwCurrentState = SERVICE_START_PENDING) then
      begin
        WasRunning := True;
        Log('Stopping running {#MyHostServiceName} before install/uninstall...');
        if not ControlService(Svc, SERVICE_CONTROL_STOP, Status) then
        begin
          LastErr := DLLGetLastError;
          if LastErr = ERROR_SERVICE_NOT_ACTIVE then
          begin
            Log('{#MyHostServiceName} was already stopped when ControlService(STOP) was sent.');
            Exit;
          end
          else if LastErr = ERROR_SERVICE_CANNOT_ACCEPT_CTRL then
          begin
            Log('{#MyHostServiceName} cannot accept STOP control right now (pending transition); polling state...');
          end
          else
          begin
            Log(Format('ControlService(STOP) for {#MyHostServiceName} failed (err=%d); polling state...', [LastErr]));
          end;
        end;
      end
      else if Status.dwCurrentState = SERVICE_STOP_PENDING then
      begin
        Log('{#MyHostServiceName} is already STOP_PENDING; waiting for it to reach SERVICE_STOPPED...');
      end
      else
      begin
        Exit;
      end;

      Stopped := False;
      for Attempt := 0 to 59 do
      begin
        if not QueryServiceStatus(Svc, Status) then
        begin
          Log(Format('QueryServiceStatus failed while waiting for {#MyHostServiceName} to stop (err=%d)', [DLLGetLastError]));
          Break;
        end;
        if Status.dwCurrentState = SERVICE_STOPPED then
        begin
          Stopped := True;
          Break;
        end;
        Sleep(250);
      end;

      if Stopped then
        Log('Confirmed {#MyHostServiceName} reached SERVICE_STOPPED.')
      else
        Log(Format('Timed out waiting 15s for {#MyHostServiceName} to stop (last state=%d); stale fallback may apply.', [Status.dwCurrentState]));
    finally
      CloseServiceHandle(Svc);
    end;
  finally
    CloseServiceHandle(Scm);
  end;
end;

// Check 在可取消的 wpPreparing 扫描阶段也会求值，因此只读取默认 False 的跳过标志，绝不改动文件。
function ShouldInstallHostBinary(): Boolean;
begin
  Result := not SkipHostBinaryInstall;
end;

// 仅在 ssInstall 停服与旧版清理后准备覆盖，避免可取消的预扫描阶段破坏现有服务二进制；
// 若仍被意外残留进程占用，利用同卷重命名移入 {app}\.stale\*.old 兜底，
// 防止极端锁文件阻断主客户端 nnDesk.exe 覆盖升级，残留由主程序下次启动自动回收。
function PrepareHostBinaryForInstall(): Boolean;
var
  TargetPath: String;
  StaleDir: String;
  Stamp: String;
  StalePath: String;
  Attempt: Integer;
begin
  Result := True;
  TargetPath := ExpandConstant('{app}\{#MyHostExeName}');
  if not FileExists(TargetPath) then
    Exit;
  if DeleteFile(TargetPath) then
    Exit;

  StaleDir := ExpandConstant('{app}\.stale');
  ForceDirectories(StaleDir);
  // Inno Setup 的 GetDateTimeString 后两个分隔符参数类型为 Char（非 String），
  // 传空串 '' 会在运行期触发 `Runtime error: Type Mismatch.`；无分隔符必须传 NUL 字符 #0。
  Stamp := GetDateTimeString('yyyymmddhhnnss', #0, #0);
  for Attempt := 0 to 15 do
  begin
    StalePath := StaleDir + '\nndesk-host-' + Stamp + '-' + IntToStr(Attempt) + '.exe.old';
    if not FileExists(StalePath) then
      Break;
  end;

  if RenameFile(TargetPath, StalePath) then
    Exit;

  Log('nndesk-host.exe is locked and cannot be stashed; preserving running host binary while upgrading nnDesk.exe');
  Result := False;
end;

// 判断旧版每用户安装目录是否为可安全整目录删除的独占子目录（绝不允许盘符根或用户共享目录）。
// 设计原因：若用户历史曾将旧版装在 D:\Tools 等非独占目录，DelTree 会误删无关文件；
// 仅当目录非盘符根且为默认 %LOCALAPPDATA%\Programs\nnDesk 或末级目录名为 nnDesk 时才允许整目录删除。
function IsSafeDedicatedLegacyDir(const DirPath, DefaultLegacyDir: String): Boolean;
var
  DriveRoot: String;
  LeafName: String;
begin
  Result := False;
  if (DirPath = '') or (Length(DirPath) <= 3) then
    Exit;
  DriveRoot := RemoveBackslashUnlessRoot(ExtractFileDrive(DirPath) + '\');
  if CompareText(DirPath, DriveRoot) = 0 then
    Exit;

  LeafName := ExtractFileName(DirPath);
  if (CompareText(DirPath, DefaultLegacyDir) = 0) or (CompareText(LeafName, 'nnDesk') = 0) then
    Result := True;
end;

// 检查指定旧安装目录中是否仍残留 nnDesk.exe 或 nndesk-host.exe 核心二进制（绝不误判当前目标安装目录）。
function HasRemainingLegacyBinaries(const DirPath, CurrentAppDir: String): Boolean;
begin
  Result := False;
  if (DirPath = '') or (CompareText(DirPath, CurrentAppDir) = 0) or (not DirExists(DirPath)) then
    Exit;
  Result := FileExists(DirPath + '\{#MyAppExeName}') or FileExists(DirPath + '\{#MyHostExeName}');
end;

// 对非独占自定义历史目录仅删除已知 NNDesk 产物文件并尝试删除空目录，避免伤及无关用户数据。
// 返回 True 仅当核心二进制（nnDesk.exe / nndesk-host.exe）已确认清除；若因占用删除失败则返回 False 并记录日志。
function CleanupKnownLegacyFilesInDir(const DirPath: String): Boolean;
var
  StaleDir: String;
  AppExePath: String;
  HostExePath: String;
begin
  Result := True;
  AppExePath := DirPath + '\{#MyAppExeName}';
  HostExePath := DirPath + '\{#MyHostExeName}';

  if FileExists(AppExePath) and (not DeleteFile(AppExePath)) then
  begin
    Log('Failed to delete legacy binary (file may be locked): ' + AppExePath);
    Result := False;
  end;
  if FileExists(HostExePath) and (not DeleteFile(HostExePath)) then
  begin
    Log('Failed to delete legacy host binary (file may be locked): ' + HostExePath);
    Result := False;
  end;

  DeleteFile(DirPath + '\{#MyAppExeName}.old');
  DeleteFile(DirPath + '\{#MyHostExeName}.old');
  DeleteFile(DirPath + '\LICENSE.txt');
  DeleteFile(DirPath + '\README.md');
  DeleteFile(DirPath + '\unins000.exe');
  DeleteFile(DirPath + '\unins000.dat');
  StaleDir := DirPath + '\.stale';
  if DirExists(StaleDir) then
    DelTree(StaleDir, True, True, True);
  RemoveDir(DirPath);
end;

// 自动探测并平滑清理历史 HKCU 每用户安装（旧卸载项、%LOCALAPPDATA%\Programs\nnDesk 与旧登录自启项），
// 杜绝升级至系统级 Program Files 后出现双卸载项或双实例自启抢占。
// 设计约束：严格校验旧 unins000.exe 的 Exec 返回值与 ResultCode 及目录清理结果；若旧卸载器返回非零
// 或旧 nnDesk.exe/nndesk-host.exe 删不掉，绝不静默删除 HKCU 卸载项或假装成功，防止留下孤儿进程与
// 无法卸载的双份程序；仅当确认对应二进制已清理或原本不存在时，才删除 HKCU 卸载项、残余空目录及旧自启项。
procedure CleanupLegacyPerUserInstall();
var
  LegacyUninstallKey: String;
  CurrentAppDir: String;
  LegacyInstallDir: String;
  DefaultLegacyDir: String;
  UninsStr: String;
  UninsExe: String;
  UninsDir: String;
  RunVal: String;
  LegacyMenuDir: String;
  ResultCode: Integer;
  ExecOk: Boolean;
  FoundLegacy: Boolean;
  LegacyUninstOk: Boolean;
  LegacyFilesClean: Boolean;
  LegacyBinariesRemain: Boolean;
  LegacyUninsRemains: Boolean;
  LegacyCleanupFailed: Boolean;
  MatchesLegacyRun: Boolean;
begin
  LegacyUninstallKey := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppIdRaw}_is1';
  CurrentAppDir := NormalizeDirForCompare(ExpandConstant('{app}'));
  DefaultLegacyDir := NormalizeDirForCompare(ExpandConstant('{localappdata}\Programs\nnDesk'));
  LegacyInstallDir := '';
  UninsExe := '';
  FoundLegacy := False;
  LegacyCleanupFailed := False;

  if RegKeyExists(HKEY_CURRENT_USER, LegacyUninstallKey) then
  begin
    FoundLegacy := True;
    LegacyUninstOk := True;
    LegacyFilesClean := True;

    if RegQueryStringValue(HKEY_CURRENT_USER, LegacyUninstallKey, 'InstallLocation', LegacyInstallDir) then
      LegacyInstallDir := NormalizeDirForCompare(LegacyInstallDir);

    if RegQueryStringValue(HKEY_CURRENT_USER, LegacyUninstallKey, 'UninstallString', UninsStr) then
    begin
      UninsExe := Trim(RemoveQuotes(UninsStr));
      UninsDir := NormalizeDirForCompare(ExtractFileDir(UninsExe));
      if (UninsExe <> '') and FileExists(UninsExe) and (CompareText(UninsDir, CurrentAppDir) <> 0) then
      begin
        Log('Running legacy per-user uninstaller for smooth migration: ' + UninsExe);
        ResultCode := -1;
        ExecOk := Exec(UninsExe, '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
        if not ExecOk then
        begin
          LegacyUninstOk := False;
          Log('Failed to launch legacy per-user uninstaller: ' + UninsExe);
        end
        else if ResultCode <> 0 then
        begin
          LegacyUninstOk := False;
          Log(Format('Legacy per-user uninstaller exited with non-zero code %d (legacy process/files may still be locked): %s', [ResultCode, UninsExe]));
        end
        else
        begin
          Log('Legacy per-user uninstaller completed with exit code 0.');
        end;
      end;
    end;

    // 仅在旧卸载器成功（或不存在旧卸载器）时清理旧目录残留；若旧卸载器失败，避免盲目破坏锁死目录。
    if (LegacyInstallDir <> '') and
       (CompareText(LegacyInstallDir, CurrentAppDir) <> 0) and
       DirExists(LegacyInstallDir) then
    begin
      if LegacyUninstOk then
      begin
        if IsSafeDedicatedLegacyDir(LegacyInstallDir, DefaultLegacyDir) then
        begin
          Log('Removing leftover dedicated legacy per-user install directory: ' + LegacyInstallDir);
          if (not DelTree(LegacyInstallDir, True, True, True)) or
             HasRemainingLegacyBinaries(LegacyInstallDir, CurrentAppDir) then
          begin
            LegacyFilesClean := False;
            Log('Failed to cleanly remove dedicated legacy per-user install directory (files may be locked): ' + LegacyInstallDir);
          end;
        end
        else
        begin
          Log('Cleaning known NNDesk files in non-dedicated legacy directory: ' + LegacyInstallDir);
          if (not CleanupKnownLegacyFilesInDir(LegacyInstallDir)) or
             HasRemainingLegacyBinaries(LegacyInstallDir, CurrentAppDir) then
          begin
            LegacyFilesClean := False;
            Log('Legacy binaries still remain in non-dedicated legacy directory: ' + LegacyInstallDir);
          end;
        end;
      end
      else
      begin
        if HasRemainingLegacyBinaries(LegacyInstallDir, CurrentAppDir) then
        begin
          LegacyFilesClean := False;
          Log('Skipping forced DelTree on legacy directory because legacy uninstaller failed and binaries still exist: ' + LegacyInstallDir);
        end;
      end;
    end;

    LegacyBinariesRemain := HasRemainingLegacyBinaries(LegacyInstallDir, CurrentAppDir);
    LegacyUninsRemains := (UninsExe <> '') and
      (CompareText(NormalizeDirForCompare(ExtractFileDir(UninsExe)), CurrentAppDir) <> 0) and
      FileExists(UninsExe);

    if LegacyUninstOk and LegacyFilesClean and (not LegacyBinariesRemain) and (not LegacyUninsRemains) then
    begin
      Log('Removing migrated HKCU legacy uninstall registry key.');
      RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, LegacyUninstallKey);
    end
    else if (not LegacyBinariesRemain) and (not LegacyUninsRemains) then
    begin
      Log('Legacy binaries and uninstaller are already absent; removing stale HKCU legacy uninstall registry key.');
      RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, LegacyUninstallKey);
    end
    else
    begin
      LegacyCleanupFailed := True;
      Log('Preserving HKCU legacy uninstall registry key because legacy binaries or uninstaller could not be cleanly removed.');
    end;
  end;

  // 若默认旧每用户独占目录仍残留可执行文件且不同于当前目标目录，在未与上述失败目录重叠的前提下尝试清理。
  if (DefaultLegacyDir <> '') and
     (CompareText(DefaultLegacyDir, CurrentAppDir) <> 0) and
     IsSafeDedicatedLegacyDir(DefaultLegacyDir, DefaultLegacyDir) and
     DirExists(DefaultLegacyDir) and
     (FileExists(DefaultLegacyDir + '\{#MyAppExeName}') or
      FileExists(DefaultLegacyDir + '\{#MyHostExeName}') or
      FileExists(DefaultLegacyDir + '\unins000.exe')) then
  begin
    FoundLegacy := True;
    if LegacyCleanupFailed and (CompareText(DefaultLegacyDir, LegacyInstallDir) = 0) then
    begin
      Log('Skipping duplicate cleanup of default legacy directory after earlier uninstall failure: ' + DefaultLegacyDir);
    end
    else
    begin
      Log('Removing default legacy per-user directory: ' + DefaultLegacyDir);
      if (not DelTree(DefaultLegacyDir, True, True, True)) or
         HasRemainingLegacyBinaries(DefaultLegacyDir, CurrentAppDir) then
      begin
        LegacyCleanupFailed := True;
        Log('Failed to cleanly remove default legacy per-user directory (files may be locked): ' + DefaultLegacyDir);
      end;
    end;
  end;

  if LegacyCleanupFailed then
  begin
    Log('Legacy per-user cleanup was incomplete; skipping removal of legacy Run entry and Start Menu shortcuts to avoid orphaned installs.');
    Exit;
  end;

  // 成功卸载/清理后，仅移除未指向当前目标安装目录、且归属旧版每用户路径的登录自启项，保留已指向新版目录的合法自启。
  if RegQueryStringValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk', RunVal) then
  begin
    if (CurrentAppDir = '') or (Pos(Uppercase(CurrentAppDir), Uppercase(RunVal)) = 0) then
    begin
      MatchesLegacyRun := FoundLegacy or
        ((DefaultLegacyDir <> '') and (Pos(Uppercase(DefaultLegacyDir), Uppercase(RunVal)) > 0)) or
        ((LegacyInstallDir <> '') and (Pos(Uppercase(LegacyInstallDir), Uppercase(RunVal)) > 0));
      if MatchesLegacyRun then
      begin
        Log('Cleaning legacy HKCU Run\NNDesk autostart entry');
        RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
      end;
    end;
  end;

  if FoundLegacy then
  begin
    LegacyMenuDir := ExpandConstant('{userprograms}\nnDesk');
    if DirExists(LegacyMenuDir) then
      DelTree(LegacyMenuDir, True, True, True);
  end;
end;

// 幂等配置单条 Windows 防火墙入站放行规则（先按同名清理防升级重复堆叠，仅放行 private,domain）。
procedure EnsureInboundFirewallRule(const RuleName, ProgramPath, Protocol: String);
var
  NetshExe: String;
  ResultCode: Integer;
begin
  NetshExe := ExpandConstant('{sys}\netsh.exe');
  if not FileExists(NetshExe) then
  begin
    Log('netsh.exe not found; skipping firewall rule: ' + RuleName);
    Exit;
  end;

  ResultCode := 0;
  Exec(NetshExe, Format('advfirewall firewall delete rule name="%s"', [RuleName]), '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  ResultCode := -1;
  if (not Exec(
        NetshExe,
        Format(
          'advfirewall firewall add rule name="%s" dir=in action=allow program="%s" protocol=%s profile=private,domain enable=yes',
          [RuleName, ProgramPath, Protocol]
        ),
        '',
        SW_HIDE,
        ewWaitUntilTerminated,
        ResultCode
      )) or (ResultCode <> 0) then
  begin
    Log(Format('Failed to add Windows Firewall rule "%s" (exitCode=%d)', [RuleName, ResultCode]));
  end;
end;

// 幂等移除单条由安装包创建的 Windows 防火墙入站放行规则。
procedure RemoveInboundFirewallRule(const RuleName: String);
var
  NetshExe: String;
  ResultCode: Integer;
begin
  NetshExe := ExpandConstant('{sys}\netsh.exe');
  if not FileExists(NetshExe) then
    Exit;

  ResultCode := 0;
  Exec(NetshExe, Format('advfirewall firewall delete rule name="%s"', [RuleName]), '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

// 安装完成后幂等放行 nnDesk.exe 与 nndesk-host.exe 在 Private/Domain 网络下的 TCP/UDP 入站流量，
// 避免后台系统服务因无弹窗提示被 Windows 防火墙静默拦截局域网直连（DirectLan）。
procedure EnsureAppFirewallRules();
var
  AppExe: String;
  HostExe: String;
begin
  AppExe := ExpandConstant('{app}\{#MyAppExeName}');
  HostExe := ExpandConstant('{app}\{#MyHostExeName}');

  if FileExists(AppExe) then
  begin
    EnsureInboundFirewallRule('nnDesk Desktop (TCP-In)', AppExe, 'TCP');
    EnsureInboundFirewallRule('nnDesk Desktop (UDP-In)', AppExe, 'UDP');
  end;
  if FileExists(HostExe) then
  begin
    EnsureInboundFirewallRule('nnDesk Host Service (TCP-In)', HostExe, 'TCP');
    EnsureInboundFirewallRule('nnDesk Host Service (UDP-In)', HostExe, 'UDP');
  end;
end;

// 卸载时清理安装包创建的 nnDesk / nndesk-host 防火墙入站放行规则。
procedure RemoveAppFirewallRules();
begin
  RemoveInboundFirewallRule('nnDesk Desktop (TCP-In)');
  RemoveInboundFirewallRule('nnDesk Desktop (UDP-In)');
  RemoveInboundFirewallRule('nnDesk Host Service (TCP-In)');
  RemoveInboundFirewallRule('nnDesk Host Service (UDP-In)');
end;

// 安装主生命周期钩子：进入实际安装阶段才记录安装状态、停服、清理旧版并准备宿主二进制，
// 避免可取消的预扫描提前删除或暂存运行中的文件；准备失败则保留宿主，只升级主客户端。
// 服务启动统一收敛在 [Run] 阶段执行 `nndesk-host.exe --install-service`，避免重复启动竞态。
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
  begin
    HadMachineInstallBefore := RegKeyExists(HKEY_LOCAL_MACHINE, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppIdRaw}_is1');
    if not ShouldSkipHostService() then
      StopHostServiceIfRunning(WasHostServiceRunning)
    else
      WasHostServiceRunning := False;
    CleanupLegacyPerUserInstall();
    SkipHostBinaryInstall := not PrepareHostBinaryForInstall();
  end
  else if CurStep = ssPostInstall then
  begin
    if not ShouldSkipHostService() then
      EnsureAppFirewallRules();
  end;
end;

// 卸载主生命周期钩子：卸载文件前先停止宿主服务、安全卸载由 NNDesk 托管的虚拟屏驱动、
// 幂等卸载 Windows SCM 中的 NNDeskHostService 服务项，并清理登录自启项。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DummyWasRunning: Boolean;
  HostExe: String;
  ResultCode: Integer;
begin
  if CurUninstallStep = usUninstall then
  begin
    if not ShouldSkipHostService() then
      StopHostServiceIfRunning(DummyWasRunning);

    HostExe := ExpandConstant('{app}\{#MyHostExeName}');
    if (not ShouldSkipDriverSetup()) and FileExists(HostExe) then
    begin
      Log('Invoking nndesk-host.exe --uninstall-vdd to clean managed virtual display driver...');
      ResultCode := -1;
      if (not Exec(HostExe, '--uninstall-vdd', '', SW_HIDE, ewWaitUntilTerminated, ResultCode)) or
         (ResultCode <> 0) then
      begin
        Log(Format('nndesk-host.exe --uninstall-vdd failed or returned non-zero (exitCode=%d)', [ResultCode]));
      end;
    end;

    if (not ShouldSkipHostService()) and FileExists(HostExe) and HostServiceExists() then
    begin
      Log('Invoking nndesk-host.exe --uninstall-service to remove {#MyHostServiceName} from SCM...');
      ResultCode := -1;
      if (not Exec(HostExe, '--uninstall-service', '', SW_HIDE, ewWaitUntilTerminated, ResultCode)) or
         (ResultCode <> 0) then
      begin
        Log(Format('nndesk-host.exe --uninstall-service failed or returned non-zero (exitCode=%d)', [ResultCode]));
      end;
    end;

    if not ShouldSkipHostService() then
      RemoveAppFirewallRules();

    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
    RegDeleteValue(HKEY_LOCAL_MACHINE, 'Software\Microsoft\Windows\CurrentVersion\Run', 'NNDesk');
  end;
end;
