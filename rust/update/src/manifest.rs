//! Signed update manifest: data model, strict validation and signature check.

use ed25519_dalek::Signature;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{Result, UpdateError};
use crate::sign::{
    MAX_ENVELOPE_BYTES, MAX_RAW_MANIFEST_BYTES, TrustedKey, decode_b64, hex_encode, sha256_hex,
};

pub const PRODUCT: &str = "singctl";
pub const MANIFEST_FORMAT: u32 = 1;
/// Hard upper bound accepted for an artifact before policy limits are applied.
pub const MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The platform an update artifact targets.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Target {
    pub os: String,
    pub arch: String,
    pub kind: String,
}

impl Target {
    pub fn new(os: &str, arch: &str, kind: &str) -> Self {
        Self {
            os: os.to_string(),
            arch: arch.to_string(),
            kind: kind.to_string(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self.os.as_str() {
            "macos" if self.kind == "macos-app" => {}
            "linux" if self.kind == "linux-binary" => {}
            "macos" => {
                return Err(UpdateError::new(format!(
                    "unsupported macOS install kind {:?} (expected macos-app)",
                    self.kind
                )));
            }
            "linux" => {
                return Err(UpdateError::new(format!(
                    "unsupported Linux install kind {:?} (expected linux-binary)",
                    self.kind
                )));
            }
            other => {
                return Err(UpdateError::new(format!(
                    "unsupported update target OS {other:?}"
                )));
            }
        }
        match self.arch.as_str() {
            "aarch64" | "x86_64" => {}
            other => {
                return Err(UpdateError::new(format!(
                    "unsupported update target architecture {other:?}"
                )));
            }
        }
        Ok(())
    }

    pub fn label(&self) -> String {
        format!("{}-{}-{}", self.os, self.arch, self.kind)
    }
}

pub fn host_target() -> Result<Target> {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        return Err(UpdateError::new(
            "automatic updates are supported only on macOS and Linux",
        ));
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        return Err(UpdateError::new(format!(
            "automatic updates are not supported on architecture {}",
            std::env::consts::ARCH
        )));
    };
    let kind = if os == "macos" {
        "macos-app"
    } else {
        "linux-binary"
    };
    let target = Target::new(os, arch, kind);
    target.validate()?;
    Ok(target)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub os: String,
    pub arch: String,
    pub kind: String,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
}

impl Artifact {
    pub fn target(&self) -> Result<Target> {
        let target = Target {
            os: self.os.clone(),
            arch: self.arch.clone(),
            kind: self.kind.clone(),
        };
        target.validate()?;
        Ok(target)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub product: String,
    pub version: String,
    #[serde(default)]
    pub issued_at: Option<String>,
    pub expires_at: String,
    pub artifacts: Vec<Artifact>,
}

pub fn parse_rfc3339_unix(value: &str) -> Result<i64> {
    let parsed = OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| UpdateError::new(format!("invalid RFC 3339 timestamp {value:?}")))?;
    Ok(parsed.unix_timestamp())
}

pub fn normalize_version(tag: &str) -> Result<Version> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::new("empty version"));
    }
    let without_v = if (trimmed.starts_with('v') || trimmed.starts_with('V'))
        && trimmed.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
    {
        &trimmed[1..]
    } else {
        trimmed
    };
    Version::parse(without_v)
        .map_err(|_| UpdateError::new(format!("invalid SemVer version {tag:?}")))
}

/// Safe release-artifact filename: a single non-hidden path component made of
/// portable characters. Paths, separators, traversal and control characters are
/// rejected outright.
pub fn validate_artifact_filename(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 160 {
        return Err(UpdateError::new(
            "manifest artifact filename has an invalid length",
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(UpdateError::new(
            "manifest artifact filename must start with an ASCII letter or digit",
        ));
    }
    for &b in bytes {
        let ok = b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+');
        if !ok {
            return Err(UpdateError::new(
                "manifest artifact filename contains forbidden characters",
            ));
        }
    }
    if name == "." || name == ".." || name.contains("..") {
        return Err(UpdateError::new(
            "manifest artifact filename must not contain traversal sequences",
        ));
    }
    Ok(())
}

pub fn validate_sha256_hex(value: &str) -> Result<String> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::new(
            "manifest artifact sha256 must be 64 hexadecimal characters",
        ));
    }
    let lower = value.to_ascii_lowercase();
    if lower != value {
        return Err(UpdateError::new(
            "manifest artifact sha256 must use lowercase hexadecimal",
        ));
    }
    Ok(lower)
}

pub fn validate_manifest(manifest: &Manifest, now_unix: i64) -> Result<()> {
    if manifest.format != MANIFEST_FORMAT {
        return Err(UpdateError::new(format!(
            "unsupported update manifest format {} (expected {MANIFEST_FORMAT})",
            manifest.format
        )));
    }
    if manifest.product != PRODUCT {
        return Err(UpdateError::new(format!(
            "update manifest is for product {:?}, not {PRODUCT:?}",
            manifest.product
        )));
    }
    let version = normalize_version(&manifest.version)?;
    if !version.pre.is_empty() {
        return Err(UpdateError::new(
            "update manifest version must be a stable SemVer release",
        ));
    }
    if manifest.artifacts.is_empty() {
        return Err(UpdateError::new("update manifest lists no artifacts"));
    }
    let expires = parse_rfc3339_unix(&manifest.expires_at)?;
    if expires <= now_unix {
        return Err(UpdateError::new(format!(
            "update manifest expired at {} (current time {})",
            manifest.expires_at, now_unix
        )));
    }
    if let Some(issued_raw) = &manifest.issued_at {
        let issued = parse_rfc3339_unix(issued_raw)?;
        if issued > now_unix + 300 {
            return Err(UpdateError::new(
                "update manifest issued_at is in the future",
            ));
        }
        if issued >= expires {
            return Err(UpdateError::new(
                "update manifest issued_at must be before expires_at",
            ));
        }
    }
    for artifact in &manifest.artifacts {
        let target = artifact.target()?;
        target.validate()?;
        validate_artifact_filename(&artifact.filename)?;
        validate_sha256_hex(&artifact.sha256)?;
        if artifact.size == 0 || artifact.size > MAX_ARTIFACT_BYTES {
            return Err(UpdateError::new(
                "manifest artifact size is outside the allowed range",
            ));
        }
        if artifact.os != target.os || artifact.arch != target.arch || artifact.kind != target.kind
        {
            return Err(UpdateError::new("manifest artifact target is inconsistent"));
        }
    }
    Ok(())
}

impl Manifest {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() > MAX_RAW_MANIFEST_BYTES {
            return Err(UpdateError::new("update manifest is too large"));
        }
        serde_json::from_slice::<Manifest>(raw)
            .map_err(|e| UpdateError::new(format!("malformed update manifest: {e}")))
    }

    /// Select the single artifact matching the host target. Missing or
    /// duplicate matches fail closed.
    pub fn select_artifact(&self, target: &Target) -> Result<&Artifact> {
        let matches: Vec<&Artifact> = self
            .artifacts
            .iter()
            .filter(|a| a.os == target.os && a.arch == target.arch && a.kind == target.kind)
            .collect();
        match matches.as_slice() {
            [one] => Ok(*one),
            [] => Err(UpdateError::new(format!(
                "update manifest {} has no artifact for target {}",
                self.version,
                target.label()
            ))),
            _ => Err(UpdateError::new(format!(
                "update manifest {} has multiple artifacts for target {}",
                self.version,
                target.label()
            ))),
        }
    }
}

/// Envelope carrying the exact signed manifest bytes next to the signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedManifest {
    pub format: u32,
    pub algorithm: String,
    pub key_id: String,
    pub manifest: String,
    pub signature: String,
}

/// Verified manifest plus metadata needed by the rest of the updater.
#[derive(Debug, Clone)]
pub struct VerifiedManifest {
    pub manifest: Manifest,
    pub expires_at_unix: i64,
    pub raw_sha256: String,
}

pub fn verify_signed_manifest(
    envelope_bytes: &[u8],
    key: &TrustedKey,
    now_unix: i64,
) -> Result<VerifiedManifest> {
    if envelope_bytes.is_empty() {
        return Err(UpdateError::new("update manifest envelope is empty"));
    }
    if envelope_bytes.len() > MAX_ENVELOPE_BYTES {
        return Err(UpdateError::new("update manifest envelope is too large"));
    }
    let envelope: SignedManifest = serde_json::from_slice(envelope_bytes)
        .map_err(|e| UpdateError::new(format!("malformed signed manifest envelope: {e}")))?;
    if envelope.format != MANIFEST_FORMAT {
        return Err(UpdateError::new(format!(
            "unsupported signed manifest envelope format {}",
            envelope.format
        )));
    }
    if envelope.algorithm != "ed25519" {
        return Err(UpdateError::new(format!(
            "unsupported manifest signature algorithm {:?}",
            envelope.algorithm
        )));
    }
    if envelope.key_id != key.fingerprint() {
        return Err(UpdateError::new(
            "update manifest is signed by a different key than the trusted build-time key",
        ));
    }
    let raw = decode_b64(&envelope.manifest)
        .map_err(|_| UpdateError::new("signed manifest payload is not valid base64"))?;
    if raw.len() > MAX_RAW_MANIFEST_BYTES {
        return Err(UpdateError::new("signed manifest payload is too large"));
    }
    let sig_bytes = decode_b64(&envelope.signature)
        .map_err(|_| UpdateError::new("manifest signature is not valid base64"))?;
    if sig_bytes.len() != 64 {
        return Err(UpdateError::new("manifest signature must be 64 bytes"));
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&sig_bytes);
    let signature = Signature::from_bytes(&sig_arr);
    key.verifying_key()
        .verify_strict(&raw, &signature)
        .map_err(|_| UpdateError::new("update manifest signature verification failed"))?;
    let manifest = Manifest::parse(&raw)?;
    validate_manifest(&manifest, now_unix)?;
    let expires_at_unix = parse_rfc3339_unix(&manifest.expires_at)?;
    let raw_sha256 = hex_encode(&Sha256::digest(&raw));
    Ok(VerifiedManifest {
        manifest,
        expires_at_unix,
        raw_sha256,
    })
}

/// Nonsecret consent token binding one exact offer: product, version, target
/// platform, filename, size and SHA-256. Any change to those fields yields a
/// different token, forcing fresh explicit confirmation.
pub fn offer_token(version: &str, artifact: &Artifact) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"singctl-update-offer-v1\n");
    for field in [
        PRODUCT,
        version,
        artifact.os.as_str(),
        artifact.arch.as_str(),
        artifact.kind.as_str(),
        artifact.filename.as_str(),
        &artifact.size.to_string(),
        artifact.sha256.as_str(),
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    format!("u1-{}", hex_encode(&hasher.finalize()))
}

pub fn sha256_file_hex(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub fn sha256_hex_matches(bytes: &[u8], expected: &str) -> bool {
    sha256_hex(bytes) == expected
}
