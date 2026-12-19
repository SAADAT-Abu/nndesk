//! 无头宿主光标契约入口；共享测试同时在桌面宿主执行。
//!
//! @author kongweiguang

#[path = "shared/profile_commit_shared.rs"]
mod profile_commit_contract;
#[path = "shared/cursor_publisher_shared.rs"]
mod publisher_contract;
#[path = "shared/cursor_real_runner_shared.rs"]
mod real_contract;
#[path = "shared/cursor_contract_shared.rs"]
mod shared_contract;
#[path = "shared/cursor_wave10_shared.rs"]
mod wave10_contract;
#[path = "shared/cursor_wave11_shared.rs"]
mod wave11_contract;
#[path = "shared/cursor_wave12_shared.rs"]
mod wave12_contract;
#[path = "shared/cursor_wave12_offload_shared.rs"]
mod wave12_offload_contract;
#[path = "shared/cursor_wave13_shared.rs"]
mod wave13_contract;
#[path = "shared/cursor_wave7_shared.rs"]
mod wave7_contract;
#[path = "shared/cursor_wave8_shared.rs"]
mod wave8_contract;
#[path = "shared/cursor_wave9_shared.rs"]
mod wave9_contract;
#[path = "shared/cursor_wire_order_shared.rs"]
mod wire_order_contract;

#[test]
fn headless_real_runner_move_preserves_identity_and_display_binding() {
    real_contract::assert_real_runner_move_and_display_switch(8);
}
