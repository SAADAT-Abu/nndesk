//! NNDesk 桌面端可执行入口，委托给 `nndesk_desktop::run()` 完成全链路组合与事件循环。
//!
//! @author kongweiguang

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

/// 启动 NNDesk 桌面客户端与内置 P2P 被控端组合根；首行依次接入状态自愈看门狗与跨进程硬件编解码
/// 隔离探针早退入口，随后幂等锁定 `PerMonitorV2` DPI 感知并支持 `--version`/`-V` 与 `--disable-hw-codec`。
fn main() {
    nndesk_infrastructure::run_state_watchdog_and_exit_if_matched();
    nndesk_media::run_codec_probe_child_and_exit_if_matched();
    nndesk_infrastructure::enable_per_monitor_dpi_awareness();

    let args: Vec<String> = std::env::args().skip(1).collect();
    for arg in &args {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("nnDesk {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!(
                    "nnDesk {} - cross-platform low-latency peer-to-peer remote desktop client and host\n\nUsage:\n  nnDesk [options]\n\nOptions:\n  -V, --version        Print the version and exit\n  -h, --help           Print help and exit\n  --disable-hw-codec   Disable GPU hardware codec probing and acceleration, forcing software encoding\n\nEnvironment variables:\n  NNDESK_DISABLE_HW_CODEC=1  Same as --disable-hw-codec",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            "--disable-hw-codec" => {
                nndesk_media::set_hardware_codec_disabled_by_cli(true);
            }
            _ => {}
        }
    }
    nndesk_desktop::run();
}
