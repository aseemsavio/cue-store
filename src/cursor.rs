use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::ApiError;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut k = if key.len() > BLOCK {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    k.resize(BLOCK, 0);
    let mut ipad = vec![0x36u8; BLOCK];
    let mut opad = vec![0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    outer.finalize().to_vec()
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Encode an opaque, tamper-evident cursor: base64url(json).base64url(HMAC-SHA256).
pub fn encode(secret: &str, payload: &Value) -> String {
    let raw = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    let body = URL_SAFE_NO_PAD.encode(raw);
    let mac = hmac_sha256(secret.as_bytes(), body.as_bytes());
    format!("{}.{}", body, URL_SAFE_NO_PAD.encode(mac))
}

/// Verify HMAC and decode cursor payload. Invalid/tampered cursors return 400.
pub fn decode(secret: &str, cursor: &str) -> Result<Value, ApiError> {
    let mut parts = cursor.split('.');
    let (Some(body), Some(mac_b64), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ApiError::validation("invalid cursor"));
    };
    if body.is_empty() || body.len() > 2048 {
        return Err(ApiError::validation("invalid cursor"));
    }
    let expected = hmac_sha256(secret.as_bytes(), body.as_bytes());
    let got = URL_SAFE_NO_PAD
        .decode(mac_b64)
        .map_err(|_| ApiError::validation("invalid cursor"))?;
    if !eq_ct(&expected, &got) {
        return Err(ApiError::validation("invalid cursor"));
    }
    let raw = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| ApiError::validation("invalid cursor"))?;
    serde_json::from_slice(&raw).map_err(|_| ApiError::validation("invalid cursor"))
}

/// Decode a cursor and enforce that it was issued for the same filter binding.
/// Legacy v1 cursors without a binding remain readable.
pub fn offset_from_cursor_bound(
    secret: &str,
    cursor: Option<&str>,
    binding: &str,
) -> Result<usize, ApiError> {
    match cursor {
        None => Ok(0),
        Some(c) if c.trim().is_empty() => Ok(0),
        Some(c) => {
            let v = decode(secret, c.trim())?;
            if let Some(f) = v.get("f").and_then(|x| x.as_str()) {
                if f != binding {
                    return Err(ApiError::validation(
                        "cursor does not match the current filters",
                    ));
                }
            }
            let off = v
                .get("o")
                .and_then(|x| x.as_u64())
                .ok_or_else(|| ApiError::validation("invalid cursor"))?;
            Ok(off as usize)
        }
    }
}

pub fn cursor_for_offset_bound(secret: &str, offset: usize, binding: &str) -> String {
    encode(
        secret,
        &serde_json::json!({"o": offset, "v": 2, "f": binding}),
    )
}

/// Stable request hash used by idempotency keys: SHA-256 over method, path and raw body.
#[cfg(test)]
pub fn request_hash(method: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(method.as_bytes());
    h.update(b"\n");
    h.update(path.as_bytes());
    h.update(b"\n");
    h.update(body);
    h.finalize().to_vec()
}

/// Deterministic semantic hash for request bodies: canonical JSON if parseable,
/// otherwise raw bytes. Used so reordered object keys replay consistently.
pub fn body_hash(body: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    match serde_json::from_slice::<Value>(body) {
        Ok(v) => {
            let canon = canonical_json(&v);
            h.update(canon.as_bytes());
        }
        Err(_) => h.update(body),
    }
    h.finalize().to_vec()
}

fn canonical_json(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(&m[*k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical_json).collect::<Vec<_>>().join(",")
        ),
        _ => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cursor_roundtrip_and_tamper_rejected() {
        let secret = "unit-test-cursor-secret-long";
        let c = encode(secret, &json!({"o": 42, "v": 1}));
        let decoded = decode(secret, &c).unwrap();
        assert_eq!(decoded["o"], 42);
        assert!(decode("other-secret", &c).is_err());
        let mut tampered = c.clone();
        tampered.push('x');
        assert!(decode(secret, &tampered).is_err());
        assert!(decode(secret, "not-a-cursor").is_err());
    }

    #[test]
    fn hmac_matches_rfc4231_vector() {
        // RFC 4231 test case 1
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn request_hash_is_stable_and_body_hash_key_order_independent() {
        let a = request_hash("POST", "/v1/memories", b"{\"a\":1,\"b\":2}");
        let b = request_hash("POST", "/v1/memories", b"{\"b\":2,\"a\":1}");
        let c = body_hash(b"{\"a\":1,\"b\":2}");
        let d = body_hash(b"{\"b\":2,\"a\":1}");
        assert_eq!(c, d);
        assert_ne!(a, b);
        assert_eq!(
            request_hash("POST", "/x", b"z"),
            request_hash("POST", "/x", b"z")
        );
    }
}
