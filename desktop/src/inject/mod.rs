// desktop/src/inject/mod.rs

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Outcome of attempting to attach a bounded post-paste observer right after injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostPasteObserverStatus {
    Attached { control_class: String },
    SkippedUnsupportedControl { control_class: String },
    SkippedNoForegroundOrFocus,
    SkippedFocusMismatch,
    SkippedNotEchoed,
    SkippedDisabled,
}

impl PostPasteObserverStatus {
    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Attached { .. } => "attached",
            Self::SkippedUnsupportedControl { .. } => "skipped_unsupported_control",
            Self::SkippedNoForegroundOrFocus => "skipped_no_focus",
            Self::SkippedFocusMismatch => "skipped_focus_mismatch",
            Self::SkippedNotEchoed => "skipped_not_echoed",
            Self::SkippedDisabled => "skipped_disabled",
        }
    }

    pub fn control_class(&self) -> Option<&str> {
        match self {
            Self::Attached { control_class } | Self::SkippedUnsupportedControl { control_class } => {
                Some(control_class.as_str())
            }
            _ => None,
        }
    }
}

/// Terminal lifecycle outcome reported once when the bounded post-paste observer exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostPasteWatchOutcome {
    UiaBaselineNotFound,
    IdleNoEdit,
    SupersededNoEdit,
    SubmittedNoEdit,
    UnfocusedNoEdit,
    RevertedToBaseline,
    FlushedOnIdleWindow,
    FlushedOnEditDebounce,
    FlushedOnSubmitEmpty,
    FlushedOnSubmitAfterEdit,
    SubmittedClearedAfterEdit,
    FlushedOnUnfocus,
    UnfocusedBeforeCapture,
    FlushedOnElementLost,
    FlushedOnSuperseded,
    FlushedOnTimeout,
    UiaControlNotReadable,
}

impl PostPasteWatchOutcome {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::UiaBaselineNotFound => "uia_baseline_not_found",
            Self::IdleNoEdit => "idle_no_edit",
            Self::SupersededNoEdit => "superseded_no_edit",
            Self::SubmittedNoEdit => "submitted_no_edit",
            Self::UnfocusedNoEdit => "unfocused_no_edit",
            Self::RevertedToBaseline => "reverted_to_baseline",
            Self::FlushedOnIdleWindow => "flushed_on_idle_window",
            Self::FlushedOnEditDebounce => "flushed_on_edit_debounce",
            Self::FlushedOnSubmitEmpty => "flushed_on_submit_empty",
            Self::FlushedOnSubmitAfterEdit => "flushed_on_submit_after_edit",
            Self::SubmittedClearedAfterEdit => "submitted_cleared_after_edit",
            Self::FlushedOnUnfocus => "flushed_on_unfocus",
            Self::UnfocusedBeforeCapture => "unfocused_before_capture",
            Self::FlushedOnElementLost => "flushed_on_element_lost",
            Self::FlushedOnSuperseded => "flushed_on_superseded",
            Self::FlushedOnTimeout => "flushed_on_timeout",
            Self::UiaControlNotReadable => "uia_control_not_readable",
        }
    }
}

/// Non-PII summary emitted once when a post-paste observer thread finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserverSessionReport {
    pub control_class: String,
    pub outcome: PostPasteWatchOutcome,
    pub baseline_chars: usize,
    pub edited_chars: Option<usize>,
    pub uia_queries: usize,
    pub uia_diag: Option<String>,
}

/// Native paste key chord routed by target window type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteChord {
    CtrlV,
    CtrlShiftV,
}

/// Captured clipboard format bytes for lossless pre-paste backup and restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedClipboardFormat {
    pub format_id: u32,
    pub format_name: Option<String>,
    pub data: Vec<u8>,
}

/// Snapshot of user clipboard state prior to transient dictation injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardBackup {
    Empty,
    Formats(Vec<SavedClipboardFormat>),
}

impl ClipboardBackup {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Formats(items) => items.is_empty(),
        }
    }
}

/// Cross-platform abstraction over OS clipboard + paste shortcut injection.
/// Keeps multi-format preservation, retry sequencing, and fallback rules
/// identical and deterministically testable across Windows, macOS, and Linux.
pub trait InjectHost {
    /// Reads and clones all restorable clipboard formats, or returns `Err` when
    /// clipboard access fails or holds unrecoverable/oversized payloads that must stay untouched.
    fn snapshot_clipboard(&self) -> Result<ClipboardBackup, String>;
    fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String>;
    fn clipboard_sequence(&self) -> u32;
    fn restore_clipboard_if_unchanged(
        &self,
        expected_seq: u32,
        payload: &str,
        backup: &ClipboardBackup,
    );
    fn paste_chord_for_target(&self) -> PasteChord {
        PasteChord::CtrlV
    }
    fn send_paste(&self, chord: PasteChord) -> Result<(), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn settle_clipboard(&self) {
        std::thread::sleep(Duration::from_millis(40));
    }
    fn schedule_restore(&self, expected_seq: u32, payload: String, backup: ClipboardBackup) {
        let _ = (expected_seq, payload, backup);
    }
}

/// Routes text injection through atomic clipboard paste first across all lengths,
/// falling back to typing only when clipboard snapshot/write is impossible.
pub fn inject_text_with_host(
    text: &str,
    host: &dyn InjectHost,
    spawn_restore: bool,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    if should_use_direct_typing(text) {
        return host.type_text(text);
    }

    match inject_clipboard_with_host(text, host, spawn_restore) {
        Ok(()) => Ok(()),
        Err(clip_err) => {
            eprintln!("[Inject] Clipboard fast-path failed ({clip_err}); falling back to typing");
            host.type_text(text)
        }
    }
}

/// Performs atomic clipboard write + paste chord + guarded background restoration.
pub fn inject_clipboard_with_host(
    text: &str,
    host: &dyn InjectHost,
    spawn_restore: bool,
) -> Result<(), String> {
    let backup = host.snapshot_clipboard()?;
    let seq_at_inject = host.write_clipboard_text_with_exclusions(text)?;

    host.settle_clipboard();
    let chord = host.paste_chord_for_target();
    host.send_paste(chord)?;

    if spawn_restore && !backup.is_empty() {
        host.schedule_restore(seq_at_inject, text.to_string(), backup);
    }

    Ok(())
}

/// Returns true when a window class represents a terminal emulator where `Ctrl+Shift+V`
/// pastes instead of `Ctrl+V` (which sends literal `^V`).
pub fn is_terminal_window_class(class_name: &str) -> bool {
    let lower = class_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "consolewindowclass"
            | "cascadia_hosting_window_class"
            | "mintty"
            | "putty"
            | "org.wezfurlong.wezterm"
            | "alacritty"
            | "kitty"
            | "gnome-terminal-server"
    )
}

/// Chooses the appropriate OS paste chord for an optional focused window class.
pub fn paste_chord_for_class(class_name: Option<&str>) -> PasteChord {
    match class_name {
        Some(cls) if is_terminal_window_class(cls) => PasteChord::CtrlShiftV,
        _ => PasteChord::CtrlV,
    }
}

// =========================================================================
// Non-logging OS activity & instant-cancel signaling for post-paste watchers
// =========================================================================

static OBSERVER_ACTIVE_COUNT: AtomicU64 = AtomicU64::new(0);
static OBSERVER_EDIT_SEQ: AtomicU64 = AtomicU64::new(0);
static OBSERVER_SUBMIT_SEQ: AtomicU64 = AtomicU64::new(0);
static OBSERVER_SUPERSEDE_SEQ: AtomicU64 = AtomicU64::new(0);

struct ObserverSignalGate {
    lock: Mutex<()>,
    cvar: Condvar,
}

static OBSERVER_SIGNAL_GATE: std::sync::OnceLock<ObserverSignalGate> = std::sync::OnceLock::new();

fn observer_signal_gate() -> &'static ObserverSignalGate {
    OBSERVER_SIGNAL_GATE.get_or_init(|| ObserverSignalGate {
        lock: Mutex::new(()),
        cvar: Condvar::new(),
    })
}

/// Guard keeping the low-level keyboard activity gate armed strictly while at least
/// one post-paste observer thread is alive.
pub struct ObserverHookArmGuard;

impl ObserverHookArmGuard {
    pub fn arm() -> Self {
        OBSERVER_ACTIVE_COUNT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ObserverHookArmGuard {
    fn drop(&mut self) {
        let _ = OBSERVER_ACTIVE_COUNT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            Some(v.saturating_sub(1))
        });
    }
}

/// Fast-path relaxed check used inside low-level OS keyboard hooks (< 1 ns when idle).
#[inline]
pub fn is_observer_hook_armed() -> bool {
    OBSERVER_ACTIVE_COUNT.load(Ordering::Relaxed) > 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverSignalSnapshot {
    Idle,
    Edit(u64),
    Submit(u64),
    Superseded(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObserverCounters {
    pub edit_seq: u64,
    pub submit_seq: u64,
    pub supersede_seq: u64,
}

pub fn observer_counters() -> ObserverCounters {
    ObserverCounters {
        edit_seq: OBSERVER_EDIT_SEQ.load(Ordering::Acquire),
        submit_seq: OBSERVER_SUBMIT_SEQ.load(Ordering::Acquire),
        supersede_seq: OBSERVER_SUPERSEDE_SEQ.load(Ordering::Acquire),
    }
}

/// Records an anonymous editing key activity event (zero key character data stored)
/// and wakes any sleeping post-paste observer immediately.
pub fn record_observer_edit_signal() {
    OBSERVER_EDIT_SEQ.fetch_add(1, Ordering::Release);
    observer_signal_gate().cvar.notify_all();
}

/// Records an anonymous `Enter`/submit event (non-Shift Return) and wakes observers immediately.
pub fn record_observer_submit_signal() {
    OBSERVER_SUBMIT_SEQ.fetch_add(1, Ordering::Release);
    observer_signal_gate().cvar.notify_all();
}

/// Immediately wakes active post-paste observers when a new dictation supersedes them
/// so the previous observer stops in < 1 ms instead of waiting for a poll tick.
pub fn notify_observer_supersede() {
    OBSERVER_SUPERSEDE_SEQ.fetch_add(1, Ordering::Release);
    observer_signal_gate().cvar.notify_all();
}

/// Sleeps up to `timeout`, waking early if an edit, submit, or supersede signal arrives
/// after `baseline`. Returns actual elapsed duration.
pub fn wait_observer_signal_or_timeout(
    baseline: ObserverCounters,
    timeout: Duration,
) -> Duration {
    let cur = observer_counters();
    if cur != baseline {
        return Duration::ZERO;
    }
    let gate = observer_signal_gate();
    let started = Instant::now();
    if let Ok(guard) = gate.lock.lock() {
        let now_cur = observer_counters();
        if now_cur == baseline {
            let _ = gate.cvar.wait_timeout(guard, timeout);
        }
    }
    started.elapsed().min(timeout)
}

#[derive(Debug, Clone, Copy)]
pub struct LazyWatchTiming {
    pub wait_slice: Duration,
    pub idle_window: Duration,
    pub edit_debounce: Duration,
    pub max_duration: Duration,
}

impl Default for LazyWatchTiming {
    fn default() -> Self {
        Self {
            wait_slice: Duration::from_millis(250),
            idle_window: Duration::from_secs(12),
            edit_debounce: Duration::from_millis(750),
            max_duration: Duration::from_secs(60),
        }
    }
}

/// Result of a single lazy UIA/field read attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyReadResult {
    Text(String),
    Empty,
    Unreadable(String),
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Runs the zero-poll, edit-triggered post-paste observer state machine.
///
/// Key guarantees:
/// - **0 field reads** if the user makes no edits before idle timeout, `Enter`, window switch,
///   or starting another dictation.
/// - **Immediate exit** when superseded by a new dictation (`is_current() -> false`).
/// - **Debounced single-shot read** (`edit_debounce` after the last edit keystroke),
///   dropping all OS accessibility handles between reads so Chromium's
///   `AutoDisableAccessibility` timer can spin down cleanly.
pub fn run_lazy_edit_observer_loop<FCheck, FFg, FCounters, FWait, FRead, FOnEdit>(
    pasted_text: &str,
    timing: LazyWatchTiming,
    is_current: FCheck,
    is_foreground: FFg,
    mut read_counters: FCounters,
    mut wait_step: FWait,
    mut read_once: FRead,
    on_edit: FOnEdit,
) -> (PostPasteWatchOutcome, usize, Option<usize>, usize, Option<String>)
where
    FCheck: Fn() -> bool,
    FFg: Fn() -> bool,
    FCounters: FnMut() -> ObserverCounters,
    FWait: FnMut(ObserverCounters, Duration) -> Duration,
    FRead: FnMut() -> LazyReadResult,
    FOnEdit: FnOnce(Option<String>, String),
{
    let pasted_norm = normalize_newlines(pasted_text);
    let baseline_chars = pasted_norm.chars().count();

    let mut last_counters = read_counters();
    let mut saw_edit = false;
    let mut captured_text: Option<String> = None;
    let mut edit_dirty = false;
    let mut uia_queries = 0usize;
    let mut last_diag: Option<String> = None;

    let mut total_elapsed = Duration::ZERO;
    let mut idle_elapsed = Duration::ZERO;
    let mut since_last_edit = Duration::ZERO;

    let flush_captured = |captured: Option<String>,
                          outcome_with_edit: PostPasteWatchOutcome,
                          outcome_empty: PostPasteWatchOutcome,
                          queries: usize,
                          diag: Option<String>,
                          cb: FOnEdit| {
        if let Some(edited) = captured {
            let chars = edited.chars().count();
            cb(None, edited);
            (outcome_with_edit, baseline_chars, Some(chars), queries, diag)
        } else {
            (outcome_empty, baseline_chars, None, queries, diag)
        }
    };

    while total_elapsed < timing.max_duration && idle_elapsed < timing.idle_window {
        if !is_current() {
            if !saw_edit {
                return (
                    PostPasteWatchOutcome::SupersededNoEdit,
                    baseline_chars,
                    None,
                    uia_queries,
                    None,
                );
            }
            if edit_dirty && is_foreground() {
                uia_queries += 1;
                match read_once() {
                    LazyReadResult::Text(txt) => {
                        let txt_norm = normalize_newlines(&txt);
                        if !txt_norm.trim().is_empty() && txt_norm != pasted_norm {
                            captured_text = Some(txt);
                        } else if txt_norm == pasted_norm {
                            return (
                                PostPasteWatchOutcome::RevertedToBaseline,
                                baseline_chars,
                                None,
                                uia_queries,
                                None,
                            );
                        }
                    }
                    LazyReadResult::Empty => {}
                    LazyReadResult::Unreadable(d) => {
                        last_diag = Some(d);
                    }
                }
            }
            if captured_text.is_none() && !is_foreground() {
                return (
                    PostPasteWatchOutcome::UnfocusedBeforeCapture,
                    baseline_chars,
                    None,
                    uia_queries,
                    last_diag.or_else(|| Some("unfocused_on_supersede".to_string())),
                );
            }
            // When flushing on supersede (no baseline snapshot), the user may have switched tabs/fields
            // mid-dictation; record the outcome without poisoning auto-learn with cross-field diffs.
            let fallback_no_capture = if last_diag.is_some() {
                PostPasteWatchOutcome::UiaControlNotReadable
            } else {
                PostPasteWatchOutcome::IdleNoEdit
            };
            if let Some(edited) = captured_text {
                let chars = edited.chars().count();
                return (
                    PostPasteWatchOutcome::FlushedOnSuperseded,
                    baseline_chars,
                    Some(chars),
                    uia_queries,
                    last_diag,
                );
            }
            return (
                fallback_no_capture,
                baseline_chars,
                None,
                uia_queries,
                last_diag,
            );
        }

        if !is_foreground() {
            if !saw_edit {
                return (
                    PostPasteWatchOutcome::UnfocusedNoEdit,
                    baseline_chars,
                    None,
                    uia_queries,
                    None,
                );
            }
            // Window lost focus without a baseline snapshot: avoid feeding partial/unrelated text.
            if let Some(edited) = captured_text {
                let chars = edited.chars().count();
                return (
                    PostPasteWatchOutcome::FlushedOnUnfocus,
                    baseline_chars,
                    Some(chars),
                    uia_queries,
                    last_diag.or_else(|| Some("window_lost_focus_before_debounce".to_string())),
                );
            }
            return (
                PostPasteWatchOutcome::UnfocusedBeforeCapture,
                baseline_chars,
                None,
                uia_queries,
                last_diag.or_else(|| Some("window_lost_focus_before_debounce".to_string())),
            );
        }

        let next_wait = if edit_dirty {
            timing
                .edit_debounce
                .saturating_sub(since_last_edit)
                .min(timing.wait_slice)
                .min(timing.max_duration.saturating_sub(total_elapsed))
                .max(Duration::from_millis(1))
        } else {
            timing
                .wait_slice
                .min(timing.idle_window.saturating_sub(idle_elapsed))
                .min(timing.max_duration.saturating_sub(total_elapsed))
                .max(Duration::from_millis(1))
        };

        let waited = wait_step(last_counters, next_wait);
        total_elapsed = total_elapsed.saturating_add(waited);
        idle_elapsed = idle_elapsed.saturating_add(waited);
        if edit_dirty {
            since_last_edit = since_last_edit.saturating_add(waited);
        }

        let cur = read_counters();
        let new_edit = cur.edit_seq != last_counters.edit_seq;
        let new_submit = cur.submit_seq != last_counters.submit_seq;
        let new_supersede = cur.supersede_seq != last_counters.supersede_seq;
        last_counters = cur;

        if new_supersede || !is_current() {
            continue;
        }

        if new_edit {
            saw_edit = true;
            edit_dirty = true;
            idle_elapsed = Duration::ZERO;
            since_last_edit = Duration::ZERO;
        }

        if new_submit {
            if !saw_edit {
                return (
                    PostPasteWatchOutcome::SubmittedNoEdit,
                    baseline_chars,
                    None,
                    uia_queries,
                    None,
                );
            }
            if !is_foreground() {
                return flush_captured(
                    captured_text,
                    PostPasteWatchOutcome::FlushedOnUnfocus,
                    PostPasteWatchOutcome::UnfocusedBeforeCapture,
                    uia_queries,
                    last_diag,
                    on_edit,
                );
            }
            if edit_dirty {
                uia_queries += 1;
                match read_once() {
                    LazyReadResult::Text(txt) => {
                        let txt_norm = normalize_newlines(&txt);
                        if !txt_norm.trim().is_empty() {
                            if txt_norm == pasted_norm {
                                return (
                                    PostPasteWatchOutcome::RevertedToBaseline,
                                    baseline_chars,
                                    None,
                                    uia_queries,
                                    None,
                                );
                            }
                            let chars = txt.chars().count();
                            on_edit(None, txt);
                            return (
                                PostPasteWatchOutcome::FlushedOnSubmitAfterEdit,
                                baseline_chars,
                                Some(chars),
                                uia_queries,
                                None,
                            );
                        }
                    }
                    LazyReadResult::Empty => {
                        return flush_captured(
                            captured_text,
                            PostPasteWatchOutcome::FlushedOnSubmitAfterEdit,
                            PostPasteWatchOutcome::SubmittedClearedAfterEdit,
                            uia_queries,
                            Some("submitted_cleared_before_capture".to_string()),
                            on_edit,
                        );
                    }
                    LazyReadResult::Unreadable(d) => {
                        last_diag = Some(d);
                    }
                }
            }
            return flush_captured(
                captured_text,
                PostPasteWatchOutcome::FlushedOnSubmitAfterEdit,
                PostPasteWatchOutcome::SubmittedClearedAfterEdit,
                uia_queries,
                last_diag,
                on_edit,
            );
        }

        if edit_dirty && since_last_edit >= timing.edit_debounce && is_foreground() && is_current() {
            edit_dirty = false;
            uia_queries += 1;
            match read_once() {
                LazyReadResult::Text(txt) => {
                    let txt_norm = normalize_newlines(&txt);
                    if txt_norm.trim().is_empty() {
                        return (
                            PostPasteWatchOutcome::SubmittedClearedAfterEdit,
                            baseline_chars,
                            None,
                            uia_queries,
                            Some("cleared_during_debounce".to_string()),
                        );
                    } else if txt_norm == pasted_norm {
                        captured_text = None;
                    } else {
                        captured_text = Some(txt);
                        last_diag = None;
                    }
                }
                LazyReadResult::Empty => {
                    return flush_captured(
                        captured_text,
                        PostPasteWatchOutcome::FlushedOnSubmitEmpty,
                        PostPasteWatchOutcome::SubmittedClearedAfterEdit,
                        uia_queries,
                        Some("empty_on_debounce".to_string()),
                        on_edit,
                    );
                }
                LazyReadResult::Unreadable(d) => {
                    last_diag = Some(d);
                }
            }
        }
    }

    if !saw_edit {
        return (
            PostPasteWatchOutcome::IdleNoEdit,
            baseline_chars,
            None,
            uia_queries,
            None,
        );
    }

    if edit_dirty && is_foreground() && is_current() {
        uia_queries += 1;
        match read_once() {
            LazyReadResult::Text(txt) => {
                let txt_norm = normalize_newlines(&txt);
                if txt_norm == pasted_norm {
                    captured_text = None;
                } else if !txt_norm.trim().is_empty() {
                    captured_text = Some(txt);
                }
            }
            LazyReadResult::Empty => {}
            LazyReadResult::Unreadable(d) => {
                last_diag = Some(d);
            }
        }
    }

    if let Some(edited) = captured_text {
        let chars = edited.chars().count();
        on_edit(None, edited);
        let outcome = if total_elapsed >= timing.max_duration {
            PostPasteWatchOutcome::FlushedOnTimeout
        } else {
            PostPasteWatchOutcome::FlushedOnEditDebounce
        };
        (outcome, baseline_chars, Some(chars), uia_queries, last_diag)
    } else if last_diag.is_some() {
        (
            PostPasteWatchOutcome::UiaControlNotReadable,
            baseline_chars,
            None,
            uia_queries,
            last_diag,
        )
    } else {
        (
            PostPasteWatchOutcome::RevertedToBaseline,
            baseline_chars,
            None,
            uia_queries,
            None,
        )
    }
}

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "windows")]
pub use windows::*;

#[cfg(not(target_os = "windows"))]
pub fn attach_input_desktop() {}

#[cfg(not(target_os = "windows"))]
pub fn transfer_foreground_focus(_target_hwnd: isize) {}

#[cfg(not(target_os = "windows"))]
pub fn should_use_direct_typing(_text: &str) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn inject_text_with_target(text: &str, _target_hwnd: isize) -> Result<(), String> {
    inject_text(text)
}

#[cfg(not(target_os = "windows"))]
pub fn inject_text(_text: &str) -> Result<(), String> {
    Err("Text injection not yet implemented on non-Windows platforms".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn copy_text_to_clipboard(_text: &str) -> Result<(), String> {
    Err("Clipboard copy is not implemented on non-Windows platforms".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn inject_clipboard(_text: &str) -> Result<(), String> {
    Err("Clipboard injection not yet implemented on non-Windows platforms".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn inject_type(_text: &str) -> Result<(), String> {
    Err("Direct typing not yet implemented on non-Windows platforms".to_string())
}

/// Supported backend for observing post-paste edits in a focused input control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostPasteControlBackend {
    Win32GetText,
    UiAutomation,
}

/// Returns true when a Win32 class name represents a classic text control
/// whose contents can be read in microseconds via `WM_GETTEXT` without enabling
/// Chromium/UIA accessibility trees.
pub fn is_supported_win32_edit_class(class_name: &str) -> bool {
    let lower = class_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "edit" | "richedit" | "richedit20w" | "richedit20a" | "richedit50w" | "scintilla"
    )
}

/// Returns true when a Win32 class name represents a Chromium/Electron, browser,
/// Direct2D RichEdit (Windows 11 Notepad), or WinUI/XAML surface observed via
/// lazy edit-triggered UI Automation (zero upfront probe, zero polling).
pub fn is_supported_uia_edit_class(class_name: &str) -> bool {
    let lower = class_name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "chrome_renderwidgethosthwnd"
            | "chrome_widgetwin_1"
            | "chrome_widgetwin_0"
            | "intermediate d3d window"
            | "richeditd2dpt"
            | "mozillawindowclass"
            | "windows.ui.input.inputsite.windowclass"
            | "windows.ui.core.corewindow"
            | "windows.ui.composition.desktopwindowcontentbridge"
    )
}

/// Classifies a focused Win32 control class into its post-paste observer backend,
/// or `None` when the window class is intentionally skipped (e.g., terminals, shell).
pub fn classify_post_paste_control(class_name: &str) -> Option<PostPasteControlBackend> {
    if is_supported_win32_edit_class(class_name) {
        Some(PostPasteControlBackend::Win32GetText)
    } else if is_supported_uia_edit_class(class_name) {
        Some(PostPasteControlBackend::UiAutomation)
    } else {
        None
    }
}

#[cfg(not(target_os = "windows"))]
pub fn send_ctrl_v() -> Result<(), String> {
    Err("Send Ctrl+V not yet implemented on non-Windows platforms".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn spawn_post_paste_observer<F>(
    target_hwnd: isize,
    pasted_text: String,
    is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    on_edit: F,
) -> PostPasteObserverStatus
where
    F: FnOnce(Option<String>, String) + Send + 'static,
{
    spawn_post_paste_observer_with_outcome(target_hwnd, pasted_text, is_current, move |base, edited, report| {
        if let Some(edited) = edited {
            on_edit(base, edited);
        }
        let _ = report;
    })
}

#[cfg(not(target_os = "windows"))]
pub fn spawn_post_paste_observer_with_outcome<F>(
    _target_hwnd: isize,
    _pasted_text: String,
    _is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    _on_finish: F,
) -> PostPasteObserverStatus
where
    F: FnOnce(Option<String>, Option<String>, ObserverSessionReport) + Send + 'static,
{
    // No-op on non-Windows targets (zero background activity / zero AT-SPI2 dependency).
    PostPasteObserverStatus::SkippedDisabled
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockSentOp {
        Type(String),
        Paste(PasteChord),
    }

    struct MockCrossPlatformHost {
        backup: RefCell<Result<ClipboardBackup, String>>,
        clipboard_text: RefCell<Option<String>>,
        seq: RefCell<u32>,
        target_class: Option<String>,
        ops: RefCell<Vec<MockSentOp>>,
        restored: RefCell<Option<ClipboardBackup>>,
    }

    impl MockCrossPlatformHost {
        fn new(backup: Result<ClipboardBackup, String>, target_class: Option<&str>) -> Self {
            Self {
                backup: RefCell::new(backup),
                clipboard_text: RefCell::new(None),
                seq: RefCell::new(1),
                target_class: target_class.map(str::to_string),
                ops: RefCell::new(Vec::new()),
                restored: RefCell::new(None),
            }
        }
    }

    impl InjectHost for MockCrossPlatformHost {
        fn snapshot_clipboard(&self) -> Result<ClipboardBackup, String> {
            self.backup.borrow().clone()
        }

        fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String> {
            *self.clipboard_text.borrow_mut() = Some(text.to_string());
            let mut s = self.seq.borrow_mut();
            *s += 1;
            Ok(*s)
        }

        fn clipboard_sequence(&self) -> u32 {
            *self.seq.borrow()
        }

        fn restore_clipboard_if_unchanged(
            &self,
            expected_seq: u32,
            payload: &str,
            backup: &ClipboardBackup,
        ) {
            if self.clipboard_sequence() != expected_seq {
                return;
            }
            if self.clipboard_text.borrow().as_deref() == Some(payload) {
                *self.restored.borrow_mut() = Some(backup.clone());
                *self.seq.borrow_mut() += 1;
            }
        }

        fn paste_chord_for_target(&self) -> PasteChord {
            paste_chord_for_class(self.target_class.as_deref())
        }

        fn send_paste(&self, chord: PasteChord) -> Result<(), String> {
            self.ops.borrow_mut().push(MockSentOp::Paste(chord));
            Ok(())
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            self.ops.borrow_mut().push(MockSentOp::Type(text.to_string()));
            Ok(())
        }

        fn settle_clipboard(&self) {}

        fn schedule_restore(&self, expected_seq: u32, payload: String, backup: ClipboardBackup) {
            self.restore_clipboard_if_unchanged(expected_seq, &payload, &backup);
        }
    }

    #[test]
    fn multi_format_clipboard_backup_routes_atomic_paste_for_images_and_terminals() {
        let screenshot_backup = ClipboardBackup::Formats(vec![
            SavedClipboardFormat {
                format_id: 8,
                format_name: None,
                data: vec![0xDE, 0xAD, 0xBE, 0xEF],
            },
            SavedClipboardFormat {
                format_id: 0xC100,
                format_name: Some("PNG".to_string()),
                data: vec![137, 80, 78, 71],
            },
        ]);

        // Image on clipboard in Chrome: must paste atomically with CtrlV and restore image formats!
        let chrome_host = MockCrossPlatformHost::new(
            Ok(screenshot_backup.clone()),
            Some("Chrome_WidgetWin_1"),
        );
        inject_text_with_host("Open Chrome tab.", &chrome_host, true).unwrap();
        assert_eq!(
            chrome_host.ops.borrow().as_slice(),
            &[MockSentOp::Paste(PasteChord::CtrlV)]
        );
        assert_eq!(chrome_host.restored.borrow().as_ref(), Some(&screenshot_backup));

        // Terminal window: must use CtrlShiftV!
        let term_host = MockCrossPlatformHost::new(
            Ok(ClipboardBackup::Empty),
            Some("CASCADIA_HOSTING_WINDOW_CLASS"),
        );
        inject_text_with_host("cargo test", &term_host, true).unwrap();
        assert_eq!(
            term_host.ops.borrow().as_slice(),
            &[MockSentOp::Paste(PasteChord::CtrlShiftV)]
        );

        // Unrecoverable clipboard (> cap or delayed render error): falls back to type_text cleanly.
        let unrecoverable = MockCrossPlatformHost::new(
            Err("oversized clipboard".to_string()),
            Some("Chrome_WidgetWin_1"),
        );
        inject_text_with_host("fallback phrase", &unrecoverable, true).unwrap();
        assert_eq!(
            unrecoverable.ops.borrow().as_slice(),
            &[MockSentOp::Type("fallback phrase".to_string())]
        );
    }

    #[test]
    fn lazy_observer_runs_zero_uia_on_unedited_superseded_submitted_and_unfocused() {
        let timing = LazyWatchTiming {
            wait_slice: Duration::from_secs(3),
            idle_window: Duration::from_secs(12),
            edit_debounce: Duration::from_millis(750),
            max_duration: Duration::from_secs(30),
        };

        // 1. Unedited idle -> 0 UIA reads!
        let reads = Cell::new(0usize);
        let out = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || true,
            || ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
            |_, d| d,
            || {
                reads.set(reads.get() + 1);
                LazyReadResult::Text("should never run".to_string())
            },
            |_, _| panic!("must not emit"),
        );
        assert_eq!(out.0, PostPasteWatchOutcome::IdleNoEdit);
        assert_eq!(out.3, 0);
        assert_eq!(reads.get(), 0);

        // 2. Immediate next dictation supersedes -> 0 UIA reads!
        let sup_calls = Cell::new(0usize);
        let out_sup = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || {
                let c = sup_calls.get();
                sup_calls.set(c + 1);
                c < 2
            },
            || true,
            || ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
            |_, d| d,
            || LazyReadResult::Text("never".to_string()),
            |_, _| panic!("must not emit"),
        );
        assert_eq!(out_sup.0, PostPasteWatchOutcome::SupersededNoEdit);
        assert_eq!(out_sup.3, 0);

        // 3. User hits Enter immediately without editing -> 0 UIA reads!
        let sub_step = Cell::new(0usize);
        let out_sub = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || true,
            || {
                let s = sub_step.get();
                sub_step.set(s + 1);
                ObserverCounters {
                    edit_seq: 1,
                    submit_seq: if s == 0 { 1 } else { 2 },
                    supersede_seq: 1,
                }
            },
            |_, d| d,
            || LazyReadResult::Text("never".to_string()),
            |_, _| panic!("must not emit"),
        );
        assert_eq!(out_sub.0, PostPasteWatchOutcome::SubmittedNoEdit);
        assert_eq!(out_sub.3, 0);

        // 4. User switches windows without editing -> 0 UIA reads!
        let fg_calls = Cell::new(0usize);
        let out_unfocus = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || {
                let c = fg_calls.get();
                fg_calls.set(c + 1);
                c == 0
            },
            || ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
            |_, d| d,
            || LazyReadResult::Text("never".to_string()),
            |_, _| panic!("must not emit"),
        );
        assert_eq!(out_unfocus.0, PostPasteWatchOutcome::UnfocusedNoEdit);
        assert_eq!(out_unfocus.3, 0);
    }

    #[test]
    fn lazy_observer_captures_debounced_edit_multi_edit_submit_after_edit_and_revert() {
        let timing = LazyWatchTiming {
            wait_slice: Duration::from_secs(3),
            idle_window: Duration::from_secs(12),
            edit_debounce: Duration::from_millis(750),
            max_duration: Duration::from_secs(30),
        };

        // Case A: User fixes typo -> pauses 750ms -> single batched read catches it ->
        // then presses Enter (which clears box), so earlier capture still flushes cleanly!
        let step_a = Cell::new(0usize);
        let reads_a = Cell::new(0usize);
        let cap_a = Rc::new(RefCell::new(None));
        let cap_a_c = Rc::clone(&cap_a);
        let out_a = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || true,
            || {
                let s = step_a.get();
                step_a.set(s + 1);
                match s {
                    0 => ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
                    1 => ObserverCounters { edit_seq: 2, submit_seq: 1, supersede_seq: 1 }, // edit started
                    2 => ObserverCounters { edit_seq: 2, submit_seq: 1, supersede_seq: 1 }, // debounce elapsed
                    _ => ObserverCounters { edit_seq: 2, submit_seq: 2, supersede_seq: 1 }, // Enter pressed later!
                }
            },
            |_, d| d,
            || {
                reads_a.set(reads_a.get() + 1);
                LazyReadResult::Text("Deploy to Sotto.".to_string())
            },
            move |b, e| *cap_a_c.borrow_mut() = Some((b, e)),
        );
        assert_eq!(out_a.0, PostPasteWatchOutcome::FlushedOnSubmitAfterEdit);
        assert_eq!(reads_a.get(), 1, "must make only 1 batched read after edit debounce");
        assert_eq!(*cap_a.borrow(), Some((None, "Deploy to Sotto.".to_string())));

        // Case B: User fixes typo AND immediately slams Enter before 750ms debounce,
        // and target chat app clears box to "" before one-shot read -> explicit SubmittedClearedAfterEdit!
        let step_b = Cell::new(0usize);
        let out_b = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || true,
            || {
                let s = step_b.get();
                step_b.set(s + 1);
                match s {
                    0 => ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
                    1 => ObserverCounters { edit_seq: 2, submit_seq: 2, supersede_seq: 1 }, // edit + immediate Enter
                    _ => ObserverCounters { edit_seq: 2, submit_seq: 2, supersede_seq: 1 },
                }
            },
            |_, d| d,
            || LazyReadResult::Empty,
            |_, _| panic!("cleared box must not emit edit"),
        );
        assert_eq!(out_b.0, PostPasteWatchOutcome::SubmittedClearedAfterEdit);
        assert_eq!(out_b.3, 1);

        // Case C: User edits and then reverts back to pasted text -> RevertedToBaseline!
        let step_c = Cell::new(0usize);
        let out_c = run_lazy_edit_observer_loop(
            "Deploy to Sato.",
            timing,
            || true,
            || true,
            || {
                let s = step_c.get();
                step_c.set(s + 1);
                match s {
                    0 => ObserverCounters { edit_seq: 1, submit_seq: 1, supersede_seq: 1 },
                    1 => ObserverCounters { edit_seq: 2, submit_seq: 1, supersede_seq: 1 },
                    _ => ObserverCounters { edit_seq: 3, submit_seq: 1, supersede_seq: 1 },
                }
            },
            |_, d| d,
            || LazyReadResult::Text("Deploy to Sato.".to_string()),
            |_, _| panic!("reverted edit must not emit"),
        );
        assert_eq!(out_c.0, PostPasteWatchOutcome::RevertedToBaseline);
    }

    #[test]
    fn test_terminal_paste_chord_mapping() {
        assert_eq!(paste_chord_for_class(Some("ConsoleWindowClass")), PasteChord::CtrlShiftV);
        assert_eq!(
            paste_chord_for_class(Some("CASCADIA_HOSTING_WINDOW_CLASS")),
            PasteChord::CtrlShiftV
        );
        assert_eq!(paste_chord_for_class(Some("Chrome_WidgetWin_1")), PasteChord::CtrlV);
        assert_eq!(paste_chord_for_class(None), PasteChord::CtrlV);
    }
}
