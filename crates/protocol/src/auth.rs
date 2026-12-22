//! Pure function computing the challenge-response authentication proof digest (moved down from
//! `nndesk-application` so desktop, mobile and browser WASM viewers share it).
//!
//! @author kongweiguang

/// Computes the challenge-response BLAKE3 proof digest, so the PIN or unattended credential never
/// crosses the wire in plaintext.
///
/// Design: living in the protocol layer lets browser/mobile builds without `tokio` reuse the same
/// algorithm, so no platform writes its own copy and authentication cannot drift;
/// Constraint: the domain separation prefix `nndesk-auth-v1:` and the field order are part of the
/// wire contract and must never change.
pub fn compute_auth_proof_digest(
    server_nonce: &[u8; 32],
    client_nonce: &[u8; 16],
    credential: &[u8],
) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk-auth-v1:");
    hasher.update(server_nonce);
    hasher.update(client_nonce);
    hasher.update(credential);
    hasher.finalize().as_bytes().to_vec()
}
