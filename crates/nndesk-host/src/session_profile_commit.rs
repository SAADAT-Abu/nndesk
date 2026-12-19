// 桌面与无头宿主共用的 Profile 原子事务、提交与恢复围栏。
// @author kongweiguang

/// 单次 UpdateProfile 的精确事务及派遣时会话代次；revision 只能来自应用层事务。
#[derive(Clone)]
pub(crate) struct HostProfileUpdate {
    pub(crate) generation: u64,
    pub(crate) tx: nndesk_application::HostMediaProfileTransaction,
}

impl HostProfileUpdate {
    /// 在控制消息派遣瞬间绑定会话代次，后续重建不得重新推算候选 revision。
    pub(crate) fn new(
        generation: u64,
        tx: nndesk_application::HostMediaProfileTransaction,
    ) -> Self {
        Self { generation, tx }
    }
}

/// 以生效流提交为事务线性化点，过期候选在任何共享 runner 或线缆发布前失败返回。
pub(crate) fn commit_profile_negotiation(
    orchestrator: &nndesk_application::HostSessionOrchestrator,
    session_id: nndesk_domain::SessionId,
    update: &HostProfileUpdate,
    negotiation: nndesk_application::StreamNegotiation,
) -> Result<nndesk_application::StreamNegotiation, nndesk_application::AppError> {
    let committed = orchestrator.commit_effective_stream_for_revision(
        session_id,
        update.generation,
        update.tx.candidate_revision,
        negotiation,
    )?;
    // 生效流提交已原子更新 last-committed。之后的确认若因新候选到达而失败，
    // 不能把已提交候选改判为失败，否则保留 runner 与 last-committed 会分叉；
    // runner_op_lock 会让新候选等本候选发布完成后再按自身 revision 接管。
    if let Some(snapshot) = orchestrator
        .committed_host_media_profile(session_id)
        .filter(|snapshot| snapshot.revision == update.tx.candidate_revision)
    {
        let _ = orchestrator.commit_host_media_profile(
            session_id,
            update.tx.candidate_revision,
            snapshot.effective_fallback,
        );
    }
    Ok(committed)
}

/// 只回滚自己的原子候选；新候选已经推进 revision 时返回 false，调用方不得重发旧状态。
pub(crate) fn rollback_profile_update(
    orchestrator: &nndesk_application::HostSessionOrchestrator,
    session_id: nndesk_domain::SessionId,
    update: &HostProfileUpdate,
) -> bool {
    orchestrator.rollback_host_media_profile_transaction(session_id, &update.tx)
}

/// 硬件切换和编码器恢复只更新已确认 Profile 的生效格式，绝不提升并发的 pending candidate。
pub(crate) fn commit_recovery_negotiation(
    orchestrator: &nndesk_application::HostSessionOrchestrator,
    session_id: nndesk_domain::SessionId,
    expected_generation: u64,
    expected_committed_profile: &nndesk_domain::StreamProfile,
    negotiation: nndesk_application::StreamNegotiation,
) -> Result<nndesk_application::StreamNegotiation, nndesk_application::AppError> {
    orchestrator.update_effective_stream_without_promoting_profile(
        session_id,
        expected_generation,
        expected_committed_profile,
        negotiation,
    )
}
