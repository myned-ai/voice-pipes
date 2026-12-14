//! Constant-time HMAC-SHA1 (for Twilio `X-Twilio-Signature`) and HMAC-SHA256
//! (for single-use stream tokens). The hashes come from the `RustCrypto`
//! `sha1` and `sha2` crates; the HMAC construction (RFC 2104) is written out
//! here because the `hmac` crate in the tree is a `digest 0.11` build that the
//! workspace's `sha2 0.10` cannot feed.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use sha1::Sha1;
use sha2::{Digest, Sha256};

/// Constant-time byte slice equality (prevents timing side-channels).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// SHA-1, for Twilio's legacy `X-Twilio-Signature` HMAC-SHA1 only. The
/// `RustCrypto` `sha1` crate, already in the dependency tree through the
/// WebSocket handshake, rather than a hand-written compression function.
fn sha1(data: &[u8]) -> [u8; 20] {
    Sha1::digest(data).into()
}

/// RFC 2104 HMAC-SHA1.
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = sha1(key);
        if let Some(dst) = k_block.get_mut(..20) {
            dst.copy_from_slice(&hashed);
        }
    } else if let Some(dst) = k_block.get_mut(..key.len()) {
        dst.copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5Cu8; BLOCK];
    for i in 0..BLOCK {
        if let (Some(k), Some(ip), Some(op)) = (k_block.get(i), ipad.get_mut(i), opad.get_mut(i)) {
            *ip ^= *k;
            *op ^= *k;
        }
    }

    let mut inner = Vec::with_capacity(BLOCK + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let inner_hash = sha1(&inner);

    let mut outer = Vec::with_capacity(BLOCK + 20);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        if let Some(dst) = k_block.get_mut(..32) {
            dst.copy_from_slice(&hashed);
        }
    } else if let Some(dst) = k_block.get_mut(..key.len()) {
        dst.copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5Cu8; BLOCK];
    for i in 0..BLOCK {
        if let (Some(k), Some(ip), Some(op)) = (k_block.get(i), ipad.get_mut(i), opad.get_mut(i)) {
            *ip ^= *k;
            *op ^= *k;
        }
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let digest = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Derive a domain-separated 32-byte stream-token signing key from a secret.
pub fn derive_stream_key(secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"voice-pipes-twilio-stream-token-v1:");
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Compute Twilio's `X-Twilio-Signature` (Base64-encoded HMAC-SHA1 over
/// `canonical_url` concatenated with lexicographically sorted `key + value` pairs).
pub fn compute_twilio_signature(
    auth_token: &str,
    canonical_url: &str,
    params: &std::collections::HashMap<String, String>,
) -> String {
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort();

    let mut payload = String::from(canonical_url);
    for k in keys {
        payload.push_str(k);
        if let Some(v) = params.get(k) {
            payload.push_str(v);
        }
    }
    let mac = hmac_sha1(auth_token.as_bytes(), payload.as_bytes());
    STANDARD.encode(mac)
}

/// Verify Twilio's `X-Twilio-Signature` header in constant time.
pub fn verify_twilio_signature(
    auth_token: &str,
    canonical_url: &str,
    params: &std::collections::HashMap<String, String>,
    provided_signature: &str,
) -> bool {
    let expected = compute_twilio_signature(auth_token, canonical_url, params);
    ct_eq(expected.as_bytes(), provided_signature.trim().as_bytes())
}

/// Encode bytes as URL-safe base64 without padding.
pub fn b64url_encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Decode URL-safe base64 without padding.
pub fn b64url_decode(encoded: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(encoded.as_bytes()).ok()
}

#[cfg(test)]
#[path = "tests/crypto.rs"]
mod tests;
