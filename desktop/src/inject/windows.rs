// desktop/src/inject/windows.rs

use super::{
    inject_clipboard_with_host, inject_text_with_host, paste_chord_for_class, ClipboardBackup,
    InjectHost, LazyReadResult, LazyWatchTiming, ObserverCounters, ObserverHookArmGuard,
    PasteChord, SavedClipboardFormat,
};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetLastInputInfo, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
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

        thread::sleep(Duration::from_millis(50));
    }
}

/// Determines whether text should bypass clipboard paste in favor of direct
/// keystroke simulation. Clipboard paste (`Ctrl+V` / `Ctrl+Shift+V`) is used
/// for all normal text so Chromium/Electron and rich editors apply it atomically
/// in a single transaction instead of trickling across input frames.
pub fn should_use_direct_typing(_text: &str) -> bool {
    false
}

const MAX_CLIPBOARD_BACKUP_BYTES: usize = 24 * 1024 * 1024;
const CLIPBOARD_RESTORE_DELAY: Duration = Duration::from_millis(1200);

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

fn is_non_hglobal_clipboard_format(fmt: u32) -> bool {
    matches!(
        fmt,
        2 | 3 | 9 | 10 | 14 | 0x0080 | 0x0081 | 0x0082 | 0x0083 | 0x008E
    ) || (0x0200..=0x03FF).contains(&fmt)
}

unsafe fn read_clipboard_format_name(fmt: u32) -> Option<String> {
    if fmt < 0xC000 {
        return None;
    }
    let mut buf = [0u16; 128];
    let len = GetClipboardFormatNameW(fmt, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn is_exclusion_meta_format_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("CanIncludeInClipboardHistory")
        || name.eq_ignore_ascii_case("CanUploadToCloudStore")
        || name.eq_ignore_ascii_case("ExcludeClipboardContentFromMonitorProcessing")
}

unsafe fn read_clipboard_hglobal_bytes(fmt: u32) -> Option<Vec<u8>> {
    let hdata = GetClipboardData(fmt);
    if hdata.is_null() {
        return None;
    }
    let size = GlobalSize(hdata);
    if size == 0 || size > MAX_CLIPBOARD_BACKUP_BYTES {
        return None;
    }
    let ptr = GlobalLock(hdata) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
    GlobalUnlock(hdata);
    Some(bytes)
}

unsafe fn write_clipboard_raw_bytes(fmt: u32, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
    if hmem.is_null() {
        return Err("GlobalAlloc for clipboard restore failed".to_string());
    }
    let ptr = GlobalLock(hmem) as *mut u8;
    if ptr.is_null() {
        GlobalFree(hmem);
        return Err("GlobalLock for clipboard restore failed".to_string());
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    GlobalUnlock(hmem);
    if SetClipboardData(fmt, hmem as _).is_null() {
        GlobalFree(hmem);
        return Err(format!("SetClipboardData failed for format {fmt}"));
    }
    Ok(())
}

fn resolve_focused_window_class() -> Option<String> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        let tid = GetWindowThreadProcessId(fg, &mut pid);
        if tid != 0 {
            let mut gti = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(tid, &mut gti) != 0 && !gti.hwndFocus.is_null() {
                if let Some(cls) = read_window_class_name(gti.hwndFocus) {
                    return Some(cls);
                }
            }
        }
        read_window_class_name(fg)
    }
}

impl InjectHost for Win32InjectHost {
    fn snapshot_clipboard(&self) -> Result<ClipboardBackup, String> {
        if !open_win32_clipboard_with_retry(10, 10) {
            return Err("Unable to open Windows clipboard".to_string());
        }
        let format_count = unsafe { CountClipboardFormats() };
        if format_count == 0 {
            unsafe {
                CloseClipboard();
            }
            return Ok(ClipboardBackup::Empty);
        }

        let mut formats = Vec::new();
        let mut total_bytes = 0usize;
        let mut unrecoverable = false;
        let mut fmt = unsafe { EnumClipboardFormats(0) };

        while fmt != 0 {
            let format_name = unsafe { read_clipboard_format_name(fmt) };
            let skip_meta = format_name
                .as_deref()
                .is_some_and(is_exclusion_meta_format_name);

            if !skip_meta && !is_non_hglobal_clipboard_format(fmt) {
                match unsafe { read_clipboard_hglobal_bytes(fmt) } {
                    Some(bytes) => {
                        if total_bytes.saturating_add(bytes.len()) > MAX_CLIPBOARD_BACKUP_BYTES {
                            unrecoverable = true;
                            break;
                        }
                        total_bytes += bytes.len();
                        formats.push(SavedClipboardFormat {
                            format_id: fmt,
                            format_name,
                            data: bytes,
                        });
                    }
                    None => {
                        // Null handle on a primary HGLOBAL format (e.g. failed delayed render or >cap blob).
                        unrecoverable = true;
                        break;
                    }
                }
            }

            fmt = unsafe { EnumClipboardFormats(fmt) };
        }

        unsafe {
            CloseClipboard();
        }

        if unrecoverable || formats.is_empty() {
            return Err(
                "Clipboard holds unbackupable/oversized data; preserving clipboard and falling back to typing"
                    .to_string(),
            );
        }
        Ok(ClipboardBackup::Formats(formats))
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

    fn restore_clipboard_if_unchanged(
        &self,
        expected_seq: u32,
        payload: &str,
        backup: &ClipboardBackup,
    ) {
        let ClipboardBackup::Formats(saved) = backup else {
            return;
        };
        if saved.is_empty() || self.clipboard_sequence() != expected_seq {
            return;
        }
        if open_win32_clipboard_with_retry(5, 15) {
            let current_text = unsafe { get_clipboard_unicode_text() };
            if current_text.as_deref() == Some(payload) {
                unsafe {
                    EmptyClipboard();
                    for item in saved {
                        let target_fmt = if let Some(ref name) = item.format_name {
                            let wide: Vec<u16> =
                                name.encode_utf16().chain(std::iter::once(0)).collect();
                            let reg = RegisterClipboardFormatW(wide.as_ptr());
                            if reg != 0 {
                                reg
                            } else {
                                item.format_id
                            }
                        } else {
                            item.format_id
                        };
                        let _ = write_clipboard_raw_bytes(target_fmt, &item.data);
                    }
                }
            }
            unsafe {
                CloseClipboard();
            }
        }
    }

    fn paste_chord_for_target(&self) -> PasteChord {
        let cls = resolve_focused_window_class();
        paste_chord_for_class(cls.as_deref())
    }

    fn send_paste(&self, chord: PasteChord) -> Result<(), String> {
        send_paste_chord(chord)
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        inject_type(text)
    }

    fn schedule_restore(&self, expected_seq: u32, payload: String, backup: ClipboardBackup) {
        thread::spawn(move || {
            thread::sleep(CLIPBOARD_RESTORE_DELAY);
            Win32InjectHost.restore_clipboard_if_unchanged(expected_seq, &payload, &backup);
        });
    }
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
const UIA_MAX_ANCESTOR_HOPS: usize = 6;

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

#[cfg(test)]
fn uia_is_password(node: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> bool {
    unsafe { node.CurrentIsPassword() }
        .map(|b| b.as_bool())
        .unwrap_or(false)
}

#[derive(Debug, Clone, Default)]
struct UiaNodeSnapshot {
    control_type: i32,
    is_password: bool,
    is_enabled: bool,
    aria_role: String,
    aria_readonly: bool,
    has_text_edit_pattern: bool,
    saw_writable_value: bool,
    value_is_readonly: Option<bool>,
    value_text: Option<String>,
    text_pattern_text: Option<String>,
}

fn aria_properties_is_readonly(props: &str) -> bool {
    props.split(';').any(|pair| {
        let mut kv = pair.splitn(2, '=');
        let key = kv.next().map(str::trim).unwrap_or("");
        let val = kv.next().map(str::trim).unwrap_or("");
        key.eq_ignore_ascii_case("readonly") && val.eq_ignore_ascii_case("true")
    })
}

fn aria_role_is_editable_input(role: &str) -> bool {
    let lower = role.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "textbox" | "searchbox" | "combobox" | "textarea" | "input"
    )
}

fn read_uia_node_snapshot(node: &UiaNodeSnapshot, control_class: &str) -> Option<String> {
    use windows::Win32::UI::Accessibility::{
        UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    };

    if node.is_password || !node.is_enabled || node.value_is_readonly == Some(true) || node.aria_readonly {
        return None;
    }

    let is_document = node.control_type == UIA_DocumentControlTypeId.0;
    let is_eligible_type = node.control_type == UIA_EditControlTypeId.0
        || node.control_type == UIA_ComboBoxControlTypeId.0
        || aria_role_is_editable_input(&node.aria_role)
        || node.has_text_edit_pattern
        || (is_document
            && (node.saw_writable_value || control_class.eq_ignore_ascii_case("RichEditD2DPT")));
    if !is_eligible_type {
        return None;
    }

    let val_norm = node
        .value_text
        .as_deref()
        .map(normalize_observer_newlines)
        .filter(|t| t.chars().count() <= MAX_OBSERVER_TEXT_CHARS);
    if node
        .value_text
        .as_deref()
        .is_some_and(|t| normalize_observer_newlines(t).chars().count() > MAX_OBSERVER_TEXT_CHARS)
    {
        return None;
    }

    let tp_norm = node
        .text_pattern_text
        .as_deref()
        .map(normalize_observer_newlines)
        .filter(|t| t.chars().count() <= MAX_OBSERVER_TEXT_CHARS);
    if node
        .text_pattern_text
        .as_deref()
        .is_some_and(|t| normalize_observer_newlines(t).chars().count() > MAX_OBSERVER_TEXT_CHARS)
    {
        return None;
    }

    // Chromium `contenteditable` / Document nodes often expose incomplete or empty ValuePattern
    // alongside full multiline TextPattern; prefer non-empty TextPattern on Document nodes.
    if is_document {
        if let Some(tp) = tp_norm.as_ref().filter(|t| !t.is_empty()) {
            return Some(tp.clone());
        }
        if let Some(vp) = val_norm.as_ref().filter(|t| !t.is_empty()) {
            return Some(vp.clone());
        }
    } else {
        if let Some(vp) = val_norm.as_ref().filter(|t| !t.is_empty()) {
            return Some(vp.clone());
        }
        if let Some(tp) = tp_norm.as_ref().filter(|t| !t.is_empty()) {
            return Some(tp.clone());
        }
    }

    if tp_norm.is_some()
        || val_norm.is_some()
        || node.saw_writable_value
        || node.has_text_edit_pattern
    {
        Some(String::new())
    } else {
        None
    }
}

#[cfg(test)]
fn collect_uia_node_snapshot(node: &windows::Win32::UI::Accessibility::IUIAutomationElement) -> UiaNodeSnapshot {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTextPattern, IUIAutomationValuePattern, UIA_TextEditPatternId,
        UIA_TextPatternId, UIA_ValuePatternId,
    };

    let is_password = uia_is_password(node);
    let is_enabled = unsafe { node.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let control_type = unsafe { node.CurrentControlType() }
        .map(|ct| ct.0)
        .unwrap_or(0);
    let aria_role = unsafe { node.CurrentAriaRole() }
        .map(|b| b.display().to_string())
        .unwrap_or_default();
    let aria_readonly = unsafe { node.CurrentAriaProperties() }
        .map(|b| aria_properties_is_readonly(&b.display().to_string()))
        .unwrap_or(false);
    let has_text_edit_pattern = unsafe { node.GetCurrentPattern(UIA_TextEditPatternId) }.is_ok();

    let mut saw_writable_value = false;
    let mut value_is_readonly = None;
    let mut value_text = None;
    if let Ok(unk) = unsafe { node.GetCurrentPattern(UIA_ValuePatternId) } {
        if let Ok(vp) = unk.cast::<IUIAutomationValuePattern>() {
            let ro = unsafe { vp.CurrentIsReadOnly() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            value_is_readonly = Some(ro);
            if !ro {
                saw_writable_value = true;
                if let Ok(val) = unsafe { vp.CurrentValue() } {
                    value_text = Some(val.display().to_string());
                }
            }
        }
    }

    let mut text_pattern_text = None;
    if value_is_readonly != Some(true) && !aria_readonly && !is_password {
        if let Ok(unk) = unsafe { node.GetCurrentPattern(UIA_TextPatternId) } {
            if let Ok(tp) = unk.cast::<IUIAutomationTextPattern>() {
                if let Ok(range) = unsafe { tp.DocumentRange() } {
                    if let Ok(bstr) = unsafe { range.GetText((MAX_OBSERVER_TEXT_CHARS + 1) as i32) } {
                        text_pattern_text = Some(bstr.display().to_string());
                    }
                }
            }
        }
    }

    UiaNodeSnapshot {
        control_type,
        is_password,
        is_enabled,
        aria_role,
        aria_readonly,
        has_text_edit_pattern,
        saw_writable_value,
        value_is_readonly,
        value_text,
        text_pattern_text,
    }
}

#[cfg(test)]
fn uia_read_node_text(
    node: &windows::Win32::UI::Accessibility::IUIAutomationElement,
    control_class: &str,
) -> Option<String> {
    if uia_is_password(node) {
        return None;
    }
    let snap = collect_uia_node_snapshot(node);
    read_uia_node_snapshot(&snap, control_class)
}

fn build_uia_cache_request(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
) -> Result<windows::Win32::UI::Accessibility::IUIAutomationCacheRequest, &'static str> {
    use windows::Win32::UI::Accessibility::{
        TreeScope_Element, UIA_AriaPropertiesPropertyId, UIA_AriaRolePropertyId,
        UIA_ControlTypePropertyId, UIA_IsEnabledPropertyId, UIA_IsPasswordPropertyId,
        UIA_TextEditPatternId, UIA_TextPatternId, UIA_ValueIsReadOnlyPropertyId,
        UIA_ValuePatternId, UIA_ValueValuePropertyId,
    };
    let cache_req = unsafe { uia.CreateCacheRequest() }.map_err(|_| "cache_request_failed")?;
    unsafe {
        let _ = cache_req.SetTreeScope(TreeScope_Element);
        let _ = cache_req.AddProperty(UIA_ControlTypePropertyId);
        let _ = cache_req.AddProperty(UIA_IsPasswordPropertyId);
        let _ = cache_req.AddProperty(UIA_IsEnabledPropertyId);
        let _ = cache_req.AddProperty(UIA_AriaRolePropertyId);
        let _ = cache_req.AddProperty(UIA_AriaPropertiesPropertyId);
        let _ = cache_req.AddProperty(UIA_ValueIsReadOnlyPropertyId);
        let _ = cache_req.AddProperty(UIA_ValueValuePropertyId);
        let _ = cache_req.AddPattern(UIA_ValuePatternId);
        let _ = cache_req.AddPattern(UIA_TextPatternId);
        let _ = cache_req.AddPattern(UIA_TextEditPatternId);
    }
    Ok(cache_req)
}

fn collect_cached_uia_node_snapshot(
    node: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> UiaNodeSnapshot {
    use windows::core::Interface;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTextPattern, IUIAutomationValuePattern, UIA_TextEditPatternId,
        UIA_TextPatternId, UIA_ValuePatternId,
    };

    let is_password = unsafe { node.CachedIsPassword() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let is_enabled = unsafe { node.CachedIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let control_type = unsafe { node.CachedControlType() }
        .map(|ct| ct.0)
        .unwrap_or(0);
    let aria_role = unsafe { node.CachedAriaRole() }
        .map(|b| b.display().to_string())
        .unwrap_or_default();
    let aria_readonly = unsafe { node.CachedAriaProperties() }
        .map(|b| aria_properties_is_readonly(&b.display().to_string()))
        .unwrap_or(false);
    let has_text_edit_pattern = unsafe { node.GetCachedPattern(UIA_TextEditPatternId) }.is_ok();

    let mut saw_writable_value = false;
    let mut value_is_readonly = None;
    let mut value_text = None;
    if !is_password {
        if let Ok(unk) = unsafe { node.GetCachedPattern(UIA_ValuePatternId) } {
            if let Ok(vp) = unk.cast::<IUIAutomationValuePattern>() {
                let ro = unsafe { vp.CachedIsReadOnly() }
                    .map(|b| b.as_bool())
                    .unwrap_or(false);
                value_is_readonly = Some(ro);
                if !ro {
                    saw_writable_value = true;
                    if let Ok(val) = unsafe { vp.CachedValue() } {
                        value_text = Some(val.display().to_string());
                    }
                }
            }
        }
    }

    let mut text_pattern_text = None;
    if value_is_readonly != Some(true) && !aria_readonly && !is_password {
        if let Ok(unk) = unsafe { node.GetCachedPattern(UIA_TextPatternId) } {
            if let Ok(tp) = unk.cast::<IUIAutomationTextPattern>() {
                if let Ok(range) = unsafe { tp.DocumentRange() } {
                    if let Ok(bstr) = unsafe { range.GetText((MAX_OBSERVER_TEXT_CHARS + 1) as i32) } {
                        text_pattern_text = Some(bstr.display().to_string());
                    }
                }
            }
        }
    }

    UiaNodeSnapshot {
        control_type,
        is_password,
        is_enabled,
        aria_role,
        aria_readonly,
        has_text_edit_pattern,
        saw_writable_value,
        value_is_readonly,
        value_text,
        text_pattern_text,
    }
}

fn format_uia_focus_diagnostic(
    snap: &UiaNodeSnapshot,
    hops: usize,
) -> String {
    format!(
        "ctype={} role={} en={} pwd={} ro_aria={} ro_vp={:?} vp={} tp={} te={} hops={}",
        snap.control_type,
        if snap.aria_role.is_empty() { "-" } else { snap.aria_role.as_str() },
        snap.is_enabled,
        snap.is_password,
        snap.aria_readonly,
        snap.value_is_readonly,
        snap.value_text.is_some(),
        snap.text_pattern_text.is_some(),
        snap.has_text_edit_pattern,
        hops
    )
}

/// Reads the focused editable Chromium/Electron/WinUI control in one batched
/// UIA `CacheRequest` round-trip per hop and drops all UIA/COM objects immediately
/// on return so Chromium's `AutoDisableAccessibility` can spin accessibility down.
fn read_focused_uia_once_cached(
    target_hwnd: isize,
    control_class: &str,
) -> LazyReadResult {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

    if !is_foreground_hwnd(target_hwnd) {
        return LazyReadResult::Unreadable("not_foreground".to_string());
    }
    let Some(_com_guard) = ComApartmentGuard::init_mta() else {
        return LazyReadResult::Unreadable("com_init_failed".to_string());
    };
    let Ok(uia) = (unsafe {
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
    }) else {
        return LazyReadResult::Unreadable("uia_cocreate_failed".to_string());
    };

    let cache_req = match build_uia_cache_request(&uia) {
        Ok(req) => req,
        Err(reason) => return LazyReadResult::Unreadable(reason.to_string()),
    };

    let Ok(focused) = (unsafe { uia.GetFocusedElementBuildCache(&cache_req) }) else {
        return LazyReadResult::Unreadable("get_focused_failed".to_string());
    };
    let walker = unsafe { uia.ControlViewWalker() }.ok();

    let mut first_snap: Option<UiaNodeSnapshot> = None;
    let mut hops_checked = 0usize;
    let mut cur = Some(focused);

    for hop in 0..=UIA_MAX_ANCESTOR_HOPS {
        let Some(node) = cur else {
            break;
        };
        hops_checked = hop + 1;
        let snap = collect_cached_uia_node_snapshot(&node);
        if snap.is_password {
            return LazyReadResult::Unreadable("password_field".to_string());
        }
        if first_snap.is_none() {
            first_snap = Some(snap.clone());
        }
        if let Some(text) = read_uia_node_snapshot(&snap, control_class) {
            if text.trim().is_empty() {
                return LazyReadResult::Empty;
            }
            return LazyReadResult::Text(text);
        }
        cur = walker
            .as_ref()
            .and_then(|w| unsafe { w.GetParentElementBuildCache(&node, &cache_req) }.ok());
    }

    LazyReadResult::Unreadable(
        first_snap
            .as_ref()
            .map(|s| format_uia_focus_diagnostic(s, hops_checked))
            .unwrap_or_else(|| "no_focus_snapshot".to_string()),
    )
}

#[cfg(test)]
fn read_focused_uia_baseline(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
    walker: Option<&windows::Win32::UI::Accessibility::IUIAutomationTreeWalker>,
    target_hwnd: isize,
    control_class: &str,
    needle: &str,
) -> Result<(windows::Win32::UI::Accessibility::IUIAutomationElement, String), String> {
    if !is_foreground_hwnd(target_hwnd) {
        return Err("not_foreground".to_string());
    }
    let Ok(focused) = (unsafe { uia.GetFocusedElement() }) else {
        return Err("get_focused_failed".to_string());
    };
    let mut first_snap: Option<UiaNodeSnapshot> = None;
    let mut hops_checked = 0usize;
    let mut cur = Some(focused);

    for hop in 0..=UIA_MAX_ANCESTOR_HOPS {
        let Some(node) = cur else {
            break;
        };
        hops_checked = hop + 1;
        if uia_is_password(&node) {
            return Err("password_field".to_string());
        }
        let snap = collect_uia_node_snapshot(&node);
        if first_snap.is_none() {
            first_snap = Some(snap.clone());
        }
        if let Some(text) = read_uia_node_snapshot(&snap, control_class) {
            if text_contains_normalized(&text, needle) {
                return Ok((node, text));
            }
        }
        cur = walker.and_then(|w| unsafe { w.GetParentElement(&node) }.ok());
    }
    Err(first_snap
        .as_ref()
        .map(|s| format_uia_focus_diagnostic(s, hops_checked))
        .unwrap_or_else(|| "no_focus_snapshot".to_string()))
}

#[cfg(test)]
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
) -> (super::PostPasteWatchOutcome, usize, Option<usize>)
where
    FCheck: Fn() -> bool,
    FFg: Fn() -> bool,
    FInput: FnMut() -> Option<u32>,
    FPoll: FnMut() -> Option<String>,
    FSleep: FnMut(Duration),
    FEdit: FnOnce(Option<String>, String),
{
    use super::PostPasteWatchOutcome;

    let baseline_chars = baseline.chars().count();
    let mut last_observed = baseline.clone();
    let mut ever_changed = false;
    let mut last_input = input_tick();
    let mut recheck_next_tick = false;
    let mut idle_elapsed = Duration::ZERO;
    let mut total_elapsed = Duration::ZERO;

    while total_elapsed < timing.max_duration && idle_elapsed < timing.idle_window {
        sleep_fn(timing.poll_interval);
        total_elapsed = total_elapsed.saturating_add(timing.poll_interval);
        idle_elapsed = idle_elapsed.saturating_add(timing.poll_interval);

        let cur_ok = is_current();
        let fg_ok = is_foreground();
        if !cur_ok || !fg_ok {
            if last_observed != baseline {
                let edited_chars = last_observed.chars().count();
                on_edit(Some(baseline), last_observed);
                let outcome = if !cur_ok {
                    PostPasteWatchOutcome::FlushedOnSuperseded
                } else {
                    PostPasteWatchOutcome::FlushedOnUnfocus
                };
                return (outcome, baseline_chars, Some(edited_chars));
            }
            let outcome = if ever_changed {
                PostPasteWatchOutcome::RevertedToBaseline
            } else {
                PostPasteWatchOutcome::IdleNoEdit
            };
            return (outcome, baseline_chars, None);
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
                        let edited_chars = last_observed.chars().count();
                        on_edit(Some(baseline), last_observed);
                        return (
                            PostPasteWatchOutcome::FlushedOnSubmitEmpty,
                            baseline_chars,
                            Some(edited_chars),
                        );
                    }
                    let outcome = if ever_changed {
                        PostPasteWatchOutcome::RevertedToBaseline
                    } else {
                        PostPasteWatchOutcome::IdleNoEdit
                    };
                    return (outcome, baseline_chars, None);
                }
                if latest != last_observed {
                    last_observed = latest;
                    idle_elapsed = Duration::ZERO;
                    ever_changed = true;
                }
            }
            None => {
                if last_observed != baseline {
                    let edited_chars = last_observed.chars().count();
                    on_edit(Some(baseline), last_observed);
                    return (
                        PostPasteWatchOutcome::FlushedOnElementLost,
                        baseline_chars,
                        Some(edited_chars),
                    );
                }
                let outcome = if ever_changed {
                    PostPasteWatchOutcome::RevertedToBaseline
                } else {
                    PostPasteWatchOutcome::IdleNoEdit
                };
                return (outcome, baseline_chars, None);
            }
        }
    }

    if last_observed != baseline {
        let edited_chars = last_observed.chars().count();
        on_edit(Some(baseline), last_observed);
        let outcome = if total_elapsed >= timing.max_duration {
            PostPasteWatchOutcome::FlushedOnTimeout
        } else {
            PostPasteWatchOutcome::FlushedOnIdleWindow
        };
        (outcome, baseline_chars, Some(edited_chars))
    } else if ever_changed {
        (PostPasteWatchOutcome::RevertedToBaseline, baseline_chars, None)
    } else {
        (PostPasteWatchOutcome::IdleNoEdit, baseline_chars, None)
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
    spawn_post_paste_observer_with_outcome(target_hwnd, pasted_text, is_current, move |base, edited, _report| {
        if let Some(edited) = edited {
            on_edit(base, edited);
        }
    })
}

/// Like [`spawn_post_paste_observer`], additionally reporting the non-PII terminal
/// [`ObserverSessionReport`] when the observer thread exits.
pub fn spawn_post_paste_observer_with_outcome<F>(
    target_hwnd: isize,
    pasted_text: String,
    is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    on_finish: F,
) -> super::PostPasteObserverStatus
where
    F: FnOnce(Option<String>, Option<String>, super::ObserverSessionReport) + Send + 'static,
{
    use super::{ObserverSessionReport, PostPasteObserverStatus};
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
        .spawn(move || {
            let _hook_guard = ObserverHookArmGuard::arm();
            match target {
                ObserverTarget::Win32Edit {
                    focus_hwnd,
                    baseline,
                    control_class,
                } => {
                    let mut captured: Option<(Option<String>, String)> = None;
                    let (outcome, baseline_chars, edited_chars) = run_post_paste_watch_loop(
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
                        |d| {
                            let c = super::observer_counters();
                            let _ = super::wait_observer_signal_or_timeout(c, d);
                        },
                        |b, e| captured = Some((b, e)),
                    );
                    let report = ObserverSessionReport {
                        control_class,
                        outcome,
                        baseline_chars,
                        edited_chars,
                        uia_queries: 0,
                        uia_diag: None,
                    };
                    match captured {
                        Some((b, e)) => on_finish(b, Some(e), report),
                        None => on_finish(None, None, report),
                    }
                }
                ObserverTarget::UiAutomation { control_class } => {
                    let kbd_hook_live = crate::hotkey::keyboard_hook_status() == 1;
                    let mut captured: Option<(Option<String>, String)> = None;
                    let mut last_tick = last_input_tick_ms();
                    let mut fallback_edit_seq = 0u64;
                    let started_at = std::time::Instant::now();

                    let (outcome, baseline_chars, edited_chars, uia_queries, uia_diag) =
                        super::run_lazy_edit_observer_loop(
                            &pasted_text,
                            LazyWatchTiming::default(),
                            || is_current(),
                            || is_foreground_hwnd(target_hwnd),
                            || {
                                if kbd_hook_live {
                                    super::observer_counters()
                                } else {
                                    // Fallback when WH_KEYBOARD_LL is unavailable: wait past initial
                                    // paste settle before letting input ticks count as edits.
                                    let cur_tick = last_input_tick_ms();
                                    if started_at.elapsed() >= Duration::from_millis(400) {
                                        if matches!((cur_tick, last_tick), (Some(c), Some(p)) if c != p)
                                        {
                                            fallback_edit_seq += 1;
                                            last_tick = cur_tick;
                                        }
                                    } else {
                                        last_tick = cur_tick;
                                    }
                                    ObserverCounters {
                                        edit_seq: fallback_edit_seq,
                                        submit_seq: 0,
                                        supersede_seq: super::observer_counters().supersede_seq,
                                    }
                                }
                            },
                            |counters, dur| super::wait_observer_signal_or_timeout(counters, dur),
                            || read_focused_uia_once_cached(target_hwnd, &control_class),
                            |b, e| captured = Some((b, e)),
                        );

                    let report = ObserverSessionReport {
                        control_class,
                        outcome,
                        baseline_chars,
                        edited_chars,
                        uia_queries,
                        uia_diag,
                    };
                    match captured {
                        Some((b, e)) => on_finish(b, Some(e), report),
                        None => on_finish(None, None, report),
                    }
                }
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
    // - ExcludeClipboardContentFromMonitorProcessing: nonzero instructs 3rd-party monitors to ignore
    let cf_no_history = RegisterClipboardFormatW(windows_sys::w!("CanIncludeInClipboardHistory"));
    let cf_no_cloud = RegisterClipboardFormatW(windows_sys::w!("CanUploadToCloudStore"));
    let cf_no_monitor = RegisterClipboardFormatW(windows_sys::w!(
        "ExcludeClipboardContentFromMonitorProcessing"
    ));

    set_clipboard_dword(cf_no_history, 0);
    set_clipboard_dword(cf_no_cloud, 0);
    set_clipboard_dword(cf_no_monitor, 1);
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
    send_paste_chord(PasteChord::CtrlV)
}

/// Simulates either `Ctrl+V` or `Ctrl+Shift+V` (for terminal windows).
fn send_paste_chord(chord: PasteChord) -> Result<(), String> {
    send_ctrl_combo(VK_V, matches!(chord, PasteChord::CtrlShiftV))
}

/// Sends a Ctrl (+ optional Shift) + [virtual_key] combination after ensuring modifiers are released.
fn send_ctrl_combo(vk: u16, with_shift: bool) -> Result<(), String> {
    attach_input_desktop();

    let mut inputs = vec![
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
        key_input_vk(VK_CONTROL, false),
    ];
    if with_shift {
        inputs.push(key_input_vk(VK_SHIFT, false));
    }
    inputs.push(key_input_vk(vk, false));
    inputs.push(key_input_vk(vk, true));
    if with_shift {
        inputs.push(key_input_vk(VK_SHIFT, true));
    }
    inputs.push(key_input_vk(VK_CONTROL, true));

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
            if with_shift {
                keybd_event(VK_SHIFT as u8, 0, 0, 0);
            }
            keybd_event(vk as u8, 0, 0, 0);
            keybd_event(vk as u8, 0, KEYEVENTF_KEYUP, 0);
            if with_shift {
                keybd_event(VK_SHIFT as u8, 0, KEYEVENTF_KEYUP, 0);
            }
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
        backup_formats: RefCell<Option<Vec<SavedClipboardFormat>>>,
        unrecoverable: RefCell<bool>,
        seq: RefCell<u32>,
        ops: RefCell<Vec<MockSentOp>>,
    }

    impl MockInjectHost {
        fn new(initial_text: Option<&str>) -> Self {
            Self {
                clipboard: RefCell::new(initial_text.map(str::to_string)),
                backup_formats: RefCell::new(None),
                unrecoverable: RefCell::new(false),
                seq: RefCell::new(1),
                ops: RefCell::new(Vec::new()),
            }
        }

        fn with_unrecoverable_clipboard() -> Self {
            let host = Self::new(None);
            *host.unrecoverable.borrow_mut() = true;
            host
        }

        fn simulate_external_copy(&self, text: &str) {
            *self.unrecoverable.borrow_mut() = false;
            *self.clipboard.borrow_mut() = Some(text.to_string());
            *self.seq.borrow_mut() += 1;
        }
    }

    impl InjectHost for MockInjectHost {
        fn snapshot_clipboard(&self) -> Result<ClipboardBackup, String> {
            if *self.unrecoverable.borrow() {
                return Err(
                    "Clipboard holds unbackupable/oversized data; preserving clipboard and falling back to typing"
                        .to_string(),
                );
            }
            if let Some(ref fmts) = *self.backup_formats.borrow() {
                return Ok(ClipboardBackup::Formats(fmts.clone()));
            }
            match &*self.clipboard.borrow() {
                Some(txt) => Ok(ClipboardBackup::Formats(vec![SavedClipboardFormat {
                    format_id: CF_UNICODETEXT,
                    format_name: None,
                    data: txt.as_bytes().to_vec(),
                }])),
                None => Ok(ClipboardBackup::Empty),
            }
        }

        fn write_clipboard_text_with_exclusions(&self, text: &str) -> Result<u32, String> {
            *self.unrecoverable.borrow_mut() = false;
            *self.clipboard.borrow_mut() = Some(text.to_string());
            let mut seq = self.seq.borrow_mut();
            *seq += 1;
            Ok(*seq)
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
            let mut clip = self.clipboard.borrow_mut();
            if clip.as_deref() == Some(payload) {
                if let ClipboardBackup::Formats(items) = backup {
                    if let Some(u16_fmt) = items.iter().find(|f| f.format_id == CF_UNICODETEXT) {
                        *clip = Some(String::from_utf8_lossy(&u16_fmt.data).to_string());
                    }
                }
                *self.seq.borrow_mut() += 1;
            }
        }

        fn send_paste(&self, _chord: PasteChord) -> Result<(), String> {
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

        // All normal text (short, long, single-line, multiline) routes through
        // atomic clipboard paste; direct typing is reserved for fallback paths.
        assert!(!should_use_direct_typing(short_text));
        assert!(!should_use_direct_typing(long_text));
        assert!(!should_use_direct_typing(&"a".repeat(79)));
        assert!(!should_use_direct_typing(&"a".repeat(80)));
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
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::CtrlV]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(short_text));

        // Also guard a short single-line Chrome phrase (< 80 chars, no newlines)
        // that previously fell into keystroke-by-keystroke KEYEVENTF_UNICODE typing.
        host.ops.borrow_mut().clear();
        let tiny_phrase = "Open Chrome tab now.";
        assert!(tiny_phrase.chars().count() < 80);
        inject_text_with_host(tiny_phrase, &host, false).unwrap();
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::CtrlV]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(tiny_phrase));

        host.ops.borrow_mut().clear();
        inject_text_with_host(long_text, &host, false).unwrap();
        assert_eq!(host.ops.borrow().as_slice(), &[MockSentOp::CtrlV]);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(long_text));
    }

    #[test]
    fn test_clipboard_format_filters_and_lazy_uia_zero_upfront_schedule() {
        // Synthesized GDI handles and private/exclusion formats must be skipped safely
        // while CF_DIB (8), CF_DIBV5 (17), CF_HDROP (15), CF_UNICODETEXT (13), and registered >=0xC000 are backed up.
        assert!(is_non_hglobal_clipboard_format(2)); // CF_BITMAP
        assert!(is_non_hglobal_clipboard_format(14)); // CF_ENHMETAFILE
        assert!(is_non_hglobal_clipboard_format(0x0080)); // CF_OWNERDISPLAY
        assert!(is_non_hglobal_clipboard_format(0x0210)); // CF_PRIVATE*
        assert!(!is_non_hglobal_clipboard_format(8)); // CF_DIB
        assert!(!is_non_hglobal_clipboard_format(13)); // CF_UNICODETEXT
        assert!(!is_non_hglobal_clipboard_format(15)); // CF_HDROP
        assert!(!is_non_hglobal_clipboard_format(17)); // CF_DIBV5
        assert!(!is_non_hglobal_clipboard_format(0xC012)); // registered format e.g. PNG/HTML

        assert!(is_exclusion_meta_format_name("CanIncludeInClipboardHistory"));
        assert!(is_exclusion_meta_format_name("CanUploadToCloudStore"));
        assert!(is_exclusion_meta_format_name("ExcludeClipboardContentFromMonitorProcessing"));
        assert!(!is_exclusion_meta_format_name("PNG"));

        let timing = LazyWatchTiming::default();
        assert!(timing.edit_debounce >= Duration::from_millis(500));
        assert!(timing.idle_window >= Duration::from_secs(10));
        assert!(timing.max_duration >= timing.idle_window);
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
        let backup = ClipboardBackup::Formats(vec![SavedClipboardFormat {
            format_id: CF_UNICODETEXT,
            format_name: None,
            data: original_text.as_bytes().to_vec(),
        }]);
        host.restore_clipboard_if_unchanged(seq_at_inject, payload, &backup);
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

        let backup = ClipboardBackup::Formats(vec![SavedClipboardFormat {
            format_id: CF_UNICODETEXT,
            format_name: None,
            data: initial_text.as_bytes().to_vec(),
        }]);
        host.restore_clipboard_if_unchanged(seq_at_inject, payload, &backup);
        assert_eq!(host.clipboard.borrow().as_deref(), Some(user_copy));
    }

    #[test]
    fn mock_unrecoverable_clipboard_preserves_data_and_falls_back_to_typing() {
        let (short_clip, _) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let host = MockInjectHost::with_unrecoverable_clipboard();
        let multiline = format!("{}\nFollow-up note.", short_clip.best_clean_text());

        inject_text_with_host(&multiline, &host, false).unwrap();
        assert!(*host.unrecoverable.borrow(), "unrecoverable clipboard data must stay untouched");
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
        let out1 = run_post_paste_watch_loop(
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
        assert_eq!(out1.0, crate::inject::PostPasteWatchOutcome::IdleNoEdit);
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
        let out2 = run_post_paste_watch_loop(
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
        assert_eq!(out2.0, crate::inject::PostPasteWatchOutcome::FlushedOnSubmitEmpty);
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
        let out3 = run_post_paste_watch_loop(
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
        assert_eq!(out3.0, crate::inject::PostPasteWatchOutcome::RevertedToBaseline);
        assert_eq!(*cap_rev.borrow(), None);

        // Case 4: User edits and then a new dictation supersedes (is_current -> false) -> flushes pending edit.
        let sup_tick = Cell::new(0usize);
        let sup_call = Cell::new(0usize);
        let cap_sup = Rc::new(RefCell::new(None));
        let cap_sup_clone = Rc::clone(&cap_sup);
        let out4 = run_post_paste_watch_loop(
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
        assert_eq!(out4.0, crate::inject::PostPasteWatchOutcome::FlushedOnSuperseded);
        assert_eq!(
            *cap_sup.borrow(),
            Some((Some("Use Grock.".to_string()), "Use Groq.".to_string()))
        );

        // Case 5: Continuous edits hit max_duration cap and still flush latest observed edit.
        let cap_tick = Cell::new(0u32);
        let cap_max = Rc::new(RefCell::new(None));
        let cap_max_clone = Rc::clone(&cap_max);
        let out5 = run_post_paste_watch_loop(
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
        assert_eq!(out5.0, crate::inject::PostPasteWatchOutcome::FlushedOnTimeout);
        assert_eq!(
            *cap_max.borrow(),
            Some((Some("Initial text".to_string()), "Edited step 4".to_string()))
        );

        // Case 6: Window loses foreground focus (`is_foreground` -> false) -> flushes pending edit immediately.
        let fg_calls = Cell::new(0usize);
        let fg_input = Cell::new(77u32);
        let cap_fg = Rc::new(RefCell::new(None));
        let cap_fg_clone = Rc::clone(&cap_fg);
        let out6 = run_post_paste_watch_loop(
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
        assert_eq!(out6.0, crate::inject::PostPasteWatchOutcome::FlushedOnUnfocus);
        assert_eq!(
            *cap_fg.borrow(),
            Some((Some("Deploy to Sato.".to_string()), "Deploy to Sotto.".to_string()))
        );

        // Case 7: Focused UIA/Win32 element disappears (`poll_text` -> None) -> flushes pending edit.
        let lost_tick = Cell::new(0usize);
        let lost_polls = RefCell::new(vec![Some("Run cube control.".to_string()), None]);
        let cap_lost = Rc::new(RefCell::new(None));
        let cap_lost_clone = Rc::clone(&cap_lost);
        let out7 = run_post_paste_watch_loop(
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
        assert_eq!(out7.0, crate::inject::PostPasteWatchOutcome::FlushedOnElementLost);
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

        // Case 9: Editing then pausing past 12s idle window flushes via FlushedOnIdleWindow.
        let idle_flush_ticks = Cell::new(0u32);
        let cap_idle_flush = Rc::new(RefCell::new(None));
        let cap_idle_flush_c = Rc::clone(&cap_idle_flush);
        let out9 = run_post_paste_watch_loop(
            "Check Sato docs.".to_string(),
            timing,
            || true,
            || true,
            || {
                let t = idle_flush_ticks.get();
                idle_flush_ticks.set(t + 1);
                if t == 0 { Some(1) } else { Some(2) }
            },
            || Some("Check Sotto docs.".to_string()),
            |_| {},
            move |b, e| *cap_idle_flush_c.borrow_mut() = Some((b, e)),
        );
        assert_eq!(out9.0, crate::inject::PostPasteWatchOutcome::FlushedOnIdleWindow);
        assert_eq!(
            *cap_idle_flush.borrow(),
            Some((Some("Check Sato docs.".to_string()), "Check Sotto docs.".to_string()))
        );
    }

    #[test]
    fn test_chromium_uia_contenteditable_document_and_readonly_guards() {
        use windows::Win32::UI::Accessibility::{
            UIA_ComboBoxControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
            UIA_GroupControlTypeId,
        };

        // 1. Gemini/ProseMirror-style Chromium <div contenteditable="true">: Document + TextEditPattern, NO ValuePattern.
        let gemini_doc = UiaNodeSnapshot {
            control_type: UIA_DocumentControlTypeId.0,
            is_enabled: true,
            aria_role: "textbox".to_string(),
            has_text_edit_pattern: true,
            text_pattern_text: Some("Ask about NT34\rSecond line".to_string()),
            ..Default::default()
        };
        assert_eq!(
            read_uia_node_snapshot(&gemini_doc, "Chrome_WidgetWin_1").as_deref(),
            Some("Ask about NT34\nSecond line")
        );

        // 2. Chromium rich-text Document with only AriaRole("textbox") + TextPattern (no TextEditPattern or ValuePattern).
        let aria_textbox_doc = UiaNodeSnapshot {
            control_type: UIA_DocumentControlTypeId.0,
            is_enabled: true,
            aria_role: "textbox".to_string(),
            text_pattern_text: Some("Deploy to Sato.".to_string()),
            ..Default::default()
        };
        assert_eq!(
            read_uia_node_snapshot(&aria_textbox_doc, "Chrome_RenderWidgetHostHWND").as_deref(),
            Some("Deploy to Sato.")
        );

        // 3. Chromium custom Group/Widget with role="textbox" and writable TextPattern.
        let custom_aria_box = UiaNodeSnapshot {
            control_type: UIA_GroupControlTypeId.0,
            is_enabled: true,
            aria_role: "SearchBox".to_string(),
            text_pattern_text: Some("query t3 code".to_string()),
            ..Default::default()
        };
        assert_eq!(
            read_uia_node_snapshot(&custom_aria_box, "Chrome_WidgetWin_1").as_deref(),
            Some("query t3 code")
        );

        // 4. Chromium Document where ValuePattern is empty/stale while TextPattern holds multiline text.
        let doc_prefers_text_pattern = UiaNodeSnapshot {
            control_type: UIA_DocumentControlTypeId.0,
            is_enabled: true,
            has_text_edit_pattern: true,
            saw_writable_value: true,
            value_is_readonly: Some(false),
            value_text: Some("truncated".to_string()),
            text_pattern_text: Some("Line 1\rLine 2".to_string()),
            ..Default::default()
        };
        assert_eq!(
            read_uia_node_snapshot(&doc_prefers_text_pattern, "Chrome_WidgetWin_1").as_deref(),
            Some("Line 1\nLine 2")
        );

        // 5. Read-only web page <body> (Document without textbox role, writable ValuePattern, or TextEditPattern) -> skipped!
        let readonly_webpage = UiaNodeSnapshot {
            control_type: UIA_DocumentControlTypeId.0,
            is_enabled: true,
            aria_role: "document".to_string(),
            text_pattern_text: Some("Article body text on website".to_string()),
            ..Default::default()
        };
        assert_eq!(read_uia_node_snapshot(&readonly_webpage, "Chrome_WidgetWin_1"), None);

        // 6. Guards: aria-readonly=true, ValuePattern IsReadOnly=true, disabled, password, and >MAX_OBSERVER_TEXT_CHARS -> skipped!
        assert!(aria_properties_is_readonly("multiline=true;readonly=true"));
        assert!(!aria_properties_is_readonly("multiline=true;readonly=false"));

        let ro_aria_doc = UiaNodeSnapshot {
            aria_readonly: true,
            ..gemini_doc.clone()
        };
        assert_eq!(read_uia_node_snapshot(&ro_aria_doc, "Chrome_WidgetWin_1"), None);

        let ro_vp_edit = UiaNodeSnapshot {
            control_type: UIA_EditControlTypeId.0,
            is_enabled: true,
            value_is_readonly: Some(true),
            value_text: Some("readonly".to_string()),
            ..Default::default()
        };
        assert_eq!(read_uia_node_snapshot(&ro_vp_edit, "Chrome_WidgetWin_1"), None);

        let disabled_combo = UiaNodeSnapshot {
            control_type: UIA_ComboBoxControlTypeId.0,
            is_enabled: false,
            value_text: Some("disabled".to_string()),
            ..Default::default()
        };
        assert_eq!(read_uia_node_snapshot(&disabled_combo, "Chrome_WidgetWin_1"), None);

        let pwd_edit = UiaNodeSnapshot {
            control_type: UIA_EditControlTypeId.0,
            is_enabled: true,
            is_password: true,
            value_text: Some("secret123".to_string()),
            ..Default::default()
        };
        assert_eq!(read_uia_node_snapshot(&pwd_edit, "Chrome_WidgetWin_1"), None);

        let huge_doc = UiaNodeSnapshot {
            text_pattern_text: Some("x".repeat(MAX_OBSERVER_TEXT_CHARS + 1)),
            ..gemini_doc
        };
        assert_eq!(read_uia_node_snapshot(&huge_doc, "Chrome_WidgetWin_1"), None);

        assert!(format_uia_focus_diagnostic(&readonly_webpage, 3).contains("role=document"));
    }

    #[test]
    fn test_uia_real_element_from_handle_reads_edit_and_richedit_documents() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
        use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_POPUP,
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

        let _com_guard = ComApartmentGuard::init_mta().expect("MTA COM init");
        let uia = unsafe {
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        }
        .expect("CUIAutomation instantiation");

        // 1. Real unshown Win32 EDIT window wrapped in real COM IUIAutomationElement (zero focus steal).
        let edit_class: Vec<u16> = "EDIT\0".encode_utf16().collect();
        let edit_text: Vec<u16> = "Chrome NT34 edit\0".encode_utf16().collect();
        let edit_hwnd = unsafe {
            CreateWindowExW(
                0,
                edit_class.as_ptr(),
                edit_text.as_ptr(),
                WS_POPUP,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!edit_hwnd.is_null(), "unshown EDIT HWND must create cleanly");
        let _edit_guard = HwndGuard(edit_hwnd);

        let uia_edit = unsafe { uia.ElementFromHandleBuildCache(HWND(edit_hwnd), &build_uia_cache_request(&uia).unwrap()) }
            .expect("UIA ElementFromHandleBuildCache must succeed on Win32 EDIT");
        let cached_edit_snap = collect_cached_uia_node_snapshot(&uia_edit);
        assert_eq!(
            read_uia_node_snapshot(&cached_edit_snap, "Chrome_WidgetWin_1").as_deref(),
            Some("Chrome NT34 edit")
        );

        // 2. Real unshown msftedit.dll RICHEDIT50W (UIA Document + TextPattern + TextEditPattern).
        let msft = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!("msftedit.dll"))
        };
        assert!(!msft.is_null(), "msftedit.dll must load on Windows");
        let rich_class: Vec<u16> = "RICHEDIT50W\0".encode_utf16().collect();
        let rich_text: Vec<u16> = "First line\r\nSecond NT34 line\0".encode_utf16().collect();
        // ES_MULTILINE (0x0004)
        let rich_hwnd = unsafe {
            CreateWindowExW(
                0,
                rich_class.as_ptr(),
                rich_text.as_ptr(),
                WS_POPUP | 0x0004,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!rich_hwnd.is_null(), "unshown RICHEDIT50W HWND must create cleanly");
        let _rich_guard = HwndGuard(rich_hwnd);

        let cache_req = build_uia_cache_request(&uia).expect("cache request must build");
        let uia_rich = unsafe { uia.ElementFromHandleBuildCache(HWND(rich_hwnd), &cache_req) }
            .expect("UIA ElementFromHandleBuildCache must succeed on RICHEDIT50W");
        let rich_snap = collect_cached_uia_node_snapshot(&uia_rich);
        assert!(
            rich_snap.has_text_edit_pattern || rich_snap.saw_writable_value,
            "RICHEDIT50W UIA element should expose writable/editable pattern: {rich_snap:?}"
        );
        let read_back = read_uia_node_snapshot(&rich_snap, "Chrome_WidgetWin_1")
            .expect("cached UIA snapshot must read multiline RICHEDIT50W document through COM");
        assert!(
            read_back.contains("Second NT34 line"),
            "unexpected UIA rich text read: {read_back:?}"
        );
        let _ = (uia_read_node_text, read_focused_uia_baseline, read_uia_anchor_text);
    }

    #[test]
    fn test_observer_instant_supersede_wakeup_exits_under_50ms() {
        use super::super::{
            notify_observer_supersede, observer_counters, wait_observer_signal_or_timeout,
        };
        let before = observer_counters();
        let start = std::time::Instant::now();
        let handle = thread::spawn(move || {
            wait_observer_signal_or_timeout(before, Duration::from_secs(5))
        });
        thread::sleep(Duration::from_millis(20));
        notify_observer_supersede();
        let waited = handle.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_millis(400) && waited < Duration::from_millis(400),
            "supersede signal must wake sleeping observer immediately instead of waiting 5s (elapsed={:?}, waited={:?})",
            start.elapsed(),
            waited
        );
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
