//! 无人值守密码写入/清除的服务强确认、本地可回滚持久化与最终操作回执。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::ports::storage::SecretVault;
use nndesk_infrastructure::UNATTENDED_PASSWORD_HASH_KEY;
use tracing::warn;
use zeroize::Zeroizing;

use super::{DesktopUiBridge, await_off_gui};
use crate::{
    desktop_prefs::PreferencesFence,
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
    session_bridge::is_real_gui_thread,
};

/// 本地两类凭据的原始密文快照；恢复时无需重新计算 Argon2，也不接触明文旧密码。
struct LocalCredentialCheckpoint {
    password_hash: Option<Zeroizing<Vec<u8>>>,
    challenge_secret: Option<Zeroizing<Vec<u8>>>,
}

/// 从本地凭据检查点推导服务侧回滚补丁（非空挑战密钥转为 `Set`，无密钥或空密钥转为 `Clear`），
/// 防止启动期 Vault 读取异常使 `ServiceHostClient` 记忆为 `Unchanged` 时在失败回滚后残留新密码。
fn checkpoint_secret_patch(
    checkpoint: &LocalCredentialCheckpoint,
) -> nndesk_infrastructure::PatchValue<String> {
    match checkpoint
        .challenge_secret
        .as_ref()
        .filter(|sec| !sec.is_empty())
    {
        Some(sec) => nndesk_infrastructure::PatchValue::Set(
            nndesk_infrastructure::encode_host_secret_b64(sec.as_slice()),
        ),
        None => nndesk_infrastructure::PatchValue::Clear,
    }
}

/// 在任何写入前读取旧凭据，读取失败即中止事务，避免无法回滚的盲写。
async fn capture_local_checkpoint(
    runtime: &DesktopRuntime,
) -> Result<LocalCredentialCheckpoint, String> {
    let password_hash = runtime
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .map_err(|err| format!("Failed to read the old unattended password hash: {err}"))?
        .map(Zeroizing::new);
    let challenge_secret = runtime
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .map_err(|err| format!("Failed to read the old unattended challenge key: {err}"))?
        .map(Zeroizing::new);
    Ok(LocalCredentialCheckpoint {
        password_hash,
        challenge_secret,
    })
}

/// 按原样恢复一个 Vault 键；None 表示该键在事务前不存在。
async fn restore_vault_value(
    runtime: &DesktopRuntime,
    key: &str,
    value: Option<&[u8]>,
) -> Result<(), String> {
    match value {
        Some(value) => runtime.vault.store_secret(key, value).await,
        None => runtime.vault.delete_secret(key).await,
    }
    .map_err(|err| err.to_string())
}

/// 尽力恢复两个本地键，即使第一项失败也继续恢复另一项，错误中明确保留恢复失败事实。
async fn restore_local_checkpoint(
    runtime: &DesktopRuntime,
    checkpoint: &LocalCredentialCheckpoint,
) -> Result<(), String> {
    let hash_result = restore_vault_value(
        runtime,
        UNATTENDED_PASSWORD_HASH_KEY,
        checkpoint
            .password_hash
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    let challenge_result = restore_vault_value(
        runtime,
        UNATTENDED_CHALLENGE_SECRET_VAULT_KEY,
        checkpoint
            .challenge_secret
            .as_ref()
            .map(|value| value.as_slice()),
    )
    .await;
    match (hash_result, challenge_result) {
        (Ok(()), Ok(())) => Ok(()),
        (hash, challenge) => {
            let mut errors = Vec::new();
            if let Err(err) = hash {
                errors.push(format!("Password hash: {err}"));
            }
            if let Err(err) = challenge {
                errors.push(format!("Challenge key: {err}"));
            }
            Err(errors.join("; "))
        }
    }
}

/// 在原始错误后追加恢复结果，绝不把恢复失败包装成成功或丢失原始原因。
fn with_restore_result(operation: &str, error: String, restore: Result<(), String>) -> String {
    match restore {
        Ok(()) => format!("{operation}: {error}"),
        Err(restore_error) => format!(
            "{operation}: {error}; restoring the old credentials failed ({restore_error}). Please retry this first and do not change other settings for now"
        ),
    }
}

/// 将偏好事务取消/回滚未完成的错误附加到持久化错误后，避免把半完成回滚吞掉。
fn append_pref_cleanup_error(operation: String, cleanup: Result<(), String>) -> String {
    match cleanup {
        Ok(()) => operation,
        Err(err) => format!(
            "{operation}; the preference transaction cancel or rollback did not finish: {err}"
        ),
    }
}

/// 在独立阻塞线程上取消偏好事务并等待结果，避免 Tokio Worker 因 `Condvar::wait` 或偏好锁竞争而停顿。
async fn cancel_preferences_fence_off_thread(
    runtime: &DesktopRuntime,
    fence: Arc<PreferencesFence>,
) -> Result<(), String> {
    let prefs = Arc::clone(&runtime.prefs);
    match tokio::task::spawn_blocking(move || prefs.cancel_preferences_fence(&fence)).await {
        Ok(result) => result,
        Err(err) => Err(format!(
            "The background task cancelling the preference transaction failed: {err}"
        )),
    }
}

/// 在正向截止时间内用偏好事务栅栏持久化鉴权模式：
/// - 超时或失败立即取消栅栏，被阻塞的阻塞线程即使稍后再获得锁也不会写盘；
/// - 若阻塞线程已先完成写盘，取消会在偏好锁内按快照回退旧文件与内存状态；
/// - 尚未过期前不发起事务，避免过期后产生任何延迟写入。
async fn persist_auth_mode_fenced(
    runtime: &DesktopRuntime,
    forward_deadline: tokio::time::Instant,
    mode: nndesk_ui::AssistAuthMode,
) -> Result<(), String> {
    if tokio::time::Instant::now() >= forward_deadline {
        return Err("Persisting the authentication mode timed out".to_owned());
    }
    let fence = runtime.prefs.begin_preferences_fence();
    let prefs_mgr = Arc::clone(&runtime.prefs);
    let fence_for_task = Arc::clone(&fence);
    let task = tokio::task::spawn_blocking(move || {
        prefs_mgr.update_ui_preferences_with_fence(&fence_for_task, |prefs| {
            prefs.assist_auth_mode = mode;
        })
    });
    match tokio::time::timeout_at(forward_deadline, task).await {
        Ok(Ok(Ok(_))) => {
            runtime.prefs.finish_preferences_fence(&fence);
            Ok(())
        }
        Ok(Ok(Err(err))) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(err, cleanup))
        }
        Ok(Err(join_err)) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(
                format!(
                    "The background task persisting the authentication mode failed: {join_err}"
                ),
                cleanup,
            ))
        }
        Err(_) => {
            let cleanup = cancel_preferences_fence_off_thread(runtime, Arc::clone(&fence)).await;
            Err(append_pref_cleanup_error(
                "Persisting the authentication mode timed out".to_owned(),
                cleanup,
            ))
        }
    }
}

/// 在偏好持久化失败后完整回退已强确认的本地凭据与服务配置；两个恢复通道独立尝试并合并错误，
/// 确保任何半完成回滚都会以显式失败文本返回 UI，而不留下凭据/服务/偏好三方分叉。
async fn rollback_committed_unattended_state(
    runtime: &DesktopRuntime,
    checkpoint: &LocalCredentialCheckpoint,
    rollback_secret: nndesk_infrastructure::PatchValue<String>,
    previous_auth_mode: nndesk_ui::AssistAuthMode,
) -> Result<(), String> {
    let local_result = restore_local_checkpoint(runtime, checkpoint).await;
    let service_result = if let Some(ref svc) = runtime.service_host {
        let rollback_patch = nndesk_infrastructure::HostServiceConfigPatch {
            unattended_secret_b64: rollback_secret,
            assist_auth_mode: Some(crate::service_host_client::map_ui_auth_mode_to_dto(
                previous_auth_mode,
            )),
            ..nndesk_infrastructure::HostServiceConfigPatch::default()
        };
        match tokio::time::timeout(Duration::from_secs(3), svc.update_config(rollback_patch)).await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("Service config rollback failed: {err}")),
            Err(_) => Err("Service config rollback timed out".to_owned()),
        }
    } else {
        Ok(())
    };
    match (local_result, service_result) {
        (Ok(()), Ok(())) => Ok(()),
        (local, service) => {
            let mut errors = Vec::new();
            if let Err(err) = local {
                errors.push(err);
            }
            if let Err(err) = service {
                errors.push(err);
            }
            Err(errors.join("; "))
        }
    }
}

impl DesktopUiBridge {
    /// 兼容旧同步调用入口；GUI 场景由带操作 ID 的新入口接收最终回执。
    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_tracked_impl(0, password)
            .map(|_| ())
    }

    /// 带操作 ID 执行密码写入/清除；全流程受 `unattended_password_lock` 串行保护，服务强确认后提交状态。
    pub(super) fn set_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, password, false)
    }

    /// 带操作 ID 清除无人值守密码，并按需在同一次事务中原子回退为仅临时验证码模式。
    pub(super) fn clear_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        self.execute_unattended_password_op(operation_id, "", fallback_to_pin_only)
    }

    /// 统一执行无人值守密码设置、清除及可选 `PinOnly` 回退：
    /// 1. 持 `unattended_password_lock` 串行保护全部 Vault、服务 IPC 与偏好读写；
    /// 2. 本地凭据先可回滚暂存，服务强确认成功后才提交偏好与运行期状态；
    /// 3. 偏好写入通过事务栅栏与 `prefs_mutation` 锁串行，超时取消后阻塞任务不得再延后落盘；
    ///    首次设置或清除回退的偏好持久化失败都会完整回退凭据与服务并向上透传错误；
    /// 4. 本地 Vault 修改由独立 Task 拥有，正向超时必须先等待该 Task settle 再恢复检查点；
    /// 5. 仅对正向操作施加 `tokio::time::timeout_at` 截止时间，回滚放在截止包裹之外，
    ///    确保任何正向超时或失败时旧状态回滚都能完整执行完毕而不会中途被丢弃。
    fn execute_unattended_password_op(
        &self,
        operation_id: u64,
        password: &str,
        fallback_to_pin_only: bool,
    ) -> Result<bool, String> {
        const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
        self.execute_unattended_password_op_with_budget(
            operation_id,
            password,
            fallback_to_pin_only,
            OPERATION_TIMEOUT,
        )
    }

    /// 带显式正向操作超时预算的无人值守密码事务执行器（供生产默认 20s 预算与超时回滚回归测试共用）。
    /// 偏好提交受事务栅栏约束，超时取消不会留下延后写盘；持久化失败会回滚凭据与服务并返回错误。
    pub fn execute_unattended_password_op_with_budget(
        &self,
        operation_id: u64,
        password: &str,
        fallback_to_pin_only: bool,
        operation_timeout: Duration,
    ) -> Result<bool, String> {
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err("The unattended password must be at least 6 characters".to_owned());
        }
        let cleared = trimmed.is_empty();
        let fallback_to_pin = cleared && fallback_to_pin_only;
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            let forward_deadline = tokio::time::Instant::now() + operation_timeout;
            let _op_guard =
                tokio::time::timeout_at(forward_deadline, rt.unattended_password_lock.lock())
                    .await
                    .map_err(|_| {
                        "The unattended password operation timed out. Please retry later".to_owned()
                    })?;
            let auto_both = !cleared && !rt.prefs.has_explicit_assist_auth_mode();
            let prev_auth_mode = rt.prefs.ui_preferences().assist_auth_mode;
            let checkpoint =
                tokio::time::timeout_at(forward_deadline, capture_local_checkpoint(&rt))
                    .await
                    .map_err(|_| {
                        "Reading the old unattended credentials timed out. Please retry later"
                            .to_owned()
                    })??;

            // 本地 Vault 修改交给独立拥有的 Task：超时只停止等待，绝不 drop 正在执行写入的 Future。
            let local_rt = Arc::clone(&rt);
            let local_password = trimmed.clone();
            let mut local_handle = tokio::spawn(async move {
                if cleared {
                    local_rt
                        .password_store
                        .clear_password()
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                        .await
                        .map_err(|err| err.to_string())?;
                } else {
                    let secret = Zeroizing::new(local_password.as_bytes().to_vec());
                    local_rt
                        .password_store
                        .set_password(&local_password)
                        .await
                        .map_err(|err| err.to_string())?;
                    local_rt
                        .vault
                        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok::<(), String>(())
            });
            let local_outcome = match tokio::time::timeout_at(forward_deadline, &mut local_handle)
                .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    // 截止外部必须先等本地任务彻底结束，再恢复旧凭据，遏制延迟 Vault 写覆盖回滚。
                    let settled = local_handle.await;
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    let error = match settled {
                        Ok(Ok(())) => "The local secure storage did not respond in time".to_owned(),
                        Ok(Err(err)) => {
                            format!(
                                "The local secure storage did not respond in time; the deferred task returned at the end: {err}"
                            )
                        }
                        Err(err) => format!(
                            "The local secure storage did not respond in time; the deferred task ended abnormally: {err}"
                        ),
                    };
                    return Err(with_restore_result(
                        "Writing local credentials timed out",
                        error,
                        restore,
                    ));
                }
            };
            match local_outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    // Task 已正常返回，其内部 Vault 写入均已 settle，可以安全恢复检查点。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result(
                        "Failed to write local credentials",
                        error,
                        restore,
                    ));
                }
                Err(join_err) => {
                    // panic/取消同样先取得 Task 最终回执，再执行回滚并显式透传任务失败。
                    let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                    return Err(with_restore_result(
                        "The local credential write task failed",
                        format!(
                            "The local secure storage task panicked or was cancelled: {join_err}"
                        ),
                        restore,
                    ));
                }
            }

            let rollback_secret = checkpoint_secret_patch(&checkpoint);
            if let Some(ref svc) = rt.service_host {
                let patch = if cleared {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
                        assist_auth_mode: fallback_to_pin
                            .then_some(nndesk_infrastructure::HostAssistAuthModeDto::PinOnly),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                } else {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Set(
                            nndesk_infrastructure::encode_host_secret_b64(trimmed.as_bytes()),
                        ),
                        assist_auth_mode: auto_both
                            .then_some(nndesk_infrastructure::HostAssistAuthModeDto::Both),
                        ..nndesk_infrastructure::HostServiceConfigPatch::default()
                    }
                };
                let service_result = tokio::time::timeout_at(
                    forward_deadline,
                    svc.update_unattended_config_strong_with_rollback(
                        patch,
                        Some(rollback_secret.clone()),
                    ),
                )
                .await;
                match service_result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            "Service confirmation failed",
                            error,
                            restore,
                        ));
                    }
                    Err(_) => {
                        // 超时会取消强确认 Future 并触发其 desired RAII 回滚，再在截止外部完整恢复本地旧值。
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            "Service confirmation timed out",
                            "The background system service did not respond in time".to_owned(),
                            restore,
                        ));
                    }
                }
            }

            // 只有本地与服务（若存在）均确认后才提交模式偏好与运行期状态；
            // 偏好落盘失败必须完整回滚凭据与服务配置，绝不留下无密码半态或首设分叉。
            if cleared {
                if fallback_to_pin {
                    if let Err(pref_err) = persist_auth_mode_fenced(
                        &rt,
                        forward_deadline,
                        nndesk_ui::AssistAuthMode::PinOnly,
                    )
                    .await
                    {
                        let rollback = rollback_committed_unattended_state(
                            &rt,
                            &checkpoint,
                            rollback_secret.clone(),
                            prev_auth_mode,
                        )
                        .await;
                        return Err(with_restore_result(
                            "Failed to fall back to temporary PIN only mode",
                            pref_err,
                            rollback,
                        ));
                    }
                    rt.host_orchestrator
                        .set_assist_auth_mode(nndesk_application::AssistAuthMode::TempPinOnly);
                }
                rt.host_orchestrator.set_unattended_secret(None);
            } else {
                if auto_both
                    && let Err(pref_err) = persist_auth_mode_fenced(
                        &rt,
                        forward_deadline,
                        nndesk_ui::AssistAuthMode::Both,
                    )
                    .await
                {
                    let rollback = rollback_committed_unattended_state(
                        &rt,
                        &checkpoint,
                        rollback_secret.clone(),
                        prev_auth_mode,
                    )
                    .await;
                    return Err(with_restore_result(
                        "Failed to persist the Both authentication mode after setting the unattended password for the first time",
                        pref_err,
                        rollback,
                    ));
                }
                rt.host_orchestrator
                    .set_unattended_secret(Some(trimmed.as_bytes().to_vec()));
                if auto_both {
                    rt.host_orchestrator
                        .set_assist_auth_mode(nndesk_application::AssistAuthMode::Both);
                }
            }
            Ok(())
        };
        if is_real_gui_thread() {
            let rt_notify = Arc::clone(&self.runtime);
            self.runtime.runtime_handle.spawn(async move {
                let result = fut.await;
                if let Err(err) = &result {
                    warn!("Failed to save the unattended password in the background: {err}");
                }
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result,
                    });
                let _ = rt_notify
                    .window_cmd_tx
                    .send(WindowCommand::RefreshConsoleSnapshots);
            });
            Ok(false)
        } else {
            let result = await_off_gui(
                &self.runtime.runtime_handle,
                operation_timeout + Duration::from_secs(5),
                fut,
            );
            if operation_id != 0 {
                let _ = self
                    .runtime
                    .window_cmd_tx
                    .send(WindowCommand::UnattendedPasswordResult {
                        operation_id,
                        cleared,
                        result: result.clone(),
                    });
            }
            result.map(|_| true)
        }
    }

    /// 返回本机当前是否已配置无人值守访问密码：委派模式优先读取系统服务快照确认位，否则回退本地编排器密钥状态。
    pub(super) fn unattended_password_configured_impl(&self) -> bool {
        if let Some(ref svc) = self.runtime.service_host
            && let Some(configured) = svc.snapshot().unattended_password_configured
        {
            return configured;
        }
        self.runtime.host_orchestrator.has_unattended_secret()
    }
}
