// desktop/src/inject/mod.rs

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

#[cfg(not(target_os = "windows"))]
pub fn send_ctrl_v() -> Result<(), String> {
    Err("Send Ctrl+V not yet implemented on non-Windows platforms".to_string())
}

#[cfg(not(target_os = "windows"))]
pub fn spawn_post_paste_observer<F>(
    _target_hwnd: isize,
    _pasted_text: String,
    _is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    _on_edit: F,
) where
    F: FnOnce(Option<String>, String) + Send + 'static,
{
    // No-op on non-Windows targets (zero background activity / zero AT-SPI2 dependency).
}
