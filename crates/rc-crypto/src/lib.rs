#![forbid(unsafe_code)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use rand::rngs::OsRng;
use rand::RngCore;
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("encryption failed")]
    Encrypt,
    #[error("decryption failed or tampered payload")]
    Decrypt,
    #[error("invalid key material")]
    InvalidKey,
}

/// 32-byte room secret shared inside the invite code.
/// Uses XChaCha20-Poly1305 (192-bit random nonces) so high-rate 60fps video
/// and voice traffic never hits birthday-bound nonce collisions.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct RoomKey {
    raw: [u8; 32],
    aead_key: [u8; 32],
}

impl RoomKey {
    pub fn generate() -> Self {
        let mut raw = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(&mut *raw);
        Self::from_bytes(*raw)
    }

    pub fn from_bytes(raw: [u8; 32]) -> Self {
        let aead_key = blake3::derive_key("cordex:xchacha20poly1305:v1", &raw);
        Self { raw, aead_key }
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.raw
    }

    pub fn handshake_commitment(&self) -> [u8; 32] {
        blake3::derive_key("cordex:room-handshake:v1", &self.raw)
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.aead_key).into())
    }

    pub fn seal_aad(&self, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut nonce_bytes = [0u8; 24];
        OsRng.fill_bytes(&mut nonce_bytes);
        let cipher = self.cipher();
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Encrypt)?;
        let mut out = Vec::with_capacity(24 + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn open_aad(&self, aad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if ciphertext.len() < 24 + 16 {
            return Err(CryptoError::Decrypt);
        }
        let (nonce_bytes, ct) = ciphertext.split_at(24);
        let cipher = self.cipher();
        cipher
            .decrypt(
                XNonce::from_slice(nonce_bytes),
                Payload { msg: ct, aad },
            )
            .map_err(|_| CryptoError::Decrypt)
    }

    pub fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.seal_aad(b"cordex:default", plaintext)
    }

    pub fn open(&self, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.open_aad(b"cordex:default", ciphertext)
    }

    pub fn to_base64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.raw)
    }

    pub fn from_base64(s: &str) -> Result<Self, CryptoError> {
        let raw = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(s.trim())
                .map_err(|_| CryptoError::InvalidKey)?,
        );
        let arr: Zeroizing<[u8; 32]> = Zeroizing::new(
            raw.as_slice()
                .try_into()
                .map_err(|_| CryptoError::InvalidKey)?,
        );
        Ok(Self::from_bytes(*arr))
    }
}

/// Cryptographic constant-time comparison of 32-byte digests via `subtle`.
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_aad_roundtrip() {
        let key = RoomKey::generate();
        let pt = b"secret voice frame";
        let ct = key.seal_aad(b"voice", pt).unwrap();
        assert_ne!(&ct[24..], pt);
        assert_eq!(key.open_aad(b"voice", &ct).unwrap(), pt);
        assert!(key.open_aad(b"control", &ct).is_err());

        let mut bad = ct.clone();
        bad[26] ^= 0xFF;
        assert!(key.open_aad(b"voice", &bad).is_err());

        let b64 = key.to_base64();
        let key2 = RoomKey::from_base64(&b64).unwrap();
        assert!(ct_eq_32(
            &key.handshake_commitment(),
            &key2.handshake_commitment()
        ));
    }
}
