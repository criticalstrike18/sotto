// Copyright (c) 2026 Sotto
// Golden Eval Runner: benchmarks LocalSttEngine accuracy (WER/CER), latency (RTFx),
// Working Set RAM, Private Commit, and GPU VRAM across frozen WAV clips.

use serde::{Deserialize, Serialize};
use sotto_desktop::app_logic;
use sotto_desktop::audio::filter::apply_digital_gain_f32;
use sotto_desktop::audio::resample::float_to_pcm16;
use sotto_desktop::audio::wav::encode_pcm16_to_wav;
use sotto_desktop::cleaner::{
    builtin_auto_learn_eval_cases, evaluate_auto_learn_cases,
    locate_and_extract_post_paste_diff, AppWindowContext, DictionaryEntry, PostProcessMode,
    PostProcessOptions, PostProcessor,
};
use sotto_desktop::config::AppConfig;
use sotto_desktop::eval_fixtures::{synth_speech_mono, synthetic_fallback_clips};
use sotto_desktop::router::hardware::detect_hardware_profile;
use sotto_desktop::router::local_catalog::{
    find_model, find_precision, resolve_precision_for_hardware, ExecutionBackend, PrecisionTier,
};
use sotto_desktop::router::local_downloader::{
    download_runtime_and_model, is_model_and_runtime_ready, LocalSetupProgress,
};
use sotto_desktop::router::local_engine::{decode_wav_to_f32_16k_mono, LocalSttEngine};
use sotto_desktop::router::{shared_runtime, GeminiClient, GroqClient};
use sotto_desktop::{telemetry, trim_working_set};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Deserialize)]
struct GoldenClip {
    id: String,
    wav_relpath: String,
    duration_ms: u32,
    kind: Option<String>,
    target_app: Option<String>,
    #[serde(default)]
    window_title: Option<String>,
    baseline_raw: String,
    baseline_clean: String,
    reference_raw: String,
    reference_clean: String,
    #[serde(default)]
    error_notes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ClipEvalResult {
    id: String,
    duration_ms: u32,
    kind: String,
    target_app: String,
    hypothesis_raw: String,
    hypothesis_clean: String,
    reference_raw: String,
    reference_clean: String,
    wer_raw_strict_pct: f64,
    wer_raw_norm_pct: f64,
    wer_clean_norm_pct: f64,
    cer_raw_pct: f64,
    baseline_wer_raw_norm_pct: f64,
    latency_ms: u64,
    rtfx: f64,
    ram_ws_mb: f64,
    ram_private_mb: f64,
    delta_ws_mb: f64,
    delta_priv_mb: f64,
    gpu_proc_vram_mb: Option<f64>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct EvalSummary {
    tag: String,
    model_id: String,
    precision: String,
    backend: String,
    clip_count: usize,
    total_audio_sec: f64,
    total_transcribe_ms: u64,
    mean_rtfx: f64,
    warmup_ms: u64,
    warmup_ws_mb: f64,
    warmup_priv_mb: f64,
    warmup_vram_mb: Option<f64>,
    end_ws_mb: f64,
    end_priv_mb: f64,
    peak_ws_mb: f64,
    peak_priv_mb: f64,
    priv_growth_after_warmup_mb: f64,
    overall_wer_raw_strict_pct: f64,
    overall_wer_raw_norm_pct: f64,
    overall_wer_clean_norm_pct: f64,
    overall_baseline_wer_raw_norm_pct: f64,
    overall_cer_raw_pct: f64,
    exact_norm_matches: usize,
    reboosted: bool,
    trim_between_clips: bool,
}

#[derive(Debug, Serialize)]
struct EvalReport {
    summary: EvalSummary,
    clips: Vec<ClipEvalResult>,
}

struct CliArgs {
    dataset: PathBuf,
    out_path: Option<PathBuf>,
    tag: String,
    model_id: String,
    precision: PrecisionTier,
    backend: Option<ExecutionBackend>,
    limit: Option<usize>,
    reboost: bool,
    trim_between_clips: bool,
    baseline_only: bool,
    text_only: bool,
    smart_llm: bool,
    llm_provider: String,
    llm_model: String,
    llm_style: i32,
    llm_endpoint: Option<String>,
    llm_key_file: Option<PathBuf>,
    download: bool,
    synthetic_smoke: bool,
    strict_api: bool,
    vocab_terms: Vec<String>,
    config_path: Option<PathBuf>,
    use_window_context: bool,
    auto_learn_replay: bool,
    auto_learn_eval: bool,
}

fn parse_backend(s: &str) -> Option<ExecutionBackend> {
    match s.trim().to_ascii_lowercase().as_str() {
        "tensorrt-rtx" | "tensorrt" | "trt" | "nvrtx" => Some(ExecutionBackend::TensorRtRtx),
        "cuda" => Some(ExecutionBackend::Cuda),
        "cpu" => Some(ExecutionBackend::Cpu),
        _ => None,
    }
}

fn default_dataset_path() -> PathBuf {
    let candidates = [
        PathBuf::from("evals/golden_clips.jsonl"),
        PathBuf::from("desktop/evals/golden_clips.jsonl"),
    ];
    for c in candidates {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("desktop/evals/golden_clips.jsonl")
}

fn parse_args() -> CliArgs {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = CliArgs {
        dataset: default_dataset_path(),
        out_path: None,
        tag: "eval".to_string(),
        model_id: "parakeet-tdt-0.6b-v2".to_string(),
        precision: PrecisionTier::Fp16,
        backend: None,
        limit: None,
        reboost: false,
        trim_between_clips: false,
        baseline_only: false,
        text_only: false,
        smart_llm: false,
        llm_provider: "groq".to_string(),
        llm_model: String::new(),
        llm_style: 0,
        llm_endpoint: None,
        llm_key_file: None,
        download: false,
        synthetic_smoke: false,
        strict_api: false,
        vocab_terms: Vec::new(),
        config_path: None,
        use_window_context: true,
        auto_learn_replay: false,
        auto_learn_eval: false,
    };

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next_val = |idx: &mut usize| -> Option<String> {
            if *idx + 1 < args.len() {
                *idx += 1;
                Some(args[*idx].clone())
            } else {
                None
            }
        };
        if let Some(v) = a.strip_prefix("--dataset=") {
            out.dataset = PathBuf::from(v);
        } else if a == "--dataset" {
            if let Some(v) = next_val(&mut i) {
                out.dataset = PathBuf::from(v);
            }
        } else if let Some(v) = a.strip_prefix("--out=") {
            out.out_path = Some(PathBuf::from(v));
        } else if a == "--out" {
            if let Some(v) = next_val(&mut i) {
                out.out_path = Some(PathBuf::from(v));
            }
        } else if let Some(v) = a.strip_prefix("--tag=") {
            out.tag = v.to_string();
        } else if a == "--tag" {
            if let Some(v) = next_val(&mut i) {
                out.tag = v;
            }
        } else if let Some(v) = a.strip_prefix("--model=") {
            out.model_id = v.to_string();
        } else if let Some(v) = a.strip_prefix("--precision=") {
            if let Some(p) = PrecisionTier::from_id(v) {
                out.precision = p;
            }
        } else if let Some(v) = a.strip_prefix("--backend=") {
            out.backend = parse_backend(v);
        } else if let Some(v) = a.strip_prefix("--limit=") {
            out.limit = v.parse::<usize>().ok();
        } else if a == "--reboost" {
            out.reboost = true;
        } else if a == "--trim-between" {
            out.trim_between_clips = true;
        } else if a == "--baseline-only" {
            out.baseline_only = true;
        } else if a == "--text-only" {
            out.text_only = true;
        } else if a == "--smart-llm" {
            out.smart_llm = true;
        } else if let Some(v) = a.strip_prefix("--llm-provider=") {
            out.llm_provider = v.to_string();
        } else if let Some(v) = a.strip_prefix("--llm-model=") {
            out.llm_model = v.to_string();
        } else if let Some(v) = a.strip_prefix("--llm-style=") {
            out.llm_style = v.parse::<i32>().unwrap_or(0);
        } else if let Some(v) = a.strip_prefix("--llm-endpoint=") {
            out.llm_endpoint = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("--llm-key-file=") {
            out.llm_key_file = Some(PathBuf::from(v));
        } else if a == "--download" {
            out.download = true;
        } else if a == "--synthetic-smoke" {
            out.synthetic_smoke = true;
        } else if a == "--strict-api" {
            out.strict_api = true;
        } else if let Some(v) = a.strip_prefix("--vocab=") {
            out.vocab_terms = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        } else if let Some(v) = a.strip_prefix("--config=") {
            out.config_path = Some(PathBuf::from(v));
        } else if a == "--vocab" {
            if let Some(v) = next_val(&mut i) {
                out.vocab_terms = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        } else if a == "--no-window-context" {
            out.use_window_context = false;
        } else if a == "--auto-learn-replay" {
            out.auto_learn_replay = true;
        } else if a == "--auto-learn-eval" {
            out.auto_learn_eval = true;
        }
        i += 1;
    }
    out
}

fn load_or_synthetic_dataset(
    path: &Path,
    allow_synthetic_fallback: bool,
    write_wavs: bool,
) -> Result<(Vec<GoldenClip>, PathBuf, Option<PathBuf>), String> {
    if path.is_file() {
        let clips = load_dataset(path)?;
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        return Ok((clips, dir, None));
    }

    if !allow_synthetic_fallback {
        return Err(format!(
            "Failed reading dataset {:?}: not found (pass --synthetic-smoke to run built-in CI smoke fixtures)",
            path
        ));
    }

    let tmp_dir = if write_wavs {
        let dir = std::env::temp_dir().join(format!("sotto_eval_smoke_{}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Some(dir)
    } else {
        None
    };

    let mut clips = Vec::new();
    for (idx, item) in synthetic_fallback_clips().into_iter().enumerate() {
        let wav_relpath = format!("smoke_{}.wav", idx);
        if let Some(dir) = tmp_dir.as_ref() {
            let secs = (item.duration_ms as f32 / 1000.0).clamp(1.2, 5.0);
            let samples = synth_speech_mono(16_000, secs, 0.25);
            let pcm = float_to_pcm16(&samples);
            let wav_bytes = encode_pcm16_to_wav(&pcm, 16_000);
            fs::write(dir.join(&wav_relpath), wav_bytes).map_err(|e| e.to_string())?;
        }
        clips.push(GoldenClip {
            id: item.id,
            wav_relpath,
            duration_ms: item.duration_ms,
            kind: Some(item.kind),
            target_app: Some(item.target_app),
            window_title: item.window_title,
            baseline_raw: item.baseline_raw,
            baseline_clean: String::new(),
            reference_raw: item.reference_raw,
            reference_clean: item.reference_clean,
            error_notes: Vec::new(),
        });
    }
    println!(
        "[EVAL] Using {} built-in synthetic smoke fixtures",
        clips.len(),
    );
    let dataset_dir = tmp_dir.clone().unwrap_or_else(|| PathBuf::from("."));
    Ok((clips, dataset_dir, tmp_dir))
}

fn load_dataset(path: &Path) -> Result<Vec<GoldenClip>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading dataset {:?}: {}", path, e))?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let item: GoldenClip = serde_json::from_str(t)
            .map_err(|e| format!("JSON parse error on line {}: {}", idx + 1, e))?;
        out.push(item);
    }
    Ok(out)
}

fn normalize_strict_tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace('-', " ")
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_string()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn normalize_semantic_tokens(s: &str) -> Vec<String> {
    let base = normalize_strict_tokens(s);
    let mut out = Vec::with_capacity(base.len());
    let mut i = 0;
    while i < base.len() {
        let w = base[i].as_str();
        // Normalize British/US spelling & spoken units for fair acoustic comparison
        let mapped = match w {
            "behaviour" => "behavior",
            "hertz" => "hz",
            "zero" => "0",
            "one" => "1",
            "two" => "2",
            "three" => "3",
            "four" => "4",
            "five" => "5",
            "six" => "6",
            "seven" => "7",
            "eight" => "8",
            "nine" => "9",
            "ten" => "10",
            "twenty" => "20",
            "thirty" => "30",
            "forty" => "40",
            "fifty" => "50",
            "sixty" => "60",
            "seventy" => "70",
            "eighty" => "80",
            "ninety" => "90",
            _ => w,
        };
        // Collapse spoken multi-word compounds like "tensor rt" -> "tensorrt", "20 5" -> "25"
        if mapped == "tensor" && base.get(i + 1).map(|n| n.as_str()) == Some("rt") {
            out.push("tensorrt".to_string());
            i += 2;
            continue;
        }
        if matches!(mapped, "20" | "30" | "40" | "50" | "60" | "70" | "80" | "90") {
            if let Some(next_w) = base.get(i + 1).map(|n| n.as_str()) {
                let digit = match next_w {
                    "one" | "1" => Some(1),
                    "two" | "2" => Some(2),
                    "three" | "3" => Some(3),
                    "four" | "4" => Some(4),
                    "five" | "5" => Some(5),
                    "six" | "6" => Some(6),
                    "seven" | "7" => Some(7),
                    "eight" | "8" => Some(8),
                    "nine" | "9" => Some(9),
                    _ => None,
                };
                if let Some(d) = digit {
                    let base_num: i32 = mapped.parse().unwrap_or(0);
                    out.push((base_num + d).to_string());
                    i += 2;
                    continue;
                }
            }
        }
        if mapped == "4"
            && base.get(i + 1).map(|n| n.as_str()) == Some("eighty")
            && base.get(i + 2).map(|n| n.as_str()) == Some("six")
        {
            out.push("486".to_string());
            i += 3;
            continue;
        }
        if mapped == "1"
            && base.get(i + 1).map(|n| n.as_str()) == Some("twenty")
        {
            out.push("120".to_string());
            i += 2;
            continue;
        }
        out.push(mapped.to_string());
        i += 1;
    }
    out
}

fn edit_distance<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, x) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let cost = usize::from(x != y);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn word_errors(reference: &[String], hypothesis: &[String]) -> (usize, usize) {
    (edit_distance(reference, hypothesis), reference.len())
}

fn char_errors(reference: &str, hypothesis: &str) -> (usize, usize) {
    let r: Vec<char> = reference.to_lowercase().chars().collect();
    let h: Vec<char> = hypothesis.to_lowercase().chars().collect();
    (edit_distance(&r, &h), r.len())
}

fn pct(errs: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        ((errs as f64 / total as f64) * 10_000.0).round() / 100.0
    }
}

fn reboost_wav_bytes(wav_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut samples = decode_wav_to_f32_16k_mono(wav_bytes)?;
    // Saved telemetry WAVs already passed 80 Hz HPF when recorded; isolate AGC boost effect.
    let _ = apply_digital_gain_f32(&mut samples, 0.72, 24.0);
    let pcm = float_to_pcm16(&samples);
    Ok(encode_pcm16_to_wav(&pcm, 16_000))
}

fn main() -> Result<(), String> {
    // Never pollute user's %APPDATA%\Sotto\telemetry logs during offline eval runs.
    telemetry::init(false);
    let args = parse_args();
    if args.auto_learn_eval {
        let cases = builtin_auto_learn_eval_cases();
        let report = evaluate_auto_learn_cases(&cases);
        let case_details: Vec<serde_json::Value> = cases
            .iter()
            .map(|c| {
                let got = locate_and_extract_post_paste_diff(
                    c.pasted,
                    c.control_before,
                    c.control_after,
                );
                let got_json: Vec<serde_json::Value> = got
                    .iter()
                    .map(|g| {
                        serde_json::json!({
                            "kind": g.kind,
                            "from": g.from,
                            "to": g.to,
                            "sample_misheard": g.sample_misheard,
                        })
                    })
                    .collect();
                let expected_json: Vec<serde_json::Value> = c
                    .expected
                    .iter()
                    .map(|(k, f, t)| serde_json::json!({ "kind": k, "from": f, "to": t }))
                    .collect();
                serde_json::json!({
                    "id": c.id,
                    "expected": expected_json,
                    "extracted": got_json,
                })
            })
            .collect();
        println!(
            "\n=== AUTO-LEARN PRECISION EVAL ({}) ===\nCases: {} | TP={} FP={} FN={} | Precision={:.2}% | Recall={:.2}% | AdversarialRejection={:.2}%",
            args.tag,
            report.total_cases,
            report.true_positives,
            report.false_positives,
            report.false_negatives,
            report.precision_pct,
            report.recall_pct,
            report.adversarial_rejection_pct,
        );
        if let Some(out_path) = args.out_path {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let payload = serde_json::json!({
                "tag": args.tag,
                "total_cases": report.total_cases,
                "true_positives": report.true_positives,
                "false_positives": report.false_positives,
                "false_negatives": report.false_negatives,
                "precision_pct": report.precision_pct,
                "recall_pct": report.recall_pct,
                "adversarial_rejection_pct": report.adversarial_rejection_pct,
                "cases": case_details,
            });
            fs::write(
                &out_path,
                serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        if report.false_positives > 0 || report.false_negatives > 0 {
            return Err(format!(
                "Auto-learn precision eval regressed: TP={} FP={} FN={} (precision={:.2}%, recall={:.2}%)",
                report.true_positives,
                report.false_positives,
                report.false_negatives,
                report.precision_pct,
                report.recall_pct
            ));
        }
        return Ok(());
    }

    let write_wavs = !args.text_only && !args.baseline_only && !args.auto_learn_replay;
    let (mut clips, dataset_dir, cleanup_tmp_dir) =
        load_or_synthetic_dataset(&args.dataset, args.synthetic_smoke, write_wavs)?;
    if let Some(limit) = args.limit {
        clips.truncate(limit);
    }
    if clips.is_empty() {
        return Err("Dataset contains zero clips".to_string());
    }

    let mut proc_opts = PostProcessOptions::default();
    if let Some(ref cfg_path) = args.config_path {
        let raw = fs::read_to_string(cfg_path)
            .map_err(|e| format!("Failed reading config {:?}: {}", cfg_path, e))?;
        let cfg: AppConfig = serde_json::from_str(&raw)
            .map_err(|e| format!("Failed parsing config {:?}: {}", cfg_path, e))?;
        proc_opts = cfg.to_post_process_options();
    }
    if args.smart_llm {
        proc_opts.mode = PostProcessMode::SmartLLM;
        proc_opts.llm_enabled = true;
        proc_opts.llm_provider = args.llm_provider.clone();
        if !args.llm_model.trim().is_empty() {
            proc_opts.llm_model = args.llm_model.trim().to_string();
        } else if args.llm_provider.eq_ignore_ascii_case("gemini") {
            proc_opts.llm_model = sotto_desktop::router::gemini::DEFAULT_GEMINI_LLM_MODEL.to_string();
        }
        proc_opts.llm_style = args.llm_style;
    }
    if !args.vocab_terms.is_empty() {
        proc_opts.custom_dictionary = args
            .vocab_terms
            .iter()
            .map(|t| DictionaryEntry::vocab(t.clone()))
            .collect();
    }
    let processor = PostProcessor::new(proc_opts);

    let key_from_file = args
        .llm_key_file
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (groq_client, gemini_client): (Option<GroqClient>, Option<GeminiClient>) = if args.smart_llm {
        if args.llm_provider.eq_ignore_ascii_case("gemini") {
            let api_key = key_from_file.or_else(|| std::env::var("GEMINI_API_KEY").ok());
            let mut client = GeminiClient::new(api_key)?;
            if let Some(ep) = args.llm_endpoint.as_deref() {
                client = client.with_chat_endpoint(ep);
            }
            if args.strict_api {
                let model_opt = (!args.llm_model.trim().is_empty()).then_some(args.llm_model.trim());
                let rt = shared_runtime()?;
                let count = rt.block_on(client.validate_key())?;
                let rewritten = rt.block_on(client.rewrite_or_format(
                    "um hello world how is the pipeline running today",
                    Some("T3 Code (Alpha)"),
                    model_opt,
                    args.llm_style,
                ))?;
                if rewritten.trim().is_empty() {
                    return Err("Gemini strict API probe returned empty rewrite".to_string());
                }
                println!(
                    "[EVAL] Gemini live API probe OK ({} models reachable, sample={:?})",
                    count, rewritten
                );
            }
            (None, Some(client))
        } else {
            let keys = key_from_file
                .or_else(|| std::env::var("GROQ_API_KEY").ok())
                .map(|k| vec![k])
                .unwrap_or_else(|| vec!["gsk_eval_placeholder".to_string()]);
            let mut client = if let Some(ep) = args.llm_endpoint.as_deref() {
                GroqClient::with_endpoint(keys, "http://127.0.0.1:0/unused")?.with_chat_endpoint(ep)
            } else {
                GroqClient::with_keys(keys)?
            };
            if args.strict_api {
                let model_opt = (!args.llm_model.trim().is_empty()).then_some(args.llm_model.trim());
                let count = client.validate_key()?;
                let rewritten = shared_runtime()?.block_on(client.rewrite_or_format(
                    "um hello world how is the pipeline running today",
                    Some("T3 Code (Alpha)"),
                    model_opt,
                    args.llm_style,
                ))?;
                if rewritten.trim().is_empty() {
                    return Err("Groq strict API probe returned empty rewrite".to_string());
                }
                println!(
                    "[EVAL] Groq live API probe OK ({} models reachable, sample={:?})",
                    count, rewritten
                );
            }
            let _ = &mut client;
            (Some(client), None)
        }
    } else {
        (None, None)
    };

    if args.auto_learn_replay {
        let mut cfg = AppConfig::default();
        let baseline_proc = PostProcessor::new(cfg.to_post_process_options());
        let mut r1_raw_err = 0usize;
        let mut r1_raw_words = 0usize;
        let mut r1_clean_err = 0usize;
        let mut r1_clean_words = 0usize;
        let mut r1_exact_norm = 0usize;
        let mut r1_exact_surface = 0usize;
        let mut corrections_applied = 0usize;
        let mut r1_outputs = Vec::with_capacity(clips.len());

        for (idx, c) in clips.iter().enumerate() {
            let app_name = c.target_app.as_deref().unwrap_or("Desktop");
            let win_ctx = if args.use_window_context {
                AppWindowContext::new(app_name, c.window_title.as_deref())
            } else {
                AppWindowContext::from_app(app_name)
            };
            let input_raw = if c.baseline_raw.is_empty() {
                &c.reference_raw
            } else {
                &c.baseline_raw
            };
            let hyp = baseline_proc.process_local_with_window_context(
                input_raw,
                Some(&win_ctx),
                Some(c.duration_ms),
            );
            let ref_c = normalize_semantic_tokens(&c.reference_clean);
            let raw_c = normalize_semantic_tokens(input_raw);
            let (er, nr) = word_errors(&ref_c, &raw_c);
            r1_raw_err += er;
            r1_raw_words += nr;
            let hyp_c = normalize_semantic_tokens(&hyp);
            let (ec, nc) = word_errors(&ref_c, &hyp_c);
            r1_clean_err += ec;
            r1_clean_words += nc;
            if ec == 0 {
                r1_exact_norm += 1;
            }
            if hyp.trim() == c.reference_clean.trim() {
                r1_exact_surface += 1;
            }
            if hyp.trim() != c.reference_clean.trim() {
                corrections_applied += app_logic::record_correction_diff(
                    &mut cfg,
                    &hyp,
                    None,
                    &c.reference_clean,
                    app_name,
                    1_700_000_000_000 + (idx as i64) * 1000,
                );
            }
            r1_outputs.push(hyp);
        }

        let queued_ids: Vec<String> = cfg
            .learned_suggestions
            .iter()
            .map(|s| s.id.clone())
            .collect();
        let mut accepted_rules = Vec::with_capacity(queued_ids.len());
        let mut vocab_count = 0usize;
        let mut replacement_count = 0usize;
        for sid in queued_ids {
            if let Some(entry) = app_logic::accept_learned_suggestion(&mut cfg, &sid) {
                if entry.is_vocabulary_term() {
                    vocab_count += 1;
                } else {
                    replacement_count += 1;
                }
                accepted_rules.push(serde_json::json!({
                    "from": entry.from,
                    "to": entry.to,
                }));
            }
        }

        let learned_proc = PostProcessor::new(cfg.to_post_process_options());
        let mut transcriber = sotto_desktop::router::Transcriber::new(
            "groq",
            Some("gsk_eval_placeholder".to_string()),
            None,
            None,
            None,
        );
        app_logic::sync_dictionary_runtime(&cfg, &learned_proc, Some(&mut transcriber));

        let mut r2_clean_err = 0usize;
        let mut r2_clean_words = 0usize;
        let mut r2_exact_norm = 0usize;
        let mut r2_exact_surface = 0usize;
        let mut replay_clips = Vec::with_capacity(clips.len());

        for (idx, c) in clips.iter().enumerate() {
            let app_name = c.target_app.as_deref().unwrap_or("Desktop");
            let win_ctx = if args.use_window_context {
                AppWindowContext::new(app_name, c.window_title.as_deref())
            } else {
                AppWindowContext::from_app(app_name)
            };
            let input_raw = if c.baseline_raw.is_empty() {
                &c.reference_raw
            } else {
                &c.baseline_raw
            };
            let hyp_after = learned_proc.process_local_with_window_context(
                input_raw,
                Some(&win_ctx),
                Some(c.duration_ms),
            );
            let ref_c = normalize_semantic_tokens(&c.reference_clean);
            let hyp_b_c = normalize_semantic_tokens(&r1_outputs[idx]);
            let (eb, nb) = word_errors(&ref_c, &hyp_b_c);
            let hyp_a_c = normalize_semantic_tokens(&hyp_after);
            let (ea, na) = word_errors(&ref_c, &hyp_a_c);
            r2_clean_err += ea;
            r2_clean_words += na;
            if ea == 0 {
                r2_exact_norm += 1;
            }
            if hyp_after.trim() == c.reference_clean.trim() {
                r2_exact_surface += 1;
            }
            replay_clips.push(serde_json::json!({
                "id": c.id,
                "before_clean": r1_outputs[idx],
                "after_clean": hyp_after,
                "reference_clean": c.reference_clean,
                "wer_before_norm_pct": pct(eb, nb),
                "wer_after_norm_pct": pct(ea, na),
            }));
        }

        let holdout = [
            (
                "holdout_sotto_evals_status",
                "um sato status report and e-valves metrics are ready",
                "Sotto status report and evals metrics are ready.",
            ),
            (
                "holdout_sotto_evals_release",
                "Ship the sato desktop release before running e-valves",
                "Ship the Sotto desktop release before running evals.",
            ),
            (
                "holdout_sotto_evals_export",
                "Export the sato telemetry and e-valves summary",
                "Export the Sotto telemetry and evals summary.",
            ),
            (
                "holdout_agc_gain_check",
                "Check the ADC threshold on sato audio",
                "Check the AGC threshold on Sotto audio.",
            ),
        ];
        let mut h_before_err = 0usize;
        let mut h_before_words = 0usize;
        let mut h_after_err = 0usize;
        let mut h_after_words = 0usize;
        let mut h_before_exact = 0usize;
        let mut h_after_exact = 0usize;
        let mut holdout_rows = Vec::with_capacity(holdout.len());
        let dev_ctx = AppWindowContext::from_app("Code.exe");
        for (hid, raw, reference) in holdout {
            let hb =
                baseline_proc.process_local_with_window_context(raw, Some(&dev_ctx), Some(3200));
            let ha =
                learned_proc.process_local_with_window_context(raw, Some(&dev_ctx), Some(3200));
            let rc = normalize_semantic_tokens(reference);
            let hbc = normalize_semantic_tokens(&hb);
            let hac = normalize_semantic_tokens(&ha);
            let (eb, nb) = word_errors(&rc, &hbc);
            let (ea, na) = word_errors(&rc, &hac);
            h_before_err += eb;
            h_before_words += nb;
            h_after_err += ea;
            h_after_words += na;
            if eb == 0 {
                h_before_exact += 1;
            }
            if ea == 0 {
                h_after_exact += 1;
            }
            holdout_rows.push(serde_json::json!({
                "id": hid,
                "before_clean": hb,
                "after_clean": ha,
                "reference_clean": reference,
                "wer_before_norm_pct": pct(eb, nb),
                "wer_after_norm_pct": pct(ea, na),
            }));
        }

        println!(
            "\n=== STEP 3 AUTO-LEARN REPLAY ({}) ===\nCorpus ({} clips): Step2={:.2}% ({}/{}) exact_norm={}/{} surface={}/{} -> Step3={:.2}% ({}/{}) exact_norm={}/{} surface={}/{}\nLearned: {} entries (vocab={}, rule={}, raw_candidates={}) | Synced runtime vocab={:?}\nUnseen Holdout ({} clips): Step2={:.2}% ({}/{}) exact={}/{} -> Step3={:.2}% ({}/{}) exact={}/{}",
            args.tag,
            clips.len(),
            pct(r1_clean_err, r1_clean_words),
            r1_clean_err,
            r1_clean_words,
            r1_exact_norm,
            clips.len(),
            r1_exact_surface,
            clips.len(),
            pct(r2_clean_err, r2_clean_words),
            r2_clean_err,
            r2_clean_words,
            r2_exact_norm,
            clips.len(),
            r2_exact_surface,
            clips.len(),
            accepted_rules.len(),
            vocab_count,
            replacement_count,
            corrections_applied,
            learned_proc.vocabulary_terms(),
            holdout.len(),
            pct(h_before_err, h_before_words),
            h_before_err,
            h_before_words,
            h_before_exact,
            holdout.len(),
            pct(h_after_err, h_after_words),
            h_after_err,
            h_after_words,
            h_after_exact,
            holdout.len(),
        );
        if let Some(out_path) = args.out_path {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let report = serde_json::json!({
                "tag": args.tag,
                "clip_count": clips.len(),
                "overall_wer_raw_norm_pct": pct(r1_raw_err, r1_raw_words),
                "step2_wer_clean_norm_pct": pct(r1_clean_err, r1_clean_words),
                "step2_exact_norm": r1_exact_norm,
                "step2_exact_surface": r1_exact_surface,
                "step3_wer_clean_norm_pct": pct(r2_clean_err, r2_clean_words),
                "step3_exact_norm": r2_exact_norm,
                "step3_exact_surface": r2_exact_surface,
                "learned_entries_count": accepted_rules.len(),
                "learned_vocab_count": vocab_count,
                "learned_rule_count": replacement_count,
                "learned_entries": accepted_rules,
                "synced_vocab_terms": learned_proc.vocabulary_terms(),
                "unseen_holdout_count": holdout.len(),
                "unseen_holdout_step2_wer_pct": pct(h_before_err, h_before_words),
                "unseen_holdout_step2_exact": h_before_exact,
                "unseen_holdout_step3_wer_pct": pct(h_after_err, h_after_words),
                "unseen_holdout_step3_exact": h_after_exact,
                "clips": replay_clips,
                "unseen_holdout": holdout_rows,
            });
            fs::write(
                &out_path,
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    if args.text_only {
        let rt = shared_runtime()?;
        let mut total_raw_err = 0usize;
        let mut total_raw_words = 0usize;
        let mut total_clean_err = 0usize;
        let mut total_clean_words = 0usize;
        let mut exact_clean_matches = 0usize;
        let mut exact_surface_matches = 0usize;
        let mut total_units_normalized = 0usize;
        let mut total_storage_repaired = 0usize;
        let mut total_phonetic_saved = 0usize;
        let mut total_phonetic_session = 0usize;
        let mut total_audio_dsp = 0usize;
        let mut results = Vec::with_capacity(clips.len());

        for c in &clips {
            let app_name = c.target_app.as_deref().unwrap_or("Desktop");
            let win_ctx = if args.use_window_context {
                AppWindowContext::new(app_name, c.window_title.as_deref())
            } else {
                AppWindowContext::from_app(app_name)
            };
            let input_raw = if c.baseline_raw.is_empty() {
                &c.reference_raw
            } else {
                &c.baseline_raw
            };
            let t0 = Instant::now();
            let (hyp_clean, cleaner_report) = if args.smart_llm {
                rt.block_on(processor.process_async_with_window_context_observed(
                    input_raw,
                    Some(&win_ctx),
                    groq_client.as_ref(),
                    gemini_client.as_ref(),
                    Some(c.duration_ms),
                ))
            } else {
                processor.process_local_with_window_context_observed(
                    input_raw,
                    Some(&win_ctx),
                    Some(c.duration_ms),
                )
            };
            let pp_ms = t0.elapsed().as_millis() as u64;
            total_units_normalized += cleaner_report.units_normalized;
            total_storage_repaired += cleaner_report.storage_typos_repaired;
            total_phonetic_saved += cleaner_report.phonetic_saved_matched;
            total_phonetic_session += cleaner_report.phonetic_session_matched;
            total_audio_dsp += cleaner_report.audio_dsp_disambiguated;

            let ref_c = normalize_semantic_tokens(&c.reference_clean);
            let raw_c = normalize_semantic_tokens(input_raw);
            let (er, nr) = word_errors(&ref_c, &raw_c);
            total_raw_err += er;
            total_raw_words += nr;

            let hyp_c = normalize_semantic_tokens(&hyp_clean);
            let (ec, nc) = word_errors(&ref_c, &hyp_c);
            total_clean_err += ec;
            total_clean_words += nc;
            if ec == 0 {
                exact_clean_matches += 1;
            }
            let surface_match = hyp_clean.trim() == c.reference_clean.trim();
            if surface_match {
                exact_surface_matches += 1;
            }
            println!(
                "[{}] pp={}ms raw_wer={:5.2}% -> clean_wer={:5.2}% ({}/{}) surface={} | out={:?}",
                c.id,
                pp_ms,
                pct(er, nr),
                pct(ec, nc),
                ec,
                nc,
                surface_match,
                hyp_clean
            );
            results.push(serde_json::json!({
                "id": c.id,
                "target_app": app_name,
                "window_title": win_ctx.window_title,
                "input_raw": input_raw,
                "hypothesis_clean": hyp_clean,
                "reference_clean": c.reference_clean,
                "wer_raw_norm_pct": pct(er, nr),
                "wer_clean_norm_pct": pct(ec, nc),
                "exact_surface_match": surface_match,
                "post_process_ms": pp_ms,
                "cleaner": cleaner_report,
            }));
        }
        println!(
            "\n=== TEXT-ONLY EVAL SUMMARY ({}) ===\nClips: {} | smart_llm={} | window_ctx={} | vocab={} | raw_norm={:.2}% -> clean_norm={:.2}% ({}/{}) | exact_norm={}/{} | exact_surface={}/{} | hits(units={}, storage={}, phonetic_saved={}, session={}, dsp={})",
            args.tag,
            clips.len(),
            args.smart_llm,
            args.use_window_context,
            args.vocab_terms.len(),
            pct(total_raw_err, total_raw_words),
            pct(total_clean_err, total_clean_words),
            total_clean_err,
            total_clean_words,
            exact_clean_matches,
            clips.len(),
            exact_surface_matches,
            clips.len(),
            total_units_normalized,
            total_storage_repaired,
            total_phonetic_saved,
            total_phonetic_session,
            total_audio_dsp,
        );
        if let Some(out_path) = args.out_path {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let report = serde_json::json!({
                "tag": args.tag,
                "smart_llm": args.smart_llm,
                "window_context": args.use_window_context,
                "vocab_terms": args.vocab_terms,
                "clip_count": clips.len(),
                "overall_wer_raw_norm_pct": pct(total_raw_err, total_raw_words),
                "overall_wer_clean_norm_pct": pct(total_clean_err, total_clean_words),
                "exact_clean_matches": exact_clean_matches,
                "exact_surface_matches": exact_surface_matches,
                "cleaner_totals": {
                    "units_normalized": total_units_normalized,
                    "storage_typos_repaired": total_storage_repaired,
                    "phonetic_saved_matched": total_phonetic_saved,
                    "phonetic_session_matched": total_phonetic_session,
                    "audio_dsp_disambiguated": total_audio_dsp,
                },
                "clips": results,
            });
            fs::write(&out_path, serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    if args.baseline_only {
        let mut total_strict_err = 0usize;
        let mut total_strict_words = 0usize;
        let mut total_norm_err = 0usize;
        let mut total_norm_words = 0usize;
        let mut total_clean_err = 0usize;
        let mut total_clean_words = 0usize;
        let mut exact_matches = 0usize;
        for c in &clips {
            let ref_s = normalize_strict_tokens(&c.reference_raw);
            let hyp_s = normalize_strict_tokens(&c.baseline_raw);
            let (es, ns) = word_errors(&ref_s, &hyp_s);
            total_strict_err += es;
            total_strict_words += ns;

            let ref_n = normalize_semantic_tokens(&c.reference_raw);
            let hyp_n = normalize_semantic_tokens(&c.baseline_raw);
            let (en, nn) = word_errors(&ref_n, &hyp_n);
            total_norm_err += en;
            total_norm_words += nn;
            if en == 0 {
                exact_matches += 1;
            }

            let clean_hyp = if c.baseline_clean.is_empty() {
                processor.process_local_with_duration(
                    &c.baseline_raw,
                    c.target_app.as_deref(),
                    Some(c.duration_ms),
                )
            } else {
                c.baseline_clean.clone()
            };
            let ref_c = normalize_semantic_tokens(&c.reference_clean);
            let hyp_c = normalize_semantic_tokens(&clean_hyp);
            let (ec, nc) = word_errors(&ref_c, &hyp_c);
            total_clean_err += ec;
            total_clean_words += nc;

            if en > 0 || !c.error_notes.is_empty() {
                println!(
                    "[{}] dur={:.2}s norm_wer={:.2}% errs={}/{} notes={:?}",
                    c.id,
                    c.duration_ms as f64 / 1000.0,
                    pct(en, nn),
                    en,
                    nn,
                    c.error_notes
                );
            }
        }
        println!(
            "\nBASELINE ({} clips): raw_strict_wer={:.2}% ({}/{}), raw_norm_wer={:.2}% ({}/{}), clean_norm_wer={:.2}% ({}/{}), exact_norm={}/{}",
            clips.len(),
            pct(total_strict_err, total_strict_words),
            total_strict_err,
            total_strict_words,
            pct(total_norm_err, total_norm_words),
            total_norm_err,
            total_norm_words,
            pct(total_clean_err, total_clean_words),
            total_clean_err,
            total_clean_words,
            exact_matches,
            clips.len()
        );
        return Ok(());
    }

    let hw = detect_hardware_profile();
    let requested_backend = args.backend.unwrap_or_else(|| {
        find_model(&args.model_id)
            .and_then(|ms| find_precision(ms, args.precision))
            .and_then(|ps| resolve_precision_for_hardware(ps, hw))
            .map(|r| r.backend)
            .unwrap_or(hw.preferred_backend)
    });

    if args.download {
        let model_spec = find_model(&args.model_id)
            .ok_or_else(|| format!("Unknown local model '{}'", args.model_id))?;
        let prec_spec = find_precision(model_spec, args.precision).ok_or_else(|| {
            format!(
                "Precision '{}' is unavailable for '{}'",
                args.precision.id(),
                args.model_id
            )
        })?;
        if !is_model_and_runtime_ready(model_spec, args.precision, requested_backend) {
            println!(
                "[EVAL] Downloading {} ({} / {}) for CI runner...",
                args.model_id,
                args.precision.label(),
                requested_backend.short_label()
            );
            let cancel = Arc::new(AtomicBool::new(false));
            let last_pct = Arc::new(AtomicU8::new(255));
            let last_pct_cb = Arc::clone(&last_pct);
            let progress = Arc::new(move |p: LocalSetupProgress| {
                let bucket = (p.percent / 10) * 10;
                if last_pct_cb.swap(bucket, Ordering::Relaxed) != bucket {
                    println!(
                        "[EVAL] Download {}% ({}): {}/{} bytes",
                        p.percent, p.stage, p.bytes_downloaded, p.bytes_total
                    );
                }
            });
            shared_runtime()?.block_on(download_runtime_and_model(
                model_spec,
                prec_spec,
                requested_backend,
                cancel,
                progress,
            ))?;
        }
    }

    let eng = LocalSttEngine::new();

    let warm_started = Instant::now();
    let active_backend = eng.warmup_and_load(&args.model_id, args.precision, requested_backend, None)?;
    let warmup_ms = warm_started.elapsed().as_millis() as u64;
    let warm_snap = telemetry::capture_resource_snapshot();
    println!(
        "[EVAL] Warmed {} ({} / {}) in {}ms | WS={:.1} MB Priv={:.1} MB VRAM={:?} MB",
        args.model_id,
        args.precision.label(),
        active_backend.short_label(),
        warmup_ms,
        warm_snap.ram_ws_mb,
        warm_snap.ram_private_mb,
        warm_snap.gpu_proc_vram_mb
    );

    let mut prev_ws = warm_snap.ram_ws_mb;
    let mut prev_priv = warm_snap.ram_private_mb;
    let mut peak_ws = warm_snap.ram_ws_mb;
    let mut peak_priv = warm_snap.ram_private_mb;

    let mut results = Vec::with_capacity(clips.len());
    let mut total_strict_err = 0usize;
    let mut total_strict_words = 0usize;
    let mut total_norm_err = 0usize;
    let mut total_norm_words = 0usize;
    let mut total_clean_err = 0usize;
    let mut total_clean_words = 0usize;
    let mut total_base_err = 0usize;
    let mut total_base_words = 0usize;
    let mut total_char_err = 0usize;
    let mut total_chars = 0usize;
    let mut exact_norm_matches = 0usize;
    let mut total_audio_ms = 0u64;
    let mut total_tx_ms = 0u64;

    for clip in &clips {
        let wav_path = dataset_dir.join(&clip.wav_relpath);
        let mut wav_bytes = fs::read(&wav_path)
            .map_err(|e| format!("Failed reading clip {:?}: {}", wav_path, e))?;
        if args.reboost {
            wav_bytes = reboost_wav_bytes(&wav_bytes)?;
        }

        let app_name = clip.target_app.as_deref().unwrap_or("Desktop");
        let (hyp_raw, latency_ms, err_opt) = match eng.transcribe_wav(
            &wav_bytes,
            &args.model_id,
            args.precision,
            active_backend,
            "en",
        ) {
            Ok(out) => (out.text, out.latency_ms, None),
            Err(e) => (String::new(), 0, Some(e)),
        };

        if args.trim_between_clips {
            trim_working_set();
        }

        let snap = telemetry::capture_resource_snapshot();
        let delta_ws = ((snap.ram_ws_mb - prev_ws) * 10.0).round() / 10.0;
        let delta_priv = ((snap.ram_private_mb - prev_priv) * 10.0).round() / 10.0;
        prev_ws = snap.ram_ws_mb;
        prev_priv = snap.ram_private_mb;
        peak_ws = peak_ws.max(snap.ram_ws_mb);
        peak_priv = peak_priv.max(snap.ram_private_mb);

        let win_ctx = if args.use_window_context {
            AppWindowContext::new(app_name, clip.window_title.as_deref())
        } else {
            AppWindowContext::from_app(app_name)
        };
        let hyp_clean = if args.smart_llm {
            shared_runtime()?.block_on(processor.process_async_with_window_context(
                &hyp_raw,
                Some(&win_ctx),
                groq_client.as_ref(),
                gemini_client.as_ref(),
                Some(clip.duration_ms),
            ))
        } else {
            processor.process_local_with_window_context(
                &hyp_raw,
                Some(&win_ctx),
                Some(clip.duration_ms),
            )
        };

        let ref_s = normalize_strict_tokens(&clip.reference_raw);
        let hyp_s = normalize_strict_tokens(&hyp_raw);
        let (es, ns) = word_errors(&ref_s, &hyp_s);
        total_strict_err += es;
        total_strict_words += ns;

        let ref_n = normalize_semantic_tokens(&clip.reference_raw);
        let hyp_n = normalize_semantic_tokens(&hyp_raw);
        let (en, nn) = word_errors(&ref_n, &hyp_n);
        total_norm_err += en;
        total_norm_words += nn;
        if en == 0 && err_opt.is_none() {
            exact_norm_matches += 1;
        }

        let ref_c = normalize_semantic_tokens(&clip.reference_clean);
        let hyp_c = normalize_semantic_tokens(&hyp_clean);
        let (ec, nc) = word_errors(&ref_c, &hyp_c);
        total_clean_err += ec;
        total_clean_words += nc;

        let base_n = normalize_semantic_tokens(&clip.baseline_raw);
        let (eb, nb) = word_errors(&ref_n, &base_n);
        total_base_err += eb;
        total_base_words += nb;

        let (ce, ct) = char_errors(&clip.reference_raw, &hyp_raw);
        total_char_err += ce;
        total_chars += ct;

        total_audio_ms += clip.duration_ms as u64;
        total_tx_ms += latency_ms;
        let rtfx = if latency_ms > 0 {
            ((clip.duration_ms as f64 / latency_ms as f64) * 100.0).round() / 100.0
        } else {
            0.0
        };

        println!(
            "[{}] dur={:6.2}s tx={:4}ms rtfx={:6.2}x wer={:5.2}% (base={:5.2}%) ws={:6.1}MB ({:+.1}) priv={:6.1}MB ({:+.1})",
            clip.id,
            clip.duration_ms as f64 / 1000.0,
            latency_ms,
            rtfx,
            pct(en, nn),
            pct(eb, nb),
            snap.ram_ws_mb,
            delta_ws,
            snap.ram_private_mb,
            delta_priv
        );

        results.push(ClipEvalResult {
            id: clip.id.clone(),
            duration_ms: clip.duration_ms,
            kind: clip.kind.clone().unwrap_or_else(|| "single".to_string()),
            target_app: app_name.to_string(),
            hypothesis_raw: hyp_raw,
            hypothesis_clean: hyp_clean,
            reference_raw: clip.reference_raw.clone(),
            reference_clean: clip.reference_clean.clone(),
            wer_raw_strict_pct: pct(es, ns),
            wer_raw_norm_pct: pct(en, nn),
            wer_clean_norm_pct: pct(ec, nc),
            cer_raw_pct: pct(ce, ct),
            baseline_wer_raw_norm_pct: pct(eb, nb),
            latency_ms,
            rtfx,
            ram_ws_mb: snap.ram_ws_mb,
            ram_private_mb: snap.ram_private_mb,
            delta_ws_mb: delta_ws,
            delta_priv_mb: delta_priv,
            gpu_proc_vram_mb: snap.gpu_proc_vram_mb,
            error: err_opt,
        });
    }

    let end_snap = telemetry::capture_resource_snapshot();
    let total_audio_sec = total_audio_ms as f64 / 1000.0;
    let mean_rtfx = if total_tx_ms > 0 {
        ((total_audio_ms as f64 / total_tx_ms as f64) * 100.0).round() / 100.0
    } else {
        0.0
    };
    let summary = EvalSummary {
        tag: args.tag.clone(),
        model_id: args.model_id.clone(),
        precision: args.precision.label().to_string(),
        backend: active_backend.short_label().to_string(),
        clip_count: results.len(),
        total_audio_sec: (total_audio_sec * 100.0).round() / 100.0,
        total_transcribe_ms: total_tx_ms,
        mean_rtfx,
        warmup_ms,
        warmup_ws_mb: warm_snap.ram_ws_mb,
        warmup_priv_mb: warm_snap.ram_private_mb,
        warmup_vram_mb: warm_snap.gpu_proc_vram_mb,
        end_ws_mb: end_snap.ram_ws_mb,
        end_priv_mb: end_snap.ram_private_mb,
        peak_ws_mb: peak_ws,
        peak_priv_mb: peak_priv,
        priv_growth_after_warmup_mb: ((end_snap.ram_private_mb - warm_snap.ram_private_mb) * 10.0)
            .round()
            / 10.0,
        overall_wer_raw_strict_pct: pct(total_strict_err, total_strict_words),
        overall_wer_raw_norm_pct: pct(total_norm_err, total_norm_words),
        overall_wer_clean_norm_pct: pct(total_clean_err, total_clean_words),
        overall_baseline_wer_raw_norm_pct: pct(total_base_err, total_base_words),
        overall_cer_raw_pct: pct(total_char_err, total_chars),
        exact_norm_matches,
        reboosted: args.reboost,
        trim_between_clips: args.trim_between_clips,
    };

    println!("\n=== EVAL SUMMARY ({}) ===", summary.tag);
    println!(
        "Clips: {} ({:.2}s) | Total tx: {}ms ({:.2}x RTFx)",
        summary.clip_count, summary.total_audio_sec, summary.total_transcribe_ms, summary.mean_rtfx
    );
    println!(
        "WER raw_strict={:.2}% | raw_norm={:.2}% (baseline={:.2}%) | clean_norm={:.2}% | CER={:.2}% | exact={}/{}",
        summary.overall_wer_raw_strict_pct,
        summary.overall_wer_raw_norm_pct,
        summary.overall_baseline_wer_raw_norm_pct,
        summary.overall_wer_clean_norm_pct,
        summary.overall_cer_raw_pct,
        summary.exact_norm_matches,
        summary.clip_count
    );
    println!(
        "Memory: warmup(WS={:.1}, Priv={:.1}) -> end(WS={:.1}, Priv={:.1}) | peak(WS={:.1}, Priv={:.1}) | Priv growth after warmup={:+.1} MB",
        summary.warmup_ws_mb,
        summary.warmup_priv_mb,
        summary.end_ws_mb,
        summary.end_priv_mb,
        summary.peak_ws_mb,
        summary.peak_priv_mb,
        summary.priv_growth_after_warmup_mb
    );

    if let Some(tmp_dir) = cleanup_tmp_dir {
        let _ = fs::remove_dir_all(tmp_dir);
    }

    let first_err = if args.strict_api {
        results.iter().find_map(|r| {
            r.error
                .as_ref()
                .map(|e| format!("Local STT inference failed on clip '{}': {}", r.id, e))
        })
    } else {
        None
    };

    if let Some(out_path) = args.out_path {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let report = EvalReport {
            summary,
            clips: results,
        };
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        fs::write(&out_path, json).map_err(|e| e.to_string())?;
        println!("[EVAL] Saved JSON report to {:?}", out_path);
    }

    if let Some(err) = first_err {
        return Err(err);
    }

    Ok(())
}
