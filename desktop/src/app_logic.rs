// Copyright (c) 2026 Sotto
// Testable application controller logic shared between main.rs UI wiring and integration tests.

use crate::cleaner::{
    dictionary_entry_key, locate_and_extract_post_paste_diff, merge_learned_suggestions,
    DictionaryEntry, PostProcessOptions, PostProcessor, MAX_DISMISSED_SUGGESTIONS,
};
use crate::config::{AppConfig, CaptureMode};
use crate::hotkey::TriggerBinding;
use crate::router::{is_english_only_model, language_display_name, Transcriber};
use std::time::Duration;

/// Reason the floating pill window is currently hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillHiddenReason {
    Visible,
    ManualTray,
    IdleTimeout,
}

/// Visibility state machine for the floating pill window.
/// Separates 5-minute idle auto-hide from explicit manual tray hiding so
/// hotkey triggers wake an auto-hidden pill directly into Listening mode
/// while honoring manual tray hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PillVisibilityState {
    reason: PillHiddenReason,
}

impl Default for PillVisibilityState {
    fn default() -> Self {
        Self::new()
    }
}

impl PillVisibilityState {
    pub const fn new() -> Self {
        Self {
            reason: PillHiddenReason::Visible,
        }
    }

    pub const fn is_visible(&self) -> bool {
        matches!(self.reason, PillHiddenReason::Visible)
    }

    pub const fn hidden_reason(&self) -> PillHiddenReason {
        self.reason
    }

    /// Returns `true` when the pill should auto-hide after `idle_timeout` of
    /// complete inactivity, matching the 5-minute deep-idle OTA window (Idle,
    /// Studio closed, no local setup/download active, and no retryable audio).
    pub fn should_auto_hide_for_idle(
        &self,
        engine_state: u8,
        studio_visible: bool,
        local_setup_running: bool,
        has_retryable_audio: bool,
        idle_elapsed: Duration,
        idle_timeout: Duration,
    ) -> bool {
        self.is_visible()
            && engine_state == 0
            && !studio_visible
            && !local_setup_running
            && !has_retryable_audio
            && idle_elapsed >= idle_timeout
    }

    /// Marks the pill hidden due to the inactivity timeout. Returns `true` if transitioned.
    pub fn hide_for_idle(&mut self) -> bool {
        if self.reason == PillHiddenReason::Visible {
            self.reason = PillHiddenReason::IdleTimeout;
            true
        } else {
            false
        }
    }

    /// Toggles pill visibility from the tray menu. Returns `true` if now visible.
    pub fn toggle_manual_tray(&mut self) -> bool {
        if self.is_visible() {
            self.reason = PillHiddenReason::ManualTray;
            false
        } else {
            self.reason = PillHiddenReason::Visible;
            true
        }
    }

    /// Forces the pill visible on explicit app restore / IPC show. Returns `true` if previously hidden.
    pub fn show_on_restore(&mut self) -> bool {
        let was_hidden = !self.is_visible();
        self.reason = PillHiddenReason::Visible;
        was_hidden
    }

    /// Wakes an idle-hidden pill when dictation is triggered.
    /// Returns `true` if the pill transitioned from `IdleTimeout` to `Visible` and should be shown.
    /// Returns `false` if already visible or manually hidden via tray.
    pub fn wake_for_trigger(&mut self) -> bool {
        if self.reason == PillHiddenReason::IdleTimeout {
            self.reason = PillHiddenReason::Visible;
            true
        } else {
            false
        }
    }
}

/// Action decided when the user clicks the floating pill or presses Error-retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillClickAction {
    StartListening,
    StopListening,
    IgnoreTranscribing,
    DismissSuccess,
    RetryAudio,
    ResetErrorToIdle,
    IgnoreUnknown,
}

/// Pure state-machine transition helper for floating pill clicks (states 0..=4).
pub fn decide_pill_click_action(current_state: u8, has_retry_audio: bool) -> PillClickAction {
    match current_state {
        0 => PillClickAction::StartListening,
        1 => PillClickAction::StopListening,
        2 => PillClickAction::IgnoreTranscribing,
        3 => PillClickAction::DismissSuccess,
        4 => {
            if has_retry_audio {
                PillClickAction::RetryAudio
            } else {
                PillClickAction::ResetErrorToIdle
            }
        }
        _ => PillClickAction::IgnoreUnknown,
    }
}

/// Normalizes a transcription language against the selected speech model.
/// Returns `(effective_lang_code, dropdown_display_label, supports_multilingual)`.
pub fn normalize_language_for_model(requested_lang: &str, model_name: &str) -> (String, String, bool) {
    let is_en_only = is_english_only_model(model_name);
    let effective = if is_en_only {
        "en".to_string()
    } else {
        requested_lang.to_string()
    };
    let display = if effective == "en" || effective == "auto" {
        "More Languages".to_string()
    } else {
        language_display_name(&effective)
    };
    (effective, display, !is_en_only)
}

/// Normalizes a transcription language against the active provider & model.
/// When `"local"` is active, multilingual language picking remains open so
/// choosing any language dynamically re-filters & re-ranks local models.
pub fn normalize_language_for_provider(
    provider_id: &str,
    requested_lang: &str,
    model_name: &str,
) -> (String, String, bool) {
    if provider_id.eq_ignore_ascii_case("local") {
        let lang = if requested_lang.trim().is_empty() {
            "en".to_string()
        } else {
            requested_lang.to_string()
        };
        let display = if lang == "en" || lang == "auto" {
            "More Languages".to_string()
        } else {
            language_display_name(&lang)
        };
        return (lang, display, true);
    }
    normalize_language_for_model(requested_lang, model_name)
}

/// Updates Smart Polish LLM enable state in config and pushes options to `PostProcessor`.
pub fn apply_post_process_toggle(cfg: &mut AppConfig, processor: &PostProcessor, enabled: bool) -> PostProcessOptions {
    cfg.post_process_llm_enabled = enabled;
    let opts = cfg.to_post_process_options();
    processor.update_options(opts.clone());
    opts
}

/// Switches LLM post-processing provider, auto-selecting a compatible default LLM model if needed.
/// Returns the resulting `post_process_llm_model`.
pub fn apply_post_process_provider(cfg: &mut AppConfig, processor: &PostProcessor, provider: &str) -> String {
    cfg.post_process_llm_provider = provider.to_string();
    if provider == "groq"
        && !cfg.post_process_llm_model.starts_with("qwen")
        && !cfg.post_process_llm_model.starts_with("openai")
    {
        cfg.post_process_llm_model = "openai/gpt-oss-120b".to_string();
    } else if provider == "gemini" && !cfg.post_process_llm_model.starts_with("gemini") {
        cfg.post_process_llm_model = "gemini-3.5-flash-lite".to_string();
    }
    processor.update_options(cfg.to_post_process_options());
    cfg.post_process_llm_model.clone()
}

/// Sets the LLM post-processing model and updates the live `PostProcessor`.
pub fn apply_post_process_model(cfg: &mut AppConfig, processor: &PostProcessor, model: &str) {
    cfg.post_process_llm_model = model.to_string();
    processor.update_options(cfg.to_post_process_options());
}

/// Sets the LLM post-processing style (`0 = Minimal`, `1 = Context-Aware`) and updates the live `PostProcessor`.
pub fn apply_post_process_style(cfg: &mut AppConfig, processor: &PostProcessor, style: i32) {
    cfg.post_process_style = style;
    processor.update_options(cfg.to_post_process_options());
}

/// Adds a user or auto-learned entry (`DictionaryEntry::vocab` when `from` is empty or matches `to`),
/// deduplicating by normalized key. Returns `Ok(true)` when inserted or `Ok(false)` if already present.
pub fn add_dictionary_entry(
    cfg: &mut AppConfig,
    from: &str,
    to: &str,
    is_auto_learned: bool,
) -> Result<bool, String> {
    let to_trimmed = to.trim();
    if to_trimmed.is_empty() {
        return Err("Target word or phrase cannot be empty".to_string());
    }
    if to_trimmed.chars().count() > 96 || from.trim().chars().count() > 96 {
        return Err("Dictionary entries must be 96 characters or fewer".to_string());
    }
    if to_trimmed.chars().any(|c| c.is_control()) || from.chars().any(|c| c.is_control()) {
        return Err("Dictionary entries cannot contain control characters".to_string());
    }
    let from_trimmed = from.trim();
    if from_trimmed.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
        || to_trimmed.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
    {
        return Err("Dictionary entries cannot contain sentence punctuation (?, !, ,, ;)".to_string());
    }
    if !from_trimmed.is_empty()
        && crate::cleaner::dictionary::canonical_alnum_lower(from_trimmed).len() < 2
    {
        return Err("Dictionary source must be at least 2 alphanumeric characters".to_string());
    }
    let entry = if from_trimmed.is_empty() {
        DictionaryEntry::vocab(to_trimmed)
    } else {
        DictionaryEntry::new(from_trimmed, to_trimmed)
    };
    if entry.is_vocabulary_term()
        && crate::cleaner::dictionary::canonical_alnum_lower(&entry.to).len() < 3
    {
        return Err("Vocabulary terms must be at least 3 alphanumeric characters".to_string());
    }
    // Reject reversal cycles (A => B when B => A already exists).
    if !entry.is_vocabulary_term()
        && cfg.custom_dictionary.iter().any(|existing| {
            !existing.is_vocabulary_term()
                && existing.from.trim().eq_ignore_ascii_case(&entry.to)
                && existing.to.trim().eq_ignore_ascii_case(&entry.from)
        })
    {
        return Err(format!(
            "Conflicts with existing reverse rule '{} => {}'",
            entry.to, entry.from
        ));
    }
    let key = dictionary_entry_key(&entry);
    cfg.learned_suggestions.retain(|s| s.id != key);
    cfg.dismissed_suggestions.retain(|d| d != &key);
    if cfg
        .custom_dictionary
        .iter()
        .any(|existing| dictionary_entry_key(existing) == key)
    {
        return Ok(false);
    }
    cfg.custom_dictionary.insert(0, entry);
    if is_auto_learned && !cfg.learned_entry_keys.iter().any(|k| k == &key) {
        cfg.learned_entry_keys.push(key);
    }
    Ok(true)
}

fn remember_dismissed_id(cfg: &mut AppConfig, suggestion_id: &str) {
    if !cfg.dismissed_suggestions.iter().any(|d| d == suggestion_id) {
        cfg.dismissed_suggestions.push(suggestion_id.to_string());
        if cfg.dismissed_suggestions.len() > MAX_DISMISSED_SUGGESTIONS {
            let overflow = cfg.dismissed_suggestions.len() - MAX_DISMISSED_SUGGESTIONS;
            cfg.dismissed_suggestions.drain(0..overflow);
        }
    }
}

/// Removes an entry from `custom_dictionary` by exact `(from, to)` or normalized key match.
/// Removing an auto-learned entry also suppresses re-learning until manually re-added.
pub fn remove_dictionary_entry(cfg: &mut AppConfig, from: &str, to: &str) -> bool {
    let from_trimmed = from.trim();
    let to_trimmed = to.trim();
    let probe = if from_trimmed.is_empty() {
        DictionaryEntry::vocab(to_trimmed)
    } else {
        DictionaryEntry::new(from_trimmed, to_trimmed)
    };
    let key = dictionary_entry_key(&probe);
    let was_auto = cfg.learned_entry_keys.iter().any(|k| k == &key);
    let prev = cfg.custom_dictionary.len();
    cfg.custom_dictionary
        .retain(|e| dictionary_entry_key(e) != key && !(e.from == from && e.to == to));
    cfg.learned_entry_keys.retain(|k| k != &key);
    let removed = cfg.custom_dictionary.len() != prev;
    if removed && was_auto {
        remember_dismissed_id(cfg, &key);
    }
    removed
}

/// Promotes a pending auto-learn suggestion into `custom_dictionary`.
pub fn accept_learned_suggestion(cfg: &mut AppConfig, suggestion_id: &str) -> Option<DictionaryEntry> {
    let idx = cfg
        .learned_suggestions
        .iter()
        .position(|s| s.id == suggestion_id)?;
    let item = cfg.learned_suggestions.remove(idx);
    let from = if item.from == item.to {
        ""
    } else {
        item.from.as_str()
    };
    let _ = add_dictionary_entry(cfg, from, &item.to, true);
    Some(if from.is_empty() {
        DictionaryEntry::vocab(item.to)
    } else {
        DictionaryEntry::new(item.from, item.to)
    })
}

/// Dismisses a pending auto-learn suggestion and remembers its ID so it is not re-suggested.
pub fn dismiss_learned_suggestion(cfg: &mut AppConfig, suggestion_id: &str) -> bool {
    let prev = cfg.learned_suggestions.len();
    cfg.learned_suggestions.retain(|s| s.id != suggestion_id);
    remember_dismissed_id(cfg, suggestion_id);
    cfg.learned_suggestions.len() != prev
}

/// Runs guarded diff extraction on a user correction. Depending on `cfg.auto_learn_auto_add`,
/// either promotes valid candidates directly into `cfg.custom_dictionary` (marked auto-learned)
/// or queues them into `cfg.learned_suggestions` for manual approval.
pub fn record_correction_diff(
    cfg: &mut AppConfig,
    pasted_text: &str,
    control_before: Option<&str>,
    edited_text: &str,
    source_app: &str,
    now_ms: i64,
) -> usize {
    if !cfg.auto_learn_enabled {
        return 0;
    }
    let candidates = locate_and_extract_post_paste_diff(pasted_text, control_before, edited_text);
    if candidates.is_empty() {
        return 0;
    }
    let merged = merge_learned_suggestions(
        &mut cfg.learned_suggestions,
        &cfg.custom_dictionary,
        &cfg.dismissed_suggestions,
        &candidates,
        source_app,
        now_ms,
    );
    if !cfg.auto_learn_auto_add || merged == 0 {
        return merged;
    }
    // Even with auto-add enabled, require at least 2 independent observations before promoting
    // so one-off typos or ambiguous diffs never silently poison the dictionary.
    let promotable_ids: Vec<String> = cfg
        .learned_suggestions
        .iter()
        .filter(|s| s.hits >= 2)
        .map(|s| s.id.clone())
        .collect();
    let mut added = 0usize;
    for sid in promotable_ids {
        if accept_learned_suggestion(cfg, &sid).is_some() {
            added += 1;
        }
    }
    added
}

/// Pushes current `AppConfig.custom_dictionary` rules + vocabulary into live runtime engines.
pub fn sync_dictionary_runtime(
    cfg: &AppConfig,
    processor: &PostProcessor,
    transcriber: Option<&mut Transcriber>,
) {
    processor.update_options(cfg.to_post_process_options());
    if let Some(t) = transcriber {
        t.set_vocabulary_terms(crate::cleaner::extract_vocabulary_terms(
            &cfg.custom_dictionary,
        ));
    }
}

/// Formatted trigger labels matching Studio's 4 hotkey slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerSlotDisplays {
    pub primary: String,
    pub secondary: String,
    pub cancel_primary: String,
    pub cancel_secondary: String,
}

impl TriggerSlotDisplays {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            primary: cfg.primary_trigger.display(),
            secondary: cfg
                .secondary_trigger
                .as_ref()
                .map(|b| b.display())
                .unwrap_or_else(|| "Not set".to_string()),
            cancel_primary: cfg
                .primary_cancel_trigger
                .as_ref()
                .map(|b| b.display())
                .unwrap_or_else(|| "Not set".to_string()),
            cancel_secondary: cfg
                .secondary_cancel_trigger
                .as_ref()
                .map(|b| b.display())
                .unwrap_or_else(|| "Not set".to_string()),
        }
    }
}

/// Resets one of the 4 trigger slots (`0 = Primary -> F8`, `1 = Secondary -> None`,
/// `2 = Cancel Primary -> Esc`, `3 = Cancel Secondary -> None`) and returns display + status text.
pub fn apply_reset_trigger_slot(slot: i32, cfg: &mut AppConfig) -> (TriggerSlotDisplays, String) {
    match slot {
        1 => cfg.secondary_trigger = None,
        2 => cfg.primary_cancel_trigger = Some(TriggerBinding::escape()),
        3 => cfg.secondary_cancel_trigger = None,
        _ => cfg.primary_trigger = TriggerBinding::f8(),
    }
    let displays = TriggerSlotDisplays::from_config(cfg);
    let status = match slot {
        1 => "Secondary trigger cleared".to_string(),
        2 => format!("Primary Cancel reset to {}", displays.cancel_primary),
        3 => "Secondary Cancel cleared".to_string(),
        _ => format!("Primary trigger reset to {}", displays.primary),
    };
    (displays, status)
}

/// Pure snapshot of Studio customization settings applied onto `AppConfig`.
#[derive(Debug, Clone, PartialEq)]
pub struct CustomizationSnapshot {
    pub opt_idle: i32,
    pub opt_listening: i32,
    pub opt_transcribe: i32,
    pub opt_success: i32,
    pub opt_error: i32,
    pub surface_opacity: f32,
    pub trigger_mode: i32,
    pub capture_mode: CaptureMode,
    pub chimes_enabled: bool,
    pub media_pause_enabled: bool,
}

impl CustomizationSnapshot {
    pub fn apply_to(&self, cfg: &mut AppConfig) {
        cfg.opt_idle = self.opt_idle;
        cfg.opt_listening = self.opt_listening;
        cfg.opt_transcribe = self.opt_transcribe;
        cfg.opt_success = self.opt_success;
        cfg.opt_error = self.opt_error;
        cfg.surface_opacity = self.surface_opacity;
        cfg.trigger_mode = self.trigger_mode;
        cfg.capture_mode = self.capture_mode;
        cfg.chimes_enabled = self.chimes_enabled;
        cfg.media_pause_enabled = self.media_pause_enabled;
    }
}

/// Splits a formatted shortcut label (`"Ctrl + Shift + Space"`, `"F8"`, `"Not set"`)
/// into individual keycap labels for rendering `Keycap` components.
pub fn binding_keycaps(display: &str) -> Vec<String> {
    let trimmed = display.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Not set") {
        return Vec::new();
    }
    trimmed
        .split(" + ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pill_visibility_auto_hide_and_wake_lifecycle() {
        let timeout = Duration::from_secs(300);
        let mut vis = PillVisibilityState::new();
        assert!(vis.is_visible());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::Visible);

        // Not idle long enough.
        assert!(!vis.should_auto_hide_for_idle(0, false, false, false, Duration::from_secs(299), timeout));
        // Non-idle engine state, open Studio, active local setup, or retryable audio blocks auto-hide.
        assert!(!vis.should_auto_hide_for_idle(1, false, false, false, timeout, timeout));
        assert!(!vis.should_auto_hide_for_idle(0, true, false, false, timeout, timeout));
        assert!(!vis.should_auto_hide_for_idle(0, false, true, false, timeout, timeout));
        assert!(!vis.should_auto_hide_for_idle(0, false, false, true, timeout, timeout));

        // Eligible after 5m idle.
        assert!(vis.should_auto_hide_for_idle(0, false, false, false, timeout, timeout));
        assert!(vis.hide_for_idle());
        assert!(!vis.is_visible());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::IdleTimeout);
        // Second idle-hide is a no-op.
        assert!(!vis.hide_for_idle());

        // Trigger wakes an idle-hidden pill directly.
        assert!(vis.wake_for_trigger());
        assert!(vis.is_visible());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::Visible);
        assert!(!vis.wake_for_trigger());
    }

    #[test]
    fn test_pill_visibility_respects_manual_tray_hide_and_restore() {
        let timeout = Duration::from_secs(300);
        let mut vis = PillVisibilityState::new();

        // Manual hide via tray.
        assert!(!vis.toggle_manual_tray());
        assert!(!vis.is_visible());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::ManualTray);

        // Idle timeout should not overwrite manual tray hide, and trigger keeps it hidden.
        assert!(!vis.should_auto_hide_for_idle(0, false, false, false, timeout, timeout));
        assert!(!vis.hide_for_idle());
        assert!(!vis.wake_for_trigger());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::ManualTray);

        // Tray toggle restores it.
        assert!(vis.toggle_manual_tray());
        assert!(vis.is_visible());

        // Tray toggle also restores an idle-hidden pill.
        assert!(vis.hide_for_idle());
        assert!(vis.toggle_manual_tray());
        assert!(vis.is_visible());
        assert_eq!(vis.hidden_reason(), PillHiddenReason::Visible);

        // Explicit app restore clears manual hide.
        assert!(!vis.toggle_manual_tray());
        assert!(vis.show_on_restore());
        assert!(vis.is_visible());
        assert!(!vis.show_on_restore());
    }
}
