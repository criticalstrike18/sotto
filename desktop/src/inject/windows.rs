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
    keybd_event, SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, IsIconic,
    SendMessageTimeoutW, SetForegroundWindow, ShowWindow, GUITHREADINFO, SMTO_ABORTIFHUNG,
    SW_RESTORE, WM_GETTEXT, WM_GETTEXTLENGTH,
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
}

const CF_UNICODETEXT: u32 = 13;

/// Ensures the calling thread is attached to the active user input desktop.
/// On Windows, background threads (Tokio workers, spawned threads, CLI subshells)
/// may run on a secondary desktop context where SendInput is blocked with
/// ERROR_ACCESS_DENIED (5). Attaching to OpenInputDesktop grants interactive input rights.
pub fn attach_input_desktop() {
    thread_local! {
        static CURRENT_DESK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }

    CURRENT_DESK.with(|cell| {
        if cell.get() == 0 {
            unsafe {
                let desk = OpenInputDesktop(0, 0, 0x01FF); // GENERIC_ALL
                if desk != 0 {
                    let ok = SetThreadDesktop(desk);
                    if ok != 0 {
                        cell.set(desk);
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

/// Reads the current text buffer from a focused classic Win32 text control (`Edit`,
/// `RichEdit`, `Scintilla`) using `SendMessageTimeoutW` without enabling heavyweight
/// Chromium/UIA accessibility trees. Returns `None` for Chromium/Electron/terminals/
/// elevated windows or buffers larger than 16 KB.
fn read_focused_edit_control_snapshot(target_hwnd: isize) -> Option<(isize, String)> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return None;
        }
        if target_hwnd != 0 && (fg as isize) != target_hwnd {
            return None;
        }
        let mut pid: u32 = 0;
        let tid = GetWindowThreadProcessId(fg, &mut pid);
        if tid == 0 {
            return None;
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gti) == 0 || gti.hwndFocus.is_null() {
            return None;
        }
        let focus_hwnd = gti.hwndFocus;
        let mut class_buf = [0u16; 64];
        let class_len = GetClassNameW(focus_hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if class_len <= 0 {
            return None;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
        if !super::is_supported_win32_edit_class(&class_name) {
            return None;
        }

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
            || text_len == 0
            || text_len > 16_384
        {
            return None;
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
            || copied == 0
        {
            return None;
        }
        let end = copied.min(buf.len().saturating_sub(1));
        Some((focus_hwnd as isize, String::from_utf16_lossy(&buf[..end])))
    }
}

/// Observes a just-pasted Win32 text control for up to ~12s on a one-shot bounded
/// thread **only** if a classic editable control echoed the pasted text right after paste.
/// Chromium/Electron/terminal targets exit in `<0.1ms` with zero threads and zero idle RAM.
pub fn spawn_post_paste_observer<F>(
    target_hwnd: isize,
    pasted_text: String,
    is_current: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    on_edit: F,
) where
    F: FnOnce(Option<String>, String) + Send + 'static,
{
    let needle = pasted_text.trim().to_string();
    if needle.is_empty() || !is_current() {
        return;
    }
    let Some((anchor_focus_hwnd, baseline)) = read_focused_edit_control_snapshot(target_hwnd)
    else {
        return;
    };
    if !baseline.contains(&needle) {
        return;
    }

    let _ = thread::Builder::new()
        .name("sotto-auto-learn-watch".to_string())
        .spawn(move || {
            let mut last_edited: Option<String> = None;
            for _ in 0..10 {
                thread::sleep(Duration::from_millis(1200));
                if !is_current() {
                    return;
                }
                match read_focused_edit_control_snapshot(target_hwnd) {
                    Some((cur_focus, latest)) if cur_focus == anchor_focus_hwnd => {
                        if latest != baseline {
                            if last_edited.as_deref() == Some(latest.as_str()) {
                                on_edit(Some(baseline), latest);
                                return;
                            }
                            last_edited = Some(latest);
                        }
                    }
                    _ => {
                        if let Some(edited) = last_edited {
                            on_edit(Some(baseline), edited);
                        }
                        return;
                    }
                }
            }
            if let Some(edited) = last_edited {
                on_edit(Some(baseline), edited);
            }
        });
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
    let ptr = GlobalLock(hdata) as *const u16;
    if ptr.is_null() {
        return None;
    }
    let mut len = 0;
    while *ptr.add(len) != 0 {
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
        if ch == '\n' as u16 {
            // Carriage return / newline handling
            inputs.push(key_input_unicode(13, false));
            inputs.push(key_input_unicode(13, true));
        } else {
            inputs.push(key_input_unicode(ch, false));
            inputs.push(key_input_unicode(ch, true));
        }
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

    static CLIPBOARD_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    #[ignore = "Interacts with live Windows clipboard and SendInput Ctrl+V; run explicitly with -- --ignored"]
    fn test_clipboard_read_write_restore() {
        let _guard = CLIPBOARD_TEST_MUTEX.lock().unwrap();
        attach_input_desktop();

        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let original_text = short_clip.best_clean_text();
        if open_win32_clipboard_with_retry(10, 10) {
            unsafe {
                EmptyClipboard();
                let _ = set_clipboard_unicode_text(original_text);
                CloseClipboard();
            }
        }

        let inject_text_content = long_clip.best_clean_text();
        let res = inject_clipboard(inject_text_content);
        assert!(res.is_ok(), "inject_clipboard should succeed: {:?}", res.err());

        // Immediately after injection, clipboard should have our content
        if open_win32_clipboard_with_retry(10, 10) {
            let current = unsafe { get_clipboard_unicode_text() }.unwrap_or_default();
            assert_eq!(current, inject_text_content);
            unsafe { CloseClipboard(); }
        }

        // Sleep to let background thread restore original (800ms + buffer)
        thread::sleep(Duration::from_millis(950));

        if open_win32_clipboard_with_retry(10, 10) {
            let restored = unsafe { get_clipboard_unicode_text() }.unwrap_or_default();
            assert_eq!(restored, original_text);
            unsafe { CloseClipboard(); }
        }
    }

    #[test]
    #[ignore = "Interacts with live Windows clipboard and SendInput Ctrl+V; run explicitly with -- --ignored"]
    fn test_clipboard_sequence_abort_on_external_change() {
        let _guard = CLIPBOARD_TEST_MUTEX.lock().unwrap();
        attach_input_desktop();

        let (short_clip, long_clip) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let initial_text = short_clip.best_clean_text();
        if open_win32_clipboard_with_retry(10, 10) {
            unsafe {
                EmptyClipboard();
                let _ = set_clipboard_unicode_text(initial_text);
                CloseClipboard();
            }
        }

        let payload = long_clip.best_clean_text();
        let res = inject_clipboard(payload);
        assert!(res.is_ok());

        // Simulate user copying something new 100ms later
        thread::sleep(Duration::from_millis(100));
        let user_copy = "User copied a different snippet while dictation pasted";
        if open_win32_clipboard_with_retry(10, 10) {
            unsafe {
                EmptyClipboard();
                let _ = set_clipboard_unicode_text(user_copy);
                CloseClipboard();
            }
        }

        // Sleep past the 800ms restoration window
        thread::sleep(Duration::from_millis(850));

        // Clipboard MUST still contain user_copy, NOT revert to initial_text!
        if open_win32_clipboard_with_retry(10, 10) {
            let final_content = unsafe { get_clipboard_unicode_text() }.unwrap_or_default();
            unsafe { CloseClipboard(); }
            assert_eq!(final_content, user_copy, "Restoration must abort when sequence number changes");
        }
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
    #[ignore = "Sends live OS SendInput keystrokes to focused window; run explicitly with -- --ignored"]
    fn test_typing_fallback_sendinput() {
        attach_input_desktop();
        let (short_clip, _) = crate::eval_fixtures::pick_short_and_long_texts_or_fallback();
        let res = inject_type(short_clip.best_clean_text());
        assert!(res.is_ok(), "inject_type should succeed: {:?}", res.err());
    }
}
