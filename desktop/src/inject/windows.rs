// desktop/src/inject/windows.rs

use std::thread;
use std::time::Duration;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetLastInputInfo, SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, LASTINPUTINFO, VK_CONTROL, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, IsIconic,
    IsWindow, SendMessageTimeoutW, SetForegroundWindow, ShowWindow, GUITHREADINFO,
    SMTO_ABORTIFHUNG, SW_RESTORE, WM_GETTEXT, WM_GETTEXTLENGTH,
};

#[link(name = "user32")]
extern "system" {
    fn OpenInputDesktop(dw_flags: u32, f_inherit: i32, dw_desired_access: u32) -> isize;
    fn SetThreadDesktop(h_desktop: isize) -> i32;
    fn CloseDesktop(h_desktop: isize) -> i32;
    fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: i32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn GlobalSize(h_mem: *mut std::ffi::c_void) -> usize;
}

const CF_UNICODETEXT: u32 = 13;

/// Ensures the calling thread is attached to the active user input desktop.
/// On Windows, background threads (Tokio workers, spawned threads, CLI subshells)
/// may run on a secondary desktop context where SendInput is blocked with
/// ERROR_ACCESS_DENIED (5). Attaching to OpenInputDesktop grants interactive input rights.
pub fn attach_input_desktop() {
    struct DesktopHandle(isize);

    impl Drop for DesktopHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CloseDesktop(self.0);
                }
            }
        }
    }

    thread_local! {
        static CURRENT_DESK: std::cell::RefCell<DesktopHandle> =
            const { std::cell::RefCell::new(DesktopHandle(0)) };
    }

    CURRENT_DESK.with(|cell| {
        let mut handle = cell.borrow_mut();
        if handle.0 == 0 {
            unsafe {
                let desk = OpenInputDesktop(0, 0, 0x01FF); // GENERIC_ALL
                if desk != 0 {
                    let ok = SetThreadDesktop(desk);
                    if ok != 0 {
                        handle.0 = desk;
                    } else {
                        CloseDesktop(desk);
                    }
                }
            }
        }
    });
}

struct ThreadInputGuard {
    attached: bool,
    current_tid: u32,
    target_tid: u32,
}

impl Drop for ThreadInputGuard {
    fn drop(&mut self) {
        if self.attached {
            unsafe {
                AttachThreadInput(self.current_tid, self.target_tid, 0);
            }
        }
    }
}

/// Transmits foreground focus to the target window using AttachThreadInput,
/// bypassing Windows Foreground Lock Timeout (which causes orange flashing taskbars).
pub fn transfer_foreground_focus(target_hwnd: isize) {
    if target_hwnd == 0 {
        return;
    }
    unsafe {
        if IsWindow(target_hwnd as _) == 0 {
            return;
        }
        let current_hwnd = GetForegroundWindow();
        if current_hwnd as isize == target_hwnd {
            return;
        }

        let current_tid = GetCurrentThreadId();
        let mut target_pid: u32 = 0;
        let target_tid = GetWindowThreadProcessId(target_hwnd as _, &mut target_pid);

        let attached = if target_tid != 0 && target_tid != current_tid {
            AttachThreadInput(current_tid, target_tid, 1) != 0
        } else {
            false
        };

        let _guard = ThreadInputGuard {
            attached,
            current_tid,
            target_tid,
        };

        if IsIconic(target_hwnd as _) != 0 {
            ShowWindow(target_hwnd as _, SW_RESTORE);
        }
        SetForegroundWindow(target_hwnd as _);
        SetFocus(target_hwnd as _);

        thread::sleep(Duration::from_millis(50));
    }
}

/// Determines whether text should use direct keystroke typing vs clipboard paste.
/// Returns true if length < 80 characters AND contains no newline characters.
pub fn should_use_direct_typing(text: &str) -> bool {
    let char_count = text.chars().count();
    let has_newlines = text.contains('\n') || text.contains('\r');
    char_count < 80 && !has_newlines
}

/// Hardware abstraction over OS clipboard + SendInput so hybrid routing and
/// clipboard-restoration logic can be tested deterministically in memory.
trait InjectHost {
    /// Returns `Ok(Some(prev))` when text was on the clipboard, `Ok(None)` when
    /// empty, or `Err` when non-text clipboard content (e.g., image/files) must be preserved.
    fn snapshot_clipboard_text(&self) -> Result<Option<String>, String>;
    fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String>;
    fn clipboard_sequence(&self) -> u32;
    fn restore_clipboard_text_if_unchanged(&self, expected_seq: u32, payload: &str, prev: &str);
    fn send_ctrl_v(&self) -> Result<(), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn settle_clipboard(&self) {
        thread::sleep(Duration::from_millis(40));
    }
}

struct Win32InjectHost;

fn open_win32_clipboard_with_retry(attempts: usize, delay_ms: u64) -> bool {
    for _ in 0..attempts {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return true;
        }
        thread::sleep(Duration::from_millis(delay_ms));
    }
    false
}

impl InjectHost for Win32InjectHost {
    fn snapshot_clipboard_text(&self) -> Result<Option<String>, String> {
        if !open_win32_clipboard_with_retry(10, 10) {
            return Err("Unable to open Windows clipboard".to_string());
        }
        let previous_text = unsafe { get_clipboard_unicode_text() };
        let non_text = previous_text.is_none() && unsafe { CountClipboardFormats() } > 0;
        unsafe {
            CloseClipboard();
        }
        if non_text {
            return Err(
                "Clipboard contains non-text data (image/file); preserving clipboard and falling back to typing"
                    .to_string(),
            );
        }
        Ok(previous_text)
    }

    fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String> {
        if !open_win32_clipboard_with_retry(10, 10) {
            return Err("Unable to open Windows clipboard".to_string());
        }
        unsafe {
            EmptyClipboard();
        }
        let write_res = unsafe { set_clipboard_unicode_text(text) };
        if write_res.is_ok() {
            unsafe {
                write_clipboard_exclusion_flags();
            }
        }
        unsafe {
            CloseClipboard();
        }
        write_res?;
        Ok(unsafe { GetClipboardSequenceNumber() })
    }

    fn clipboard_sequence(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    fn restore_clipboard_text_if_unchanged(&self, expected_seq: u32, payload: &str, prev: &str) {
        if self.clipboard_sequence() != expected_seq {
            return;
        }
        if open_win32_clipboard_with_retry(5, 15) {
            let current_text = unsafe { get_clipboard_unicode_text() };
            if current_text.as_deref() == Some(payload) {
                unsafe {
                    EmptyClipboard();
                    let _ = set_clipboard_unicode_text(prev);
                }
            }
            unsafe {
                CloseClipboard();
            }
        }
    }

    fn send_ctrl_v(&self) -> Result<(), String> {
        send_ctrl_v()
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        inject_type(text)
    }
}

fn inject_text_with_host(text: &str, host: &dyn InjectHost, spawn_restore: bool) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    // Hybrid Injection Strategy:
    // For short text (< 80 chars) without newlines, directly simulate keyboard typing.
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

fn inject_clipboard_with_host(
    text: &str,
    host: &dyn InjectHost,
    spawn_restore: bool,
) -> Result<(), String> {
    let previous_text = host.snapshot_clipboard_text()?;
    let seq_at_inject = host.write_clipboard_text_with_exclusions(text)?;

    host.settle_clipboard();
    host.send_ctrl_v()?;

    if spawn_restore {
        if let Some(prev) = previous_text {
            let payload = text.to_string();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(800));
                Win32InjectHost.restore_clipboard_text_if_unchanged(seq_at_inject, &payload, &prev);
            });
        }
    }

    Ok(())
}

/// Injects text into a specific target window, restoring foreground focus to that window first.
pub fn inject_text_with_target(text: &str, target_hwnd: isize) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }

    attach_input_desktop();

    // If a target window was recorded, ensure it is brought to foreground before sending keystrokes
    if target_hwnd != 0 {
        transfer_foreground_focus(target_hwnd);
    }

    inject_text_with_host(text, &Win32InjectHost, true)
}

/// High-performance text injection into the active focused window.
pub fn inject_text(text: &str) -> Result<(), String> {
    inject_text_with_target(text, 0)
}

const MAX_OBSERVER_TEXT_CHARS: usize = 16_384;
const OBSERVER_POLL_INTERVAL: Duration = Duration::from_millis(800);
const OBSERVER_IDLE_WINDOW: Duration = Duration::from_secs(12);
const OBSERVER_MAX_DURATION: Duration = Duration::from_secs(60);
const UIA_SETTLE_DELAYS_MS: &[u64] = &[0, 120, 250];
const UIA_MAX_ANCESTOR_HOPS: usize = 4;

fn last_input_tick_ms() -> Option<u32> {
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut lii) } != 0 {
        Some(lii.dwTime)
    } else {
        None
    }
}

fn normalize_observer_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn text_contains_normalized(haystack: &str, needle: &str) -> bool {
    let norm_needle = normalize_observer_newlines(needle);
    let trimmed = norm_needle.trim();
    !trimmed.is_empty() && normalize_observer_newlines(haystack).contains(trimmed)
}

fn is_foreground_hwnd(target_hwnd: isize) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        !fg.is_null() && (target_hwnd == 0 || (fg as isize) == target_hwnd)
    }
}

fn read_window_class_name(hwnd: *mut std::ffi::c_void) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }
    let mut class_buf = [0u16; 64];
    let class_len = unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
    if class_len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&class_buf[..class_len as usize]))
}

fn read_win32_edit_text(focus_hwnd: *mut std::ffi::c_void) -> Option<String> {
    unsafe {
        let mut text_len: usize = 0;
        if SendMessageTimeoutW(
            focus_hwnd,
            WM_GETTEXTLENGTH,
            0,
            0,
            SMTO_ABORTIFHUNG,
            60,
            &mut text_len,
        ) == 0
            || text_len > MAX_OBSERVER_TEXT_CHARS
        {
            return None;
        }
        if text_len == 0 {
            return Some(String::new());
        }

        let mut buf = vec![0u16; text_len + 1];
        let mut copied: usize = 0;
        if SendMessageTimeoutW(
            focus_hwnd,
            WM_GETTEXT,
            buf.len(),
            buf.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG,
            80,
            &mut copied,
        ) == 0
        {
            return None;
        }
        let end = copied.min(buf.len().saturating_sub(1));
        Some(normalize_observer_newlines(&String::from_utf16_lossy(&buf[..end])))
    }
}

fn probe_win32_focused_text(
    target_hwnd: isize,
    expected_focus_hwnd: Option<isize>,
) -> Result<(isize, String, String), super::PostPasteObserverStatus> {
    use super::PostPasteObserverStatus;
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        }
        if target_hwnd != 0 && (fg as isize) != target_hwnd {
            return Err(PostPasteObserverStatus::SkippedFocusMismatch);
        }
        let mut pid: u32 = 0;
        let tid = GetWindowThreadProcessId(fg, &mut pid);
        if tid == 0 {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gti) == 0 || gti.hwndFocus.is_null() {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        }
        let focus_hwnd = gti.hwndFocus;
        if let Some(expected) = expected_focus_hwnd {
            if (focus_hwnd as isize) != expected {
                return Err(PostPasteObserverStatus::SkippedFocusMismatch);
            }
        }
        let class_name = read_window_class_name(focus_hwnd)
            .ok_or(PostPasteObserverStatus::SkippedNoForegroundOrFocus)?;
        if !super::is_supported_win32_edit_class(&class_name) {
            return Err(PostPasteObserverStatus::SkippedUnsupportedControl {
                control_class: class_name,
            });
        }
        let text = read_win32_edit_text(focus_hwnd)
            .ok_or(PostPasteObserverStatus::SkippedNotEchoed)?;
        Ok((focus_hwnd as isize, text, class_name))
    }
}

enum ObserverTarget {
    Win32Edit {
        focus_hwnd: isize,
        control_class: String,
        baseline: String,
    },
    UiAutomation {
        control_class: String,
    },
}

fn resolve_observer_target(
    target_hwnd: isize,
    needle: &str,
) -> Result<ObserverTarget, super::PostPasteObserverStatus> {
    use super::{classify_post_paste_control, is_supported_uia_edit_class, PostPasteControlBackend, PostPasteObserverStatus};
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        }
        if target_hwnd != 0 && (fg as isize) != target_hwnd {
            return Err(PostPasteObserverStatus::SkippedFocusMismatch);
        }
        let mut pid: u32 = 0;
        let tid = GetWindowThreadProcessId(fg, &mut pid);
        if tid == 0 {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let gti_ok = GetGUIThreadInfo(tid, &mut gti) != 0;
        let focus_hwnd = if gti_ok && !gti.hwndFocus.is_null() {
            gti.hwndFocus
        } else if let Some(fg_class) = read_window_class_name(fg).filter(|c| is_supported_uia_edit_class(c)) {
            return Ok(ObserverTarget::UiAutomation {
                control_class: fg_class,
            });
        } else {
            return Err(PostPasteObserverStatus::SkippedNoForegroundOrFocus);
        };

        let class_name = read_window_class_name(focus_hwnd)
            .ok_or(PostPasteObserverStatus::SkippedNoForegroundOrFocus)?;

        match classify_post_paste_control(&class_name) {
            Some(PostPasteControlBackend::Win32GetText) => {
                let baseline = read_win32_edit_text(focus_hwnd)
                    .filter(|t| text_contains_normalized(t, needle))
                    .ok_or(PostPasteObserverStatus::SkippedNotEchoed)?;
                Ok(ObserverTarget::Win32Edit {
                    focus_hwnd: focus_hwnd as isize,
                    control_class: class_name,
                    baseline,
                })
            }
            Some(PostPasteControlBackend::UiAutomation) => Ok(ObserverTarget::UiAutomation {
                control_class: class_name,
            }),
            None => Err(PostPasteObserverStatus::SkippedUnsupportedControl {
                control_class: class_name,
            }),
        }
    }
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init_mta() -> Option<Self> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        const RPC_E_CHANGED_MODE_HR: i32 = 0x8001_0106u32 as i32;
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self { should_uninit: true })
        } else if hr.0 == RPC_E_CHANGED_MODE_HR {
            Some(Self { should_uninit: false })
        } else {
            None
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

fn uia_is_password(node: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> bool {
    unsafe { node.CurrentIsPassword() }
        .map(|b| b.as_bool())
        .unwrap_or(false)
}

fn uia_read_node_text(
    node: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    control_class: &str,
) -> Option<String> {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTextPattern, IUIAutomationValuePattern, UIA_ComboBoxControlTypeId,
        UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_TextPatternId, UIA_ValuePatternId,
    };

    if uia_is_password(node) {
        return None;
    }

    let ctype = unsafe { node.CurrentControlType() }.ok()?;
    let mut saw_writable_value = false;
    let mut value_text: Option<String> = None;

    if let Ok(unk) = unsafe { node.GetCurrentPattern(UIA_ValuePatternId) } {
        if let Ok(vp) = unk.cast::<IUIAutomationValuePattern>() {
            if unsafe { vp.CurrentIsReadOnly() }
                .map(|b| b.as_bool())
                .unwrap_or(false)
            {
                return None;
            }
            saw_writable_value = true;
            if let Ok(val) = unsafe { vp.CurrentValue() } {
                let text = normalize_observer_newlines(&val.to_string());
                if text.chars().count() > MAX_OBSERVER_TEXT_CHARS {
                    return None;
                }
                if !text.is_empty() {
                    value_text = Some(text);
                }
            }
        }
    }

    let is_eligible_type = ctype == UIA_EditControlTypeId
        || ctype == UIA_ComboBoxControlTypeId
        || (ctype == UIA_DocumentControlTypeId
            && (saw_writable_value || control_class.eq_ignore_ascii_case("RichEditD2DPT")));
    if !is_eligible_type {
        return None;
    }

    if let Some(text) = value_text {
        return Some(text);
    }

    if let Ok(unk) = unsafe { node.GetCurrentPattern(UIA_TextPatternId) } {
        if let Ok(tp) = unk.cast::<IUIAutomationTextPattern>() {
            if let Ok(range) = unsafe { tp.DocumentRange() } {
                if let Ok(bstr) = unsafe { range.GetText((MAX_OBSERVER_TEXT_CHARS + 1) as i32) } {
                    let text = normalize_observer_newlines(&bstr.to_string());
                    if text.chars().count() <= MAX_OBSERVER_TEXT_CHARS {
                        return Some(text);
                    }
                    return None;
                }
            }
        }
    }

    if saw_writable_value {
        Some(String::new())
    } else {
        None
    }
}

fn read_focused_uia_baseline(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    walker: Option<&windows::Win32::UI::Accessibility::IUIAutomationTreeWalker>,
    target_hwnd: isize,
    control_class: &str,
    needle: &str,
) -> Option<(windows::Win32::UI::Accessibility::IUIAutomationElement, String)> {
    if !is_foreground_hwnd(target_hwnd) {
        return None;
    }
    let focused = unsafe { uia.GetFocusedElement() }.ok()?;
    let mut cur = Some(focused);

    for _ in 0..=UIA_MAX_ANCESTOR_HOPS {
        let Some(node) = cur else {
            break;
        };
        if uia_is_password(&node) {
            return None;
        }
        if let Some(text) = uia_read_node_text(&node, control_class) {
            if text_contains_normalized(&text, needle) {
                return Some((node, text));
            }
        }
        cur = walker.and_then(|w| unsafe { w.GetParentElement(&node) }.ok());
    }
    None
}

fn read_uia_anchor_text(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    walker: Option<&windows::Win32::UI::Accessibility::IUIAutomationTreeWalker>,
    anchor: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    target_hwnd: isize,
    control_class: &str,
) -> Option<String> {
    if !is_foreground_hwnd(target_hwnd) {
        return None;
    }
    let focused = unsafe { uia.GetFocusedElement() }.ok()?;
    if uia_is_password(&focused) {
        return None;
    }

    let mut cur = Some(focused);
    let mut still_in_anchor = false;
    for _ in 0..=UIA_MAX_ANCESTOR_HOPS {
        let Some(node) = cur else {
            break;
        };
        if unsafe { uia.CompareElements(anchor, &node) }
            .map(|b| b.as_bool())
            .unwrap_or(false)
        {
            still_in_anchor = true;
            break;
        }
        cur = walker.and_then(|w| unsafe { w.GetParentElement(&node) }.ok());
    }
    if !still_in_anchor {
        return None;
    }
    uia_read_node_text(anchor, control_class)
}

#[derive(Debug, Clone, Copy)]
struct WatchTiming {
    poll_interval: Duration,
    idle_window: Duration,
    max_duration: Duration,
}

impl Default for WatchTiming {
    fn default() -> Self {
        Self {
            poll_interval: OBSERVER_POLL_INTERVAL,
            idle_window: OBSERVER_IDLE_WINDOW,
            max_duration: OBSERVER_MAX_DURATION,
        }
    }
}

fn run_post_paste_watch_loop<FCheck, FFg, FInput, FPoll, FSleep, FEdit>(
    baseline: String,
    timing: WatchTiming,
    is_current: FCheck,
    is_foreground: FFg,
    mut input_tick: FInput,
    mut poll_text: FPoll,
    mut sleep_fn: FSleep,
    on_edit: FEdit,
) where
    FCheck: Fn() -> bool,
    FFg: Fn() -> bool,
    FInput: FnMut() -> Option<u32>,
    FPoll: FnMut() -> Option<String>,
    FSleep: FnMut(Duration),
    FEdit: FnOnce(Option<String>, String),
{
    let mut last_observed = baseline.clone();
    let mut last_input = input_tick();
    let mut recheck_next_tick = false;
    let mut idle_elapsed = Duration::ZERO;
    let mut total_elapsed = Duration::ZERO;

    while total_elapsed < timing.max_duration && idle_elapsed < timing.idle_window {
        sleep_fn(timing.poll_interval);
        total_elapsed = total_elapsed.saturating_add(timing.poll_interval);
        idle_elapsed = idle_elapsed.saturating_add(timing.poll_interval);

        if !is_current() || !is_foreground() {
            if last_observed != baseline {
                on_edit(Some(baseline), last_observed);
            }
            return;
        }

        let cur_input = input_tick();
        let input_changed = match (cur_input, last_input) {
            (Some(cur), Some(prev)) => cur != prev,
            _ => true,
        };
        if input_changed {
            last_input = cur_input;
        }

        if !input_changed && !recheck_next_tick {
            continue;
        }
        // Keep one trailing check after input so async Chromium commits/submits aren't missed.
        recheck_next_tick = input_changed;

        match poll_text() {
            Some(latest) => {
                if latest.trim().is_empty() {
                    if last_observed != baseline {
                        on_edit(Some(baseline), last_observed);
                    }
                    return;
                }
                if latest != last_observed {
                    last_observed = latest;
                    idle_elapsed = Duration::ZERO;
                }
            }
            None => {
                if last_observed != baseline {
                    on_edit(Some(baseline), last_observed);
                }
                return;
            }
        }
    }

    if last_observed != baseline {
        on_edit(Some(baseline), last_observed);
    }
}

/// Observes a just-pasted text control using an input-gated sliding 12s inactivity
/// window (capped at 60s) on a one-shot bounded thread. Uses zero-overhead `WM_GETTEXT`
/// on classic Win32 controls and focused-element UI Automation (no tree walks) on
/// Chromium/Electron, Win11 Notepad, and WinUI/XAML inputs. Skips reads completely on
/// idle ticks when no keyboard or mouse input occurred.
pub fn spawn_post_paste_observer<F>(
    target_hwnd: isize,
    pasted_text: String,
    is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    on_edit: F,
) -> super::PostPasteObserverStatus
where
    F: FnOnce(Option<String>, String) + Send + 'static,
{
    use super::PostPasteObserverStatus;
    let needle = pasted_text.trim().to_string();
    if needle.is_empty() || !is_current() {
        return PostPasteObserverStatus::SkippedDisabled;
    }

    let target = match resolve_observer_target(target_hwnd, &needle) {
        Ok(target) => target,
        Err(status) => return status,
    };

    let attached_status = match &target {
        ObserverTarget::Win32Edit { control_class, .. }
        | ObserverTarget::UiAutomation { control_class } => PostPasteObserverStatus::Attached {
            control_class: control_class.clone(),
        },
    };

    let _ = thread::Builder::new()
        .name("sotto-auto-learn-watch".to_string())
        .spawn(move || match target {
            ObserverTarget::Win32Edit {
                focus_hwnd,
                baseline,
                ..
            } => {
                run_post_paste_watch_loop(
                    baseline,
                    WatchTiming::default(),
                    || is_current(),
                    || is_foreground_hwnd(target_hwnd),
                    last_input_tick_ms,
                    || {
                        probe_win32_focused_text(target_hwnd, Some(focus_hwnd))
                            .ok()
                            .map(|(_, text, _)| text)
                    },
                    |d| thread::sleep(d),
                    on_edit,
                );
            }
            ObserverTarget::UiAutomation { control_class } => {
                use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
                use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

                let Some(_com_guard) = ComApartmentGuard::init_mta() else {
                    return;
                };
                let Ok(uia) = (unsafe {
                    CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                }) else {
                    return;
                };

                let walker = unsafe { uia.ControlViewWalker() }.ok();
                let mut settled: Option<(windows::Win32::UI::Accessibility::IUIAutomationElement, String)> = None;
                for &delay_ms in UIA_SETTLE_DELAYS_MS {
                    if delay_ms > 0 {
                        thread::sleep(Duration::from_millis(delay_ms));
                    }
                    if !is_current() || !is_foreground_hwnd(target_hwnd) {
                        return;
                    }
                    if let Some(found) = read_focused_uia_baseline(
                        &uia,
                        walker.as_ref(),
                        target_hwnd,
                        &control_class,
                        &needle,
                    ) {
                        settled = Some(found);
                        break;
                    }
                }
                let Some((anchor_el, baseline)) = settled else {
                    return;
                };

                run_post_paste_watch_loop(
                    baseline,
                    WatchTiming::default(),
                    || is_current(),
                    || is_foreground_hwnd(target_hwnd),
                    last_input_tick_ms,
                    || {
                        read_uia_anchor_text(
                            &uia,
                            walker.as_ref(),
                            &anchor_el,
                            target_hwnd,
                            &control_class,
                        )
                    },
                    |d| thread::sleep(d),
                    on_edit,
                );
            }
        });

    attached_status
}

unsafe fn set_clipboard_dword(format: u32, val: u32) {
    if format == 0 {
        return;
    }
    let hmem = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<u32>());
    if hmem.is_null() {
        return;
    }
    let ptr = GlobalLock(hmem) as *mut u32;
    if ptr.is_null() {
        GlobalFree(hmem);
        return;
    }
    *ptr = val;
    GlobalUnlock(hmem);
    if SetClipboardData(format, hmem as _).is_null() {
        GlobalFree(hmem);
    }
}

unsafe fn set_clipboard_unicode_text(text: &str) -> Result<(), String> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_count = utf16.len() * std::mem::size_of::<u16>();
    let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_count);
    if hmem.is_null() {
        return Err("GlobalAlloc for clipboard text failed".to_string());
    }
    let ptr = GlobalLock(hmem) as *mut u16;
    if ptr.is_null() {
        GlobalFree(hmem);
        return Err("GlobalLock for clipboard text failed".to_string());
    }
    std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
    GlobalUnlock(hmem);
    if SetClipboardData(CF_UNICODETEXT, hmem as _).is_null() {
        GlobalFree(hmem);
        return Err("SetClipboardData CF_UNICODETEXT failed".to_string());
    }
    Ok(())
}

unsafe fn get_clipboard_unicode_text() -> Option<String> {
    if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
        return None;
    }
    let hdata = GetClipboardData(CF_UNICODETEXT);
    if hdata.is_null() {
        return None;
    }
    let max_u16 = GlobalSize(hdata) / std::mem::size_of::<u16>();
    if max_u16 == 0 {
        return None;
    }
    let ptr = GlobalLock(hdata) as *const u16;
    if ptr.is_null() {
        return None;
    }
    let mut len = 0;
    while len < max_u16 && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    let s = String::from_utf16_lossy(slice);
    GlobalUnlock(hdata);
    Some(s)
}

/// Writes the standard exclusion flags that keep a payload out of Win+V
/// history, cloud clipboard sync, and third-party clipboard managers.
unsafe fn write_clipboard_exclusion_flags() {
    // - CanIncludeInClipboardHistory: 0 prevents pollution of Win+V history
    // - CanUploadToCloudStore: 0 prevents syncing the payload to cloud clipboard
    // - ExcludeClipboardContentFromMonitorProcessing: 0 instructs 3rd-party managers to ignore
    let cf_no_history = RegisterClipboardFormatW(windows_sys::w!("CanIncludeInClipboardHistory"));
    let cf_no_cloud = RegisterClipboardFormatW(windows_sys::w!("CanUploadToCloudStore"));
    let cf_no_monitor = RegisterClipboardFormatW(windows_sys::w!(
        "ExcludeClipboardContentFromMonitorProcessing"
    ));

    set_clipboard_dword(cf_no_history, 0);
    set_clipboard_dword(cf_no_cloud, 0);
    set_clipboard_dword(cf_no_monitor, 0);
}

/// Copies text to the OS clipboard without pasting it anywhere.
///
/// Uses the same exclusion formats as [`inject_clipboard`] so copying a history
/// item does not pollute Win+V history or cloud clipboard sync.
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    Win32InjectHost.write_clipboard_text_with_exclusions(text).map(|_| ())
}

/// Injects text using the OS clipboard + Ctrl+V combo.
pub fn inject_clipboard(text: &str) -> Result<(), String> {
    attach_input_desktop();
    inject_clipboard_with_host(text, &Win32InjectHost, true)
}

/// Fallback: Injects text by simulating direct keystrokes via SendInput with Unicode events.
pub fn inject_type(text: &str) -> Result<(), String> {
    attach_input_desktop();

    let utf16_chars: Vec<u16> = text.encode_utf16().collect();
    if utf16_chars.is_empty() {
        return Ok(());
    }

    // Force release any modifier keys that might still be physically held down
    let _ = release_modifier_keys();

    let mut inputs = Vec::with_capacity(utf16_chars.len() * 2);
    for &ch in &utf16_chars {
        if ch == '\r' as u16 {
            continue;
        } else if ch == '\n' as u16 {
            // Carriage return / newline handling
            inputs.push(key_input_unicode(13, false));
            inputs.push(key_input_unicode(13, true));
        } else {
            inputs.push(key_input_unicode(ch, false));
            inputs.push(key_input_unicode(ch, true));
        }
    }
    if inputs.is_empty() {
        return Ok(());
    }

    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };

    if sent != inputs.len() as u32 {
        // Fallback to keybd_event if SendInput is constrained by UIPI session isolation
        unsafe {
            for &ch in &utf16_chars {
                if ch == '\n' as u16 {
                    keybd_event(0x0D, 0, 0, 0);
                    keybd_event(0x0D, 0, KEYEVENTF_KEYUP, 0);
                } else if ch == '\r' as u16 {
                    // skip
                } else {
                    keybd_event(0, ch as u8, KEYEVENTF_UNICODE, 0);
                    keybd_event(0, ch as u8, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP, 0);
                }
            }
        }
    }

    Ok(())
}

/// Simulates native Ctrl+V paste.
pub fn send_ctrl_v() -> Result<(), String> {
    send_ctrl_combo(VK_V)
}

/// Sends a Ctrl + [virtual_key] combination after ensuring modifiers are released.
fn send_ctrl_combo(vk: u16) -> Result<(), String> {
    attach_input_desktop();

    let inputs = [
        // Force-release any modifier keys the user is still holding from the hotkey
        // (release both generic and left/right specific virtual keys cleanly)
        key_input_vk(VK_LWIN, true),
        key_input_vk(VK_RWIN, true),
        key_input_vk(VK_LMENU, true),
        key_input_vk(VK_RMENU, true),
        key_input_vk(VK_MENU, true),
        key_input_vk(VK_LSHIFT, true),
        key_input_vk(VK_RSHIFT, true),
        key_input_vk(VK_SHIFT, true),
        key_input_vk(VK_LCONTROL, true),
        key_input_vk(VK_RCONTROL, true),
        key_input_vk(VK_CONTROL, true),
        // Press Ctrl
        key_input_vk(VK_CONTROL, false),
        // Press Key
        key_input_vk(vk, false),
        // Release Key
        key_input_vk(vk, true),
        // Release Ctrl
        key_input_vk(VK_CONTROL, true),
    ];

    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };

    if sent != inputs.len() as u32 {
        // Fallback to keybd_event (succeeds universally across Windows sessions)
        unsafe {
            keybd_event(VK_LWIN as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RWIN as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LMENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RMENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LSHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RSHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LCONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RCONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_CONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_CONTROL as u8, 0, 0, 0);
            keybd_event(vk as u8, 0, 0, 0);
            keybd_event(vk as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_CONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
        }
    }

    Ok(())
}

fn release_modifier_keys() -> Result<(), String> {
    let inputs = [
        key_input_vk(VK_LWIN, true),
        key_input_vk(VK_RWIN, true),
        key_input_vk(VK_LMENU, true),
        key_input_vk(VK_RMENU, true),
        key_input_vk(VK_MENU, true),
        key_input_vk(VK_LSHIFT, true),
        key_input_vk(VK_RSHIFT, true),
        key_input_vk(VK_SHIFT, true),
        key_input_vk(VK_LCONTROL, true),
        key_input_vk(VK_RCONTROL, true),
        key_input_vk(VK_CONTROL, true),
    ];

    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };

    if sent != inputs.len() as u32 {
        unsafe {
            keybd_event(VK_LWIN as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RWIN as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LMENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RMENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LSHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RSHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_LCONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_RCONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_CONTROL as u8, 0, KEYEVENTF_KEYUP, 0);
        }
    }

    Ok(())
}

fn key_input_unicode(ch: u16, key_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: ch,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input_vk(vk: u16, key_up: bool) -> INPUT {
    let mut flags = 0;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockSentOp {
        Type(String),
        CtrlV,
    }

    struct MockInjectHost {
        clipboard: RefCell<Option<String>>,
        non_text: RefCell<bool>,
        seq: RefCell<u32>,
        ops: RefCell<Vec<MockSentOp>>,
    }

    impl MockInjectHost {
        fn new(initial_text: Option<&str>) -> Self {
            Self {
                clipboard: RefCell::new(initial_text.map(str::to_string)),
                non_text: RefCell::new(false),
                seq: RefCell::new(1),
                ops: RefCell::new(Vec::new()),
            }
        }

        fn with_non_text_clipboard() -> Self {
            let host = Self::new(None);
            *host.non_text.borrow_mut() = true;
            host
        }

        fn simulate_external_copy(&self, text: &str) {
            *self.non_text.borrow_mut() = false;
            *self.clipboard.borrow_mut() = Some(text.to_string());
            *self.seq.borrow_mut() += 1;
        }
    }

    impl InjectHost for MockInjectHost {
        fn snapshot_clipboard_text(&self) -> Result<Option<String>, String> {
            if *self.non_text.borrow() && self.clipboard.borrow().is_none() {
                return Err(
                    "Clipboard contains non-text data (image/file); preserving clipboard and falling back to typing"
                        .to_string(),
                );
            }
            Ok(self.clipboard.borrow().clone())
        }

        fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String> {
            *self.non_text.borrow_mut() = false;
            *self.clipboard.borrow_mut() = Some(text.to_string());
            let mut seq = self.seq.borrow_mut();
            *seq += 1;
            Ok(*seq)
        }

        fn clipboard_sequence(&self) -> u32 {
            *self.seq.borrow()
        }

        fn restore_clipboard_text_if_unchanged(&self, expected_seq: u32, payload: &str, prev: &str) {
            if self.clipboard_sequence() != expected_seq {
                return;
            }
            let mut clip = self.clipboard.borrow_mut();
            if clip.as_deref() == Some(payload) {
                *clip = Some(prev.to_string());
                *self.seq.borrow_mut() += 1;
            }
        }

        fn send_ctrl_v(&self) -> Result<(), String> {
            self.ops.borrow_mut().push(MockSentOp::CtrlV);
            Ok(())
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            self.ops.borrow_mut().push(MockSentOp::Type(text.to_string()));
            Ok(())
        }

        fn settle_clipboard(&self) {}
    }

    #[test]
    fn test_hybrid_routing_decision() {
        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let short_text = short_clip.best_clean_text();
        let long_text = long_clip.best_clean_text();

        // Short real/eval single-line dictation (< 80 chars) -> direct typing
        assert!(should_use_direct_typing(short_text));
        assert!(!should_use_direct_typing(long_text));

        // Exact boundary check: 79 chars is direct, 80 chars is clipboard
        let s79: String = "a".repeat(79);
        let s80: String = "a".repeat(80);
        assert!(should_use_direct_typing(&s79));
        assert!(!should_use_direct_typing(&s80));

        // Short text WITH newlines must use clipboard paste to avoid submitting chat forms
        assert!(!should_use_direct_typing("line 1\nline 2"));
        assert!(!should_use_direct_typing("item\r\n"));
    }

    #[test]
    fn mock_hybrid_routing_dispatches_typing_vs_clipboard_without_os_input() {
        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let short_text = short_clip.best_clean_text();
        let long_text = long_clip.best_clean_text();
        let original_clip = "Original user clipboard content before dictation";
        let host = MockInjectHost::new(Some(original_clip));

        inject_text_with_host(short_text, &host, false).unwrap();
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::Type(short_text.into())]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(original_clip));

        host.ops.borrow_mut().clear();
        inject_text_with_host(long_text, &host, false).unwrap();
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::CtrlV]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(long_text));
    }

    #[test]
    fn mock_clipboard_read_write_and_restore_preserves_original_text() {
        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let original_text = short_clip.best_clean_text();
        let payload = long_clip.best_clean_text();
        let host = MockInjectHost::new(Some(original_text));

        inject_clipboard_with_host(payload, &host, false).unwrap();
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::CtrlV]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(payload));

        let seq_at_inject = host.clipboard_sequence();
        host.restore_clipboard_text_if_unchanged(seq_at_inject, payload, original_text);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(original_text));
    }

    #[test]
    fn mock_clipboard_restore_aborts_on_external_sequence_change() {
        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let initial_text = short_clip.best_clean_text();
        let host = MockInjectHost::new(Some(initial_text));
        let payload = long_clip.best_clean_text();

        inject_clipboard_with_host(payload, &host, false).unwrap();
        let seq_at_inject = host.clipboard_sequence();

        let user_copy = "User copied a different snippet while dictation pasted";
        host.simulate_external_copy(user_copy);

        host.restore_clipboard_text_if_unchanged(seq_at_inject, payload, initial_text);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(user_copy));
    }

    #[test]
    fn mock_non_text_clipboard_preserves_data_and_falls_back_to_typing() {
        let (short_clip, _) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let host = MockInjectHost::with_non_text_clipboard();
        let multiline = format!("{}\nFollow-up note.", short_clip.best_clean_text());

        inject_text_with_host(&multiline, &host, false).unwrap();
        assert!(*host.non_text.borrow(), "non-text clipboard data must stay untouched");
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::Type(multiline)]);
    }

    #[test]
    fn test_win32_edit_class_whitelist_skips_chromium_and_allows_native_controls() {
        assert!(crate::inject::is_supported_win32_edit_class("Edit"));
        assert!(crate::inject::is_supported_win32_edit_class("RICHEDIT50W"));
        assert!(crate::inject::is_supported_win32_edit_class("Scintilla"));
        assert!(!crate::inject::is_supported_win32_edit_class("Chrome_RenderWidgetHostHWND"));
        assert!(!crate::inject::is_supported_win32_edit_class("ConsoleWindowClass"));
        assert!(!crate::inject::is_supported_win32_edit_class(""));
    }

    #[test]
    fn test_post_paste_control_classification_routes_chromium_uia_and_skips_terminals() {
        use crate::inject::{classify_post_paste_control, PostPasteControlBackend};

        assert_eq!(
            classify_post_paste_control("Edit"),
            Some(PostPasteControlBackend::Win32GetText)
        );
        assert_eq!(
            classify_post_paste_control("Chrome_RenderWidgetHostHWND"),
            Some(PostPasteControlBackend::UiAutomation)
        );
        assert_eq!(
            classify_post_paste_control("Chrome_WidgetWin_1"),
            Some(PostPasteControlBackend::UiAutomation)
        );
        assert_eq!(
            classify_post_paste_control("RichEditD2DPT"),
            Some(PostPasteControlBackend::UiAutomation)
        );
        assert_eq!(
            classify_post_paste_control("MozillaWindowClass"),
            Some(PostPasteControlBackend::UiAutomation)
        );
        assert_eq!(
            classify_post_paste_control("Windows.UI.Input.InputSite.WindowClass"),
            Some(PostPasteControlBackend::UiAutomation)
        );
        assert_eq!(classify_post_paste_control("ConsoleWindowClass"), None);
        assert_eq!(
            classify_post_paste_control("CASCADIA_HOSTING_WINDOW_CLASS"),
            None
        );
        assert_eq!(classify_post_paste_control("TaskManagerWindow"), None);
    }

    #[test]
    fn test_normalized_newline_echo_matching_handles_uia_cr_and_win32_crlf() {
        assert!(text_contains_normalized(
            "Header\r\nLine 1\rLine 2",
            "Line 1\nLine 2"
        ));
        assert!(!text_contains_normalized("Header", "   "));
    }

    #[test]
    fn test_watch_loop_input_gating_sliding_window_and_final_action_flush() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let timing = WatchTiming {
            poll_interval: Duration::from_secs(4),
            idle_window: Duration::from_secs(12),
            max_duration: Duration::from_secs(32),
        };

        // Case 1: Zero user input over 12s -> 0 text polls and nothing emitted.
        let poll_count_idle = Cell::new(0usize);
        let cap_idle = Rc::new(RefCell::new(None));
        let cap_idle_clone = Rc::clone(&cap_idle);
        run_post_paste_watch_loop(
            "Deploy to Sato.".to_string(),
            timing,
            || true,
            || true,
            || Some(100),
            || {
                poll_count_idle.set(poll_count_idle.get() + 1);
                Some("Deploy to Sato.".to_string())
            },
            |_| {},
            move |b, e| *cap_idle_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(poll_count_idle.get(), 0);
        assert_eq!(*cap_idle.borrow(), None);

        // Case 2: Sliding 12s window extends across multiple spaced edits (including Enter newline),
        // then flushes everything cleanly when the composer clears on submit ("").
        // Ticks: 4s (input=200 -> fix 1), 8s (input=200 -> recheck), 12s (idle),
        //        16s (input=300 -> newline + fix 2, past original 12s!), 20s (input=400 -> submit "")
        let tick_idx = Cell::new(0usize);
        let inputs = [Some(100), Some(200), Some(200), Some(200), Some(300), Some(400)];
        let texts = RefCell::new(vec![
            Some("Deploy to Sotto.".to_string()),
            Some("Deploy to Sotto.".to_string()),
            Some("Deploy to Sotto.\nUse Groq.".to_string()),
            Some(String::new()),
        ]);
        let cap_slide = Rc::new(RefCell::new(None));
        let cap_slide_clone = Rc::clone(&cap_slide);
        run_post_paste_watch_loop(
            "Deploy to Sato.\nUse Grock.".to_string(),
            timing,
            || true,
            || true,
            || {
                let idx = tick_idx.get();
                tick_idx.set(idx + 1);
                inputs[idx]
            },
            || texts.borrow_mut().remove(0),
            |_| {},
            move |b, e| *cap_slide_clone.borrow_mut() = Some((b, e)),
        );
        assert!(texts.borrow().is_empty(), "idle tick at 12s should skip poll");
        assert_eq!(
            *cap_slide.borrow(),
            Some((
                Some("Deploy to Sato.\nUse Grock.".to_string()),
                "Deploy to Sotto.\nUse Groq.".to_string()
            ))
        );

        // Case 3: User edits and then reverts back to baseline -> must not emit.
        let revert_tick = Cell::new(0usize);
        let revert_inputs = [Some(10), Some(20), Some(30), Some(30), Some(30), Some(30)];
        let revert_texts = RefCell::new(vec![
            Some("Deploy to Sotto.".to_string()),
            Some("Deploy to Sato.".to_string()),
            Some("Deploy to Sato.".to_string()),
        ]);
        let cap_rev = Rc::new(RefCell::new(None));
        let cap_rev_clone = Rc::clone(&cap_rev);
        run_post_paste_watch_loop(
            "Deploy to Sato.".to_string(),
            timing,
            || true,
            || true,
            || {
                let idx = revert_tick.get();
                revert_tick.set(idx + 1);
                revert_inputs.get(idx).copied().flatten().or(Some(30))
            },
            || revert_texts.borrow_mut().remove(0),
            |_| {},
            move |b, e| *cap_rev_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(*cap_rev.borrow(), None);

        // Case 4: User edits and then a new dictation supersedes (is_current -> false) -> flushes pending edit.
        let sup_tick = Cell::new(0usize);
        let sup_call = Cell::new(0usize);
        let cap_sup = Rc::new(RefCell::new(None));
        let cap_sup_clone = Rc::clone(&cap_sup);
        run_post_paste_watch_loop(
            "Use Grock.".to_string(),
            timing,
            || {
                let c = sup_call.get();
                sup_call.set(c + 1);
                c < 1
            },
            || true,
            || {
                let idx = sup_tick.get();
                sup_tick.set(idx + 1);
                if idx == 0 { Some(1) } else { Some(2) }
            },
            || Some("Use Groq.".to_string()),
            |_| {},
            move |b, e| *cap_sup_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(
            *cap_sup.borrow(),
            Some((Some("Use Grock.".to_string()), "Use Groq.".to_string()))
        );

        // Case 5: Continuous edits hit max_duration cap and still flush latest observed edit.
        let cap_tick = Cell::new(0u32);
        let cap_max = Rc::new(RefCell::new(None));
        let cap_max_clone = Rc::clone(&cap_max);
        run_post_paste_watch_loop(
            "Initial text".to_string(),
            WatchTiming {
                poll_interval: Duration::from_secs(4),
                idle_window: Duration::from_secs(12),
                max_duration: Duration::from_secs(12),
            },
            || true,
            || true,
            || {
                let n = cap_tick.get() + 1;
                cap_tick.set(n);
                Some(n)
            },
            || Some(format!("Edited step {}", cap_tick.get())),
            |_| {},
            move |b, e| *cap_max_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(
            *cap_max.borrow(),
            Some((Some("Initial text".to_string()), "Edited step 4".to_string()))
        );

        // Case 6: Window loses foreground focus (`is_foreground` -> false) -> flushes pending edit immediately.
        let fg_calls = Cell::new(0usize);
        let fg_input = Cell::new(77u32);
        let cap_fg = Rc::new(RefCell::new(None));
        let cap_fg_clone = Rc::clone(&cap_fg);
        run_post_paste_watch_loop(
            "Deploy to Sato.".to_string(),
            timing,
            || true,
            || {
                let c = fg_calls.get();
                fg_calls.set(c + 1);
                c < 1
            },
            || {
                let v = fg_input.get();
                fg_input.set(v + 1);
                Some(v)
            },
            || Some("Deploy to Sotto.".to_string()),
            |_| {},
            move |b, e| *cap_fg_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(
            *cap_fg.borrow(),
            Some((Some("Deploy to Sato.".to_string()), "Deploy to Sotto.".to_string()))
        );

        // Case 7: Focused UIA/Win32 element disappears (`poll_text` -> None) -> flushes pending edit.
        let lost_tick = Cell::new(0usize);
        let lost_polls = RefCell::new(vec![Some("Run cube control.".to_string()), None]);
        let cap_lost = Rc::new(RefCell::new(None));
        let cap_lost_clone = Rc::clone(&cap_lost);
        run_post_paste_watch_loop(
            "Run cube ctrl.".to_string(),
            timing,
            || true,
            || true,
            || {
                let idx = lost_tick.get();
                lost_tick.set(idx + 1);
                Some((idx + 1) as u32)
            },
            || lost_polls.borrow_mut().remove(0),
            |_| {},
            move |b, e| *cap_lost_clone.borrow_mut() = Some((b, e)),
        );
        assert_eq!(
            *cap_lost.borrow(),
            Some((Some("Run cube ctrl.".to_string()), "Run cube control.".to_string()))
        );

        // Case 8: Feed Chromium/UIA composer flushed output into Auto-Learn rule extraction.
        // (`Groq` is already in BUILTIN_TECH_DICTIONARY so only unlearned `Sotto` queues.)
        let (flushed_base, flushed_after) = cap_slide.borrow().clone().unwrap();
        let mut cfg = crate::config::AppConfig::default();
        let hits = crate::app_logic::record_correction_diff(
            &mut cfg,
            "Deploy to Sato.\nUse Grock.",
            flushed_base.as_deref(),
            &flushed_after,
            "T3 Code (Alpha).exe",
            1_700_000_050_000,
        );
        assert_eq!(hits, 1);
        let learned: Vec<&str> = cfg.learned_suggestions.iter().map(|s| s.to.as_str()).collect();
        assert_eq!(learned, vec!["Sotto"]);
    }

    #[test]
    fn test_spawn_post_paste_observer_status_guards_and_invalid_hwnd() {
        use super::super::PostPasteObserverStatus;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let active = Arc::new(AtomicBool::new(true));
        let active_fn: Arc<dyn Fn() -> bool + Send + Sync> = {
            let a = Arc::clone(&active);
            Arc::new(move || a.load(std::sync::atomic::Ordering::Relaxed))
        };

        // Blank pasted text -> SkippedDisabled without touching Win32 focus.
        let status_blank = spawn_post_paste_observer(
            0,
            "   \n\t ".to_string(),
            Arc::clone(&active_fn),
            |_, _| panic!("callback must not fire for disabled observer"),
        );
        assert_eq!(status_blank, PostPasteObserverStatus::SkippedDisabled);
        assert_eq!(status_blank.status_label(), "skipped_disabled");
        assert_eq!(status_blank.control_class(), None);

        // Superseded/disabled generation -> SkippedDisabled.
        active.store(false, std::sync::atomic::Ordering::Relaxed);
        let status_inactive = spawn_post_paste_observer(
            0,
            "Sato build".to_string(),
            Arc::clone(&active_fn),
            |_, _| panic!("callback must not fire when inactive"),
        );
        assert_eq!(status_inactive, PostPasteObserverStatus::SkippedDisabled);

        // Invalid non-foreground HWND -> cleanly rejects without spawning or attaching.
        active.store(true, std::sync::atomic::Ordering::Relaxed);
        let status_bogus = spawn_post_paste_observer(
            0x7FFF_0001isize,
            "Deploy to Sato.".to_string(),
            active_fn,
            |_, _| panic!("bogus HWND must never emit edit"),
        );
        assert!(
            matches!(
                status_bogus,
                PostPasteObserverStatus::SkippedNoForegroundOrFocus
                    | PostPasteObserverStatus::SkippedFocusMismatch
            ),
            "expected SkippedNoForegroundOrFocus or SkippedFocusMismatch, got {status_bogus:?}"
        );

        let attached = PostPasteObserverStatus::Attached {
            control_class: "Chrome_WidgetWin_1".to_string(),
        };
        assert_eq!(attached.status_label(), "attached");
        assert_eq!(attached.control_class(), Some("Chrome_WidgetWin_1"));

        let skipped_term = PostPasteObserverStatus::SkippedUnsupportedControl {
            control_class: "CASCADIA_HOSTING_WINDOW_CLASS".to_string(),
        };
        assert_eq!(skipped_term.status_label(), "skipped_unsupported_control");
        assert_eq!(skipped_term.control_class(), Some("CASCADIA_HOSTING_WINDOW_CLASS"));
    }

    #[test]
    fn test_uia_com_mta_and_control_view_walker_smoke() {
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

        // Case 1: Fresh worker thread initializes COM MTA cleanly and instantiates IUIAutomation + walker.
        let handle = thread::spawn(|| {
            let guard = ComApartmentGuard::init_mta().expect("MTA COM init must succeed on clean thread");
            assert!(guard.should_uninit);
            let uia = unsafe {
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            }
            .expect("CUIAutomation instantiation must succeed");
            let walker = unsafe { uia.ControlViewWalker() };
            assert!(walker.is_ok(), "ControlViewWalker must succeed on IUIAutomation");
        });
        handle.join().unwrap();

        // Case 2: Thread already initialized as STA handles RPC_E_CHANGED_MODE without panicking or double-uninit.
        let sta_handle = thread::spawn(|| {
            let sta_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let guard = ComApartmentGuard::init_mta()
                .expect("RPC_E_CHANGED_MODE STA thread must still yield usable ComApartmentGuard");
            if sta_hr.is_ok() {
                assert!(!guard.should_uninit);
            }
            let uia = unsafe {
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            }
            .expect("CUIAutomation must work on pre-initialized COM thread");
            assert!(unsafe { uia.ControlViewWalker() }.is_ok());
            drop(guard);
            if sta_hr.is_ok() {
                unsafe { CoUninitialize() };
            }
        });
        sta_handle.join().unwrap();
    }

    #[test]
    fn test_win32_offscreen_edit_control_read_and_char_cap() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowTextW, HWND_MESSAGE, WS_CHILD,
        };

        struct HwndGuard(*mut std::ffi::c_void);
        impl Drop for HwndGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        DestroyWindow(self.0);
                    }
                }
            }
        }

        let edit_class: Vec<u16> = "EDIT\0".encode_utf16().collect();
        let initial_text: Vec<u16> = "Deploy to Sato.\r\nUse Grock.\0".encode_utf16().collect();
        let edit_hwnd = unsafe {
            CreateWindowExW(
                0,
                edit_class.as_ptr(),
                initial_text.as_ptr(),
                WS_CHILD,
                0,
                0,
                200,
                40,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!edit_hwnd.is_null(), "hidden HWND_MESSAGE EDIT control must create cleanly");
        let _guard = HwndGuard(edit_hwnd);

        assert_eq!(read_window_class_name(edit_hwnd).as_deref(), Some("Edit"));
        assert_eq!(
            read_win32_edit_text(edit_hwnd).as_deref(),
            Some("Deploy to Sato.\nUse Grock.")
        );

        let oversized: Vec<u16> = "a"
            .repeat(MAX_OBSERVER_TEXT_CHARS + 1)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SetWindowTextW(edit_hwnd, oversized.as_ptr());
        }
        assert_eq!(
            read_win32_edit_text(edit_hwnd),
            None,
            "controls exceeding MAX_OBSERVER_TEXT_CHARS must be skipped"
        );
    }

    #[test]
    #[ignore = "Sends live OS SendInput keystrokes to focused window; run explicitly with -- --ignored"]
    fn test_typing_fallback_sendinput() {
        attach_input_desktop();
        let (short_clip, _) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let res = inject_type(short_clip.best_clean_text());
        assert!(res.is_ok(), "inject_type should succeed: {:?}", res.err());
    }
}
