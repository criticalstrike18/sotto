// Copyright (c) 2026 Sotto
// Compile-time no-op telemetry shim used when the `local-telemetry` feature is
// disabled (default / release builds). Zero telemetry files or audio recordings
// are ever written on release builds, and `recorder.rs` does not need to exist.

use crate::audio::wav::parse_wav_header;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const BUILD_UTC: &str = env!("SOTTO_BUILD_UTC");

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

#[derive(Debug, Clone, Serialize, Default)]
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

/// Zero-overhead no-op step tracer when `local-telemetry` is disabled.
#[derive(Debug, Clone)]
pub struct StepTrace {
    summary: StepSummary,
    steps: Vec<TelemetryStepRecord>,
}

impl StepTrace {
    pub fn start(_initial_step: &str, _detail: Option<Value>) -> Self {
        Self {
            summary: StepSummary::default(),
            steps: Vec::new(),
        }
    }

    pub fn start_with_snapshot(
        _ts_ms: u128,
        _snap: ResourceSnapshot,
        _initial_step: &str,
        _detail: Option<Value>,
    ) -> Self {
        Self {
            summary: StepSummary::default(),
            steps: Vec::new(),
        }
    }

    pub fn mark(&mut self, _step: &str, _detail: Option<Value>) -> TelemetryStepRecord {
        TelemetryStepRecord::default()
    }

    pub fn push_rebased(&mut self, _step: TelemetryStepRecord) {}

    pub fn mark_and_emit(
        &mut self,
        _event_name: &str,
        _step_name: &str,
        _detail: Option<Value>,
    ) -> TelemetryStepRecord {
        TelemetryStepRecord::default()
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

pub fn default_telemetry_dir() -> PathBuf {
    crate::config::sotto_app_data_dir().join("telemetry")
}

pub fn init(_config_enabled: bool) {}

pub fn is_enabled() -> bool {
    false
}

pub fn set_enabled(_enabled: bool) {}

pub fn record_event(_event: &str, _detail: Value) {}

pub fn record_run(_record: TelemetryRunRecord) {}

pub fn flush() {}

pub fn default_hardware_detail() -> Value {
    json!({})
}

pub fn stitch_wav_segments(_chunks: &[Vec<u8>]) -> Option<Vec<u8>> {
    None
}

pub fn now_unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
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
        .map(|info| {
            let byte_rate = info.byte_rate.max(1) as u64;
            ((info.data_length as u64).saturating_mul(1000) / byte_rate) as u32
        })
        .unwrap_or(0)
}

pub fn capture_resource_snapshot() -> ResourceSnapshot {
    ResourceSnapshot::default()
}

pub fn capture_resource_snapshot_fast() -> ResourceSnapshot {
    ResourceSnapshot::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_telemetry_stays_disabled_and_never_records() {
        init(true);
        set_enabled(true);
        assert!(!is_enabled());

        let mut trace = StepTrace::start("capture_started", Some(json!({ "k": 1 })));
        let _ = trace.mark_and_emit("ev", "step", None);
        assert!(trace.steps().is_empty());

        record_event("test_event", json!({ "should_drop": true }));
        record_run(TelemetryRunRecord {
            kind: "dictation".to_string(),
            status: "success".to_string(),
            provider: "local".to_string(),
            model: "parakeet-tdt-0.6b-v2".to_string(),
            precision: Some("fp16".to_string()),
            backend: Some("CPU".to_string()),
            language: "en".to_string(),
            capture_mode: "continuous".to_string(),
            duration_ms: 500,
            chunk_count: 1,
            rms: None,
            peak: None,
            digital_gain: None,
            transcribe_ms: 10,
            post_process_ms: 0,
            inject_ms: 0,
            total_ms: 10,
            recording_started_ms: None,
            processing_started_ms: None,
            output_produced_ms: None,
            post_process_mode: "None".to_string(),
            post_process_llm_used: false,
            target_app: "Notepad".to_string(),
            target_exe: None,
            raw_transcript: "hello".to_string(),
            final_transcript: "hello".to_string(),
            error: None,
            wav_bytes: Some(vec![0u8; 64]),
            steps: trace.into_steps_and_summary().0,
        });
        flush();

        assert!(stitch_wav_segments(&[vec![0u8; 64]]).is_none());
        assert!(!is_enabled());
    }
}
