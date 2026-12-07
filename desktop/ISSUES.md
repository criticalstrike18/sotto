# Active Desktop Issues & Architectural Solutions

## Issue: Staggered Text Appearance ("First Few Words, Then the Rest") When Inserting at Cursor in Chrome / Chromium Apps

### 1. Exact Issue
After finishing a dictation—most noticeably inside Google Chrome (`Chrome_WidgetWin_1` / `Chrome_RenderWidgetHostHWND`) and Chromium/Electron editors—inserted text can appear in two visible phases: the first few words appear at the cursor, followed briefly by the rest of the transcript, rather than appearing instantaneously as a single atomic paste.

### 2. Root Cause Analysis
Two mechanisms in `desktop/src/inject/windows.rs` combined to cause visible progressive rendering in Chrome/Chromium:

1. **Keystroke-by-Keystroke `SendInput` for Short Takes (`< 80` chars):**
   - `should_use_direct_typing()` previously routed every single-line transcript shorter than 80 characters through `inject_type()` instead of clipboard paste.
   - `inject_type()` translates the transcript into up to `~158` sequential `KEYEVENTF_UNICODE` key-down/key-up events in `SendInput`.
   - Chrome and rich JavaScript editors (React controlled inputs, ProseMirror, CodeMirror, Lexical) process synthetic keyboard events sequentially across main-thread frames, firing individual input/reconciliation/layout passes. Visually, the first few words commit immediately while the remaining key events catch up frames later.
2. **Immediate `0 ms` UIA Accessibility Probe on Paste (`UIA_SETTLE_DELAYS_MS`):**
   - Right after `inject_text_with_target()` fires `Ctrl+V`, `maybe_observe_post_paste_correction()` spawns the Auto-Learn post-paste observer (`spawn_post_paste_observer_with_outcome`).
   - `UIA_SETTLE_DELAYS_MS` began at `0 ms` (`&[0, 120, 250, 450]`), instantiating `IUIAutomation` and calling `GetFocusedElement()` + `DocumentRange().GetText()` against Chromium's accessibility tree on the exact millisecond Chrome was committing and painting the paste on its main/renderer IPC thread.

---

### 3. End-to-End System Architecture

The cursor-injection and post-paste observation pipeline works together as a single atomic flow:

1. **Focus Capture & Non-Stealing HUD (`main.rs` + `inject/windows.rs`):**
   - `start_dictation()` captures `GetForegroundWindow()` (`target_hwnd`) before updating UI state, and `FloatingPillWindow` uses `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` so recording and waking from idle never steal keyboard focus from Chrome or other editors.
   - Before injecting, `transfer_foreground_focus(target_hwnd)` verifies focus via `AttachThreadInput` when needed without triggering Windows taskbar flash.
2. **Atomic Clipboard-First Injection (`inject/windows.rs`):**
   - `should_use_direct_typing()` returns `false` for all normal text so every transcript—whether 2 words or multiple paragraphs—uses `inject_clipboard_with_host()`.
   - Before writing `CF_UNICODETEXT`, `snapshot_clipboard_text()` checks the active clipboard:
     - Existing text is saved and restored `800 ms` later (`restore_clipboard_text_if_unchanged`) only if `GetClipboardSequenceNumber()` proves the user did not copy anything else in the meantime.
     - Non-text clipboard items (images, copied files) are left untouched and trigger the `inject_type()` (`KEYEVENTF_UNICODE`) fallback cleanly.
   - `write_clipboard_text_with_exclusions()` attaches `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudClipboard = 0`, and `ExcludeClipboardContentFromMonitorProcessing = 1` so dictated text never pollutes Windows Clipboard History (`Win+V`) or cloud clipboard sync.
   - After a `40 ms` `settle_clipboard()` window, `send_ctrl_combo(VK_V)` force-releases any residual trigger modifiers (`Ctrl`, `Shift`, `Alt`, `Win`) and sends a single `Ctrl+V` (`1` browser `paste` event, `1` editor state update, `1` undo entry).
3. **Settled Post-Paste Observer (`UIA_SETTLE_DELAYS_MS = &[120, 250, 450]`):**
   - Starting the first `read_focused_uia_baseline()` check at `120 ms` ensures Chrome/Electron finishes committing and painting the pasted text before UI Automation touches the renderer accessibility tree.
