//! Ed25519 key handling and manifest signing helpers.
//!
//! These helpers are used by the publisher-side `sign_manifest` example and by
//! the isolated tests. The singctl binary only ever embeds a public key and
//! never accepts a key from the environment or from arguments.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::error::{Result, UpdateError};
use crate::manifest::{MANIFEST_FORMAT, Manifest, SignedManifest, validate_manifest};

/// Allowed size of a manifest envelope (JSON, base64-wrapped).
pub const MAX_ENVELOPE_BYTES: usize = 256 * 1024;
/// Allowed size of the decoded raw manifest bytes.
pub const MAX_RAW_MANIFEST_BYTES: usize = 128 * 1024;

pub fn decode_b64(text: &str) -> Result<Vec<u8>> {
    let trimmed = text.trim();
    STANDARD
        .decode(trimmed)
        .or_else(|_| STANDARD_NO_PAD.decode(trimmed))
        .map_err(|_| UpdateError::new("invalid base64 encoding"))
}

pub fn encode_b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// Stable fingerprint of an Ed25519 public key: SHA-256 of the raw 32 bytes.
pub fn key_fingerprint(key: &VerifyingKey) -> String {
    sha256_hex(key.as_bytes())
}

/// Public key pinned at build time. It is parsed from the public key bytes,
/// never from the runtime environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedKey {
    key: VerifyingKey,
    encoded: String,
    fingerprint: String,
}

impl TrustedKey {
    pub fn from_public_key_text(text: &str) -> Result<Self> {
        let raw = decode_b64(text)
            .map_err(|_| UpdateError::new("trusted update public key is not valid base64"))?;
        if raw.len() != 32 {
            return Err(UpdateError::new(format!(
                "trusted update public key must be 32 raw Ed25519 bytes, got {} bytes",
                raw.len()
            )));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&raw);
        let key = VerifyingKey::from_bytes(&arr).map_err(|_| {
            UpdateError::new("trusted update public key is not a valid Ed25519 point")
        })?;
        let fingerprint = key_fingerprint(&key);
        Ok(Self {
            key,
            encoded: encode_b64(&raw),
            fingerprint,
        })
    }

    pub fn from_verifying_key(key: VerifyingKey) -> Self {
        let raw = key.as_bytes();
        Self {
            key,
            encoded: encode_b64(raw),
            fingerprint: key_fingerprint(&key),
        }
    }

    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.key
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn encoded(&self) -> &str {
        &self.encoded
    }
}

/// Parse a trusted key supplied at build time. An empty value means the build
/// has no configured update signer and installation must fail closed.
pub fn trusted_key_from_build(value: Option<&str>) -> Result<TrustedKey> {
    match value.map(str::trim) {
        Some(v) if !v.is_empty() => TrustedKey::from_public_key_text(v),
        _ => Err(UpdateError::new(
            "automatic updates are unavailable: no trusted update public key is configured in this build (set SINGCTL_UPDATE_PUBLIC_KEY at build time)",
        )),
    }
}

/// Generate a fresh Ed25519 signing key from the operating-system RNG.
pub fn generate_signing_key() -> Result<SigningKey> {
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed)
        .map_err(|e| UpdateError::new(format!("could not obtain OS randomness: {e}")))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub fn signing_key_from_text(text: &str) -> Result<SigningKey> {
    let raw = decode_b64(text)?;
    if raw.len() != 32 {
        return Err(UpdateError::new(format!(
            "signing key must be 32 raw Ed25519 seed bytes, got {} bytes",
            raw.len()
        )));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&raw);
    Ok(SigningKey::from_bytes(&seed))
}

pub fn signing_key_to_text(key: &SigningKey) -> String {
    encode_b64(&key.to_bytes())
}

pub fn public_key_text(key: &SigningKey) -> String {
    encode_b64(key.verifying_key().as_bytes())
}

/// Sign raw manifest bytes and build the envelope. Signature covers the exact
/// bytes, which are carried base64-encoded inside the envelope.
pub fn sign_manifest_bytes(
    key: &SigningKey,
    raw_manifest: &[u8],
    now_unix: i64,
) -> Result<SignedManifest> {
    if raw_manifest.len() > MAX_RAW_MANIFEST_BYTES {
        return Err(UpdateError::new("manifest is too large"));
    }
    let manifest = Manifest::parse(raw_manifest)?;
    validate_manifest(&manifest, now_unix)?;
    let signature: Signature = key.sign(raw_manifest);
    let verifying = key.verifying_key();
    Ok(SignedManifest {
        format: MANIFEST_FORMAT,
        algorithm: "ed25519".to_string(),
        key_id: key_fingerprint(&verifying),
        manifest: encode_b64(raw_manifest),
        signature: encode_b64(&signature.to_bytes()),
    })
}
