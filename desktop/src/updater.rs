// Copyright (c) 2026 Sotto
// Two-Channel GitHub Releases OTA Updater (Staging CI Telemetry vs Stable Release)

use crate::router::shared_http_client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const STAGING_MANIFEST_URL: &str =
    "https://github.com/criticalstrike18/sotto/releases/download/staging-latest/staging-manifest.json";
pub const STABLE_MANIFEST_URL: &str =
    "https://github.com/criticalstrike18/sotto/releases/latest/download/stable-manifest.json";
const ALLOWED_RELEASE_URL_PREFIX: &str = "https://github.com/criticalstrike18/sotto/releases/";
const ALLOWED_RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/criticalstrike18/sotto/releases/download/";
const ALLOWED_RELEASE_LATEST_DOWNLOAD_PREFIX: &str =
    "https://github.com/criticalstrike18/sotto/releases/latest/download/";
const UPDATE_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_MAX_ATTEMPTS: usize = 3;

/// Compile-time isolated update track (`staging` with telemetry vs `stable` telemetry-free).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateChannel {
    Staging,
    Stable,
}

impl UpdateChannel {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("staging") {
            Self::Staging
        } else {
            Self::Stable
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staging => "staging",
            Self::Stable => "stable",
        }
    }

    pub fn manifest_url(self) -> &'static str {
        match self {
            Self::Staging => STAGING_MANIFEST_URL,
            Self::Stable => STABLE_MANIFEST_URL,
        }
    }
}

/// Immutable build identity baked in by `build.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildMetadata {
    pub package_version: &'static str,
    pub channel: UpdateChannel,
    pub is_ci_build: bool,
    pub build_number: u64,
    pub git_sha: &'static str,
    pub build_utc: &'static str,
    pub telemetry_compiled: bool,
}

impl BuildMetadata {
    pub fn current() -> Self {
        Self {
            package_version: env!("CARGO_PKG_VERSION"),
            channel: UpdateChannel::parse(env!("SOTTO_UPDATE_CHANNEL")),
            is_ci_build: env!("SOTTO_IS_CI_BUILD") == "1",
            build_number: env!("SOTTO_BUILD_NUMBER").parse::<u64>().unwrap_or(0),
            git_sha: env!("SOTTO_GIT_SHA"),
            build_utc: env!("SOTTO_BUILD_UTC"),
            telemetry_compiled: cfg!(feature = "local-telemetry"),
        }
    }

    pub fn display_version(&self) -> String {
        match self.channel {
            UpdateChannel::Staging if self.build_number > 0 => {
                format!("{}-staging.{}", self.package_version, self.build_number)
            }
            UpdateChannel::Staging => {
                format!("{}-staging ({})", self.package_version, self.git_sha)
            }
            UpdateChannel::Stable if self.is_ci_build => self.package_version.to_string(),
            UpdateChannel::Stable => format!("{} ({})", self.package_version, self.git_sha),
        }
    }

    pub fn channel_badge(&self) -> &'static str {
        match (self.channel, self.is_ci_build, self.telemetry_compiled) {
            (UpdateChannel::Staging, true, true) => "Staging CI • Telemetry On",
            (UpdateChannel::Staging, true, false) => "Staging CI",
            (UpdateChannel::Staging, false, true) => "Local Staging • Telemetry On",
            (UpdateChannel::Staging, false, false) => "Local Staging",
            (UpdateChannel::Stable, true, false) => "Stable • Telemetry Off",
            (UpdateChannel::Stable, true, true) => "Stable",
            (UpdateChannel::Stable, false, _) => "Local Build • Stable Track",
        }
    }
}

pub fn current_platform_target_key() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    {
        "unknown"
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct OtaTarget {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub archive_url: Option<String>,
    #[serde(default)]
    pub archive_sha256: Option<String>,
    #[serde(default)]
    pub archive_size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct OtaManifest {
    pub channel: String,
    pub version: String,
    pub base_version: String,
    #[serde(default)]
    pub build_number: u64,
    #[serde(default)]
    pub git_sha: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub telemetry_enabled: bool,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub targets: HashMap<String, OtaTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub channel: UpdateChannel,
    pub version: String,
    pub build_number: u64,
    pub git_sha: String,
    pub published_at: String,
    pub notes: String,
    pub target: OtaTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { latest_version: String },
    Available(AvailableUpdate),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub build_number: u64,
    pub git_sha: String,
    pub notes: String,
    pub staged_path: PathBuf,
    pub target_exe: PathBuf,
}

impl StagedUpdate {
    /// Returns true when this already-staged binary represents the exact same build
    /// advertised by `avail`, avoiding redundant re-downloads on manual re-checks.
    pub fn matches_available(&self, avail: &AvailableUpdate) -> bool {
        self.staged_path.is_file()
            && self.version == avail.version
            && self.build_number == avail.build_number
            && same_git_sha(&self.git_sha, &avail.git_sha)
    }
}

pub fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn same_git_sha(local_sha: &str, remote_sha: &str) -> bool {
    let l = local_sha.trim();
    let r = remote_sha.trim();
    if l.is_empty()
        || r.is_empty()
        || l.eq_ignore_ascii_case("local")
        || r.eq_ignore_ascii_case("local")
    {
        return false;
    }
    if l.eq_ignore_ascii_case(r) {
        return true;
    }
    // `git rev-parse --short=7` can expand to 8+ chars while CI uses 7 chars; compare
    // case-insensitively on prefix when both are >= 7 hex characters.
    let l_low = l.to_ascii_lowercase();
    let r_low = r.to_ascii_lowercase();
    l_low.len() >= 7
        && r_low.len() >= 7
        && l_low.chars().all(|c| c.is_ascii_hexdigit())
        && r_low.chars().all(|c| c.is_ascii_hexdigit())
        && (l_low.starts_with(&r_low) || r_low.starts_with(&l_low))
}

/// Evaluates whether `remote` is strictly newer than `local`, while rejecting any
/// cross-channel manifest (`staging` <-> `stable`) cleanly.
pub fn is_manifest_newer(local: &BuildMetadata, remote: &OtaManifest) -> Result<bool, String> {
    if !remote.channel.trim().eq_ignore_ascii_case(local.channel.as_str()) {
        return Err(format!(
            "Refusing cross-channel manifest '{}' on '{}' build",
            remote.channel,
            local.channel.as_str()
        ));
    }

    let local_ver = parse_semver_triple(local.package_version)
        .ok_or_else(|| format!("Invalid local package version '{}'", local.package_version))?;
    let remote_ver = match local.channel {
        // Stable releases are keyed by the release tag version first so a tag bump
        // is honored even if `base_version` lagged, then fall back to `base_version`.
        UpdateChannel::Stable => parse_semver_triple(&remote.version)
            .or_else(|| parse_semver_triple(&remote.base_version)),
        UpdateChannel::Staging => parse_semver_triple(&remote.base_version)
            .or_else(|| parse_semver_triple(&remote.version)),
    }
    .ok_or_else(|| format!("Invalid remote version '{}'", remote.version))?;

    match local.channel {
        UpdateChannel::Stable => Ok(remote_ver > local_ver),
        UpdateChannel::Staging => {
            if remote_ver > local_ver {
                return Ok(true);
            }
            if remote_ver < local_ver {
                return Ok(false);
            }
            if remote.build_number == 0 {
                return Ok(false);
            }
            let same_sha = same_git_sha(local.git_sha, &remote.git_sha);
            if local.build_number == 0 {
                // Local manually built staging binary adopting CI OTA feed.
                return Ok(!same_sha);
            }
            Ok(remote.build_number > local.build_number && !same_sha)
        }
    }
}

pub fn validate_release_url(url: &str, allow_loopback: bool) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(format!(
            "Blocked malformed OTA download URL '{}'",
            trimmed
        ));
    }
    if (trimmed.starts_with(ALLOWED_RELEASE_DOWNLOAD_PREFIX)
        || trimmed.starts_with(ALLOWED_RELEASE_LATEST_DOWNLOAD_PREFIX))
        && trimmed.starts_with(ALLOWED_RELEASE_URL_PREFIX)
    {
        return Ok(());
    }
    if allow_loopback
        && (trimmed.starts_with("http://127.0.0.1:") || trimmed.starts_with("http://localhost:"))
    {
        return Ok(());
    }
    Err(format!(
        "Blocked untrusted OTA download URL '{}': must target official GitHub Releases",
        trimmed
    ))
}

fn validate_sha256_hex(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "Update manifest has invalid SHA-256 digest '{}'",
            trimmed
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub fn validate_executable_magic(header: &[u8]) -> bool {
    #[cfg(target_os = "windows")]
    {
        header.len() >= 2 && &header[..2] == b"MZ"
    }
    #[cfg(target_os = "linux")]
    {
        header.len() >= 4 && &header[..4] == b"\x7FELF"
    }
    #[cfg(target_os = "macos")]
    {
        header.len() >= 4
            && (&header[..4] == b"\xCF\xFA\xED\xFE"
                || &header[..4] == b"\xFE\xED\xFA\xCF"
                || &header[..4] == b"\xCA\xFE\xBA\xBE")
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        !header.is_empty()
    }
}

/// Checks the configured GitHub Releases JSON feed for a newer build on the current channel.
pub async fn check_for_updates(
    local: &BuildMetadata,
    manifest_url_override: Option<&str>,
) -> Result<UpdateCheckOutcome, String> {
    let url = manifest_url_override.unwrap_or_else(|| local.channel.manifest_url());
    let client = shared_http_client()?;

    let resp = client
        .get(url)
        .header("User-Agent", format!("Sotto/{}", local.display_version()))
        .header("Accept", "application/json")
        .header("Cache-Control", "no-cache")
        .header("Pragma", "no-cache")
        .timeout(UPDATE_HTTP_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Update check request failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Update server returned HTTP {}", resp.status()));
    }

    let manifest: OtaManifest = resp
        .json()
        .await
        .map_err(|e| format!("Invalid update manifest JSON: {}", e))?;

    if !is_manifest_newer(local, &manifest)? {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_version: manifest.version,
        });
    }

    let platform_key = current_platform_target_key();
    let target = manifest
        .targets
        .get(platform_key)
        .cloned()
        .ok_or_else(|| format!("Release manifest lacks binary for '{}'", platform_key))?;

    let allow_loopback = manifest_url_override.is_some();
    validate_release_url(&target.url, allow_loopback)?;
    let _ = validate_sha256_hex(&target.sha256)?;
    if let Some(ref arch_url) = target.archive_url {
        validate_release_url(arch_url, allow_loopback)?;
    }
    if let Some(ref arch_sha) = target.archive_sha256 {
        let _ = validate_sha256_hex(arch_sha)?;
    }

    Ok(UpdateCheckOutcome::Available(AvailableUpdate {
        channel: local.channel,
        version: manifest.version,
        build_number: manifest.build_number,
        git_sha: manifest.git_sha,
        published_at: manifest.published_at,
        notes: manifest.notes,
        target,
    }))
}

pub fn check_install_dir_writable(exe_dir: &Path) -> Result<(), String> {
    let probe = exe_dir.join(format!(".sotto_ota_probe_{}", std::process::id()));
    match File::create(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "Install folder '{}' is not writable ({}). Move Sotto to a user-writable folder (e.g. %LOCALAPPDATA%\\Sotto or ~/.local/bin) for automatic OTA updates.",
            exe_dir.display(),
            e
        )),
    }
}

pub fn staged_new_path_for(target_exe: &Path) -> PathBuf {
    let name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sotto");
    target_exe.with_file_name(format!("{}.new", name))
}

pub fn staged_archive_path_for(target_exe: &Path) -> PathBuf {
    let name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sotto");
    target_exe.with_file_name(format!("{}.new.zip", name))
}

pub fn backup_old_path_for(target_exe: &Path) -> PathBuf {
    let name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sotto");
    target_exe.with_file_name(format!("{}.old", name))
}

/// Resolves the live executable path, stripping Linux `/proc/self/exe`'s
/// ` (deleted)` kernel suffix if the binary was externally unlinked/replaced.
pub fn resolve_live_exe_path(exe_path: PathBuf) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if let Some(name) = exe_path.file_name().and_then(|s| s.to_str()) {
            if let Some(stripped) = name.strip_suffix(" (deleted)") {
                if !stripped.is_empty() {
                    return exe_path.with_file_name(stripped);
                }
            }
        }
    }
    exe_path
}

pub fn current_live_exe_path() -> Result<PathBuf, String> {
    std::env::current_exe()
        .map(resolve_live_exe_path)
        .map_err(|e| format!("Failed locating current exe: {}", e))
}

struct StagedFileGuard {
    path: PathBuf,
    armed: bool,
}

impl StagedFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Downloads `update` next to the active executable, verifying byte size, SHA-256, and
/// OS executable magic bytes before returning a `StagedUpdate` ready for swap.
pub async fn download_and_stage<F>(
    update: &AvailableUpdate,
    on_progress: F,
) -> Result<StagedUpdate, String>
where
    F: FnMut(u64, u64),
{
    let current_exe = current_live_exe_path()?;
    download_and_stage_for_exe(&current_exe, update, false, on_progress).await
}

/// Streams `url` to `dest_path` with retries, byte-size bounds, optional executable
/// magic validation, and SHA-256 verification. Cleans up partial files on failure.
async fn stream_url_to_file<F>(
    client: &reqwest::Client,
    url: &str,
    expected_size: u64,
    expected_sha: &str,
    dest_path: &Path,
    require_exe_magic: bool,
    on_progress: &mut F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    let mut last_err = String::new();
    for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
        let _ = fs::remove_file(dest_path);
        let mut staged_guard = StagedFileGuard::new(dest_path.to_path_buf());

        let resp = match tokio::time::timeout(
            DOWNLOAD_CONNECT_TIMEOUT,
            client
                .get(url)
                .header("User-Agent", "Sotto-Updater")
                .header("Cache-Control", "no-cache")
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                last_err = format!("Failed downloading update: {}", e);
                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(last_err);
            }
            Err(_) => {
                last_err = "Timed out waiting for update download headers".to_string();
                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let msg = format!("Update download returned HTTP {}", status);
            let retryable = status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::REQUEST_TIMEOUT;
            if retryable && attempt < DOWNLOAD_MAX_ATTEMPTS {
                last_err = msg;
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                continue;
            }
            return Err(msg);
        }

        let expected_total = expected_size.max(resp.content_length().unwrap_or(0));

        let mut file = File::create(dest_path)
            .map_err(|e| format!("Failed creating staged file {:?}: {}", dest_path, e))?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut header_buf = [0u8; 8];
        let mut header_len = 0usize;
        let mut resp = resp;
        let mut retry_stream_err: Option<String> = None;

        loop {
            match tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    downloaded = downloaded.saturating_add(chunk.len() as u64);
                    if expected_size > 0 && downloaded > expected_size {
                        return Err(format!(
                            "Update size mismatch: stream exceeded expected {} bytes",
                            expected_size
                        ));
                    }
                    if header_len < header_buf.len() {
                        let take = (header_buf.len() - header_len).min(chunk.len());
                        header_buf[header_len..header_len + take].copy_from_slice(&chunk[..take]);
                        header_len += take;
                    }
                    file.write_all(&chunk)
                        .map_err(|e| format!("Disk write error staging update: {}", e))?;
                    hasher.update(&chunk);
                    on_progress(downloaded, expected_total);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    retry_stream_err = Some(format!("Download stream interrupted: {}", e));
                    break;
                }
                Err(_) => {
                    retry_stream_err =
                        Some("Update download stalled (no data received for 30s)".to_string());
                    break;
                }
            }
        }

        let _ = file.sync_all();
        drop(file);

        if let Some(msg) = retry_stream_err {
            last_err = msg;
            drop(staged_guard);
            if attempt < DOWNLOAD_MAX_ATTEMPTS {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                continue;
            }
            return Err(last_err);
        }

        if downloaded == 0 || (expected_size > 0 && downloaded != expected_size) {
            return Err(format!(
                "Update size mismatch: got {} bytes, expected {} bytes",
                downloaded, expected_size
            ));
        }

        if require_exe_magic && !validate_executable_magic(&header_buf[..header_len]) {
            return Err("Downloaded file is not a valid executable binary".to_string());
        }

        let digest = hasher.finalize();
        let actual_sha = to_lower_hex(digest.as_ref());
        if actual_sha != expected_sha {
            return Err(format!(
                "SHA-256 verification failed: got {}, expected {}",
                actual_sha, expected_sha
            ));
        }

        staged_guard.disarm();
        return Ok(());
    }

    Err(if last_err.is_empty() {
        "Failed downloading update".to_string()
    } else {
        last_err
    })
}

/// Extracts the single executable binary from `archive_path` into `dest_exe_path`,
/// enforcing uncompressed byte bounds, OS magic bytes, and final SHA-256 verification.
fn extract_binary_from_zip(
    archive_path: &Path,
    dest_exe_path: &Path,
    expected_size: u64,
    expected_sha: &str,
) -> Result<(), String> {
    let _ = fs::remove_file(dest_exe_path);
    let mut out_guard = StagedFileGuard::new(dest_exe_path.to_path_buf());

    let archive_file = File::open(archive_path)
        .map_err(|e| format!("Failed opening staged zip archive {:?}: {}", archive_path, e))?;
    let mut archive = zip::ZipArchive::new(archive_file)
        .map_err(|e| format!("Invalid OTA zip archive: {}", e))?;

    let mut file_index: Option<usize> = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed reading zip entry {}: {}", i, e))?;
        if entry.is_file() {
            file_index = Some(i);
            break;
        }
    }
    let idx = file_index.ok_or_else(|| "OTA zip archive contains no executable entry".to_string())?;
    let mut entry = archive
        .by_index(idx)
        .map_err(|e| format!("Failed opening zip executable entry: {}", e))?;

    if expected_size > 0 && entry.size() != expected_size {
        return Err(format!(
            "Extracted binary size header mismatch: {} != {}",
            entry.size(),
            expected_size
        ));
    }

    let mut out_file = File::create(dest_exe_path)
        .map_err(|e| format!("Failed creating extracted binary {:?}: {}", dest_exe_path, e))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    let mut header_buf = [0u8; 8];
    let mut header_len = 0usize;
    let mut buf = [0u8; 64 * 1024];

    loop {
        let n = entry
            .read(&mut buf)
            .map_err(|e| format!("Failed decompressing OTA binary: {}", e))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if expected_size > 0 && written > expected_size {
            return Err(format!(
                "Decompressed binary exceeded expected {} bytes",
                expected_size
            ));
        }
        if header_len < header_buf.len() {
            let take = (header_buf.len() - header_len).min(n);
            header_buf[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        out_file
            .write_all(&buf[..n])
            .map_err(|e| format!("Disk write error extracting OTA binary: {}", e))?;
        hasher.update(&buf[..n]);
    }

    let _ = out_file.sync_all();
    drop(out_file);

    if written == 0 || (expected_size > 0 && written != expected_size) {
        return Err(format!(
            "Extracted binary size mismatch: got {} bytes, expected {} bytes",
            written, expected_size
        ));
    }
    if !validate_executable_magic(&header_buf[..header_len]) {
        return Err("Extracted archive entry is not a valid executable binary".to_string());
    }

    let actual_sha = to_lower_hex(hasher.finalize().as_ref());
    if actual_sha != expected_sha {
        return Err(format!(
            "Extracted binary SHA-256 mismatch: got {}, expected {}",
            actual_sha, expected_sha
        ));
    }

    out_guard.disarm();
    Ok(())
}

pub async fn download_and_stage_for_exe<F>(
    target_exe: &Path,
    update: &AvailableUpdate,
    allow_loopback: bool,
    mut on_progress: F,
) -> Result<StagedUpdate, String>
where
    F: FnMut(u64, u64),
{
    validate_release_url(&update.target.url, allow_loopback)?;
    let expected_sha = validate_sha256_hex(&update.target.sha256)?;
    let exe_dir = target_exe
        .parent()
        .ok_or_else(|| "Target executable path has no parent directory".to_string())?;
    check_install_dir_writable(exe_dir)?;

    let staged_path = staged_new_path_for(target_exe);
    let archive_path = staged_archive_path_for(target_exe);
    let _ = fs::remove_file(&staged_path);
    let _ = fs::remove_file(&archive_path);
    let client = shared_http_client()?;

    let mut staged_from_archive = false;
    if let (Some(ref arch_url), Some(ref arch_sha_raw)) =
        (&update.target.archive_url, &update.target.archive_sha256)
    {
        if validate_release_url(arch_url, allow_loopback).is_ok() {
            if let Ok(arch_sha) = validate_sha256_hex(arch_sha_raw) {
                let arch_size = update.target.archive_size.unwrap_or(0);
                let arch_res = match stream_url_to_file(
                    client,
                    arch_url,
                    arch_size,
                    &arch_sha,
                    &archive_path,
                    false,
                    &mut on_progress,
                )
                .await
                {
                    Ok(()) => extract_binary_from_zip(
                        &archive_path,
                        &staged_path,
                        update.target.size,
                        &expected_sha,
                    ),
                    Err(e) => Err(e),
                };
                let _ = fs::remove_file(&archive_path);
                match arch_res {
                    Ok(()) => staged_from_archive = true,
                    Err(e) => {
                        eprintln!(
                            "[Updater Notice] Compressed archive path failed ({}); falling back to direct binary download...",
                            e
                        );
                        let _ = fs::remove_file(&staged_path);
                    }
                }
            }
        }
    }

    if !staged_from_archive {
        stream_url_to_file(
            client,
            &update.target.url,
            update.target.size,
            &expected_sha,
            &staged_path,
            true,
            &mut on_progress,
        )
        .await?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&staged_path, perms)
            .map_err(|e| format!("Failed marking update executable: {}", e))?;
    }

    Ok(StagedUpdate {
        version: update.version.clone(),
        build_number: update.build_number,
        git_sha: update.git_sha.clone(),
        notes: update.notes.clone(),
        staged_path,
        target_exe: target_exe.to_path_buf(),
    })
}

fn select_available_backup_path(target_exe: &Path) -> PathBuf {
    let default_old = backup_old_path_for(target_exe);
    if !default_old.exists() || fs::remove_file(&default_old).is_ok() {
        return default_old;
    }
    let pid = std::process::id();
    let base_name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sotto");
    for suffix in 0..16u32 {
        let candidate = if suffix == 0 {
            target_exe.with_file_name(format!("{}.old.{}", base_name, pid))
        } else {
            target_exe.with_file_name(format!("{}.old.{}.{}", base_name, pid, suffix))
        };
        if !candidate.exists() || fs::remove_file(&candidate).is_ok() {
            return candidate;
        }
    }
    default_old
}

/// Atomically swaps `staged.staged_path` into `staged.target_exe`, returning the backup path
/// (when created) so a subsequent launch failure can roll back cleanly.
pub fn swap_staged_binary_with_backup(staged: &StagedUpdate) -> Result<Option<PathBuf>, String> {
    if !staged.staged_path.is_file() {
        return Err("Staged update file missing on disk".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        let old_path = select_available_backup_path(&staged.target_exe);
        fs::rename(&staged.target_exe, &old_path)
            .map_err(|e| format!("Failed moving active executable aside: {}", e))?;

        if let Err(e) = fs::rename(&staged.staged_path, &staged.target_exe) {
            let _ = fs::rename(&old_path, &staged.target_exe);
            return Err(format!("Failed activating updated executable: {}", e));
        }
        Ok(Some(old_path))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let old_path = select_available_backup_path(&staged.target_exe);
        let backup = if staged.target_exe.exists() && fs::hard_link(&staged.target_exe, &old_path).is_ok()
        {
            Some(old_path)
        } else {
            None
        };
        if let Err(e) = fs::rename(&staged.staged_path, &staged.target_exe) {
            if let Some(ref b) = backup {
                let _ = fs::remove_file(b);
            }
            return Err(format!("Failed replacing executable: {}", e));
        }
        Ok(backup)
    }
}

/// Atomically swaps `staged.staged_path` into `staged.target_exe`.
/// On Windows, renames the running `.exe` to `.old` first on the same NTFS volume, then
/// moves `.new` into place (automatically rolling back `.old` on rename failure).
pub fn swap_staged_binary(staged: &StagedUpdate) -> Result<(), String> {
    swap_staged_binary_with_backup(staged).map(|_| ())
}

/// Restores the backup executable after a post-swap spawn failure so disk never stays
/// pointing at an unlaunchable binary.
pub fn rollback_swapped_binary(
    staged: &StagedUpdate,
    backup_path: Option<&Path>,
) -> Result<(), String> {
    let Some(backup) = backup_path else {
        return Err("No backup binary available to roll back".to_string());
    };
    if !backup.is_file() {
        return Err(format!("Backup binary {:?} is missing", backup));
    }
    if staged.target_exe.exists() && !staged.staged_path.exists() {
        let _ = fs::rename(&staged.target_exe, &staged.staged_path);
    } else if staged.target_exe.exists() {
        let _ = fs::remove_file(&staged.target_exe);
    }
    fs::rename(backup, &staged.target_exe)
        .map_err(|e| format!("Failed restoring backup binary {:?}: {}", backup, e))
}

/// Spawns the newly swapped binary after releasing locks, optionally keeping it silent in
/// `--startup` tray mode for unattended 5-minute idle updates, or passing handoff metadata
/// so an interactive update keeps a seamless always-on-top loading screen across the swap.
pub fn spawn_updated_binary_with_handoff(
    staged: &StagedUpdate,
    silent_background: bool,
    handoff_port: Option<u16>,
) -> Result<(), String> {
    spawn_updated_binary_with_handoff_rect(staged, silent_background, handoff_port, None)
}

/// Same as [`spawn_updated_binary_with_handoff`], plus an optional Win32 physical
/// rectangle `(x, y, width, height)` so the replacement window opens pixel-identically
/// over the parent loading screen without jumping or flashing.
pub fn spawn_updated_binary_with_handoff_rect(
    staged: &StagedUpdate,
    silent_background: bool,
    handoff_port: Option<u16>,
    handoff_rect: Option<(i32, i32, i32, i32)>,
) -> Result<(), String> {
    let mut cmd = Command::new(&staged.target_exe);
    cmd.arg(format!("--updated-from={}", std::process::id()));
    if silent_background {
        cmd.arg("--startup");
    } else {
        cmd.arg(format!("--update-handoff={}", staged.version));
        if let Some(port) = handoff_port {
            cmd.arg(format!("--handoff-port={}", port));
        }
        if let Some((x, y, w, h)) = handoff_rect {
            if w >= 200 && h >= 200 {
                cmd.arg(format!("--handoff-rect={x},{y},{w},{h}"));
            }
        }
    }
    cmd.spawn()
        .map_err(|e| format!("Failed launching updated Sotto binary: {}", e))?;
    Ok(())
}

/// Spawns the newly swapped binary after releasing locks, optionally keeping it silent in
/// `--startup` tray mode for unattended 5-minute idle updates.
pub fn spawn_updated_binary(staged: &StagedUpdate, silent_background: bool) -> Result<(), String> {
    spawn_updated_binary_with_handoff(staged, silent_background, None)
}

pub fn parse_update_handoff_version(args: &[String]) -> Option<String> {
    for arg in args {
        if let Some(v) = arg.strip_prefix("--update-handoff=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn parse_handoff_port(args: &[String]) -> Option<u16> {
    for arg in args {
        if let Some(v) = arg.strip_prefix("--handoff-port=") {
            if let Ok(port) = v.trim().parse::<u16>() {
                if port > 0 {
                    return Some(port);
                }
            }
        }
    }
    None
}

pub fn parse_handoff_rect(args: &[String]) -> Option<(i32, i32, i32, i32)> {
    for arg in args {
        if let Some(v) = arg.strip_prefix("--handoff-rect=") {
            let mut parts = v.trim().split(',');
            let x = parts.next()?.parse::<i32>().ok()?;
            let y = parts.next()?.parse::<i32>().ok()?;
            let w = parts.next()?.parse::<i32>().ok()?;
            let h = parts.next()?.parse::<i32>().ok()?;
            if parts.next().is_none() && w >= 200 && h >= 200 {
                return Some((x, y, w, h));
            }
        }
    }
    None
}

/// Signals the predecessor process's ephemeral loopback listener that the new
/// update loading screen is painted on screen so the predecessor can exit cleanly.
pub fn signal_handoff_ready(port: u16) {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
        let _ = stream.write_all(b"READY\n");
        let _ = stream.flush();
    }
}

/// Waits briefly for a replaced predecessor process to exit when `--updated-from=<pid>` is passed.
pub fn wait_for_predecessor_if_updated(args: &[String]) {
    if let Some(pid) = parse_updated_from_pid(args) {
        wait_for_pid_exit(pid, Duration::from_millis(5000));
    }
}

/// Waits briefly for a replaced predecessor process to exit (if `--updated-from=<pid>` was
/// passed) and cleans up leftover `*.old*` / `*.new` artifacts next to `current_exe`.
pub fn handle_post_update_startup(args: &[String]) {
    wait_for_predecessor_if_updated(args);
    if let Ok(exe) = current_live_exe_path() {
        cleanup_stale_update_files_near(&exe);
    }
}

pub fn cleanup_stale_update_files_near(exe_path: &Path) {
    let old = backup_old_path_for(exe_path);
    if old.exists() {
        for _ in 0..5 {
            if fs::remove_file(&old).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }
    if let (Some(parent), Some(exe_name)) = (
        exe_path.parent(),
        exe_path.file_name().and_then(|s| s.to_str()),
    ) {
        let old_prefix = format!("{}.old.", exe_name);
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(s) = name.to_str() {
                    if s.starts_with(&old_prefix) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
    let staged = staged_new_path_for(exe_path);
    if staged.exists() {
        let _ = fs::remove_file(&staged);
    }
    let staged_zip = staged_archive_path_for(exe_path);
    if staged_zip.exists() {
        let _ = fs::remove_file(&staged_zip);
    }
}

pub fn parse_updated_from_pid(args: &[String]) -> Option<u32> {
    for arg in args {
        if let Some(v) = arg.strip_prefix("--updated-from=") {
            if let Ok(pid) = v.trim().parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

fn wait_for_pid_exit(pid: u32, max_wait: Duration) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !handle.is_null() {
                let ms = max_wait.as_millis().min(u32::MAX as u128) as u32;
                let _ = WaitForSingleObject(handle, ms) == WAIT_OBJECT_0;
                CloseHandle(handle);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let start = std::time::Instant::now();
        let proc_dir = PathBuf::from(format!("/proc/{}", pid));
        while proc_dir.exists() && start.elapsed() < max_wait {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let start = std::time::Instant::now();
        let pid_str = pid.to_string();
        while start.elapsed() < max_wait {
            let alive = Command::new("kill")
                .args(["-0", &pid_str])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn to_lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(
        channel: UpdateChannel,
        pkg: &'static str,
        build: u64,
        sha: &'static str,
    ) -> BuildMetadata {
        BuildMetadata {
            package_version: pkg,
            channel,
            is_ci_build: true,
            build_number: build,
            git_sha: sha,
            build_utc: "2026-12-03T00:00:00Z",
            telemetry_compiled: channel == UpdateChannel::Staging,
        }
    }

    fn manifest(
        channel: &str,
        ver: &str,
        base: &str,
        build: u64,
        sha: &str,
    ) -> OtaManifest {
        OtaManifest {
            channel: channel.to_string(),
            version: ver.to_string(),
            base_version: base.to_string(),
            build_number: build,
            git_sha: sha.to_string(),
            published_at: "2026-12-03T12:00:00Z".to_string(),
            telemetry_enabled: channel == "staging",
            notes: "Changelog notes".to_string(),
            targets: HashMap::new(),
        }
    }

    #[test]
    fn rejects_cross_channel_manifests() {
        let local_staging = meta(UpdateChannel::Staging, "0.1.3", 10, "aaa1111");
        let stable_m = manifest("stable", "0.2.0", "0.2.0", 99, "bbb2222");
        assert!(is_manifest_newer(&local_staging, &stable_m).is_err());

        let local_stable = meta(UpdateChannel::Stable, "0.1.3", 10, "aaa1111");
        let staging_m = manifest("staging", "0.1.4-staging.99", "0.1.4", 99, "bbb2222");
        assert!(is_manifest_newer(&local_stable, &staging_m).is_err());
    }

    #[test]
    fn staging_compares_monotonic_build_number_without_version_bump() {
        let local = meta(UpdateChannel::Staging, "0.1.3", 142, "111aaaa");

        let newer = manifest("staging", "0.1.3-staging.143", "0.1.3", 143, "222bbbb");
        assert_eq!(is_manifest_newer(&local, &newer), Ok(true));

        // Same git commit re-run in CI must not cause infinite download loop
        let same_commit = manifest("staging", "0.1.3-staging.144", "0.1.3", 144, "111aaaa");
        assert_eq!(is_manifest_newer(&local, &same_commit), Ok(false));

        let older = manifest("staging", "0.1.3-staging.141", "0.1.3", 141, "000zzzz");
        assert_eq!(is_manifest_newer(&local, &older), Ok(false));
    }

    #[test]
    fn stable_compares_semver_only() {
        let local = meta(UpdateChannel::Stable, "0.1.3", 50, "111aaaa");
        let newer = manifest("stable", "0.1.4", "0.1.4", 60, "222bbbb");
        let same = manifest("stable", "0.1.3", "0.1.3", 99, "222bbbb");
        assert_eq!(is_manifest_newer(&local, &newer), Ok(true));
        assert_eq!(is_manifest_newer(&local, &same), Ok(false));
    }

    #[test]
    fn validates_github_release_urls_and_rejects_untrusted_hosts() {
        assert!(validate_release_url(
            "https://github.com/criticalstrike18/sotto/releases/download/staging-latest/sotto-windows-staging.exe",
            false
        )
        .is_ok());
        assert!(validate_release_url(
            "https://github.com/criticalstrike18/sotto/releases/latest/download/stable-manifest.json",
            false
        )
        .is_ok());
        assert!(validate_release_url(
            "https://github.com/criticalstrike18/sotto/releases/download/../../evil/payload.exe",
            false
        )
        .is_err());
        assert!(validate_release_url("http://github.com/criticalstrike18/sotto/releases/latest", false).is_err());
        assert!(validate_release_url("https://evil.example.com/payload.exe", false).is_err());
    }

    #[test]
    fn semver_parser_rejects_extra_segments_and_sha_prefix_matches_short_expansion() {
        assert_eq!(parse_semver_triple("v0.1.3-staging.42"), Some((0, 1, 3)));
        assert_eq!(parse_semver_triple("0.1.3.4"), None);
        assert!(same_git_sha("abc1234f", "ABC1234"));
        assert!(!same_git_sha("local", "local"));

        // StagedUpdate::matches_available requires file existence plus exact version/build/sha match.
        let dir = std::env::temp_dir().join(format!("sotto_match_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let staged_file = dir.join("sotto.exe.new");
        fs::write(&staged_file, b"MZ").unwrap();
        let staged = StagedUpdate {
            version: "0.1.3-staging.50".to_string(),
            build_number: 50,
            git_sha: "abc1234".to_string(),
            notes: String::new(),
            staged_path: staged_file.clone(),
            target_exe: dir.join("sotto.exe"),
        };
        let same_avail = AvailableUpdate {
            channel: UpdateChannel::Staging,
            version: "0.1.3-staging.50".to_string(),
            build_number: 50,
            git_sha: "abc1234f".to_string(),
            published_at: String::new(),
            notes: String::new(),
            target: OtaTarget {
                url: "https://github.com/criticalstrike18/sotto/releases/download/staging-latest/sotto-windows-staging.exe".to_string(),
                sha256: "a".repeat(64),
                size: 2,
                archive_url: None,
                archive_sha256: None,
                archive_size: None,
            },
        };
        assert!(staged.matches_available(&same_avail));
        let mut newer_avail = same_avail.clone();
        newer_avail.build_number = 51;
        newer_avail.version = "0.1.3-staging.51".to_string();
        assert!(!staged.matches_available(&newer_avail));
        let _ = fs::remove_dir_all(&dir);

        // Stable release prefers tag `version` over lagging `base_version`.
        let local_stable = meta(UpdateChannel::Stable, "0.1.3", 10, "111aaaa");
        let tagged_bump = manifest("stable", "0.1.4", "0.1.3", 20, "222bbbb");
        assert_eq!(is_manifest_newer(&local_stable, &tagged_bump), Ok(true));
    }

    #[test]
    fn cleans_up_partial_staged_file_on_stream_drop_and_rolls_back_swap() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!(
            "sotto_ota_edge_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target_exe = dir.join("sotto-windows.exe");
        #[cfg(target_os = "windows")]
        let old_bytes = b"MZ_OLD_V1".to_vec();
        #[cfg(not(target_os = "windows"))]
        let old_bytes = b"\x7FELF_OLD_V1".to_vec();
        fs::write(&target_exe, &old_bytes).unwrap();

        // 1. Stream sends more bytes than declared `size`: must abort early and leave zero `.new` on disk.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let body = b"MZ_OVERSIZED_PAYLOAD_LONGER_THAN_EXPECTED";
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(hdr.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        let avail = AvailableUpdate {
            channel: UpdateChannel::Staging,
            version: "0.1.3-staging.250".to_string(),
            build_number: 250,
            git_sha: "deadbee".to_string(),
            published_at: String::new(),
            notes: String::new(),
            target: OtaTarget {
                url: format!("http://{}/sotto.exe", addr),
                sha256: "0".repeat(64),
                size: 8,
                archive_url: None,
                archive_sha256: None,
                archive_size: None,
            },
        };

        let rt = crate::router::shared_runtime().unwrap();
        let err = rt
            .block_on(download_and_stage_for_exe(&target_exe, &avail, true, |_, _| {}))
            .unwrap_err();
        server.join().unwrap();
        assert!(err.contains("exceeded expected"), "unexpected err: {err}");
        assert!(
            !staged_new_path_for(&target_exe).exists(),
            "partial .new file must be deleted on error"
        );

        // 2. Swap + rollback restores original binary & staged file cleanly.
        #[cfg(target_os = "windows")]
        let new_bytes = b"MZ_NEW_V2".to_vec();
        #[cfg(not(target_os = "windows"))]
        let new_bytes = b"\x7FELF_NEW_V2".to_vec();
        let staged_path = staged_new_path_for(&target_exe);
        fs::write(&staged_path, &new_bytes).unwrap();
        let staged = StagedUpdate {
            version: "0.1.3-staging.250".to_string(),
            build_number: 250,
            git_sha: "deadbee".to_string(),
            notes: String::new(),
            staged_path: staged_path.clone(),
            target_exe: target_exe.clone(),
        };
        let backup = swap_staged_binary_with_backup(&staged).unwrap();
        assert_eq!(fs::read(&target_exe).unwrap(), new_bytes);
        rollback_swapped_binary(&staged, backup.as_deref()).unwrap();
        assert_eq!(fs::read(&target_exe).unwrap(), old_bytes);
        assert!(staged_path.is_file());

        // 3. Cleanup removes `.old.*` pid backups as well as `.old` and `.new`.
        let pid_old = dir.join("sotto-windows.exe.old.99999");
        fs::write(&pid_old, b"old").unwrap();
        cleanup_stale_update_files_near(&target_exe);
        assert!(!pid_old.exists());
        assert!(!staged_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_http_download_sha256_verify_and_atomic_swap_roundtrip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!(
            "sotto_ota_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target_exe = dir.join("sotto-windows.exe");
        #[cfg(target_os = "windows")]
        let old_bytes = b"MZ_OLD_BINARY_V1";
        #[cfg(target_os = "linux")]
        let old_bytes = b"\x7FELF_OLD_BINARY_V1";
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let old_bytes = b"\xCF\xFA\xED\xFE_OLD";
        fs::write(&target_exe, old_bytes).unwrap();

        #[cfg(target_os = "windows")]
        let new_bytes = b"MZ_NEW_BINARY_V2_PAYLOAD".to_vec();
        #[cfg(target_os = "linux")]
        let new_bytes = b"\x7FELF_NEW_BINARY_V2_PAYLOAD".to_vec();
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let new_bytes = b"\xCF\xFA\xED\xFE_NEW".to_vec();

        let digest = Sha256::digest(&new_bytes);
        let new_sha = to_lower_hex(digest.as_ref());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let new_bytes_srv = new_bytes.clone();
        let new_sha_srv = new_sha.clone();
        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                if idx == 0 {
                    let body = serde_json::json!({
                        "channel": "staging",
                        "version": "0.1.3-staging.200",
                        "base_version": "0.1.3",
                        "build_number": 200,
                        "git_sha": "beef999",
                        "published_at": "2026-12-03T18:00:00Z",
                        "telemetry_enabled": true,
                        "notes": "- Fix OTA pipeline",
                        "targets": {
                            current_platform_target_key(): {
                                "url": format!("http://{}/bin/sotto-new", addr),
                                "sha256": new_sha_srv,
                                "size": new_bytes_srv.len() as u64
                            }
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        new_bytes_srv.len()
                    );
                    stream.write_all(hdr.as_bytes()).unwrap();
                    stream.write_all(&new_bytes_srv).unwrap();
                }
            }
        });

        let local = meta(UpdateChannel::Staging, "0.1.3", 199, "aaaa111");
        let manifest_url = format!("http://{}/staging-manifest.json", addr);
        let rt = crate::router::shared_runtime().unwrap();

        let outcome = rt
            .block_on(check_for_updates(&local, Some(&manifest_url)))
            .expect("manifest check succeeds");
        let UpdateCheckOutcome::Available(avail) = outcome else {
            panic!("expected Available update");
        };

        let mut progress_hits = 0usize;
        let staged = rt
            .block_on(download_and_stage_for_exe(&target_exe, &avail, true, |_, _| {
                progress_hits += 1;
            }))
            .expect("download & sha256 verification succeed");
        assert!(progress_hits >= 1);

        swap_staged_binary(&staged).expect("atomic binary swap succeeds");
        server.join().unwrap();

        assert_eq!(fs::read(&target_exe).unwrap(), new_bytes);
        cleanup_stale_update_files_near(&target_exe);
        assert!(!backup_old_path_for(&target_exe).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compressed_zip_archive_download_extract_verify_and_fallback_roundtrip() {
        use std::io::{Cursor, Read, Write};
        use std::net::TcpListener;
        use zip::write::SimpleFileOptions;

        let dir = std::env::temp_dir().join(format!(
            "sotto_ota_zip_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target_exe = dir.join("sotto-windows.exe");
        #[cfg(target_os = "windows")]
        let old_bytes = b"MZ_OLD_V1".to_vec();
        #[cfg(not(target_os = "windows"))]
        let old_bytes = b"\x7FELF_OLD_V1".to_vec();
        fs::write(&target_exe, &old_bytes).unwrap();

        #[cfg(target_os = "windows")]
        let mut new_bytes = b"MZ".to_vec();
        #[cfg(target_os = "linux")]
        let mut new_bytes = b"\x7FELF".to_vec();
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let mut new_bytes = b"\xCF\xFA\xED\xFE".to_vec();
        new_bytes.extend_from_slice(&b"_COMPRESSED_PAYLOAD_BLOCK_".repeat(512));

        let exe_sha = to_lower_hex(Sha256::digest(&new_bytes).as_ref());

        // Build zip archive in memory
        let mut zip_buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut zip_buf));
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("sotto-windows-staging.exe", opts).unwrap();
            zw.write_all(&new_bytes).unwrap();
            zw.finish().unwrap();
        }
        assert!(zip_buf.len() < new_bytes.len(), "zip archive should compress repetitive binary");
        let zip_sha = to_lower_hex(Sha256::digest(&zip_buf).as_ref());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let zip_srv = zip_buf.clone();
        let zip_sha_srv = zip_sha.clone();
        let exe_sha_srv = exe_sha.clone();
        let exe_len = new_bytes.len() as u64;

        let server = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf);
                if idx == 0 {
                    let body = serde_json::json!({
                        "channel": "staging",
                        "version": "0.1.3-staging.201",
                        "base_version": "0.1.3",
                        "build_number": 201,
                        "git_sha": "cafe123",
                        "published_at": "2026-12-03T18:00:00Z",
                        "telemetry_enabled": true,
                        "notes": "- Compressed OTA",
                        "targets": {
                            current_platform_target_key(): {
                                "url": format!("http://{}/bin/raw.exe", addr),
                                "sha256": exe_sha_srv,
                                "size": exe_len,
                                "archive_url": format!("http://{}/bin/raw.exe.zip", addr),
                                "archive_sha256": zip_sha_srv,
                                "archive_size": zip_srv.len() as u64
                            }
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        zip_srv.len()
                    );
                    stream.write_all(hdr.as_bytes()).unwrap();
                    stream.write_all(&zip_srv).unwrap();
                }
            }
        });

        let local = meta(UpdateChannel::Staging, "0.1.3", 199, "aaaa111");
        let manifest_url = format!("http://{}/staging-manifest.json", addr);
        let rt = crate::router::shared_runtime().unwrap();

        let outcome = rt
            .block_on(check_for_updates(&local, Some(&manifest_url)))
            .expect("manifest check succeeds");
        let UpdateCheckOutcome::Available(avail) = outcome else {
            panic!("expected Available update");
        };

        let staged = rt
            .block_on(download_and_stage_for_exe(&target_exe, &avail, true, |_, _| {}))
            .expect("compressed archive download + extract succeeds");
        server.join().unwrap();

        assert!(!staged_archive_path_for(&target_exe).exists(), ".new.zip must be cleaned up");
        swap_staged_binary(&staged).expect("atomic swap succeeds");
        assert_eq!(fs::read(&target_exe).unwrap(), new_bytes);

        cleanup_stale_update_files_near(&target_exe);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_handoff_arg_parsing_and_tcp_ready_signal() {
        use std::net::TcpListener;

        let args = vec![
            "sotto.exe".to_string(),
            "--updated-from=1234".to_string(),
            "--update-handoff=0.1.3-staging.87".to_string(),
            "--handoff-port=54321".to_string(),
        ];
        assert_eq!(parse_updated_from_pid(&args), Some(1234));
        assert_eq!(
            parse_update_handoff_version(&args).as_deref(),
            Some("0.1.3-staging.87")
        );
        assert_eq!(parse_handoff_port(&args), Some(54321));
        assert_eq!(parse_update_handoff_version(&["sotto.exe".to_string()]), None);
        assert_eq!(parse_handoff_port(&["--handoff-port=0".to_string()]), None);
        let rect_args = vec!["sotto.exe".to_string(), "--handoff-rect=120,80,960,720".to_string()];
        assert_eq!(parse_handoff_rect(&rect_args), Some((120, 80, 960, 720)));
        assert_eq!(parse_handoff_rect(&["--handoff-rect=0,0,50,50".to_string()]), None);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 16];
            let n = stream.read(&mut buf).unwrap();
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        signal_handoff_ready(port);
        assert_eq!(waiter.join().unwrap(), "READY\n");
    }
}
