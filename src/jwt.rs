use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct JwtKey {
    pub kid: String,
    signing: SigningKey,
}

#[derive(Debug, Clone)]
pub struct JwtKeys {
    keys: Vec<JwtKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwtError {
    Malformed,
    UnsupportedAlg,
    UnknownKid,
    BadSignature,
    InvalidClaims(String),
}

impl std::fmt::Display for JwtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JwtError::Malformed => write!(f, "malformed token"),
            JwtError::UnsupportedAlg => write!(f, "unsupported alg"),
            JwtError::UnknownKid => write!(f, "unknown kid"),
            JwtError::BadSignature => write!(f, "bad signature"),
            JwtError::InvalidClaims(m) => write!(f, "invalid claims: {m}"),
        }
    }
}

impl JwtKeys {
    /// Parse `JWT_KEYS` (JSON array of `{kid, private_key_pkcs8_pem}`). First key signs,
    /// all keys verify. In dev an ephemeral key is generated when absent.
    pub fn from_json(raw: Option<&str>, allow_ephemeral: bool) -> Result<Self, String> {
        if let Some(raw) = raw.filter(|s| !s.trim().is_empty()) {
            let arr: Vec<Value> = serde_json::from_str(raw)
                .map_err(|e| format!("JWT_KEYS must be a JSON array: {e}"))?;
            if arr.is_empty() {
                return Err("JWT_KEYS must contain at least one key".into());
            }
            let mut keys = Vec::new();
            for (i, item) in arr.iter().enumerate() {
                let kid = item
                    .get("kid")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("JWT_KEYS[{i}].kid is required"))?;
                let pem = item
                    .get("private_key_pkcs8_pem")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("JWT_KEYS[{i}].private_key_pkcs8_pem is required"))?;
                let signing = SigningKey::from_pkcs8_pem(pem)
                    .map_err(|e| format!("JWT_KEYS[{i}] invalid PKCS#8 Ed25519 key: {e}"))?;
                if keys.iter().any(|k: &JwtKey| k.kid == kid) {
                    return Err(format!("JWT_KEYS has duplicate kid '{kid}'"));
                }
                keys.push(JwtKey { kid, signing });
            }
            return Ok(Self { keys });
        }
        if allow_ephemeral {
            use rand::RngCore;
            let mut seed = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut seed);
            let signing = SigningKey::from_bytes(&seed);
            return Ok(Self {
                keys: vec![JwtKey {
                    kid: "dev-ephemeral".to_string(),
                    signing,
                }],
            });
        }
        Err("JWT_KEYS is required".into())
    }

    pub fn sign(&self, claims: &Value) -> Result<String, JwtError> {
        let key = self.keys.first().ok_or(JwtError::Malformed)?;
        let header = json!({"alg": "EdDSA", "typ": "JWT", "kid": key.kid});
        let h =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).map_err(|_| JwtError::Malformed)?);
        let p =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).map_err(|_| JwtError::Malformed)?);
        let signing_input = format!("{h}.{p}");
        let sig: Signature = key.signing.sign(signing_input.as_bytes());
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        ))
    }

    pub fn jwks(&self) -> Value {
        let keys: Vec<Value> = self
            .keys
            .iter()
            .map(|k| {
                let vk: VerifyingKey = k.signing.verifying_key();
                json!({
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "x": URL_SAFE_NO_PAD.encode(vk.to_bytes()),
                    "kid": k.kid,
                    "alg": "EdDSA",
                    "use": "sig"
                })
            })
            .collect();
        json!({"keys": keys})
    }

    /// Verify signature, alg allowlist, kid, issuer, audience, exp/nbf with 60s leeway.
    pub fn verify(
        &self,
        token: &str,
        expected_iss: &str,
        expected_aud: &str,
    ) -> Result<Value, JwtError> {
        let mut parts = token.split('.');
        let (h_b64, p_b64, s_b64) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(a), Some(b), Some(c), None) => (a, b, c),
            _ => return Err(JwtError::Malformed),
        };
        let header_bytes = URL_SAFE_NO_PAD
            .decode(h_b64)
            .map_err(|_| JwtError::Malformed)?;
        let header: Value =
            serde_json::from_slice(&header_bytes).map_err(|_| JwtError::Malformed)?;
        if header.get("alg").and_then(|v| v.as_str()) != Some("EdDSA") {
            return Err(JwtError::UnsupportedAlg);
        }
        let kid = header
            .get("kid")
            .and_then(|v| v.as_str())
            .ok_or(JwtError::UnknownKid)?;
        let key = self
            .keys
            .iter()
            .find(|k| k.kid == kid)
            .ok_or(JwtError::UnknownKid)?;
        let sig_bytes = URL_SAFE_NO_PAD
            .decode(s_b64)
            .map_err(|_| JwtError::Malformed)?;
        let sig_arr: [u8; 64] = sig_bytes
            .as_slice()
            .try_into()
            .map_err(|_| JwtError::Malformed)?;
        let sig = Signature::from_bytes(&sig_arr);
        let signing_input = format!("{h_b64}.{p_b64}");
        key.signing
            .verifying_key()
            .verify_strict(signing_input.as_bytes(), &sig)
            .map_err(|_| JwtError::BadSignature)?;
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(p_b64)
            .map_err(|_| JwtError::Malformed)?;
        let claims: Value =
            serde_json::from_slice(&payload_bytes).map_err(|_| JwtError::Malformed)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let exp = claims
            .get("exp")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| JwtError::InvalidClaims("exp is required".into()))?;
        if now > exp + 60 {
            return Err(JwtError::InvalidClaims("token expired".into()));
        }
        if let Some(nbf) = claims.get("nbf").and_then(|v| v.as_i64()) {
            if now + 60 < nbf {
                return Err(JwtError::InvalidClaims("token not yet valid".into()));
            }
        }
        let iss = claims.get("iss").and_then(|v| v.as_str()).unwrap_or("");
        if iss != expected_iss {
            return Err(JwtError::InvalidClaims("issuer mismatch".into()));
        }
        let aud_ok = match claims.get("aud") {
            Some(Value::String(s)) => s == expected_aud,
            Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(expected_aud)),
            _ => false,
        };
        if !aud_ok {
            return Err(JwtError::InvalidClaims("audience mismatch".into()));
        }
        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> JwtKeys {
        JwtKeys::from_json(None, true).expect("ephemeral keys")
    }

    #[test]
    fn sign_verify_roundtrip_and_jwks() {
        let k = keys();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let tok = k
            .sign(&json!({"sub":"u1","iss":"https://cue.example","aud":"cue-store-api","exp": now + 60, "nbf": now}))
            .unwrap();
        assert_eq!(tok.split('.').count(), 3);
        let claims = k
            .verify(&tok, "https://cue.example", "cue-store-api")
            .unwrap();
        assert_eq!(claims["sub"], "u1");
        let jwks = k.jwks();
        assert_eq!(jwks["keys"][0]["kty"], "OKP");
        assert_eq!(jwks["keys"][0]["alg"], "EdDSA");
        assert_eq!(jwks["keys"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn wrong_aud_iss_and_expiry_rejected() {
        let k = keys();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let tok = k
            .sign(&json!({"sub":"u1","iss":"a","aud":"b","exp": now + 60}))
            .unwrap();
        assert!(k.verify(&tok, "x", "b").is_err());
        assert!(k.verify(&tok, "a", "x").is_err());
        let expired = k
            .sign(&json!({"sub":"u1","iss":"a","aud":"b","exp": now - 120}))
            .unwrap();
        assert!(k.verify(&expired, "a", "b").is_err());
        let nbf_future = k
            .sign(&json!({"sub":"u1","iss":"a","aud":"b","exp": now + 600, "nbf": now + 120}))
            .unwrap();
        assert!(k.verify(&nbf_future, "a", "b").is_err());
    }

    #[test]
    fn tamper_and_unknown_kid_rejected() {
        let k = keys();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let tok = k
            .sign(&json!({"sub":"u1","iss":"a","aud":"b","exp": now + 60}))
            .unwrap();
        let mut parts: Vec<&str> = tok.split('.').collect();
        let tampered_payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"admin","iss":"a","aud":"b"}"#);
        parts[1] = &tampered_payload;
        let bad = parts.join(".");
        assert_eq!(k.verify(&bad, "a", "b"), Err(JwtError::BadSignature));
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","kid":"dev-ephemeral"}"#);
        let none_tok = format!(
            "{}.{}.{}",
            header,
            URL_SAFE_NO_PAD.encode(b"{}"),
            URL_SAFE_NO_PAD.encode([0u8; 64])
        );
        assert_eq!(k.verify(&none_tok, "a", "b"), Err(JwtError::UnsupportedAlg));
    }

    #[test]
    fn multiple_keys_verify_but_first_signs() {
        // Generate two PKCS#8 PEM keys by writing a minimal DER encoder via ed25519-dalek.
        use ed25519_dalek::pkcs8::EncodePrivateKey;
        let mut seed = [7u8; 32];
        let k1 = SigningKey::from_bytes(&seed);
        seed[0] = 9;
        let k2 = SigningKey::from_bytes(&seed);
        let pem1 = k1
            .to_pkcs8_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
            .unwrap()
            .to_string();
        let pem2 = k2
            .to_pkcs8_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
            .unwrap()
            .to_string();
        let raw = serde_json::to_string(&json!([
            {"kid":"old","private_key_pkcs8_pem": pem1},
            {"kid":"new","private_key_pkcs8_pem": pem2}
        ]))
        .unwrap();
        let keys = JwtKeys::from_json(Some(&raw), false).unwrap();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let tok = keys
            .sign(&json!({"sub":"u","iss":"a","aud":"b","exp":now+60}))
            .unwrap();
        let header = URL_SAFE_NO_PAD
            .decode(tok.split('.').next().unwrap())
            .unwrap();
        let hv: Value = serde_json::from_slice(&header).unwrap();
        assert_eq!(hv["kid"], "old");
        assert!(keys.verify(&tok, "a", "b").is_ok());
        // A token signed by the second key still verifies (rotation).
        let tok2 = {
            let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT","kid":"new"}"#);
            let p = URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&json!({"sub":"u","iss":"a","aud":"b","exp":now+60})).unwrap(),
            );
            let msg = format!("{h}.{p}");
            let sig = k2.sign(msg.as_bytes());
            format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
        };
        assert!(keys.verify(&tok2, "a", "b").is_ok());
    }

    #[test]
    fn invalid_key_json_rejected() {
        assert!(JwtKeys::from_json(Some("not json"), false).is_err());
        assert!(JwtKeys::from_json(Some("[]"), false).is_err());
        assert!(JwtKeys::from_json(
            Some(r#"[{"kid":"x","private_key_pkcs8_pem":"bad"}]"#),
            false
        )
        .is_err());
        assert!(JwtKeys::from_json(None, false).is_err());
        assert!(JwtKeys::from_json(None, true).is_ok());
    }
}
