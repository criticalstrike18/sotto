// Copyright (c) 2026 Sotto
// Provider-aware transcription dispatcher. Owns one client per provider plus the
// active selection, so the Studio Providers tab can hot-swap keys / models /
// providers without restarting the engine.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::gemini::{GeminiClient, DEFAULT_GEMINI_MODEL};
use super::groq::{GroqClient, TranscriptionResult, DEFAULT_GROQ_MODEL};
use super::hardware::detect_hardware_profile;
use super::local_catalog::{
    find_model, find_precision, recommended_default_selection, resolve_precision_for_hardware,
    supports_language, ExecutionBackend, LocalCompany, PrecisionTier,
};
use super::local_downloader::is_model_and_runtime_ready;
use super::local_engine::LocalSttEngine;

pub const PROVIDER_GROQ: &str = "groq";
pub const PROVIDER_GEMINI: &str = "gemini";
pub const PROVIDER_LOCAL: &str = "local";

pub const FALLBACK_GROQ_MODELS: &[&str] = &["whisper-large-v3", "whisper-large-v3-turbo"];
pub const FALLBACK_GEMINI_MODELS: &[&str] = &[
    DEFAULT_GEMINI_MODEL,
    "gemini-3.5-transcribe",
    "gemini-helium",
    "gemini-3.8-flash",
    "gemini-3.5-flash-lite",
];

/// Local inference runs cleanly on <= 20s-26s pause-split WAV segments (~640-832 KB PCM16).
/// Tighter chunks cap Conformer attention tensors (`O(T^2)`) & audio RAM far lower without hurting quality.
pub const LOCAL_CHUNK_SOFT_BYTES: usize = 16_000 * 2 * 20;
pub const LOCAL_CHUNK_HARD_BYTES: usize = 16_000 * 2 * 26;

/// Gemini's `generateContent` inlineData request body is limited to ~20 MB and
/// base64 expands audio by 4/3, so a 14 MB WAV stays safely below the cap.
pub const GEMINI_INLINE_SOFT_BYTES: usize = 12_000_000;
pub const GEMINI_INLINE_HARD_BYTES: usize = 14_000_000;

/// Thread-safe shared handle passed through the dictation pipeline.
pub type SharedTranscriber = Arc<Mutex<Transcriber>>;

#[derive(Clone)]
pub struct Transcriber {
    active_provider: String,
    groq: Option<GroqClient>,
    gemini: Option<GeminiClient>,
    local_engine: LocalSttEngine,
    local_model_id: String,
    local_precision: PrecisionTier,
    local_backend: ExecutionBackend,
    language: String,
}

impl Transcriber {
    pub fn new(
        active: &str,
        groq_key: Option<String>,
        groq_model: Option<String>,
        gemini_key: Option<String>,
        gemini_model: Option<String>,
    ) -> Self {
        Self::with_language(active, groq_key, groq_model, gemini_key, gemini_model, "en")
    }

    pub fn with_key_pools(
        active: &str,
        groq_keys: Vec<String>,
        groq_model: Option<String>,
        gemini_keys: Vec<String>,
        gemini_model: Option<String>,
        language: &str,
    ) -> Self {
        let mut groq = GroqClient::with_keys(groq_keys).expect("GroqClient builds with keys");
        if let Some(m) = groq_model.filter(|m| !m.trim().is_empty()) {
            groq.set_model(m);
        }
        groq.set_language(language.to_string());

        let mut gemini = GeminiClient::with_keys(gemini_keys).expect("GeminiClient builds with keys");
        if let Some(m) = gemini_model.filter(|m| !m.trim().is_empty()) {
            gemini.set_model(m);
        }
        gemini.set_language(language.to_string());

        let hw = detect_hardware_profile();
        let (default_local_model, default_local_prec) =
            recommended_default_selection(LocalCompany::Nvidia, language, hw)
                .unwrap_or(("parakeet-tdt-0.6b-v2", PrecisionTier::Int8));
        let default_local_backend = find_model(default_local_model)
            .and_then(|m| find_precision(m, default_local_prec))
            .and_then(|p| resolve_precision_for_hardware(p, hw))
            .map(|r| r.backend)
            .unwrap_or(hw.preferred_backend);

        Self {
            active_provider: normalize_provider(active).to_string(),
            groq: Some(groq),
            gemini: Some(gemini),
            local_engine: LocalSttEngine::new(),
            local_model_id: default_local_model.to_string(),
            local_precision: default_local_prec,
            local_backend: default_local_backend,
            language: language.to_string(),
        }
    }

    pub fn add_provider_key(&mut self, provider: &str, key: &str) {
        match normalize_provider(provider) {
            PROVIDER_GEMINI => {
                if let Some(g) = self.gemini.as_mut() {
                    g.add_key(key);
                }
            }
            _ => {
                if let Some(g) = self.groq.as_mut() {
                    g.add_key(key);
                }
            }
        }
    }

    pub fn remove_provider_key(&mut self, provider: &str, key: &str) {
        match normalize_provider(provider) {
            PROVIDER_GEMINI => {
                if let Some(g) = self.gemini.as_mut() {
                    g.remove_key(key);
                }
            }
            _ => {
                if let Some(g) = self.groq.as_mut() {
                    g.remove_key(key);
                }
            }
        }
    }

    pub fn get_key_statuses(&self, provider: &str) -> Vec<super::key_pool::KeyStatus> {
        match normalize_provider(provider) {
            PROVIDER_GEMINI => self.gemini.as_ref().map(|g| g.key_pool().get_statuses()).unwrap_or_default(),
            _ => self.groq.as_ref().map(|g| g.key_pool().get_statuses()).unwrap_or_default(),
        }
    }

    pub fn with_language(
        active: &str,
        groq_key: Option<String>,
        groq_model: Option<String>,
        gemini_key: Option<String>,
        gemini_model: Option<String>,
        language: &str,
    ) -> Self {
        let mut groq = GroqClient::new(None).expect("GroqClient builds without key");
        if let Some(k) = groq_key.filter(|k| !k.trim().is_empty()) {
            groq.set_api_key(k);
        }
        if let Some(m) = groq_model.filter(|m| !m.trim().is_empty()) {
            groq.set_model(m);
        }
        groq.set_language(language.to_string());

        let mut gemini = GeminiClient::new(None).expect("GeminiClient builds without key");
        if let Some(k) = gemini_key.filter(|k| !k.trim().is_empty()) {
            gemini.set_api_key(k);
        }
        if let Some(m) = gemini_model.filter(|m| !m.trim().is_empty()) {
            gemini.set_model(m);
        }
        gemini.set_language(language.to_string());

        let hw = detect_hardware_profile();
        let (default_local_model, default_local_prec) =
            recommended_default_selection(LocalCompany::Nvidia, language, hw)
                .unwrap_or(("parakeet-tdt-0.6b-v2", PrecisionTier::Int8));
        let default_local_backend = find_model(default_local_model)
            .and_then(|m| find_precision(m, default_local_prec))
            .and_then(|p| resolve_precision_for_hardware(p, hw))
            .map(|r| r.backend)
            .unwrap_or(hw.preferred_backend);

        Self {
            active_provider: normalize_provider(active).to_string(),
            groq: Some(groq),
            gemini: Some(gemini),
            local_engine: LocalSttEngine::new(),
            local_model_id: default_local_model.to_string(),
            local_precision: default_local_prec,
            local_backend: default_local_backend,
            language: language.to_string(),
        }
    }

    pub fn active_provider(&self) -> &str {
        &self.active_provider
    }

    pub fn set_active_provider(&mut self, provider: &str) {
        self.active_provider = normalize_provider(provider).to_string();
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    pub fn set_language(&mut self, language: &str) {
        let lang = language.trim();
        self.language = lang.to_string();
        if let Some(g) = self.groq.as_mut() {
            g.set_language(lang.to_string());
        }
        if let Some(g) = self.gemini.as_mut() {
            g.set_language(lang.to_string());
        }
    }

    pub fn set_vocabulary_terms(&mut self, terms: Vec<String>) {
        if let Some(g) = self.groq.as_mut() {
            g.set_vocabulary_terms(terms.clone());
        }
        if let Some(g) = self.gemini.as_mut() {
            g.set_vocabulary_terms(terms);
        }
    }

    /// Attaches transient per-dictation window context (session vocabulary & sanitized window label)
    /// to a cloned per-take `Transcriber` snapshot without mutating shared preferences.
    pub fn with_window_context(mut self, ctx: Option<&crate::cleaner::AppWindowContext>) -> Self {
        if let Some(g) = self.groq.as_mut() {
            g.set_session_context(ctx);
        }
        if let Some(g) = self.gemini.as_mut() {
            g.set_session_context(ctx);
        }
        self
    }

    pub fn set_provider_model(&mut self, provider: &str, model: String) {
        match normalize_provider(provider) {
            PROVIDER_GEMINI => {
                if let Some(g) = self.gemini.as_mut() {
                    g.set_model(model);
                }
            }
            PROVIDER_LOCAL => {
                self.local_model_id = model;
            }
            _ => {
                if let Some(g) = self.groq.as_mut() {
                    g.set_model(model);
                }
            }
        }
    }

    pub fn set_local_selection(
        &mut self,
        model_id: String,
        precision: PrecisionTier,
        backend: ExecutionBackend,
    ) {
        self.local_model_id = model_id;
        self.local_precision = precision;
        self.local_backend = backend;
    }

    pub fn with_local_engine(mut self, engine: LocalSttEngine) -> Self {
        self.local_engine = engine;
        self
    }

    pub fn local_selection(&self) -> (&str, PrecisionTier, ExecutionBackend) {
        (&self.local_model_id, self.local_precision, self.local_backend)
    }

    pub fn local_engine(&self) -> &LocalSttEngine {
        &self.local_engine
    }

    pub fn is_local(&self) -> bool {
        self.active_provider == PROVIDER_LOCAL
    }

    /// Returns `(custom_vocab_terms_count, session_terms_count)` used for cloud ASR prompting,
    /// or `(0, 0)` when the local engine is active.
    pub fn prompt_biasing_counts(&self) -> (usize, usize) {
        match self.active_provider.as_str() {
            PROVIDER_GEMINI => self
                .gemini
                .as_ref()
                .map(|g| g.prompt_biasing_counts())
                .unwrap_or((0, 0)),
            PROVIDER_LOCAL => (0, 0),
            _ => self
                .groq
                .as_ref()
                .map(|g| g.prompt_biasing_counts())
                .unwrap_or((0, 0)),
        }
    }

    pub fn take_local_run_steps(&self) -> Vec<crate::telemetry::TelemetryStepRecord> {
        self.local_engine.take_last_inference_steps()
    }

    pub fn unload_local_if_idle(&self, idle_timeout: Duration) -> bool {
        self.local_engine.unload_if_idle(idle_timeout)
    }

    pub fn unload_local_now(&self) -> bool {
        self.local_engine.unload_now()
    }

    pub fn compact_local_cpu_if_idle(&self, idle_timeout: Duration) -> bool {
        self.local_engine.compact_cpu_if_idle(idle_timeout)
    }

    pub fn has_gpu_resident_local_model(&self) -> bool {
        self.local_engine.has_gpu_resident_model()
    }

    pub fn is_local_ready_and_unloaded(&self) -> bool {
        self.active_provider == PROVIDER_LOCAL
            && !self.local_engine.is_loaded()
            && self.has_usable_key()
    }

    /// Cloned Groq client for the Smart-LLM post-processing path (None if absent).
    pub fn groq_client(&self) -> Option<GroqClient> {
        self.groq.clone().filter(|c| c.has_api_key())
    }

    /// Cloned Gemini client for the Smart-LLM post-processing path (None if absent).
    pub fn gemini_client(&self) -> Option<GeminiClient> {
        self.gemini.clone().filter(|c| c.has_api_key())
    }

    /// Speculatively warms the active cloud STT endpoint (and Smart-LLM endpoint
    /// if enabled) when starting dictation after >= `min_interval` idle, so TLS
    /// and HTTP/2 setup overlaps with user speech. No-op in offline Local mode
    /// unless Smart-LLM post-processing is explicitly enabled.
    pub fn prewarm_cloud_if_stale(&self, llm_provider: Option<&str>, min_interval: Duration) {
        match self.active_provider.as_str() {
            PROVIDER_GEMINI => {
                if let Some(g) = self.gemini.as_ref() {
                    g.prewarm_if_stale(min_interval);
                }
            }
            PROVIDER_LOCAL => {}
            _ => {
                if let Some(g) = self.groq.as_ref() {
                    g.prewarm_if_stale(min_interval);
                }
            }
        }

        if let Some(llm_prov) = llm_provider {
            match normalize_provider(llm_prov) {
                PROVIDER_GEMINI => {
                    if let Some(g) = self.gemini.as_ref() {
                        g.prewarm_if_stale(min_interval);
                    }
                }
                PROVIDER_GROQ => {
                    if let Some(g) = self.groq.as_ref() {
                        g.prewarm_if_stale(min_interval);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn active_model(&self) -> &str {
        self.provider_model(&self.active_provider.clone())
    }

    pub fn provider_model(&self, provider: &str) -> &str {
        match normalize_provider(provider) {
            PROVIDER_GEMINI => self.gemini.as_ref().map(|g| g.model()).unwrap_or(DEFAULT_GEMINI_MODEL),
            PROVIDER_LOCAL => &self.local_model_id,
            _ => self.groq.as_ref().map(|g| g.model()).unwrap_or(DEFAULT_GROQ_MODEL),
        }
    }

    /// Returns a human-readable reason why local transcription cannot start right now,
    /// or `None` when the selected local model, weights, runtime, and language are ready.
    pub fn local_preflight_error(&self) -> Option<String> {
        if self.active_provider != PROVIDER_LOCAL {
            return None;
        }
        let model_id = self.local_model_id.trim();
        if model_id.is_empty() {
            return Some(format!(
                "No local model supports language '{}'. Open Studio to switch language or provider.",
                self.language
            ));
        }
        let Some(model) = find_model(model_id) else {
            return Some(format!("Selected local model '{}' was not found.", model_id));
        };
        if !supports_language(model, &self.language) {
            return Some(format!(
                "{} does not support language '{}'. Switch language or pick a compatible model in Studio.",
                model.display_name, self.language
            ));
        }
        if !is_model_and_runtime_ready(model, self.local_precision, self.local_backend) {
            return Some(format!(
                "{} ({}) is not downloaded yet. Open Studio to download & warm up.",
                model.display_name,
                self.local_precision.label()
            ));
        }
        None
    }

    pub fn has_usable_key(&self) -> bool {
        match self.active_provider.as_str() {
            PROVIDER_GEMINI => self.gemini.as_ref().map(|g| g.has_api_key()).unwrap_or(false),
            PROVIDER_LOCAL => self.local_preflight_error().is_none(),
            _ => self.groq.as_ref().map(|g| g.has_api_key()).unwrap_or(false),
        }
    }

    /// Safe per-chunk WAV budgets for the active provider's request encoding.
    /// Groq uses multipart (raw WAV), Gemini inlines base64 JSON, and Local keeps
    /// segments bounded to <= 45s for fast TensorRT-RTX / CUDA / CPU decoding.
    ///
    /// When Groq is active and Gemini has a key, Gemini can receive a failed Groq
    /// chunk so the smaller Gemini budget applies. Local mode NEVER fails over to cloud.
    pub fn chunk_limits(&self) -> (usize, usize) {
        if self.active_provider == PROVIDER_LOCAL {
            return (LOCAL_CHUNK_SOFT_BYTES, LOCAL_CHUNK_HARD_BYTES);
        }
        let gemini_reachable = self
            .gemini
            .as_ref()
            .map(|g| g.has_api_key())
            .unwrap_or(false);
        if self.active_provider == PROVIDER_GEMINI || gemini_reachable {
            (GEMINI_INLINE_SOFT_BYTES, GEMINI_INLINE_HARD_BYTES)
        } else {
            (
                crate::audio::chunker::SOFT_REQUEST_BYTES,
                crate::audio::chunker::HARD_REQUEST_BYTES,
            )
        }
    }

    /// Short label for the Studio stats chip, e.g. "Groq whisper-large-v3-turbo".
    /// (The ⚡/✦ icon is rendered from provider-id on the UI side so the label
    /// text shares identical font metrics with the neighbouring chips.)
    pub fn chip_text(&self) -> String {
        match self.active_provider.as_str() {
            PROVIDER_GEMINI => format!("Gemini {}", self.active_model()),
            PROVIDER_LOCAL => format!(
                "Local {} ({})",
                self.local_model_id,
                self.local_precision.label()
            ),
            _ => format!("Groq {}", self.active_model()),
        }
    }

    /// Runs transcription through the active provider's client.
    /// If all keys of a cloud provider fail or exhaust, seamlessly falls back to the other cloud provider.
    /// Local mode guarantees strict offline privacy with zero cloud failover.
    pub async fn transcribe(&self, wav_bytes: Vec<u8>) -> Result<TranscriptionResult, String> {
        self.transcribe_with_prompt(wav_bytes, None).await
    }

    /// Transcribes pre-filtered 16 kHz mono `f32` samples directly when Local mode
    /// is active (avoiding WAV encode/decode roundtrips), or falls back to `wav_bytes`.
    pub async fn transcribe_samples_or_wav(
        &self,
        wav_bytes: Vec<u8>,
        samples_f32: Option<Vec<f32>>,
        prompt: Option<&str>,
    ) -> Result<TranscriptionResult, String> {
        if self.active_provider == PROVIDER_LOCAL {
            if let Some(err) = self.local_preflight_error() {
                return Err(err);
            }
            let wav_len = wav_bytes.len();
            let engine = self.local_engine.clone();
            let model_id = self.local_model_id.clone();
            let precision = self.local_precision;
            let backend = self.local_backend;
            let language = self.language.clone();

            let out = tokio::task::spawn_blocking(move || match samples_f32 {
                Some(samples) => {
                    engine.transcribe_samples(&samples, &model_id, precision, backend, &language)
                }
                None => engine.transcribe_wav(&wav_bytes, &model_id, precision, backend, &language),
            })
            .await
            .map_err(|e| format!("Local inference worker failed: {}", e))??;

            return Ok(TranscriptionResult {
                text: out.text,
                latency_ms: out.latency_ms as u128,
                wav_bytes_len: wav_len,
                model: format!(
                    "{} ({} / {})",
                    self.local_model_id,
                    self.local_precision.label(),
                    out.backend.short_label()
                ),
            });
        }

        if self.active_provider == PROVIDER_GEMINI {
            let primary_err = match self.gemini.as_ref().filter(|g| g.has_api_key()) {
                Some(gemini) => match gemini.transcribe_with_prompt(wav_bytes.clone(), prompt).await {
                    Ok(res) => return Ok(res),
                    Err(e) => e,
                },
                None => "No Gemini API keys configured.".to_string(),
            };

            // Cross-provider automated failover to Groq
            if let Some(groq) = self.groq.as_ref().filter(|g| g.has_api_key()) {
                eprintln!(
                    "[Router Failover] Gemini failed ({}); auto-switching to Groq...",
                    primary_err
                );
                return groq.transcribe_with_prompt(wav_bytes, prompt).await;
            }

            Err(primary_err)
        } else {
            let primary_err = match self.groq.as_ref().filter(|g| g.has_api_key()) {
                Some(groq) => match groq.transcribe_with_prompt(wav_bytes.clone(), prompt).await {
                    Ok(res) => return Ok(res),
                    Err(e) => e,
                },
                None => "No Groq API keys configured.".to_string(),
            };

            // Cross-provider automated failover to Gemini
            if let Some(gemini) = self.gemini.as_ref().filter(|g| g.has_api_key()) {
                eprintln!(
                    "[Router Failover] Groq failed ({}); auto-switching to Gemini...",
                    primary_err
                );
                return gemini.transcribe_with_prompt(wav_bytes, prompt).await;
            }

            Err(primary_err)
        }
    }

    /// Blocking counterpart to [`transcribe_samples_or_wav`].
    pub fn transcribe_blocking_samples_or_wav(
        &self,
        wav_bytes: Vec<u8>,
        samples_f32: Option<Vec<f32>>,
        prompt: Option<&str>,
    ) -> Result<TranscriptionResult, String> {
        super::shared_runtime()?.block_on(self.transcribe_samples_or_wav(wav_bytes, samples_f32, prompt))
    }

    /// Prompt-aware variant used by long-recording chunk stitching. The prompt
    /// is normally the tail of the previous chunk's transcript, so the provider
    /// keeps spelling, casing, and punctuation continuous across the split.
    pub async fn transcribe_with_prompt(
        &self,
        wav_bytes: Vec<u8>,
        prompt: Option<&str>,
    ) -> Result<TranscriptionResult, String> {
        self.transcribe_samples_or_wav(wav_bytes, None, prompt).await
    }

    /// Synchronous convenience wrapper for non-async calling threads.
    pub fn transcribe_blocking(&self, wav_bytes: Vec<u8>) -> Result<TranscriptionResult, String> {
        self.transcribe_blocking_with_prompt(wav_bytes, None)
    }

    /// Blocking prompt-aware variant. Uses the same cross-provider failover as
    /// the async path, reusing one persistent multi-threaded Tokio runtime so
    /// HTTP/2 TLS connections stay warm across takes and sealed chunks.
    pub fn transcribe_blocking_with_prompt(
        &self,
        wav_bytes: Vec<u8>,
        prompt: Option<&str>,
    ) -> Result<TranscriptionResult, String> {
        super::shared_runtime()?.block_on(self.transcribe_with_prompt(wav_bytes, prompt))
    }
}

pub fn normalize_provider(p: &str) -> &str {
    let lower = p.trim().to_lowercase();
    if lower == PROVIDER_GEMINI {
        PROVIDER_GEMINI
    } else if lower == PROVIDER_LOCAL {
        PROVIDER_LOCAL
    } else {
        PROVIDER_GROQ
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    #[test]
    fn chunk_limits_shrink_when_gemini_can_take_groq_failover() {
        let groq_only = Transcriber::new(
            PROVIDER_GROQ,
            key("groq-key"),
            None,
            None,
            None,
        );
        assert_eq!(
            groq_only.chunk_limits(),
            (
                crate::audio::chunker::SOFT_REQUEST_BYTES,
                crate::audio::chunker::HARD_REQUEST_BYTES,
            )
        );

        let groq_with_gemini_fallback = Transcriber::new(
            PROVIDER_GROQ,
            key("groq-key"),
            None,
            key("gemini-key"),
            None,
        );
        assert_eq!(
            groq_with_gemini_fallback.chunk_limits(),
            (GEMINI_INLINE_SOFT_BYTES, GEMINI_INLINE_HARD_BYTES)
        );

        let gemini_only = Transcriber::new(
            PROVIDER_GEMINI,
            None,
            None,
            key("gemini-key"),
            None,
        );
        assert_eq!(
            gemini_only.chunk_limits(),
            (GEMINI_INLINE_SOFT_BYTES, GEMINI_INLINE_HARD_BYTES)
        );
    }

    #[test]
    fn local_provider_uses_local_chunk_limits_and_no_cloud_failover() {
        let mut local = Transcriber::new(
            PROVIDER_LOCAL,
            key("groq-key"),
            None,
            key("gemini-key"),
            None,
        );
        assert_eq!(local.active_provider(), PROVIDER_LOCAL);
        assert_eq!(
            local.chunk_limits(),
            (LOCAL_CHUNK_SOFT_BYTES, LOCAL_CHUNK_HARD_BYTES),
            "Local provider must keep small 20s-26s chunks even when cloud keys exist"
        );
        local.set_local_selection(
            "parakeet-tdt-0.6b-v2".to_string(),
            PrecisionTier::Int8,
            ExecutionBackend::Cpu,
        );
        assert!(local.chip_text().starts_with("Local parakeet-tdt-0.6b-v2"));
        assert!(!local.unload_local_if_idle(Duration::ZERO));
    }

    #[test]
    fn local_unsupported_language_and_empty_model_block_preflight() {
        let mut local = Transcriber::with_language(
            PROVIDER_LOCAL,
            None,
            None,
            None,
            None,
            "hi",
        );
        local.set_local_selection(
            "parakeet-tdt-0.6b-v2".to_string(),
            PrecisionTier::Int8,
            ExecutionBackend::Cpu,
        );
        assert!(!local.has_usable_key());
        let err = local.local_preflight_error().expect("hi must fail local preflight");
        assert!(err.contains("does not support language 'hi'"));

        local.set_local_selection(String::new(), PrecisionTier::Int8, ExecutionBackend::Cpu);
        let empty_err = local.local_preflight_error().expect("empty model id must fail preflight");
        assert!(empty_err.contains("No local model supports"));

        let rt = crate::router::shared_runtime().unwrap();
        let res = rt.block_on(local.transcribe_samples_or_wav(vec![0u8; 64], Some(vec![0.0; 1600]), None));
        assert!(res.is_err());
    }

    #[test]
    fn with_window_context_isolates_snapshots_from_shared_base() {
        let base = Transcriber::new(
            PROVIDER_GROQ,
            key("groq-key"),
            None,
            key("gemini-key"),
            None,
        );
        let ctx = crate::cleaner::AppWindowContext::new(
            "Code.exe",
            Some("filter.rs - whiper-mobile - Visual Studio Code"),
        );
        let snapshot = base.clone().with_window_context(Some(&ctx));

        let (base_terms, base_label) = base.groq_client().unwrap().debug_session_context();
        assert!(base_terms.is_empty());
        assert!(base_label.is_none());

        let (snap_terms, snap_label) = snapshot.groq_client().unwrap().debug_session_context();
        assert!(snap_terms.iter().any(|t| t == "filter.rs"));
        assert!(snap_label.as_deref().unwrap_or("").contains("Code.exe"));

        let (gem_terms, gem_label) = snapshot.gemini_client().unwrap().debug_session_context();
        assert!(gem_terms.iter().any(|t| t == "whiper-mobile"));
        assert!(gem_label.as_deref().unwrap_or("").contains("filter.rs"));
    }
}
