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
    runtime::{DesktopRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, WindowCommand},
    session_bridge::is_real_gui_thread,
};

/// 本地两类凭据的原始密文快照；恢复时无需重新计算 Argon2，也不接触明文旧密码。
struct LocalCredentialCheckpoint {
    password_hash: Option<Zeroizing<Vec<u8>>>,
    challenge_secret: Option<Zeroizing<Vec<u8>>>,
}

/// 在任何写入前读取旧凭据，读取失败即中止事务，避免无法回滚的盲写。
async fn capture_local_checkpoint(
    runtime: &DesktopRuntime,
) -> Result<LocalCredentialCheckpoint, String> {
    let password_hash = runtime
        .vault
        .load_secret(UNATTENDED_PASSWORD_HASH_KEY)
        .await
        .map_err(|err| format!("读取旧无人值守密码哈希失败：{err}"))?
        .map(Zeroizing::new);
    let challenge_secret = runtime
        .vault
        .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
        .await
        .map_err(|err| format!("读取旧无人值守挑战密钥失败：{err}"))?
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
                errors.push(format!("密码哈希：{err}"));
            }
            if let Err(err) = challenge {
                errors.push(format!("挑战密钥：{err}"));
            }
            Err(errors.join("；"))
        }
    }
}

/// 在原始错误后追加恢复结果，绝不把恢复失败包装成成功或丢失原始原因。
fn with_restore_result(operation: &str, error: String, restore: Result<(), String>) -> String {
    match restore {
        Ok(()) => format!("{operation}：{error}"),
        Err(restore_error) => format!(
            "{operation}：{error}；旧凭据恢复也失败（{restore_error}），请勿重试以外的其他设置"
        ),
    }
}

impl DesktopUiBridge {
    /// 兼容旧同步调用入口；GUI 场景由带操作 ID 的新入口接收最终回执。
    pub(super) fn set_unattended_password_impl(&self, password: &str) -> Result<(), String> {
        self.set_unattended_password_tracked_impl(0, password)
            .map(|_| ())
    }

    /// 带操作 ID 执行密码写入/清除；本地先可回滚暂存，服务强确认成功后才提交运行时状态。
    pub(super) fn set_unattended_password_tracked_impl(
        &self,
        operation_id: u64,
        password: &str,
    ) -> Result<bool, String> {
        const OPERATION_TIMEOUT: Duration = Duration::from_secs(20);
        let trimmed = password.trim().to_owned();
        if !trimmed.is_empty() && trimmed.chars().count() < 6 {
            return Err("无人值守访问密码长度至少需要 6 位".to_owned());
        }
        let cleared = trimmed.is_empty();
        let auto_both = !cleared && !self.runtime.prefs.has_explicit_ui_preferences();
        let rt = Arc::clone(&self.runtime);
        let fut = async move {
            let checkpoint = capture_local_checkpoint(&rt).await?;
            let local_result: Result<(), String> = async {
                if cleared {
                    rt.password_store
                        .clear_password()
                        .await
                        .map_err(|err| err.to_string())?;
                    rt.vault
                        .delete_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
                        .await
                        .map_err(|err| err.to_string())?;
                } else {
                    let secret = Zeroizing::new(trimmed.as_bytes().to_vec());
                    rt.password_store
                        .set_password(&trimmed)
                        .await
                        .map_err(|err| err.to_string())?;
                    rt.vault
                        .store_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY, secret.as_slice())
                        .await
                        .map_err(|err| err.to_string())?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = local_result {
                let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                return Err(with_restore_result("本地凭据写入失败", error, restore));
            }

            if let Some(ref svc) = rt.service_host {
                let patch = if cleared {
                    nndesk_infrastructure::HostServiceConfigPatch {
                        unattended_secret_b64: nndesk_infrastructure::PatchValue::Clear,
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
                let service_result = tokio::time::timeout(
                    OPERATION_TIMEOUT,
                    svc.update_unattended_config_strong(patch),
                )
                .await;
                match service_result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result("服务确认失败", error, restore));
                    }
                    Err(_) => {
                        // 超时会取消强确认 Future 并触发其 desired RAII 回滚，再恢复本地旧值。
                        let restore = restore_local_checkpoint(&rt, &checkpoint).await;
                        return Err(with_restore_result(
                            "服务确认超时",
                            "请保留输入后重试".to_owned(),
                            restore,
                        ));
                    }
                }
            }

            // 只有本地与服务（若存在）均确认后才执行无失败分支的运行时提交。
            if cleared {
                rt.host_orchestrator.set_unattended_secret(None);
            } else {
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
                    warn!("后台保存无人值守密码失败：{err}");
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
            let result = await_off_gui(&self.runtime.runtime_handle, OPERATION_TIMEOUT, fut);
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
}
