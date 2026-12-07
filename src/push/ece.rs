//! RFC 8291 aes128gcm content coding for one push message, single record.
//!
//! The chain is fixed by the RFC: ECDH (ephemeral application-server key ×
//! static user-agent key) is combined with the subscription `auth` secret
//! through two HKDF stages, the result seals one record with a 0x02
//! delimiter and a 16-byte tag. The body is the `aes128gcm` header
//! (salt, record size 4096, key id = the server public key) followed by the
//! ciphertext. Padding is omitted, as in the RFC's own example.

use ring::rand::SecureRandom;
use ring::{aead, agreement, hkdf, rand};

use super::b64;

const RS: u32 = 4096;
const TAG_LEN: usize = 16;

/// ring asks the caller how much keying material to produce.
struct Len(usize);
impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

#[derive(Debug)]
pub struct EceError(pub String);

impl std::fmt::Display for EceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "push encryption: {}", self.0)
    }
}

/// Encrypt one message for one subscription: fresh ephemeral key and salt.
pub fn encrypt(
    plaintext: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
) -> Result<Vec<u8>, EceError> {
    let rng = rand::SystemRandom::new();
    let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| EceError("cannot generate the ephemeral key".into()))?;
    let public = private
        .compute_public_key()
        .map_err(|_| EceError("cannot compute the ephemeral public key".into()))?;
    let as_public: [u8; 65] = public
        .as_ref()
        .try_into()
        .map_err(|_| EceError("short ephemeral public key".into()))?;
    let ecdh_secret = agreement::agree_ephemeral(
        private,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public),
        |secret| {
            let mut out = [0u8; 32];
            let n = secret.len().min(32);
            out[..n].copy_from_slice(&secret[..n]);
            out
        },
    )
    .map_err(|_| EceError("ECDH with the subscription key failed".into()))?;
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| EceError("cannot draw a salt".into()))?;
    seal(
        plaintext,
        ua_public,
        auth_secret,
        &ecdh_secret,
        &as_public,
        &salt,
    )
}

/// The RFC 8291 chain with the shared secret and salt already computed; the
/// RFC §5 test vector pins every step of it byte for byte.
pub fn seal(
    plaintext: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
    ecdh_secret: &[u8],
    as_public: &[u8; 65],
    salt: &[u8; 16],
) -> Result<Vec<u8>, EceError> {
    if plaintext.len() > RS as usize - 1 {
        return Err(EceError(format!(
            "payload {} bytes exceeds one record of {RS}",
            plaintext.len()
        )));
    }
    if ua_public.len() != 65 || ua_public[0] != 0x04 {
        return Err(EceError("p256dh is not an uncompressed P-256 key".into()));
    }
    if auth_secret.len() != 16 {
        return Err(EceError("auth secret must be 16 bytes".into()));
    }
    if ecdh_secret.len() != 32 {
        return Err(EceError("ECDH secret must be 32 bytes".into()));
    }

    // Stage one: fold the ECDH secret into an IKM keyed by both public keys.
    let mut key_info = Vec::with_capacity(13 + 1 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info");
    key_info.push(0);
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth_secret).extract(ecdh_secret);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(&[&key_info], Len(32))
        .and_then(|okm| okm.fill(&mut ikm))
        .map_err(|_| EceError("HKDF key combination failed".into()))?;

    // Stage two: the content key and nonce for this salt.
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let mut cek = [0u8; 16];
    prk.expand(&[b"Content-Encoding: aes128gcm\0"], Len(16))
        .and_then(|okm| okm.fill(&mut cek))
        .map_err(|_| EceError("HKDF content key failed".into()))?;
    let mut nonce = [0u8; 12];
    prk.expand(&[b"Content-Encoding: nonce\0"], Len(12))
        .and_then(|okm| okm.fill(&mut nonce))
        .map_err(|_| EceError("HKDF nonce failed".into()))?;

    // One record: the payload, the last-record delimiter, no padding.
    let mut record = Vec::with_capacity(plaintext.len() + 1 + TAG_LEN);
    record.extend_from_slice(plaintext);
    record.push(0x02);

    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek)
            .map_err(|_| EceError("AES-128-GCM key rejected".into()))?,
    );
    // RFC 8188 §2: the AEAD additional data is empty; the record size
    // travels in the header only.
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::empty(),
        &mut record,
    )
    .map_err(|_| EceError("AEAD seal failed".into()))?;

    let mut body = Vec::with_capacity(86 + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RS.to_be_bytes());
    body.push(65);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

/// Decode a body into its header parts and sender key; used by tests and by
/// nothing else — the router only ever encrypts.
pub fn split_body(body: &[u8]) -> Result<(Vec<u8>, [u8; 65]), EceError> {
    if body.len() < 86 {
        return Err(EceError("body shorter than the header".into()));
    }
    let mut as_public = [0u8; 65];
    as_public.copy_from_slice(&body[21..86]);
    Ok((body[..21].to_vec(), as_public))
}

/// `p256dh`/`auth` arrive as base64url from the browser.
pub fn decode_subscription_keys(p256dh: &str, auth: &str) -> Result<(Vec<u8>, Vec<u8>), EceError> {
    let ua = b64::decode(p256dh).map_err(EceError)?;
    let auth = b64::decode(auth).map_err(EceError)?;
    Ok((ua, auth))
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8291 §5 / Appendix A: the whole chain, byte for byte.
    struct Vector {
        plaintext: Vec<u8>,
        ua_public: Vec<u8>,
        auth_secret: Vec<u8>,
        ecdh_secret: [u8; 32],
        as_public: [u8; 65],
        salt: [u8; 16],
    }

    fn vector() -> Vector {
        let plaintext = b"When I grow up, I want to be a watermelon".to_vec();
        let ua_public = b64::decode(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        )
        .unwrap();
        let auth_secret = b64::decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let mut ecdh_secret = [0u8; 32];
        ecdh_secret
            .copy_from_slice(&b64::decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs").unwrap());
        let mut as_public = [0u8; 65];
        as_public.copy_from_slice(
            &b64::decode(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            )
            .unwrap(),
        );
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&b64::decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap());
        Vector {
            plaintext,
            ua_public,
            auth_secret,
            ecdh_secret,
            as_public,
            salt,
        }
    }

    #[test]
    fn the_rfc_vector_reproduces_byte_for_byte() {
        let Vector {
            plaintext,
            ua_public,
            auth_secret,
            ecdh_secret,
            as_public,
            salt,
        } = vector();
        let body = seal(
            &plaintext,
            &ua_public,
            &auth_secret,
            &ecdh_secret,
            &as_public,
            &salt,
        )
        .unwrap();
        // The RFC text says 145 in one place and gives a 144-byte example;
        // its own base64 (checked byte for byte below) is the authority.
        assert_eq!(body.len(), 144);
        assert_eq!(
            b64::encode(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg\
             Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLV\
             BSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
                .replace([' ', '\n'], "")
        );
    }

    /// The vector's header halves: the salt leads, the sender public key is
    /// the key id.
    #[test]
    fn the_header_carries_salt_record_size_and_sender_key() {
        let Vector {
            plaintext,
            ua_public,
            auth_secret,
            ecdh_secret,
            as_public,
            salt,
        } = vector();
        let body = seal(
            &plaintext,
            &ua_public,
            &auth_secret,
            &ecdh_secret,
            &as_public,
            &salt,
        )
        .unwrap();
        let (header, key_id) = split_body(&body).unwrap();
        assert_eq!(&header[..16], salt.as_slice());
        assert_eq!(u32::from_be_bytes(header[16..20].try_into().unwrap()), RS);
        assert_eq!(header[20], 65);
        assert_eq!(key_id, as_public);
    }

    /// Full round trip over the real ECDH: a user-agent keypair decrypts
    /// what `encrypt` sealed for its public key.
    #[test]
    fn a_message_sealed_for_a_key_opens_with_that_key() {
        let rng = rand::SystemRandom::new();
        let ua_private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_public = ua_private.compute_public_key().unwrap().as_ref().to_vec();
        let auth_secret = [7u8; 16];
        let body = encrypt(b"hello", &ua_public, &auth_secret).unwrap();
        let (_, as_public) = split_body(&body).unwrap();

        let ecdh = agreement::agree_ephemeral(
            ua_private,
            &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public),
            |secret| {
                let mut out = [0u8; 32];
                out.copy_from_slice(&secret[..32]);
                out
            },
        )
        .unwrap();
        let salt: [u8; 16] = body[..16].try_into().unwrap();
        let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, &auth_secret).extract(&ecdh);
        let mut key_info = b"WebPush: info\0".to_vec();
        key_info.extend_from_slice(&ua_public);
        key_info.extend_from_slice(&as_public);
        let mut ikm = [0u8; 32];
        prk_key
            .expand(&[&key_info], Len(32))
            .and_then(|okm| okm.fill(&mut ikm))
            .unwrap();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
        let mut cek = [0u8; 16];
        prk.expand(&[b"Content-Encoding: aes128gcm\0"], Len(16))
            .and_then(|okm| okm.fill(&mut cek))
            .unwrap();
        let mut nonce = [0u8; 12];
        prk.expand(&[b"Content-Encoding: nonce\0"], Len(12))
            .and_then(|okm| okm.fill(&mut nonce))
            .unwrap();
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let mut record = body[86..].to_vec();
        let mut plaintext = key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::empty(),
                &mut record,
            )
            .unwrap()
            .to_vec();
        assert_eq!(plaintext.pop(), Some(0x02), "last-record delimiter");
        assert_eq!(plaintext, b"hello");
    }

    #[test]
    fn an_oversized_payload_is_refused_not_truncated() {
        let Vector {
            ua_public,
            auth_secret,
            ecdh_secret,
            as_public,
            salt,
            ..
        } = vector();
        let big = vec![b'x'; 4096];
        let err = seal(
            &big,
            &ua_public,
            &auth_secret,
            &ecdh_secret,
            &as_public,
            &salt,
        )
        .unwrap_err();
        assert!(err.0.contains("exceeds"), "{err}");
    }
}
