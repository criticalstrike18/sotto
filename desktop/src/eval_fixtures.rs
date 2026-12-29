// Copyright (c) 2026 Sotto
// Shared eval-clip fixture discovery and release-safe fallback helpers for tests & benchmarks.
//
// Automatically uses private `desktop/evals/` WAV recordings and `golden_clips.jsonl` metadata
// when present on local developer machines or fetched on `staging-test` CI, while falling back
// cleanly to deterministic in-memory fixtures on release builds or public checkouts.

use crate::audio::resample::TARGET_SAMPLE_RATE;
use crate::router::local_engine::decode_wav_to_f32_16k_mono;
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct EvalClipFixture {
    pub id: String,
    pub wav_relpath: String,
    pub duration_ms: u32,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub target_app: String,
    #[serde(default)]
    pub window_title: Option<String>,
    #[serde(default)]
    pub baseline_raw: String,
    #[serde(default)]
    pub reference_raw: String,
    #[serde(default)]
    pub reference_clean: String,
    #[serde(skip)]
    pub wav_path: Option<PathBuf>,
}

impl EvalClipFixture {
    /// Decodes the backing WAV file on disk into normalized 16 kHz mono `f32` samples.
    pub fn decode_16k_mono(&self) -> Option<Vec<f32>> {
        let path = self.wav_path.as_ref()?;
        let wav_bytes = fs::read(path).ok()?;
        decode_wav_to_f32_16k_mono(&wav_bytes).ok()
    }

    pub fn best_clean_text(&self) -> &str {
        if !self.reference_clean.trim().is_empty() {
            &self.reference_clean
        } else if !self.reference_raw.trim().is_empty() {
            &self.reference_raw
        } else {
            &self.baseline_raw
        }
    }

    pub fn best_raw_text(&self) -> &str {
        if !self.baseline_raw.trim().is_empty() {
            &self.baseline_raw
        } else if !self.reference_raw.trim().is_empty() {
            &self.reference_raw
        } else {
            &self.reference_clean
        }
    }
}

fn force_synthetic_fallback() -> bool {
    matches!(
        std::env::var("SOTTO_FORCE_SYNTHETIC_FIXTURES")
            .ok()
            .as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// Locates the private evals directory if `golden_clips.jsonl` exists on disk.
pub fn find_evals_dir() -> Option<PathBuf> {
    if force_synthetic_fallback() {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);
    if let Some(env_dir) = std::env::var_os("SOTTO_EVALS_DIR") {
        let p = PathBuf::from(env_dir);
        if !p.as_os_str().is_empty() {
            candidates.push(p);
        }
    }
    candidates.push(PathBuf::from("evals"));
    candidates.push(PathBuf::from("desktop/evals"));
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("evals"));

    candidates
        .into_iter()
        .find(|dir| dir.join("golden_clips.jsonl").is_file())
}

fn parse_eval_manifest(evals_dir: &Path) -> Vec<EvalClipFixture> {
    let manifest_path = evals_dir.join("golden_clips.jsonl");
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(mut clip) = serde_json::from_str::<EvalClipFixture>(trimmed) {
            let candidate = evals_dir.join(&clip.wav_relpath);
            if candidate.is_file() {
                clip.wav_path = Some(candidate);
            }
            out.push(clip);
        }
    }
    out
}

/// Loads eval clips whose backing `.wav` files exist on disk (empty on release / clean checkouts).
pub fn load_eval_clips() -> Vec<EvalClipFixture> {
    let Some(dir) = find_evals_dir() else {
        return Vec::new();
    };
    parse_eval_manifest(&dir)
        .into_iter()
        .filter(|clip| clip.wav_path.is_some())
        .collect()
}

/// Deterministic speech-like mono waveform for release-build fallbacks when private eval WAVs
/// are unavailable. Modulated so dual-mic correlation has a single clear lag peak.
pub fn synth_speech_mono(sample_rate: u32, duration_secs: f32, amp: f32) -> Vec<f32> {
    let len = (sample_rate as f32 * duration_secs) as usize;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let t = i as f32 / sample_rate as f32;
        let tau = std::f32::consts::TAU;
        let env = 0.25
            + 0.75 * (0.5 + 0.5 * (tau * 3.5 * t).sin()) * (0.65 + 0.35 * (tau * 1.13 * t).cos());
        let carrier = 0.55 * (tau * (185.0 + 35.0 * (tau * 1.7 * t).sin()) * t).sin()
            + 0.30 * (tau * 370.0 * t).sin()
            + 0.15 * (tau * 740.0 * t).sin();
        out.push(amp * env * carrier);
    }
    out
}

pub fn synthetic_fallback_clips() -> Vec<EvalClipFixture> {
    vec![
        EvalClipFixture {
            id: "fallback_short".to_string(),
            wav_relpath: String::new(),
            duration_ms: 2370,
            kind: "single".to_string(),
            target_app: "T3 Code (Alpha)".to_string(),
            window_title: None,
            baseline_raw: "um is it working or does it not work".to_string(),
            reference_raw: "Is it working or does it not work?".to_string(),
            reference_clean: "Is it working or does it not work?".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_diag".to_string(),
            wav_relpath: String::new(),
            duration_ms: 4970,
            kind: "diagnostic".to_string(),
            target_app: "LocalSttDiagnostic".to_string(),
            window_title: None,
            baseline_raw: "Sotto release build local transcription on TensorRT is now live."
                .to_string(),
            reference_raw: "Sotto release build local transcription on TensorRT is now live."
                .to_string(),
            reference_clean: "Sotto release build local transcription on TensorRT is now live."
                .to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_long".to_string(),
            wav_relpath: String::new(),
            duration_ms: 10260,
            kind: "single".to_string(),
            target_app: "T3 Code (Alpha)".to_string(),
            window_title: None,
            baseline_raw: "Seems to me that it is working great right now uh there was an issue with telemetry and memory.".to_string(),
            reference_raw: "Seems to me that it is working great right now uh there was an issue with telemetry and memory.".to_string(),
            reference_clean: "Seems to me that it is working great right now, there was an issue with telemetry and memory.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_units".to_string(),
            wav_relpath: String::new(),
            duration_ms: 7040,
            kind: "single".to_string(),
            target_app: "T3 Code (Alpha)".to_string(),
            window_title: None,
            baseline_raw: "and for some reason while recording it is using six hundred fifty megabytes of memory".to_string(),
            reference_raw: "and for some reason while recording it is using 650 MB of memory.".to_string(),
            reference_clean: "And for some reason while recording it is using 650 MB of memory.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_vocab_phonetic".to_string(),
            wav_relpath: String::new(),
            duration_ms: 4800,
            kind: "diagnostic".to_string(),
            target_app: "Code.exe".to_string(),
            window_title: None,
            baseline_raw: "Sato release build local transcription on Tensor RT for Grock models and e-valves.".to_string(),
            reference_raw: "Sotto release build local transcription on TensorRT for Groq models and evals.".to_string(),
            reference_clean: "Sotto release build local transcription on TensorRT for Groq models and evals.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_unit_repair".to_string(),
            wav_relpath: String::new(),
            duration_ms: 5200,
            kind: "diagnostic".to_string(),
            target_app: "Code.exe".to_string(),
            window_title: None,
            baseline_raw: "While recording memory grew to 650 MD of RAM and 1.5 GP VRAM before dropping to 20 MP.".to_string(),
            reference_raw: "While recording memory grew to 650 MB of RAM and 1.5 GB VRAM before dropping to 20 MB.".to_string(),
            reference_clean: "While recording memory grew to 650 MB of RAM and 1.5 GB VRAM before dropping to 20 MB.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_ctx_browser_dev_chat".to_string(),
            wav_relpath: String::new(),
            duration_ms: 1400,
            kind: "context".to_string(),
            target_app: "chrome.exe".to_string(),
            window_title: Some("#backend - Slack - Google Chrome".to_string()),
            baseline_raw: "Sounds good.".to_string(),
            reference_raw: "Sounds good.".to_string(),
            reference_clean: "Sounds good".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_ctx_session_vocab".to_string(),
            wav_relpath: String::new(),
            duration_ms: 4200,
            kind: "context".to_string(),
            target_app: "chrome.exe".to_string(),
            window_title: Some("Sotto evals & Cloudflare Workers - Google Chrome".to_string()),
            baseline_raw: "Deploy the updated Sato e-valves worker build to cloud flare tonight.".to_string(),
            reference_raw: "Deploy the updated Sotto evals worker build to Cloudflare tonight.".to_string(),
            reference_clean: "Deploy the updated Sotto evals worker build to Cloudflare tonight.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_ctx_taskmgr_units".to_string(),
            wav_relpath: String::new(),
            duration_ms: 3600,
            kind: "context".to_string(),
            target_app: "Taskmgr".to_string(),
            window_title: Some("Task Manager".to_string()),
            baseline_raw: "The current active allocation is 650 MD and 1.5 GP.".to_string(),
            reference_raw: "The current active allocation is 650 MB and 1.5 GB.".to_string(),
            reference_clean: "The current active allocation is 650 MB and 1.5 GB.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_ctx_audio_agc".to_string(),
            wav_relpath: String::new(),
            duration_ms: 3400,
            kind: "context".to_string(),
            target_app: "Code.exe".to_string(),
            window_title: Some("filter.rs - whiper-mobile - Visual Studio Code".to_string()),
            baseline_raw: "Tune the ADC threshold before normalization runs.".to_string(),
            reference_raw: "Tune the AGC threshold before normalization runs.".to_string(),
            reference_clean: "Tune the AGC threshold before normalization runs.".to_string(),
            wav_path: None,
        },
        EvalClipFixture {
            id: "fallback_ctx_applied_guard".to_string(),
            wav_relpath: String::new(),
            duration_ms: 2800,
            kind: "context".to_string(),
            target_app: "Google Chrome".to_string(),
            window_title: Some("Jobs Applied - Cognition - Google Chrome".to_string()),
            baseline_raw: "I applied to cognition.".to_string(),
            reference_raw: "I applied to Cognition.".to_string(),
            reference_clean: "I applied to Cognition.".to_string(),
            wav_path: None,
        },
    ]
}

/// Returns eval manifest transcripts when available on disk, or realistic fallback transcripts
/// on release builds.
pub fn load_eval_texts_or_fallback() -> Vec<EvalClipFixture> {
    if let Some(dir) = find_evals_dir() {
        let parsed = parse_eval_manifest(&dir);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    synthetic_fallback_clips()
}

/// Picks a short (<80 chars, single-line) and long (>=80 chars) clean transcript pair for routing
/// and mock clipboard/typing tests.
pub fn pick_short_and_long_texts_or_fallback() -> (EvalClipFixture, EvalClipFixture) {
    let clips = load_eval_texts_or_fallback();
    let fallback = synthetic_fallback_clips();

    let short = clips
        .iter()
        .find(|c| {
            let txt = c.best_clean_text();
            let count = txt.chars().count();
            count >= 12 && count < 80 && !txt.contains('\n') && !txt.contains('\r')
        })
        .cloned()
        .unwrap_or_else(|| fallback[0].clone());

    let long = clips
        .iter()
        .find(|c| c.best_clean_text().chars().count() >= 80)
        .cloned()
        .unwrap_or_else(|| fallback[2].clone());

    (short, long)
}

/// Loads and decodes a real eval clip matching `preferred_ids` (or `min_ms..=max_ms` duration)
/// into 16 kHz mono `f32`, or synthesizes a matching duration fallback signal on release builds.
pub fn load_audio_clip_or_fallback(
    preferred_ids: &[&str],
    min_ms: u32,
    max_ms: u32,
    fallback_secs: f32,
    fallback_amp: f32,
) -> (EvalClipFixture, Vec<f32>, bool) {
    let clips = load_eval_clips();

    for &pref in preferred_ids {
        if let Some(clip) = clips.iter().find(|c| c.id == pref) {
            if let Some(samples) = clip.decode_16k_mono() {
                if !samples.is_empty() {
                    return (clip.clone(), samples, true);
                }
            }
        }
    }

    for clip in &clips {
        if (min_ms..=max_ms).contains(&clip.duration_ms) {
            if let Some(samples) = clip.decode_16k_mono() {
                if !samples.is_empty() {
                    return (clip.clone(), samples, true);
                }
            }
        }
    }

    for clip in &clips {
        if let Some(samples) = clip.decode_16k_mono() {
            if !samples.is_empty() {
                return (clip.clone(), samples, true);
            }
        }
    }

    let fallback = synthetic_fallback_clips()
        .into_iter()
        .find(|c| (min_ms..=max_ms).contains(&c.duration_ms))
        .unwrap_or_else(|| synthetic_fallback_clips().remove(0));
    let samples = synth_speech_mono(TARGET_SAMPLE_RATE, fallback_secs, fallback_amp);
    (fallback, samples, false)
}
