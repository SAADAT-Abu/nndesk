//! Windows 管理员 Inno Setup 自更新 UAC 提权协调脚本生成、后台执行与单次失败回显消费。
//!
//! 根因治本说明：
//! - **PS 5.1 UAC 取消（1223）精准捕获**：Windows PowerShell 5.1 的 `Start-Process` 会在内部吞掉
//!   `Win32Exception` 的 `InnerException`，导致真实环境永远无法识别 `NativeErrorCode == 1223`；
//!   因此改用 `[System.Diagnostics.ProcessStartInfo]` + `[System.Diagnostics.Process]::Start($psi)`（`$psi.UseShellExecute = $true; $psi.Verb = 'runas'`），
//!   并沿完整 `InnerException` 链提取 `Win32Exception`；
//! - **彻底杜绝路径解析崩溃与脚本注入**：所有路径均在 Rust 侧进行 UTF-8 Base64 编码，脚本内通过
//!   `Decode-Utf8Base64` 还原，天然免疫单引号 `'`、PS 5.1 识别为定界符的 Unicode 弯引号（`‘`/`’`/`‚`/`‛`）、`$`、空格与中文；
//! - **杜绝旧每用户安装目录被锁**：协调 `powershell.exe` 显式设置 `.current_dir(updates_root)` 且重启客户端时传 `-WorkingDirectory`。
//!
//! @author kongweiguang

#[cfg(windows)]
use std::path::PathBuf;
use std::{fs, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

#[cfg(windows)]
use crate::error::InfraError;
use crate::updater::install::WINDOWS_INNO_UNINSTALL_SUBKEY;

/// Windows 升级协调脚本在 UAC 取消或安装器异常退出时写出的单次失败提示文件名。
pub const LAST_UPDATE_ERROR_FILE_NAME: &str = "last-update-error.txt";

/// 读取并一次性消费（删除）上一次自更新留下的失败提示文本（如 UAC 被取消或安装器非零退出码）。
///
/// 设计原因、约束与取舍：跳过符号链接与 >64 KiB 异常文件，剥离 PowerShell 5.1 UTF-8 BOM（`\u{FEFF}`），读取一次后删除防重复提示。
pub fn take_last_update_failure_notice(updates_root: &Path) -> Option<String> {
    let notice_path = updates_root.join(LAST_UPDATE_ERROR_FILE_NAME);
    let meta = fs::symlink_metadata(&notice_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() > 64 * 1024 {
        let _ = fs::remove_file(&notice_path);
        return None;
    }
    let raw = fs::read_to_string(&notice_path).ok();
    let _ = fs::remove_file(&notice_path);
    let cleaned = raw.as_deref()?.trim_start_matches('\u{feff}').trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// Windows 平台写出并拉起后台非提权 PowerShell 协调脚本，待当前进程退出后以 `runas` 提权执行 Inno 安装程序，
/// 并在升级完成后由协调脚本自身以原普通用户令牌重启新版 `nnDesk.exe`。
#[cfg(windows)]
pub(in crate::updater) fn spawn_windows_installer_helper(
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<(), InfraError> {
    spawn_windows_installer_helper_for_pid(
        std::process::id(),
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        updates_root,
    )
    .map(|_| ())
}

/// 按指定待退出 `target_pid` 生成升级协调脚本并以隐藏控制台拉起 `powershell.exe`。
#[cfg(windows)]
pub fn spawn_windows_installer_helper_for_pid(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    updates_root: &Path,
) -> Result<std::process::Child, InfraError> {
    let install_log_path = updates_root.join("last-install.log");
    let script = render_windows_installer_script(
        target_pid,
        installer_path,
        staging_dir,
        current_exe,
        target_install_dir,
        Some(&install_log_path),
    );
    spawn_windows_powershell_apply_script(updates_root, target_pid, &script)
}

/// 在 `updates_root/apply/` 下写出带 UTF-8 BOM 的 `.ps1` 脚本并以 `CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP`
/// 启动隐藏 `powershell.exe`；显式将子进程工作目录切至 `updates_root` 避免锁死待清理的旧安装目录。
#[cfg(windows)]
pub fn spawn_windows_powershell_apply_script(
    updates_root: &Path,
    target_pid: u32,
    script: &str,
) -> Result<std::process::Child, InfraError> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    use uuid::Uuid;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

    let apply_dir = updates_root.join("apply");
    fs::create_dir_all(&apply_dir)
        .map_err(|error| InfraError::storage_io("create_update_apply_dir", error))?;
    let script_path = apply_dir.join(format!(
        "apply-installer-{target_pid}-{}.ps1",
        Uuid::new_v4()
    ));

    let mut script_bytes = Vec::with_capacity(UTF8_BOM.len() + script.len());
    script_bytes.extend_from_slice(UTF8_BOM);
    script_bytes.extend_from_slice(script.as_bytes());
    fs::write(&script_path, &script_bytes)
        .map_err(|error| InfraError::storage_io("write_windows_installer_script", error))?;

    Command::new(resolve_windows_powershell_exe())
        .current_dir(updates_root)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map_err(|error| InfraError::Update {
            reason: format!(
                "Failed to start the Windows installer upgrade coordinator process: {error}"
            ),
        })
}

/// 优先解析 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` 绝对路径，避免受工作目录同名文件干扰。
#[cfg(windows)]
fn resolve_windows_powershell_exe() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// 生成 Windows 管理员 Inno Setup 提权升级协调 PowerShell 脚本（纯函数，便于跨平台单测校验参数与状态流转）。
///
/// 设计原因、约束与取舍：
/// - 使用 `[System.Diagnostics.ProcessStartInfo]`（`UseShellExecute = $true` + `Verb = 'runas'`）直接由系统 `appinfo`
///   唤起真实 UAC 并保留完整 `Win32Exception(1223)` 异常链，彻底移除 `/RELAUNCH`；
/// - `$exitCode -eq 0` 时由本非提权脚本按 4 级优先级定位并以原普通用户令牌及对应工作目录重启客户端；
/// - UAC 被取消（Win32 `1223`）或 `$exitCode -ne 0` 时写出 `last-update-error.txt` 并拉起 `$fallbackExe`；
/// - `try { ... } finally { ... }` 保证无论中途何种异常都能回收暂存目录与协调脚本自身。
pub fn render_windows_installer_script(
    target_pid: u32,
    installer_path: &Path,
    staging_dir: &Path,
    current_exe: &Path,
    target_install_dir: Option<&Path>,
    install_log_path: Option<&Path>,
) -> String {
    let setup_exe_b64 = encode_utf8_b64(&installer_path.to_string_lossy());
    let staging_b64 = encode_utf8_b64(&staging_dir.to_string_lossy());
    let fallback_exe_b64 = encode_utf8_b64(&current_exe.to_string_lossy());
    let uninstall_reg_b64 = encode_utf8_b64(&format!(r"HKLM:\{WINDOWS_INNO_UNINSTALL_SUBKEY}"));

    let mut arg_parts = vec![
        "    '/SILENT'".to_owned(),
        "    '/SUPPRESSMSGBOXES'".to_owned(),
        "    '/NORESTART'".to_owned(),
        "    '/SP-'".to_owned(),
        "    '/CLOSEAPPLICATIONS'".to_owned(),
    ];
    let install_dir_b64 = if let Some(install_dir) = target_install_dir {
        let normalized = normalize_windows_dir_for_inno(install_dir);
        let dir_arg = format_inno_quoted_switch("/DIR", &normalized);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&dir_arg)
        ));
        encode_utf8_b64(&normalized)
    } else {
        String::new()
    };

    let mut extra_vars = String::new();
    let (pre_log_cleanup, post_success_cleanup, post_failure_logging) = if let Some(log_path) =
        install_log_path
    {
        let log_str = log_path.to_string_lossy();
        let err_file = log_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(LAST_UPDATE_ERROR_FILE_NAME);
        let log_b64 = encode_utf8_b64(&log_str);
        let err_b64 = encode_utf8_b64(&err_file.to_string_lossy());
        extra_vars.push_str(&format!(
            "$installLog = Decode-Utf8Base64 '{log_b64}'\n$updateErrorFile = Decode-Utf8Base64 '{err_b64}'\n"
        ));
        let log_arg = format_inno_quoted_switch("/LOG", &log_str);
        arg_parts.push(format!(
            "    (Decode-Utf8Base64 '{}')",
            encode_utf8_b64(&log_arg)
        ));
        (
            "Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        Remove-Item -LiteralPath $installLog, $updateErrorFile -Force -ErrorAction SilentlyContinue\n",
            "        if (-not (Test-Path -LiteralPath $installLog -ErrorAction SilentlyContinue)) { Set-Content -LiteralPath $installLog -Value \"Installer exited with code $exitCode ($failureReason)\" -Encoding UTF8 -ErrorAction SilentlyContinue }\n        Set-Content -LiteralPath $updateErrorFile -Value $failureReason -Encoding UTF8 -ErrorAction SilentlyContinue\n",
        )
    } else {
        ("", "", "")
    };
    let arg_array_body = arg_parts.join(",\n");
    let install_dir_expr = if install_dir_b64.is_empty() {
        "''".to_owned()
    } else {
        format!("Decode-Utf8Base64 '{install_dir_b64}'")
    };

    format!(
        r#"$ErrorActionPreference = 'Stop'
function Decode-Utf8Base64 {{
    param([string]$Encoded)
    if ([string]::IsNullOrEmpty($Encoded)) {{ return '' }}
    return [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String($Encoded))
}}
if (-not (Get-Command Invoke-NnDeskElevatedSetup -ErrorAction SilentlyContinue)) {{
    function Invoke-NnDeskElevatedSetup {{
        param([string]$FilePath, [string]$Arguments)
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $FilePath
        $psi.Arguments = $Arguments
        $psi.UseShellExecute = $true
        $psi.Verb = 'runas'
        $proc = [System.Diagnostics.Process]::Start($psi)
        if ($null -eq $proc) {{ return 1 }}
        try {{
            $proc.WaitForExit()
            return $proc.ExitCode
        }} finally {{
            $proc.Dispose()
        }}
    }}
}}
$targetPid = {target_pid}
$setupExe = Decode-Utf8Base64 '{setup_exe_b64}'
$installDir = {install_dir_expr}
{extra_vars}$fallbackExe = Decode-Utf8Base64 '{fallback_exe_b64}'
$stagingDir = Decode-Utf8Base64 '{staging_b64}'
$uninstallRegPath = Decode-Utf8Base64 '{uninstall_reg_b64}'
$setupArgs = (@(
{arg_array_body}
)) -join ' '
try {{
    for ($i = 0; $i -lt 150; $i++) {{
        if (-not (Get-Process -Id $targetPid -ErrorAction SilentlyContinue)) {{ break }}
        Start-Sleep -Milliseconds 200
    }}
    {pre_log_cleanup}$exitCode = 1
    $failureReason = ''
    try {{
        $code = Invoke-NnDeskElevatedSetup -FilePath $setupExe -Arguments $setupArgs
        if ($null -ne $code) {{ $exitCode = [int]$code }}
    }} catch {{
        $win32Ex = $null
        $curEx = $_.Exception
        while ($null -ne $curEx) {{
            if ($curEx -is [System.ComponentModel.Win32Exception]) {{
                $win32Ex = $curEx
                break
            }}
            $curEx = $curEx.InnerException
        }}
        if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -eq 1223) {{
            $exitCode = 1223
            $failureReason = 'The user cancelled the UAC administrator elevation prompt (exit code 1223)'
        }} else {{
            $exitCode = if ($null -ne $win32Ex -and $win32Ex.NativeErrorCode -ne 0) {{ $win32Ex.NativeErrorCode }} else {{ 1 }}
            $failureReason = "Failed to start the upgrade installer (exit code $exitCode): $($_.Exception.Message)"
        }}
    }}
    if ($exitCode -eq 0) {{
{post_success_cleanup}        $candidates = @()
        if ($installDir -ne '') {{ $candidates += (Join-Path $installDir 'nnDesk.exe') }}
        try {{
            $regItem = Get-ItemProperty -LiteralPath $uninstallRegPath -Name 'InstallLocation' -ErrorAction SilentlyContinue
            if ($null -ne $regItem -and -not [string]::IsNullOrWhiteSpace($regItem.InstallLocation)) {{
                $candidates += (Join-Path ($regItem.InstallLocation.Trim().Trim('"')) 'nnDesk.exe')
            }}
        }} catch {{}}
        if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {{ $candidates += (Join-Path $env:ProgramFiles 'nnDesk\nnDesk.exe') }}
        $candidates += $fallbackExe
        foreach ($relaunchExe in $candidates) {{
            try {{
                if (-not [string]::IsNullOrWhiteSpace($relaunchExe) -and (Test-Path -LiteralPath $relaunchExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                    $workDir = Split-Path -Parent $relaunchExe
                    Start-Process -FilePath $relaunchExe -WorkingDirectory $workDir
                    break
                }}
            }} catch {{}}
        }}
    }} else {{
        if ([string]::IsNullOrWhiteSpace($failureReason)) {{ $failureReason = "The upgrade installer did not finish (exit code $exitCode)" }}
{post_failure_logging}        try {{
            if (-not [string]::IsNullOrWhiteSpace($fallbackExe) -and (Test-Path -LiteralPath $fallbackExe -PathType Leaf -ErrorAction SilentlyContinue)) {{
                $fallbackDir = Split-Path -Parent $fallbackExe
                Start-Process -FilePath $fallbackExe -WorkingDirectory $fallbackDir
            }}
        }} catch {{}}
    }}
}} finally {{
    Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}}
"#
    )
}

/// 规范化 Windows 目录供 Inno `/DIR="..."` 使用：去除尾部多余 `\`，避免与闭合引号组成 `\"` 转义。
fn normalize_windows_dir_for_inno(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() {
        raw.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 生成 Inno Setup 带路径开关（如 `/DIR="..."`、`/LOG="..."`），并对盘符根目录尾部反斜杠做双写防止 `\"` 吞掉闭合引号。
fn format_inno_quoted_switch(switch_name: &str, value: &str) -> String {
    let sanitized = value.replace('"', "");
    if sanitized.ends_with('\\') {
        format!("{switch_name}=\"{sanitized}\\\"")
    } else {
        format!("{switch_name}=\"{sanitized}\"")
    }
}

/// 将任意 UTF-8 字符串编码为标准 Base64，供 PowerShell 脚本免转义安全还原。
fn encode_utf8_b64(raw: &str) -> String {
    BASE64_STANDARD.encode(raw.as_bytes())
}
