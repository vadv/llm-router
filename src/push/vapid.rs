//! RFC 8292 VAPID: one long-lived P-256 keypair per router, a short-lived
//! ES256 JWT per push request. The key pair lives in `data_dir/vapid.json`
//! (PKCS#8, mode 0600) because every browser subscription is bound to its
//! public half: losing it orphans every subscription, so a damaged file is a
//! loud error, never a silent rotation.

use ring::signature::KeyPair;
use ring::{rand, signature};
use serde::{Deserialize, Serialize};

use super::b64;

#[derive(Debug)]
pub struct VapidError(pub String);

impl std::fmt::Display for VapidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "vapid: {}", self.0)
    }
}

impl std::error::Error for VapidError {}

pub struct VapidKeys {
    /// PKCS#8 document for the ECDSA P-256 signing key.
    pkcs8: Vec<u8>,
    /// Uncompressed P-256 point (65 bytes) — the `k` parameter of the
    /// `Authorization` header.
    public: [u8; 65],
    /// The `sub` claim: a contact, as RFC 8292 asks for.
    subject: String,
}

#[derive(Serialize, Deserialize)]
struct StoredKeys {
    pkcs8_base64: String,
    public_base64: String,
}

impl VapidKeys {
    pub fn generate(subject: String) -> Result<Self, VapidError> {
        let rng = rand::SystemRandom::new();
        let doc = signature::EcdsaKeyPair::generate_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &rng,
        )
        .map_err(|_| VapidError("cannot generate a VAPID key pair".into()))?;
        Self::from_pkcs8(doc.as_ref().to_vec(), subject)
    }

    pub fn from_pkcs8(pkcs8: Vec<u8>, subject: String) -> Result<Self, VapidError> {
        let rng = rand::SystemRandom::new();
        let pair = signature::EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &pkcs8,
            &rng,
        )
        .map_err(|e| VapidError(format!("bad VAPID key file: {e}")))?;
        let spki = pair.public_key().as_ref();
        // SPKI = algorithm id || BIT STRING of the uncompressed point.
        let public: [u8; 65] = spki
            .get(spki.len().saturating_sub(65)..)
            .filter(|p| p[0] == 0x04)
            .and_then(|p| p.try_into().ok())
            .ok_or_else(|| VapidError("cannot read the public point out of the key".into()))?;
        Ok(VapidKeys {
            pkcs8,
            public,
            subject,
        })
    }

    /// Load from `data_dir/vapid.json`, creating it on first start.
    pub fn load_or_create(path: &std::path::Path, subject: String) -> Result<Self, VapidError> {
        if let Ok(text) = std::fs::read_to_string(path) {
            let stored: StoredKeys = serde_json::from_str(&text)
                .map_err(|e| VapidError(format!("{} is damaged: {e}", path.display())))?;
            let pkcs8 = b64::decode(&stored.pkcs8_base64)
                .map_err(|e| VapidError(format!("{}: {e}", path.display())))?;
            return Self::from_pkcs8(pkcs8, subject);
        }
        let keys = Self::generate(subject)?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = serde_json::to_string(&StoredKeys {
            pkcs8_base64: b64::encode(&keys.pkcs8),
            public_base64: b64::encode(&keys.public),
        })
        .map_err(|e| VapidError(format!("cannot serialize the key: {e}")))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| VapidError(format!("{}: {e}", tmp.display())))?;
        set_private(&tmp);
        std::fs::rename(&tmp, path).map_err(|e| VapidError(format!("{}: {e}", path.display())))?;
        Ok(keys)
    }

    /// base64url of the uncompressed point — what the dashboard hands to
    /// `pushManager.subscribe`.
    pub fn public_b64(&self) -> String {
        b64::encode(&self.public)
    }

    /// The `Authorization: vapid t=<jwt>, k=<key>` token for one request.
    /// `aud` is the exact origin of the endpoint (RFC 8292), `exp` stays
    /// well under the 24 h Apple allows.
    pub fn authorization(
        &self,
        endpoint_origin: &str,
        now_unix: i64,
    ) -> Result<String, VapidError> {
        let header = r#"{"typ":"JWT","alg":"ES256"}"#;
        let claims = serde_json::json!({
            "aud": endpoint_origin,
            "exp": now_unix + 12 * 3600,
            "sub": self.subject,
        });
        let signing_input = format!(
            "{}.{}",
            b64::encode(header.as_bytes()),
            b64::encode(claims.to_string().as_bytes())
        );
        let rng = rand::SystemRandom::new();
        let pair = signature::EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &self.pkcs8,
            &rng,
        )
        .map_err(|e| VapidError(format!("key unusable: {e}")))?;
        let der = pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| VapidError("signing failed".into()))?;
        let raw = der_to_raw(der.as_ref())
            .ok_or_else(|| VapidError("unexpected ECDSA signature shape".into()))?;
        Ok(format!(
            "vapid t={}.{}, k={}",
            signing_input,
            b64::encode(&raw),
            self.public_b64()
        ))
    }
}

#[cfg(unix)]
fn set_private(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private(_path: &std::path::Path) {}

/// ring signs with ASN.1 DER; a JWT needs the raw 64-byte `R || S`, each
/// half left-padded to 32 bytes.
fn der_to_raw(der: &[u8]) -> Option<[u8; 64]> {
    if der.first()? != &0x30 {
        return None;
    }
    // One length byte suffices: an ECDSA P-256 signature is below 128 bytes.
    let mut pos = 2;
    let mut out = [0u8; 64];
    let (left, right) = out.split_at_mut(32);
    for half in [left, right] {
        if der.get(pos)? != &0x02 {
            return None;
        }
        let len = *der.get(pos + 1)? as usize;
        pos += 2;
        let int = der.get(pos..pos + len)?;
        pos += len;
        // DER adds one zero byte to keep the integer positive; the raw form
        // pads what is left on the left to 32 bytes.
        let int = int.strip_prefix(&[0u8]).unwrap_or(int);
        if int.is_empty() || int.len() > 32 {
            return None;
        }
        half[32 - int.len()..].copy_from_slice(int);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The inverse of `der_to_raw`, so the test verifies with ring's own
    /// ASN.1 verifier.
    fn raw_to_der(raw: &[u8]) -> Vec<u8> {
        fn int(half: &[u8]) -> Vec<u8> {
            let start = half.iter().position(|&b| b != 0).unwrap_or(31);
            let trimmed = &half[start..];
            let mut v = Vec::new();
            v.push(0x02);
            if trimmed[0] & 0x80 != 0 {
                v.push((trimmed.len() + 1) as u8);
                v.push(0);
            } else {
                v.push(trimmed.len() as u8);
            }
            v.extend_from_slice(trimmed);
            v
        }
        let mut body = int(&raw[..32]);
        body.extend_from_slice(&int(&raw[32..]));
        let mut out = vec![0x30, body.len() as u8];
        out.extend_from_slice(&body);
        out
    }
    #[test]
    fn a_generated_key_signs_a_jwt_verifiable_with_its_public_half() {
        let keys = VapidKeys::generate("mailto:test@example".into()).unwrap();
        let auth = keys
            .authorization("https://web.push.apple.com", 1_700_000_000)
            .unwrap();
        let token = auth
            .strip_prefix("vapid t=")
            .unwrap()
            .split(", k=")
            .next()
            .unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let signature_raw = b64::decode(parts[2]).unwrap();
        assert_eq!(signature_raw.len(), 64, "JWT signatures are raw R||S");

        // ring verifies against the uncompressed point, with the ASN.1
        // signature the JWT's raw R||S was converted back into.
        let peer =
            signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_ASN1, &keys.public);
        let der = raw_to_der(&signature_raw);
        peer.verify(signing_input.as_bytes(), &der).unwrap();

        let claims: serde_json::Value =
            serde_json::from_slice(&b64::decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        assert_eq!(claims["exp"], 1_700_000_000 + 12 * 3600);
        assert_eq!(claims["sub"], "mailto:test@example");
    }

    #[test]
    fn the_key_file_survives_a_reload_and_a_damaged_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vapid.json");
        let first = VapidKeys::load_or_create(&path, "mailto:x".into()).unwrap();
        let second = VapidKeys::load_or_create(&path, "mailto:x".into()).unwrap();
        assert_eq!(first.public_b64(), second.public_b64(), "the key is stable");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(VapidKeys::load_or_create(&path, "mailto:x".into()).is_err());
    }
}
