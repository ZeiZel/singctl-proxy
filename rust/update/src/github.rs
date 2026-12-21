//! GitHub stable release discovery and signed-manifest retrieval.

use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{Result, UpdateError};
use crate::http::{HttpsClient, host_allowed};
use crate::manifest::{
    Artifact, MAX_ARTIFACT_BYTES, Target, VerifiedManifest, normalize_version, offer_token,
    validate_artifact_filename, verify_signed_manifest,
};
use crate::sign::TrustedKey;

pub const GITHUB_OWNER_REPO: &str = "ZeiZel/singctl-proxy";
pub const GITHUB_API_LATEST: &str =
    "https://api.github.com/repos/ZeiZel/singctl-proxy/releases/latest";
pub const GITHUB_RELEASES_WEB_BASE: &str = "https://github.com/ZeiZel/singctl-proxy/releases/";
pub const MANIFEST_ASSET_NAME: &str = "singctl-update-manifest.json";
pub const GITHUB_ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// Network and scheduling policy. Production uses [`Policy::production`];
/// tests may point the API at an isolated loopback HTTPS server.
#[derive(Debug, Clone)]
pub struct Policy {
    pub api_url: String,
    pub allowed_hosts: Vec<String>,
    pub release_web_base: String,
    pub manifest_asset_name: String,
    pub max_release_bytes: u64,
    pub max_manifest_bytes: u64,
    pub max_package_bytes: u64,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_redirects: usize,
    pub max_retries: u32,
    pub inline_retry_cap: Duration,
    pub auto_interval_secs: i64,
    pub auto_jitter_secs: i64,
    pub defer_secs: i64,
    pub auto_error_retry_secs: i64,
}

impl Policy {
    pub fn production() -> Self {
        Self {
            api_url: GITHUB_API_LATEST.to_string(),
            allowed_hosts: GITHUB_ALLOWED_HOSTS.iter().map(|s| s.to_string()).collect(),
            release_web_base: GITHUB_RELEASES_WEB_BASE.to_string(),
            manifest_asset_name: MANIFEST_ASSET_NAME.to_string(),
            max_release_bytes: 1024 * 1024,
            max_manifest_bytes: 256 * 1024,
            max_package_bytes: MAX_ARTIFACT_BYTES,
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            max_redirects: 5,
            max_retries: 2,
            inline_retry_cap: Duration::from_secs(2),
            auto_interval_secs: 24 * 60 * 60,
            auto_jitter_secs: 30 * 60,
            defer_secs: 24 * 60 * 60,
            auto_error_retry_secs: 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub draft: bool,
    pub prerelease: bool,
    pub notes: String,
    pub html_url: String,
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct RawAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct RawRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

fn truncate_notes(body: Option<String>) -> String {
    const MAX_CHARS: usize = 8000;
    let Some(text) = body else {
        return String::new();
    };
    // Release notes are untrusted display text: strip NUL/control bytes other
    // than newlines/tabs and cap the length. They are never executed.
    let cleaned: String = text
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .take(MAX_CHARS)
        .collect();
    if text.chars().count() > MAX_CHARS {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

pub fn parse_release(bytes: &[u8], policy: &Policy) -> Result<ReleaseInfo> {
    let raw: RawRelease = serde_json::from_slice(bytes)
        .map_err(|e| UpdateError::new(format!("malformed GitHub release response: {e}")))?;
    let version = normalize_version(&raw.tag_name)
        .map_err(|e| UpdateError::new(format!("latest GitHub release has an invalid tag: {e}")))?;
    let html = Url::parse(&raw.html_url)
        .map_err(|_| UpdateError::new("GitHub release response has an invalid html_url"))?;
    host_allowed(&html, &policy.allowed_hosts)?;
    if !raw.html_url.starts_with(&policy.release_web_base) {
        return Err(UpdateError::new(
            "GitHub release html_url does not point at the expected repository releases page",
        ));
    }
    let mut assets = Vec::with_capacity(raw.assets.len());
    for asset in raw.assets {
        if asset.name.is_empty() || asset.name.len() > 256 || asset.name.contains(['/', '\\', '\0'])
        {
            return Err(UpdateError::new(
                "GitHub release contains an asset with an unsafe name",
            ));
        }
        if asset.size > policy.max_package_bytes && asset.size > MAX_ARTIFACT_BYTES {
            return Err(UpdateError::new(format!(
                "GitHub release asset {:?} exceeds the allowed size",
                asset.name
            )));
        }
        assets.push(ReleaseAsset {
            name: asset.name,
            size: asset.size,
            browser_download_url: asset.browser_download_url,
        });
    }
    Ok(ReleaseInfo {
        tag: raw.tag_name,
        version: version.to_string(),
        draft: raw.draft,
        prerelease: raw.prerelease,
        notes: truncate_notes(raw.body),
        html_url: raw.html_url,
        assets,
    })
}

#[derive(Debug)]
pub struct GithubFetchError {
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl GithubFetchError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after: None,
        }
    }

    fn rate_limited(message: impl Into<String>, retry_after: Duration) -> Self {
        Self {
            message: message.into(),
            retry_after: Some(retry_after),
        }
    }
}

impl From<UpdateError> for GithubFetchError {
    fn from(err: UpdateError) -> Self {
        Self::plain(err.0)
    }
}

pub struct ReleaseFetch {
    pub release: ReleaseInfo,
    pub etag: Option<String>,
    pub not_modified: bool,
}

fn parse_retry_after(headers: &crate::http::Headers, now_unix: i64) -> Option<Duration> {
    if let Some(value) = headers.get("retry-after") {
        let trimmed = value.trim();
        if let Ok(secs) = trimmed.parse::<i64>() {
            if secs > 0 {
                return Some(Duration::from_secs((secs as u64).min(24 * 60 * 60)));
            }
        }
        if let Ok(dt) =
            time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc2822)
        {
            let secs = dt.unix_timestamp() - now_unix;
            if secs > 0 {
                return Some(Duration::from_secs((secs as u64).min(24 * 60 * 60)));
            }
        }
        // A malformed or past Retry-After still requests a pause.
        return Some(Duration::from_secs(60));
    }
    if let Some(reset_raw) = headers.get("x-ratelimit-reset") {
        if let Ok(reset) = reset_raw.trim().parse::<i64>() {
            let secs = reset - now_unix;
            if secs > 0 {
                return Some(Duration::from_secs((secs as u64).min(24 * 60 * 60)));
            }
            return Some(Duration::from_secs(60));
        }
    }
    None
}

fn backoff(attempt: u32) -> Duration {
    let ms = 100u64.saturating_mul(3u64.saturating_pow(attempt.min(4)));
    Duration::from_millis(ms.min(2000))
}

/// Fetch the latest GitHub release with ETag/304 support, bounded retries and
/// Retry-After handling. Rate limits that outlive the inline retry budget are
/// surfaced with `retry_after` so auto checks can stay deferred.
pub fn fetch_latest_release(
    client: &HttpsClient,
    policy: &Policy,
    etag: Option<&str>,
    now_unix: i64,
    sleep: &dyn Fn(Duration),
) -> std::result::Result<ReleaseFetch, GithubFetchError> {
    let url = Url::parse(&policy.api_url)
        .map_err(|_| GithubFetchError::plain("configured GitHub API URL is invalid"))?;
    let mut attempt = 0u32;
    loop {
        let mut headers = vec![
            ("Accept", "application/vnd.github+json"),
            ("X-GitHub-Api-Version", "2022-11-28"),
        ];
        let mut etag_string = None;
        if let Some(tag) = etag {
            if !tag.is_empty() {
                etag_string = Some(tag.to_string());
                headers.push(("If-None-Match", tag));
            }
        }
        let response = client.get(&url, &headers, &policy.allowed_hosts, policy.max_redirects);
        let mut response = match response {
            Ok(r) => r,
            Err(err) => {
                if attempt < policy.max_retries {
                    sleep(backoff(attempt));
                    attempt += 1;
                    continue;
                }
                return Err(GithubFetchError::from(err));
            }
        };
        let status = response.status;
        let response_etag_header = response
            .headers
            .get("etag")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let response_etag = response_etag_header.clone().or(etag_string);
        match status {
            200 => {
                let bytes = response
                    .read_limited(policy.max_release_bytes)
                    .map_err(GithubFetchError::from)?;
                let release = parse_release(&bytes, policy)?;
                return Ok(ReleaseFetch {
                    release,
                    etag: response_etag_header,
                    not_modified: false,
                });
            }
            304 => {
                if etag.unwrap_or("").is_empty() {
                    return Err(GithubFetchError::plain(
                        "GitHub API returned 304 Not Modified without a cached release",
                    ));
                }
                let _ = response.read_limited(0);
                return Ok(ReleaseFetch {
                    release: ReleaseInfo {
                        tag: String::new(),
                        version: String::new(),
                        draft: false,
                        prerelease: false,
                        notes: String::new(),
                        html_url: String::new(),
                        assets: Vec::new(),
                    },
                    etag: response_etag,
                    not_modified: true,
                });
            }
            403 | 429 => {
                let remaining = response.headers.get("x-ratelimit-remaining");
                let retry_after = parse_retry_after(&response.headers, now_unix);
                let limited = status == 429
                    || retry_after.is_some()
                    || remaining.is_some_and(|v| v.trim() == "0");
                if !limited {
                    return Err(GithubFetchError::plain(
                        "GitHub API refused the release request (403 Forbidden)",
                    ));
                }
                let delay = retry_after.unwrap_or(Duration::from_secs(60));
                let _ = response.read_limited(policy.max_release_bytes);
                if delay <= policy.inline_retry_cap && attempt < policy.max_retries {
                    sleep(delay);
                    attempt += 1;
                    continue;
                }
                return Err(GithubFetchError::rate_limited(
                    format!(
                        "GitHub API rate limit reached; automatic checks paused for {} seconds",
                        delay.as_secs()
                    ),
                    delay,
                ));
            }
            500..=599 => {
                let _ = response.read_limited(policy.max_release_bytes);
                if attempt < policy.max_retries {
                    sleep(backoff(attempt));
                    attempt += 1;
                    continue;
                }
                return Err(GithubFetchError::plain(format!(
                    "GitHub API is unavailable (HTTP {status})"
                )));
            }
            404 => {
                return Err(GithubFetchError::plain(
                    "GitHub reports no published release for ZeiZel/singctl-proxy",
                ));
            }
            other => {
                return Err(GithubFetchError::plain(format!(
                    "GitHub API returned unexpected HTTP status {other}"
                )));
            }
        }
    }
}

fn find_asset<'a>(release: &'a ReleaseInfo, name: &str) -> Result<&'a ReleaseAsset> {
    let matches: Vec<&ReleaseAsset> = release.assets.iter().filter(|a| a.name == name).collect();
    match matches.as_slice() {
        [one] => Ok(*one),
        [] => Err(UpdateError::new(format!(
            "release {} does not include asset {:?}",
            release.tag, name
        ))),
        _ => Err(UpdateError::new(format!(
            "release {} contains duplicate asset {:?}",
            release.tag, name
        ))),
    }
}

pub fn manifest_asset_url(release: &ReleaseInfo, policy: &Policy) -> Result<Url> {
    let asset = find_asset(release, &policy.manifest_asset_name).map_err(|e| {
        UpdateError::new(format!(
            "{}; this release does not provide a signed Rust update manifest, so automatic installation is unavailable",
            e.0
        ))
    })?;
    if asset.size == 0
        || asset.size > policy.max_manifest_bytes
        || asset.size > crate::sign::MAX_ENVELOPE_BYTES as u64
    {
        return Err(UpdateError::new(
            "release manifest asset has an invalid size",
        ));
    }
    let url = Url::parse(&asset.browser_download_url)
        .map_err(|_| UpdateError::new("release manifest asset has an invalid download URL"))?;
    host_allowed(&url, &policy.allowed_hosts)?;
    Ok(url)
}

/// Download and verify the signed manifest attached to `release`. The signature
/// is checked over the exact raw manifest bytes before any field is trusted.
pub fn fetch_verified_manifest(
    client: &HttpsClient,
    policy: &Policy,
    release: &ReleaseInfo,
    key: &TrustedKey,
    now_unix: i64,
) -> Result<VerifiedManifest> {
    let asset = find_asset(release, &policy.manifest_asset_name).map_err(|e| {
        UpdateError::new(format!(
            "{}; this release does not provide a signed Rust update manifest, so automatic installation is unavailable",
            e.0
        ))
    })?;
    let url = manifest_asset_url(release, policy)?;
    let mut response = client.get(
        &url,
        &[("Accept", "application/json")],
        &policy.allowed_hosts,
        policy.max_redirects,
    )?;
    if response.status != 200 {
        return Err(UpdateError::new(format!(
            "could not download signed update manifest (HTTP {})",
            response.status
        )));
    }
    let max_len = policy
        .max_manifest_bytes
        .min(crate::sign::MAX_ENVELOPE_BYTES as u64);
    let bytes = response.read_limited(max_len)?;
    if bytes.len() as u64 != asset.size {
        return Err(UpdateError::new(
            "signed update manifest size does not match the GitHub release asset metadata",
        ));
    }
    verify_signed_manifest(&bytes, key, now_unix)
}

/// Resolve the artifact's package download URL from the GitHub release asset
/// list. The manifest never supplies a URL, so it cannot redirect the download
/// to another source; cross-origin redirects are additionally restricted by the
/// HTTPS host allowlist in the HTTP client.
pub fn package_asset_url(
    release: &ReleaseInfo,
    manifest_version: &str,
    artifact: &Artifact,
    policy: &Policy,
) -> Result<Url> {
    validate_artifact_filename(&artifact.filename)?;
    if artifact.filename == policy.manifest_asset_name {
        return Err(UpdateError::new(
            "update manifest artifact filename collides with the manifest asset",
        ));
    }
    let release_version = normalize_version(&release.version)?;
    let manifest_semver = normalize_version(manifest_version)?;
    if release_version != manifest_semver {
        return Err(UpdateError::new(format!(
            "signed manifest version {} does not match GitHub release {}",
            manifest_version, release.tag
        )));
    }
    let asset = find_asset(release, &artifact.filename)?;
    if asset.size != artifact.size {
        return Err(UpdateError::new(format!(
            "package asset {:?} size {} does not match signed manifest size {}",
            artifact.filename, asset.size, artifact.size
        )));
    }
    if artifact.size == 0 || artifact.size > policy.max_package_bytes {
        return Err(UpdateError::new(
            "signed package size exceeds the configured maximum download size",
        ));
    }
    let url = Url::parse(&asset.browser_download_url)
        .map_err(|_| UpdateError::new("release package asset has an invalid download URL"))?;
    host_allowed(&url, &policy.allowed_hosts)?;
    Ok(url)
}

/// A verified offer for one exact version/platform/package, ready to show in
/// the consent dialog or persist in the update cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub version: String,
    pub current: String,
    pub size: u64,
    pub notes: String,
    pub url: String,
    pub token: String,
    pub target: Target,
    pub filename: String,
    pub sha256: String,
    pub expires_at_unix: i64,
    pub release_tag: String,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum CheckOutcome {
    Available(Offer),
    Current { version: String, message: String },
    Ignored { reason: String },
}

pub fn build_offer(
    release: &ReleaseInfo,
    verified: &VerifiedManifest,
    target: &Target,
    current_version: &Version,
    policy: &Policy,
) -> Result<CheckOutcome> {
    if release.draft {
        return Ok(CheckOutcome::Ignored {
            reason: "latest GitHub release is a draft and is ignored".to_string(),
        });
    }
    if release.prerelease {
        return Ok(CheckOutcome::Ignored {
            reason: "latest GitHub release is marked prerelease and is ignored".to_string(),
        });
    }
    let remote = normalize_version(&release.version)?;
    if !remote.pre.is_empty() {
        return Ok(CheckOutcome::Ignored {
            reason: "latest GitHub release is a prerelease version and is ignored".to_string(),
        });
    }
    let manifest_version = normalize_version(&verified.manifest.version)?;
    if !manifest_version.pre.is_empty() {
        return Err(UpdateError::new(
            "signed manifest version is not a stable release",
        ));
    }
    if remote != manifest_version {
        return Err(UpdateError::new(format!(
            "signed manifest version {} does not match GitHub release version {}",
            verified.manifest.version, remote
        )));
    }
    if &remote <= current_version {
        return Ok(CheckOutcome::Current {
            version: current_version.to_string(),
            message: format!("singctl {current_version} is up to date"),
        });
    }
    let artifact = verified.manifest.select_artifact(target)?;
    let package_url = package_asset_url(release, &verified.manifest.version, artifact, policy)?;
    let _ = package_url;
    if artifact.size > policy.max_package_bytes {
        return Err(UpdateError::new(
            "signed package size exceeds the configured maximum download size",
        ));
    }
    let token = offer_token(&verified.manifest.version, artifact);
    Ok(CheckOutcome::Available(Offer {
        version: verified.manifest.version.clone(),
        current: current_version.to_string(),
        size: artifact.size,
        notes: release.notes.clone(),
        url: release.html_url.clone(),
        token,
        target: artifact.target()?,
        filename: artifact.filename.clone(),
        sha256: artifact.sha256.clone(),
        expires_at_unix: verified.expires_at_unix,
        release_tag: release.tag.clone(),
    }))
}
