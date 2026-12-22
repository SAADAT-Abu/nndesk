//! NNDesk 无头被控端与 Windows Session 0 系统服务可执行入口。
//!
//! @author kongweiguang

use std::process::ExitCode;

use tracing::error;
use tracing_subscriber::EnvFilter;

/// 首行接入跨进程状态自愈看门狗早退入口，随后锁定 Windows `PerMonitorV2` DPI 感知、
/// 支持 `--version`/`-V` 快速版本查询，并执行无头宿主或系统服务生命周期。
fn main() -> ExitCode {
    if let Some(code) = nndesk_infrastructure::maybe_run_state_watchdog_from_args() {
        return code;
    }
    if let Some(code) = nndesk_media::maybe_run_codec_probe_child_from_args() {
        return code;
    }
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("nndesk-host {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    init_tracing();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match nndesk_host::parse_cli_args(args) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!(
                "Argument parsing failed: {err}\n\n{}",
                nndesk_host::format_usage()
            );
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = nndesk_host::execute_cli(options) {
        error!("nndesk-host exited: {err}");
        eprintln!("nndesk-host failed to start or run: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// 初始化默认 `info` 级别（支持 `RUST_LOG` 覆写）的结构化日志订阅器。
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
