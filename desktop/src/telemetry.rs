// Copyright (c) 2026 Sotto
// Structured local telemetry & validation dataset recorder (release & debug).
//
// Writes append-only JSONL logs (`events.jsonl`, `runs.jsonl`,
// `dataset_manifest.jsonl`) plus bounded WAV audio captures under
// `%APPDATA%\Sotto\telemetry\` on a single background writer thread so UI and
// audio pipelines never block on disk I/O and zero buffers remain in RAM.

use crate::audio::wav::{encode_pcm16_to_wav, parse_wav_header};
use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_JSONL_BYTES: u64 = 25 * 1024 * 1024;
const MAX_RECORDINGS_COUNT: usize = 500;
const MAX_RECORDINGS_BYTES: u64 = 500 * 1024 * 1024;

pub const BUILD_UTC: &str = env!("SOTTO_BUILD_UTC");

static GLOBAL_ENABLED: AtomicBool = AtomicBool::new(false);
static GLOBAL_RECORDER: OnceLock<TelemetryRecorder> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Default)]
pub struct ResourceSnapshot {
    pub ram_ws_mb: f64,
    pub ram_private_mb: f64,
    pub ram_peak_ws_mb: f64,
    pub system_ram_avail_mb: u64,
    pub cpu_time_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vram_used_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vram_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_proc_vram_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_util_pct: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryStepRecord {
    pub step: String,
    pub ts_utc: String,
    pub ts_ms: u128,
    pub elapsed_ms: u64,
    pub step_duration_ms: u64,
    pub delta_ws_mb: f64,
    pub delta_priv_mb: f64,
    #[serde(flatten)]
    pub resources: ResourceSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct StepSummary {
    pub ram_peak_ws_mb: f64,
    pub ram_peak_priv_mb: f64,
    pub ram_end_ws_mb: f64,
    pub ram_end_priv_mb: f64,
    pub cpu_total_ms: u64,
    pub gpu_peak_vram_mb: Option<f64>,
    pub gpu_proc_peak_vram_mb: Option<f64>,
}

/// Collects per-step wall timings + RAM / CPU / GPU deltas across a multi-step
/// download, warmup, or recording/transcription flow.
#[derive(Debug, Clone)]
pub struct StepTrace {
    started_ms: u128,
    last_ms: u128,
    last_cpu_ms: u64,
    last_ws_mb: f64,
    last_priv_mb: f64,
    summary: StepSummary,
    steps: Vec<TelemetryStepRecord>,
}

impl StepTrace {
    pub fn start(initial_step: &str, detail: Option<Value>) -> Self {
        let now_ms = unix_timestamp_ms();
        let snap = capture_resource_snapshot();
        Self::start_with_snapshot(now_ms, snap, initial_step, detail)
    }

    pub fn start_with_snapshot(
        ts_ms: u128,
        snap: ResourceSnapshot,
        initial_step: &str,
        detail: Option<Value>,
    ) -> Self {
        let cpu_ms = snap.cpu_time_ms;
        let ws = snap.ram_ws_mb;
        let priv_mb = snap.ram_private_mb;
        let mut trace = Self {
            started_ms: ts_ms,
            last_ms: ts_ms,
            last_cpu_ms: cpu_ms,
            last_ws_mb: ws,
            last_priv_mb: priv_mb,
            summary: StepSummary {
                ram_peak_ws_mb: ws.max(snap.ram_peak_ws_mb),
                ram_peak_priv_mb: priv_mb,
                ram_end_ws_mb: ws,
                ram_end_priv_mb: priv_mb,
                cpu_total_ms: cpu_ms,
                gpu_peak_vram_mb: snap.gpu_vram_used_mb,
                gpu_proc_peak_vram_mb: snap.gpu_proc_vram_mb,
            },
            steps: Vec::new(),
        };
        trace.steps.push(TelemetryStepRecord {
            step: initial_step.to_string(),
            ts_utc: format_unix_ms_utc(ts_ms),
            ts_ms,
            elapsed_ms: 0,
            step_duration_ms: 0,
            delta_ws_mb: 0.0,
            delta_priv_mb: 0.0,
            resources: snap,
            detail,
        });
        trace
    }

    pub fn mark(&mut self, step: &str, detail: Option<Value>) -> TelemetryStepRecord {
        let now_ms = unix_timestamp_ms();
        let mut snap = capture_resource_snapshot();
        let elapsed_ms = now_ms.saturating_sub(self.started_ms) as u64;
        let step_duration_ms = now_ms.saturating_sub(self.last_ms) as u64;
        let threads = logical_cpu_count().max(1) as f64;
        let delta_cpu = snap.cpu_time_ms.saturating_sub(self.last_cpu_ms);
        if step_duration_ms >= 5 {
            let pct = ((delta_cpu as f64) / (step_duration_ms as f64 * threads)) * 100.0;
            snap.cpu_pct = Some(((pct.clamp(0.0, 100.0)) * 10.0).round() / 10.0);
        }
        let delta_ws_mb = round_tenth(snap.ram_ws_mb - self.last_ws_mb);
        let delta_priv_mb = round_tenth(snap.ram_private_mb - self.last_priv_mb);

        let record = TelemetryStepRecord {
            step: step.to_string(),
            ts_utc: format_unix_ms_utc(now_ms),
            ts_ms: now_ms,
            elapsed_ms,
            step_duration_ms,
            delta_ws_mb,
            delta_priv_mb,
            resources: snap,
            detail,
        };
        self.record_step_internal(record.clone());
        record
    }

    /// Appends a pre-measured sub-step from an inner module (such as `LocalSttEngine`),
    /// rebasing `elapsed_ms` relative to this trace's start time while preserving its delta metrics.
    pub fn push_rebased(&mut self, mut step: TelemetryStepRecord) {
        step.elapsed_ms = step.ts_ms.saturating_sub(self.started_ms) as u64;
        self.record_step_internal(step);
    }

    fn record_step_internal(&mut self, step: TelemetryStepRecord) {
        self.last_ms = step.ts_ms;
        self.last_cpu_ms = step.resources.cpu_time_ms;
        self.last_ws_mb = step.resources.ram_ws_mb;
        self.last_priv_mb = step.resources.ram_private_mb;

        self.summary.ram_peak_ws_mb = self
            .summary
            .ram_peak_ws_mb
            .max(step.resources.ram_ws_mb)
            .max(step.resources.ram_peak_ws_mb);
        self.summary.ram_peak_priv_mb = self
            .summary
            .ram_peak_priv_mb
            .max(step.resources.ram_private_mb);
        self.summary.ram_end_ws_mb = step.resources.ram_ws_mb;
        self.summary.ram_end_priv_mb = step.resources.ram_private_mb;
        self.summary.cpu_total_ms = step.resources.cpu_time_ms;
        if let Some(v) = step.resources.gpu_vram_used_mb {
            self.summary.gpu_peak_vram_mb =
                Some(self.summary.gpu_peak_vram_mb.unwrap_or(0.0).max(v));
        }
        if let Some(p) = step.resources.gpu_proc_vram_mb {
            self.summary.gpu_proc_peak_vram_mb =
                Some(self.summary.gpu_proc_peak_vram_mb.unwrap_or(0.0).max(p));
        }
        self.steps.push(step);
    }

    pub fn mark_and_emit(
        &mut self,
        event_name: &str,
        step_name: &str,
        detail: Option<Value>,
    ) -> TelemetryStepRecord {
        let rec = self.mark(step_name, detail);
        record_event(
            event_name,
            serde_json::to_value(&rec).unwrap_or_else(|_| json!({ "step": step_name })),
        );
        rec
    }

    pub fn summary(&self) -> &StepSummary {
        &self.summary
    }

    pub fn steps(&self) -> &[TelemetryStepRecord] {
        &self.steps
    }

    pub fn into_steps_and_summary(self) -> (Vec<TelemetryStepRecord>, StepSummary) {
        (self.steps, self.summary)
    }
}

fn round_tenth(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn logical_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

#[derive(Debug, Clone)]
pub struct TelemetryRunRecord {
    pub kind: String,
    pub status: String,
    pub provider: String,
    pub model: String,
    pub precision: Option<String>,
    pub backend: Option<String>,
    pub language: String,
    pub capture_mode: String,
    pub duration_ms: u32,
    pub chunk_count: usize,
    pub rms: Option<f32>,
    pub peak: Option<f32>,
    pub digital_gain: Option<f32>,
    pub transcribe_ms: u64,
    pub post_process_ms: u64,
    pub inject_ms: u64,
    pub total_ms: u64,
    pub recording_started_ms: Option<u128>,
    pub processing_started_ms: Option<u128>,
    pub output_produced_ms: Option<u128>,
    pub post_process_mode: String,
    pub post_process_llm_used: bool,
    pub target_app: String,
    pub target_exe: Option<String>,
    pub raw_transcript: String,
    pub final_transcript: String,
    pub error: Option<String>,
    pub wav_bytes: Option<Vec<u8>>,
    pub steps: Vec<TelemetryStepRecord>,
}

#[derive(Serialize)]
struct TelemetryEventRow<'a> {
    ts_utc: &'a str,
    ts_ms: u128,
    app_version: &'a str,
    build_utc: &'a str,
    app_started_utc: &'a str,
    app_started_ms: u128,
    session_id: &'a str,
    event: &'a str,
    resources: ResourceSnapshot,
    detail: Value,
}

#[derive(Serialize)]
struct TelemetryRunRow<'a> {
    run_id: &'a str,
    ts_utc: &'a str,
    ts_ms: u128,
    app_version: &'a str,
    build_utc: &'a str,
    app_started_utc: &'a str,
    app_started_ms: u128,
    recording_started_utc: Option<String>,
    recording_started_ms: Option<u128>,
    processing_started_utc: Option<String>,
    processing_started_ms: Option<u128>,
    output_produced_utc: Option<String>,
    output_produced_ms: Option<u128>,
    completed_utc: &'a str,
    session_id: &'a str,
    kind: &'a str,
    status: &'a str,
    provider: &'a str,
    model: &'a str,
    precision: Option<&'a str>,
    backend: Option<&'a str>,
    language: &'a str,
    capture_mode: &'a str,
    duration_ms: u32,
    audio_bytes: usize,
    chunk_count: usize,
    rms: Option<f32>,
    peak: Option<f32>,
    digital_gain: Option<f32>,
    transcribe_ms: u64,
    post_process_ms: u64,
    inject_ms: u64,
    total_ms: u64,
    rtfx: Option<f64>,
    ram_peak_ws_mb: f64,
    ram_peak_priv_mb: f64,
    ram_end_ws_mb: f64,
    ram_end_priv_mb: f64,
    cpu_process_total_ms: u64,
    gpu_peak_vram_mb: Option<f64>,
    gpu_proc_peak_vram_mb: Option<f64>,
    post_process_mode: &'a str,
    post_process_llm_used: bool,
    target_app: &'a str,
    target_exe: Option<&'a str>,
    raw_transcript: &'a str,
    final_transcript: &'a str,
    word_count: usize,
    char_count: usize,
    error: Option<&'a str>,
    recording_file: Option<&'a str>,
    steps: &'a [TelemetryStepRecord],
}

#[derive(Serialize)]
struct DatasetManifestRow<'a> {
    run_id: &'a str,
    ts_utc: &'a str,
    app_version: &'a str,
    build_utc: &'a str,
    app_started_utc: &'a str,
    recording_started_utc: Option<String>,
    processing_started_utc: Option<String>,
    output_produced_utc: Option<String>,
    completed_utc: &'a str,
    audio_filepath: &'a str,
    duration_ms: u32,
    duration_sec: f64,
    sample_rate: u32,
    language: &'a str,
    provider: &'a str,
    model: &'a str,
    precision: Option<&'a str>,
    backend: Option<&'a str>,
    capture_mode: &'a str,
    status: &'a str,
    raw_text: &'a str,
    clean_text: &'a str,
    word_count: usize,
    char_count: usize,
    transcribe_ms: u64,
    rtfx: Option<f64>,
    ram_peak_ws_mb: f64,
    gpu_peak_vram_mb: Option<f64>,
    target_app: &'a str,
    error: Option<&'a str>,
}

enum WriterCmd {
    Event {
        ts_utc: String,
        ts_ms: u128,
        event: String,
        resources: ResourceSnapshot,
        detail: Value,
    },
    Run {
        run_id: String,
        ts_utc: String,
        ts_ms: u128,
        end_resources: ResourceSnapshot,
        record: TelemetryRunRecord,
    },
    Flush(Sender<()>),
}

struct RetentionPolicy {
    max_jsonl_bytes: u64,
    max_recordings_count: usize,
    max_recordings_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_jsonl_bytes: MAX_JSONL_BYTES,
            max_recordings_count: MAX_RECORDINGS_COUNT,
            max_recordings_bytes: MAX_RECORDINGS_BYTES,
        }
    }
}

pub struct TelemetryRecorder {
    base_dir: PathBuf,
    enabled: Arc<AtomicBool>,
    session_id: String,
    started_ms: u128,
    started_utc: String,
    seq: AtomicU64,
    retention: RetentionPolicy,
    tx: Mutex<Option<Sender<WriterCmd>>>,
}

impl TelemetryRecorder {
    pub fn for_dir(base_dir: PathBuf, enabled: bool) -> Self {
        Self::with_retention(base_dir, enabled, RetentionPolicy::default())
    }

    fn with_retention(base_dir: PathBuf, enabled: bool, retention: RetentionPolicy) -> Self {
        let now_ms = unix_timestamp_ms();
        let started_utc = format_unix_ms_utc(now_ms);
        let pid = std::process::id();
        Self {
            base_dir,
            enabled: Arc::new(AtomicBool::new(enabled)),
            session_id: format!("s_{}_{}", now_ms, pid),
            started_ms: now_ms,
            started_utc,
            seq: AtomicU64::new(1),
            retention,
            tx: Mutex::new(None),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn telemetry_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn record_event(&self, event: &str, detail: Value) {
        if !self.is_enabled() {
            return;
        }
        let ts_ms = unix_timestamp_ms();
        let ts_utc = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let resources = capture_resource_snapshot_fast();
        self.enqueue(WriterCmd::Event {
            ts_utc,
            ts_ms,
            event: event.to_string(),
            resources,
            detail,
        });
    }

    pub fn record_run(&self, record: TelemetryRunRecord) {
        if !self.is_enabled() {
            return;
        }
        let ts_ms = unix_timestamp_ms();
        let ts_utc = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let end_resources = capture_resource_snapshot();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let run_id = format!("run_{:013}_{:05}", ts_ms, seq);
        self.enqueue(WriterCmd::Run {
            run_id,
            ts_utc,
            ts_ms,
            end_resources,
            record,
        });
    }

    pub fn flush(&self) {
        let tx_opt = match self.tx.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(tx) = tx_opt {
            let (ack_tx, ack_rx) = mpsc::channel();
            if tx.send(WriterCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(3));
            }
        }
    }

    fn enqueue(&self, cmd: WriterCmd) {
        let tx = {
            let mut guard = match self.tx.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(ref existing) = *guard {
                existing.clone()
            } else {
                let (tx, rx) = mpsc::channel();
                let dir = self.base_dir.clone();
                let session = self.session_id.clone();
                let started_ms = self.started_ms;
                let started_utc = self.started_utc.clone();
                let max_jsonl = self.retention.max_jsonl_bytes;
                let max_count = self.retention.max_recordings_count;
                let max_bytes = self.retention.max_recordings_bytes;
                let spawned = std::thread::Builder::new()
                    .name("sotto-telemetry".to_string())
                    .spawn(move || {
                        writer_loop(
                            dir,
                            session,
                            started_ms,
                            started_utc,
                            max_jsonl,
                            max_count,
                            max_bytes,
                            rx,
                        );
                    });
                if spawned.is_err() {
                    return;
                }
                *guard = Some(tx.clone());
                tx
            }
        };
        let _ = tx.send(cmd);
    }
}

pub fn default_telemetry_dir() -> PathBuf {
    crate::config::sotto_app_data_dir().join("telemetry")
}

/// Initializes process-wide telemetry from configuration. Keeps telemetry disabled
/// if `SOTTO_DISABLE_TELEMETRY=1` (or `true`) is present in the environment.
pub fn init(config_enabled: bool) {
    let env_disabled = std::env::var("SOTTO_DISABLE_TELEMETRY")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let enabled = config_enabled && !env_disabled;
    GLOBAL_ENABLED.store(enabled, Ordering::Relaxed);
    let recorder = GLOBAL_RECORDER
        .get_or_init(|| TelemetryRecorder::for_dir(default_telemetry_dir(), enabled));
    recorder.set_enabled(enabled);
}

pub fn is_enabled() -> bool {
    GLOBAL_ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(enabled: bool) {
    GLOBAL_ENABLED.store(enabled, Ordering::Relaxed);
    if let Some(rec) = GLOBAL_RECORDER.get() {
        rec.set_enabled(enabled);
    }
}

pub fn record_event(event: &str, detail: Value) {
    if !is_enabled() {
        return;
    }
    if let Some(rec) = GLOBAL_RECORDER.get() {
        rec.record_event(event, detail);
    }
}

pub fn record_run(record: TelemetryRunRecord) {
    if !is_enabled() {
        return;
    }
    if let Some(rec) = GLOBAL_RECORDER.get() {
        rec.record_run(record);
    }
}

pub fn flush() {
    if let Some(rec) = GLOBAL_RECORDER.get() {
        rec.flush();
    }
}

pub fn default_hardware_detail() -> Value {
    let hw = crate::router::hardware::detect_hardware_profile();
    json!({
        "os": hw.os,
        "arch": hw.arch,
        "ram_total_mb": hw.system_ram_total_mb,
        "ram_avail_mb": hw.system_ram_avail_mb,
        "cpu_threads": hw.cpu_threads,
        "has_avx2": hw.has_avx2,
        "preferred_backend": hw.preferred_backend.short_label(),
        "capability_summary": hw.capability_summary,
        "best_gpu": hw.best_gpu.as_ref().map(|g| json!({
            "name": g.name,
            "vram_total_mb": g.vram_total_mb,
            "is_nvidia": g.is_nvidia,
            "is_rtx_tensorrt_capable": g.is_rtx_tensorrt_capable,
        })),
        "gpus": hw.gpus.iter().map(|g| json!({
            "name": g.name,
            "vram_total_mb": g.vram_total_mb,
            "is_nvidia": g.is_nvidia,
        })).collect::<Vec<_>>(),
    })
}

/// Combines one or more 16-bit mono PCM WAV buffers cleanly into a single RIFF/WAVE payload.
pub fn stitch_wav_segments(chunks: &[Vec<u8>]) -> Option<Vec<u8>> {
    let valid_chunks: Vec<&[u8]> = chunks
        .iter()
        .map(|c| c.as_slice())
        .filter(|c| c.len() > 44)
        .collect();
    if valid_chunks.is_empty() {
        return None;
    }
    if valid_chunks.len() == 1 {
        let info = parse_wav_header(valid_chunks[0]).ok()?;
        if info.num_channels == 1 && info.bits_per_sample == 16 {
            return Some(valid_chunks[0].to_vec());
        }
        return None;
    }

    let first_info = parse_wav_header(valid_chunks[0]).ok()?;
    if first_info.num_channels != 1 || first_info.bits_per_sample != 16 {
        return None;
    }

    let mut samples: Vec<i16> = Vec::new();
    for chunk in valid_chunks {
        let info = match parse_wav_header(chunk) {
            Ok(info) => info,
            Err(_) => continue,
        };
        if info.num_channels != 1
            || info.bits_per_sample != 16
            || info.sample_rate != first_info.sample_rate
        {
            continue;
        }
        let payload_end = 44usize.saturating_add(info.data_length as usize).min(chunk.len());
        if payload_end <= 44 {
            continue;
        }
        for pair in chunk[44..payload_end].chunks_exact(2) {
            samples.push(i16::from_le_bytes([pair[0], pair[1]]));
        }
    }

    if samples.is_empty() {
        return None;
    }
    Some(encode_pcm16_to_wav(&samples, first_info.sample_rate))
}

fn unix_timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn now_unix_ms() -> u128 {
    unix_timestamp_ms()
}

pub fn format_unix_ms_utc(ms: u128) -> String {
    let millis = i64::try_from(ms).unwrap_or(0);
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub fn wav_duration_ms(wav_bytes: &[u8]) -> u32 {
    parse_wav_header(wav_bytes)
        .ok()
        .map(|info| wav_duration_ms_from_info(&info))
        .unwrap_or(0)
}

fn wav_duration_ms_from_info(info: &crate::audio::wav::WavHeaderInfo) -> u32 {
    let byte_rate = info.byte_rate.max(1) as u64;
    ((info.data_length as u64).saturating_mul(1000) / byte_rate) as u32
}

pub fn capture_resource_snapshot() -> ResourceSnapshot {
    capture_resource_snapshot_impl(true)
}

pub fn capture_resource_snapshot_fast() -> ResourceSnapshot {
    capture_resource_snapshot_impl(false)
}

fn capture_resource_snapshot_impl(include_dxgi: bool) -> ResourceSnapshot {
    let (ram_ws_mb, ram_private_mb, ram_peak_ws_mb, system_ram_avail_mb, cpu_time_ms) =
        sample_process_mem_and_cpu();
    let gpu = if include_dxgi {
        crate::router::hardware::sample_gpu_live_metrics()
    } else {
        crate::router::hardware::sample_gpu_fast_metrics()
    };
    ResourceSnapshot {
        ram_ws_mb,
        ram_private_mb,
        ram_peak_ws_mb,
        system_ram_avail_mb,
        cpu_time_ms,
        cpu_pct: None,
        gpu_vram_used_mb: gpu.vram_used_mb,
        gpu_vram_total_mb: gpu.vram_total_mb,
        gpu_proc_vram_mb: gpu.proc_vram_mb,
        gpu_util_pct: gpu.util_pct,
    }
}

#[cfg(target_os = "windows")]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn K32GetProcessMemoryInfo(
            hProcess: HANDLE,
            ppsmemCounters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let (mut ws_mb, mut priv_mb, mut peak_ws_mb) = (0.0, 0.0, 0.0);
    let mut avail_mb = 0u64;
    let mut cpu_ms = 0u64;

    unsafe {
        let proc_h = GetCurrentProcess();
        let mut pmc: ProcessMemoryCountersEx = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        if K32GetProcessMemoryInfo(proc_h, &mut pmc, pmc.cb) != 0 {
            const MIB: f64 = 1024.0 * 1024.0;
            ws_mb = round_tenth(pmc.WorkingSetSize as f64 / MIB);
            priv_mb = round_tenth(pmc.PrivateUsage as f64 / MIB);
            peak_ws_mb = round_tenth(pmc.PeakWorkingSetSize as f64 / MIB);
        }

        let mut c = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut e = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut k = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut u = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        if GetProcessTimes(proc_h, &mut c, &mut e, &mut k, &mut u) != 0 {
            let kt = ((k.dwHighDateTime as u64) << 32) | (k.dwLowDateTime as u64);
            let ut = ((u.dwHighDateTime as u64) << 32) | (u.dwLowDateTime as u64);
            cpu_ms = kt.saturating_add(ut) / 10_000;
        }

        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            avail_mb = ms.ullAvailPhys / (1024 * 1024);
        }
    }
    (ws_mb, priv_mb, peak_ws_mb, avail_mb, cpu_ms)
}

#[cfg(target_os = "linux")]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    let mut ws_mb = 0.0;
    let mut peak_ws_mb = 0.0;
    let mut priv_mb = 0.0;
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("VmRSS:") {
                let kb = v.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                ws_mb = round_tenth(kb / 1024.0);
            } else if let Some(v) = line.strip_prefix("VmHWM:") {
                let kb = v.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                peak_ws_mb = round_tenth(kb / 1024.0);
            } else if let Some(v) = line.strip_prefix("RssAnon:") {
                let kb = v.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                priv_mb = round_tenth(kb / 1024.0);
            }
        }
    }
    (ws_mb, priv_mb.max(ws_mb), peak_ws_mb.max(ws_mb), 0, 0)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    (0.0, 0.0, 0.0, 0, 0)
}

#[allow(clippy::too_many_arguments)]
fn writer_loop(
    base_dir: PathBuf,
    session_id: String,
    app_started_ms: u128,
    app_started_utc: String,
    max_jsonl_bytes: u64,
    max_recordings_count: usize,
    max_recordings_bytes: u64,
    rx: mpsc::Receiver<WriterCmd>,
) {
    let recordings_dir = base_dir.join("recordings");
    let _ = fs::create_dir_all(&recordings_dir);
    let events_path = base_dir.join("events.jsonl");
    let runs_path = base_dir.join("runs.jsonl");
    let manifest_path = base_dir.join("dataset_manifest.jsonl");
    let app_version = env!("CARGO_PKG_VERSION");

    for cmd in rx {
        match cmd {
            WriterCmd::Event {
                ts_utc,
                ts_ms,
                event,
                resources,
                detail,
            } => {
                let row = TelemetryEventRow {
                    ts_utc: &ts_utc,
                    ts_ms,
                    app_version,
                    build_utc: BUILD_UTC,
                    app_started_utc: &app_started_utc,
                    app_started_ms,
                    session_id: &session_id,
                    event: &event,
                    resources,
                    detail,
                };
                if let Ok(line) = serde_json::to_string(&row) {
                    let _ = append_jsonl_with_rotation(&events_path, &line, max_jsonl_bytes);
                }
            }
            WriterCmd::Run {
                run_id,
                ts_utc,
                ts_ms,
                end_resources,
                record,
            } => {
                let _ = fs::create_dir_all(&recordings_dir);
                let audio_bytes = record.wav_bytes.as_ref().map(|b| b.len()).unwrap_or(0);
                let wav_info = record
                    .wav_bytes
                    .as_deref()
                    .and_then(|wav| parse_wav_header(wav).ok());
                let sample_rate = wav_info
                    .as_ref()
                    .map(|h| h.sample_rate)
                    .unwrap_or(16_000);
                let effective_duration_ms = if record.duration_ms > 0 {
                    record.duration_ms
                } else if let Some(ref info) = wav_info {
                    wav_duration_ms_from_info(info)
                } else {
                    0
                };
                let recording_file = record.wav_bytes.as_deref().and_then(|wav| {
                    write_wav_and_prune(
                        &recordings_dir,
                        &run_id,
                        wav,
                        max_recordings_count,
                        max_recordings_bytes,
                    )
                });
                let word_count = record.final_transcript.split_whitespace().count();
                let char_count = record.final_transcript.chars().count();
                let recording_started_utc = record.recording_started_ms.map(format_unix_ms_utc);
                let processing_started_utc = record.processing_started_ms.map(format_unix_ms_utc);
                let output_produced_utc = record.output_produced_ms.map(format_unix_ms_utc);
                let rtfx = (effective_duration_ms > 0 && record.transcribe_ms > 0).then(|| {
                    let ratio = (effective_duration_ms as f64) / (record.transcribe_ms as f64);
                    (ratio * 100.0).round() / 100.0
                });

                let mut ram_peak_ws_mb = end_resources.ram_ws_mb.max(end_resources.ram_peak_ws_mb);
                let mut ram_peak_priv_mb = end_resources.ram_private_mb;
                let mut gpu_peak_vram_mb = end_resources.gpu_vram_used_mb;
                let mut gpu_proc_peak_vram_mb = end_resources.gpu_proc_vram_mb;
                for st in &record.steps {
                    ram_peak_ws_mb = ram_peak_ws_mb.max(st.resources.ram_ws_mb).max(st.resources.ram_peak_ws_mb);
                    ram_peak_priv_mb = ram_peak_priv_mb.max(st.resources.ram_private_mb);
                    if let Some(v) = st.resources.gpu_vram_used_mb {
                        gpu_peak_vram_mb = Some(gpu_peak_vram_mb.unwrap_or(0.0).max(v));
                    }
                    if let Some(p) = st.resources.gpu_proc_vram_mb {
                        gpu_proc_peak_vram_mb = Some(gpu_proc_peak_vram_mb.unwrap_or(0.0).max(p));
                    }
                }

                let run_row = TelemetryRunRow {
                    run_id: &run_id,
                    ts_utc: &ts_utc,
                    ts_ms,
                    app_version,
                    build_utc: BUILD_UTC,
                    app_started_utc: &app_started_utc,
                    app_started_ms,
                    recording_started_utc: recording_started_utc.clone(),
                    recording_started_ms: record.recording_started_ms,
                    processing_started_utc: processing_started_utc.clone(),
                    processing_started_ms: record.processing_started_ms,
                    output_produced_utc: output_produced_utc.clone(),
                    output_produced_ms: record.output_produced_ms,
                    completed_utc: &ts_utc,
                    session_id: &session_id,
                    kind: &record.kind,
                    status: &record.status,
                    provider: &record.provider,
                    model: &record.model,
                    precision: record.precision.as_deref(),
                    backend: record.backend.as_deref(),
                    language: &record.language,
                    capture_mode: &record.capture_mode,
                    duration_ms: effective_duration_ms,
                    audio_bytes,
                    chunk_count: record.chunk_count,
                    rms: record.rms,
                    peak: record.peak,
                    digital_gain: record.digital_gain,
                    transcribe_ms: record.transcribe_ms,
                    post_process_ms: record.post_process_ms,
                    inject_ms: record.inject_ms,
                    total_ms: record.total_ms,
                    rtfx,
                    ram_peak_ws_mb,
                    ram_peak_priv_mb,
                    ram_end_ws_mb: end_resources.ram_ws_mb,
                    ram_end_priv_mb: end_resources.ram_private_mb,
                    cpu_process_total_ms: end_resources.cpu_time_ms,
                    gpu_peak_vram_mb,
                    gpu_proc_peak_vram_mb,
                    post_process_mode: &record.post_process_mode,
                    post_process_llm_used: record.post_process_llm_used,
                    target_app: &record.target_app,
                    target_exe: record.target_exe.as_deref(),
                    raw_transcript: &record.raw_transcript,
                    final_transcript: &record.final_transcript,
                    word_count,
                    char_count,
                    error: record.error.as_deref(),
                    recording_file: recording_file.as_deref(),
                    steps: &record.steps,
                };
                if let Ok(line) = serde_json::to_string(&run_row) {
                    let _ = append_jsonl_with_rotation(&runs_path, &line, max_jsonl_bytes);
                }

                if let Some(ref rel_audio) = recording_file {
                    let ds_row = DatasetManifestRow {
                        run_id: &run_id,
                        ts_utc: &ts_utc,
                        app_version,
                        build_utc: BUILD_UTC,
                        app_started_utc: &app_started_utc,
                        recording_started_utc,
                        processing_started_utc,
                        output_produced_utc,
                        completed_utc: &ts_utc,
                        audio_filepath: rel_audio,
                        duration_ms: effective_duration_ms,
                        duration_sec: (effective_duration_ms as f64) / 1000.0,
                        sample_rate,
                        language: &record.language,
                        provider: &record.provider,
                        model: &record.model,
                        precision: record.precision.as_deref(),
                        backend: record.backend.as_deref(),
                        capture_mode: &record.capture_mode,
                        status: &record.status,
                        raw_text: &record.raw_transcript,
                        clean_text: &record.final_transcript,
                        word_count,
                        char_count,
                        transcribe_ms: record.transcribe_ms,
                        rtfx,
                        ram_peak_ws_mb,
                        gpu_peak_vram_mb,
                        target_app: &record.target_app,
                        error: record.error.as_deref(),
                    };
                    if let Ok(line) = serde_json::to_string(&ds_row) {
                        let _ = append_jsonl_with_rotation(&manifest_path, &line, max_jsonl_bytes);
                    }
                }
            }
            WriterCmd::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

fn append_jsonl_with_rotation(path: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= max_bytes && max_bytes > 0 {
            let rotated = rotated_backup_path(path);
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, rotated);
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", line)?;
    Ok(())
}

fn rotated_backup_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("log");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("jsonl");
    path.with_file_name(format!("{}.1.{}", stem, ext))
}

fn write_wav_and_prune(
    recordings_dir: &Path,
    run_id: &str,
    wav_bytes: &[u8],
    max_count: usize,
    max_total_bytes: u64,
) -> Option<String> {
    if wav_bytes.len() <= 44 {
        return None;
    }
    let filename = format!("{}.wav", run_id);
    let abs_path = recordings_dir.join(&filename);
    if fs::write(&abs_path, wav_bytes).is_err() {
        return None;
    }

    prune_recordings(recordings_dir, &filename, max_count, max_total_bytes);
    Some(format!("recordings/{}", filename))
}

fn prune_recordings(recordings_dir: &Path, keep_name: &str, max_count: usize, max_total_bytes: u64) {
    let Ok(entries) = fs::read_dir(recordings_dir) else {
        return;
    };
    let mut wavs: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut total_bytes = 0u64;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("wav") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        total_bytes = total_bytes.saturating_add(len);
        wavs.push((name, path, len));
    }

    if wavs.len() <= max_count && total_bytes <= max_total_bytes {
        return;
    }

    wavs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut remaining_count = wavs.len();
    for (name, path, len) in wavs {
        if remaining_count <= max_count && total_bytes <= max_total_bytes {
            break;
        }
        if name == keep_name {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            remaining_count = remaining_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sotto_telemetry_{}_{}_{}",
            label,
            std::process::id(),
            unix_timestamp_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_run(wav_bytes: Option<Vec<u8>>, status: &str, text: &str) -> TelemetryRunRecord {
        TelemetryRunRecord {
            kind: "single".to_string(),
            status: status.to_string(),
            provider: "local".to_string(),
            model: "parakeet-tdt-0.6b-v2".to_string(),
            precision: Some("fp16".to_string()),
            backend: Some("TensorRT-RTX".to_string()),
            language: "en".to_string(),
            capture_mode: "dual_mic_splice".to_string(),
            duration_ms: 1500,
            chunk_count: 1,
            rms: Some(0.042),
            peak: Some(0.31),
            digital_gain: Some(1.2),
            transcribe_ms: 95,
            post_process_ms: 4,
            inject_ms: 11,
            total_ms: 115,
            recording_started_ms: Some(1_795_930_000_000),
            processing_started_ms: Some(1_795_930_001_500),
            output_produced_ms: Some(1_795_930_001_595),
            post_process_mode: "LocalFast".to_string(),
            post_process_llm_used: false,
            target_app: "Visual Studio Code".to_string(),
            target_exe: Some("Code.exe".to_string()),
            raw_transcript: text.to_string(),
            final_transcript: text.to_string(),
            error: None,
            wav_bytes,
            steps: Vec::new(),
        }
    }

    #[test]
    fn writes_event_run_wav_and_dataset_manifest() {
        let dir = temp_dir("full");
        let rec = TelemetryRecorder::for_dir(dir.clone(), true);
        let wav = encode_pcm16_to_wav(&[120i16; 1600], 16_000);

        let mut trace = StepTrace::start("capture_started", Some(json!({ "phase": "init" })));
        std::thread::sleep(std::time::Duration::from_millis(12));
        trace.mark("transcribe_done", Some(json!({ "ok": true })));
        let (steps, _) = trace.into_steps_and_summary();

        let mut run = sample_run(Some(wav.clone()), "success", "Hello world test.");
        run.steps = steps;

        rec.record_event("app_started", json!({ "version": "0.1.1" }));
        rec.record_run(run);
        rec.flush();

        let events = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let event_row: Value = serde_json::from_str(events.lines().next().unwrap()).unwrap();
        assert_eq!(event_row["event"].as_str(), Some("app_started"));
        assert_eq!(event_row["build_utc"].as_str(), Some(BUILD_UTC));
        assert!(event_row["app_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(event_row["app_started_ms"].as_u64().unwrap_or(0) > 0);
        assert!(event_row["resources"]["ram_ws_mb"].as_f64().is_some());

        let runs = fs::read_to_string(dir.join("runs.jsonl")).unwrap();
        let run_row: Value = serde_json::from_str(runs.lines().next().unwrap()).unwrap();
        assert_eq!(run_row["provider"].as_str(), Some("local"));
        assert_eq!(run_row["backend"].as_str(), Some("TensorRT-RTX"));
        assert_eq!(run_row["final_transcript"].as_str(), Some("Hello world test."));
        assert_eq!(run_row["build_utc"].as_str(), Some(BUILD_UTC));
        assert!(run_row["app_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(run_row["recording_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(run_row["processing_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(run_row["output_produced_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert_eq!(run_row["completed_utc"].as_str(), run_row["ts_utc"].as_str());
        assert_eq!(run_row["rtfx"].as_f64(), Some(15.79));
        assert!(run_row["ram_end_ws_mb"].as_f64().is_some());
        let logged_steps = run_row["steps"].as_array().expect("steps array present");
        assert_eq!(logged_steps.len(), 2);
        assert_eq!(logged_steps[0]["step"].as_str(), Some("capture_started"));
        assert_eq!(logged_steps[1]["step"].as_str(), Some("transcribe_done"));
        assert!(logged_steps[1]["step_duration_ms"].as_u64().unwrap_or(0) >= 10);

        let manifest = fs::read_to_string(dir.join("dataset_manifest.jsonl")).unwrap();
        let entry: Value = serde_json::from_str(manifest.lines().next().unwrap()).unwrap();
        let rel = entry["audio_filepath"].as_str().unwrap();
        assert!(rel.starts_with("recordings/run_"));
        assert_eq!(entry["clean_text"].as_str().unwrap(), "Hello world test.");
        assert_eq!(entry["build_utc"].as_str(), Some(BUILD_UTC));
        assert!(entry["recording_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(entry["processing_started_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert!(entry["output_produced_utc"].as_str().is_some_and(|s| s.ends_with('Z')));
        assert_eq!(entry["rtfx"].as_f64(), Some(15.79));
        assert!(entry["ram_peak_ws_mb"].as_f64().is_some());
        let saved_wav = fs::read(dir.join(rel)).unwrap();
        assert_eq!(saved_wav, wav);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn infers_duration_from_wav_header_when_zero() {
        let dir = temp_dir("infer_dur");
        let rec = TelemetryRecorder::for_dir(dir.clone(), true);
        let wav = encode_pcm16_to_wav(&[120i16; 16_000], 16_000);
        let mut row = sample_run(Some(wav), "success", "One second clip.");
        row.duration_ms = 0;

        rec.record_run(row);
        rec.flush();

        let runs = fs::read_to_string(dir.join("runs.jsonl")).unwrap();
        let run_row: Value = serde_json::from_str(runs.lines().next().unwrap()).unwrap();
        assert_eq!(run_row["duration_ms"].as_u64(), Some(1000));
        assert_eq!(run_row["rtfx"].as_f64(), Some(10.53));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_recorder_writes_nothing() {
        let dir = temp_dir("disabled");
        let rec = TelemetryRecorder::for_dir(dir.clone(), false);
        let wav = encode_pcm16_to_wav(&[42i16; 800], 16_000);

        rec.record_event("provider_selected", json!({ "provider": "groq" }));
        rec.record_run(sample_run(Some(wav), "success", "Should not write"));
        rec.flush();

        assert!(!dir.join("events.jsonl").exists());
        assert!(!dir.join("runs.jsonl").exists());
        assert!(!dir.join("dataset_manifest.jsonl").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stitch_wav_segments_combines_multiple_chunks_cleanly() {
        let c1 = encode_pcm16_to_wav(&[100i16, 200, 300], 16_000);
        let c2 = encode_pcm16_to_wav(&[-100i16, -200], 16_000);
        let stitched = stitch_wav_segments(&[c1, c2]).expect("stitch must succeed");
        let info = parse_wav_header(&stitched).expect("valid RIFF header");
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.num_channels, 1);
        assert_eq!(info.bits_per_sample, 16);
        assert_eq!(info.data_length, 10); // 5 samples * 2 bytes
    }

    #[test]
    fn prunes_oldest_recordings_over_limit_and_rotates_jsonl() {
        let dir = temp_dir("retention");
        let rec = TelemetryRecorder::with_retention(
            dir.clone(),
            true,
            RetentionPolicy {
                max_jsonl_bytes: 300,
                max_recordings_count: 2,
                max_recordings_bytes: 100 * 1024,
            },
        );
        let wav = encode_pcm16_to_wav(&[7i16; 800], 16_000);

        for i in 0..4 {
            rec.record_run(sample_run(Some(wav.clone()), "success", &format!("Run {i}")));
        }
        rec.flush();

        let wav_count = fs::read_dir(dir.join("recordings"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
            .count();
        assert_eq!(wav_count, 2, "must cap kept wav files at max_recordings_count");
        assert!(dir.join("runs.1.jsonl").exists(), "jsonl must rotate past byte threshold");
        let _ = fs::remove_dir_all(&dir);
    }
}
