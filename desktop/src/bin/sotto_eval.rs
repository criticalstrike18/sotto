// Copyright (c) 2026 Sotto
// Golden Eval Runner: benchmarks LocalSttEngine accuracy (WER/CER), latency (RTFx),
// Working Set RAM, Private Commit, and GPU VRAM across frozen WAV clips.

use serde::{Deserialize, Serialize};
use sotto_desktop::audio::filter::apply_digital_gain_f32;
use sotto_desktop::audio::resample::float_to_pcm16;
use sotto_desktop::audio::wav::encode_pcm16_to_wav;
use sotto_desktop::cleaner::{PostProcessOptions, PostProcessor};
use sotto_desktop::router::hardware::detect_hardware_profile;
use sotto_desktop::router::local_catalog::{ExecutionBackend, PrecisionTier};
use sotto_desktop::router::local_engine::{decode_wav_to_f32_16k_mono, LocalSttEngine};
use sotto_desktop::{telemetry, trim_working_set};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Deserialize)]
struct GoldenClip {
    id: String,
    wav_relpath: String,
    duration_ms: u32,
    kind: Option<String>,
    target_app: Option<String>,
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
        }
        i += 1;
    }
    out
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
    let dataset_dir = args
        .dataset
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut clips = load_dataset(&args.dataset)?;
    if let Some(limit) = args.limit {
        clips.truncate(limit);
    }
    if clips.is_empty() {
        return Err("Dataset contains zero clips".to_string());
    }

    let processor = PostProcessor::new(PostProcessOptions::default());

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
    let requested_backend = args.backend.unwrap_or(hw.preferred_backend);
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

        let hyp_clean = processor.process_local_with_duration(
            &hyp_raw,
            Some(app_name),
            Some(clip.duration_ms),
        );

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

    Ok(())
}
