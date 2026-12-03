// Copyright (c) 2026 Sotto
// Two-Channel GitHub Releases OTA Updater (Staging CI Telemetry vs Stable Release)

use crate::router::shared_http_client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const STAGING_MANIFEST_URL: &str =
    "https://github.com/criticalstrike18/sotto/releases/download/staging-latest/staging-manifest.json";
pub const STABLE_MANIFEST_URL: &str =
    "https://github.com/criticalstrike18/sotto/releases/latest/download/stable-manifest.json";
const ALLOWED_RELEASE_URL_PREFIX: &str = "https://github.com/criticalstrike18/sotto/releases/";
const UPDATE_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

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
    pub git_sha: String,
    pub notes: String,
    pub staged_path: PathBuf,
    pub target_exe: PathBuf,
}

pub fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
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
    let remote_base = parse_semver_triple(&remote.base_version)
        .or_else(|| parse_semver_triple(&remote.version))
        .ok_or_else(|| format!("Invalid remote version '{}'", remote.version))?;

    match local.channel {
        UpdateChannel::Stable => Ok(remote_base > local_ver),
        UpdateChannel::Staging => {
            if remote_base > local_ver {
                return Ok(true);
            }
            if remote_base < local_ver {
                return Ok(false);
            }
            if remote.build_number == 0 {
                return Ok(false);
            }
            let same_sha = !local.git_sha.is_empty()
                && !remote.git_sha.is_empty()
                && remote.git_sha.eq_ignore_ascii_case(local.git_sha);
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
    if trimmed.starts_with(ALLOWED_RELEASE_URL_PREFIX) {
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

    validate_release_url(&target.url, manifest_url_override.is_some())?;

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

pub fn backup_old_path_for(target_exe: &Path) -> PathBuf {
    let name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sotto");
    target_exe.with_file_name(format!("{}.old", name))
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
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Failed locating current exe: {}", e))?;
    download_and_stage_for_exe(&current_exe, update, false, on_progress).await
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
    let exe_dir = target_exe
        .parent()
        .ok_or_else(|| "Target executable path has no parent directory".to_string())?;
    check_install_dir_writable(exe_dir)?;

    let staged_path = staged_new_path_for(target_exe);
    let _ = fs::remove_file(&staged_path);

    let client = shared_http_client()?;
    let mut resp = client
        .get(&update.target.url)
        .header("User-Agent", "Sotto-Updater")
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed downloading update: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Update download returned HTTP {}", resp.status()));
    }

    let expected_total = update
        .target
        .size
        .max(resp.content_length().unwrap_or(0));

    let mut file = File::create(&staged_path)
        .map_err(|e| format!("Failed creating staged binary {:?}: {}", staged_path, e))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut header_buf = [0u8; 8];
    let mut header_len = 0usize;

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Download stream interrupted: {}", e))?
    {
        if header_len < header_buf.len() {
            let take = (header_buf.len() - header_len).min(chunk.len());
            header_buf[header_len..header_len + take].copy_from_slice(&chunk[..take]);
            header_len += take;
        }
        file.write_all(&chunk)
            .map_err(|e| format!("Disk write error staging update: {}", e))?;
        hasher.update(&chunk);
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        on_progress(downloaded, expected_total);
    }

    let _ = file.sync_all();
    drop(file);

    let cleanup_fail = |msg: String| {
        let _ = fs::remove_file(&staged_path);
        Err(msg)
    };

    if downloaded == 0 || (update.target.size > 0 && downloaded != update.target.size) {
        return cleanup_fail(format!(
            "Update size mismatch: got {} bytes, expected {} bytes",
            downloaded, update.target.size
        ));
    }

    if !validate_executable_magic(&header_buf[..header_len]) {
        return cleanup_fail("Downloaded file is not a valid executable binary".to_string());
    }

    let digest = hasher.finalize();
    let actual_sha = to_lower_hex(digest.as_ref());
    if !actual_sha.eq_ignore_ascii_case(update.target.sha256.trim()) {
        return cleanup_fail(format!(
            "SHA-256 verification failed: got {}, expected {}",
            actual_sha, update.target.sha256
        ));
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
        git_sha: update.git_sha.clone(),
        notes: update.notes.clone(),
        staged_path,
        target_exe: target_exe.to_path_buf(),
    })
}

/// Atomically swaps `staged.staged_path` into `staged.target_exe`.
/// On Windows, renames the running `.exe` to `.old` first on the same NTFS volume, then
/// moves `.new` into place (automatically rolling back `.old` on rename failure).
pub fn swap_staged_binary(staged: &StagedUpdate) -> Result<(), String> {
    if !staged.staged_path.is_file() {
        return Err("Staged update file missing on disk".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        let old_path = backup_old_path_for(&staged.target_exe);
        let _ = fs::remove_file(&old_path);
        fs::rename(&staged.target_exe, &old_path)
            .map_err(|e| format!("Failed moving active executable aside: {}", e))?;

        if let Err(e) = fs::rename(&staged.staged_path, &staged.target_exe) {
            let _ = fs::rename(&old_path, &staged.target_exe);
            return Err(format!("Failed activating updated executable: {}", e));
        }
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        fs::rename(&staged.staged_path, &staged.target_exe)
            .map_err(|e| format!("Failed replacing executable: {}", e))
    }
}

/// Spawns the newly swapped binary after releasing locks, optionally keeping it silent in
/// `--startup` tray mode for unattended 5-minute idle updates.
pub fn spawn_updated_binary(staged: &StagedUpdate, silent_background: bool) -> Result<(), String> {
    let mut cmd = Command::new(&staged.target_exe);
    cmd.arg(format!("--updated-from={}", std::process::id()));
    if silent_background {
        cmd.arg("--startup");
    }
    cmd.spawn()
        .map_err(|e| format!("Failed launching updated Sotto binary: {}", e))?;
    Ok(())
}

/// Waits briefly for a replaced predecessor process to exit when `--updated-from=<pid>` is passed.
pub fn wait_for_predecessor_if_updated(args: &[String]) {
    if let Some(pid) = parse_updated_from_pid(args) {
        wait_for_pid_exit(pid, Duration::from_millis(3000));
    }
}

/// Waits briefly for a replaced predecessor process to exit (if `--updated-from=<pid>` was
/// passed) and cleans up leftover `*.old` / `*.new` artifacts next to `current_exe`.
pub fn handle_post_update_startup(args: &[String]) {
    wait_for_predecessor_if_updated(args);
    if let Ok(exe) = std::env::current_exe() {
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
    let staged = staged_new_path_for(exe_path);
    if staged.exists() {
        let _ = fs::remove_file(&staged);
    }
}

fn parse_updated_from_pid(args: &[String]) -> Option<u32> {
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
        assert!(validate_release_url("http://github.com/criticalstrike18/sotto/releases/latest", false).is_err());
        assert!(validate_release_url("https://evil.example.com/payload.exe", false).is_err());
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
}
