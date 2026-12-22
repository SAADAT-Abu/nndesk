//! Ed25519 更新签名信封解析与严格验签（复刻 GMark `SignedEnvelopeV1` 协议契约）。
//!
//! 设计约束：
//! - 严禁对 JSON 重新序列化后再验签，必须直接对 `payload` Base64 解码出的原始字节执行 `verify_strict`；
//! - 对信封和载荷实施严格字节上限，防止异常响应导致内存膨胀。
//!
//! @author kongweiguang

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::InfraError;

/// 签名信封外层 JSON 最大允许字节数（256 KiB）。
pub const MAX_ENVELOPE_BYTES: usize = 256 * 1024;
/// 签名载荷解码后最大允许字节数（128 KiB）。
pub const MAX_PAYLOAD_BYTES: usize = 128 * 1024;

/// 更新清单签名信封（v1）：以 Base64 承载原始清单字节与 64 字节 Ed25519 签名。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedEnvelopeV1 {
    pub schema_version: u8,
    pub algorithm: String,
    pub payload: String,
    pub signature: String,
}

/// 通过 Ed25519 严格验签的信封结果，完整保留原始签名载荷字节供后续清单解析。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedEnvelope {
    pub raw_envelope: Arc<[u8]>,
    pub raw_payload: Arc<[u8]>,
}

/// 将 Base64 编码的 32 字节 Ed25519 公钥解析为强类型 `VerifyingKey`。
pub fn verifying_key_from_base64(encoded: &str) -> Result<VerifyingKey, InfraError> {
    let trimmed = encoded.trim();
    let bytes = STANDARD
        .decode(trimmed)
        .map_err(|error| InfraError::Update {
            reason: format!("Invalid update public key Base64 encoding: {error}"),
        })?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|raw: Vec<u8>| InfraError::Update {
            reason: format!(
                "The Ed25519 update public key must be 32 bytes, actual {} bytes",
                raw.len()
            ),
        })?;
    VerifyingKey::from_bytes(&bytes).map_err(|error| InfraError::Update {
        reason: format!("Invalid Ed25519 update public key format: {error}"),
    })
}

/// 解析并严格验证 `SignedEnvelopeV1` 的 Ed25519 签名，拒绝未知字段、非 Ed25519 算法与超限载荷。
pub fn parse_and_verify_envelope(
    envelope_bytes: &[u8],
    key: &VerifyingKey,
) -> Result<VerifiedEnvelope, InfraError> {
    if envelope_bytes.is_empty() {
        return Err(InfraError::Update {
            reason: "The update signature envelope is empty".to_owned(),
        });
    }
    if envelope_bytes.len() > MAX_ENVELOPE_BYTES {
        return Err(InfraError::Update {
            reason: format!(
                "The update signature envelope exceeds the safety limit ({MAX_ENVELOPE_BYTES} bytes)"
            ),
        });
    }

    let envelope: SignedEnvelopeV1 =
        serde_json::from_slice(envelope_bytes).map_err(|error| InfraError::Update {
            reason: format!("Failed to parse the update signature envelope JSON: {error}"),
        })?;
    if envelope.schema_version != 1 {
        return Err(InfraError::Update {
            reason: format!(
                "Unsupported update signature envelope version: v{}",
                envelope.schema_version
            ),
        });
    }
    if envelope.algorithm != "Ed25519" {
        return Err(InfraError::Update {
            reason: format!(
                "Unsupported update signature algorithm: {}",
                envelope.algorithm
            ),
        });
    }

    let payload = STANDARD
        .decode(envelope.payload)
        .map_err(|error| InfraError::Update {
            reason: format!("Failed to decode the update manifest payload Base64: {error}"),
        })?;
    if payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES {
        return Err(InfraError::Update {
            reason: format!(
                "Abnormal update manifest payload length (allowed 1..={MAX_PAYLOAD_BYTES} bytes)"
            ),
        });
    }

    let sig_bytes = STANDARD
        .decode(envelope.signature)
        .map_err(|error| InfraError::Update {
            reason: format!("Failed to decode the update manifest signature Base64: {error}"),
        })?;
    let signature = Signature::from_slice(&sig_bytes).map_err(|error| InfraError::Update {
        reason: format!("Invalid Ed25519 signature bytes: {error}"),
    })?;

    key.verify_strict(&payload, &signature)
        .map_err(|_| InfraError::Update {
            reason: "The update manifest Ed25519 signature verification failed; untrusted release metadata was rejected".to_owned(),
        })?;

    Ok(VerifiedEnvelope {
        raw_envelope: Arc::from(envelope_bytes.to_vec()),
        raw_payload: Arc::from(payload),
    })
}
