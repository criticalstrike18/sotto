// Copyright (c) 2026 Sotto
// Post-Processing Layer: Modular Execution Pipeline

use super::context::AppWindowContext;
use super::dictionary::{DictionaryEngine, DictionaryEntry, DictionaryMatchStats};
use super::formatter::{NumberAndSymbolFormatter, UnitFormatStats, VenueCategory, VenueFormatter};
use super::output_guard::guard_llm_output;
use super::sanitizer::{is_hallucination, is_rate_hallucination, SottoSanitizer};
use crate::router::gemini::GeminiClient;
use crate::router::groq::GroqClient;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Post-processing execution mode
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum PostProcessMode {
    /// Zero-latency sub-microsecond local pipeline (fast-path Cow, stutters, dictionary, venue rules)
    #[default]
    LocalFast,
    /// Smart formatting via pre-warmed Groq/Gemini LLM completion with graceful instant fallback
    SmartLLM,
}

fn default_llm_provider() -> String {
    "groq".to_string()
}

fn default_llm_model() -> String {
    "openai/gpt-oss-120b".to_string()
}

/// Options configuring the Post-Processing Pipeline
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PostProcessOptions {
    pub mode: PostProcessMode,
    pub custom_dictionary: Vec<DictionaryEntry>,
    pub venue_formatting_enabled: bool,
    pub number_symbol_normalization: bool,
    #[serde(default)]
    pub llm_enabled: bool,
    #[serde(default = "default_llm_provider")]
    pub llm_provider: String,
    #[serde(default = "default_llm_model")]
    pub llm_model: String,
    #[serde(default)]
    pub llm_style: i32,
}

impl Default for PostProcessOptions {
    fn default() -> Self {
        Self {
            mode: PostProcessMode::LocalFast,
            custom_dictionary: Vec::new(),
            venue_formatting_enabled: true,
            number_symbol_normalization: true,
            llm_enabled: false,
            llm_provider: default_llm_provider(),
            llm_model: default_llm_model(),
            llm_style: 0,
        }
    }
}

/// Compact telemetry report capturing context classification, unit normalization,
/// dictionary/phonetic matches, and LLM guard outcomes for a single pipeline run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PostProcessReport {
    pub context_sub_venue: String,
    pub context_has_title: bool,
    pub context_memory_compute: bool,
    pub context_audio_dsp: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_session_terms: Vec<String>,
    pub venue_applied: String,
    pub units_normalized: usize,
    pub storage_typos_repaired: usize,
    pub custom_rules_matched: usize,
    pub builtin_dict_matched: usize,
    pub phonetic_saved_matched: usize,
    pub phonetic_session_matched: usize,
    pub audio_dsp_disambiguated: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_terms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_guard_reason: Option<String>,
}

/// Central Post-Processing Engine coordinating sanitization, dictionary, formatting, and LLM smart modes.
pub struct PostProcessor {
    options: RwLock<PostProcessOptions>,
    dictionary: Arc<DictionaryEngine>,
}

impl Default for PostProcessor {
    fn default() -> Self {
        Self::new(PostProcessOptions::default())
    }
}

impl PostProcessor {
    /// Creates a new PostProcessor with initial options.
    pub fn new(options: PostProcessOptions) -> Self {
        let dictionary = Arc::new(DictionaryEngine::new(&options.custom_dictionary));
        Self {
            options: RwLock::new(options),
            dictionary,
        }
    }

    /// Updates pipeline options and reloads custom dictionary rules.
    pub fn update_options(&self, new_opts: PostProcessOptions) {
        self.dictionary.set_custom_entries(&new_opts.custom_dictionary);
        if let Ok(mut lock) = self.options.write() {
            *lock = new_opts;
        }
    }

    /// Gets current options snapshot.
    pub fn get_options(&self) -> PostProcessOptions {
        self.options.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Returns extracted custom canonical vocabulary terms for ASR prompt biasing.
    pub fn vocabulary_terms(&self) -> Vec<String> {
        self.dictionary.vocabulary_terms()
    }

    /// Zero-latency synchronous local post-processing pipeline with duration sanity checks.
    /// Runs in ~1-2µs with zero network dependency.
    pub fn process_local_with_duration(
        &self,
        raw_transcript: &str,
        app_venue_name: Option<&str>,
        duration_ms: Option<u32>,
    ) -> String {
        let ctx = app_venue_name.map(AppWindowContext::from_app);
        self.process_local_with_window_context(raw_transcript, ctx.as_ref(), duration_ms)
    }

    /// Context-aware zero-latency local post-processing pipeline consuming both
    /// foreground app name and sanitized active window title (`AppWindowContext`).
    pub fn process_local_with_window_context(
        &self,
        raw_transcript: &str,
        window_ctx: Option<&AppWindowContext>,
        duration_ms: Option<u32>,
    ) -> String {
        self.process_local_with_window_context_observed(raw_transcript, window_ctx, duration_ms)
            .0
    }

    /// Context-aware local pipeline returning both the cleaned transcript and a
    /// compact [`PostProcessReport`] describing what context, unit, and dictionary
    /// stages triggered.
    pub fn process_local_with_window_context_observed(
        &self,
        raw_transcript: &str,
        window_ctx: Option<&AppWindowContext>,
        duration_ms: Option<u32>,
    ) -> (String, PostProcessReport) {
        let mut report = PostProcessReport {
            context_sub_venue: window_ctx
                .map(|c| c.classify_sub_venue().as_str().to_string())
                .unwrap_or_else(|| "general".to_string()),
            context_has_title: window_ctx
                .and_then(|c| c.window_title.as_deref())
                .is_some_and(|t| !t.trim().is_empty()),
            context_memory_compute: window_ctx.is_some_and(AppWindowContext::is_memory_compute_context),
            context_audio_dsp: false,
            context_session_terms: window_ctx
                .map(AppWindowContext::extract_session_terms)
                .unwrap_or_default(),
            venue_applied: "none".to_string(),
            ..PostProcessReport::default()
        };

        let trimmed = raw_transcript.trim();
        if trimmed.is_empty() || is_hallucination(trimmed) {
            return (String::new(), report);
        }

        // Duration-to-word count sanity check: physically impossible speech rates (>10 words/sec)
        // are recognized as Whisper hallucinations on short microphone noise and safely dropped.
        if let Some(dur) = duration_ms {
            if is_rate_hallucination(trimmed, dur) {
                println!(
                    "[PostProcessor] Dropped duration rate hallucination ({} words in {}ms)",
                    trimmed.split_whitespace().count(),
                    dur
                );
                return (String::new(), report);
            }
        }

        let opts = self.get_options();

        // Stage 1: Local Sanitizer (removes fillers, stutters, hallucinations, edge punct)
        let cleaned = SottoSanitizer::clean(trimmed);
        if cleaned.is_empty() {
            return (String::new(), report);
        }

        // Stage 2: Spoken Numbers, Currency & Symbols Normalization (assisted by app/window compute context)
        let (mut working, unit_stats) = if opts.number_symbol_normalization {
            NumberAndSymbolFormatter::format_with_context_observed(
                &cleaned,
                report.context_memory_compute,
            )
        } else {
            (cleaned.into_owned(), UnitFormatStats::default())
        };
        report.units_normalized = unit_stats.units_normalized;
        report.storage_typos_repaired = unit_stats.storage_typos_repaired;

        // Stage 3: Dictionary, Session Title Vocabulary & Audio-DSP Acronym Rules
        let audio_dsp = window_ctx
            .map(|c| c.is_audio_dsp_context(&working))
            .unwrap_or_else(|| AppWindowContext::from_app("").is_audio_dsp_context(&working));
        report.context_audio_dsp = audio_dsp;
        let (dict_out, dict_stats): (String, DictionaryMatchStats) = self
            .dictionary
            .apply_with_context_observed(&working, &report.context_session_terms, audio_dsp);
        working = dict_out;
        report.custom_rules_matched = dict_stats.custom_rules_matched;
        report.builtin_dict_matched = dict_stats.builtin_dict_matched;
        report.phonetic_saved_matched = dict_stats.phonetic_saved_matched;
        report.phonetic_session_matched = dict_stats.phonetic_session_matched;
        report.audio_dsp_disambiguated = dict_stats.audio_dsp_disambiguated;
        report.matched_terms = dict_stats.matched_terms;

        // Stage 4: Venue & Browser-Tab Context Formatting
        if opts.venue_formatting_enabled {
            let venue = window_ctx
                .map(VenueCategory::from_context)
                .unwrap_or(VenueCategory::GeneralVenue);
            report.venue_applied = venue.as_str().to_string();
            working = VenueFormatter::format(&working, venue);
        }

        (working, report)
    }

    /// Asynchronous post-processing pipeline with duration sanity checks.
    /// If LLM mode is enabled, routes to Groq (Qwen / GPT-OSS) or Gemini with pre-warmed HTTP/2,
    /// falling back gracefully to `LocalFast` on any error or timeout (>1.5s).
    pub async fn process_async_with_duration(
        &self,
        raw_transcript: &str,
        app_venue_name: Option<&str>,
        groq_client: Option<&GroqClient>,
        gemini_client: Option<&GeminiClient>,
        duration_ms: Option<u32>,
    ) -> String {
        let ctx = app_venue_name.map(AppWindowContext::from_app);
        self.process_async_with_window_context(
            raw_transcript,
            ctx.as_ref(),
            groq_client,
            gemini_client,
            duration_ms,
        )
        .await
    }

    /// Asynchronous SmartLLM post-processing pipeline enriched with foreground
    /// app and sanitized active window title context.
    pub async fn process_async_with_window_context(
        &self,
        raw_transcript: &str,
        window_ctx: Option<&AppWindowContext>,
        groq_client: Option<&GroqClient>,
        gemini_client: Option<&GeminiClient>,
        duration_ms: Option<u32>,
    ) -> String {
        self.process_async_with_window_context_observed(
            raw_transcript,
            window_ctx,
            groq_client,
            gemini_client,
            duration_ms,
        )
        .await
        .0
    }

    /// Observed SmartLLM pipeline returning both final text and [`PostProcessReport`].
    pub async fn process_async_with_window_context_observed(
        &self,
        raw_transcript: &str,
        window_ctx: Option<&AppWindowContext>,
        groq_client: Option<&GroqClient>,
        gemini_client: Option<&GeminiClient>,
        duration_ms: Option<u32>,
    ) -> (String, PostProcessReport) {
        let (local_result, mut report) = self.process_local_with_window_context_observed(
            raw_transcript,
            window_ctx,
            duration_ms,
        );
        if local_result.is_empty() {
            return (String::new(), report);
        }

        let opts = self.get_options();
        let use_llm = opts.llm_enabled || opts.mode == PostProcessMode::SmartLLM;
        if !use_llm {
            return (local_result, report);
        }

        // Fast-path bypass for trivial short utterances (e.g. "yes", "okay", "cancel")
        let word_count = local_result.split_whitespace().count();
        if word_count <= 2 {
            return (local_result, report);
        }

        let provider = opts.llm_provider.to_lowercase();
        let model = opts.llm_model.trim();
        let style = opts.llm_style;
        let llm_venue = window_ctx
            .filter(|c| !c.app_name.trim().is_empty())
            .map(AppWindowContext::llm_venue_hint);

        let llm_future = async {
            if provider == "gemini" {
                if let Some(client) = gemini_client {
                    let m = if model.is_empty() { crate::router::gemini::DEFAULT_GEMINI_LLM_MODEL } else { model };
                    return client.rewrite_or_format(&local_result, llm_venue.as_deref(), Some(m), style).await;
                }
            } else {
                if let Some(client) = groq_client {
                    let m = if model.is_empty() { crate::router::groq::DEFAULT_GROQ_LLM_MODEL } else { model };
                    return client.rewrite_or_format(&local_result, llm_venue.as_deref(), Some(m), style).await;
                }
            }
            Err("Requested LLM post-processing provider/client not configured or available".to_string())
        };

        // Strict 1.5s timeout for zero blocking / seamless fallback
        match tokio::time::timeout(Duration::from_millis(1500), llm_future).await {
            Ok(Ok(smart_result)) => {
                let (guarded, reason) =
                    self.apply_llm_output_guard_observed(&local_result, &smart_result, &provider);
                report.llm_guard_reason = reason;
                return (guarded, report);
            }
            Ok(Err(e)) => {
                eprintln!("[PostProcessor] LLM post-processing failed, falling back to local: {}", e);
            }
            Err(_) => {
                eprintln!("[PostProcessor] LLM post-processing timed out (>1500ms), falling back to local result");
            }
        }

        (local_result, report)
    }

    /// Validates and sanitizes an LLM post-processing reply against the deterministic local
    /// transcript, falling back seamlessly to `local_result` if the LLM answered a question,
    /// refused, emitted meta-chatter, over-expanded, or truncated content.
    pub fn apply_llm_output_guard(
        &self,
        local_result: &str,
        smart_result: &str,
        provider: &str,
    ) -> String {
        self.apply_llm_output_guard_observed(local_result, smart_result, provider)
            .0
    }

    fn apply_llm_output_guard_observed(
        &self,
        local_result: &str,
        smart_result: &str,
        provider: &str,
    ) -> (String, Option<String>) {
        match guard_llm_output(local_result, smart_result) {
            Ok(cleaned) => (cleaned, None),
            Err(reason) => {
                let code = reason.code().to_string();
                crate::telemetry::record_event(
                    "llm_output_guarded",
                    serde_json::json!({
                        "reason": code,
                        "provider": provider,
                    }),
                );
                eprintln!(
                    "[PostProcessor] LLM output rejected by guard ({}), falling back to local result",
                    reason
                );
                (local_result.to_string(), Some(code))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pipeline_defaults() {
        let processor = PostProcessor::default();
        let opts = processor.get_options();
        assert_eq!(opts.mode, PostProcessMode::LocalFast);
        assert!(!opts.llm_enabled);
        assert_eq!(opts.llm_provider, "groq");
        assert_eq!(opts.llm_model, "openai/gpt-oss-120b");
    }

    #[test]
    fn test_apply_llm_output_guard_cleans_and_falls_back() {
        let processor = PostProcessor::default();

        // Harmless Qwen <think> block + label wrapper gets sanitized cleanly.
        let sanitized = processor.apply_llm_output_guard(
            "Is telemetry working right now?",
            "<think>Fix casing</think>\nCleaned text: \"Is telemetry working right now?\"",
            "groq",
        );
        assert_eq!(sanitized, "Is telemetry working right now?");

        // Answered question falls back seamlessly to local_result.
        let fallback = processor.apply_llm_output_guard(
            "Is telemetry working right now?",
            "Telemetry is enabled only in staging builds.",
            "groq",
        );
        assert_eq!(fallback, "Is telemetry working right now?");
    }

    #[test]
    fn test_observed_pipeline_reports_context_units_and_dictionary_hits() {
        let mut opts = PostProcessOptions::default();
        opts.custom_dictionary = vec![DictionaryEntry::vocab("Sotto")];
        let processor = PostProcessor::new(opts);
        let ctx = AppWindowContext::new(
            "Google Chrome",
            Some("Jobs Applied - Cognition - Google Chrome"),
        );

        let (cleaned, report) = processor.process_local_with_window_context_observed(
            "I applied to cognition for six hundred fifty megabytes on Sato.",
            Some(&ctx),
            Some(4200),
        );
        assert_eq!(cleaned, "I applied to Cognition for 650 MB on Sotto.");
        assert_eq!(report.context_sub_venue, "general");
        assert!(report.context_has_title);
        assert_eq!(report.context_session_terms, vec!["Cognition".to_string()]);
        assert_eq!(report.units_normalized, 1);
        assert_eq!(report.phonetic_saved_matched, 1);
        assert_eq!(report.phonetic_session_matched, 1);
        assert!(report.matched_terms.contains(&"Sotto".to_string()));
        assert!(report.matched_terms.contains(&"session:Cognition".to_string()));
    }
}
