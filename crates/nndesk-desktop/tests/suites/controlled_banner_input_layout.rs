//! Windows 被控胶囊主屏 rcWork 定位与生命周期表回归测试。
//!
//! @author kongweiguang

use super::controlled_banner_input::{
    BannerInputContext, BannerInputEvent, BannerMouseButton, InputOrigin,
};
use super::layout::{
    BANNER_BOTTOM_MARGIN_DIP, BANNER_HEIGHT_DIP, BANNER_WIDTH_DIP, BannerLifecycleTable,
    BannerScreenRect, ConfigurePlan, WorkAreaRect, compute_banner_rect_for_observed_dpi,
    compute_banner_rect_in_work_area,
};

const HWND: isize = 0x100;

/// 构造默认几何上下文。
fn context() -> BannerInputContext {
    BannerInputContext::default()
}

/// 验证主屏 rcWork 底部居中物理像素定位覆盖 100/125/150/200% DPI、各方向任务栏缩进与极小屏幕夹紧。
#[test]
fn work_area_bottom_center_position_scales_all_dpis_taskbars_and_tiny_screens() {
    let bottom_taskbar = WorkAreaRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    let expected = [
        (
            96,
            BannerScreenRect {
                x: 766,
                y: 980,
                width: 388,
                height: 44,
            },
        ),
        (
            120,
            BannerScreenRect {
                x: 717,
                y: 965,
                width: 485,
                height: 55,
            },
        ),
        (
            144,
            BannerScreenRect {
                x: 669,
                y: 950,
                width: 582,
                height: 66,
            },
        ),
        (
            192,
            BannerScreenRect {
                x: 572,
                y: 920,
                width: 776,
                height: 88,
            },
        ),
    ];
    for (dpi, rect) in expected {
        assert_eq!(
            compute_banner_rect_in_work_area(
                bottom_taskbar,
                dpi,
                BANNER_WIDTH_DIP,
                BANNER_HEIGHT_DIP,
                BANNER_BOTTOM_MARGIN_DIP,
            ),
            rect,
            "DPI={dpi} 底部居中定位错误"
        );
    }

    let top_taskbar = WorkAreaRect {
        left: 0,
        top: 40,
        right: 1920,
        bottom: 1080,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(top_taskbar, 96, 388, 44, 16),
        BannerScreenRect {
            x: 766,
            y: 1020,
            width: 388,
            height: 44
        }
    );
    let left_taskbar = WorkAreaRect {
        left: 60,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(left_taskbar, 96, 388, 44, 16),
        BannerScreenRect {
            x: 796,
            y: 1020,
            width: 388,
            height: 44
        }
    );
    let right_taskbar = WorkAreaRect {
        left: 0,
        top: 0,
        right: 1860,
        bottom: 1080,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(right_taskbar, 96, 388, 44, 16),
        BannerScreenRect {
            x: 736,
            y: 1020,
            width: 388,
            height: 44
        }
    );
    let negative_work = WorkAreaRect {
        left: -2560,
        top: -200,
        right: -1280,
        bottom: 880,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(negative_work, 144, 388, 44, 16),
        BannerScreenRect {
            x: -2211,
            y: 790,
            width: 582,
            height: 66
        }
    );

    // 极小屏幕：宽/高夹紧到工作区，仍保持左上角落在工作区内，绝不越界。
    let tiny = WorkAreaRect {
        left: 0,
        top: 0,
        right: 300,
        bottom: 100,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(tiny, 96, 388, 44, 16),
        BannerScreenRect {
            x: 0,
            y: 40,
            width: 300,
            height: 44
        }
    );
    let tiny_height = WorkAreaRect {
        left: 0,
        top: 0,
        right: 200,
        bottom: 30,
    };
    assert_eq!(
        compute_banner_rect_in_work_area(tiny_height, 96, 388, 44, 16),
        BannerScreenRect {
            x: 0,
            y: 0,
            width: 200,
            height: 30
        }
    );
    let zero_dpi = compute_banner_rect_in_work_area(bottom_taskbar, 0, 388, 44, 16);
    assert_eq!(
        zero_dpi,
        BannerScreenRect {
            x: 766,
            y: 980,
            width: 388,
            height: 44
        }
    );
}

/// 验证混合 DPI 两段收敛：首次按初始 DPI 定位，移动到主屏后按观察到的新 DPI 重算矩形。
#[test]
fn mixed_dpi_convergence_recomputes_rect_after_monitor_change() {
    let work = WorkAreaRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    let first = compute_banner_rect_in_work_area(work, 96, 388, 44, 16);
    let converged = compute_banner_rect_for_observed_dpi(work, 96, 144);
    assert_eq!(first.width, 388);
    assert_eq!(first.height, 44);
    assert_eq!(converged.width, 582);
    assert_eq!(converged.height, 66);
    assert_eq!(
        converged,
        compute_banner_rect_in_work_area(work, 144, 388, 44, 16),
        "二次收敛必须使用移动后观察到的新 DPI"
    );
    assert_ne!(converged, first);

    let same_dpi = compute_banner_rect_for_observed_dpi(work, 120, 120);
    assert_eq!(
        same_dpi,
        compute_banner_rect_in_work_area(work, 120, 388, 44, 16),
        "DPI 未变化时两段结果必须一致"
    );
    let fallback = compute_banner_rect_for_observed_dpi(work, 96, 0);
    assert_eq!(fallback, first, "观察 DPI 为 0 时必须回退初始 DPI");
}

/// 验证生命周期表重复配置幂等、销毁重建与 HWND 复用清理，旧代次销毁/消息绝不污染新窗口。
#[test]
fn lifecycle_table_is_idempotent_and_isolates_hwnd_reuse_generations() {
    let mut table = BannerLifecycleTable::default();
    let plan = table.configure(HWND);
    assert!(plan.install_subclass);
    assert_eq!(plan.generation, 1);
    assert!(table.mark_subclass_installed(HWND, plan.generation));
    assert!(table.is_subclass_installed(HWND));
    assert!(table.should_position_initial(HWND));
    table.mark_positioned(HWND);
    assert!(!table.should_position_initial(HWND));

    // 重复配置必须保持同代次、已定位与进行中的本地按下周期，绝不重置用户状态。
    let down = table
        .process_message(
            HWND,
            plan.generation,
            InputOrigin::Untagged,
            BannerInputEvent::ClientDown {
                button: BannerMouseButton::Left,
            },
            context(),
        )
        .expect("configured window must accept message");
    assert!(!down.consume);
    let repeated = table.configure(HWND);
    assert_eq!(
        repeated,
        ConfigurePlan {
            generation: 1,
            install_subclass: false
        }
    );
    assert!(!table.should_position_initial(HWND));
    assert!(!table.configure(HWND).install_subclass);
    // 重复配置不得打断进行中的本地按下周期；随后的本地抬起仍可授予一次性授权。
    table
        .process_message(
            HWND,
            plan.generation,
            InputOrigin::Untagged,
            BannerInputEvent::ClientUp {
                button: BannerMouseButton::Left,
            },
            context(),
        )
        .expect("configured window must accept release after repeated configure");
    assert!(
        table.take_action_authorization(HWND),
        "重复配置不得重置进行中的本地手势"
    );
    table.finish_forwarded_mouse_up(HWND, plan.generation);
    assert!(!table.take_action_authorization(HWND));

    // 旧/错代次销毁与消息不得移除或驱动当前窗口。
    assert!(!table.remove_window(HWND, 99));
    assert!(
        table
            .process_message(
                HWND,
                99,
                InputOrigin::Untagged,
                BannerInputEvent::ClientDown {
                    button: BannerMouseButton::Left
                },
                context(),
            )
            .is_none()
    );
    assert!(table.remove_window(HWND, plan.generation));
    assert!(!table.is_subclass_installed(HWND));
    assert!(!table.take_action_authorization(HWND));

    // HWND 复用重建：代次递增、首次定位与输入状态全部为全新值，旧代次清理安全失效。
    let reused = table.configure(HWND);
    assert!(reused.install_subclass);
    assert_eq!(reused.generation, 2);
    assert!(table.should_position_initial(HWND));
    assert!(!table.remove_window(HWND, plan.generation));
    assert!(!table.take_action_authorization(HWND));
    assert!(table.mark_subclass_installed(HWND, reused.generation));
    assert!(table.is_subclass_installed(HWND));
}
