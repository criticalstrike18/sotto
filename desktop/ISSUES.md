# Active Desktop Issues & Architectural Solutions

## Issue: Staggered Text Appearance ("First Few Words, Then the Rest") & Chromium Accessibility Contention

### 1. Exact Issue
After finishing a dictation—most noticeably inside Google Chrome (`Chrome_WidgetWin_1` / `Chrome_RenderWidgetHostHWND`) and Chromium/Electron editors (including T3 Code)—inserted text could appear in two visible phases (first few words painting before the remainder pops in), or subsequent edits/scrolls in that tab could stutter.

### 2. Root Cause Analysis
Two mechanisms combined to cause progressive rendering and browser/Electron contention:

1. **Keystroke-by-Keystroke `SendInput` (`KEYEVENTF_UNICODE`) Paths:**
   - `should_use_direct_typing()` previously routed every single-line transcript shorter than 80 characters through `inject_type()`.
   - Even after disabling that short-take branch, non-text clipboard contents (screenshots, images, copied files) caused `snapshot_clipboard_text()` to fail and fall back to `inject_type()` (emitting sequential `KEYEVENTF_UNICODE` events and converting newlines to carriage return `13`).
2. **Upfront / Polling Chromium UI Automation (`IUIAutomation`):**
   - Calling `IUIAutomation` immediately after paste (`0 ms` / `120 ms`) and holding COM handles across an `800 ms` polling loop woke Chromium's renderer accessibility engine (`AXMode`) on **100% of dictations**—even unedited takes—and blocked Chromium's `AutoDisableAccessibility` timer from turning renderer accessibility back off after inactivity.

---

### 3. Permanent End-to-End Architecture

1. **Cross-Platform `InjectHost` & Multi-Format Atomic Clipboard (`inject/mod.rs` + `inject/windows.rs`):**
   - `should_use_direct_typing()` returns `false` for all normal text; `InjectHost` lives in `inject/mod.rs` so Windows, macOS, and Linux backends share identical clipboard backup, paste routing, and test contracts.
   - `snapshot_clipboard()` backs up all restorable `HGLOBAL` formats (`CF_UNICODETEXT`, `HTML Format`, `Rich Text Format`, `CF_DIB`, `CF_DIBV5`, `PNG`, `CF_HDROP`, up to 24 MB) while skipping non-HGLOBAL/synthesized GDI handles and exclusion metadata. Images, files, and rich text on the clipboard no longer trigger `KEYEVENTF_UNICODE` fallback.
   - `write_clipboard_exclusion_flags()` sets `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudStore = 0`, and `ExcludeClipboardContentFromMonitorProcessing = 1`.
   - `paste_chord_for_class()` routes terminal windows (`ConsoleWindowClass`, `CASCADIA_HOSTING_WINDOW_CLASS`, etc.) to `Ctrl+Shift+V` and standard windows to `Ctrl+V`.
   - `transfer_foreground_focus()` restores foreground activation via `SetForegroundWindow` without overwriting child control focus via `SetFocus` on the outer frame window.
2. **Zero-Poll, Edit-Triggered Auto-Learn Observer (`inject/mod.rs`, `hotkey/windows.rs`, `inject/windows.rs`, `cleaner/auto_learn.rs`):**
   - **Zero UIA during or right after paste:** Chromium/Electron (`UiAutomation`) targets execute `0` COM/UIA calls on attach and `0` UIA calls on idle, immediate `Enter` submit (`SubmittedNoEdit`), focus loss (`UnfocusedNoEdit`), or starting a new dictation (`SupersededNoEdit`).
   - **Instant supersede wakeup:** Starting a new dictation bumps `OBSERVER_GEN` and calls `notify_observer_supersede()`, waking the waiting observer immediately via `Condvar` (< 1 ms).
   - **Non-logging edit gate:** `WH_KEYBOARD_LL` checks an atomic `is_observer_hook_armed()` flag without recording characters, classifying only anonymous editing keys (ignoring injected events, modifiers, navigation, `Esc`, `Alt+Tab`, `Ctrl+C`) and `Enter` submits.
   - **Single batched read + immediate teardown:** Only after actual editing keys settle (`750 ms` debounce, or immediate `Enter`/supersede after an edit) does `read_focused_uia_once_cached()` run a single `IUIAutomationCacheRequest` round-trip (`GetFocusedElementBuildCache` / `GetParentElementBuildCache`) and immediately drop all UIA/COM handles (`CoUninitialize`) so Chromium's `AutoDisableAccessibility` can spin accessibility back down.
   - **No-baseline prefix/suffix isolation:** `locate_and_extract_post_paste_diff(..., None, ...)` isolates boundary replacements cleanly when pre-existing draft text surrounds the pasted span, and explicit outcomes (`SubmittedClearedAfterEdit`, `UnfocusedBeforeCapture`, `uia_queries`) surface remaining fast-submit/fast-switch edge cases in telemetry.
