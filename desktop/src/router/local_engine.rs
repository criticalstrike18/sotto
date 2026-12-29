// Copyright (c) 2026 Sotto
// Local ONNX Runtime / TensorRT-RTX / CUDA inference engine for NVIDIA NeMo
// Parakeet TDT & Canary AED speech-to-text models, including 90%->100% warmup
// pass, automatic GPU->CPU fallback, and 5-minute idle VRAM unloading.

use crate::audio::resample::resample_sinc;
use crate::router::local_catalog::{
    find_model, find_precision, normalize_language_code, ExecutionBackend, LocalModelArch,
    LocalModelSpec, PrecisionTier,
};
use crate::router::local_downloader::{
    artifact_target_path, is_model_downloaded, is_runtime_ready, ort_library_path,
    resolve_installed_runtime_backend, runtime_dir, shared_models_dir, tensorrt_cache_dir,
    LocalSetupProgress, SetupProgressCallback, RUNTIME_MANIFEST_VERSION,
};
use half::f16;
use ndarray::{s, Array, Array1, Array2, Array3, Array4, ArrayD, ArrayView, Dimension, Ix2, Ix3, Ix4};
use ort::environment::Environment;
use ort::ep;
use ort::memory::{AllocationDevice, AllocatorType, MemoryInfo, MemoryType};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::{IoBinding, Session, SessionInputValue, SessionInputs, SessionOutputs};
use ort::value::{DynValue, Tensor, TensorElementType};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const LOCAL_IDLE_UNLOAD_TIMEOUT: Duration = Duration::from_secs(300); // 5 minutes

/// Fixed TensorRT-RTX encoder frame buckets (`100` frames/sec via NeMo frontend).
/// Quantizing `audio_signal`'s time axis to these 5 shapes (while still passing true
/// `length = feat_len`) stops TensorRT-RTX from compiling and permanently pinning
/// ~230-300 MB of host Private Commit for every arbitrary recording length, while
/// keeping padding overhead small around the 20s soft-pause split (`2150`).
const TRT_ENCODER_FRAME_BUCKETS: &[usize] = &[400, 900, 1500, 2150, 2700];

pub(crate) fn select_trt_frame_bucket(feat_len: usize) -> usize {
    for &bucket in TRT_ENCODER_FRAME_BUCKETS {
        if feat_len <= bucket {
            return bucket;
        }
    }
    if feat_len <= 2800 {
        2800
    } else {
        feat_len
    }
}

pub(crate) fn pad_features_to_bucket(
    features: Array3<f32>,
    feat_len: usize,
    bucket_len: usize,
) -> Array3<f32> {
    let shape = features.shape();
    let batch = shape[0];
    let feat_dim = shape[1];
    let cur_len = shape[2];
    if cur_len == bucket_len && feat_len <= bucket_len {
        return features;
    }
    let copy_len = feat_len.min(cur_len).min(bucket_len);
    let mut padded = Array3::<f32>::zeros((batch, feat_dim, bucket_len));
    padded
        .slice_mut(s![.., .., ..copy_len])
        .assign(&features.slice(s![.., .., ..copy_len]));
    padded
}

#[derive(Debug, Clone)]
pub struct LocalTranscriptionOutput {
    pub text: String,
    pub latency_ms: u64,
    pub backend: ExecutionBackend,
}

#[derive(Debug, serde::Deserialize)]
struct NeMoConfig {
    #[serde(default = "default_max_tokens")]
    max_tokens_per_step: usize,
    #[serde(default)]
    features_size: Option<u32>,
}

fn default_max_tokens() -> usize {
    10
}

#[derive(Debug, serde::Deserialize)]
struct CohereGenerationConfig {
    #[serde(default)]
    max_length: Option<usize>,
    #[serde(default)]
    eos_token_id: Option<usize>,
}

struct CohereTokenizer {
    id_to_token: Vec<String>,
    is_special: Vec<bool>,
    token_to_id: HashMap<String, usize>,
}

impl CohereTokenizer {
    fn decode_tokens(&self, token_ids: &[usize]) -> String {
        let mut out = String::new();
        let mut pending_bytes: Vec<u8> = Vec::new();
        let flush_bytes = |pending: &mut Vec<u8>, dst: &mut String| {
            if !pending.is_empty() {
                dst.push_str(&String::from_utf8_lossy(pending));
                pending.clear();
            }
        };

        for &id in token_ids {
            let Some(tok) = self.id_to_token.get(id) else {
                continue;
            };
            if self.is_special.get(id).copied().unwrap_or(false)
                || tok.is_empty()
                || tok == "<unk>"
                || tok == "<pad>"
                || tok == "<|endoftext|>"
                || (tok.starts_with("<|") && tok.ends_with("|>"))
            {
                continue;
            }
            if tok.len() == 6 && tok.starts_with("<0x") && tok.ends_with('>') {
                if let Ok(byte) = u8::from_str_radix(&tok[3..5], 16) {
                    pending_bytes.push(byte);
                    continue;
                }
            }
            flush_bytes(&mut pending_bytes, &mut out);
            for ch in tok.chars() {
                if ch == '▁' {
                    out.push(' ');
                } else {
                    out.push(ch);
                }
            }
        }
        flush_bytes(&mut pending_bytes, &mut out);
        out.strip_prefix(' ').unwrap_or(&out).trim_end().to_string()
    }
}

struct EnvHolder {
    dll_path: PathBuf,
    backend_family: ExecutionBackend,
    env: Arc<Environment>,
    _preloaded: Vec<libloading::Library>,
}

static ORT_ENV_STATE: OnceLock<Mutex<Option<EnvHolder>>> = OnceLock::new();

fn ort_env_mutex() -> &'static Mutex<Option<EnvHolder>> {
    ORT_ENV_STATE.get_or_init(|| Mutex::new(None))
}

struct LoadedModel {
    model_id: String,
    precision: PrecisionTier,
    backend: ExecutionBackend,
    arch: LocalModelArch,
    max_tokens_per_step: usize,
    preprocessor_path: Option<PathBuf>,
    decoder_path: PathBuf,
    intra_threads: usize,
    preprocessor: Option<Session>,
    encoder: Session,
    decoder: Option<Session>,
    cpu_compacted: bool,
    vocab: Vec<String>,
    token_to_id: HashMap<String, usize>,
    blank_id: usize,
    cohere_tokenizer: Option<CohereTokenizer>,
    cohere_max_length: usize,
    cohere_eos_id: usize,
    last_used: Instant,
}

const GPU_FALLBACK_COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Default)]
struct EngineInner {
    loaded: Option<LoadedModel>,
    last_error: Option<String>,
    last_warmup_steps: Vec<crate::telemetry::TelemetryStepRecord>,
    last_inference_steps: Vec<crate::telemetry::TelemetryStepRecord>,
    gpu_fallback_until: Option<(String, PrecisionTier, Instant)>,
}

fn should_reload_for_request(
    loaded: Option<(&str, PrecisionTier, ExecutionBackend)>,
    requested_model_id: &str,
    requested_precision: PrecisionTier,
    requested_backend: ExecutionBackend,
    cpu_fallback_cooldown_active: bool,
) -> bool {
    match loaded {
        Some((m_id, prec, backend)) => {
            m_id != requested_model_id
                || prec != requested_precision
                || (backend != requested_backend
                    && !(backend == ExecutionBackend::Cpu && cpu_fallback_cooldown_active))
        }
        None => true,
    }
}

/// Shared, thread-safe local inference handle held by `Transcriber` and `main.rs`.
#[derive(Clone, Default)]
pub struct LocalSttEngine {
    inner: Arc<Mutex<EngineInner>>,
    load_lock: Arc<Mutex<()>>,
    loaded_flag: Arc<AtomicBool>,
    gpu_resident: Arc<AtomicBool>,
}

impl LocalSttEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_last_warmup_steps(&self) -> Vec<crate::telemetry::TelemetryStepRecord> {
        self.inner
            .lock()
            .map(|mut g| std::mem::take(&mut g.last_warmup_steps))
            .unwrap_or_default()
    }

    pub fn take_last_inference_steps(&self) -> Vec<crate::telemetry::TelemetryStepRecord> {
        self.inner
            .lock()
            .map(|mut g| std::mem::take(&mut g.last_inference_steps))
            .unwrap_or_default()
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded_flag.load(Ordering::Relaxed)
    }

    pub fn loaded_summary(&self) -> Option<(String, PrecisionTier, ExecutionBackend)> {
        self.inner.try_lock().ok().and_then(|g| {
            g.loaded
                .as_ref()
                .map(|m| (m.model_id.clone(), m.precision, m.backend))
        })
    }

    pub fn has_gpu_resident_model(&self) -> bool {
        self.gpu_resident.load(Ordering::Relaxed)
    }

    /// Fires a tiny non-blocking GPU inference pulse so laptop GPUs wake from
    /// idle `P8` clocks into boost `P0` while the user is still speaking.
    /// Does not touch `last_used`, never blocks if another inference holds the
    /// engine lock, and skips silently on CPU-only or non-Cohere sessions.
    pub fn pulse_gpu_clock_if_resident(&self) -> bool {
        if !self.has_gpu_resident_model() {
            return false;
        }
        let Ok(mut guard) = self.inner.try_lock() else {
            return false;
        };
        let Some(loaded) = guard.loaded.as_mut() else {
            return false;
        };
        if loaded.backend != ExecutionBackend::Cuda || loaded.arch != LocalModelArch::CohereAsrV2 {
            return false;
        }

        let Ok(cuda_mem) = MemoryInfo::new(
            AllocationDevice::CUDA,
            0,
            AllocatorType::Device,
            MemoryType::Default,
        ) else {
            return false;
        };

        if let Some(decoder) = loaded.decoder.as_mut() {
            let (num_layers, dec_heads, enc_heads, head_dim, kv_dtype) =
                inspect_cohere_decoder_layout(decoder);
            let hidden_dim = decoder
                .inputs()
                .iter()
                .find(|o| o.name() == "encoder_hidden_states")
                .and_then(|o| o.dtype().tensor_shape())
                .and_then(|s| s.get(2).copied())
                .filter(|&d| d > 0)
                .unwrap_or(1024) as usize;
            let ids_arr = Array2::<i64>::zeros((1, 1));
            let enc_arr = Array3::<f32>::zeros((1, 1, hidden_dim));
            let ok = (|| -> Result<(), String> {
                let mut binding = decoder.create_binding().map_err(|e| e.to_string())?;
                let ids_val = make_int_2d_dyn_value(decoder, "input_ids", &ids_arr)?;
                let enc_val = make_float_dyn_value(decoder, "encoder_hidden_states", enc_arr.view())?;
                let empty_dec_k = make_empty_kv_dyn_value(kv_dtype, 1, dec_heads, head_dim)?;
                let empty_dec_v = make_empty_kv_dyn_value(kv_dtype, 1, dec_heads, head_dim)?;
                let empty_enc_k = make_empty_kv_dyn_value(kv_dtype, 1, enc_heads, head_dim)?;
                let empty_enc_v = make_empty_kv_dyn_value(kv_dtype, 1, enc_heads, head_dim)?;
                binding.bind_input("input_ids", &ids_val).map_err(|e| e.to_string())?;
                binding
                    .bind_input("encoder_hidden_states", &enc_val)
                    .map_err(|e| e.to_string())?;
                for l in 0..num_layers {
                    binding
                        .bind_input(format!("past_key_values.{l}.decoder.key"), &empty_dec_k)
                        .map_err(|e| e.to_string())?;
                    binding
                        .bind_input(format!("past_key_values.{l}.decoder.value"), &empty_dec_v)
                        .map_err(|e| e.to_string())?;
                    binding
                        .bind_input(format!("past_key_values.{l}.encoder.key"), &empty_enc_k)
                        .map_err(|e| e.to_string())?;
                    binding
                        .bind_input(format!("past_key_values.{l}.encoder.value"), &empty_enc_v)
                        .map_err(|e| e.to_string())?;
                }
                binding
                    .bind_output_to_device("logits", &cuda_mem)
                    .map_err(|e| e.to_string())?;
                let _outs = decoder.run_binding(&binding).map_err(|e| e.to_string())?;
                binding.synchronize_outputs().map_err(|e| e.to_string())?;
                Ok(())
            })();
            return ok.is_ok();
        }

        // Post deep-idle compaction fallback: wake GPU via a tiny encoder pass.
        let feat_arr = Array3::<f32>::zeros((1, 32, 128));
        let ok = (|| -> Result<(), String> {
            let mut binding = loaded.encoder.create_binding().map_err(|e| e.to_string())?;
            let feat_val =
                make_float_dyn_value(&loaded.encoder, "input_features", feat_arr.view())?;
            binding
                .bind_input("input_features", &feat_val)
                .map_err(|e| e.to_string())?;
            binding
                .bind_output_to_device("last_hidden_state", &cuda_mem)
                .map_err(|e| e.to_string())?;
            let _outs = loaded
                .encoder
                .run_binding(&binding)
                .map_err(|e| e.to_string())?;
            binding.synchronize_outputs().map_err(|e| e.to_string())?;
            Ok(())
        })();
        ok.is_ok()
    }

    pub fn last_error(&self) -> Option<String> {
        self.inner.try_lock().ok().and_then(|g| g.last_error.clone())
    }

    /// Deep-idle compaction (e.g. after 5 minutes): drops lightweight CPU
    /// preprocessor/decoder sessions & their host ORT arenas while keeping the
    /// GPU encoder weights warm so subsequent dictation wakes up in milliseconds.
    pub fn compact_cpu_if_idle(&self, idle_timeout: Duration) -> bool {
        let (dropped_prep, dropped_dec) = {
            let Ok(mut guard) = self.inner.try_lock() else {
                return false;
            };
            let Some(loaded) = guard.loaded.as_mut() else {
                return false;
            };
            if loaded.cpu_compacted || loaded.last_used.elapsed() < idle_timeout {
                return false;
            }
            let prep = loaded.preprocessor.take();
            let dec = loaded.decoder.take();
            loaded.cpu_compacted = true;
            if prep.is_none() && dec.is_none() {
                return false;
            }
            (prep, dec)
        };

        drop(dropped_prep);
        drop(dropped_dec);
        crate::trim_working_set();
        true
    }

    /// Drops loaded ONNX / TensorRT-RTX sessions from GPU VRAM and RAM once
    /// `idle_timeout` has elapsed since last transcription or warmup.
    pub fn unload_if_idle(&self, idle_timeout: Duration) -> bool {
        let evicted = {
            let Ok(mut guard) = self.inner.try_lock() else {
                return false;
            };
            let Some(loaded) = guard.loaded.as_ref() else {
                return false;
            };
            if loaded.last_used.elapsed() < idle_timeout {
                return false;
            }
            let prev = guard.loaded.take();
            if prev.is_some() {
                self.loaded_flag.store(false, Ordering::Relaxed);
                self.gpu_resident.store(false, Ordering::Relaxed);
            }
            prev
        };
        if let Some(evicted) = evicted {
            println!(
                "[Local STT] Unloaded {} ({} / {}) after {}s inactivity to free GPU/RAM.",
                evicted.model_id,
                evicted.precision.label(),
                evicted.backend.short_label(),
                idle_timeout.as_secs()
            );
            drop(evicted);
            crate::trim_working_set();
            true
        } else {
            false
        }
    }

    /// Immediately drops any currently loaded local model sessions from GPU VRAM & RAM.
    pub fn unload_now(&self) -> bool {
        let evicted = {
            let Ok(mut guard) = self.inner.lock() else {
                return false;
            };
            let prev = guard.loaded.take();
            if prev.is_some() {
                self.loaded_flag.store(false, Ordering::Relaxed);
                self.gpu_resident.store(false, Ordering::Relaxed);
            }
            prev
        };
        if let Some(m) = evicted {
            drop(m);
            crate::trim_working_set();
            true
        } else {
            false
        }
    }

    /// Initializes ONNX Runtime, loads sessions with optimal EP configuration,
    /// builds TensorRT-RTX caches if applicable, and executes a real warmup pass
    /// (progress `90..=100%`), falling back cleanly to CUDA/CPU if a GPU EP fails.
    pub fn warmup_and_load(
        &self,
        model_id: &str,
        precision: PrecisionTier,
        requested_backend: ExecutionBackend,
        progress: Option<SetupProgressCallback>,
    ) -> Result<ExecutionBackend, String> {
        let report = |pct: u8, msg: &str| {
            if let Some(ref cb) = progress {
                cb(LocalSetupProgress {
                    percent: pct,
                    stage: msg.to_string(),
                    bytes_downloaded: 0,
                    bytes_total: 0,
                    bytes_per_sec: 0.0,
                    eta_seconds: None,
                });
            }
        };

        let _load_guard = self
            .load_lock
            .lock()
            .map_err(|_| "Local engine load mutex poisoned".to_string())?;
        let res = self.warmup_and_load_inner(model_id, precision, requested_backend, &report);
        if let Err(ref err) = res {
            if let Ok(mut guard) = self.inner.lock() {
                guard.last_error = Some(err.clone());
            }
        }
        res
    }

    fn warmup_and_load_inner(
        &self,
        model_id: &str,
        precision: PrecisionTier,
        requested_backend: ExecutionBackend,
        report: &dyn Fn(u8, &str),
    ) -> Result<ExecutionBackend, String> {
        let model_spec =
            find_model(model_id).ok_or_else(|| format!("Unknown local model '{}'", model_id))?;
        let precision_spec = find_precision(model_spec, precision)
            .ok_or_else(|| format!("Model '{}' does not define {}", model_id, precision.label()))?;

        if !is_model_downloaded(model_spec, precision) {
            return Err(format!(
                "Model weights for {} ({}) are not downloaded yet.",
                model_spec.display_name,
                precision.label()
            ));
        }

        let runtime_pkg = resolve_installed_runtime_backend(requested_backend).ok_or_else(|| {
            format!(
                "{} runtime is not installed yet.",
                requested_backend.short_label()
            )
        })?;

        // Fast-path: already warm on the exact requested model, precision, and backend.
        // Re-hydrate CPU preprocessor/decoder if compacted after prolonged idle (~35ms)
        // without touching GPU encoder weights.
        {
            let mut needs_resume = false;
            let already_ready = {
                let Ok(mut guard) = self.inner.lock() else {
                    return Err("Local engine mutex poisoned".to_string());
                };
                match guard.loaded.as_mut() {
                    Some(m)
                        if m.model_id == model_spec.id
                            && m.precision == precision
                            && m.backend == requested_backend =>
                    {
                        needs_resume = (m.preprocessor_path.is_some() && m.preprocessor.is_none())
                            || m.decoder.is_none();
                        m.last_used = Instant::now();
                        true
                    }
                    _ => false,
                }
            };
            if already_ready {
                if needs_resume {
                    let (env, _) = ensure_ort_environment(runtime_pkg)?;
                    if let Ok(mut guard) = self.inner.lock() {
                        if let Some(m) = guard.loaded.as_mut() {
                            ensure_cpu_sessions_loaded(&env, m)?;
                        }
                    }
                    crate::trim_working_set();
                }
                report(
                    100,
                    &format!(
                        "Ready · {} {} ({} warmed)",
                        model_spec.display_name,
                        precision.label(),
                        requested_backend.short_label()
                    ),
                );
                return Ok(requested_backend);
            }
        }

        let mut trace = crate::telemetry::StepTrace::start(
            "warmup_begin",
            Some(serde_json::json!({
                "model": model_spec.id,
                "precision": precision.id(),
                "requested_backend": requested_backend.short_label(),
            })),
        );

        report(91, &format!("Loading {} runtime...", requested_backend.short_label()));
        let (env, loaded_runtime_family) = ensure_ort_environment(runtime_pkg)?;
        trace.mark_and_emit(
            "local_setup_step",
            "warmup_ort_env_loaded",
            Some(serde_json::json!({ "runtime_family": loaded_runtime_family.short_label() })),
        );

        // Release previously loaded model first so VRAM is reclaimed before loading the next one.
        let evicted_prev = if let Ok(mut guard) = self.inner.lock() {
            guard.last_error = None;
            let prev = guard.loaded.take();
            if prev.is_some() {
                self.loaded_flag.store(false, Ordering::Relaxed);
                self.gpu_resident.store(false, Ordering::Relaxed);
            }
            prev
        } else {
            None
        };
        if let Some(prev) = evicted_prev {
            drop(prev);
            crate::trim_working_set();
        }

        let is_cohere = model_spec.arch == LocalModelArch::CohereAsrV2;
        let preprocessor_path = if is_cohere {
            None
        } else {
            Some(shared_models_dir().join(model_spec.preprocessor_filename))
        };
        let encoder_path = artifact_target_path(
            model_spec,
            precision,
            precision_spec
                .artifacts
                .iter()
                .find(|a| a.filename == precision_spec.encoder_filename)
                .ok_or_else(|| "Encoder artifact missing from catalog".to_string())?,
        );
        let decoder_path = artifact_target_path(
            model_spec,
            precision,
            precision_spec
                .artifacts
                .iter()
                .find(|a| a.filename == precision_spec.decoder_filename)
                .ok_or_else(|| "Decoder artifact missing from catalog".to_string())?,
        );
        let model_root = crate::router::local_downloader::model_dir(model_spec.id, precision);

        let (vocab, token_to_id, blank_id, cohere_tokenizer, cohere_max_length, cohere_eos_id, features_size, max_tokens_per_step) =
            if is_cohere {
                let tok = load_cohere_tokenizer(&model_root.join("tokenizer.json"))?;
                let gen_cfg = fs::read_to_string(model_root.join("generation_config.json"))
                    .ok()
                    .and_then(|raw| serde_json::from_str::<CohereGenerationConfig>(&raw).ok());
                let max_len = gen_cfg
                    .as_ref()
                    .and_then(|c| c.max_length)
                    .unwrap_or(512)
                    .clamp(64, 1024);
                let eos_id = gen_cfg.as_ref().and_then(|c| c.eos_token_id).unwrap_or(3);
                (
                    Vec::new(),
                    tok.token_to_id.clone(),
                    0usize,
                    Some(tok),
                    max_len,
                    eos_id,
                    model_spec.features_size,
                    1usize,
                )
            } else {
                let vocab_path = model_root.join("vocab.txt");
                let config_path = model_root.join("config.json");
                let (v, t2i, b) = load_vocab_txt(&vocab_path)?;
                let nemo_cfg = fs::read_to_string(&config_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<NeMoConfig>(&raw).ok());
                let fsz = nemo_cfg
                    .as_ref()
                    .and_then(|c| c.features_size)
                    .unwrap_or(model_spec.features_size);
                let max_tok = nemo_cfg
                    .as_ref()
                    .map(|c| c.max_tokens_per_step.clamp(1, 20))
                    .unwrap_or(10);
                (v, t2i, b, None, 0usize, 3usize, fsz, max_tok)
            };

        let intra_threads = cpu_intra_threads();
        let candidates = backend_fallback_candidates(
            requested_backend,
            loaded_runtime_family,
            is_runtime_ready(ExecutionBackend::Cuda),
        );

        let warmup_samples = vec![0.0_f32; 24_000]; // 1.5s @ 16 kHz
        let mut last_attempt_err: Option<String> = None;

        for (idx, candidate_backend) in candidates.iter().copied().enumerate() {
            report(92, "Initializing acoustic feature extractor...");
            let preprocessor = if let Some(ref prep_path) = preprocessor_path {
                let sess =
                    match build_cpu_session(&env, prep_path, intra_threads.min(4), false, false) {
                        Ok(sess) => sess,
                        Err(e) => {
                            return Err(format!(
                                "Failed loading preprocessor ({:?}) on {}/{}: {}",
                                prep_path,
                                std::env::consts::OS,
                                std::env::consts::ARCH,
                                e
                            ));
                        }
                    };
                trace.mark_and_emit(
                    "local_setup_step",
                    "warmup_preprocessor_loaded",
                    Some(serde_json::json!({ "backend": "CPU" })),
                );
                Some(sess)
            } else {
                trace.mark_and_emit(
                    "local_setup_step",
                    "warmup_preprocessor_loaded",
                    Some(serde_json::json!({ "backend": "Rust-FFT" })),
                );
                None
            };

            let stage_msg = if idx == 0 {
                match candidate_backend {
                    ExecutionBackend::TensorRtRtx => {
                        "Compiling TensorRT-RTX engine (first setup only)..."
                    }
                    ExecutionBackend::Cuda => "Initializing CUDA encoder kernels...",
                    ExecutionBackend::Cpu => "Optimizing CPU encoder graph...",
                }
            } else {
                "Falling back to CPU execution engine..."
            };
            report(94, stage_msg);

            let encoder = match build_encoder_session_exact(
                &env,
                &encoder_path,
                model_spec,
                precision,
                features_size,
                candidate_backend,
                intra_threads,
            ) {
                Ok(sess) => sess,
                Err(e) => {
                    eprintln!(
                        "[Local STT] {} encoder init failed on {}/{}: {}",
                        candidate_backend.short_label(),
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                        e
                    );
                    last_attempt_err = Some(e);
                    continue;
                }
            };
            trace.mark_and_emit(
                "local_setup_step",
                "warmup_encoder_loaded",
                Some(serde_json::json!({ "backend": candidate_backend.short_label() })),
            );

            report(96, "Initializing sequence decoder...");
            let decoder = match build_decoder_session_exact(
                &env,
                &decoder_path,
                candidate_backend,
                intra_threads,
            ) {
                Ok(sess) => sess,
                Err(e) => {
                    eprintln!(
                        "[Local STT] {} decoder init failed: {}",
                        candidate_backend.short_label(),
                        e
                    );
                    last_attempt_err = Some(e);
                    continue;
                }
            };
            trace.mark_and_emit(
                "local_setup_step",
                "warmup_decoder_loaded",
                Some(serde_json::json!({ "backend": candidate_backend.short_label() })),
            );

            let mut loaded = LoadedModel {
                model_id: model_spec.id.to_string(),
                precision,
                backend: candidate_backend,
                arch: model_spec.arch,
                max_tokens_per_step,
                preprocessor_path: preprocessor_path.clone(),
                decoder_path: decoder_path.clone(),
                intra_threads,
                preprocessor,
                encoder,
                decoder: Some(decoder),
                cpu_compacted: false,
                vocab: vocab.clone(),
                token_to_id: token_to_id.clone(),
                blank_id,
                cohere_tokenizer: cohere_tokenizer.as_ref().map(|t| CohereTokenizer {
                    id_to_token: t.id_to_token.clone(),
                    is_special: t.is_special.clone(),
                    token_to_id: t.token_to_id.clone(),
                }),
                cohere_max_length,
                cohere_eos_id,
                last_used: Instant::now(),
            };

            report(98, "Running warmup inference pass...");
            match run_inference_on_loaded(
                &mut loaded,
                &warmup_samples,
                "en",
                Some(&mut trace),
                "warmup",
            ) {
                Ok(_) => {
                    loaded.last_used = Instant::now();
                    if idx > 0 {
                        crate::telemetry::record_event(
                            "local_backend_fallback",
                            serde_json::json!({
                                "model": model_spec.id,
                                "precision": precision.id(),
                                "requested": requested_backend.short_label(),
                                "active": candidate_backend.short_label(),
                                "reason": last_attempt_err,
                            }),
                        );
                    }
                    let pass_rec = trace.mark_and_emit(
                        "local_setup_step",
                        "warmup_inference_done",
                        Some(serde_json::json!({ "backend": candidate_backend.short_label() })),
                    );
                    let _ = pass_rec;
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.loaded = Some(loaded);
                        self.loaded_flag.store(true, Ordering::Relaxed);
                        self.gpu_resident
                            .store(candidate_backend != ExecutionBackend::Cpu, Ordering::Relaxed);
                        guard.last_error = None;
                        if candidate_backend == ExecutionBackend::Cpu && idx > 0 {
                            guard.gpu_fallback_until = Some((
                                model_spec.id.to_string(),
                                precision,
                                Instant::now() + GPU_FALLBACK_COOLDOWN,
                            ));
                        } else if candidate_backend != ExecutionBackend::Cpu {
                            guard.gpu_fallback_until = None;
                        }
                    }
                    // Trim temporary ONNX parser / TRT engine builder working-set pages immediately.
                    crate::trim_working_set();
                    trace.mark_and_emit(
                        "local_setup_step",
                        "warmup_post_load_trimmed",
                        Some(serde_json::json!({
                            "model": model_spec.id,
                            "precision": precision.id(),
                            "backend": candidate_backend.short_label(),
                        })),
                    );
                    let (warmup_steps, _) = trace.into_steps_and_summary();
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.last_warmup_steps = warmup_steps;
                    }
                    report(
                        100,
                        &format!(
                            "Ready · {} {} ({} warmed)",
                            model_spec.display_name,
                            precision.label(),
                            candidate_backend.short_label()
                        ),
                    );
                    return Ok(candidate_backend);
                }
                Err(e) => {
                    eprintln!(
                        "[Local STT] {} warmup inference failed: {}",
                        candidate_backend.short_label(),
                        e
                    );
                    last_attempt_err = Some(format!(
                        "{} warmup failed ({}): {}",
                        candidate_backend.short_label(),
                        model_spec.id,
                        e
                    ));
                }
            }
        }

        Err(last_attempt_err.unwrap_or_else(|| {
            format!(
                "Failed loading {} {} on {}/{}. Try Delete and re-download if weights are corrupted.",
                model_spec.display_name,
                precision.label(),
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        }))
    }

    /// Transcribes mono/multi-channel PCM16 WAV bytes locally (auto-resampling to 16 kHz if needed).
    pub fn transcribe_wav(
        &self,
        wav_bytes: &[u8],
        model_id: &str,
        precision: PrecisionTier,
        backend: ExecutionBackend,
        language: &str,
    ) -> Result<LocalTranscriptionOutput, String> {
        let mut trace = crate::telemetry::StepTrace::start(
            "local_wav_decode_start",
            Some(serde_json::json!({ "wav_bytes": wav_bytes.len() })),
        );
        let samples = decode_wav_to_f32_16k_mono(wav_bytes)?;
        trace.mark(
            "local_wav_decoded",
            Some(serde_json::json!({
                "samples_16k": samples.len(),
                "audio_ms": (samples.len() as u64 * 1000) / 16_000,
            })),
        );
        self.transcribe_samples_internal(&samples, model_id, precision, backend, language, Some(trace))
    }

    /// Transcribes mono 16 kHz normalized f32 samples (`[-1.0, 1.0]`) locally,
    /// automatically falling back to CPU EP if a GPU session fails mid-run.
    pub fn transcribe_samples(
        &self,
        samples: &[f32],
        model_id: &str,
        precision: PrecisionTier,
        requested_backend: ExecutionBackend,
        language: &str,
    ) -> Result<LocalTranscriptionOutput, String> {
        self.transcribe_samples_internal(samples, model_id, precision, requested_backend, language, None)
    }

    fn transcribe_samples_internal(
        &self,
        samples: &[f32],
        model_id: &str,
        precision: PrecisionTier,
        requested_backend: ExecutionBackend,
        language: &str,
        trace_opt: Option<crate::telemetry::StepTrace>,
    ) -> Result<LocalTranscriptionOutput, String> {
        let start = Instant::now();
        let mut trace = trace_opt.unwrap_or_else(|| {
            crate::telemetry::StepTrace::start(
                "local_samples_ready",
                Some(serde_json::json!({ "samples_16k": samples.len() })),
            )
        });

        let needs_load = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "Local engine mutex poisoned".to_string())?;
            let cooldown_active = guard
                .gpu_fallback_until
                .as_ref()
                .map(|(m, p, until)| m == model_id && *p == precision && Instant::now() < *until)
                .unwrap_or(false);
            if !cooldown_active {
                guard.gpu_fallback_until = None;
            }
            let loaded_key = guard
                .loaded
                .as_ref()
                .map(|m| (m.model_id.as_str(), m.precision, m.backend));
            should_reload_for_request(
                loaded_key,
                model_id,
                precision,
                requested_backend,
                cooldown_active,
            )
        };

        if needs_load {
            self.warmup_and_load(model_id, precision, requested_backend, None)?;
            for step in self.take_last_warmup_steps() {
                trace.push_rebased(step);
            }
        }

        let attempt = self.run_chunks_locked(samples, language, &mut trace);
        let (combined_parts, active_backend) = match attempt {
            Ok(out) => out,
            Err((err, was_gpu)) if was_gpu => {
                eprintln!(
                    "[Local STT] Runtime inference failed on GPU ({}); reloading on CPU for seamless recovery...",
                    err
                );
                crate::telemetry::record_event(
                    "local_runtime_fallback",
                    serde_json::json!({
                        "model": model_id,
                        "precision": precision.id(),
                        "error": err,
                    }),
                );
                trace.mark("local_gpu_fallback_triggered", Some(serde_json::json!({ "error": err })));
                self.unload_now();
                self.warmup_and_load(model_id, precision, ExecutionBackend::Cpu, None)?;
                if let Ok(mut g) = self.inner.lock() {
                    g.gpu_fallback_until = Some((
                        model_id.to_string(),
                        precision,
                        Instant::now() + GPU_FALLBACK_COOLDOWN,
                    ));
                }
                for step in self.take_last_warmup_steps() {
                    trace.push_rebased(step);
                }
                self.run_chunks_locked(samples, language, &mut trace)
                    .map_err(|(e, _)| {
                        let (steps, _) = trace.clone().into_steps_and_summary();
                        if let Ok(mut g) = self.inner.lock() {
                            g.last_error = Some(e.clone());
                            g.last_inference_steps = steps;
                        }
                        e
                    })?
            }
            Err((e, _)) => {
                let (steps, _) = trace.into_steps_and_summary();
                if let Ok(mut g) = self.inner.lock() {
                    g.last_error = Some(e.clone());
                    g.last_inference_steps = steps;
                }
                return Err(e);
            }
        };

        let (steps, _) = trace.into_steps_and_summary();
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_inference_steps = steps;
        }

        Ok(LocalTranscriptionOutput {
            text: crate::audio::chunker::stitch_transcripts(
                combined_parts.iter().map(String::as_str),
            ),
            latency_ms: start.elapsed().as_millis() as u64,
            backend: active_backend,
        })
    }

    fn run_chunks_locked(
        &self,
        samples: &[f32],
        language: &str,
        trace: &mut crate::telemetry::StepTrace,
    ) -> Result<(Vec<String>, ExecutionBackend), (String, bool)> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| ("Local engine mutex poisoned".to_string(), false))?;
        let loaded = guard
            .loaded
            .as_mut()
            .ok_or_else(|| ("Local model failed to stay loaded".to_string(), false))?;
        let was_gpu = loaded.backend != ExecutionBackend::Cpu;

        if (loaded.preprocessor_path.is_some() && loaded.preprocessor.is_none())
            || loaded.decoder.is_none()
        {
            let (env, _) = ensure_ort_environment(loaded.backend).map_err(|e| (e, false))?;
            ensure_cpu_sessions_loaded(&env, loaded).map_err(|e| (e, false))?;
            trace.mark("local_cpu_resumed", None);
        }

        // Keep inference chunks <= 26s (or 27.5s when absorbing a tiny <1.5s tail) so
        // TensorRT-RTX max_shapes (2800 frames = 28s) stays tight while eliminating standalone
        // sub-second tail chunks that hallucinate "Mm-hmm." / "Mm." / "Uh.".
        const MAX_CHUNK_SAMPLES: usize = 16_000 * 26;
        let chunks = split_samples_pause_aware(samples, MAX_CHUNK_SAMPLES);
        let total_chunks = chunks.len();
        let mut combined_parts = Vec::new();
        for (idx, chunk) in chunks.into_iter().enumerate() {
            // Skip tiny isolated noise/breath trailing chunks (< 500 ms) on multi-chunk runs,
            // while still allowing short single-chunk commands down to 25 ms (400 samples).
            let min_samples = if total_chunks > 1 && idx + 1 == total_chunks {
                8_000
            } else {
                400
            };
            if chunk.len() < min_samples {
                continue;
            }
            let prefix = if total_chunks <= 1 {
                "local".to_string()
            } else {
                format!("local_seg{}", idx + 1)
            };
            let part = run_inference_on_loaded(loaded, chunk, language, Some(trace), &prefix)
                .map_err(|e| (e, was_gpu))?;
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                combined_parts.push(trimmed.to_string());
            }
            if total_chunks > 1 {
                crate::trim_working_set();
            }
        }
        loaded.last_used = Instant::now();
        Ok((combined_parts, loaded.backend))
    }
}

fn split_samples_pause_aware(samples: &[f32], max_chunk_samples: usize) -> Vec<&[f32]> {
    if samples.len() <= max_chunk_samples {
        return vec![samples];
    }
    const MIN_TAIL_SAMPLES: usize = 16_000 * 3 / 2; // 1.5s
    const MAX_ABSORB_SAMPLES: usize = 16_000 * 27 + 8_000; // 27.5s (< 2800 TRT max frames)
    let soft_bytes = crate::audio::chunker::wav_bytes_for_samples(16_000 * 20);
    let hard_bytes = crate::audio::chunker::wav_bytes_for_samples(max_chunk_samples);
    let mut chunks = Vec::new();
    let mut offset = 0usize;
    while offset < samples.len() {
        let remaining = &samples[offset..];
        if remaining.len() <= max_chunk_samples {
            chunks.push(remaining);
            break;
        }
        let split_len = crate::audio::chunker::plan_chunk_split_f32(
            remaining,
            soft_bytes,
            hard_bytes,
            crate::audio::chunker::MIN_PAUSE_MS,
            crate::audio::chunker::RELAXED_PAUSE_MS,
            10_000,
        )
        .map(|p| p.sample_index.min(remaining.len()).max(1))
        .unwrap_or_else(|| max_chunk_samples.min(remaining.len()));
        // If cutting here would leave a tiny trailing breath chunk (< 1.5s), absorb it
        // into this chunk whenever the merged length fits inside the TRT 2800-frame bound.
        let tail_len = remaining.len().saturating_sub(split_len);
        if tail_len > 0 && tail_len < MIN_TAIL_SAMPLES && remaining.len() <= MAX_ABSORB_SAMPLES {
            chunks.push(remaining);
            break;
        }
        chunks.push(&remaining[..split_len]);
        offset += split_len;
    }
    chunks
}

pub(crate) fn env_supports_backend(
    loaded_runtime: ExecutionBackend,
    requested: ExecutionBackend,
) -> bool {
    match loaded_runtime {
        ExecutionBackend::TensorRtRtx => {
            matches!(requested, ExecutionBackend::TensorRtRtx | ExecutionBackend::Cpu)
        }
        ExecutionBackend::Cuda => matches!(requested, ExecutionBackend::Cuda | ExecutionBackend::Cpu),
        ExecutionBackend::Cpu => requested == ExecutionBackend::Cpu,
    }
}

pub(crate) fn backend_fallback_candidates(
    requested: ExecutionBackend,
    loaded_runtime: ExecutionBackend,
    cuda_runtime_installed: bool,
) -> Vec<ExecutionBackend> {
    let mut out = Vec::with_capacity(3);
    if env_supports_backend(loaded_runtime, requested) {
        out.push(requested);
    }
    if requested == ExecutionBackend::TensorRtRtx
        && cuda_runtime_installed
        && env_supports_backend(loaded_runtime, ExecutionBackend::Cuda)
        && !out.contains(&ExecutionBackend::Cuda)
    {
        out.push(ExecutionBackend::Cuda);
    }
    if !out.contains(&ExecutionBackend::Cpu) {
        out.push(ExecutionBackend::Cpu);
    }
    out
}

fn cpu_intra_threads() -> usize {
    let total = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (total / 2).clamp(2, 8)
}

fn ensure_ort_environment(backend: ExecutionBackend) -> Result<(Arc<Environment>, ExecutionBackend), String> {
    let custom_lib = std::env::var("SOTTO_ORT_LIBRARY_PATH")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    let dll_path = custom_lib.unwrap_or_else(|| ort_library_path(backend));
    let rt_dir = dll_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| runtime_dir(backend));

    if !dll_path.is_file() {
        return Err(format!("Missing ONNX Runtime library at {:?}", dll_path));
    }

    let mut guard = ort_env_mutex()
        .lock()
        .map_err(|_| "ORT environment mutex poisoned".to_string())?;

    if let Some(holder) = guard.as_ref() {
        configure_runtime_search_path(&rt_dir);
        if !env_supports_backend(holder.backend_family, backend) {
            return Err(format!(
                "{} runtime is active in this session. Restart Sotto once to activate {} acceleration (loaded: {:?}).",
                holder.backend_family.short_label(),
                backend.short_label(),
                holder.dll_path
            ));
        }
        return Ok((Arc::clone(&holder.env), holder.backend_family));
    }

    configure_runtime_search_path(&rt_dir);
    let preloaded = preload_runtime_dependencies(&rt_dir, backend);
    let builder = ort::init_from(&dll_path)
        .map_err(|e| format!("Failed loading ONNX Runtime from {:?}: {}", dll_path, e))?;
    let env = builder
        .with_name("sotto-local-stt")
        .with_telemetry(false)
        .build()
        .map_err(|e| format!("Failed initializing ONNX Runtime environment: {}", e))?;

    let arc_env = Arc::new(env);
    *guard = Some(EnvHolder {
        dll_path,
        backend_family: backend,
        env: Arc::clone(&arc_env),
        _preloaded: preloaded,
    });
    Ok((arc_env, backend))
}

fn configure_runtime_search_path(rt_dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::LibraryLoader::SetDllDirectoryW;
        let wide: Vec<u16> = rt_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = SetDllDirectoryW(wide.as_ptr());
        }
        prepend_env_path("PATH", rt_dir, ';');
    }
    #[cfg(target_os = "linux")]
    prepend_env_path("LD_LIBRARY_PATH", rt_dir, ':');
    #[cfg(target_os = "macos")]
    prepend_env_path("DYLD_LIBRARY_PATH", rt_dir, ':');
}

fn prepend_env_path(var: &str, dir: &Path, sep: char) {
    let dir_str = dir.to_string_lossy();
    if dir_str.is_empty() {
        return;
    }
    let current = std::env::var(var).unwrap_or_default();
    if current
        .split(sep)
        .any(|entry| !entry.is_empty() && Path::new(entry) == dir)
    {
        return;
    }
    let updated = if current.is_empty() {
        dir_str.into_owned()
    } else {
        format!("{}{}{}", dir_str, sep, current)
    };
    std::env::set_var(var, updated);
}

fn preload_runtime_dependencies(rt_dir: &Path, backend: ExecutionBackend) -> Vec<libloading::Library> {
    let mut loaded = Vec::new();
    if backend == ExecutionBackend::Cpu {
        return loaded;
    }

    #[cfg(target_os = "windows")]
    let ordered_names: &[&str] = &[
        "cudart64_12.dll",
        "cublasLt64_12.dll",
        "cublas64_12.dll",
        "nvrtc64_120_0.dll",
        "cufft64_11.dll",
        "curand64_10.dll",
        "cudnn64_9.dll",
        "cudnn_ops64_9.dll",
        "cudnn_cnn64_9.dll",
        "cudnn_graph64_9.dll",
        "cudnn_engines_precompiled64_9.dll",
        "cudnn_engines_runtime_compiled64_9.dll",
        "cudnn_heuristic64_9.dll",
        "cudnn_adv64_9.dll",
        "tensorrt_rtx_1_2.dll",
        "tensorrt_onnxparser_rtx_1_2.dll",
        "onnxruntime_providers_shared.dll",
    ];
    #[cfg(target_os = "linux")]
    let ordered_names: &[&str] = &[
        "libcudart.so.12",
        "libcublasLt.so.12",
        "libcublas.so.12",
        "libnvrtc.so.12",
        "libcufft.so.11",
        "libcurand.so.10",
        "libcudnn.so.9",
        "libcudnn_ops.so.9",
        "libcudnn_cnn.so.9",
        "libcudnn_graph.so.9",
        "libcudnn_engines_precompiled.so.9",
        "libcudnn_engines_runtime_compiled.so.9",
        "libcudnn_heuristic.so.9",
        "libcudnn_adv.so.9",
        "libonnxruntime_providers_shared.so",
    ];
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let ordered_names: &[&str] = &[];

    let mut loaded_paths: Vec<PathBuf> = Vec::new();
    for name in ordered_names {
        let p = rt_dir.join(name);
        if p.is_file() {
            if let Some(lib) = open_dep_library(&p) {
                loaded.push(lib);
                loaded_paths.push(p);
            }
        }
    }

    // Load any sibling split dependency libs we didn't explicitly name (multi-pass for topo order).
    if let Ok(entries) = fs::read_dir(rt_dir) {
        let mut extras: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && !loaded_paths.contains(p))
            .filter(|p| {
                let fname = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_ort_core = fname.starts_with("onnxruntime") || fname.starts_with("libonnxruntime");
                !is_ort_core && (fname.ends_with(".dll") || fname.contains(".so"))
            })
            .collect();
        extras.sort();

        for _pass in 0..2 {
            let mut next_extras = Vec::new();
            for p in extras {
                if let Some(lib) = open_dep_library(&p) {
                    loaded.push(lib);
                } else {
                    next_extras.push(p);
                }
            }
            if next_extras.is_empty() {
                break;
            }
            extras = next_extras;
        }
    }

    loaded
}

fn open_dep_library(path: &Path) -> Option<libloading::Library> {
    #[cfg(target_os = "linux")]
    unsafe {
        libloading::os::unix::Library::open(
            Some(path),
            libloading::os::unix::RTLD_LAZY | libloading::os::unix::RTLD_GLOBAL,
        )
        .ok()
        .map(Into::into)
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        libloading::Library::new(path).ok()
    }
}

fn build_cpu_session(
    env: &Arc<Environment>,
    model_path: &Path,
    intra_threads: usize,
    use_arena: bool,
    mem_pattern: bool,
) -> Result<Session, String> {
    Session::builder(env)
        .map_err(|e| format!("ORT session builder error: {}", e))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| format!("ORT opt error: {}", e))?
        .with_memory_pattern(mem_pattern)
        .map_err(|e| format!("ORT mem pattern error: {}", e))?
        .with_intra_threads(intra_threads.max(1))
        .map_err(|e| format!("ORT threads error: {}", e))?
        .with_execution_providers([ep::CPU::default().with_arena_allocator(use_arena).build()])
        .map_err(|e| format!("ORT CPU EP error: {}", e))?
        .commit_from_file(model_path)
        .map_err(|e| format!("Failed loading {:?}: {}", model_path, e))
}

const EP_CTX_CACHE_SCHEMA: u32 = 1;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct EpCtxCacheMeta {
    schema: u32,
    ort_version: String,
    encoder_size: u64,
    encoder_mtime_ms: u128,
    #[serde(default)]
    external_data: Option<(u64, u128)>,
    min_shapes: String,
    opt_shapes: String,
    max_shapes: String,
    max_workspace: usize,
}

fn single_file_fingerprint(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((meta.len(), mtime_ms))
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn encoder_external_data_fingerprint(encoder_path: &Path) -> Option<(u64, u128)> {
    single_file_fingerprint(&path_with_suffix(encoder_path, ".data"))
        .or_else(|| single_file_fingerprint(&path_with_suffix(encoder_path, "_data")))
}

fn encoder_file_fingerprint(path: &Path) -> Option<(u64, u128)> {
    single_file_fingerprint(path)
}

fn has_nonempty_engine_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        let is_engine = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("engine"))
            .unwrap_or(false);
        is_engine && e.metadata().map(|m| m.len() > 0).unwrap_or(false)
    })
}

fn expected_ep_ctx_meta(
    encoder_path: &Path,
    min_shapes: &str,
    opt_shapes: &str,
    max_shapes: &str,
    max_workspace: usize,
) -> Option<EpCtxCacheMeta> {
    let (encoder_size, encoder_mtime_ms) = encoder_file_fingerprint(encoder_path)?;
    let external_data = encoder_external_data_fingerprint(encoder_path);
    Some(EpCtxCacheMeta {
        schema: EP_CTX_CACHE_SCHEMA,
        ort_version: RUNTIME_MANIFEST_VERSION.to_string(),
        encoder_size,
        encoder_mtime_ms,
        external_data,
        min_shapes: min_shapes.to_string(),
        opt_shapes: opt_shapes.to_string(),
        max_shapes: max_shapes.to_string(),
        max_workspace,
    })
}

fn is_valid_ep_ctx_cache(
    ep_ctx_dir: &Path,
    ctx_onnx_path: &Path,
    meta_path: &Path,
    expected: &EpCtxCacheMeta,
) -> bool {
    if !ctx_onnx_path.is_file() || !meta_path.is_file() || !has_nonempty_engine_file(ep_ctx_dir) {
        return false;
    }
    let Ok(raw) = fs::read_to_string(meta_path) else {
        return false;
    };
    serde_json::from_str::<EpCtxCacheMeta>(&raw)
        .map(|saved| &saved == expected)
        .unwrap_or(false)
}

fn build_nvrtx_ep_dispatch(
    min_shapes: &str,
    opt_shapes: &str,
    max_shapes: &str,
    max_workspace: usize,
    cache_dir: &Path,
) -> ort::ep::ExecutionProviderDispatch {
    ep::NVRTX::default()
        .with_device_id(0)
        .with_profile_min_shapes(min_shapes)
        .with_profile_opt_shapes(opt_shapes)
        .with_profile_max_shapes(max_shapes)
        .with_max_workspace(max_workspace)
        .with_runtime_cache_path(cache_dir.to_string_lossy())
        .build()
        .error_on_failure()
}

fn build_encoder_session_exact(
    env: &Arc<Environment>,
    encoder_path: &Path,
    model: &LocalModelSpec,
    precision: PrecisionTier,
    features_size: u32,
    backend: ExecutionBackend,
    intra_threads: usize,
) -> Result<Session, String> {
    match backend {
        ExecutionBackend::TensorRtRtx => {
            const MAX_WORKSPACE_BYTES: usize = 192 * 1024 * 1024;
            let cache_dir = tensorrt_cache_dir(model.id, precision);
            let _ = fs::create_dir_all(&cache_dir);

            let min_shapes = format!("audio_signal:1x{}x1,length:1", features_size);
            let opt_shapes = format!("audio_signal:1x{}x900,length:1", features_size);
            let max_shapes = format!("audio_signal:1x{}x2800,length:1", features_size);

            let ep_ctx_dir = cache_dir.join("ep_ctx");
            let ctx_onnx_path = ep_ctx_dir.join("encoder_ep_ctx.onnx");
            let meta_path = ep_ctx_dir.join("ep_ctx_meta.json");
            let expected_meta = expected_ep_ctx_meta(
                encoder_path,
                &min_shapes,
                &opt_shapes,
                &max_shapes,
                MAX_WORKSPACE_BYTES,
            );

            // Fast path: load precompiled external-engine EPContext (~2.7s vs ~27s JIT build,
            // ~1.4 GB PeakWS vs ~7.4 GB) whenever fingerprint and shape bounds match.
            if let Some(ref meta) = expected_meta {
                if is_valid_ep_ctx_cache(&ep_ctx_dir, &ctx_onnx_path, &meta_path, meta) {
                    let nvrtx_ep = build_nvrtx_ep_dispatch(
                        &min_shapes,
                        &opt_shapes,
                        &max_shapes,
                        MAX_WORKSPACE_BYTES,
                        &cache_dir,
                    );
                    match Session::builder(env)
                        .map_err(|e| format!("ORT builder error: {}", e))?
                        .with_optimization_level(GraphOptimizationLevel::Level3)
                        .map_err(|e| format!("ORT opt error: {}", e))?
                        .with_memory_pattern(false)
                        .map_err(|e| format!("ORT mem pattern error: {}", e))?
                        .with_execution_providers([nvrtx_ep])
                        .map_err(|e| format!("TensorRT-RTX EP error: {}", e))?
                        .commit_from_file(&ctx_onnx_path)
                    {
                        Ok(sess) => {
                            println!(
                                "[Local STT] Loaded precompiled TensorRT-RTX EPContext ({} / {})",
                                model.id,
                                precision.label()
                            );
                            return Ok(sess);
                        }
                        Err(e) => {
                            eprintln!(
                                "[Local STT] Stale TensorRT-RTX EPContext cache ({}); rebuilding cleanly...",
                                e
                            );
                            let _ = fs::remove_dir_all(&ep_ctx_dir);
                        }
                    }
                }
            }

            // Cache miss: clear partial state and compile external `.engine` EPContext once.
            if expected_meta.is_some() {
                let _ = fs::remove_dir_all(&ep_ctx_dir);
                if fs::create_dir_all(&ep_ctx_dir).is_ok() {
                    let nvrtx_ep_compile = build_nvrtx_ep_dispatch(
                        &min_shapes,
                        &opt_shapes,
                        &max_shapes,
                        MAX_WORKSPACE_BYTES,
                        &cache_dir,
                    );
                    let compiled = (|| -> ort::Result<Session> {
                        Session::builder(env)?
                            .with_optimization_level(GraphOptimizationLevel::Level3)?
                            .with_memory_pattern(false)?
                            .with_config_entry("ep.context_enable", "1")?
                            .with_config_entry("ep.context_embed_mode", "0")?
                            .with_config_entry(
                                "ep.context_file_path",
                                ctx_onnx_path.to_string_lossy(),
                            )?
                            .with_execution_providers([nvrtx_ep_compile])?
                            .commit_from_file(encoder_path)
                    })();

                    match compiled {
                        Ok(sess) => {
                            if ctx_onnx_path.is_file() && has_nonempty_engine_file(&ep_ctx_dir) {
                                if let Some(ref meta) = expected_meta {
                                    if let Ok(json) = serde_json::to_string_pretty(meta) {
                                        let _ = fs::write(&meta_path, json);
                                    }
                                }
                            } else {
                                let _ = fs::remove_dir_all(&ep_ctx_dir);
                            }
                            return Ok(sess);
                        }
                        Err(e) => {
                            eprintln!(
                                "[Local STT] TensorRT-RTX EPContext export skipped ({}); falling back to standard load.",
                                e
                            );
                            let _ = fs::remove_dir_all(&ep_ctx_dir);
                        }
                    }
                }
            }

            let nvrtx_ep = build_nvrtx_ep_dispatch(
                &min_shapes,
                &opt_shapes,
                &max_shapes,
                MAX_WORKSPACE_BYTES,
                &cache_dir,
            );

            Session::builder(env)
                .map_err(|e| format!("ORT builder error: {}", e))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| format!("ORT opt error: {}", e))?
                .with_memory_pattern(false)
                .map_err(|e| format!("ORT mem pattern error: {}", e))?
                .with_execution_providers([nvrtx_ep])
                .map_err(|e| format!("TensorRT-RTX EP error: {}", e))?
                .commit_from_file(encoder_path)
                .map_err(|e| format!("TensorRT-RTX encoder load error: {}", e))
        }
        ExecutionBackend::Cuda => {
            let cuda_ep = ep::CUDA::default()
                .with_device_id(0)
                .with_arena_extend_strategy(ep::ArenaExtendStrategy::SameAsRequested)
                .with_conv_algorithm_search(ep::cuda::ConvAlgorithmSearch::Heuristic)
                .with_conv_max_workspace(false)
                .with_tf32(true)
                .build()
                .error_on_failure();

            Session::builder(env)
                .map_err(|e| format!("ORT builder error: {}", e))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| format!("ORT opt error: {}", e))?
                .with_memory_pattern(false)
                .map_err(|e| format!("ORT mem pattern error: {}", e))?
                .with_execution_providers([cuda_ep])
                .map_err(|e| format!("CUDA EP error: {}", e))?
                .commit_from_file(encoder_path)
                .map_err(|e| format!("CUDA encoder load error: {}", e))
        }
        ExecutionBackend::Cpu => build_cpu_session(env, encoder_path, intra_threads, false, false),
    }
}

fn build_decoder_session_exact(
    env: &Arc<Environment>,
    decoder_path: &Path,
    backend: ExecutionBackend,
    intra_threads: usize,
) -> Result<Session, String> {
    if backend == ExecutionBackend::Cuda {
        let cuda_ep = ep::CUDA::default()
            .with_device_id(0)
            .with_arena_extend_strategy(ep::ArenaExtendStrategy::SameAsRequested)
            .with_conv_algorithm_search(ep::cuda::ConvAlgorithmSearch::Heuristic)
            .with_conv_max_workspace(false)
            .with_tf32(true)
            .build();
        if let Ok(sess) = (|| -> ort::Result<Session> {
            let b = Session::builder(env)?;
            let b = b.with_optimization_level(GraphOptimizationLevel::Level3)?;
            let b = b.with_memory_pattern(false)?;
            let mut b = b.with_execution_providers([
                cuda_ep,
                ep::CPU::default().with_arena_allocator(true).build(),
            ])?;
            b.commit_from_file(decoder_path)
        })() {
            return Ok(sess);
        }
    }

    build_cpu_session(env, decoder_path, intra_threads.min(4), true, true)
}

fn session_input_element_type(session: &Session, input_name: &str) -> Option<TensorElementType> {
    session
        .inputs()
        .iter()
        .find(|o| o.name() == input_name)
        .and_then(|o| o.dtype().tensor_type())
}

fn make_int_1d_input(
    session: &Session,
    input_name: &str,
    values: &[i64],
) -> Result<SessionInputValue<'static>, String> {
    let dtype = session_input_element_type(session, input_name).unwrap_or(TensorElementType::Int64);
    match dtype {
        TensorElementType::Int32 => {
            let v: Vec<i32> = values.iter().map(|&x| x as i32).collect();
            let arr = Array1::from_vec(v);
            Ok(Tensor::from_array(arr).map_err(|e| e.to_string())?.into())
        }
        _ => {
            let arr = Array1::from_vec(values.to_vec());
            Ok(Tensor::from_array(arr).map_err(|e| e.to_string())?.into())
        }
    }
}

fn make_int_2d_input(
    session: &Session,
    input_name: &str,
    arr: &Array2<i64>,
) -> Result<SessionInputValue<'static>, String> {
    let dtype = session_input_element_type(session, input_name).unwrap_or(TensorElementType::Int64);
    match dtype {
        TensorElementType::Int32 => {
            let cast = arr.mapv(|v| v as i32);
            Ok(Tensor::from_array(cast).map_err(|e| e.to_string())?.into())
        }
        TensorElementType::Bool => {
            let cast = arr.mapv(|v| v != 0);
            Ok(Tensor::from_array(cast).map_err(|e| e.to_string())?.into())
        }
        _ => {
            let cloned = arr.to_owned();
            Ok(Tensor::from_array(cloned).map_err(|e| e.to_string())?.into())
        }
    }
}

fn make_float_input<D: Dimension + 'static>(
    session: &Session,
    input_name: &str,
    arr: ArrayView<'_, f32, D>,
) -> Result<SessionInputValue<'static>, String> {
    let dtype = session_input_element_type(session, input_name).unwrap_or(TensorElementType::Float32);
    match dtype {
        TensorElementType::Float16 => {
            let shape = arr.raw_dim();
            let data: Vec<f16> = arr.iter().copied().map(f16::from_f32).collect();
            let owned = Array::from_shape_vec(shape, data).map_err(|e| e.to_string())?;
            Ok(Tensor::from_array(owned).map_err(|e| e.to_string())?.into())
        }
        _ => {
            let owned = arr.to_owned();
            Ok(Tensor::from_array(owned).map_err(|e| e.to_string())?.into())
        }
    }
}

fn describe_outputs(outs: &SessionOutputs<'_>) -> String {
    outs.iter()
        .map(|(k, v)| format!("{}:{:?}", k, v.dtype()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn select_output<'r>(
    outs: &'r SessionOutputs<'_>,
    preferred_names: &[&str],
    fallback_idx: Option<usize>,
    label: &str,
) -> Result<&'r DynValue, String> {
    for name in preferred_names {
        if let Some(val) = outs.get(name) {
            return Ok(val);
        }
    }
    if let Some(idx) = fallback_idx {
        if idx < outs.len() {
            return Ok(&outs[idx]);
        }
    }
    Err(format!(
        "Missing ORT output '{}' (available: [{}])",
        label,
        describe_outputs(outs)
    ))
}

fn is_floating_dyn(val: &DynValue) -> bool {
    matches!(
        val.dtype().tensor_type(),
        Some(TensorElementType::Float32 | TensorElementType::Float16)
    )
}

fn select_tdt_state_outputs<'r>(
    outs: &'r SessionOutputs<'_>,
    logits_name: &str,
) -> Result<(&'r DynValue, &'r DynValue), String> {
    let s1 = outs
        .get("output_states_1")
        .or_else(|| outs.get("states_1"))
        .or_else(|| outs.get("out_states_1"));
    let s2 = outs
        .get("output_states_2")
        .or_else(|| outs.get("states_2"))
        .or_else(|| outs.get("out_states_2"));

    if let (Some(a), Some(b)) = (s1, s2) {
        return Ok((a, b));
    }

    // Fallback: pick the two floating-point tensors other than logits (ignoring prednet_lengths i32).
    let mut float_states: Vec<&'r DynValue> = Vec::new();
    for (idx, name) in outs.keys().enumerate() {
        if name == logits_name {
            continue;
        }
        let val = &outs[idx];
        if is_floating_dyn(val) {
            float_states.push(val);
        }
    }
    if float_states.len() >= 2 {
        return Ok((float_states[0], float_states[1]));
    }

    Err(format!(
        "Could not locate TDT LSTM state outputs (available: [{}])",
        describe_outputs(outs)
    ))
}

fn extract_float_array_dyn(val: &DynValue, label: &str) -> Result<ArrayD<f32>, String> {
    match val.dtype().tensor_type() {
        Some(TensorElementType::Float32) => val
            .try_extract_array::<f32>()
            .map(|v| v.to_owned())
            .map_err(|e| format!("Failed extracting f32 tensor '{}': {}", label, e)),
        Some(TensorElementType::Float16) => val
            .try_extract_array::<f16>()
            .map(|v| v.mapv(|x| x.to_f32()))
            .map_err(|e| format!("Failed extracting f16 tensor '{}': {}", label, e)),
        other => Err(format!(
            "Unsupported dtype {:?} for float tensor '{}'",
            other, label
        )),
    }
}

fn extract_float_array_3d(val: &DynValue, label: &str) -> Result<Array3<f32>, String> {
    let dyn_arr = extract_float_array_dyn(val, label)?;
    let ndim = dyn_arr.ndim();
    if ndim == 3 {
        return dyn_arr
            .into_dimensionality::<Ix3>()
            .map_err(|e| format!("3D cast error on '{}': {}", label, e));
    }
    if ndim == 4 && dyn_arr.shape()[1] == 1 {
        let s = dyn_arr.shape().to_vec();
        return dyn_arr
            .into_shape_with_order((s[0], s[2], s[3]))
            .map_err(|e| format!("4D->3D reshape error on '{}': {}", label, e));
    }
    Err(format!(
        "Expected 3D float tensor '{}' but got shape {:?}",
        label,
        dyn_arr.shape()
    ))
}

fn extract_logits_1d(val: &DynValue, label: &str) -> Result<Vec<f32>, String> {
    match val.dtype().tensor_type() {
        Some(TensorElementType::Float32) => val
            .try_extract_array::<f32>()
            .map(|a| a.iter().copied().collect())
            .map_err(|e| format!("Failed extracting f32 logits '{}': {}", label, e)),
        Some(TensorElementType::Float16) => val
            .try_extract_array::<f16>()
            .map(|a| a.iter().copied().map(f16::to_f32).collect())
            .map_err(|e| format!("Failed extracting f16 logits '{}': {}", label, e)),
        other => Err(format!(
            "Unsupported dtype {:?} for logits '{}'",
            other, label
        )),
    }
}

fn extract_scalar_i64(val: &DynValue, label: &str) -> Result<i64, String> {
    match val.dtype().tensor_type() {
        Some(TensorElementType::Int64) => val
            .try_extract_array::<i64>()
            .ok()
            .and_then(|a| a.iter().next().copied()),
        Some(TensorElementType::Int32) => val
            .try_extract_array::<i32>()
            .ok()
            .and_then(|a| a.iter().next().map(|&v| v as i64)),
        Some(TensorElementType::Uint64) => val
            .try_extract_array::<u64>()
            .ok()
            .and_then(|a| a.iter().next().map(|&v| v as i64)),
        Some(TensorElementType::Uint32) => val
            .try_extract_array::<u32>()
            .ok()
            .and_then(|a| a.iter().next().map(|&v| v as i64)),
        Some(TensorElementType::Float32) => val
            .try_extract_array::<f32>()
            .ok()
            .and_then(|a| a.iter().next().map(|&v| v.round() as i64)),
        other => {
            return Err(format!(
                "Unsupported integer scalar dtype {:?} for '{}'",
                other, label
            ));
        }
    }
    .ok_or_else(|| format!("Empty scalar integer tensor '{}'", label))
}

fn extract_array_i64_2d(val: &DynValue, label: &str) -> Result<Array2<i64>, String> {
    match val.dtype().tensor_type() {
        Some(TensorElementType::Int64) => val
            .try_extract_array::<i64>()
            .map_err(|e| e.to_string())?
            .into_dimensionality::<Ix2>()
            .map(|a| a.to_owned())
            .map_err(|e| format!("2D cast error on '{}': {}", label, e)),
        Some(TensorElementType::Int32) => val
            .try_extract_array::<i32>()
            .map_err(|e| e.to_string())?
            .into_dimensionality::<Ix2>()
            .map(|a| a.mapv(|v| v as i64))
            .map_err(|e| format!("2D i32 cast error on '{}': {}", label, e)),
        Some(TensorElementType::Bool) => val
            .try_extract_array::<bool>()
            .map_err(|e| e.to_string())?
            .into_dimensionality::<Ix2>()
            .map(|a| a.mapv(|v| if v { 1_i64 } else { 0_i64 }))
            .map_err(|e| format!("2D bool cast error on '{}': {}", label, e)),
        Some(TensorElementType::Float32) => val
            .try_extract_array::<f32>()
            .map_err(|e| e.to_string())?
            .into_dimensionality::<Ix2>()
            .map(|a| a.mapv(|v| if v > 0.5 { 1_i64 } else { 0_i64 }))
            .map_err(|e| format!("2D f32 mask cast error on '{}': {}", label, e)),
        Some(TensorElementType::Float16) => val
            .try_extract_array::<f16>()
            .map_err(|e| e.to_string())?
            .into_dimensionality::<Ix2>()
            .map(|a| a.mapv(|v| if v.to_f32() > 0.5 { 1_i64 } else { 0_i64 }))
            .map_err(|e| format!("2D f16 mask cast error on '{}': {}", label, e)),
        other => Err(format!(
            "Unsupported dtype {:?} for mask '{}'",
            other, label
        )),
    }
}

fn ensure_cpu_sessions_loaded(env: &Arc<Environment>, loaded: &mut LoadedModel) -> Result<(), String> {
    if loaded.preprocessor.is_none() {
        if let Some(ref prep_path) = loaded.preprocessor_path {
            let prep = build_cpu_session(env, prep_path, loaded.intra_threads.min(4), false, false)
                .map_err(|e| format!("Failed resuming preprocessor: {}", e))?;
            loaded.preprocessor = Some(prep);
        }
    }
    if loaded.decoder.is_none() {
        let dec = build_decoder_session_exact(
            env,
            &loaded.decoder_path,
            loaded.backend,
            loaded.intra_threads,
        )
        .map_err(|e| format!("Failed resuming decoder: {}", e))?;
        loaded.decoder = Some(dec);
    }
    loaded.cpu_compacted = false;
    Ok(())
}

fn run_inference_on_loaded(
    loaded: &mut LoadedModel,
    samples: &[f32],
    language: &str,
    mut trace: Option<&mut crate::telemetry::StepTrace>,
    step_prefix: &str,
) -> Result<String, String> {
    if samples.is_empty() {
        return Ok(String::new());
    }

    if loaded.arch == LocalModelArch::CohereAsrV2 {
        let input_features = extract_cohere_log_mel_features(samples);
        let feat_frames = input_features.shape()[1];
        if let Some(ref mut tr) = trace {
            tr.mark(
                &format!("{step_prefix}_preprocessor_done"),
                Some(serde_json::json!({
                    "feature_frames": feat_frames,
                    "bucket_frames": feat_frames,
                })),
            );
        }
        return decode_cohere_asr_v2(loaded, &input_features, language, trace.as_deref_mut(), step_prefix);
    }

    // 1. Preprocessor (`waveforms: [1, T]`, `waveforms_lens: [1]`)
    let (features, features_len) = {
        let preprocessor = loaded
            .preprocessor
            .as_mut()
            .ok_or_else(|| "Preprocessor session missing".to_string())?;
        let wave_arr = Array2::from_shape_vec((1, samples.len()), samples.to_vec())
            .map_err(|e| format!("Waveform shape error: {}", e))?;
        let wave_val = make_float_input(preprocessor, "waveforms", wave_arr.view())?;
        drop(wave_arr);
        let lens_val = make_int_1d_input(
            preprocessor,
            "waveforms_lens",
            &[samples.len() as i64],
        )?;

        let outs = preprocessor
            .run(ort::inputs![
                "waveforms" => wave_val,
                "waveforms_lens" => lens_val,
            ])
            .map_err(|e| format!("Preprocessor inference error: {}", e))?;

        let feat_val = select_output(&outs, &["features", "mel_features"], Some(0), "features")?;
        let flen_val = select_output(
            &outs,
            &["features_lens", "length", "features_length"],
            Some(1),
            "features_lens",
        )?;
        let features = extract_float_array_3d(feat_val, "preprocessor.features")?;
        let features_len = extract_scalar_i64(flen_val, "preprocessor.features_lens")?;
        (features, features_len)
    };

    let feat_len = (features_len.max(1) as usize).min(features.shape()[2]);
    let mut enc_features = if feat_len == features.shape()[2] {
        features
    } else {
        features.slice(s![.., .., ..feat_len]).to_owned()
    };
    let bucket_frames = if loaded.backend == ExecutionBackend::TensorRtRtx {
        let bucket = select_trt_frame_bucket(feat_len);
        enc_features = pad_features_to_bucket(enc_features, feat_len, bucket);
        bucket
    } else {
        feat_len
    };

    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_preprocessor_done"),
            Some(serde_json::json!({
                "feature_frames": feat_len,
                "bucket_frames": bucket_frames,
            })),
        );
    }

    let subtrace = trace.as_deref_mut();
    match loaded.arch {
        LocalModelArch::NemoConformerTdt => decode_tdt(loaded, &enc_features, feat_len, subtrace, step_prefix),
        LocalModelArch::NemoConformerAed => {
            decode_canary_aed(loaded, &enc_features, feat_len, language, subtrace, step_prefix)
        }
        LocalModelArch::CohereAsrV2 => unreachable!("handled via CohereAsrFeatureExtractor above"),
    }
}

fn decode_tdt(
    loaded: &mut LoadedModel,
    features: &Array3<f32>,
    feat_len: usize,
    mut trace: Option<&mut crate::telemetry::StepTrace>,
    step_prefix: &str,
) -> Result<String, String> {
    let (mut enc_outputs, enc_len) = {
        let sig_val = make_float_input(&loaded.encoder, "audio_signal", features.view())?;
        let len_val = make_int_1d_input(&loaded.encoder, "length", &[feat_len as i64])?;

        let outs = loaded
            .encoder
            .run(ort::inputs![
                "audio_signal" => sig_val,
                "length" => len_val,
            ])
            .map_err(|e| format!("Encoder inference error: {}", e))?;

        let enc_val = select_output(&outs, &["outputs", "encoder_outputs"], Some(0), "encoder.outputs")?;
        let enc_len_val = select_output(
            &outs,
            &["encoded_lengths", "length", "encoder_lengths"],
            Some(1),
            "encoder.encoded_lengths",
        )?;
        let enc_outputs = extract_float_array_3d(enc_val, "encoder.outputs")?;
        let enc_len = extract_scalar_i64(enc_len_val, "encoder.encoded_lengths")?;
        (enc_outputs, enc_len)
    };

    // Adapt `[1, T_enc, D]` to `[1, D, T_enc]` automatically if an ONNX export swaps axes.
    let decoder = loaded
        .decoder
        .as_mut()
        .ok_or_else(|| "Decoder session missing".to_string())?;

    if let Some(expected_dim) = inspect_tdt_encoder_channel_dim(decoder) {
        if enc_outputs.shape()[1] != expected_dim && enc_outputs.shape()[2] == expected_dim {
            enc_outputs = enc_outputs.permuted_axes([0, 2, 1]).to_owned();
        }
    }

    // enc_outputs shape: [1, hidden_dim, T_enc]
    let total_t = (enc_len.max(0) as usize).min(enc_outputs.shape()[2]);
    let enc_dim = enc_outputs.shape()[1];
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_encoder_done"),
            Some(serde_json::json!({
                "encoder_frames": total_t,
                "hidden_dim": enc_dim,
            })),
        );
    }
    if total_t == 0 {
        return Ok(String::new());
    }

    let (layers, hidden) = inspect_lstm_state_dims(decoder);
    let mut state1 = Array3::<f32>::zeros((layers, 1, hidden));
    let mut state2 = Array3::<f32>::zeros((layers, 1, hidden));

    let vocab_len = loaded.vocab.len();
    let blank_id = loaded.blank_id;
    let max_tokens_per_step = loaded.max_tokens_per_step;

    let mut token_ids: Vec<usize> = Vec::new();
    let mut last_token = blank_id;
    let mut t = 0usize;

    while t < total_t {
        let step_slice = enc_outputs.slice(s![0..1, 0..enc_dim, t..t + 1]).to_owned();
        let mut emitted = 0usize;
        let mut advance = 1usize;

        while emitted < max_tokens_per_step {
            let (tok, dur, next_s1, next_s2) = run_tdt_decoder_step(
                decoder,
                &step_slice,
                last_token,
                &state1,
                &state2,
                vocab_len,
            )?;

            if tok != blank_id {
                token_ids.push(tok);
                last_token = tok;
                state1 = next_s1;
                state2 = next_s2;
                emitted += 1;
            }

            if dur > 0 {
                advance = dur;
                break;
            } else if tok == blank_id {
                advance = 1;
                break;
            }
        }

        t = t.saturating_add(advance.max(1));
    }

    let text = detokenize_sentencepiece(&token_ids, &loaded.vocab, blank_id);
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_decoder_done"),
            Some(serde_json::json!({
                "tokens": token_ids.len(),
                "chars": text.chars().count(),
            })),
        );
    }
    Ok(text)
}

fn run_tdt_decoder_step(
    decoder: &mut Session,
    enc_step: &Array3<f32>,
    last_token: usize,
    state1: &Array3<f32>,
    state2: &Array3<f32>,
    vocab_len: usize,
) -> Result<(usize, usize, Array3<f32>, Array3<f32>), String> {
    let enc_val = make_float_input(decoder, "encoder_outputs", enc_step.view())?;
    let tgt_arr = Array2::from_elem((1, 1), last_token as i64);
    let tgt_val = make_int_2d_input(decoder, "targets", &tgt_arr)?;
    let len_val = make_int_1d_input(decoder, "target_length", &[1_i64])?;
    let s1_in = make_float_input(decoder, "input_states_1", state1.view())?;
    let s2_in = make_float_input(decoder, "input_states_2", state2.view())?;

    let outs = decoder
        .run(ort::inputs![
            "encoder_outputs" => enc_val,
            "targets" => tgt_val,
            "target_length" => len_val,
            "input_states_1" => s1_in,
            "input_states_2" => s2_in,
        ])
        .map_err(|e| format!("TDT decoder step failed: {}", e))?;

    let (logits_name, logits_val) = ["outputs", "logits", "joint_outputs"]
        .iter()
        .find_map(|&n| outs.get(n).map(|v| (n, v)))
        .or_else(|| {
            outs.keys()
                .enumerate()
                .find(|(idx, _)| is_floating_dyn(&outs[*idx]))
                .map(|(idx, n)| (n, &outs[idx]))
        })
        .ok_or_else(|| {
            format!(
                "Missing TDT decoder logits output (available: [{}])",
                describe_outputs(&outs)
            )
        })?;

    let logits = extract_logits_1d(logits_val, logits_name)?;
    let split_at = vocab_len.min(logits.len());
    let tok_id = argmax_f32(&logits[..split_at]);
    let dur = if split_at < logits.len() {
        argmax_f32(&logits[split_at..])
    } else {
        1
    };

    let (s1_val, s2_val) = select_tdt_state_outputs(&outs, logits_name)?;
    let s1 = extract_float_array_3d(s1_val, "decoder.output_states_1")?;
    let s2 = extract_float_array_3d(s2_val, "decoder.output_states_2")?;

    Ok((tok_id, dur, s1, s2))
}

fn build_canary_prompt_ids(
    token_to_id: &HashMap<String, usize>,
    language: &str,
) -> Result<Vec<i64>, String> {
    let norm_lang = normalize_language_code(language);
    let lang_tok = format!("<|{}|>", norm_lang);
    if !token_to_id.contains_key(&lang_tok) {
        return Err(format!(
            "Canary 1B v2 does not support language '{}' (missing prompt token {})",
            norm_lang, lang_tok
        ));
    }

    let prompt_strs = [
        " ",
        "<|startofcontext|>",
        "<|startoftranscript|>",
        "<|emo:undefined|>",
        lang_tok.as_str(),
        lang_tok.as_str(),
        "<|pnc|>",
        "<|noitn|>",
        "<|notimestamp|>",
        "<|nodiarize|>",
    ];
    let mut prompt_ids: Vec<i64> = Vec::with_capacity(prompt_strs.len());
    for p in prompt_strs {
        if let Some(&id) = token_to_id.get(p) {
            prompt_ids.push(id as i64);
        }
    }
    Ok(prompt_ids)
}

fn decode_canary_aed(
    loaded: &mut LoadedModel,
    features: &Array3<f32>,
    feat_len: usize,
    language: &str,
    mut trace: Option<&mut crate::telemetry::StepTrace>,
    step_prefix: &str,
) -> Result<String, String> {
    let prompt_ids = build_canary_prompt_ids(&loaded.token_to_id, language)?;
    let (enc_embeddings, enc_mask_i64) = {
        let sig_val = make_float_input(&loaded.encoder, "audio_signal", features.view())?;
        let len_val = make_int_1d_input(&loaded.encoder, "length", &[feat_len as i64])?;

        let outs = loaded
            .encoder
            .run(ort::inputs![
                "audio_signal" => sig_val,
                "length" => len_val,
            ])
            .map_err(|e| format!("Canary encoder error: {}", e))?;

        let emb_val = select_output(
            &outs,
            &["encoder_embeddings", "outputs"],
            Some(0),
            "canary.encoder_embeddings",
        )?;
        let mask_val = select_output(
            &outs,
            &["encoder_mask", "mask"],
            Some(1),
            "canary.encoder_mask",
        )?;
        let enc_embeddings = extract_float_array_3d(emb_val, "canary.encoder_embeddings")?;
        let enc_mask_i64 = extract_array_i64_2d(mask_val, "canary.encoder_mask")?;
        (enc_embeddings, enc_mask_i64)
    };
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_encoder_done"),
            Some(serde_json::json!({ "encoder_frames": enc_embeddings.shape().get(1).copied().unwrap_or(0) })),
        );
    }

    let eos_id = loaded
        .token_to_id
        .get("<|endoftext|>")
        .copied()
        .unwrap_or(3);

    let decoder = loaded
        .decoder
        .as_mut()
        .ok_or_else(|| "Decoder session missing".to_string())?;
    let (mems_layers, mems_dim) = inspect_canary_mems_dims(decoder);
    let mut decoder_mems = ArrayD::<f32>::zeros(ndarray::IxDyn(&[mems_layers, 1, 0, mems_dim]));

    let mut cur_ids = prompt_ids;
    let mut generated: Vec<usize> = Vec::new();
    let max_steps = 384usize;

    for _ in 0..max_steps {
        let step_len = cur_ids.len();
        let ids_i64_arr =
            Array2::from_shape_vec((1, step_len), cur_ids.clone()).map_err(|e| e.to_string())?;

        let ids_val = make_int_2d_input(decoder, "input_ids", &ids_i64_arr)?;
        let enc_val = make_float_input(
            decoder,
            "encoder_embeddings",
            enc_embeddings.view(),
        )?;
        let mask_in = make_int_2d_input(decoder, "encoder_mask", &enc_mask_i64)?;
        let mems_in = make_float_input(decoder, "decoder_mems", decoder_mems.view())?;

        let outs = decoder
            .run(ort::inputs![
                "input_ids" => ids_val,
                "encoder_embeddings" => enc_val,
                "encoder_mask" => mask_in,
                "decoder_mems" => mems_in,
            ])
            .map_err(|e| format!("Canary decoder error: {}", e))?;

        let logits_val = select_output(&outs, &["logits", "outputs"], Some(0), "canary.logits")?;
        let mems_out_val = select_output(
            &outs,
            &["decoder_hidden_states", "decoder_mems"],
            Some(1),
            "canary.decoder_hidden_states",
        )?;

        let logits = extract_float_array_3d(logits_val, "canary.logits")?;
        let shape = logits.shape();
        if shape[0] == 0 || shape[1] == 0 || shape[2] == 0 {
            return Err("Canary decoder returned empty logits".to_string());
        }
        let seq_pos = shape[1] - 1;
        let row = logits.slice(s![0, seq_pos, ..]);
        let next_tok = argmax_f32_iter(row.iter().copied());

        decoder_mems = extract_float_array_dyn(mems_out_val, "canary.decoder_hidden_states")?;

        if next_tok == eos_id {
            break;
        }
        generated.push(next_tok);
        cur_ids = vec![next_tok as i64];
    }

    let text = detokenize_sentencepiece(&generated, &loaded.vocab, usize::MAX);
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_decoder_done"),
            Some(serde_json::json!({
                "tokens": generated.len(),
                "chars": text.chars().count(),
            })),
        );
    }
    Ok(text)
}

fn inspect_tdt_encoder_channel_dim(decoder: &Session) -> Option<usize> {
    decoder
        .inputs()
        .iter()
        .find(|o| o.name() == "encoder_outputs")
        .and_then(|o| o.dtype().tensor_shape())
        .and_then(|s| s.get(1).copied())
        .filter(|&d| d > 0)
        .map(|d| d as usize)
}

fn inspect_lstm_state_dims(decoder: &Session) -> (usize, usize) {
    if let Some(outlet) = decoder.inputs().iter().find(|o| o.name() == "input_states_1") {
        if let Some(shape) = outlet.dtype().tensor_shape() {
            let layers = shape.first().copied().unwrap_or(2).max(1) as usize;
            let hidden = shape.get(2).copied().unwrap_or(640).max(1) as usize;
            return (layers, hidden);
        }
    }
    (2, 640)
}

fn inspect_canary_mems_dims(decoder: &Session) -> (usize, usize) {
    if let Some(outlet) = decoder.inputs().iter().find(|o| o.name() == "decoder_mems") {
        if let Some(shape) = outlet.dtype().tensor_shape() {
            let layers = shape.first().copied().unwrap_or(10).max(1) as usize;
            let dim = shape.get(3).copied().unwrap_or(1024).max(1) as usize;
            return (layers, dim);
        }
    }
    (10, 1024)
}

enum KvTensor {
    F16(Array4<f16>),
    F32(Array4<f32>),
}

impl KvTensor {
    fn zeros(dtype: TensorElementType, batch: usize, heads: usize, seq: usize, dim: usize) -> Self {
        match dtype {
            TensorElementType::Float16 => {
                Self::F16(Array4::from_elem((batch, heads, seq, dim), f16::ZERO))
            }
            _ => Self::F32(Array4::<f32>::zeros((batch, heads, seq, dim))),
        }
    }

    fn from_dyn(val: &DynValue, label: &str) -> Result<Self, String> {
        match val.dtype().tensor_type() {
            Some(TensorElementType::Float16) => val
                .try_extract_array::<f16>()
                .map_err(|e| format!("f16 KV extract '{}': {}", label, e))?
                .into_dimensionality::<Ix4>()
                .map(|a| Self::F16(a.to_owned()))
                .map_err(|e| format!("4D f16 KV cast '{}': {}", label, e)),
            Some(TensorElementType::Float32) => val
                .try_extract_array::<f32>()
                .map_err(|e| format!("f32 KV extract '{}': {}", label, e))?
                .into_dimensionality::<Ix4>()
                .map(|a| Self::F32(a.to_owned()))
                .map_err(|e| format!("4D f32 KV cast '{}': {}", label, e)),
            other => Err(format!("Unsupported KV cache dtype {:?} for '{}'", other, label)),
        }
    }

    fn to_input(&self) -> Result<SessionInputValue<'static>, String> {
        match self {
            Self::F16(a) => Ok(Tensor::from_array(a.to_owned())
                .map_err(|e| e.to_string())?
                .into()),
            Self::F32(a) => Ok(Tensor::from_array(a.to_owned())
                .map_err(|e| e.to_string())?
                .into()),
        }
    }
}

fn build_cohere_prompt_ids(
    token_to_id: &HashMap<String, usize>,
    language: &str,
) -> Result<Vec<i64>, String> {
    let norm_lang = normalize_language_code(language);
    let lang_tok = if norm_lang == "auto" {
        "<|unklang|>".to_string()
    } else {
        format!("<|{}|>", norm_lang)
    };
    if !token_to_id.contains_key(&lang_tok) {
        return Err(format!(
            "Cohere Transcribe 2.0 does not support language '{}' (missing prompt token {})",
            norm_lang, lang_tok
        ));
    }

    // Verified from Cohere processor_config.json + generation_config.json:
    // ["▁", "<|startofcontext|>", "<|startoftranscript|>", "<|pnc|>", "<|clean|>", "<|lang|>"]
    let prompt_strs = [
        "▁",
        "<|startofcontext|>",
        "<|startoftranscript|>",
        "<|pnc|>",
        "<|clean|>",
        lang_tok.as_str(),
    ];
    let mut prompt_ids = Vec::with_capacity(prompt_strs.len());
    for tok in prompt_strs {
        let &id = token_to_id
            .get(tok)
            .ok_or_else(|| format!("Cohere tokenizer missing prompt token '{}'", tok))?;
        prompt_ids.push(id as i64);
    }
    Ok(prompt_ids)
}

fn inspect_cohere_decoder_layout(decoder: &Session) -> (usize, usize, usize, usize, TensorElementType) {
    let mut num_layers = 0usize;
    while decoder
        .inputs()
        .iter()
        .any(|o| o.name() == format!("past_key_values.{num_layers}.decoder.key"))
    {
        num_layers += 1;
    }
    if num_layers == 0 {
        num_layers = 4;
    }
    let dec_outlet = decoder
        .inputs()
        .iter()
        .find(|o| o.name() == "past_key_values.0.decoder.key");
    let dec_heads = dec_outlet
        .and_then(|o| o.dtype().tensor_shape())
        .and_then(|s| s.get(1).copied())
        .filter(|&d| d > 0)
        .unwrap_or(4) as usize;
    let head_dim = dec_outlet
        .and_then(|o| o.dtype().tensor_shape())
        .and_then(|s| s.get(3).copied())
        .filter(|&d| d > 0)
        .unwrap_or(128) as usize;
    let kv_dtype = dec_outlet
        .and_then(|o| o.dtype().tensor_type())
        .unwrap_or(TensorElementType::Float16);
    let enc_heads = decoder
        .inputs()
        .iter()
        .find(|o| o.name() == "past_key_values.0.encoder.key")
        .and_then(|o| o.dtype().tensor_shape())
        .and_then(|s| s.get(1).copied())
        .filter(|&d| d > 0)
        .unwrap_or(8) as usize;
    (num_layers, dec_heads, enc_heads, head_dim, kv_dtype)
}

fn make_int_2d_dyn_value(
    session: &Session,
    input_name: &str,
    arr: &Array2<i64>,
) -> Result<DynValue, String> {
    let dtype = session_input_element_type(session, input_name).unwrap_or(TensorElementType::Int64);
    match dtype {
        TensorElementType::Int32 => {
            let cast = arr.mapv(|v| v as i32);
            Ok(Tensor::from_array(cast).map_err(|e| e.to_string())?.into_dyn())
        }
        TensorElementType::Bool => {
            let cast = arr.mapv(|v| v != 0);
            Ok(Tensor::from_array(cast).map_err(|e| e.to_string())?.into_dyn())
        }
        _ => {
            let cloned = arr.to_owned();
            Ok(Tensor::from_array(cloned).map_err(|e| e.to_string())?.into_dyn())
        }
    }
}

fn make_float_dyn_value<D: Dimension + 'static>(
    session: &Session,
    input_name: &str,
    arr: ArrayView<'_, f32, D>,
) -> Result<DynValue, String> {
    let dtype = session_input_element_type(session, input_name).unwrap_or(TensorElementType::Float32);
    match dtype {
        TensorElementType::Float16 => {
            let shape = arr.raw_dim();
            let data: Vec<f16> = arr.iter().copied().map(f16::from_f32).collect();
            let owned = Array::from_shape_vec(shape, data).map_err(|e| e.to_string())?;
            Ok(Tensor::from_array(owned).map_err(|e| e.to_string())?.into_dyn())
        }
        _ => {
            let owned = arr.to_owned();
            Ok(Tensor::from_array(owned).map_err(|e| e.to_string())?.into_dyn())
        }
    }
}

fn make_empty_kv_dyn_value(
    dtype: TensorElementType,
    batch: usize,
    heads: usize,
    head_dim: usize,
) -> Result<DynValue, String> {
    match dtype {
        TensorElementType::Float16 => Tensor::from_array(Array4::<f16>::from_elem(
            (batch, heads, 0, head_dim),
            f16::ZERO,
        ))
        .map(|t| t.into_dyn())
        .map_err(|e| e.to_string()),
        _ => Tensor::from_array(Array4::<f32>::zeros((batch, heads, 0, head_dim)))
            .map(|t| t.into_dyn())
            .map_err(|e| e.to_string()),
    }
}

fn argmax_last_row_logits(val: &DynValue, label: &str) -> Result<usize, String> {
    match val.dtype().tensor_type() {
        Some(TensorElementType::Float16) => {
            let view = val
                .try_extract_array::<f16>()
                .map_err(|e| format!("Failed extracting f16 logits '{}': {}", label, e))?
                .into_dimensionality::<Ix3>()
                .map_err(|e| format!("3D cast error on '{}': {}", label, e))?;
            let shape = view.shape();
            if shape[0] == 0 || shape[1] == 0 || shape[2] == 0 {
                return Err(format!("Cohere decoder returned empty logits {:?}", shape));
            }
            Ok(argmax_f32_iter(
                view.slice(s![0, shape[1] - 1, ..])
                    .iter()
                    .copied()
                    .map(f16::to_f32),
            ))
        }
        Some(TensorElementType::Float32) => {
            let view = val
                .try_extract_array::<f32>()
                .map_err(|e| format!("Failed extracting f32 logits '{}': {}", label, e))?
                .into_dimensionality::<Ix3>()
                .map_err(|e| format!("3D cast error on '{}': {}", label, e))?;
            let shape = view.shape();
            if shape[0] == 0 || shape[1] == 0 || shape[2] == 0 {
                return Err(format!("Cohere decoder returned empty logits {:?}", shape));
            }
            Ok(argmax_f32_iter(
                view.slice(s![0, shape[1] - 1, ..]).iter().copied(),
            ))
        }
        other => Err(format!("Unsupported dtype {:?} for logits '{}'", other, label)),
    }
}

fn bind_cohere_decoder_outputs(
    binding: &mut IoBinding,
    cpu_mem: &MemoryInfo<'_>,
    cuda_mem: &MemoryInfo<'_>,
    pres_dk_names: &[String],
    pres_dv_names: &[String],
    pres_ek_names: Option<&[String]>,
    pres_ev_names: Option<&[String]>,
) -> Result<(), String> {
    binding
        .bind_output_to_device("logits", cpu_mem)
        .map_err(|e| format!("Cohere IoBinding bind logits failed: {}", e))?;
    for (dk, dv) in pres_dk_names.iter().zip(pres_dv_names.iter()) {
        binding
            .bind_output_to_device(dk.as_str(), cuda_mem)
            .map_err(|e| format!("Cohere IoBinding bind '{}' failed: {}", dk, e))?;
        binding
            .bind_output_to_device(dv.as_str(), cuda_mem)
            .map_err(|e| format!("Cohere IoBinding bind '{}' failed: {}", dv, e))?;
    }
    if let (Some(ek_names), Some(ev_names)) = (pres_ek_names, pres_ev_names) {
        for (ek, ev) in ek_names.iter().zip(ev_names.iter()) {
            binding
                .bind_output_to_device(ek.as_str(), cuda_mem)
                .map_err(|e| format!("Cohere IoBinding bind '{}' failed: {}", ek, e))?;
            binding
                .bind_output_to_device(ev.as_str(), cuda_mem)
                .map_err(|e| format!("Cohere IoBinding bind '{}' failed: {}", ev, e))?;
        }
    }
    Ok(())
}

fn decode_cohere_asr_v2_cuda_iobinding(
    loaded: &mut LoadedModel,
    input_features: &Array3<f32>,
    prompt_ids: &[i64],
    cuda_mem: &MemoryInfo<'_>,
    cpu_mem: &MemoryInfo<'_>,
    mut enc_binding: IoBinding,
    mut dec_binding: IoBinding,
    mut trace: Option<&mut crate::telemetry::StepTrace>,
    step_prefix: &str,
) -> Result<String, String> {
    // 1. Run encoder keeping `last_hidden_state` directly on CUDA VRAM and leaving
    // unused `word_timestamp_logits` (~9.4 MB) / `word_boundary_logits` unbound.
    let feat_val = make_float_dyn_value(&loaded.encoder, "input_features", input_features.view())?;
    enc_binding
        .bind_input("input_features", &feat_val)
        .map_err(|e| format!("Cohere encoder IoBinding input error: {}", e))?;
    enc_binding
        .bind_output_to_device("last_hidden_state", cuda_mem)
        .map_err(|e| format!("Cohere encoder IoBinding output error: {}", e))?;
    let mut enc_outs = loaded
        .encoder
        .run_binding(&enc_binding)
        .map_err(|e| format!("Cohere encoder IoBinding error: {}", e))?;
    enc_binding
        .synchronize_outputs()
        .map_err(|e| format!("Cohere encoder sync error: {}", e))?;
    let enc_hidden = enc_outs
        .remove("last_hidden_state")
        .ok_or_else(|| "Missing encoder output 'last_hidden_state'".to_string())?;
    let encoder_frames = enc_hidden
        .dtype()
        .tensor_shape()
        .and_then(|s| s.get(1).copied())
        .unwrap_or(0);
    drop(enc_outs);
    drop(enc_binding);
    drop(feat_val);

    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_encoder_done"),
            Some(serde_json::json!({
                "encoder_frames": encoder_frames,
                "iobinding": true,
            })),
        );
    }

    // 2. Autoregressive decoder keeping `encoder_hidden_states`, cross-attention
    // encoder K/V (frozen after step 0), and self-attention decoder K/V on CUDA VRAM.
    // Only tiny `input_ids` (upload) and `logits` (~32 KB download) cross PCIe.
    let eos_id = loaded.cohere_eos_id;
    let max_tokens = loaded.cohere_max_length.max(1);
    let decoder = loaded
        .decoder
        .as_mut()
        .ok_or_else(|| "Cohere decoder session missing".to_string())?;
    let (num_layers, dec_heads, enc_heads, head_dim, kv_dtype) =
        inspect_cohere_decoder_layout(decoder);

    let past_dk_names: Vec<String> = (0..num_layers)
        .map(|l| format!("past_key_values.{l}.decoder.key"))
        .collect();
    let past_dv_names: Vec<String> = (0..num_layers)
        .map(|l| format!("past_key_values.{l}.decoder.value"))
        .collect();
    let past_ek_names: Vec<String> = (0..num_layers)
        .map(|l| format!("past_key_values.{l}.encoder.key"))
        .collect();
    let past_ev_names: Vec<String> = (0..num_layers)
        .map(|l| format!("past_key_values.{l}.encoder.value"))
        .collect();
    let pres_dk_names: Vec<String> = (0..num_layers)
        .map(|l| format!("present.{l}.decoder.key"))
        .collect();
    let pres_dv_names: Vec<String> = (0..num_layers)
        .map(|l| format!("present.{l}.decoder.value"))
        .collect();
    let pres_ek_names: Vec<String> = (0..num_layers)
        .map(|l| format!("present.{l}.encoder.key"))
        .collect();
    let pres_ev_names: Vec<String> = (0..num_layers)
        .map(|l| format!("present.{l}.encoder.value"))
        .collect();

    dec_binding
        .bind_input("encoder_hidden_states", &enc_hidden)
        .map_err(|e| format!("Cohere decoder bind encoder_hidden_states error: {}", e))?;
    drop(enc_hidden);

    let empty_dec_k = make_empty_kv_dyn_value(kv_dtype, 1, dec_heads, head_dim)?;
    let empty_dec_v = make_empty_kv_dyn_value(kv_dtype, 1, dec_heads, head_dim)?;
    let empty_enc_k = make_empty_kv_dyn_value(kv_dtype, 1, enc_heads, head_dim)?;
    let empty_enc_v = make_empty_kv_dyn_value(kv_dtype, 1, enc_heads, head_dim)?;
    for l in 0..num_layers {
        dec_binding
            .bind_input(past_dk_names[l].as_str(), &empty_dec_k)
            .map_err(|e| format!("Cohere bind initial '{}' error: {}", past_dk_names[l], e))?;
        dec_binding
            .bind_input(past_dv_names[l].as_str(), &empty_dec_v)
            .map_err(|e| format!("Cohere bind initial '{}' error: {}", past_dv_names[l], e))?;
        dec_binding
            .bind_input(past_ek_names[l].as_str(), &empty_enc_k)
            .map_err(|e| format!("Cohere bind initial '{}' error: {}", past_ek_names[l], e))?;
        dec_binding
            .bind_input(past_ev_names[l].as_str(), &empty_enc_v)
            .map_err(|e| format!("Cohere bind initial '{}' error: {}", past_ev_names[l], e))?;
    }
    drop((empty_dec_k, empty_dec_v, empty_enc_k, empty_enc_v));

    bind_cohere_decoder_outputs(
        &mut dec_binding,
        cpu_mem,
        cuda_mem,
        &pres_dk_names,
        &pres_dv_names,
        Some(&pres_ek_names),
        Some(&pres_ev_names),
    )?;

    let mut cur_ids: Vec<i64> = prompt_ids.to_vec();
    let mut generated: Vec<usize> = Vec::new();
    let mut new_dec_k: Vec<DynValue> = Vec::with_capacity(num_layers);
    let mut new_dec_v: Vec<DynValue> = Vec::with_capacity(num_layers);
    let mut new_enc_k: Vec<DynValue> = Vec::with_capacity(num_layers);
    let mut new_enc_v: Vec<DynValue> = Vec::with_capacity(num_layers);

    for step in 0..max_tokens {
        let ids_arr = Array2::from_shape_vec((1, cur_ids.len()), cur_ids.clone())
            .map_err(|e| e.to_string())?;
        let ids_val = make_int_2d_dyn_value(decoder, "input_ids", &ids_arr)?;
        dec_binding
            .bind_input("input_ids", &ids_val)
            .map_err(|e| format!("Cohere bind input_ids error: {}", e))?;

        let mut outs = decoder
            .run_binding(&dec_binding)
            .map_err(|e| format!("Cohere decoder IoBinding error: {}", e))?;
        dec_binding
            .synchronize_outputs()
            .map_err(|e| format!("Cohere decoder sync error: {}", e))?;

        let logits_val = select_output(&outs, &["logits"], Some(0), "cohere.logits")?;
        let next_tok = argmax_last_row_logits(logits_val, "cohere.logits")?;

        if next_tok == eos_id {
            break;
        }
        generated.push(next_tok);
        cur_ids = vec![next_tok as i64];

        new_dec_k.clear();
        new_dec_v.clear();
        for l in 0..num_layers {
            let dk = outs
                .remove(pres_dk_names[l].as_str())
                .ok_or_else(|| format!("Missing '{}'", pres_dk_names[l]))?;
            let dv = outs
                .remove(pres_dv_names[l].as_str())
                .ok_or_else(|| format!("Missing '{}'", pres_dv_names[l]))?;
            new_dec_k.push(dk);
            new_dec_v.push(dv);
            if step == 0 {
                let ek = outs
                    .remove(pres_ek_names[l].as_str())
                    .ok_or_else(|| format!("Missing '{}'", pres_ek_names[l]))?;
                let ev = outs
                    .remove(pres_ev_names[l].as_str())
                    .ok_or_else(|| format!("Missing '{}'", pres_ev_names[l]))?;
                new_enc_k.push(ek);
                new_enc_v.push(ev);
            }
        }
        drop(outs);

        // Clearing outputs forces fresh BFCArena allocations on the next step so
        // `present.*` never aliases `past_key_values.*` held in `dec_binding`.
        dec_binding.clear_outputs();
        bind_cohere_decoder_outputs(
            &mut dec_binding,
            cpu_mem,
            cuda_mem,
            &pres_dk_names,
            &pres_dv_names,
            None,
            None,
        )?;
        for l in 0..num_layers {
            dec_binding
                .bind_input(past_dk_names[l].as_str(), &new_dec_k[l])
                .map_err(|e| format!("Cohere rebind '{}' error: {}", past_dk_names[l], e))?;
            dec_binding
                .bind_input(past_dv_names[l].as_str(), &new_dec_v[l])
                .map_err(|e| format!("Cohere rebind '{}' error: {}", past_dv_names[l], e))?;
            if step == 0 {
                dec_binding
                    .bind_input(past_ek_names[l].as_str(), &new_enc_k[l])
                    .map_err(|e| format!("Cohere rebind '{}' error: {}", past_ek_names[l], e))?;
                dec_binding
                    .bind_input(past_ev_names[l].as_str(), &new_enc_v[l])
                    .map_err(|e| format!("Cohere rebind '{}' error: {}", past_ev_names[l], e))?;
            }
        }
        new_dec_k.clear();
        new_dec_v.clear();
        if step == 0 {
            new_enc_k.clear();
            new_enc_v.clear();
        }
    }

    drop(dec_binding);

    let text = loaded
        .cohere_tokenizer
        .as_ref()
        .map(|t| t.decode_tokens(&generated))
        .unwrap_or_default();
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_decoder_done"),
            Some(serde_json::json!({
                "tokens": generated.len(),
                "chars": text.chars().count(),
                "iobinding": true,
            })),
        );
    }
    Ok(text)
}

fn decode_cohere_asr_v2(
    loaded: &mut LoadedModel,
    input_features: &Array3<f32>,
    language: &str,
    mut trace: Option<&mut crate::telemetry::StepTrace>,
    step_prefix: &str,
) -> Result<String, String> {
    let prompt_ids = build_cohere_prompt_ids(&loaded.token_to_id, language)?;
    if loaded.backend == ExecutionBackend::Cuda {
        let bindings = (|| -> ort::Result<_> {
            let cuda_mem = MemoryInfo::new(
                AllocationDevice::CUDA,
                0,
                AllocatorType::Device,
                MemoryType::Default,
            )?;
            let cpu_mem = MemoryInfo::new(
                AllocationDevice::CPU,
                0,
                AllocatorType::Device,
                MemoryType::CPUOutput,
            )?;
            let enc_binding = loaded.encoder.create_binding()?;
            let dec_binding = loaded
                .decoder
                .as_ref()
                .ok_or_else(|| ort::Error::new("Cohere decoder session missing"))?
                .create_binding()?;
            Ok((cuda_mem, cpu_mem, enc_binding, dec_binding))
        })();
        match bindings {
            Ok((cuda_mem, cpu_mem, enc_binding, dec_binding)) => {
                return decode_cohere_asr_v2_cuda_iobinding(
                    loaded,
                    input_features,
                    &prompt_ids,
                    &cuda_mem,
                    &cpu_mem,
                    enc_binding,
                    dec_binding,
                    trace,
                    step_prefix,
                );
            }
            Err(e) => {
                eprintln!(
                    "[Local STT] Cohere CUDA IoBinding unavailable ({}); falling back to standard run.",
                    e
                );
            }
        }
    }

    let enc_hidden = {
        let feat_val = make_float_input(&loaded.encoder, "input_features", input_features.view())?;
        let outs = loaded
            .encoder
            .run(ort::inputs!["input_features" => feat_val])
            .map_err(|e| format!("Cohere encoder error: {}", e))?;
        let hidden_val = select_output(&outs, &["last_hidden_state"], Some(0), "cohere.last_hidden_state")?;
        extract_float_array_3d(hidden_val, "cohere.last_hidden_state")?
    };
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_encoder_done"),
            Some(serde_json::json!({
                "encoder_frames": enc_hidden.shape().get(1).copied().unwrap_or(0),
                "iobinding": false,
            })),
        );
    }

    let eos_id = loaded.cohere_eos_id;
    let max_tokens = loaded.cohere_max_length.max(1);
    let decoder = loaded
        .decoder
        .as_mut()
        .ok_or_else(|| "Cohere decoder session missing".to_string())?;
    let (num_layers, dec_heads, enc_heads, head_dim, kv_dtype) =
        inspect_cohere_decoder_layout(decoder);

    let mut past_dec_k: Vec<KvTensor> = (0..num_layers)
        .map(|_| KvTensor::zeros(kv_dtype, 1, dec_heads, 0, head_dim))
        .collect();
    let mut past_dec_v: Vec<KvTensor> = (0..num_layers)
        .map(|_| KvTensor::zeros(kv_dtype, 1, dec_heads, 0, head_dim))
        .collect();
    let mut past_enc_k: Vec<KvTensor> = (0..num_layers)
        .map(|_| KvTensor::zeros(kv_dtype, 1, enc_heads, 0, head_dim))
        .collect();
    let mut past_enc_v: Vec<KvTensor> = (0..num_layers)
        .map(|_| KvTensor::zeros(kv_dtype, 1, enc_heads, 0, head_dim))
        .collect();

    let mut cur_ids = prompt_ids;
    let mut generated: Vec<usize> = Vec::new();

    for step in 0..max_tokens {
        let step_len = cur_ids.len();
        let ids_arr =
            Array2::from_shape_vec((1, step_len), cur_ids.clone()).map_err(|e| e.to_string())?;
        let mut inputs: Vec<(String, SessionInputValue<'static>)> =
            Vec::with_capacity(2 + num_layers * 4);
        inputs.push((
            "input_ids".to_string(),
            make_int_2d_input(decoder, "input_ids", &ids_arr)?,
        ));
        inputs.push((
            "encoder_hidden_states".to_string(),
            make_float_input(decoder, "encoder_hidden_states", enc_hidden.view())?,
        ));
        for layer in 0..num_layers {
            inputs.push((
                format!("past_key_values.{layer}.decoder.key"),
                past_dec_k[layer].to_input()?,
            ));
            inputs.push((
                format!("past_key_values.{layer}.decoder.value"),
                past_dec_v[layer].to_input()?,
            ));
            inputs.push((
                format!("past_key_values.{layer}.encoder.key"),
                past_enc_k[layer].to_input()?,
            ));
            inputs.push((
                format!("past_key_values.{layer}.encoder.value"),
                past_enc_v[layer].to_input()?,
            ));
        }

        let outs = decoder
            .run(SessionInputs::from(inputs))
            .map_err(|e| format!("Cohere decoder error: {}", e))?;
        let logits_val = select_output(&outs, &["logits"], Some(0), "cohere.logits")?;
        let next_tok = argmax_last_row_logits(logits_val, "cohere.logits")?;

        if next_tok == eos_id {
            break;
        }
        generated.push(next_tok);
        cur_ids = vec![next_tok as i64];

        for layer in 0..num_layers {
            let dk_name = format!("present.{layer}.decoder.key");
            let dv_name = format!("present.{layer}.decoder.value");
            let dk = select_output(&outs, &[dk_name.as_str()], None, &dk_name)?;
            let dv = select_output(&outs, &[dv_name.as_str()], None, &dv_name)?;
            past_dec_k[layer] = KvTensor::from_dyn(dk, &dk_name)?;
            past_dec_v[layer] = KvTensor::from_dyn(dv, &dv_name)?;
            if step == 0 {
                // Cross-attention encoder K/V is constant across all decoding steps.
                let ek_name = format!("present.{layer}.encoder.key");
                let ev_name = format!("present.{layer}.encoder.value");
                let ek = select_output(&outs, &[ek_name.as_str()], None, &ek_name)?;
                let ev = select_output(&outs, &[ev_name.as_str()], None, &ev_name)?;
                past_enc_k[layer] = KvTensor::from_dyn(ek, &ek_name)?;
                past_enc_v[layer] = KvTensor::from_dyn(ev, &ev_name)?;
            }
        }
    }

    let text = loaded
        .cohere_tokenizer
        .as_ref()
        .map(|t| t.decode_tokens(&generated))
        .unwrap_or_default();
    if let Some(ref mut tr) = trace {
        tr.mark(
            &format!("{step_prefix}_decoder_done"),
            Some(serde_json::json!({
                "tokens": generated.len(),
                "chars": text.chars().count(),
                "iobinding": false,
            })),
        );
    }
    Ok(text)
}

fn load_cohere_tokenizer(path: &Path) -> Result<CohereTokenizer, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed reading Cohere tokenizer {:?}: {}", path, e))?;
    let json: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid Cohere tokenizer JSON {:?}: {}", path, e))?;

    let mut entries: Vec<(usize, String, bool)> = Vec::new();
    let mut token_to_id = HashMap::new();

    if let Some(vocab_obj) = json
        .get("model")
        .and_then(|m| m.get("vocab"))
        .and_then(|v| v.as_object())
    {
        for (tok, id_val) in vocab_obj {
            if let Some(id) = id_val.as_u64() {
                let id_u = id as usize;
                token_to_id.insert(tok.clone(), id_u);
                entries.push((id_u, tok.clone(), false));
            }
        }
    }

    if let Some(added_arr) = json.get("added_tokens").and_then(|a| a.as_array()) {
        for item in added_arr {
            let Some(id) = item.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let Some(content) = item.get("content").and_then(|v| v.as_str()) else {
                continue;
            };
            let special = item
                .get("special")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let id_u = id as usize;
            token_to_id.insert(content.to_string(), id_u);
            entries.push((id_u, content.to_string(), special));
        }
    }

    if entries.is_empty() {
        return Err(format!("Cohere tokenizer {:?} has empty vocab", path));
    }
    let max_id = entries.iter().map(|(id, _, _)| *id).max().unwrap_or(0);
    if max_id > 1_000_000 {
        return Err(format!(
            "Cohere tokenizer {:?} has excessive token id {}",
            path, max_id
        ));
    }
    let mut id_to_token = vec![String::new(); max_id + 1];
    let mut is_special = vec![false; max_id + 1];
    for (id, tok, special) in entries {
        id_to_token[id] = tok;
        is_special[id] = special;
    }
    Ok(CohereTokenizer {
        id_to_token,
        is_special,
        token_to_id,
    })
}

fn hz_to_mel_slaney(freq: f64) -> f64 {
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = 15.0;
    let log_step = 27.0 / 6.4_f64.ln();
    if freq < MIN_LOG_HZ {
        3.0 * freq / 200.0
    } else {
        MIN_LOG_MEL + (freq / MIN_LOG_HZ).ln() * log_step
    }
}

fn mel_to_hz_slaney(mel: f64) -> f64 {
    const MIN_LOG_HZ: f64 = 1000.0;
    const MIN_LOG_MEL: f64 = 15.0;
    let log_step = 6.4_f64.ln() / 27.0;
    if mel < MIN_LOG_MEL {
        200.0 * mel / 3.0
    } else {
        MIN_LOG_HZ * ((mel - MIN_LOG_MEL) * log_step).exp()
    }
}

struct SparseMelBand {
    start_k: usize,
    weights: Vec<f32>,
}

/// Sparse 128-band Slaney-normalized Slaney-scale mel filterbank matching
/// `transformers.audio_utils.mel_filter_bank(257, 128, 0.0, 8000.0, 16000, norm="slaney", mel_scale="slaney")`.
/// Skipping zero weights eliminates ~95% of multiply-adds vs a dense 128x257 dot product.
fn cohere_slaney_mel_filters() -> &'static [SparseMelBand] {
    static FILTERS: OnceLock<Vec<SparseMelBand>> = OnceLock::new();
    FILTERS.get_or_init(|| {
        const N_MELS: usize = 128;
        const N_FREQS: usize = 257; // 512 / 2 + 1
        let mel_min = hz_to_mel_slaney(0.0);
        let mel_max = hz_to_mel_slaney(8000.0);
        let n_pts = N_MELS + 2;
        let filter_freqs: Vec<f64> = (0..n_pts)
            .map(|i| {
                let m = mel_min + (mel_max - mel_min) * (i as f64) / ((n_pts - 1) as f64);
                mel_to_hz_slaney(m)
            })
            .collect();
        let fft_freqs: Vec<f64> = (0..N_FREQS)
            .map(|k| 8000.0 * (k as f64) / ((N_FREQS - 1) as f64))
            .collect();

        let mut bands = Vec::with_capacity(N_MELS);
        for m in 0..N_MELS {
            let f_left = filter_freqs[m];
            let f_center = filter_freqs[m + 1];
            let f_right = filter_freqs[m + 2];
            let denom_left = (f_center - f_left).max(1e-12);
            let denom_right = (f_right - f_center).max(1e-12);
            let enorm = 2.0 / (f_right - f_left).max(1e-12);
            let mut first = None;
            let mut last = 0usize;
            let mut dense = [0.0_f32; N_FREQS];
            for k in 0..N_FREQS {
                let f = fft_freqs[k];
                let down = (f - f_left) / denom_left;
                let up = (f_right - f) / denom_right;
                let w = (down.min(up).max(0.0) * enorm) as f32;
                if w > 0.0 {
                    if first.is_none() {
                        first = Some(k);
                    }
                    last = k;
                    dense[k] = w;
                }
            }
            if let Some(start_k) = first {
                bands.push(SparseMelBand {
                    start_k,
                    weights: dense[start_k..=last].to_vec(),
                });
            } else {
                bands.push(SparseMelBand {
                    start_k: 0,
                    weights: Vec::new(),
                });
            }
        }
        bands
    })
}

fn cohere_hann_window() -> &'static [f32; 400] {
    static WINDOW: OnceLock<[f32; 400]> = OnceLock::new();
    WINDOW.get_or_init(|| {
        std::array::from_fn(|n| {
            0.5 - 0.5 * (2.0 * std::f32::consts::PI * (n as f32) / 399.0).cos()
        })
    })
}

struct Fft512Tables {
    bit_rev: [u16; 512],
    cos: [[f32; 256]; 9],
    sin: [[f32; 256]; 9],
}

fn fft_512_tables() -> &'static Fft512Tables {
    static TABLES: OnceLock<Fft512Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut bit_rev = [0u16; 512];
        let mut j = 0usize;
        for i in 1..512 {
            let mut bit = 256usize;
            while (j & bit) != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j ^= bit;
            bit_rev[i] = j as u16;
        }
        let mut cos = [[0.0_f32; 256]; 9];
        let mut sin = [[0.0_f32; 256]; 9];
        for stage in 0..9 {
            let half = 1usize << stage;
            let len = half << 1;
            for k in 0..half {
                let angle = -2.0 * std::f64::consts::PI * (k as f64) / (len as f64);
                cos[stage][k] = angle.cos() as f32;
                sin[stage][k] = angle.sin() as f32;
            }
        }
        Fft512Tables { bit_rev, cos, sin }
    })
}

fn fft_512_inplace(re: &mut [f32; 512], im: &mut [f32; 512]) {
    let tables = fft_512_tables();
    for i in 0..512 {
        let j = tables.bit_rev[i] as usize;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    for stage in 0..9 {
        let half = 1usize << stage;
        let len = half << 1;
        let cos_row = &tables.cos[stage];
        let sin_row = &tables.sin[stage];
        let mut start = 0usize;
        while start < 512 {
            for k in 0..half {
                let w_re = cos_row[k];
                let w_im = sin_row[k];
                let u_re = re[start + k];
                let u_im = im[start + k];
                let t_re = re[start + k + half];
                let t_im = im[start + k + half];
                let v_re = t_re * w_re - t_im * w_im;
                let v_im = t_re * w_im + t_im * w_re;
                re[start + k] = u_re + v_re;
                im[start + k] = u_im + v_im;
                re[start + k + half] = u_re - v_re;
                im[start + k + half] = u_im - v_im;
            }
            start += len;
        }
    }
}

/// Pure-Rust implementation of HuggingFace `CohereAsrFeatureExtractor` returning
/// `[1, frames, 128]` normalized log-mel features for 16 kHz mono waveforms.
pub(crate) fn extract_cohere_log_mel_features(samples: &[f32]) -> Array3<f32> {
    const N_FFT: usize = 512;
    const WIN_LEN: usize = 400;
    const HOP_LEN: usize = 160;
    const N_FREQS: usize = 257;
    const N_MELS: usize = 128;
    const PAD: usize = N_FFT / 2; // 256 (center=True, pad_mode="constant")
    const WIN_OFFSET: usize = (N_FFT - WIN_LEN) / 2; // 56
    const PREEMPH: f32 = 0.97;
    const DITHER: f32 = 1e-5;
    const LOG_GUARD: f32 = 1.0 / (16_777_216.0_f32); // 2^-24
    const NORM_EPS: f32 = 1e-5;

    if samples.is_empty() {
        return Array3::<f32>::zeros((1, 1, N_MELS));
    }

    // Deterministic trig-free Irwin-Hall (4-uniform) bell dither (zero mean, std = DITHER)
    // fused with preemphasis (0.97) directly into the zero-padded STFT buffer.
    let mut rng_state = (samples.len() as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ 0x517C_C1B7_2722_0A95;
    if rng_state == 0 {
        rng_state = 1;
    }
    let mut next_u01 = || -> f32 {
        rng_state ^= rng_state << 13;
        rng_state ^= rng_state >> 7;
        rng_state ^= rng_state << 17;
        ((rng_state >> 40) as f32 + 0.5) / ((1u64 << 24) as f32)
    };
    let dither_scale = DITHER * 3.0_f32.sqrt();
    let mut padded = vec![0.0_f32; samples.len() + PAD * 2];
    let mut prev = 0.0_f32;
    for (t, &s) in samples.iter().enumerate() {
        let bell = next_u01() + next_u01() + next_u01() + next_u01() - 2.0;
        let d = s + dither_scale * bell;
        padded[PAD + t] = if t == 0 { d } else { d - PREEMPH * prev };
        prev = d;
    }

    let window = cohere_hann_window();
    let valid_frames = (samples.len() / HOP_LEN).max(1);
    let filters = cohere_slaney_mel_filters();
    let mut mel_data = vec![0.0_f32; valid_frames * N_MELS];
    let mut re = [0.0_f32; N_FFT];
    let mut im = [0.0_f32; N_FFT];
    let mut power = [0.0_f32; N_FREQS];

    for (frame, row) in mel_data.chunks_exact_mut(N_MELS).enumerate() {
        re.fill(0.0);
        im.fill(0.0);
        let base = frame * HOP_LEN + WIN_OFFSET;
        let src = &padded[base..padded.len().min(base + WIN_LEN)];
        for (n, &s) in src.iter().enumerate() {
            re[WIN_OFFSET + n] = s * window[n];
        }
        fft_512_inplace(&mut re, &mut im);
        for k in 0..N_FREQS {
            power[k] = re[k] * re[k] + im[k] * im[k];
        }
        for (m, band) in filters.iter().enumerate() {
            let p_slice = &power[band.start_k..band.start_k + band.weights.len()];
            let mut sum = 0.0_f32;
            for (&w, &p) in band.weights.iter().zip(p_slice.iter()) {
                sum += w * p;
            }
            row[m] = (sum + LOG_GUARD).ln();
        }
    }

    // Cache-friendly sequential per-mel-bin unbiased mean/std normalization.
    let count_f = valid_frames as f32;
    let var_denom = valid_frames.saturating_sub(1).max(1) as f32;
    let mut means = [0.0_f32; N_MELS];
    for row in mel_data.chunks_exact(N_MELS) {
        for m in 0..N_MELS {
            means[m] += row[m];
        }
    }
    for m in 0..N_MELS {
        means[m] /= count_f;
    }

    let mut vars = [0.0_f32; N_MELS];
    for row in mel_data.chunks_exact(N_MELS) {
        for m in 0..N_MELS {
            let d = row[m] - means[m];
            vars[m] += d * d;
        }
    }
    let mut inv_stds = [0.0_f32; N_MELS];
    for m in 0..N_MELS {
        inv_stds[m] = 1.0 / ((vars[m] / var_denom).sqrt() + NORM_EPS);
    }

    for row in mel_data.chunks_exact_mut(N_MELS) {
        for m in 0..N_MELS {
            row[m] = (row[m] - means[m]) * inv_stds[m];
        }
    }

    Array3::from_shape_vec((1, valid_frames, N_MELS), mel_data)
        .expect("mel shape matches allocated buffer")
}

fn argmax_f32(slice: &[f32]) -> usize {
    argmax_f32_iter(slice.iter().copied())
}

fn argmax_f32_iter<I: Iterator<Item = f32>>(iter: I) -> usize {
    let mut best_idx = 0usize;
    let mut best_val = f32::NEG_INFINITY;
    for (idx, v) in iter.enumerate() {
        if v.is_finite() && v > best_val {
            best_val = v;
            best_idx = idx;
        }
    }
    best_idx
}

fn load_vocab_txt(path: &Path) -> Result<(Vec<String>, HashMap<String, usize>, usize), String> {
    let content =
        fs::read_to_string(path).map_err(|e| format!("Failed reading vocab {:?}: {}", path, e))?;
    let mut entries: Vec<(usize, String)> = Vec::new();
    let mut token_to_id = HashMap::new();
    let mut blank_id = None;

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((tok, idx_str)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(id) = idx_str.trim().parse::<usize>() else {
            continue;
        };
        if tok == "<blk>" {
            blank_id = Some(id);
        }
        token_to_id.insert(tok.to_string(), id);
        entries.push((id, tok.to_string()));
    }

    if entries.is_empty() {
        return Err(format!("Vocab file {:?} is empty or invalid", path));
    }

    let max_id = entries.iter().map(|(id, _)| *id).max().unwrap_or(0);
    if max_id > 1_000_000 {
        return Err(format!(
            "Vocab file {:?} has excessive token id {}",
            path, max_id
        ));
    }
    let mut vocab = vec![String::new(); max_id + 1];
    for (id, tok) in entries {
        vocab[id] = tok;
    }
    let resolved_blank = blank_id.unwrap_or_else(|| vocab.len().saturating_sub(1));
    Ok((vocab, token_to_id, resolved_blank))
}

pub fn detokenize_sentencepiece(token_ids: &[usize], vocab: &[String], blank_id: usize) -> String {
    let mut raw = String::new();
    for &id in token_ids {
        if id == blank_id {
            continue;
        }
        let Some(tok) = vocab.get(id) else {
            continue;
        };
        if tok.is_empty()
            || tok == "<unk>"
            || tok == "<blk>"
            || tok == "<pad>"
            || (tok.starts_with("<|") && tok.ends_with("|>"))
        {
            continue;
        }
        for ch in tok.chars() {
            if ch == '▁' {
                raw.push(' ');
            } else {
                raw.push(ch);
            }
        }
    }
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Decodes PCM16 mono/multi-channel WAV bytes cleanly into `[-1.0, 1.0]`
/// normalized 16 kHz mono f32 samples (auto-resampling if `sample_rate != 16000`).
pub fn decode_wav_to_f32_16k_mono(wav_bytes: &[u8]) -> Result<Vec<f32>, String> {
    if wav_bytes.len() < 44 || &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        return Err("Invalid WAV buffer passed to local STT engine".to_string());
    }

    let mut pos = 12usize;
    let mut channels = 1u16;
    let mut sample_rate = 16_000u32;
    let mut bits_per_sample = 16u16;

    while pos + 8 <= wav_bytes.len() {
        let chunk_id = &wav_bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes(
            wav_bytes[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| "Corrupt WAV chunk header".to_string())?,
        ) as usize;
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(chunk_len).min(wav_bytes.len());

        if chunk_id == b"fmt " && chunk_len >= 16 && data_end >= data_start + 16 {
            channels = u16::from_le_bytes([wav_bytes[data_start + 2], wav_bytes[data_start + 3]]);
            if channels == 0 {
                return Err("Invalid WAV channel count: 0".to_string());
            }
            sample_rate = u32::from_le_bytes([
                wav_bytes[data_start + 4],
                wav_bytes[data_start + 5],
                wav_bytes[data_start + 6],
                wav_bytes[data_start + 7],
            ]);
            bits_per_sample =
                u16::from_le_bytes([wav_bytes[data_start + 14], wav_bytes[data_start + 15]]);
        } else if chunk_id == b"data" {
            if channels == 0 {
                return Err("Invalid WAV channel count: 0".to_string());
            }
            if bits_per_sample != 16 {
                return Err(format!("Unsupported local STT WAV bit depth: {}", bits_per_sample));
            }
            let payload = &wav_bytes[data_start..data_end];
            let frame_bytes = (channels as usize) * 2;
            let num_frames = payload.len() / frame_bytes;
            let mut out = Vec::with_capacity(num_frames);
            for frame in payload.chunks_exact(frame_bytes) {
                if channels == 1 {
                    let s = i16::from_le_bytes([frame[0], frame[1]]);
                    out.push((s as f32) / 32768.0);
                } else {
                    let mut sum = 0.0_f32;
                    for ch in 0..channels as usize {
                        let off = ch * 2;
                        sum += i16::from_le_bytes([frame[off], frame[off + 1]]) as f32 / 32768.0;
                    }
                    out.push(sum / channels as f32);
                }
            }
            if sample_rate > 0 && sample_rate != 16_000 {
                return Ok(resample_sinc(&out, sample_rate, 16_000));
            }
            return Ok(out);
        }

        // RIFF chunks are padded to even byte offsets
        pos = data_start.saturating_add(chunk_len + (chunk_len % 2));
    }

    Err("WAV stream contains no 'data' chunk".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detokenize_sentencepiece_filters_special_tokens() {
        let vocab = vec![
            "<unk>".to_string(),
            "▁Hello".to_string(),
            "▁world,".to_string(),
            "<|endoftext|>".to_string(),
            "▁from".to_string(),
            "▁Sotto.".to_string(),
            "<blk>".to_string(),
        ];
        let text = detokenize_sentencepiece(&[6, 1, 2, 0, 3, 4, 5, 6], &vocab, 6);
        assert_eq!(text, "Hello world, from Sotto.");
    }

    #[test]
    fn test_decode_wav_roundtrip() {
        let wav = crate::audio::wav::encode_pcm16_to_wav(&[0_i16, 16384_i16, -32768_i16], 16_000);
        let samples = decode_wav_to_f32_16k_mono(&wav).unwrap();
        assert_eq!(samples.len(), 3);
        assert!((samples[0] - 0.0).abs() < 1e-6);
        assert!((samples[1] - 0.5).abs() < 1e-4);
        assert!((samples[2] - (-1.0)).abs() < 1e-6);
    }

    #[test]
    fn test_decode_wav_resamples_48k_to_16k() {
        let samples_48k = vec![0_i16; 4800]; // 100 ms @ 48 kHz
        let wav = crate::audio::wav::encode_pcm16_to_wav(&samples_48k, 48_000);
        let samples = decode_wav_to_f32_16k_mono(&wav).unwrap();
        assert_eq!(samples.len(), 1600);
    }

    #[test]
    fn test_local_engine_idle_unload_noop_when_empty() {
        let eng = LocalSttEngine::new();
        assert!(!eng.unload_if_idle(Duration::ZERO));
        assert!(!eng.compact_cpu_if_idle(Duration::ZERO));
        assert!(!eng.has_gpu_resident_model());
        assert!(!eng.is_loaded());
    }

    #[test]
    fn test_ep_ctx_cache_validation_requires_matching_meta_and_engine_file() {
        let tmp = std::env::temp_dir().join(format!("sotto_ep_ctx_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let src = tmp.join("encoder-model.fp16.onnx");
        fs::write(&src, b"dummy-onnx").unwrap();

        let ep_ctx_dir = tmp.join("ep_ctx");
        fs::create_dir_all(&ep_ctx_dir).unwrap();
        let ctx_onnx = ep_ctx_dir.join("encoder_ep_ctx.onnx");
        let meta_path = ep_ctx_dir.join("ep_ctx_meta.json");
        let engine_path = ep_ctx_dir.join("model.engine");

        let meta = expected_ep_ctx_meta(&src, "min", "opt", "max", 1024).unwrap();
        // Incomplete cache (missing files) -> false
        assert!(!is_valid_ep_ctx_cache(&ep_ctx_dir, &ctx_onnx, &meta_path, &meta));

        fs::write(&ctx_onnx, b"ctx").unwrap();
        fs::write(&meta_path, serde_json::to_string(&meta).unwrap()).unwrap();
        // Still missing .engine file -> false
        assert!(!is_valid_ep_ctx_cache(&ep_ctx_dir, &ctx_onnx, &meta_path, &meta));

        fs::write(&engine_path, b"engine-bytes").unwrap();
        assert!(is_valid_ep_ctx_cache(&ep_ctx_dir, &ctx_onnx, &meta_path, &meta));

        // Changing shape bounds invalidates cache
        let mismatched = expected_ep_ctx_meta(&src, "min2", "opt", "max", 1024).unwrap();
        assert!(!is_valid_ep_ctx_cache(&ep_ctx_dir, &ctx_onnx, &meta_path, &mismatched));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_env_supports_backend_compatibility() {
        assert!(env_supports_backend(ExecutionBackend::TensorRtRtx, ExecutionBackend::TensorRtRtx));
        assert!(env_supports_backend(ExecutionBackend::TensorRtRtx, ExecutionBackend::Cpu));
        assert!(env_supports_backend(ExecutionBackend::Cuda, ExecutionBackend::Cpu));
        assert!(env_supports_backend(ExecutionBackend::Cpu, ExecutionBackend::Cpu));
        assert!(!env_supports_backend(ExecutionBackend::Cpu, ExecutionBackend::TensorRtRtx));
        assert!(!env_supports_backend(ExecutionBackend::Cpu, ExecutionBackend::Cuda));
    }

    #[test]
    fn test_backend_fallback_candidates_order() {
        assert_eq!(
            backend_fallback_candidates(
                ExecutionBackend::TensorRtRtx,
                ExecutionBackend::TensorRtRtx,
                false
            ),
            vec![ExecutionBackend::TensorRtRtx, ExecutionBackend::Cpu]
        );
        assert_eq!(
            backend_fallback_candidates(
                ExecutionBackend::TensorRtRtx,
                ExecutionBackend::TensorRtRtx,
                true
            ),
            vec![ExecutionBackend::TensorRtRtx, ExecutionBackend::Cpu]
        );
        assert_eq!(
            backend_fallback_candidates(
                ExecutionBackend::Cuda,
                ExecutionBackend::Cuda,
                true
            ),
            vec![ExecutionBackend::Cuda, ExecutionBackend::Cpu]
        );
        assert_eq!(
            backend_fallback_candidates(
                ExecutionBackend::TensorRtRtx,
                ExecutionBackend::Cpu,
                false
            ),
            vec![ExecutionBackend::Cpu]
        );
    }

    #[test]
    fn test_trt_frame_bucket_selection_and_padding() {
        assert_eq!(select_trt_frame_bucket(1), 400);
        assert_eq!(select_trt_frame_bucket(151), 400);
        assert_eq!(select_trt_frame_bucket(400), 400);
        assert_eq!(select_trt_frame_bucket(401), 900);
        assert_eq!(select_trt_frame_bucket(900), 900);
        assert_eq!(select_trt_frame_bucket(1500), 1500);
        assert_eq!(select_trt_frame_bucket(2138), 2150);
        assert_eq!(select_trt_frame_bucket(2601), 2700);
        assert_eq!(select_trt_frame_bucket(2750), 2800);

        let arr = Array3::from_shape_fn((1, 4, 3), |(_, c, t)| (c * 10 + t + 1) as f32);
        let padded = pad_features_to_bucket(arr, 2, 6);
        assert_eq!(padded.shape(), &[1, 4, 6]);
        assert_eq!(padded[[0, 1, 0]], 11.0);
        assert_eq!(padded[[0, 1, 1]], 12.0);
        assert_eq!(padded[[0, 1, 2]], 0.0);
        assert_eq!(padded[[0, 1, 5]], 0.0);
    }

    #[test]
    #[ignore = "Loads live %APPDATA%\\Sotto ONNX/TensorRT model; run explicitly with -- --ignored"]
    fn test_live_installed_local_model_warmup_and_transcribe() {
        if std::env::var_os("SOTTO_SKIP_LOCAL_STT_SMOKE").is_some() {
            println!("[LIVE TEST] Skipped via SOTTO_SKIP_LOCAL_STT_SMOKE");
            return;
        }

        let (clip, samples_16k, is_eval) = crate::eval_fixtures::load_audio_clip_or_fallback(
            &["clip_03", "clip_01", "clip_08"],
            1500,
            8000,
            2.0,
            0.25,
        );
        if !is_eval && std::env::var_os("SOTTO_LIVE_TEST_WAV").is_none() {
            println!(
                "[LIVE TEST] Skipping live local STT smoke test (no desktop/evals WAV fixtures on disk)"
            );
            return;
        }

        let Some(model_spec) = crate::router::local_catalog::find_model("parakeet-tdt-0.6b-v2") else {
            println!("[LIVE TEST] Skipping: parakeet-tdt-0.6b-v2 catalog spec missing");
            return;
        };
        let hw = crate::router::hardware::detect_hardware_profile();
        let ready_precision = [PrecisionTier::Fp16, PrecisionTier::Int8, PrecisionTier::Fp32]
            .into_iter()
            .find(|&tier| {
                crate::router::local_downloader::is_model_and_runtime_ready(
                    model_spec,
                    tier,
                    hw.preferred_backend,
                )
            });
        let Some(precision) = ready_precision else {
            println!(
                "[LIVE TEST] Skipping local STT smoke test: model/runtime not installed in %APPDATA%\\Sotto"
            );
            return;
        };

        let eng = LocalSttEngine::new();
        let backend = eng
            .warmup_and_load("parakeet-tdt-0.6b-v2", precision, hw.preferred_backend, None)
            .expect("warmup_and_load must succeed cleanly on installed Parakeet v2");
        println!(
            "[LIVE TEST] Warmed up {:?} ({:?}) successfully",
            precision, backend
        );

        let wav = if let Ok(wav_path) = std::env::var("SOTTO_LIVE_TEST_WAV") {
            std::fs::read(&wav_path).expect("test wav readable")
        } else {
            let pcm16 = crate::audio::resample::float_to_pcm16(&samples_16k);
            crate::audio::wav::encode_pcm16_to_wav(&pcm16, 16_000)
        };

        let out = eng
            .transcribe_wav(&wav, "parakeet-tdt-0.6b-v2", precision, backend, "en")
            .expect("transcribe_wav must succeed");
        println!(
            "[LIVE TEST] Eval clip={} ({:?}, {}ms): {:?} | expected: {:?}",
            clip.id,
            out.backend,
            out.latency_ms,
            out.text,
            clip.best_clean_text()
        );
        assert!(
            !out.text.trim().is_empty(),
            "live speech WAV should produce non-empty transcript"
        );
        if clip.id == "clip_03" && std::env::var_os("SOTTO_LIVE_TEST_WAV").is_none() {
            let lower = out.text.to_ascii_lowercase();
            assert!(
                lower.contains("work"),
                "expected clip_03 transcript to recognize speech about working, got {:?}",
                out.text
            );
        }

        // Immediately release GPU VRAM and host arenas so concurrent desktop sessions stay unaffected.
        assert!(eng.unload_if_idle(Duration::ZERO));
    }

    #[test]
    fn test_should_reload_for_request_handles_backend_and_cooldown() {
        assert!(!should_reload_for_request(
            Some(("parakeet-tdt-0.6b-v2", PrecisionTier::Fp16, ExecutionBackend::TensorRtRtx)),
            "parakeet-tdt-0.6b-v2",
            PrecisionTier::Fp16,
            ExecutionBackend::TensorRtRtx,
            false,
        ));
        // Sticky CPU fallback recovery once cooldown expires: must reload onto GPU.
        assert!(should_reload_for_request(
            Some(("parakeet-tdt-0.6b-v2", PrecisionTier::Fp16, ExecutionBackend::Cpu)),
            "parakeet-tdt-0.6b-v2",
            PrecisionTier::Fp16,
            ExecutionBackend::TensorRtRtx,
            false,
        ));
        // Active GPU fallback cooldown avoids retry-looping a failing GPU until cooldown expires.
        assert!(!should_reload_for_request(
            Some(("parakeet-tdt-0.6b-v2", PrecisionTier::Fp16, ExecutionBackend::Cpu)),
            "parakeet-tdt-0.6b-v2",
            PrecisionTier::Fp16,
            ExecutionBackend::TensorRtRtx,
            true,
        ));
        assert!(should_reload_for_request(None, "parakeet-tdt-0.6b-v2", PrecisionTier::Fp16, ExecutionBackend::Cpu, false));
    }

    #[test]
    fn test_ep_ctx_meta_tracks_external_weights_files() {
        let dir = std::env::temp_dir().join(format!("sotto_epctx_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let enc = dir.join("encoder-model.onnx");
        let ext = dir.join("encoder-model.onnx.data");
        fs::write(&enc, b"onnx-header").unwrap();
        fs::write(&ext, b"weights-v1").unwrap();

        let meta1 = expected_ep_ctx_meta(&enc, "min", "opt", "max", 1024).unwrap();
        assert_eq!(meta1.external_data.map(|(sz, _)| sz), Some(10));

        fs::write(&ext, b"weights-v2-changed").unwrap();
        let meta2 = expected_ep_ctx_meta(&enc, "min", "opt", "max", 1024).unwrap();
        assert_ne!(meta1, meta2, "changing .onnx.data must invalidate EPContext meta");

        let _ = fs::remove_file(&ext);
        let ext_underscore = dir.join("encoder-model.onnx_data");
        fs::write(&ext_underscore, b"underscore-weights").unwrap();
        let meta3 = expected_ep_ctx_meta(&enc, "min", "opt", "max", 1024).unwrap();
        assert_eq!(meta3.external_data.map(|(sz, _)| sz), Some(18));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_canary_prompt_ids_rejects_unknown_language() {
        let mut vocab = HashMap::new();
        vocab.insert("<|startofcontext|>".to_string(), 1usize);
        vocab.insert("<|startoftranscript|>".to_string(), 2);
        vocab.insert("<|en|>".to_string(), 10);
        vocab.insert("<|fr|>".to_string(), 11);

        let en_ids = build_canary_prompt_ids(&vocab, "en").expect("en supported");
        assert!(en_ids.contains(&10));

        let err = build_canary_prompt_ids(&vocab, "hi").unwrap_err();
        assert!(err.contains("missing prompt token <|hi|>"));

        let auto_err = build_canary_prompt_ids(&vocab, "auto").unwrap_err();
        assert!(auto_err.contains("<|auto|>"));
    }

    #[test]
    fn test_cpu_requested_with_trt_loaded_stays_cpu() {
        assert_eq!(
            backend_fallback_candidates(ExecutionBackend::Cpu, ExecutionBackend::TensorRtRtx, true),
            vec![ExecutionBackend::Cpu]
        );
        assert_eq!(
            backend_fallback_candidates(ExecutionBackend::Cpu, ExecutionBackend::Cuda, true),
            vec![ExecutionBackend::Cpu]
        );
    }

    #[test]
    fn test_decode_wav_rejects_zero_channels() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&36u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&0u16.to_le_bytes()); // channels = 0
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&32000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&0u32.to_le_bytes());
        let err = decode_wav_to_f32_16k_mono(&wav).unwrap_err();
        assert!(err.contains("channel count: 0"));
    }

    #[test]
    fn test_idle_helpers_do_not_block_while_inner_locked() {
        let engine = LocalSttEngine::new();
        let _guard = engine.inner.lock().unwrap();
        assert!(!engine.compact_cpu_if_idle(Duration::ZERO));
        assert!(!engine.unload_if_idle(Duration::ZERO));
        assert!(!engine.pulse_gpu_clock_if_resident());
        assert!(!engine.is_loaded());
        assert!(!engine.has_gpu_resident_model());
    }

    #[test]
    fn test_cohere_feature_extractor_shape_and_norm() {
        let bands = cohere_slaney_mel_filters();
        assert_eq!(bands.len(), 128);
        assert!(bands.iter().all(|b| b.start_k + b.weights.len() <= 257));
        let total_nnz: usize = bands.iter().map(|b| b.weights.len()).sum();
        assert!(
            total_nnz < 128 * 32,
            "expected sparse mel filters, got {total_nnz} weights"
        );

        // 1.0s of 440 Hz tone @ 16 kHz -> 100 frames x 128 mels, zero-mean per bin
        let tone: Vec<f32> = (0..16_000)
            .map(|i| 0.25 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin())
            .collect();
        let feats = extract_cohere_log_mel_features(&tone);
        assert_eq!(feats.shape(), &[1, 100, 128]);
        assert!(feats.iter().all(|v| v.is_finite()));
        let bin_mean: f32 = (0..100).map(|t| feats[[0, t, 10]]).sum::<f32>() / 100.0;
        assert!(bin_mean.abs() < 1e-4, "expected ~0 mean per mel bin, got {bin_mean}");

        // Empty and very short clips stay finite and non-empty
        let empty = extract_cohere_log_mel_features(&[]);
        assert_eq!(empty.shape(), &[1, 1, 128]);
        let silence = extract_cohere_log_mel_features(&vec![0.0; 1_600]);
        assert_eq!(silence.shape(), &[1, 10, 128]);
        assert!(silence.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_cohere_tokenizer_byte_fallback_and_prompt() {
        let mut token_to_id = HashMap::new();
        for (tok, id) in [
            ("▁", 13764usize),
            ("<|startofcontext|>", 7),
            ("<|startoftranscript|>", 4),
            ("<|pnc|>", 5),
            ("<|clean|>", 222),
            ("<|en|>", 62),
            ("<|unklang|>", 21),
        ] {
            token_to_id.insert(tok.to_string(), id);
        }
        assert_eq!(
            build_cohere_prompt_ids(&token_to_id, "en").unwrap(),
            vec![13764, 7, 4, 5, 222, 62]
        );
        assert_eq!(
            build_cohere_prompt_ids(&token_to_id, "auto").unwrap(),
            vec![13764, 7, 4, 5, 222, 21]
        );
        assert!(build_cohere_prompt_ids(&token_to_id, "hi").is_err());

        let tok = CohereTokenizer {
            id_to_token: vec![
                "<|startoftranscript|>".into(),
                "▁Caf".into(),
                "<0xC3>".into(),
                "<0xA9>".into(),
                "▁Sotto.".into(),
                "<|endoftext|>".into(),
            ],
            is_special: vec![true, false, false, false, false, true],
            token_to_id,
        };
        assert_eq!(tok.decode_tokens(&[0, 1, 2, 3, 4, 5]), "Café Sotto.");
    }
}
