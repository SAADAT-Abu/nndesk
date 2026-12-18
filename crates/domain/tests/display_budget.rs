//! @author kongweiguang

use nndesk_domain::stream::{
    DisplayBudgetAssignment, MIN_ENCODER_BITRATE_KBPS, MIN_STREAM_BITRATE_KBPS, all_displays_idle,
    display_bitrate_kbps, plan_display_budgets,
};

/// 扩缩容始终从连接总量重算，不能重复折半或向每屏广播全额。
#[test]
fn shared_link_budget_and_idle_consensus() {
    assert_eq!(display_bitrate_kbps(0, 2), 0);
    for count in [1, 2, 3, 5, 2, 1] {
        let rate = display_bitrate_kbps(3251, count);
        assert_eq!(rate, 3251 / count as u32);
    }
    assert!(!all_displays_idle(true, [true, false].into_iter()));
    assert!(!all_displays_idle(false, [true].into_iter()));
    assert!(all_displays_idle(true, [true, true].into_iter()));
    assert!(all_displays_idle(true, std::iter::empty()));
}

/// 低总预算下必须按比例均分且总额不突破连接预算，不得逐屏抬高到 256 kbps。
#[test]
fn low_shared_budget_stays_within_total_across_displays() {
    // 中继极端低预算：320 kbps 分给 2/3/5 屏必须严格收敛在 320 kbps 内。
    for count in [1usize, 2, 3, 5] {
        let rate = display_bitrate_kbps(320, count);
        assert!(rate >= 1);
        assert_eq!(rate, 320 / count as u32);
        assert!((rate as usize) * count <= 320);
    }
    assert_eq!(display_bitrate_kbps(320, 3), 106);
    assert_eq!(display_bitrate_kbps(512, 5), 102);
    assert!((display_bitrate_kbps(512, 5) as usize) * 5 <= 512);

    // 总预算足够容纳每屏 256 kbps 时，均分结果自然不低于编码下限。
    let rate = display_bitrate_kbps(MIN_STREAM_BITRATE_KBPS * 3, 3);
    assert_eq!(rate, MIN_STREAM_BITRATE_KBPS);

    // 正预算低到不足每屏 1 kbps 时保留正数地板，避免 0 被解释为未设置预算。
    assert_eq!(display_bitrate_kbps(2, 5), 1);
    assert_eq!(display_bitrate_kbps(1, 5), 1);
}

/// 统一多屏预算模型覆盖零预算、单屏、均分及活跃流数量边界。
#[test]
fn display_budget_plan_covers_unset_single_and_uniform_branches() {
    assert_eq!(MIN_ENCODER_BITRATE_KBPS, 64);
    let five_screen_minimum = MIN_ENCODER_BITRATE_KBPS * 5;
    let relay_emergency_floor = 350u32;
    assert!(five_screen_minimum <= relay_emergency_floor);

    let unset = plan_display_budgets(0, 3, 60);
    assert_eq!(unset.primary_bitrate_kbps, 0);
    assert_eq!(unset.secondary_bitrate_kbps, 0);
    assert_eq!(unset.primary_fps, 60);
    assert_eq!(unset.secondary_fps, 60);
    assert_eq!(unset.active_secondary_count, 2);
    assert_eq!(unset.active_stream_count(), 3);
    assert_eq!(unset.secondary_display_budget(), Some((0, 60)));

    let single = plan_display_budgets(350, 1, 60);
    assert_eq!(single.primary_bitrate_kbps, 350);
    assert_eq!(single.secondary_bitrate_kbps, 0);
    assert_eq!(single.primary_fps, 60);
    assert_eq!(single.secondary_fps, 60);
    assert_eq!(single.active_secondary_count, 0);
    assert_eq!(single.active_stream_count(), 1);
    assert_eq!(single.secondary_display_budget(), None);

    for (total, streams, expected_per) in [
        (350u32, 2usize, 175u32),
        (350, 3, 116),
        (350, 5, 70),
        (500, 5, 100),
        (320, 5, 64),
    ] {
        let plan = plan_display_budgets(total, streams, 60);
        assert_eq!(plan.primary_bitrate_kbps, expected_per);
        assert_eq!(plan.secondary_bitrate_kbps, expected_per);
        assert_eq!(plan.primary_fps, 60);
        assert_eq!(plan.secondary_fps, 60);
        assert_eq!(plan.active_stream_count(), streams);
        assert_eq!(plan.secondary_display_budget(), Some((expected_per, 60)));
        assert!(plan.secondary_bitrate_kbps >= MIN_ENCODER_BITRATE_KBPS);
        assert!(
            plan.primary_bitrate_kbps + plan.secondary_bitrate_kbps * (streams as u32 - 1) <= total
        );
    }
}

/// 权威分配快照必须主屏置首、活跃副屏与 paused 副屏分别升序，且两类列表不重叠。
#[test]
fn display_budget_assignment_preserves_primary_and_sorted_display_ids() {
    let assignment = DisplayBudgetAssignment {
        total_bitrate_kbps: 256,
        primary_display_id: 4,
        active_display_ids: vec![4, 0, 1, 2],
        paused_display_ids: vec![3],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };

    assert_eq!(assignment.total_bitrate_kbps, 256);
    assert_eq!(assignment.primary_display_id, 4);
    assert_eq!(assignment.active_display_ids, vec![4, 0, 1, 2]);
    assert_eq!(assignment.paused_display_ids, vec![3]);
    assert_eq!(
        assignment.active_display_ids[0],
        assignment.primary_display_id
    );
    assert!(
        assignment.active_display_ids[1..]
            .windows(2)
            .all(|pair| pair[0] < pair[1])
    );
    assert!(
        assignment
            .active_display_ids
            .iter()
            .all(|id| !assignment.paused_display_ids.contains(id))
    );
}

/// 极端低预算只激活能分到 64 kbps 的流， paused 副屏不得再被编码器下限反向抬高。
#[test]
fn display_budget_plan_pauses_secondary_streams_on_extreme_low_budget() {
    let four_active = plan_display_budgets(256, 5, 60);
    assert_eq!(four_active.primary_bitrate_kbps, 64);
    assert_eq!(four_active.secondary_bitrate_kbps, 64);
    assert_eq!(four_active.active_secondary_count, 3);
    assert_eq!(four_active.active_stream_count(), 4);
    assert_eq!(four_active.secondary_display_budget(), Some((64, 60)));
    assert_eq!(
        four_active.primary_bitrate_kbps
            + four_active.secondary_bitrate_kbps * four_active.active_secondary_count as u32,
        256
    );

    for (total, streams) in [(100u32, 3usize), (50, 5)] {
        let plan = plan_display_budgets(total, streams, 144);
        assert_eq!(plan.primary_bitrate_kbps, total);
        assert_eq!(plan.secondary_bitrate_kbps, 0);
        assert_eq!(plan.primary_fps, 144);
        assert_eq!(plan.active_secondary_count, 0);
        assert_eq!(plan.active_stream_count(), 1);
        assert_eq!(plan.secondary_display_budget(), None);
    }
}
