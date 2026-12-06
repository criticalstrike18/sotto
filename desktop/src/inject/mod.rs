// desktop/src/inject/mod.rs

/// Outcome of attempting to attach a bounded post-paste Win32 observer right after injection.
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
    RevertedToBaseline,
    FlushedOnIdleWindow,
    FlushedOnSubmitEmpty,
    FlushedOnUnfocus,
    FlushedOnElementLost,
    FlushedOnSuperseded,
    FlushedOnTimeout,
}

impl PostPasteWatchOutcome {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::UiaBaselineNotFound => "uia_baseline_not_found",
            Self::IdleNoEdit => "idle_no_edit",
            Self::RevertedToBaseline => "reverted_to_baseline",
            Self::FlushedOnIdleWindow => "flushed_on_idle_window",
            Self::FlushedOnSubmitEmpty => "flushed_on_submit_empty",
            Self::FlushedOnUnfocus => "flushed_on_unfocus",
            Self::FlushedOnElementLost => "flushed_on_element_lost",
            Self::FlushedOnSuperseded => "flushed_on_superseded",
            Self::FlushedOnTimeout => "flushed_on_timeout",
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
    pub uia_diag: Option<String>,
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
/// Direct2D RichEdit (Windows 11 Notepad), or WinUI/XAML surface whose focused text
/// input can be observed via focused-element UI Automation without tree walks.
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
