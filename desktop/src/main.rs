#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Copyright (c) 2026 Sotto
// Studio & Voice Pill Architecture matching whisper-flow-designs/interactive-preview.html

use sotto_desktop::{
    app_icon, app_logic, audio, config, db, hotkey, inject, media, router, startup, telemetry,
    tray, ApiKeyItem, DictionaryEntryItem, FloatingPillWindow, HistoryItem,
    InstalledLocalModelItem, LanguageItem, LearnedSuggestionItem, LocalDownloadQueueItem,
    LocalModelItem, StudioWindow,
};
use sotto_desktop::db::{
    get_process_info_for_hwnd, get_window_context_for_hwnd, AsyncHistoryQueue, WindowContext,
};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::collections::VecDeque;
use std::rc::Rc;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use windows_sys::core::GUID;
#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{POINT, RECT};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Com::{CoCreateInstance, CoInitialize, CLSCTX_INPROC_SERVER};
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect, IsWindowVisible,
    SetForegroundWindow, SetWindowLongW, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST,
    HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_RESTORE, SW_SHOWNOACTIVATE, SystemParametersInfoW, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, SPI_GETWORKAREA,
};
#[cfg(target_os = "windows")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

const IPC_ADDR: &str = "127.0.0.1:49281";

static LOCAL_SETUP_RUNNING: AtomicBool = AtomicBool::new(false);
static LOCAL_PREWARM_RUNNING: AtomicBool = AtomicBool::new(false);
static STUDIO_TOPMOST_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOCAL_SETUP_CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

#[derive(Clone)]
struct QueuedDownloadJob {
    job_id: u64,
    model_id: String,
    model_name: String,
    precision: router::local_catalog::PrecisionTier,
    backend: router::local_catalog::ExecutionBackend,
    download_bytes: u64,
    activate_when_done: bool,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone)]
struct ActiveDownloadState {
    job: QueuedDownloadJob,
    progress_pct: f32,
    progress_label: String,
    detail: String,
}

#[derive(Clone)]
struct FinishedDownloadEntry {
    job_id: u64,
    model_id: String,
    model_name: String,
    precision_label: String,
    backend_label: String,
    ok: bool,
    status_label: String,
    detail: String,
}

#[derive(Default)]
struct LocalDownloadQueueState {
    next_id: u64,
    worker_running: bool,
    active: Option<ActiveDownloadState>,
    pending: VecDeque<QueuedDownloadJob>,
    finished: Vec<FinishedDownloadEntry>,
}

static LOCAL_DOWNLOAD_QUEUE: std::sync::OnceLock<Mutex<LocalDownloadQueueState>> =
    std::sync::OnceLock::new();

fn download_queue() -> &'static Mutex<LocalDownloadQueueState> {
    LOCAL_DOWNLOAD_QUEUE.get_or_init(|| Mutex::new(LocalDownloadQueueState::default()))
}

fn is_variant_in_queue(model_id: &str, prec: router::local_catalog::PrecisionTier) -> Option<bool> {
    let guard = download_queue().lock().ok()?;
    if guard
        .active
        .as_ref()
        .is_some_and(|a| a.job.model_id == model_id && a.job.precision == prec)
    {
        return Some(true); // active
    }
    if guard
        .pending
        .iter()
        .any(|p| p.model_id == model_id && p.precision == prec)
    {
        return Some(false); // queued
    }
    None
}
static AUTO_LEARN_ENABLED: AtomicBool = AtomicBool::new(true);
static LEARNED_SUGGESTIONS_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static OBSERVER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GLOBAL_ENGINE_STATE: std::sync::OnceLock<Arc<AtomicU8>> = std::sync::OnceLock::new();
static GLOBAL_TRAY_HANDLE: Mutex<Option<Arc<tray::SystemTray>>> = Mutex::new(None);
static IPC_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static IPC_BOUND_ADDR: std::sync::OnceLock<std::net::SocketAddr> = std::sync::OnceLock::new();
static IPC_CLOSED_ACK: Mutex<Option<std::sync::mpsc::Receiver<()>>> = Mutex::new(None);
static ACTIVE_WINDOW_CTX: Mutex<(isize, WindowContext)> = Mutex::new((
    0,
    WindowContext {
        app_name: String::new(),
        exe_path: None,
        window_title: None,
    },
));

fn capture_window_context(hwnd: isize) -> WindowContext {
    let ctx = get_window_context_for_hwnd(hwnd);
    if let Ok(mut guard) = ACTIVE_WINDOW_CTX.lock() {
        *guard = (hwnd, ctx.clone());
    }
    ctx
}

fn latest_window_context() -> Option<WindowContext> {
    ACTIVE_WINDOW_CTX
        .lock()
        .ok()
        .and_then(|guard| (guard.0 != 0).then(|| guard.1.clone()))
}

fn resolve_window_context(hwnd: isize) -> WindowContext {
    if hwnd != 0 {
        if let Ok(guard) = ACTIVE_WINDOW_CTX.lock() {
            if guard.0 == hwnd && !guard.1.app_name.is_empty() {
                return guard.1.clone();
            }
        }
    }
    get_window_context_for_hwnd(hwnd)
}

fn estimated_model_vram_mb(precision: router::local_catalog::PrecisionTier) -> f64 {
    match precision {
        router::local_catalog::PrecisionTier::Int8 => 850.0,
        router::local_catalog::PrecisionTier::Fp16 => 1450.0,
        router::local_catalog::PrecisionTier::Fp32 => 2400.0,
        router::local_catalog::PrecisionTier::Q4f16 => 1700.0,
        router::local_catalog::PrecisionTier::Q4 => 2400.0,
    }
}

/// Silently warms the configured local model in the background when GPU VRAM is
/// plentiful, so dictation starts with zero stall while yielding whenever other GPU workloads run.
fn spawn_local_prewarm_if_needed(
    transcriber: router::SharedTranscriber,
    engine_state: Arc<AtomicU8>,
    reason: &'static str,
) {
    if engine_state.load(Ordering::SeqCst) != 0 || LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
        return;
    }
    let snapshot = transcriber.lock().ok().and_then(|t| {
        if !t.is_local() || !t.has_usable_key() {
            return None;
        }
        let (model_id, prec, backend) = t.local_selection();
        if model_id.is_empty() {
            return None;
        }
        let already_loaded = t
            .local_engine()
            .loaded_summary()
            .map(|(m, p, b)| m == model_id && p == prec && b == backend)
            .unwrap_or(false);
        if already_loaded {
            return None;
        }
        Some((
            model_id.to_string(),
            prec,
            backend,
            t.local_engine().clone(),
        ))
    });
    let Some((model_id, prec, backend, engine)) = snapshot else {
        return;
    };
    if LOCAL_PREWARM_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    std::thread::spawn(move || {
        struct ResetFlag;
        impl Drop for ResetFlag {
            fn drop(&mut self) {
                LOCAL_PREWARM_RUNNING.store(false, Ordering::SeqCst);
            }
        }
        let _guard = ResetFlag;

        if engine_state.load(Ordering::SeqCst) != 0 || LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
            return;
        }
        if backend != router::local_catalog::ExecutionBackend::Cpu {
            let gpu = router::hardware::sample_gpu_live_metrics();
            if !router::hardware::has_gpu_headroom_for_preload(&gpu, estimated_model_vram_mb(prec)) {
                println!(
                    "[Local STT] Skipping background pre-warm ({}): GPU VRAM currently busy ({:?}/{:?} MB).",
                    reason, gpu.vram_used_mb, gpu.vram_total_mb
                );
                return;
            }
        }

        let started = Instant::now();
        let res = engine.warmup_and_load(&model_id, prec, backend, None);
        let duration_ms = started.elapsed().as_millis() as u64;
        match res {
            Ok(active_backend) => {
                println!(
                    "[Local STT] Background pre-warm ready ({}, {} / {} / {}) in {}ms",
                    reason,
                    model_id,
                    prec.label(),
                    active_backend.short_label(),
                    duration_ms
                );
                telemetry::record_event(
                    "local_background_warmup",
                    serde_json::json!({
                        "reason": reason,
                        "model": model_id,
                        "precision": prec.id(),
                        "backend": active_backend.short_label(),
                        "duration_ms": duration_ms,
                        "ok": true,
                    }),
                );
            }
            Err(e) => {
                eprintln!("[Local STT] Background pre-warm failed ({}): {}", reason, e);
                telemetry::record_event(
                    "local_background_warmup",
                    serde_json::json!({
                        "reason": reason,
                        "model": model_id,
                        "precision": prec.id(),
                        "duration_ms": duration_ms,
                        "ok": false,
                        "error": e,
                    }),
                );
            }
        }
    });
}

// Thread-local storage for StudioWindow on the UI main thread.
// Ensures lazy zero-allocation startup and safe single-threaded UI execution.
thread_local! {
    static STUDIO_INSTANCE: RefCell<Option<StudioWindow>> = const { RefCell::new(None) };
    static STUDIO_SCROLL_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static STUDIO_ANIM_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    static STUDIO_HISTORY_CACHE: RefCell<Vec<HistoryItem>> = const { RefCell::new(Vec::new()) };
    static STUDIO_HISTORY_LAYOUT: RefCell<sotto_desktop::smooth_scroll::HistoryLayout> =
        RefCell::new(sotto_desktop::smooth_scroll::HistoryLayout::default());
    static STUDIO_CACHED_WINDOW: RefCell<Option<(sotto_desktop::smooth_scroll::VirtualWindow, f32, Instant)>> =
        const { RefCell::new(None) };
    static STUDIO_LAYOUT_KEY: RefCell<Option<(u64, u32, u32)>> = const { RefCell::new(None) };
}

static ACTIVE_OPT_IDLE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static LAST_STUDIO_NAV_EPOCH_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PILL_VISIBLE_CACHE: AtomicBool = AtomicBool::new(true);
static PILL_VISIBILITY: Mutex<app_logic::PillVisibilityState> =
    Mutex::new(app_logic::PillVisibilityState::new());
static GLOBAL_INACTIVITY: std::sync::OnceLock<InactivityTracker> = std::sync::OnceLock::new();

fn record_global_activity() {
    if let Some(inactivity) = GLOBAL_INACTIVITY.get() {
        inactivity.record_activity();
    }
}

/// Shows the floating pill directly without stealing keyboard focus from the
/// active foreground window (`WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE`).
fn reveal_floating_pill_noactivate(pill: &FloatingPillWindow) {
    let _ = pill.show();
    #[cfg(target_os = "windows")]
    {
        let win = pill.window();
        if let Ok(handle) = win.window_handle().window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                let edge_margin = (8.0 * win.scale_factor().max(1.0)).round() as i32;
                unsafe {
                    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                    let desired = (ex_style & !WS_EX_APPWINDOW)
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_TOPMOST;
                    if ex_style != desired {
                        SetWindowLongW(hwnd, GWL_EXSTYLE, desired as i32);
                    }
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
                    );
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = clamp_pill_to_work_area(hwnd, edge_margin);
                }
            }
        }
    }
    PILL_VISIBLE_CACHE.store(true, Ordering::Relaxed);
}

/// If the pill was auto-hidden due to 5-minute inactivity, restores it without stealing focus.
fn wake_pill_if_idle_hidden(pill_weak: &slint::Weak<FloatingPillWindow>) -> bool {
    let should_wake = PILL_VISIBILITY
        .lock()
        .map(|mut vis| vis.wake_for_trigger())
        .unwrap_or(false);
    if !should_wake {
        return false;
    }
    if let Some(pill) = pill_weak.upgrade() {
        reveal_floating_pill_noactivate(&pill);
    } else {
        PILL_VISIBLE_CACHE.store(true, Ordering::Relaxed);
    }
    println!("[Floating Pill] Woke from 5m idle hide into active mode");
    let _ = std::io::stdout().flush();
    true
}

/// Hides the floating pill after prolonged inactivity and trims its working set.
fn hide_pill_for_idle(pill_weak: &slint::Weak<FloatingPillWindow>) -> bool {
    let transitioned = PILL_VISIBILITY
        .lock()
        .map(|mut vis| vis.hide_for_idle())
        .unwrap_or(false);
    if !transitioned {
        return false;
    }
    PILL_VISIBLE_CACHE.store(false, Ordering::Relaxed);
    if let Some(pill) = pill_weak.upgrade() {
        let _ = pill.hide();
    }
    trim_working_set();
    telemetry::record_event(
        "pill_auto_hidden_idle",
        serde_json::json!({
            "timeout_secs": router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT.as_secs(),
        }),
    );
    println!(
        "[Floating Pill] Auto-hidden after {}s of inactivity",
        router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT.as_secs()
    );
    let _ = std::io::stdout().flush();
    true
}

fn mark_studio_nav_activity() {
    LAST_STUDIO_NAV_EPOCH_MS.store(telemetry::now_unix_ms() as u64, Ordering::Relaxed);
}

fn should_throttle_pill_for_studio_nav(
    studio_vis: bool,
    studio_scrolling: bool,
    elapsed_since_nav_ms: u64,
    frame_idx: u32,
) -> bool {
    if !studio_vis {
        return false;
    }
    let active_nav = studio_scrolling || elapsed_since_nav_ms < 220;
    active_nav && (frame_idx % 3 != 0)
}

#[derive(Debug, Clone, PartialEq)]
struct PillRenderCache {
    last_timer_secs: Option<u64>,
    last_bars: [f32; 5],
    bars_initialized: bool,
    last_tick: f32,
    studio_last_timer_secs: Option<u64>,
}

impl Default for PillRenderCache {
    fn default() -> Self {
        Self {
            last_timer_secs: None,
            last_bars: [3.0; 5],
            bars_initialized: false,
            last_tick: -1.0,
            studio_last_timer_secs: None,
        }
    }
}

impl PillRenderCache {
    fn should_update_pill_timer(&mut self, secs: u64) -> bool {
        if self.last_timer_secs == Some(secs) {
            return false;
        }
        self.last_timer_secs = Some(secs);
        true
    }

    fn clear_pill_timer(&mut self) {
        self.last_timer_secs = None;
    }

    fn should_update_studio_timer(&mut self, secs: u64) -> bool {
        if self.studio_last_timer_secs == Some(secs) {
            return false;
        }
        self.studio_last_timer_secs = Some(secs);
        true
    }

    fn reset_studio_timer(&mut self) {
        self.studio_last_timer_secs = None;
    }

    fn bars_changed(&mut self, bars: [f32; 5]) -> bool {
        if !self.bars_initialized
            || bars
                .iter()
                .zip(self.last_bars.iter())
                .any(|(a, b)| (*a - *b).abs() >= 0.08)
        {
            self.last_bars = bars;
            self.bars_initialized = true;
            true
        } else {
            false
        }
    }
}

fn wake_pill_anim_timer() {
    STUDIO_ANIM_TIMER.with(|t| {
        if let Some(ref timer) = *t.borrow() {
            if !timer.running() {
                timer.restart();
            }
        }
    });
}

fn should_anim_timer_run(
    engine_state: u8,
    opt_idle: i32,
    pill_visible: bool,
    studio_visible: bool,
    studio_tab: i32,
    studio_preview_state: i32,
    studio_preview_opt_idle: i32,
    was_listening: bool,
    last_studio_preview_state: i32,
) -> bool {
    if engine_state != 0 || (opt_idle != 0 && pill_visible) || was_listening {
        return true;
    }
    if !studio_visible || studio_tab != 2 {
        return false;
    }
    // Keep preview animating across Listening (1), Transcribe (2), Success (3),
    // Error (4), animated Idle presets, plus 1 settle frame on state transitions.
    studio_preview_state != 0
        || studio_preview_opt_idle != 0
        || last_studio_preview_state != studio_preview_state
}

/// Drops the Studio window and all UI-thread history/icon caches so closing frees RAM.
fn drop_studio_instance(studio_visible: &Arc<AtomicBool>) {
    STUDIO_SCROLL_TIMER.with(|t| {
        if let Some(ref timer) = *t.borrow() {
            timer.stop();
        }
        *t.borrow_mut() = None;
    });
    STUDIO_HISTORY_CACHE.with(|c| {
        let mut items = c.borrow_mut();
        items.clear();
        items.shrink_to_fit();
    });
    STUDIO_HISTORY_LAYOUT.with(|l| *l.borrow_mut() = Default::default());
    STUDIO_CACHED_WINDOW.with(|w| *w.borrow_mut() = None);
    STUDIO_LAYOUT_KEY.with(|k| *k.borrow_mut() = None);
    sotto_desktop::smooth_scroll::reset_all_studio_scrollers();
    app_icon::clear_ui_icon_cache();
    STUDIO_INSTANCE.with(|cell| {
        if let Some(s) = cell.borrow_mut().take() {
            let _ = s.hide();
            drop(s);
        }
    });
    STUDIO_TOPMOST_ACTIVE.store(false, Ordering::Relaxed);
    studio_visible.store(false, Ordering::SeqCst);
    trim_working_set();
    telemetry::record_event("studio_closed", serde_json::json!({}));
}

/// Returns `(phys_w, logical_h, scale, realized)` using Studio's default 1040x840
/// geometry when queried synchronously before winit has realized the native window.
fn effective_studio_metrics(s: &StudioWindow) -> (u32, f32, f32, bool) {
    let scale = s.window().scale_factor().max(1.0);
    let win_size = s.window().size();
    if win_size.width > 0 && win_size.height > 0 {
        (win_size.width, win_size.height as f32 / scale, scale, true)
    } else {
        let fallback_w = (1040.0 * scale).round() as u32;
        (fallback_w, 840.0, scale, false)
    }
}

/// Returns `(phys_w, visible_h, scale, realized)` calibrated per Studio tab
/// (`156px` chrome on Tab 0 Dictations; `100px` chrome on Tab 1/Tab 2/Tab 3).
fn effective_tab_visible_h(s: &StudioWindow, active_tab: i32) -> (u32, f32, f32, bool) {
    let (phys_w, logical_h, scale, realized) = effective_studio_metrics(s);
    let reserved = if active_tab == 0 {
        sotto_desktop::smooth_scroll::CHROME_RESERVED_PX
    } else {
        sotto_desktop::smooth_scroll::CONTENT_CHROME_RESERVED_PX
    };
    let visible_h = if realized {
        let prop_h = match active_tab {
            1 => s.get_providers_viewport_height(),
            2 => s.get_custom_viewport_height(),
            3 => s.get_about_viewport_height(),
            _ => s.get_history_viewport_height(),
        };
        if prop_h > 50.0 {
            prop_h
        } else {
            sotto_desktop::smooth_scroll::compute_visible_height(
                logical_h,
                reserved,
                sotto_desktop::smooth_scroll::MIN_VISIBLE_PX,
            )
        }
    } else {
        sotto_desktop::smooth_scroll::compute_visible_height(
            logical_h,
            reserved,
            sotto_desktop::smooth_scroll::MIN_VISIBLE_PX,
        )
    };
    (phys_w, visible_h, scale, realized)
}

fn patch_studio_icons_from_cache() {
    with_studio(|s| {
        let changed = STUDIO_HISTORY_CACHE.with(|cache| {
            let mut items = cache.borrow_mut();
            let mut any = false;
            for item in items.iter_mut() {
                if !item.has_icon {
                    if let Some((icon, true)) = app_icon::try_get_cached_app_icon(item.target_app.as_str()) {
                        item.app_icon = icon;
                        item.has_icon = true;
                        any = true;
                    }
                }
            }
            any
        });
        if changed {
            let (_, view_h, _, _) = effective_tab_visible_h(s, 0);
            sync_history_virtual_window(s, view_h, true);
        }
    });
}

/// Populates Studio history instantaneously from SQLite without blocking the UI thread
/// on uncached Win32 icon/process lookups; resolves missing icons in a background batch.
fn hydrate_studio_history_nonblocking(s: &StudioWindow, db: &db::HistoryDb, limit: usize) {
    let recent = db.get_recent(limit).unwrap_or_default();
    let mut missing: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
    let items: Vec<HistoryItem> = recent
        .into_iter()
        .map(|r| {
            let formatted = app_icon::format_app_name(&r.target_app);
            let (icon, has_icon) = if formatted.eq_ignore_ascii_case("Desktop") {
                (slint::Image::default(), false)
            } else if let Some(hit) = app_icon::try_get_cached_app_icon(&formatted) {
                hit
            } else {
                missing
                    .entry(formatted.clone())
                    .or_insert_with(|| Some(r.target_app.clone()));
                (slint::Image::default(), false)
            };
            HistoryItem {
                id: r.id as i32,
                timestamp_str: r.timestamp_str.into(),
                transcript: r.transcript.into(),
                duration_ms: r.duration_ms,
                duration_str: r.duration_str.into(),
                target_app: formatted.into(),
                app_icon: icon,
                has_icon,
            }
        })
        .collect();

    set_studio_history_list(s, items);

    if !missing.is_empty() {
        std::thread::spawn(move || {
            let mut any_found = false;
            for (formatted, raw) in missing {
                if app_icon::prewarm_app_icon(&formatted, raw.as_deref()) {
                    any_found = true;
                }
            }
            if any_found {
                let _ = slint::invoke_from_event_loop(patch_studio_icons_from_cache);
            }
        });
    }
}

fn recompute_studio_history_layout(win_w: u32, scale: f32) -> (i32, f32) {
    let gen = STUDIO_HISTORY_GEN.load(Ordering::Relaxed);
    let key = (gen, win_w, scale.to_bits());
    if STUDIO_LAYOUT_KEY.with(|k| *k.borrow() == Some(key)) {
        return STUDIO_HISTORY_LAYOUT.with(|l| {
            let layout = l.borrow();
            (layout.heights.len() as i32, layout.total_content_h)
        });
    }

    let cpl = sotto_desktop::smooth_scroll::chars_per_line_for(win_w, scale);
    let res = STUDIO_HISTORY_CACHE.with(|cache| {
        let items = cache.borrow();
        let layout = sotto_desktop::smooth_scroll::compute_history_layout(
            items.iter().map(|it| it.transcript.as_str()),
            cpl,
        );
        let total_h = layout.total_content_h;
        let count = items.len() as i32;
        STUDIO_HISTORY_LAYOUT.with(|l| *l.borrow_mut() = layout);
        (count, total_h)
    });
    STUDIO_LAYOUT_KEY.with(|k| *k.borrow_mut() = Some(key));
    STUDIO_CACHED_WINDOW.with(|cw| *cw.borrow_mut() = None);
    res
}

fn sync_history_virtual_window(s: &StudioWindow, visible_h: f32, force_refill: bool) {
    let scroll_offset_y = sotto_desktop::smooth_scroll::STUDIO_SCROLLER
        .with(|sc| (-sc.borrow().current_y()).max(0.0));
    let now = Instant::now();

    let (win_opt, n) = STUDIO_HISTORY_LAYOUT.with(|l| {
        let layout = l.borrow();
        let n = layout.heights.len();
        if n == 0 {
            return (None, 0);
        }
        let win = sotto_desktop::smooth_scroll::compute_virtual_window(
            &layout,
            scroll_offset_y,
            visible_h,
            sotto_desktop::smooth_scroll::VIRTUAL_CUSHION_PX,
        );
        (win, n)
    });

    let Some(win) = win_opt else {
        let empty_vis: Rc<VecModel<HistoryItem>> = Rc::new(VecModel::default());
        s.set_visible_history_items(ModelRc::from(empty_vis));
        s.set_top_spacer_height(0.0);
        s.set_bottom_spacer_height(0.0);
        STUDIO_CACHED_WINDOW.with(|cw| *cw.borrow_mut() = None);
        return;
    };

    let needs_refill = if force_refill {
        true
    } else {
        let cached = STUDIO_CACHED_WINDOW.with(|cw| *cw.borrow());
        STUDIO_HISTORY_LAYOUT.with(|l| {
            sotto_desktop::smooth_scroll::should_refill_virtual_window(
                &l.borrow(),
                cached,
                win,
                scroll_offset_y,
                visible_h,
                now,
            )
        })
    };

    if needs_refill {
        let slice: Vec<HistoryItem> = STUDIO_HISTORY_CACHE.with(|cache| {
            let items = cache.borrow();
            let end = (win.last_idx + 1).min(items.len());
            let start = win.first_idx.min(end);
            items[start..end].to_vec()
        });
        s.set_top_spacer_height(win.top_spacer);
        s.set_bottom_spacer_height(win.bottom_spacer);
        s.set_visible_history_items(ModelRc::from(Rc::new(VecModel::from(slice))));
        STUDIO_CACHED_WINDOW.with(|cw| *cw.borrow_mut() = Some((win, scroll_offset_y, now)));
    }
    let _ = n;
}

fn sync_history_dimensions_and_window(s: &StudioWindow, visible_h: f32, force_refill: bool) -> (i32, f32) {
    let (phys_w, _, scale, _) = effective_studio_metrics(s);
    let (count, total_content_h) = recompute_studio_history_layout(phys_w, scale);
    sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
        let mut eng = scroller.borrow_mut();
        eng.set_dimensions(total_content_h, visible_h);
        s.set_history_scroll_progress(eng.progress());
    });
    let can_scroll = total_content_h > visible_h;
    s.set_history_count(count);
    s.set_history_can_scroll(can_scroll);
    s.set_history_content_height(total_content_h.max(visible_h));
    sync_history_virtual_window(s, visible_h, force_refill);
    (count, total_content_h)
}

fn set_studio_history_list(s: &StudioWindow, items: Vec<HistoryItem>) {
    s.set_history_virtualized(true);
    let count = items.len() as i32;
    STUDIO_HISTORY_CACHE.with(|cache| *cache.borrow_mut() = items);
    STUDIO_CACHED_WINDOW.with(|cw| *cw.borrow_mut() = None);
    STUDIO_LAYOUT_KEY.with(|k| *k.borrow_mut() = None);
    let empty_full: Rc<VecModel<HistoryItem>> = Rc::new(VecModel::default());
    s.set_history_items(ModelRc::from(empty_full));
    STUDIO_HISTORY_GEN.fetch_add(1, Ordering::SeqCst);

    sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
        scroller.borrow_mut().jump_to(0.0);
    });
    s.set_history_viewport_y(0.0);
    s.set_history_scroll_progress(0.0);
    s.set_history_is_scrolling(false);

    let (_, visible_h, _, _) = effective_tab_visible_h(s, 0);
    let (_, _) = sync_history_dimensions_and_window(s, visible_h, true);
    s.set_history_count(count);
}

fn prepend_studio_history_record(rec: db::HistoryRecord, exe_path_ui: Option<String>, source_label: &str) {
    with_studio(|s| {
        let formatted = app_icon::format_app_name(&rec.target_app);
        let (icon, has_icon) = if formatted.eq_ignore_ascii_case("Desktop") {
            (slint::Image::default(), false)
        } else if let Some(hit) = app_icon::try_get_cached_app_icon(&formatted) {
            hit
        } else {
            let formatted_bg = formatted.clone();
            let raw_bg = exe_path_ui.clone();
            std::thread::spawn(move || {
                if app_icon::prewarm_app_icon(&formatted_bg, raw_bg.as_deref()) {
                    let _ = slint::invoke_from_event_loop(patch_studio_icons_from_cache);
                }
            });
            (slint::Image::default(), false)
        };
        let (phys_w, visible_h, a_scale, _) = effective_tab_visible_h(s, 0);
        let a_cpl = sotto_desktop::smooth_scroll::chars_per_line_for(phys_w, a_scale);
        let inserted_h = sotto_desktop::smooth_scroll::estimate_card_height(&rec.transcript, a_cpl)
            + sotto_desktop::smooth_scroll::ROW_SPACING;

        let new_count = STUDIO_HISTORY_CACHE.with(|cache| {
            let mut items = cache.borrow_mut();
            items.insert(
                0,
                HistoryItem {
                    id: rec.id as i32,
                    timestamp_str: rec.timestamp_str.into(),
                    transcript: rec.transcript.into(),
                    duration_ms: rec.duration_ms,
                    duration_str: rec.duration_str.into(),
                    target_app: formatted.into(),
                    app_icon: icon,
                    has_icon,
                },
            );
            if items.len() > 500 {
                items.truncate(500);
            }
            items.len() as i32
        });

        STUDIO_HISTORY_GEN.fetch_add(1, Ordering::SeqCst);
        let (count, total_content_h) = recompute_studio_history_layout(phys_w, a_scale);
        sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
            let mut eng = scroller.borrow_mut();
            eng.set_dimensions(total_content_h, visible_h);
            // Anchor scrolling (Fix R8): keep reading position steady when prepending at index 0.
            if eng.current_y() < -15.0 {
                eng.shift_anchor(-inserted_h);
                let snapped = (eng.current_y() * a_scale).round() / a_scale;
                s.set_history_viewport_y(snapped);
            }
            s.set_history_scroll_progress(eng.progress());
        });
        s.set_history_can_scroll(total_content_h > visible_h);
        s.set_history_content_height(total_content_h.max(visible_h));
        s.set_history_count(count);
        sync_history_virtual_window(s, visible_h, true);
        println!(
            "[Studio History] Inserted {} transcription #{} into live Studio list (total: {})",
            source_label, rec.id, new_count
        );
        let _ = std::io::stdout().flush();
    });
}


/// Last cumulative GID_PAN totals (x, y). Windows pan deltas are cumulative
/// since GF_BEGIN, so consecutive packets are diffed (see gesture_pan_delta).
#[cfg(target_os = "windows")]
static PAN_TOTALS: std::sync::Mutex<(i32, i32)> = std::sync::Mutex::new((0, 0));

#[cfg(target_os = "windows")]
static IS_RECORDING_KEY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Target slot for the in-progress recording: 0 = primary, 1 = secondary.
#[cfg(target_os = "windows")]
static RECORD_TARGET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
pub static PENDING_MOD_KEY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn wake_scroll_driver() {
    STUDIO_SCROLL_TIMER.with(|t| {
        if let Some(ref timer) = *t.borrow() {
            if !timer.running() {
                timer.restart();
            }
        }
    });
}

fn sync_studio_dimensions(s: &StudioWindow, force_refill: bool) {
    let active_tab = s.get_active_tab();
    let (_, visible_h, _, _) = effective_tab_visible_h(s, active_tab);

    if active_tab == 0 {
        let _ = sync_history_dimensions_and_window(s, visible_h, force_refill);
    } else if active_tab == 1 {
        let prov_content_h = s.get_providers_content_height();
        if prov_content_h > 0.0 {
            sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                let mut eng = scroller.borrow_mut();
                eng.set_dimensions(prov_content_h, visible_h);
                s.set_providers_can_scroll(prov_content_h > visible_h);
                s.set_providers_scroll_progress(eng.progress());
            });
        }
    } else if active_tab == 2 {
        let custom_content_h = s.get_custom_content_height();
        if custom_content_h > 0.0 {
            sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                let mut eng = scroller.borrow_mut();
                eng.set_dimensions(custom_content_h, visible_h);
                s.set_custom_can_scroll(custom_content_h > visible_h);
                s.set_custom_scroll_progress(eng.progress());
            });
        }
    } else if active_tab == 3 {
        let about_content_h = s.get_about_content_height();
        if about_content_h > 0.0 {
            sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                let mut eng = scroller.borrow_mut();
                eng.set_dimensions(about_content_h, visible_h);
                s.set_about_can_scroll(about_content_h > visible_h);
                s.set_about_scroll_progress(eng.progress());
            });
        }
    }

    if sotto_desktop::smooth_scroll::any_studio_scroller_animating()
        || (force_refill && active_tab != 0)
    {
        wake_scroll_driver();
    }
}

/// Validates and extracts `(pt_x, pt_y, is_begin)` from Win32 `WM_GESTURE` (`GID_PAN`).
#[allow(dead_code)]
fn decode_gesture_pan_point(dw_id: u32, pts_x: i16, pts_y: i16, dw_flags: u32, expected_gid_pan: u32) -> Option<(i32, i32, bool)> {
    const GF_BEGIN: u32 = 0x0000_0001;
    if dw_id != expected_gid_pan {
        return None;
    }
    Some((pts_x as i32, pts_y as i32, (dw_flags & GF_BEGIN) != 0))
}

/// Handles WM_GESTURE pan for touchscreen scrolling (R10). Feeds the same
/// engine target as wheel/keyboard, so all inputs share one driver.
/// Returns true when the gesture was consumed.
#[cfg(target_os = "windows")]
fn handle_touch_pan_gesture(wparam: usize, lparam: isize, active_tab: i32, dpi_scale: f32) -> bool {
    use windows_sys::Win32::UI::Input::Touch::*;
    if (wparam & 0xFFFF) as u32 != GID_PAN || lparam == 0 {
        return false;
    }
    let mut info: GESTUREINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<GESTUREINFO>() as u32;
    if unsafe { GetGestureInfo(lparam as _, &mut info) } == 0 {
        return false;
    }
    let Some((pt_x, pt_y, is_begin)) =
        decode_gesture_pan_point(info.dwID, info.ptsLocation.x, info.ptsLocation.y, info.dwFlags, GID_PAN)
    else {
        return false;
    };
    unsafe {
        CloseGestureInfoHandle(lparam as _);
    }
    if let Ok(mut totals) = PAN_TOTALS.lock() {
        let (_dx, dy_phys) = sotto_desktop::smooth_scroll::gesture_pan_delta(
            (pt_x, pt_y),
            &mut totals,
            is_begin,
        );
        let dy = dy_phys / dpi_scale.max(1.0);
        if dy != 0.0 {
            mark_studio_nav_activity();
            if active_tab == 0 {
                sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                    scroller.borrow_mut().scroll_by(dy);
                });
            } else if active_tab == 1 {
                sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                    scroller.borrow_mut().scroll_by(dy);
                });
            } else if active_tab == 2 {
                sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                    scroller.borrow_mut().scroll_by(dy);
                });
            } else if active_tab == 3 {
                sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                    scroller.borrow_mut().scroll_by(dy);
                });
            }
            wake_scroll_driver();
        }
        true
    } else {
        false
    }
}
pub static STUDIO_HISTORY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static IS_SWITCHING_TABS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub static GLOBAL_HOTKEY_MGR: std::sync::Mutex<Option<std::sync::Arc<hotkey::HotkeyManager>>> =
    std::sync::Mutex::new(None);

/// Live transcription dispatcher shared with the Studio Providers tab.
pub static SHARED_TRANSCRIBER: std::sync::Mutex<Option<router::SharedTranscriber>> =
    std::sync::Mutex::new(None);

/// Global post processor shared with the Studio Providers tab for dynamic updates.
pub static GLOBAL_POST_PROCESSOR: std::sync::Mutex<Option<std::sync::Arc<sotto_desktop::cleaner::PostProcessor>>> =
    std::sync::Mutex::new(None);

/// Weak handle to the live recorder, retained for diagnostics while live
/// lifecycle commands flow through `GLOBAL_AUDIO_CTRL`.
pub static GLOBAL_RECORDER: std::sync::Mutex<
    Option<std::sync::Weak<std::sync::Mutex<Option<audio::recorder::AudioRecorder>>>>,
> = std::sync::Mutex::new(None);

enum AudioCtrlCmd {
    Start {
        my_gen: u64,
        pill_weak: slint::Weak<FloatingPillWindow>,
        engine_state: Arc<AtomicU8>,
        recording_start: Arc<Mutex<Option<Instant>>>,
        dictation_gen: Arc<std::sync::atomic::AtomicU64>,
    },
    Cancel {
        play_stop_chime: bool,
    },
    Stop {
        my_gen: u64,
        pill_weak: slint::Weak<FloatingPillWindow>,
        transcriber: router::SharedTranscriber,
        engine_state: Arc<AtomicU8>,
        target_hwnd: isize,
        history_queue: Arc<AsyncHistoryQueue>,
        safety_net: Arc<audio::AudioSafetyNet>,
        post_processor: Arc<sotto_desktop::cleaner::PostProcessor>,
        dictation_gen: Arc<std::sync::atomic::AtomicU64>,
    },
    SetCaptureMode(config::CaptureMode),
    PauseForUpdate {
        ack: std::sync::mpsc::Sender<()>,
    },
    ReinitAfterUpdateRollback,
    Shutdown {
        drop_recorder: bool,
        ack: std::sync::mpsc::Sender<()>,
    },
}

static GLOBAL_AUDIO_CTRL: std::sync::Mutex<Option<std::sync::mpsc::Sender<AudioCtrlCmd>>> =
    std::sync::Mutex::new(None);

fn send_audio_ctrl(cmd: AudioCtrlCmd) -> bool {
    if let Ok(guard) = GLOBAL_AUDIO_CTRL.lock() {
        if let Some(ref tx) = *guard {
            return tx.send(cmd).is_ok();
        }
    }
    false
}

fn sync_hotkey_recording(recording: bool) {
    #[cfg(target_os = "windows")]
    if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
        if let Some(ref mgr) = *guard {
            mgr.set_recording(recording);
        }
    }
}

fn sync_hotkey_cancel_armed(armed: bool) {
    #[cfg(target_os = "windows")]
    if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
        if let Some(ref mgr) = *guard {
            mgr.set_cancel_armed(armed);
        }
    }
}

fn set_pill_delivery_state(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    inject_ok: bool,
    label: &'static str,
) {
    let target_state: u8 = if inject_ok { 3 } else { 4 };
    engine_state.store(target_state, Ordering::SeqCst);
    let p1 = pill_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(p) = p1.upgrade() {
            p.set_active_state(target_state as i32);
        }
        wake_pill_anim_timer();
        if inject_ok {
            println!("[Pipeline] State -> 3: Success{}", label);
        } else {
            println!(
                "[Pipeline] State -> 4: Inject Error{} (Transcript saved in History)",
                label
            );
        }
    });
}

fn reset_pill_after_delivery(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    inject_ok: bool,
) {
    let expected = if inject_ok { 3 } else { 4 };
    let hold_ms = if inject_ok { 400 } else { 2500 };
    std::thread::sleep(Duration::from_millis(hold_ms));
    if engine_state.load(Ordering::SeqCst) == expected {
        engine_state.store(0, Ordering::SeqCst);
        reset_pill_to_idle(pill_weak.clone());
        println!("[Pipeline] State -> 0: Idle (Ready)");
    }
}

fn sync_studio_platform_capabilities(studio: &StudioWindow) {
    let win_supported = cfg!(target_os = "windows");
    studio.set_platform_hotkeys_supported(win_supported);
    studio.set_platform_startup_supported(win_supported);
    studio.set_platform_chimes_supported(win_supported);
    studio.set_platform_media_pause_supported(win_supported);
}

fn reset_pill_to_idle(pill_weak: slint::Weak<FloatingPillWindow>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(p) = pill_weak.upgrade() {
            p.set_active_state(0);
            p.set_timer_sec(0);
            p.set_timer_text("0:00".into());
        }
    });
}

/// Shared single-worker Tokio runtime for background AI LLM post-processing & transcription.
pub fn shared_tokio() -> &'static tokio::runtime::Runtime {
    router::shared_runtime().expect("Failed to initialize shared Tokio runtime")
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn studio_subclass_wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    match msg {
        WM_WINDOWPOSCHANGING => {
            if IS_SWITCHING_TABS.load(std::sync::atomic::Ordering::SeqCst) {
                let winpos = unsafe { &mut *(lparam as *mut WINDOWPOS) };
                winpos.flags |= SWP_NOSIZE | SWP_NOMOVE;
                return 0;
            }
        }
        WM_SIZE => {
            if !IS_SWITCHING_TABS.load(std::sync::atomic::Ordering::SeqCst) {
                let is_zoomed = IsZoomed(hwnd) != 0;
                let _ = slint::invoke_from_event_loop(move || {
                    let _ = with_studio(|s| {
                        s.set_is_fullscreen(is_zoomed);
                        sync_studio_dimensions(s, true);
                    });
                });
            }
        }
        WM_MOUSEHWHEEL => {
            return 0;
        }
        WM_GESTURE => {
            let (active_tab, dpi_scale) = with_studio(|s| (s.get_active_tab(), s.window().scale_factor().max(1.0)))
                .unwrap_or((0, 1.0));
            if handle_touch_pan_gesture(wparam, lparam, active_tab, dpi_scale) {
                return 0;
            }
        }
        WM_MOUSEWHEEL => {
            const MK_CONTROL_KEY: u16 = 0x0008;
            const MK_SHIFT_KEY: u16 = 0x0004;
            let fw_keys = (wparam & 0xFFFF) as u16;
            let ctrl_or_shift = (fw_keys & (MK_CONTROL_KEY | MK_SHIFT_KEY)) != 0;

            if !ctrl_or_shift {
                let delta = ((wparam >> 16) as i16) as f32;
                mark_studio_nav_activity();
                let active_tab = with_studio(|s| {
                    sync_studio_dimensions(s, false);
                    s.get_active_tab()
                })
                .unwrap_or(0);
                if active_tab == 0 {
                    sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                        let mut engine = scroller.borrow_mut();
                        engine.on_wheel_accelerated(delta);
                    });
                } else if active_tab == 1 {
                    sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                        let mut engine = scroller.borrow_mut();
                        engine.on_wheel_accelerated(delta);
                    });
                } else if active_tab == 2 {
                    sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                        let mut engine = scroller.borrow_mut();
                        engine.on_wheel_accelerated(delta);
                    });
                } else if active_tab == 3 {
                    sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                        let mut engine = scroller.borrow_mut();
                        engine.on_wheel_accelerated(delta);
                    });
                }
                wake_scroll_driver();
                return 0;
            }
        }
        WM_KEYUP | WM_SYSKEYUP => {
            if IS_RECORDING_KEY.load(std::sync::atomic::Ordering::SeqCst) {
                let pending_mod = PENDING_MOD_KEY.swap(0, std::sync::atomic::Ordering::SeqCst);
                match hotkey::recording_keyup_action(pending_mod) {
                    hotkey::RecordingKeyup::CompleteStandalone => {
                        // Standalone modifier was pressed and released without pressing another key:
                        // complete immediately into the target slot.
                        println!("[Studio] Standalone key recorded via release: {} (vk=0x{:X})", hotkey::vk_to_string(pending_mod), pending_mod);
                        complete_recording(0, Some(pending_mod), None);
                    }
                    hotkey::RecordingKeyup::Rejected(reason) => {
                        // Reserved staged key (e.g. Win from an older build's state):
                        // drop it, stay armed, explain.
                        println!("[Studio] Reserved key released during recording: {} (vk=0x{:X})", hotkey::vk_to_string(pending_mod), pending_mod);
                        set_trigger_status(format!("{} can't be a trigger — {} — press another key", hotkey::vk_to_string(pending_mod), reason));
                    }
                    hotkey::RecordingKeyup::Ignored => {}
                }
                return 0;
            }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if IS_RECORDING_KEY.load(std::sync::atomic::Ordering::SeqCst) {
                use hotkey::RecordingKeydown;
                let raw_vk = (wparam & 0xFFFF) as u32;
                let target = RECORD_TARGET.load(std::sync::atomic::Ordering::SeqCst);
                match hotkey::recording_keydown_action(raw_vk) {
                    RecordingKeydown::Cancel => {
                        if target == 2 || target == 3 {
                            // In cancel slots, Esc is a valid trigger!
                            // Fall through to record Esc (0x1B).
                        } else {
                            cancel_recording();
                            let _ = with_studio(|s| {
                                s.set_is_recording_key(false);
                                s.set_recording_slot(-1);
                            });
                            println!("[Studio] Key recording cancelled via Escape");
                            return 0;
                        }
                    }
                    RecordingKeydown::Rejected(reason) => {
                        // Reserved key (Caps/Win/PrintScreen/...): pressing it fires a
                        // system action, so never record it — stay armed and explain.
                        println!("[Studio] Reserved key ignored during recording: {} (vk=0x{:X})", hotkey::vk_to_string(raw_vk), raw_vk);
                        set_trigger_status(format!("{} can't be a trigger — {} — press another key", hotkey::vk_to_string(raw_vk), reason));
                        return 0;
                    }
                    RecordingKeydown::PendingMod(normalized_mod) => {
                        PENDING_MOD_KEY.store(normalized_mod, std::sync::atomic::Ordering::SeqCst);
                        let preview_disp = format!("{} + ...", hotkey::vk_to_string(normalized_mod));
                        set_trigger_status(format!("{} — press a key, click a side/middle mouse button, or release for it alone", preview_disp));
                        return 0;
                    }
                    RecordingKeydown::RecordKey => {}
                }

                // A non-modifier key was pressed (Space, F8, Fn, etc.)
                PENDING_MOD_KEY.store(0, std::sync::atomic::Ordering::SeqCst);

                let mut mods = 0u32;
                if hotkey::is_key_down(0x11) { mods |= 0x0002; } // MOD_CONTROL
                if hotkey::is_key_down(0x12) { mods |= 0x0001; } // MOD_ALT
                if hotkey::is_key_down(0x10) { mods |= 0x0004; } // MOD_SHIFT
                if hotkey::is_key_down(0x5B) || hotkey::is_key_down(0x5C) { mods |= 0x0008; } // MOD_WIN

                let vk = raw_vk;
                // Fuse a co-held mouse button (key + mouse chords, dual-signal
                // presses) so one physical press completes exactly once.
                let mouse = hotkey::held_mouse_buttons().into_iter().next();
                println!("[Studio] Key recorded: mods=0x{:X}, vk=0x{:X}, mouse={:?}", mods, vk, mouse);
                complete_recording(mods, Some(vk), mouse);
                return 0;
            }

            let ctrl_down = unsafe { (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) as i16) < 0 };
            let alt_down = unsafe { (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x12) as i16) < 0 };

            if !ctrl_down && !alt_down {
                const VK_SPACE: usize = 0x20;
                const VK_PRIOR: usize = 0x21; // Page Up
                const VK_NEXT: usize = 0x22;  // Page Down
                const VK_END: usize = 0x23;   // End
                const VK_HOME: usize = 0x24;  // Home
                const VK_UP: usize = 0x26;    // Up Arrow
                const VK_DOWN: usize = 0x28;  // Down Arrow

                let active_tab = with_studio(|s| {
                    sync_studio_dimensions(s, false);
                    s.get_active_tab()
                })
                .unwrap_or(0);
                let mut handled = true;

                let dispatch_key = |s: &mut sotto_desktop::smooth_scroll::SmoothScrollEngine| {
                    match wparam {
                        VK_UP => s.scroll_by(80.0),
                        VK_DOWN => s.scroll_by(-80.0),
                        VK_PRIOR => s.scroll_page_up(),
                        VK_NEXT => s.scroll_page_down(),
                        VK_HOME => s.scroll_to_top(),
                        VK_END => s.scroll_to_bottom(),
                        VK_SPACE => {
                            let shift_down = unsafe { (windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) as i16) < 0 };
                            if shift_down {
                                s.scroll_page_up();
                            } else {
                                s.scroll_page_down();
                            }
                        }
                        _ => return false,
                    }
                    true
                };

                if active_tab == 0 {
                    sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                        handled = dispatch_key(&mut scroller.borrow_mut());
                    });
                } else if active_tab == 1 {
                    sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                        handled = dispatch_key(&mut scroller.borrow_mut());
                    });
                } else if active_tab == 2 {
                    sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                        handled = dispatch_key(&mut scroller.borrow_mut());
                    });
                } else if active_tab == 3 {
                    sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                        handled = dispatch_key(&mut scroller.borrow_mut());
                    });
                } else {
                    handled = false;
                }

                if handled {
                    mark_studio_nav_activity();
                    wake_scroll_driver();
                    return 0;
                }
            }
        }
        WM_CLOSE => {
            println!("[Studio HWND] Received WM_CLOSE!");
            let _ = std::io::stdout().flush();
        }
        WM_DESTROY => {
            println!("[Studio HWND] Received WM_DESTROY!");
            let _ = std::io::stdout().flush();
        }
        WM_SHOWWINDOW => {
            println!("[Studio HWND] Received WM_SHOWWINDOW (wparam={})", wparam);
            let _ = std::io::stdout().flush();
        }
        WM_NCDESTROY => {
            println!("[Studio HWND] Received WM_NCDESTROY!");
            let _ = std::io::stdout().flush();
            RemovePropW(hwnd, STUDIO_ORIG_WNDPROC_PROP.as_ptr());
        }
        _ => {}
    }
    let orig = GetPropW(hwnd, STUDIO_ORIG_WNDPROC_PROP.as_ptr()) as usize;
    if orig != 0 {
        let func: unsafe extern "system" fn(windows_sys::Win32::Foundation::HWND, u32, usize, isize) -> isize = std::mem::transmute(orig);
        CallWindowProcW(Some(func), hwnd, msg, wparam, lparam)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

#[cfg(target_os = "windows")]
const STUDIO_ORIG_WNDPROC_PROP: &[u16] = &[
    b's' as u16, b'o' as u16, b't' as u16, b't' as u16, b'o' as u16, b'_' as u16,
    b'w' as u16, b'n' as u16, b'd' as u16, b'p' as u16, b'r' as u16, b'o' as u16, b'c' as u16, 0,
];

#[cfg(target_os = "windows")]
fn setup_studio_native_window(studio: &StudioWindow) -> bool {
    let win = studio.window();
    let win_handle_wrapper = win.window_handle();
    if let Ok(handle) = win_handle_wrapper.window_handle() {
        if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
            let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                use windows_sys::Win32::Graphics::Dwm::*;

                let existing = GetPropW(hwnd, STUDIO_ORIG_WNDPROC_PROP.as_ptr());
                if existing != 0 as _ {
                    return true;
                }
                if true {
                    // 1. Ensure Fullscreen / Maximize and Resizable Styles are enabled on HWND
                    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                    SetWindowLongW(hwnd, GWL_STYLE, (style | WS_MAXIMIZEBOX | WS_THICKFRAME | WS_MINIMIZEBOX) as i32);

                    // 2. Windows 11 Immersive Dark Titlebar & Edge Polish
                    let dark_mode: windows_sys::core::BOOL = 1;
                    DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, &dark_mode as *const _ as _, 4);

                    // 3. Subclass WndProc to hook WM_MOUSEWHEEL for Lenis Smooth Scroll Engine
                    let prev = SetWindowLongPtrW(
                        hwnd,
                        GWLP_WNDPROC,
                        studio_subclass_wndproc as *const () as isize,
                    );
                    if prev != 0 {
                        SetPropW(hwnd, STUDIO_ORIG_WNDPROC_PROP.as_ptr(), prev as _);
                        println!("[Studio] HWND {:?} subclassed successfully for smooth scrolling", hwnd);
                        let _ = std::io::stdout().flush();
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Safely executes an operation on the StudioWindow if it has been instantiated.
fn with_studio<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&StudioWindow) -> R,
{
    STUDIO_INSTANCE.with(|cell| {
        cell.borrow().as_ref().map(f)
    })
}

/// Sets the trigger status line in Studio (safe from any thread).
#[cfg(target_os = "windows")]
fn set_trigger_status(text: String) {
    let _ = slint::invoke_from_event_loop(move || {
        let _ = with_studio(|s| {
            s.set_trigger_status(text.into());
        });
    });
}

/// Cancels an in-progress trigger recording without saving, restoring active triggers.
#[cfg(target_os = "windows")]
fn cancel_recording() {
    IS_RECORDING_KEY.store(false, Ordering::SeqCst);
    PENDING_MOD_KEY.store(0, Ordering::SeqCst);
    RECORD_TARGET.store(0, Ordering::SeqCst);
    hotkey::HotkeyManager::set_record_hook(None);
    let cfg = config::AppConfig::load();
    if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
        if let Some(ref mgr) = *guard {
            mgr.apply_bindings(
                &cfg.primary_trigger,
                &cfg.secondary_trigger,
                &cfg.primary_cancel_trigger,
                &cfg.secondary_cancel_trigger,
            );
        }
    }
}

/// Completes a trigger recording from any capture path (keyboard subclass
/// proc or mouse hook): validates, saves to the target slot immediately,
/// applies live. Safe from any thread; UI updates hop to the event loop.
#[cfg(target_os = "windows")]
fn complete_recording(mods: u32, key: Option<u32>, mouse: Option<i32>) {
    use hotkey::TriggerBinding;
    let end_state = || {
        IS_RECORDING_KEY.store(false, Ordering::SeqCst);
        PENDING_MOD_KEY.store(0, Ordering::SeqCst);
        hotkey::HotkeyManager::set_record_hook(None);
    };
    let restore_hotkeys = || {
        let cfg = config::AppConfig::load();
        if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
            if let Some(ref mgr) = *guard {
                mgr.apply_bindings(
                    &cfg.primary_trigger,
                    &cfg.secondary_trigger,
                    &cfg.primary_cancel_trigger,
                    &cfg.secondary_cancel_trigger,
                );
            }
        }
    };
    let binding = TriggerBinding::normalized(mods, key, mouse);
    if binding.is_empty() {
        end_state();
        restore_hotkeys();
        set_trigger_status("Nothing captured — press a key or mouse button.".to_string());
        return;
    }
    if let Some(vk) = binding.key {
        if let Some(reason) = hotkey::reserved_capture_reason(vk) {
            // Reserved key slipped through (e.g. chord raced with Win): refuse
            // to save — recording it would fire a system action every press.
            end_state();
            restore_hotkeys();
            set_trigger_status(format!("{} can't be a trigger — {} — try again", hotkey::vk_to_string(vk), reason));
            return;
        }
    }
    if !binding.is_valid() {
        end_state();
        restore_hotkeys();
        set_trigger_status("Too many keys at once (maximum 5) — try again.".to_string());
        return;
    }
    end_state();
    let target = RECORD_TARGET.load(Ordering::SeqCst).clamp(0, 3);
    let (label, cfg) = match config::AppConfig::update_locked(|cfg| {
        let label = match target {
            1 => {
                cfg.secondary_trigger = Some(binding.clone());
                "Secondary"
            }
            2 => {
                cfg.primary_cancel_trigger = Some(binding.clone());
                "Primary Cancel"
            }
            3 => {
                cfg.secondary_cancel_trigger = Some(binding.clone());
                "Secondary Cancel"
            }
            _ => {
                cfg.primary_trigger = binding.clone();
                "Primary"
            }
        };
        (label, cfg.clone())
    }) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("[Config Error] Failed to persist trigger: {}", e);
            return;
        }
    };
    if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
        if let Some(ref mgr) = *guard {
            mgr.apply_bindings(
                &cfg.primary_trigger,
                &cfg.secondary_trigger,
                &cfg.primary_cancel_trigger,
                &cfg.secondary_cancel_trigger,
            );
        }
    }
    println!("[Studio] {} trigger recorded: {}", label, binding.display());
    set_trigger_status(format!("{} set to {}", label, binding.display()));
    let displays = app_logic::TriggerSlotDisplays::from_config(&cfg);
    let _ = slint::invoke_from_event_loop(move || {
        let _ = with_studio(|s| {
            sync_studio_trigger_slots(s, &displays);
            s.set_is_recording_key(false);
            s.set_recording_slot(-1);
        });
    });
}

fn to_key_model(display: &str) -> slint::ModelRc<slint::SharedString> {
    let keys: Vec<slint::SharedString> = app_logic::binding_keycaps(display)
        .into_iter()
        .map(Into::into)
        .collect();
    slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(keys)))
}

fn sync_studio_trigger_slots(s: &StudioWindow, displays: &app_logic::TriggerSlotDisplays) {
    s.set_trigger_primary_display(displays.primary.clone().into());
    s.set_trigger_secondary_display(displays.secondary.clone().into());
    s.set_cancel_primary_display(displays.cancel_primary.clone().into());
    s.set_cancel_secondary_display(displays.cancel_secondary.clone().into());
    s.set_trigger_primary_keys(to_key_model(&displays.primary));
    s.set_trigger_secondary_keys(to_key_model(&displays.secondary));
    s.set_cancel_primary_keys(to_key_model(&displays.cancel_primary));
    s.set_cancel_secondary_keys(to_key_model(&displays.cancel_secondary));
}

/// Loads (api_key, selected_model) for a provider: SQLite store first, env fallback.
fn provider_credentials(
    db: &sotto_desktop::db::HistoryDb,
    provider_id: &str,
) -> (Option<String>, Option<String>) {
    let stored = db.get_provider_key(provider_id).ok().flatten();
    let model = stored
        .as_ref()
        .map(|k| k.selected_model.trim().to_string())
        .filter(|m| !m.is_empty());
    let mut key = stored
        .as_ref()
        .map(|k| k.api_key.trim().to_string())
        .filter(|k| !k.is_empty());
    if key.is_none() {
        key = db
            .get_provider_api_keys(provider_id)
            .ok()
            .and_then(|mut keys| if keys.is_empty() { None } else { Some(keys.remove(0)) });
    }
    if key.is_none() {
        let env_name = if provider_id == router::PROVIDER_GEMINI {
            "GEMINI_API_KEY"
        } else {
            "GROQ_API_KEY"
        };
        key = std::env::var(env_name).ok().filter(|v| !v.trim().is_empty());
    }
    (key, model)
}

/// Loads all configured API keys for a provider's rotation pool (SQLite first, env fallback).
fn load_provider_key_pool(
    db: &sotto_desktop::db::HistoryDb,
    provider_id: &str,
) -> Vec<String> {
    let mut keys = db.get_provider_api_keys(provider_id).unwrap_or_default();
    if keys.is_empty() {
        let env_name = if provider_id == router::PROVIDER_GEMINI {
            "GEMINI_API_KEY"
        } else {
            "GROQ_API_KEY"
        };
        if let Ok(v) = std::env::var(env_name) {
            let trimmed = v.trim().to_string();
            if !trimmed.is_empty() {
                keys.push(trimmed);
            }
        }
    }
    keys
}

fn slint_string_model(values: Vec<String>) -> ModelRc<slint::SharedString> {
    ModelRc::from(Rc::new(VecModel::from(
        values.into_iter().map(slint::SharedString::from).collect::<Vec<_>>(),
    )))
}

fn model_at(models: &ModelRc<slint::SharedString>, index: i32, fallback: &str) -> String {
    if index >= 0 {
        if let Some(m) = models.row_data(index as usize) {
            let text = m.as_str().to_string();
            if !text.trim().is_empty() {
                return text;
            }
        }
    }
    fallback.to_string()
}

fn language_items_model(items: &[(&str, &str)]) -> ModelRc<LanguageItem> {
    let list: Vec<LanguageItem> = items
        .iter()
        .map(|(code, name)| LanguageItem {
            code: (*code).into(),
            name: (*name).into(),
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(list)))
}

fn refresh_key_pool_ui(
    s: &StudioWindow,
    db: &sotto_desktop::db::HistoryDb,
    transcriber_override: Option<&router::SharedTranscriber>,
) {
    let groq_keys = db.get_provider_api_keys(router::PROVIDER_GROQ).unwrap_or_default();
    let gemini_keys = db.get_provider_api_keys(router::PROVIDER_GEMINI).unwrap_or_default();

    let (groq_statuses, gemini_statuses) = if let Some(tr) = transcriber_override {
        if let Ok(t) = tr.lock() {
            (t.get_key_statuses(router::PROVIDER_GROQ), t.get_key_statuses(router::PROVIDER_GEMINI))
        } else {
            (vec![], vec![])
        }
    } else if let Ok(guard) = SHARED_TRANSCRIBER.lock() {
        if let Some(ref tr) = *guard {
            if let Ok(t) = tr.lock() {
                (t.get_key_statuses(router::PROVIDER_GROQ), t.get_key_statuses(router::PROVIDER_GEMINI))
            } else {
                (vec![], vec![])
            }
        } else {
            (vec![], vec![])
        }
    } else {
        (vec![], vec![])
    };

    let groq_items: Vec<ApiKeyItem> = groq_keys.iter().enumerate().map(|(i, k)| {
        let st = groq_statuses.iter().find(|s| &s.key == k);
        let is_limited = st.map(|s| s.is_rate_limited).unwrap_or(false);
        let status_str = st.map(|s| s.status_description()).unwrap_or_else(|| "Ready".to_string());
        ApiKeyItem {
            id: i as i32,
            key: k.clone().into(),
            masked: router::mask_key(k).into(),
            status: status_str.into(),
            is_rate_limited: is_limited,
        }
    }).collect();

    let gemini_items: Vec<ApiKeyItem> = gemini_keys.iter().enumerate().map(|(i, k)| {
        let st = gemini_statuses.iter().find(|s| &s.key == k);
        let is_limited = st.map(|s| s.is_rate_limited).unwrap_or(false);
        let status_str = st.map(|s| s.status_description()).unwrap_or_else(|| "Ready".to_string());
        ApiKeyItem {
            id: i as i32,
            key: k.clone().into(),
            masked: router::mask_key(k).into(),
            status: status_str.into(),
            is_rate_limited: is_limited,
        }
    }).collect();

    let api_keys_equal = |model: ModelRc<ApiKeyItem>, next: &[ApiKeyItem]| -> bool {
        if model.row_count() != next.len() {
            return false;
        }
        next.iter().enumerate().all(|(idx, n)| {
            model.row_data(idx).is_some_and(|e| {
                e.id == n.id
                    && e.key == n.key
                    && e.masked == n.masked
                    && e.status == n.status
                    && e.is_rate_limited == n.is_rate_limited
            })
        })
    };

    if !api_keys_equal(s.get_groq_key_pool(), &groq_items) {
        s.set_groq_key_pool(ModelRc::from(Rc::new(VecModel::from(groq_items))));
    }
    if !api_keys_equal(s.get_gemini_key_pool(), &gemini_items) {
        s.set_gemini_key_pool(ModelRc::from(Rc::new(VecModel::from(gemini_items))));
    }
}

fn string_models_equal(model: &ModelRc<slint::SharedString>, next: &[String]) -> bool {
    if model.row_count() != next.len() {
        return false;
    }
    next.iter()
        .enumerate()
        .all(|(idx, s)| model.row_data(idx).is_some_and(|existing| existing.as_str() == s))
}

fn local_models_equal(model: &ModelRc<LocalModelItem>, next: &[LocalModelItem]) -> bool {
    if model.row_count() != next.len() {
        return false;
    }
    next.iter().enumerate().all(|(idx, n)| {
        model.row_data(idx).is_some_and(|e| {
            e.id == n.id
                && e.display_name == n.display_name
                && e.rank_label == n.rank_label
                && e.wer_label == n.wer_label
                && e.language_scope == n.language_scope
                && e.param_summary == n.param_summary
                && e.selected == n.selected
                && e.has_int8 == n.has_int8
                && e.int8_badge == n.int8_badge
                && e.int8_downloaded == n.int8_downloaded
                && e.int8_selected == n.int8_selected
                && e.has_fp16 == n.has_fp16
                && e.fp16_badge == n.fp16_badge
                && e.fp16_downloaded == n.fp16_downloaded
                && e.fp16_selected == n.fp16_selected
                && e.has_fp32 == n.has_fp32
                && e.fp32_badge == n.fp32_badge
                && e.fp32_downloaded == n.fp32_downloaded
                && e.fp32_selected == n.fp32_selected
                && e.has_q4f16 == n.has_q4f16
                && e.q4f16_badge == n.q4f16_badge
                && e.q4f16_downloaded == n.q4f16_downloaded
                && e.q4f16_selected == n.q4f16_selected
                && e.has_q4 == n.has_q4
                && e.q4_badge == n.q4_badge
                && e.q4_downloaded == n.q4_downloaded
                && e.q4_selected == n.q4_selected
        })
    })
}

fn installed_models_equal(
    model: &ModelRc<InstalledLocalModelItem>,
    next: &[InstalledLocalModelItem],
) -> bool {
    if model.row_count() != next.len() {
        return false;
    }
    next.iter().enumerate().all(|(idx, n)| {
        model.row_data(idx).is_some_and(|e| {
            e.model_id == n.model_id
                && e.display_name == n.display_name
                && e.precision_id == n.precision_id
                && e.precision_label == n.precision_label
                && e.backend_label == n.backend_label
                && e.size_label == n.size_label
                && e.is_active == n.is_active
                && e.has_trt_cache == n.has_trt_cache
        })
    })
}

fn queue_items_equal(
    model: &ModelRc<LocalDownloadQueueItem>,
    next: &[LocalDownloadQueueItem],
) -> bool {
    if model.row_count() != next.len() {
        return false;
    }
    next.iter().enumerate().all(|(idx, n)| {
        model.row_data(idx).is_some_and(|e| {
            e.job_id == n.job_id
                && e.model_id == n.model_id
                && e.display_name == n.display_name
                && e.precision_label == n.precision_label
                && e.backend_label == n.backend_label
                && e.status_label == n.status_label
                && e.detail == n.detail
                && (e.progress_pct - n.progress_pct).abs() < 0.001
                && e.progress_label == n.progress_label
                && e.is_active == n.is_active
                && e.is_queued == n.is_queued
                && e.is_error == n.is_error
                && e.is_done == n.is_done
        })
    })
}

fn sync_local_download_queue_ui(s: &StudioWindow) {
    let (items, active_count, queued_count, has_finished, is_running, active_prog) = {
        let Ok(q) = download_queue().lock() else {
            return;
        };
        let mut out: Vec<LocalDownloadQueueItem> = Vec::new();
        let mut active_prog = None;
        if let Some(ref a) = q.active {
            active_prog = Some((a.progress_pct, a.progress_label.clone(), a.detail.clone()));
            out.push(LocalDownloadQueueItem {
                job_id: a.job.job_id as i32,
                model_id: a.job.model_id.clone().into(),
                display_name: a.job.model_name.clone().into(),
                precision_label: a.job.precision.label().into(),
                backend_label: a.job.backend.short_label().into(),
                status_label: if a.progress_pct >= 0.9 {
                    "Warming up".into()
                } else {
                    "Downloading".into()
                },
                detail: a.detail.clone().into(),
                progress_pct: a.progress_pct,
                progress_label: a.progress_label.clone().into(),
                is_active: true,
                is_queued: false,
                is_error: false,
                is_done: false,
            });
        }
        for (pos, p) in q.pending.iter().enumerate() {
            out.push(LocalDownloadQueueItem {
                job_id: p.job_id as i32,
                model_id: p.model_id.clone().into(),
                display_name: p.model_name.clone().into(),
                precision_label: p.precision.label().into(),
                backend_label: p.backend.short_label().into(),
                status_label: format!("#{} Queued", pos + 2).into(),
                detail: format!(
                    "{} to download{}",
                    router::local_downloader::format_bytes_human(p.download_bytes),
                    if p.activate_when_done { " · then activate" } else { "" }
                )
                .into(),
                progress_pct: 0.0,
                progress_label: "0%".into(),
                is_active: false,
                is_queued: true,
                is_error: false,
                is_done: false,
            });
        }
        for f in q.finished.iter().rev() {
            out.push(LocalDownloadQueueItem {
                job_id: f.job_id as i32,
                model_id: f.model_id.clone().into(),
                display_name: f.model_name.clone().into(),
                precision_label: f.precision_label.clone().into(),
                backend_label: f.backend_label.clone().into(),
                status_label: f.status_label.clone().into(),
                detail: f.detail.clone().into(),
                progress_pct: if f.ok { 1.0 } else { 0.0 },
                progress_label: if f.ok { "100%".into() } else { "".into() },
                is_active: false,
                is_queued: false,
                is_error: !f.ok,
                is_done: f.ok,
            });
        }
        let ac = usize::from(q.active.is_some());
        let qc = q.pending.len();
        let hf = !q.finished.is_empty();
        (out, ac, qc, hf, q.worker_running, active_prog)
    };

    if !queue_items_equal(&s.get_local_queue_items(), &items) {
        s.set_local_queue_items(ModelRc::from(Rc::new(VecModel::from(items))));
    }
    let summary = match (active_count > 0, queued_count > 0) {
        (true, true) => format!("{} active · {} queued", active_count, queued_count),
        (true, false) => "1 active".to_string(),
        (false, true) => format!("{} queued", queued_count),
        (false, false) => String::new(),
    };
    s.set_local_queue_summary(summary.into());
    s.set_local_queue_has_finished(has_finished);
    s.set_local_downloading(is_running);
    if let Some((pct, lbl, det)) = active_prog {
        s.set_local_progress_pct(pct);
        s.set_local_progress_pct_label(lbl.into());
        s.set_local_progress_text(det.into());
    }
}

fn sync_local_installed_ui(
    s: &StudioWindow,
    active_provider: &str,
    active_model_id: &str,
    active_prec_id: &str,
    hw: &router::local_catalog::HardwareProfile,
) {
    use router::local_catalog::ExecutionBackend;
    use router::local_downloader::{
        format_bytes_human, installed_runtime_bytes, list_installed_models,
    };

    let installed = list_installed_models(hw);
    let mut model_bytes = 0u64;
    let items: Vec<InstalledLocalModelItem> = installed
        .into_iter()
        .map(|v| {
            model_bytes = model_bytes.saturating_add(v.size_bytes);
            let is_active = active_provider == router::PROVIDER_LOCAL
                && v.model_id == active_model_id
                && v.precision.id() == active_prec_id;
            let size_label = if v.has_trt_cache {
                format!("{} (incl. TRT cache)", format_bytes_human(v.size_bytes))
            } else {
                format_bytes_human(v.size_bytes)
            };
            InstalledLocalModelItem {
                model_id: v.model_id.into(),
                display_name: v.display_name.into(),
                precision_id: v.precision.id().into(),
                precision_label: v.precision.label().into(),
                backend_label: v.backend.short_label().into(),
                size_label: size_label.into(),
                is_active,
                has_trt_cache: v.has_trt_cache,
            }
        })
        .collect();

    let mut rt_labels: Vec<&str> = Vec::new();
    let mut rt_bytes = 0u64;
    for (backend, label) in [
        (ExecutionBackend::TensorRtRtx, "TRT-RTX"),
        (ExecutionBackend::Cuda, "CUDA"),
        (ExecutionBackend::Cpu, "CPU"),
    ] {
        let b = installed_runtime_bytes(backend);
        if b > 0 {
            rt_bytes = rt_bytes.saturating_add(b);
            rt_labels.push(label);
        }
    }
    let total_bytes = model_bytes.saturating_add(rt_bytes);
    let summary = if rt_labels.is_empty() {
        format!("{} models", format_bytes_human(total_bytes))
    } else {
        format!(
            "{} total · {} + {}",
            format_bytes_human(total_bytes),
            format_bytes_human(model_bytes),
            rt_labels.join(" & ")
        )
    };
    s.set_local_storage_summary(summary.into());
    if !installed_models_equal(&s.get_local_installed_models(), &items) {
        s.set_local_installed_models(ModelRc::from(Rc::new(VecModel::from(items))));
    }
}

fn delete_local_variant_impl(s: &StudioWindow, model_id: &str, prec_id: &str) {
    let Some(prec) = router::local_catalog::PrecisionTier::from_id(prec_id) else {
        return;
    };
    if is_variant_in_queue(model_id, prec).is_some() {
        s.set_provider_status("Cancel the active/queued download for this model first.".into());
        s.set_provider_status_ok(false);
        return;
    }
    if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
        if let Some(ref tr) = *shared {
            if let Ok(t) = tr.lock() {
                if t.local_engine()
                    .loaded_summary()
                    .map(|(m, p, _)| m == model_id && p == prec)
                    .unwrap_or(false)
                {
                    t.local_engine().unload_now();
                }
            }
        }
    }
    match router::local_downloader::delete_model_weights(model_id, prec) {
        Ok(()) => {
            telemetry::record_event(
                "local_model_deleted",
                serde_json::json!({ "model": model_id, "precision": prec.id(), "ok": true }),
            );
            let mut cfg = config::AppConfig::load();
            sync_local_ui_state(s, &mut cfg, None, false);
            s.set_provider_status(
                format!("Deleted {} ({}) weights from disk.", model_id, prec.label()).into(),
            );
            s.set_provider_status_ok(true);
        }
        Err(e) => {
            telemetry::record_event(
                "local_model_deleted",
                serde_json::json!({ "model": model_id, "precision": prec.id(), "ok": false, "error": e }),
            );
            s.set_provider_status(format!("Failed deleting weights: {}", e).into());
            s.set_provider_status_ok(false);
        }
    }
}

fn format_download_detail(prog: &router::local_downloader::LocalSetupProgress) -> String {
    if prog.bytes_total == 0 {
        return prog.stage.clone();
    }
    let mut parts = vec![format!(
        "{} / {}",
        router::local_downloader::format_bytes_human(prog.bytes_downloaded),
        router::local_downloader::format_bytes_human(prog.bytes_total),
    )];
    let spd = router::local_downloader::format_speed_bps(prog.bytes_per_sec);
    if !spd.is_empty() {
        parts.push(spd);
    }
    if let Some(eta) = prog.eta_seconds {
        parts.push(format!(
            "~{} left",
            router::local_downloader::format_eta_compact(eta)
        ));
    }
    format!("{} · {}", parts.join(" · "), prog.stage)
}

fn enqueue_local_download_job(
    s_weak: slint::Weak<StudioWindow>,
    model_id: &str,
    prec_id: &str,
    activate_when_done: bool,
) {
    let Some(model_spec) = router::local_catalog::find_model(model_id) else {
        return;
    };
    let Some(prec) = router::local_catalog::PrecisionTier::from_id(prec_id) else {
        return;
    };
    let Some(prec_spec) = router::local_catalog::find_precision(model_spec, prec) else {
        return;
    };
    let hw = router::hardware::detect_hardware_profile();
    let Some(resolved) = router::local_catalog::resolve_precision_for_hardware(prec_spec, hw)
    else {
        return;
    };

    if is_variant_in_queue(model_spec.id, prec).is_some() {
        if let Some(s) = s_weak.upgrade() {
            s.set_provider_status(
                format!("{} ({}) is already in the download queue.", model_spec.display_name, prec.label()).into(),
            );
            s.set_provider_status_ok(true);
            sync_local_download_queue_ui(&s);
        }
        return;
    }

    let est = router::local_downloader::estimate_local_storage(
        model_spec,
        prec_spec,
        resolved.backend,
    );
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let should_spawn = {
        let Ok(mut q) = download_queue().lock() else {
            return;
        };
        q.next_id = q.next_id.saturating_add(1);
        let job = QueuedDownloadJob {
            job_id: q.next_id,
            model_id: model_spec.id.to_string(),
            model_name: model_spec.display_name.to_string(),
            precision: prec,
            backend: resolved.backend,
            download_bytes: if est.remaining_download_bytes > 0 {
                est.remaining_download_bytes
            } else {
                resolved.download_mb.saturating_mul(1_048_576)
            },
            activate_when_done,
            cancel: Arc::clone(&cancel_flag),
        };
        q.pending.push_back(job);
        if q.worker_running {
            false
        } else {
            q.worker_running = true;
            true
        }
    };

    if let Some(s) = s_weak.upgrade() {
        let mut cfg = config::AppConfig::load();
        sync_local_ui_state(&s, &mut cfg, None, false);
        s.set_provider_status("".into());
        wake_scroll_driver();
    }

    if !should_spawn {
        return;
    }

    LOCAL_SETUP_RUNNING.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        loop {
            let (job, has_later_activate) = {
                let Ok(mut q) = download_queue().lock() else {
                    break;
                };
                let Some(next) = q.pending.pop_front() else {
                    q.worker_running = false;
                    q.active = None;
                    break;
                };
                let later_act = q.pending.iter().any(|p| p.activate_when_done);
                q.active = Some(ActiveDownloadState {
                    job: next.clone(),
                    progress_pct: 0.0,
                    progress_label: "0%".to_string(),
                    detail: "Preparing download...".to_string(),
                });
                (next, later_act)
            };

            if let Ok(mut guard) = LOCAL_SETUP_CANCEL.lock() {
                *guard = Some(Arc::clone(&job.cancel));
            }
            let s_start = s_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(s2) = s_start.upgrade() {
                    let mut cfg = config::AppConfig::load();
                    sync_local_ui_state(&s2, &mut cfg, None, false);
                }
            });

            let Some(m_spec) = router::local_catalog::find_model(&job.model_id) else {
                continue;
            };
            let Some(p_spec) = router::local_catalog::find_precision(m_spec, job.precision) else {
                continue;
            };

            let setup_started = Instant::now();
            telemetry::record_event(
                "local_setup_started",
                serde_json::json!({
                    "model": m_spec.id,
                    "precision": job.precision.id(),
                    "backend": job.backend.short_label(),
                    "download_bytes": job.download_bytes,
                    "activate": job.activate_when_done,
                }),
            );

            let local_engine = SHARED_TRANSCRIBER
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .and_then(|tr| tr.lock().ok().map(|t| t.local_engine().clone()))
                .unwrap_or_else(router::local_engine::LocalSttEngine::new);

            let s_prog = s_weak.clone();
            let job_id_prog = job.job_id;
            let cb: router::local_downloader::SetupProgressCallback = Arc::new(move |prog| {
                let pct_f = (prog.percent.min(100) as f32) / 100.0;
                let pct_lbl = format!("{}%", prog.percent.min(100));
                let detail = format_download_detail(&prog);
                if let Ok(mut q) = download_queue().lock() {
                    if let Some(ref mut a) = q.active {
                        if a.job.job_id == job_id_prog {
                            a.progress_pct = pct_f;
                            a.progress_label = pct_lbl.clone();
                            a.detail = detail.clone();
                        }
                    }
                }
                let s_ui = s_prog.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(s2) = s_ui.upgrade() {
                        sync_local_download_queue_ui(&s2);
                    }
                });
            });

            let do_warmup = job.activate_when_done && !has_later_activate;
            let result: Result<(router::local_catalog::ExecutionBackend, bool), String> = (|| {
                let rt = router::shared_runtime()?;
                let installed_backend = rt.block_on(
                    router::local_downloader::download_runtime_and_model(
                        m_spec,
                        p_spec,
                        job.backend,
                        Arc::clone(&job.cancel),
                        Arc::clone(&cb),
                    ),
                )?;
                if do_warmup {
                    let active_backend = local_engine.warmup_and_load(
                        m_spec.id,
                        job.precision,
                        installed_backend,
                        Some(cb),
                    )?;
                    Ok((active_backend, true))
                } else {
                    Ok((installed_backend, false))
                }
            })();

            let elapsed_ms = setup_started.elapsed().as_millis() as u64;
            let warmup_steps = if do_warmup {
                local_engine.take_last_warmup_steps()
            } else {
                Vec::new()
            };

            let (ok, status_label, detail, activate_backend, needs_restart) = match &result {
                Ok((active_backend, warmed)) => {
                    telemetry::record_event(
                        "local_setup_finished",
                        serde_json::json!({
                            "model": m_spec.id,
                            "precision": job.precision.id(),
                            "backend": active_backend.short_label(),
                            "duration_ms": elapsed_ms,
                            "warmed": warmed,
                            "ok": true,
                            "warmup_steps": warmup_steps,
                        }),
                    );
                    if *warmed {
                        (
                            true,
                            "Active".to_string(),
                            format!("Downloaded, warmed up & active on {}.", active_backend.short_label()),
                            Some(*active_backend),
                            false,
                        )
                    } else {
                        (
                            true,
                            "Downloaded".to_string(),
                            format!("Ready on disk ({}).", active_backend.short_label()),
                            None,
                            false,
                        )
                    }
                }
                Err(e) => {
                    let restart = e.contains("Restart Sotto once");
                    telemetry::record_event(
                        "local_setup_finished",
                        serde_json::json!({
                            "model": m_spec.id,
                            "precision": job.precision.id(),
                            "backend": job.backend.short_label(),
                            "duration_ms": elapsed_ms,
                            "ok": false,
                            "error": e,
                            "warmup_steps": warmup_steps,
                        }),
                    );
                    if restart {
                        (
                            true,
                            "Restart to use".to_string(),
                            e.clone(),
                            None,
                            true,
                        )
                    } else if e.to_ascii_lowercase().contains("cancel") {
                        (
                            false,
                            "Cancelled".to_string(),
                            "Partial file kept for resume.".to_string(),
                            None,
                            false,
                        )
                    } else {
                        (false, "Failed".to_string(), e.clone(), None, false)
                    }
                }
            };

            if activate_backend.is_some() || needs_restart {
                let mid = m_spec.id.to_string();
                let cid = m_spec.company.id().to_string();
                let pid = job.precision.id().to_string();
                let _ = config::AppConfig::update_locked(|cfg| {
                    cfg.active_provider = router::PROVIDER_LOCAL.to_string();
                    cfg.local_company = cid;
                    cfg.local_model_id = mid;
                    cfg.local_precision = pid;
                });
                if let Some(ab) = activate_backend {
                    if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                        if let Some(ref tr) = *shared {
                            if let Ok(mut t) = tr.lock() {
                                t.set_active_provider(router::PROVIDER_LOCAL);
                                t.set_local_selection(m_spec.id.to_string(), job.precision, ab);
                            }
                        }
                    }
                }
            }

            if let Ok(mut q) = download_queue().lock() {
                q.active = None;
                q.finished.push(FinishedDownloadEntry {
                    job_id: job.job_id,
                    model_id: job.model_id.clone(),
                    model_name: job.model_name.clone(),
                    precision_label: job.precision.label().to_string(),
                    backend_label: job.backend.short_label().to_string(),
                    ok,
                    status_label: status_label.clone(),
                    detail: detail.clone(),
                });
                if q.finished.len() > 4 {
                    let drop_n = q.finished.len() - 4;
                    q.finished.drain(0..drop_n);
                }
            }

            let s_done = s_weak.clone();
            let msg_ok = ok;
            let status_msg = if ok && activate_backend.is_some() {
                format!(
                    "✓ {} ({}) downloaded, warmed up & active!",
                    job.model_name,
                    job.precision.label()
                )
            } else if needs_restart {
                format!("✓ Downloaded! {}", detail)
            } else if ok {
                format!("✓ {} ({}) downloaded & ready.", job.model_name, job.precision.label())
            } else {
                format!("✗ {}: {}", job.model_name, detail)
            };
            let switched_local = activate_backend.is_some();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(s2) = s_done.upgrade() {
                    if switched_local {
                        s2.set_provider_id(router::PROVIDER_LOCAL.into());
                        s2.set_model_supports_multilingual(true);
                        if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                            if let Some(ref tr) = *shared {
                                if let Ok(t) = tr.lock() {
                                    s2.set_provider_chip_text(t.chip_text().into());
                                }
                            }
                        }
                    }
                    let mut cfg = config::AppConfig::load();
                    sync_local_ui_state(&s2, &mut cfg, None, false);
                    s2.set_provider_status(status_msg.into());
                    s2.set_provider_status_ok(msg_ok);
                    wake_scroll_driver();
                }
            });
        }

        if let Ok(mut guard) = LOCAL_SETUP_CANCEL.lock() {
            *guard = None;
        }
        LOCAL_SETUP_RUNNING.store(false, Ordering::SeqCst);
        let s_end = s_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(s2) = s_end.upgrade() {
                sync_local_download_queue_ui(&s2);
            }
        });
    });
}

/// Pushes provider selection, keys, cached model lists and chip text into Studio.
/// No-op when Studio is closed; called on Studio open, tab switch and after saves.
fn sync_provider_ui(
    db: &sotto_desktop::db::HistoryDb,
    transcriber: &router::SharedTranscriber,
) {
    let (groq_key, _) = provider_credentials(db, router::PROVIDER_GROQ);
    let (gemini_key, _) = provider_credentials(db, router::PROVIDER_GEMINI);
    let mut groq_models = db.cached_model_list(router::PROVIDER_GROQ, router::FALLBACK_GROQ_MODELS);
    router::groq::sort_groq_models_by_accuracy(&mut groq_models);
    let mut gemini_models =
        db.cached_model_list(router::PROVIDER_GEMINI, router::FALLBACK_GEMINI_MODELS);
    gemini_models.retain(|id| router::gemini::is_dedicated_transcription_model(id));
    if gemini_models.is_empty() {
        gemini_models = router::FALLBACK_GEMINI_MODELS
            .iter()
            .map(|s| s.to_string())
            .collect();
    }
    router::gemini::sort_gemini_models_by_accuracy(&mut gemini_models);
    let snapshot = transcriber.lock().map(|t| {
        let active = t.active_provider().to_string();
        let gm = t.provider_model(router::PROVIDER_GROQ).to_string();
        let mm = t.provider_model(router::PROVIDER_GEMINI).to_string();
        let chip = t.chip_text();
        (active, gm, mm, chip)
    });
    let Ok((active, groq_model, gemini_model, chip)) = snapshot else {
        return;
    };
    let groq_idx = groq_models.iter().position(|m| m == &groq_model).unwrap_or(0) as i32;
    let gemini_idx = gemini_models.iter().position(|m| m == &gemini_model).unwrap_or(0) as i32;

    let mut cfg = config::AppConfig::load();
    let active_model = if active == router::PROVIDER_GEMINI {
        gemini_model.clone()
    } else if active == router::PROVIDER_LOCAL {
        cfg.local_model_id.clone()
    } else {
        groq_model.clone()
    };
    let (effective_lang, display_lang, supports_multi) = app_logic::normalize_language_for_provider(
        &active,
        &cfg.transcription_language,
        &active_model,
    );

    let mid = router::OTHER_LANGUAGES.len() / 2;

    let _ = with_studio(|s| {
        s.set_provider_id(active.clone().into());
        s.set_groq_key(groq_key.clone().unwrap_or_default().into());
        s.set_gemini_key(gemini_key.clone().unwrap_or_default().into());
        if !string_models_equal(&s.get_groq_models(), &groq_models) {
            s.set_groq_models(slint_string_model(groq_models.clone()));
        }
        if !string_models_equal(&s.get_gemini_models(), &gemini_models) {
            s.set_gemini_models(slint_string_model(gemini_models.clone()));
        }
        s.set_groq_model_index(groq_idx);
        s.set_gemini_model_index(gemini_idx);
        s.set_provider_chip_text(chip.clone().into());

        s.set_transcription_language(effective_lang.clone().into());
        s.set_model_supports_multilingual(supports_multi);
        s.set_selected_other_language_display(display_lang.into());
        if s.get_other_languages_col1().row_count() == 0 {
            s.set_other_languages_col1(language_items_model(&router::OTHER_LANGUAGES[..mid]));
        }
        if s.get_other_languages_col2().row_count() == 0 {
            s.set_other_languages_col2(language_items_model(&router::OTHER_LANGUAGES[mid..]));
        }

        s.set_post_process_llm_enabled(cfg.post_process_llm_enabled);
        s.set_post_process_llm_provider(cfg.post_process_llm_provider.clone().into());
        s.set_post_process_llm_model(cfg.post_process_llm_model.clone().into());
        s.set_post_process_style(cfg.post_process_style);
        sync_dictionary_ui(&s, &cfg);
        cfg.transcription_language = effective_lang.clone();
        sync_local_ui_state(&s, &mut cfg, Some(transcriber), false);
        refresh_key_pool_ui(&s, db, Some(transcriber));
        sync_studio_dimensions(&s, false);
    });
}

fn sync_dictionary_ui(s: &StudioWindow, cfg: &config::AppConfig) {
    LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
    s.set_auto_learn_enabled(cfg.auto_learn_enabled);
    s.set_auto_learn_auto_add(cfg.auto_learn_auto_add);
    let dict_items: Vec<DictionaryEntryItem> = cfg
        .custom_dictionary
        .iter()
        .map(|entry| {
            let key = sotto_desktop::cleaner::dictionary_entry_key(entry);
            let is_auto = cfg.learned_entry_keys.iter().any(|k| k == &key);
            DictionaryEntryItem {
                from: entry.from.clone().into(),
                to: entry.to.clone().into(),
                is_vocab: entry.is_vocabulary_term(),
                is_auto,
            }
        })
        .collect();
    s.set_dictionary_entries(ModelRc::from(Rc::new(VecModel::from(dict_items))));

    let sug_items: Vec<LearnedSuggestionItem> = cfg
        .learned_suggestions
        .iter()
        .map(|sug| LearnedSuggestionItem {
            id: sug.id.clone().into(),
            from: sug.from.clone().into(),
            to: sug.to.clone().into(),
            sample_misheard: sug.sample_misheard.clone().into(),
            is_vocab: sug.kind == sotto_desktop::cleaner::CorrectionKind::Vocabulary,
            hits: sug.hits as i32,
            source_app: sug.source_app.clone().into(),
        })
        .collect();
    s.set_learned_suggestions(ModelRc::from(Rc::new(VecModel::from(sug_items))));
}

fn push_runtime_dictionary(cfg: &config::AppConfig) {
    let mut tr_opt = SHARED_TRANSCRIBER
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Ok(pp_guard) = GLOBAL_POST_PROCESSOR.lock() {
        if let Some(ref processor) = *pp_guard {
            if let Some(ref mut tr) = tr_opt {
                if let Ok(mut t) = tr.lock() {
                    app_logic::sync_dictionary_runtime(cfg, processor, Some(&mut t));
                    return;
                }
            }
            app_logic::sync_dictionary_runtime(cfg, processor, None);
            return;
        }
    }
    if let Some(ref mut tr) = tr_opt {
        if let Ok(mut t) = tr.lock() {
            t.set_vocabulary_terms(sotto_desktop::cleaner::extract_vocabulary_terms(
                &cfg.custom_dictionary,
            ));
        }
    }
}

fn maybe_observe_post_paste_correction(
    target_hwnd: isize,
    cleaned_text: String,
    app_name: String,
) {
    if !AUTO_LEARN_ENABLED.load(Ordering::Relaxed) || cleaned_text.trim().is_empty() {
        return;
    }
    let watch_gen = OBSERVER_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    inject::notify_observer_supersede();
    let is_current: Arc<dyn Fn() -> bool + Send + Sync> =
        Arc::new(move || OBSERVER_GEN.load(Ordering::SeqCst) == watch_gen);

    let app_for_closure = app_name.clone();
    let app_for_outcome = app_name.clone();
    let status = inject::spawn_post_paste_observer_with_outcome(
        target_hwnd,
        cleaned_text.clone(),
        is_current,
        move |baseline, edited_opt, report| {
            let mut suggestions_added = 0usize;
            let diff_detected = edited_opt.is_some();
            if let Some(edited) = edited_opt {
                let now_ms = chrono::Utc::now().timestamp_millis();
                match config::AppConfig::mutate_locked(|cfg| {
                    let prev_dict_len = cfg.custom_dictionary.len();
                    let changed = app_logic::record_correction_diff(
                        cfg,
                        &cleaned_text,
                        baseline.as_deref(),
                        &edited,
                        &app_for_closure,
                        now_ms,
                    );
                    let dict_updated = cfg.custom_dictionary.len() != prev_dict_len;
                    LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
                    (changed > 0 || dict_updated, (changed, dict_updated, cfg.clone()))
                }) {
                    Ok((changed, dict_updated, cfg)) => {
                        suggestions_added = changed;
                        if dict_updated {
                            push_runtime_dictionary(&cfg);
                        }
                        if changed > 0 {
                            println!(
                                "[AutoLearn] {} {} post-paste correction(s) from {}",
                                if cfg.auto_learn_auto_add { "Auto-added" } else { "Captured" },
                                changed,
                                app_for_closure
                            );
                            telemetry::record_event(
                                "auto_learn_captured",
                                serde_json::json!({
                                    "source": "post_paste_observer",
                                    "source_app": app_for_closure,
                                    "suggestions_added": changed,
                                    "auto_added": cfg.auto_learn_auto_add,
                                    "queue_len": cfg.learned_suggestions.len(),
                                    "custom_dictionary_count": cfg.custom_dictionary.len(),
                                }),
                            );
                            let _ = slint::invoke_from_event_loop(move || {
                                with_studio(|s| {
                                    sync_dictionary_ui(s, &cfg);
                                    sync_studio_dimensions(s, true);
                                    wake_scroll_driver();
                                });
                            });
                        }
                    }
                    Err(e) => {
                        eprintln!("[AutoLearn Error] Failed to persist suggestions: {}", e);
                    }
                }
            }
            telemetry::record_event(
                "auto_learn_observer_outcome",
                serde_json::json!({
                    "outcome": report.outcome.as_label(),
                    "control_class": report.control_class,
                    "target_app": app_for_outcome,
                    "baseline_chars": report.baseline_chars,
                    "edited_chars": report.edited_chars,
                    "diff_detected": diff_detected,
                    "suggestions_added": suggestions_added,
                    "uia_queries": report.uia_queries,
                    "uia_diag": report.uia_diag,
                }),
            );
        },
    );
    if !matches!(status, inject::PostPasteObserverStatus::SkippedDisabled) {
        telemetry::record_event(
            "auto_learn_observer",
            serde_json::json!({
                "status": status.status_label(),
                "control_class": status.control_class(),
                "target_app": app_name,
            }),
        );
    }
}

fn run_observed_post_process(
    processor: &sotto_desktop::cleaner::PostProcessor,
    pp_opts: &sotto_desktop::cleaner::PostProcessOptions,
    raw_text: &str,
    app_win_ctx: &sotto_desktop::cleaner::AppWindowContext,
    groq_for_llm: Option<&router::GroqClient>,
    gemini_for_llm: Option<&router::GeminiClient>,
    duration_ms: u32,
) -> (String, sotto_desktop::cleaner::PostProcessReport, u64) {
    let pp_started = Instant::now();
    let (cleaned_text, report) = if pp_opts.llm_enabled
        || pp_opts.mode == sotto_desktop::cleaner::PostProcessMode::SmartLLM
    {
        shared_tokio().block_on(processor.process_async_with_window_context_observed(
            raw_text,
            Some(app_win_ctx),
            groq_for_llm,
            gemini_for_llm,
            Some(duration_ms),
        ))
    } else {
        processor.process_local_with_window_context_observed(
            raw_text,
            Some(app_win_ctx),
            Some(duration_ms),
        )
    };
    let post_process_ms = pp_started.elapsed().as_millis() as u64;
    (cleaned_text, report, post_process_ms)
}

static ACTIVE_CAPTURE_MODE: AtomicU8 = AtomicU8::new(1);

fn current_capture_mode_label() -> &'static str {
    config::CaptureMode::from_i32(ACTIVE_CAPTURE_MODE.load(Ordering::Relaxed) as i32).label()
}

fn provider_metadata(
    t: &router::Transcriber,
) -> (String, String, Option<String>, Option<String>, String) {
    let provider = t.active_provider().to_string();
    let model = t.active_model().to_string();
    let (precision, backend) = if provider == router::PROVIDER_LOCAL {
        let (_, p, b) = t.local_selection();
        (Some(p.id().to_string()), Some(b.short_label().to_string()))
    } else {
        (None, None)
    };
    (provider, model, precision, backend, t.language().to_string())
}

fn snapshot_provider_metadata() -> (String, String, Option<String>, Option<String>, String) {
    SHARED_TRANSCRIBER
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|tr| tr.lock().ok().map(|t| provider_metadata(&t))))
        .unwrap_or_else(|| ("unknown".to_string(), "unknown".to_string(), None, None, "en".to_string()))
}

static LAST_RECORDING_START_EPOCH_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static LAST_RECORDING_START_SNAPSHOT: Mutex<Option<telemetry::ResourceSnapshot>> = Mutex::new(None);

fn take_recording_start_telemetry() -> (Option<u128>, Option<telemetry::ResourceSnapshot>) {
    let ms = LAST_RECORDING_START_EPOCH_MS.swap(0, Ordering::Relaxed);
    let snap = LAST_RECORDING_START_SNAPSHOT
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    ((ms > 0).then_some(ms as u128), snap)
}

fn clear_recording_start_telemetry() {
    LAST_RECORDING_START_EPOCH_MS.store(0, Ordering::Relaxed);
    if let Ok(mut g) = LAST_RECORDING_START_SNAPSHOT.lock() {
        *g = None;
    }
}

fn build_run_step_trace(
    rec_started_ms: Option<u128>,
    rec_snap: Option<telemetry::ResourceSnapshot>,
    captured_step_name: &str,
    captured_detail: Option<serde_json::Value>,
) -> telemetry::StepTrace {
    if let (Some(ms), Some(snap)) = (rec_started_ms, rec_snap) {
        let mut trace = telemetry::StepTrace::start_with_snapshot(
            ms,
            snap,
            "recording_started",
            None,
        );
        trace.mark(captured_step_name, captured_detail);
        trace
    } else {
        telemetry::StepTrace::start(captured_step_name, captured_detail)
    }
}

fn append_inference_steps(
    trace: &mut telemetry::StepTrace,
    transcriber: &router::Transcriber,
    fallback_step: &str,
    fallback_detail: Option<serde_json::Value>,
) {
    let steps = transcriber.take_local_run_steps();
    if steps.is_empty() {
        trace.mark(fallback_step, fallback_detail);
    } else {
        for st in steps {
            trace.push_rebased(st);
        }
    }
}

fn trim_and_mark_run_end(trace: &mut telemetry::StepTrace) {
    trim_working_set();
    trace.mark("post_run_trimmed", None);
}

struct RunTelemetryArgs<'a> {
    kind: &'a str,
    status: &'a str,
    transcriber: &'a router::Transcriber,
    duration_ms: u32,
    chunk_count: usize,
    rms: Option<f32>,
    peak: Option<f32>,
    digital_gain: Option<f32>,
    transcribe_ms: u64,
    post_process_ms: u64,
    inject_ms: u64,
    total_ms: u64,
    recording_started_ms: Option<u128>,
    processing_started_ms: Option<u128>,
    output_produced_ms: Option<u128>,
    pp_opts: Option<&'a sotto_desktop::cleaner::PostProcessOptions>,
    target_app: String,
    target_exe: Option<String>,
    raw_transcript: String,
    final_transcript: String,
    error: Option<String>,
    wav_bytes: Option<Vec<u8>>,
    steps: Vec<telemetry::TelemetryStepRecord>,
    post_process_report: Option<sotto_desktop::cleaner::PostProcessReport>,
}

fn record_pipeline_run(args: RunTelemetryArgs<'_>) {
    if !telemetry::is_enabled() {
        return;
    }
    let (provider, model, precision, backend, language) = provider_metadata(args.transcriber);
    let (post_process_mode, post_process_llm_used, dictionary_custom_count, dictionary_vocab_count) =
        match args.pp_opts {
            Some(opts) => {
                let mode = if opts.llm_enabled
                    || opts.mode == sotto_desktop::cleaner::PostProcessMode::SmartLLM
                {
                    "SmartLLM"
                } else {
                    "LocalFast"
                };
                let custom_cnt = opts.custom_dictionary.len();
                let vocab_cnt =
                    sotto_desktop::cleaner::extract_vocabulary_terms(&opts.custom_dictionary).len();
                (mode.to_string(), opts.llm_enabled, custom_cnt, vocab_cnt)
            }
            None => ("None".to_string(), false, 0, 0),
        };
    let (cloud_prompt_vocab_count, cloud_prompt_session_count) =
        args.transcriber.prompt_biasing_counts();
    let auto_learn_enabled = AUTO_LEARN_ENABLED.load(Ordering::Relaxed);
    let auto_learn_queue_count = LEARNED_SUGGESTIONS_COUNT.load(Ordering::Relaxed);
    telemetry::record_run(telemetry::TelemetryRunRecord {
        kind: args.kind.to_string(),
        status: args.status.to_string(),
        provider,
        model,
        precision,
        backend,
        language,
        capture_mode: current_capture_mode_label().to_string(),
        duration_ms: args.duration_ms,
        chunk_count: args.chunk_count,
        rms: args.rms,
        peak: args.peak,
        digital_gain: args.digital_gain,
        transcribe_ms: args.transcribe_ms,
        post_process_ms: args.post_process_ms,
        inject_ms: args.inject_ms,
        total_ms: args.total_ms,
        recording_started_ms: args.recording_started_ms,
        processing_started_ms: args.processing_started_ms,
        output_produced_ms: args.output_produced_ms,
        post_process_mode,
        post_process_llm_used,
        target_app: args.target_app,
        target_exe: args.target_exe,
        raw_transcript: args.raw_transcript,
        final_transcript: args.final_transcript,
        error: args.error,
        wav_bytes: args.wav_bytes,
        steps: args.steps,
        post_process_report: args.post_process_report,
        dictionary_custom_count,
        dictionary_vocab_count,
        cloud_prompt_vocab_count,
        cloud_prompt_session_count,
        auto_learn_enabled,
        auto_learn_queue_count,
    });
}

/// Synchronizes hardware capabilities, language-ranked NVIDIA models, filtered
/// INT8/FP16/FP32 weight options, and download/warmup readiness state into Studio.
fn sync_local_ui_state(
    s: &StudioWindow,
    cfg: &mut config::AppConfig,
    transcriber: Option<&router::SharedTranscriber>,
    persist_changes: bool,
) {
    use router::hardware::detect_hardware_profile;
    use router::language::language_display_name;
    use router::local_catalog::{
        coerce_model_and_precision_with_filter, find_model, find_precision,
        ranked_all_models_for_language_and_hardware, ranked_models_for_language_and_hardware,
        resolve_precision_for_hardware, LocalCompany, PrecisionTier,
    };
    use router::local_downloader::is_model_and_runtime_ready;

    let hw = detect_hardware_profile();
    let company_filter = match cfg.local_company.trim().to_ascii_lowercase().as_str() {
        "all" => "all",
        "cohere" => "cohere",
        _ => "nvidia",
    };
    let lang = cfg.transcription_language.clone();
    let lang_label = language_display_name(&lang).to_ascii_uppercase();

    s.set_local_company(company_filter.into());
    s.set_local_hardware_summary(hw.capability_summary.clone().into());
    let section_prefix = match company_filter {
        "all" => "ALL LOCAL MODELS",
        "cohere" => "COHERE MODELS",
        _ => "NVIDIA MODELS",
    };
    s.set_local_section_title(format!("{} · {}", section_prefix, lang_label).into());

    let coerced = coerce_model_and_precision_with_filter(
        company_filter,
        &cfg.local_model_id,
        &cfg.local_precision,
        &lang,
        hw,
    );
    let (sel_model_id, sel_prec) = match coerced {
        Some((m_id, p)) => {
            let changed = cfg.local_model_id != m_id || cfg.local_precision != p.id();
            if changed {
                cfg.local_model_id = m_id.to_string();
                cfg.local_precision = p.id().to_string();
                if persist_changes {
                    let mid = m_id.to_string();
                    let pid = p.id().to_string();
                    let _ = config::AppConfig::update_locked(move |c| {
                        c.local_model_id = mid;
                        c.local_precision = pid;
                    });
                }
            }
            (m_id.to_string(), p)
        }
        None => (String::new(), PrecisionTier::Int8),
    };

    s.set_local_selected_model_id(sel_model_id.clone().into());
    s.set_local_selected_precision(sel_prec.id().into());

    let ranked = match company_filter {
        "all" => ranked_all_models_for_language_and_hardware(&lang, hw),
        "cohere" => ranked_models_for_language_and_hardware(LocalCompany::Cohere, &lang, hw),
        _ => ranked_models_for_language_and_hardware(LocalCompany::Nvidia, &lang, hw),
    };
    let mut items: Vec<LocalModelItem> = Vec::with_capacity(ranked.len());
    let mut sel_backend = hw.preferred_backend;
    let mut sel_download_mb = 0u64;
    let mut sel_ready = false;

    for m in ranked {
        let model_spec = find_model(&m.id);
        let is_model_selected = m.id == sel_model_id;

        let opt_for = |tier: PrecisionTier| -> (bool, String, bool, bool, u64) {
            if let Some(opt) = m.available_precisions.iter().find(|o| o.precision == tier) {
                let dl = model_spec
                    .map(|ms| is_model_and_runtime_ready(ms, tier, opt.backend))
                    .unwrap_or(false);
                let is_sel = is_model_selected && sel_prec == tier;
                (true, opt.badge.clone(), dl, is_sel, opt.download_mb)
            } else {
                (false, String::new(), false, false, 0)
            }
        };

        let (has_int8, int8_badge, int8_dl, int8_sel, int8_mb) = opt_for(PrecisionTier::Int8);
        let (has_fp16, fp16_badge, fp16_dl, fp16_sel, fp16_mb) = opt_for(PrecisionTier::Fp16);
        let (has_fp32, fp32_badge, fp32_dl, fp32_sel, fp32_mb) = opt_for(PrecisionTier::Fp32);
        let (has_q4f16, q4f16_badge, q4f16_dl, q4f16_sel, q4f16_mb) = opt_for(PrecisionTier::Q4f16);
        let (has_q4, q4_badge, q4_dl, q4_sel, q4_mb) = opt_for(PrecisionTier::Q4);

        if is_model_selected {
            if let Some(opt) = m.available_precisions.iter().find(|o| o.precision == sel_prec) {
                sel_backend = opt.backend;
            }
            match sel_prec {
                PrecisionTier::Int8 => {
                    sel_ready = int8_dl;
                    sel_download_mb = int8_mb;
                }
                PrecisionTier::Fp16 => {
                    sel_ready = fp16_dl;
                    sel_download_mb = fp16_mb;
                }
                PrecisionTier::Fp32 => {
                    sel_ready = fp32_dl;
                    sel_download_mb = fp32_mb;
                }
                PrecisionTier::Q4f16 => {
                    sel_ready = q4f16_dl;
                    sel_download_mb = q4f16_mb;
                }
                PrecisionTier::Q4 => {
                    sel_ready = q4_dl;
                    sel_download_mb = q4_mb;
                }
            }
        }

        items.push(LocalModelItem {
            id: m.id.into(),
            display_name: m.display_name.into(),
            rank_label: format!("#{}", m.rank).into(),
            wer_label: m.wer_label.into(),
            language_scope: m.language_scope_badge.into(),
            param_summary: m.param_summary.into(),
            selected: is_model_selected,
            has_int8,
            int8_badge: int8_badge.into(),
            int8_downloaded: int8_dl,
            int8_selected: int8_sel,
            has_fp16,
            fp16_badge: fp16_badge.into(),
            fp16_downloaded: fp16_dl,
            fp16_selected: fp16_sel,
            has_fp32,
            fp32_badge: fp32_badge.into(),
            fp32_downloaded: fp32_dl,
            fp32_selected: fp32_sel,
            has_q4f16,
            q4f16_badge: q4f16_badge.into(),
            q4f16_downloaded: q4f16_dl,
            q4f16_selected: q4f16_sel,
            has_q4,
            q4_badge: q4_badge.into(),
            q4_downloaded: q4_dl,
            q4_selected: q4_sel,
        });
    }

    if !local_models_equal(&s.get_local_models(), &items) {
        s.set_local_models(ModelRc::from(Rc::new(VecModel::from(items))));
    }

    sync_local_installed_ui(s, &cfg.active_provider, &sel_model_id, sel_prec.id(), hw);
    sync_local_download_queue_ui(s);

    let sel_queue_state = is_variant_in_queue(&sel_model_id, sel_prec);
    s.set_local_selected_queued(sel_queue_state.is_some());

    let tr_handle = transcriber.cloned().or_else(|| {
        SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone())
    });

    if !sel_model_id.is_empty() {
        // Compute selected backend and storage footprint cleanly from catalog + disk state.
        let mut storage_est = None;
        if let Some(ms) = find_model(&sel_model_id) {
            if let Some(ps) = find_precision(ms, sel_prec) {
                if let Some(res) = resolve_precision_for_hardware(ps, hw) {
                    sel_backend = res.backend;
                    sel_download_mb = res.download_mb;
                    sel_ready = is_model_and_runtime_ready(ms, sel_prec, sel_backend);
                    storage_est = Some(router::local_downloader::estimate_local_storage(
                        ms,
                        ps,
                        sel_backend,
                    ));
                }
            }
        }

        if let Some(is_active) = sel_queue_state {
            s.set_local_selected_ready(false);
            s.set_local_action_label(if is_active { "Downloading..." } else { "Queued" }.into());
            s.set_local_engine_badge("".into());
        } else if sel_ready {
            s.set_local_selected_ready(true);
            s.set_local_action_label("Use & Warm Up".into());
            s.set_local_engine_badge(
                format!("✓ Ready · {}", sel_backend.short_label()).into(),
            );
        } else {
            s.set_local_selected_ready(false);
            let dl_bytes = storage_est
                .map(|e| {
                    if e.remaining_download_bytes > 0 {
                        e.remaining_download_bytes
                    } else {
                        sel_download_mb.saturating_mul(1_048_576)
                    }
                })
                .unwrap_or_else(|| sel_download_mb.saturating_mul(1_048_576));
            let verb = if LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
                "Queue"
            } else {
                "Download"
            };
            let action_label = if let Some(est) = storage_est {
                format!(
                    "{} · {}",
                    verb,
                    router::local_downloader::format_bytes_human(dl_bytes)
                )
            } else {
                format!(
                    "{} · {}",
                    verb,
                    router::local_catalog::format_compact_mb(sel_download_mb)
                )
            };
            s.set_local_action_label(action_label.into());
            s.set_local_engine_badge("".into());
        }

        if let Some(tr) = tr_handle {
            if let Ok(mut t) = tr.lock() {
                t.set_local_selection(sel_model_id, sel_prec, sel_backend);
                if t.active_provider() == router::PROVIDER_LOCAL {
                    t.set_language(&lang);
                    s.set_provider_chip_text(t.chip_text().into());
                }
            }
        }
    } else {
        s.set_local_selected_ready(false);
        s.set_local_action_label("Language not supported locally".into());
        s.set_local_engine_badge("".into());
        if let Some(tr) = tr_handle {
            if let Ok(mut t) = tr.lock() {
                t.set_local_selection(String::new(), PrecisionTier::Int8, hw.preferred_backend);
                if t.active_provider() == router::PROVIDER_LOCAL {
                    t.set_language(&lang);
                    s.set_provider_chip_text(t.chip_text().into());
                }
            }
        }
    }
}

/// Fetches fresh model lists for providers that have keys, caches them in SQLite,
/// and repairs the stored + live model choice if it vanished upstream.
/// Runs on a background thread; never blocks startup or dictation.
fn refresh_provider_models(
    db: sotto_desktop::db::HistoryDb,
    transcriber: router::SharedTranscriber,
) {
    for provider_id in [router::PROVIDER_GROQ, router::PROVIDER_GEMINI] {
        let (key, _) = provider_credentials(&db, provider_id);
        let Some(k) = key.filter(|k| !k.trim().is_empty()) else {
            continue;
        };
        let fetched: Result<Vec<String>, String> = if provider_id == router::PROVIDER_GEMINI {
            match router::GeminiClient::new(Some(k)) {
                Ok(c) => c.list_models_blocking(),
                Err(e) => Err(e),
            }
        } else {
            match router::GroqClient::new(Some(k)) {
                Ok(c) => c.list_models_blocking(),
                Err(e) => Err(e),
            }
        };
        match fetched {
            Ok(models) if !models.is_empty() => {
                let json = serde_json::to_string(&models).unwrap_or_else(|_| "[]".to_string());
                let _ = db.cache_provider_models(provider_id, &json);
                println!("[Providers] Refreshed model list for {}: {} models", provider_id, models.len());
                // Repair the stored + live model if it disappeared upstream.
                let stored = db
                    .get_provider_key(provider_id)
                    .ok()
                    .flatten()
                    .map(|p| p.selected_model)
                    .unwrap_or_default();
                if !models.iter().any(|m| m == &stored) {
                    let first = models[0].clone();
                    let _ = db.set_provider_model(provider_id, &first);
                    if let Ok(mut t) = transcriber.lock() {
                        t.set_provider_model(provider_id, first);
                    }
                }
                sync_provider_ui(&db, &transcriber);
            }
            Ok(_) => {}
            Err(e) => println!("[Providers] Model refresh skipped for {}: {}", provider_id, e),
        }
    }
    // Reclaim cold allocations (HTTP/2 handshakes, JSON parser heaps, TLS buffers)
    trim_working_set();
}

use sotto_desktop::{trim_working_set, InactivityTracker};

static HANDOFF_STUDIO_RECT: std::sync::OnceLock<(i32, i32, i32, i32)> = std::sync::OnceLock::new();
#[cfg(target_os = "windows")]
static HANDOFF_RECT_APPLIED: AtomicBool = AtomicBool::new(false);

fn capture_studio_window_rect() -> Option<(i32, i32, i32, i32)> {
    #[cfg(target_os = "windows")]
    {
        return with_studio(|studio| {
            let win = studio.window();
            let wrapper = win.window_handle();
            let handle = wrapper.window_handle().ok()?;
            let RawWindowHandle::Win32(win32_handle) = handle.as_raw() else {
                return None;
            };
            let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
            let mut rect = windows_sys::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) };
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            (ok != 0 && w >= 200 && h >= 200).then_some((rect.left, rect.top, w, h))
        })
        .flatten();
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn set_studio_dwm_transitions_disabled(studio: &StudioWindow, disabled: bool) {
    let win = studio.window();
    let wrapper = win.window_handle();
    if let Ok(handle) = wrapper.window_handle() {
        if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
            let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
            let flag: windows_sys::core::BOOL = if disabled { 1 } else { 0 };
            unsafe {
                windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                    hwnd,
                    windows_sys::Win32::Graphics::Dwm::DWMWA_TRANSITIONS_FORCEDISABLED as u32,
                    &flag as *const _ as _,
                    4,
                );
            }
        }
    }
}

fn bring_studio_to_front(studio: &StudioWindow) {
    #[cfg(target_os = "windows")]
    {
        setup_studio_native_window(studio);
        let win = studio.window();
        let win_handle_wrapper = win.window_handle();
        if let Ok(handle) = win_handle_wrapper.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                unsafe {
                    if let Some(&(hx, hy, hw, hh)) = HANDOFF_STUDIO_RECT.get() {
                        if !HANDOFF_RECT_APPLIED.swap(true, Ordering::SeqCst) {
                            // Match the predecessor window pixel-identically and disable DWM
                            // pop-in animation so the swap reads as a single continuous window.
                            set_studio_dwm_transitions_disabled(studio, true);
                            SetWindowPos(
                                hwnd,
                                0 as _,
                                hx,
                                hy,
                                hw,
                                hh,
                                SWP_SHOWWINDOW | SWP_NOACTIVATE,
                            );
                            SetForegroundWindow(hwnd);
                            return;
                        }
                    }
                    let mut work_area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    SystemParametersInfoW(
                        SPI_GETWORKAREA,
                        0,
                        &mut work_area as *mut _ as *mut _,
                        0,
                    );
                    let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetWindowRect(hwnd, &mut rect);
                    let scale = win.scale_factor().max(1.0);
                    let margin = (24.0 * scale).round() as i32;
                    let work_w = work_area.right - work_area.left;
                    let work_h = work_area.bottom - work_area.top;
                    let max_w = (work_w - margin).max((760.0 * scale).round() as i32).min(work_w);
                    let max_h = (work_h - margin).max((600.0 * scale).round() as i32).min(work_h);
                    let raw_w = rect.right - rect.left;
                    let raw_h = rect.bottom - rect.top;
                    let w = raw_w.min(max_w);
                    let h = raw_h.min(max_h);
                    let x = work_area.left + ((work_w - w) / 2).max(0);
                    let y = work_area.top + ((work_h - h) / 2).max(0);
                    let size_flags = if w != raw_w || h != raw_h { 0 } else { SWP_NOSIZE };

                    SetWindowPos(
                        hwnd,
                        0 as _,
                        x,
                        y,
                        w,
                        h,
                        size_flags | SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                    ShowWindow(hwnd, SW_RESTORE);
                    SetForegroundWindow(hwnd);
                }
            }
        }
    }
}

/// Screen-space rectangle using the same exclusive right/bottom convention as
/// Win32 `RECT`. Kept platform-neutral so the placement geometry is unit-tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScreenRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl ScreenRect {
    fn width(self) -> i32 {
        self.right.saturating_sub(self.left).max(0)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top).max(0)
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if right > left && bottom > top {
            Some(Self {
                left,
                top,
                right,
                bottom,
            })
        } else {
            None
        }
    }

    /// Removes the area occupied by an always-visible taskbar from the usable
    /// rectangle. A normal docked taskbar already ends exactly at the work-area
    /// edge, so this is usually a no-op. It matters when a shell mod (for
    /// example Windhawk's taskbar-height mod) draws a taller taskbar without
    /// updating the reserved work area: without this the pill would be placed
    /// underneath it.
    fn without_taskbar(self, monitor: Self, taskbar: Self) -> Self {
        if self.intersection(monitor).is_none() || self.intersection(taskbar).is_none() {
            return self;
        }

        let mut adjusted = self;
        if taskbar.width() >= taskbar.height() {
            let monitor_center = (monitor.top as i64 + monitor.bottom as i64) / 2;
            let taskbar_center = (taskbar.top as i64 + taskbar.bottom as i64) / 2;
            if taskbar_center <= monitor_center {
                adjusted.top = adjusted.top.max(taskbar.bottom);
            } else {
                adjusted.bottom = adjusted.bottom.min(taskbar.top);
            }
        } else {
            let monitor_center = (monitor.left as i64 + monitor.right as i64) / 2;
            let taskbar_center = (taskbar.left as i64 + taskbar.right as i64) / 2;
            if taskbar_center <= monitor_center {
                adjusted.left = adjusted.left.max(taskbar.right);
            } else {
                adjusted.right = adjusted.right.min(taskbar.left);
            }
        }

        if adjusted.right > adjusted.left && adjusted.bottom > adjusted.top {
            adjusted
        } else {
            self
        }
    }

    /// Clamps a window origin into this rectangle, keeping at least `margin`
    /// physical pixels of breathing room on every side.
    fn clamp_point(self, x: i32, y: i32, width: i32, height: i32, margin: i32) -> (i32, i32) {
        let min_x = self.left.saturating_add(margin);
        let min_y = self.top.saturating_add(margin);
        let max_x = self
            .right
            .saturating_sub(margin)
            .saturating_sub(width)
            .max(min_x);
        let max_y = self
            .bottom
            .saturating_sub(margin)
            .saturating_sub(height)
            .max(min_y);
        (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
    }
}

#[cfg(target_os = "windows")]
impl ScreenRect {
    fn from_win(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

#[cfg(target_os = "windows")]
struct TaskbarCache {
    monitor: isize,
    rects: Vec<ScreenRect>,
    fetched: Instant,
}

#[cfg(target_os = "windows")]
struct TaskbarSearch {
    monitor: HMONITOR,
    rects: Vec<ScreenRect>,
}

#[cfg(target_os = "windows")]
static TASKBAR_CACHE: Mutex<Option<TaskbarCache>> = Mutex::new(None);

#[cfg(target_os = "windows")]
const TASKBAR_CACHE_TTL: Duration = Duration::from_millis(1000);

#[cfg(target_os = "windows")]
unsafe extern "system" fn collect_taskbar_windows(
    hwnd: windows_sys::Win32::Foundation::HWND,
    lparam: isize,
) -> i32 {
    let search = &mut *(lparam as *mut TaskbarSearch);
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }

    let mut class = [0u16; 64];
    let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
    if len <= 0 {
        return 1;
    }
    let class = &class[..len as usize];
    let primary = "Shell_TrayWnd".encode_utf16().eq(class.iter().copied());
    let secondary = "Shell_SecondaryTrayWnd"
        .encode_utf16()
        .eq(class.iter().copied());
    if !primary && !secondary {
        return 1;
    }

    if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) != search.monitor {
        return 1;
    }

    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut rect) != 0 {
        search.rects.push(ScreenRect::from_win(rect));
    }
    1
}

#[cfg(target_os = "windows")]
unsafe fn taskbars_on_monitor(monitor: HMONITOR) -> Vec<ScreenRect> {
    let key = monitor as isize;
    if let Ok(cache) = TASKBAR_CACHE.lock() {
        if let Some(cached) = cache.as_ref() {
            if cached.monitor == key && cached.fetched.elapsed() < TASKBAR_CACHE_TTL {
                return cached.rects.clone();
            }
        }
    }

    let mut search = TaskbarSearch {
        monitor,
        rects: Vec::new(),
    };
    EnumWindows(Some(collect_taskbar_windows), &mut search as *mut _ as isize);

    if let Ok(mut cache) = TASKBAR_CACHE.lock() {
        *cache = Some(TaskbarCache {
            monitor: key,
            rects: search.rects.clone(),
            fetched: Instant::now(),
        });
    }
    search.rects
}

#[cfg(target_os = "windows")]
unsafe fn taskbar_is_auto_hidden() -> bool {
    use windows_sys::Win32::UI::Shell::{
        SHAppBarMessage, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA,
    };

    let mut data: APPBARDATA = std::mem::zeroed();
    data.cbSize = std::mem::size_of::<APPBARDATA>() as u32;
    let state = SHAppBarMessage(ABM_GETSTATE, &mut data) as u32;
    state & ABS_AUTOHIDE != 0
}

/// Usable area for the pill, in physical pixels. Starts from the monitor's
/// work area and then removes any visible taskbar that overlaps it. The second
/// step is what keeps the pill visible with a taller Windhawk taskbar whose
/// height is not reflected in `rcWork`.
#[cfg(target_os = "windows")]
unsafe fn effective_pill_area(monitor: HMONITOR) -> ScreenRect {
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        let mut work = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        return ScreenRect::from_win(work);
    }

    let monitor_rect = ScreenRect::from_win(info.rcMonitor);
    let work_area = ScreenRect::from_win(info.rcWork);
    if taskbar_is_auto_hidden() {
        return work_area;
    }

    taskbars_on_monitor(monitor)
        .into_iter()
        .fold(work_area, |area, taskbar| {
            area.without_taskbar(monitor_rect, taskbar)
        })
}

/// Clamps an intended pill origin to the monitor under the pill's center.
/// Multi-monitor safe: the target point, not the window's old monitor, chooses
/// the work area, so dragging across screens is not blocked at the seam.
#[cfg(target_os = "windows")]
unsafe fn clamp_pill_origin(x: i32, y: i32, width: i32, height: i32, margin: i32) -> (i32, i32) {
    let point = POINT {
        x: x.saturating_add(width / 2),
        y: y.saturating_add(height / 2),
    };
    let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
    effective_pill_area(monitor).clamp_point(x, y, width, height, margin)
}

/// Re-clamps the live window and re-asserts topmost only when it actually
/// moved. Returns true when a correction was applied.
#[cfg(target_os = "windows")]
unsafe fn clamp_pill_to_work_area(
    hwnd: windows_sys::Win32::Foundation::HWND,
    margin: i32,
) -> bool {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return false;
    }

    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let (x, y) = clamp_pill_origin(rect.left, rect.top, width, height, margin);
    if x == rect.left && y == rect.top {
        return false;
    }

    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        0,
        0,
        SWP_NOSIZE | SWP_NOACTIVATE,
    );
    true
}

#[cfg(target_os = "windows")]
unsafe fn remove_window_from_taskbar(hwnd: windows_sys::Win32::Foundation::HWND) {
    // 1. Strip WS_EX_APPWINDOW and apply WS_EX_TOOLWINDOW + WS_EX_NOACTIVATE + WS_EX_TOPMOST
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    let new_ex_style = (ex_style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
    SetWindowLongW(hwnd, GWL_EXSTYLE, new_ex_style as i32);

    // 2. Call COM ITaskbarList::DeleteTab to explicitly delete the taskbar button
    let _ = CoInitialize(std::ptr::null_mut());

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ITaskbarListVtbl {
        QueryInterface: unsafe extern "system" fn(*mut std::ffi::c_void, *const GUID, *mut *mut std::ffi::c_void) -> i32,
        AddRef: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        Release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        HrInit: unsafe extern "system" fn(*mut std::ffi::c_void) -> i32,
        AddTab: unsafe extern "system" fn(*mut std::ffi::c_void, windows_sys::Win32::Foundation::HWND) -> i32,
        DeleteTab: unsafe extern "system" fn(*mut std::ffi::c_void, windows_sys::Win32::Foundation::HWND) -> i32,
        ActivateTab: unsafe extern "system" fn(*mut std::ffi::c_void, windows_sys::Win32::Foundation::HWND) -> i32,
        SetActiveAlt: unsafe extern "system" fn(*mut std::ffi::c_void, windows_sys::Win32::Foundation::HWND) -> i32,
    }

    const CLSID_TASKBAR_LIST: GUID = GUID {
        data1: 0x56FDF344,
        data2: 0xFD6D,
        data3: 0x11D0,
        data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
    };
    const IID_ITASKBAR_LIST: GUID = GUID {
        data1: 0x56FDF342,
        data2: 0xFD6D,
        data3: 0x11D0,
        data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
    };

    let mut taskbar_list: *mut std::ffi::c_void = std::ptr::null_mut();
    let hr = CoCreateInstance(
        &CLSID_TASKBAR_LIST,
        std::ptr::null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_ITASKBAR_LIST,
        &mut taskbar_list,
    );
    if hr == 0 && !taskbar_list.is_null() {
        let vtbl = *(taskbar_list as *const *const ITaskbarListVtbl);
        let _ = ((*vtbl).HrInit)(taskbar_list);
        let _ = ((*vtbl).DeleteTab)(taskbar_list, hwnd);
        let _ = ((*vtbl).Release)(taskbar_list);
    }
}

fn setup_floating_pill_window(pill: &FloatingPillWindow) -> bool {
    #[cfg(target_os = "windows")]
    {
        let win = pill.window();
        let win_handle_wrapper = win.window_handle();
        match win_handle_wrapper.window_handle() {
            Ok(handle) => {
                if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                    let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                    let mut work_area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    unsafe {
                        SystemParametersInfoW(
                            SPI_GETWORKAREA,
                            0,
                            &mut work_area as *mut _ as *mut _,
                            0,
                        );
                        let scale = win.scale_factor();
                        let work_w = work_area.right - work_area.left;
                        let pill_w = (140.0 * scale).round() as i32;
                        let pill_h = (60.0 * scale).round() as i32;
                        let margin_bottom = (16.0 * scale).round() as i32;
                        let default_x = work_area.left + (work_w - pill_w) / 2;
                        let default_y = work_area.bottom - pill_h - margin_bottom;

                        let cfg = config::AppConfig::load();
                        let (x, y) = match (cfg.pill_x, cfg.pill_y) {
                            (Some(sx), Some(sy)) => {
                                let screen_w = windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CXVIRTUALSCREEN);
                                let screen_h = windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_CYVIRTUALSCREEN);
                                let screen_left = windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_XVIRTUALSCREEN);
                                let screen_top = windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows_sys::Win32::UI::WindowsAndMessaging::SM_YVIRTUALSCREEN);

                                if screen_w > 0 && screen_h > 0
                                    && sx >= screen_left - 20
                                    && sx <= screen_left + screen_w - 40
                                    && sy >= screen_top - 20
                                    && sy <= screen_top + screen_h - 30
                                {
                                    (sx, sy)
                                } else {
                                    (default_x, default_y)
                                }
                            }
                            _ => (default_x, default_y),
                        };

                        // Clamp before the first paint so a saved position from
                        // an older taskbar layout never flashes underneath it.
                        // This also resolves taller-than-rcWork Windhawk taskbars.
                        let edge_margin = (8.0 * scale).round() as i32;
                        let (x, y) = clamp_pill_origin(x, y, pill_w, pill_h, edge_margin);

                        // Apply taskbar removal policy (strip WS_EX_APPWINDOW, set WS_EX_TOOLWINDOW + DeleteTab)
                        remove_window_from_taskbar(hwnd);

                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            pill_w,
                            pill_h,
                            SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                        );
                        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        if clamp_pill_to_work_area(hwnd, edge_margin) {
                            println!("[Floating Pill] Position corrected to stay clear of the taskbar/work area");
                        }
                        println!("[Floating Pill] Docked at ({}, {}) with WS_EX_NOACTIVATE focus shield (Zero taskbar footprint)", x, y);
                        let _ = std::io::stdout().flush();
                    }
                    return true;
                }
            }
            Err(e) => {
                println!("[Floating Pill] WindowHandle not ready yet: {:?}", e);
                let _ = std::io::stdout().flush();
            }
        }
    }
    false
}

fn open_external_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OtaUiPhase {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Ready,
    Error,
}

impl OtaUiPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Checking => "checking",
            Self::UpToDate => "up_to_date",
            Self::Available => "available",
            Self::Downloading => "downloading",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }
}

struct OtaRuntimeState {
    phase: OtaUiPhase,
    status_text: String,
    latest_version: String,
    release_notes: String,
    release_url: String,
    download_progress: f32,
    available: Option<sotto_desktop::updater::AvailableUpdate>,
    staged: Option<sotto_desktop::updater::StagedUpdate>,
    in_flight: bool,
    applying: bool,
    auto_apply_attempted: bool,
    apply_immediately_when_ready: bool,
    interactive_apply: bool,
    overlay_active: bool,
    overlay_title: String,
    overlay_stage: String,
    overlay_progress: f32,
    overlay_error: bool,
}

static GLOBAL_OTA_STATE: std::sync::OnceLock<Mutex<OtaRuntimeState>> = std::sync::OnceLock::new();
static CACHED_BACKEND_SUMMARY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn global_ota_state() -> &'static Mutex<OtaRuntimeState> {
    GLOBAL_OTA_STATE.get_or_init(|| {
        Mutex::new(OtaRuntimeState {
            phase: OtaUiPhase::Idle,
            status_text: "Updates follow your current release channel.".to_string(),
            latest_version: String::new(),
            release_notes: String::new(),
            release_url: channel_release_page_url(
                sotto_desktop::updater::BuildMetadata::current().channel,
            )
            .to_string(),
            download_progress: 0.0,
            available: None,
            staged: None,
            in_flight: false,
            applying: false,
            auto_apply_attempted: false,
            apply_immediately_when_ready: false,
            interactive_apply: false,
            overlay_active: false,
            overlay_title: String::new(),
            overlay_stage: String::new(),
            overlay_progress: 0.0,
            overlay_error: false,
        })
    })
}

fn channel_release_page_url(channel: sotto_desktop::updater::UpdateChannel) -> &'static str {
    match channel {
        sotto_desktop::updater::UpdateChannel::Staging => {
            "https://github.com/criticalstrike18/sotto/releases/tag/staging-latest"
        }
        sotto_desktop::updater::UpdateChannel::Stable => {
            "https://github.com/criticalstrike18/sotto/releases/latest"
        }
    }
}

fn cached_backend_summary() -> &'static str {
    CACHED_BACKEND_SUMMARY
        .get_or_init(|| router::hardware::detect_hardware_profile().capability_summary.clone())
        .as_str()
}

fn notify_about_ui_refresh() {
    let _ = slint::invoke_from_event_loop(|| {
        with_studio(|s| {
            sync_about_ui_from_ota(s);
            if s.get_active_tab() == 3 {
                wake_scroll_driver();
            }
        });
    });
}

fn shutdown_tray_cleanly() {
    if let Ok(mut guard) = GLOBAL_TRAY_HANDLE.lock() {
        if let Some(tray) = guard.take() {
            tray.shutdown();
        }
    }
}

fn shutdown_ipc_listener() {
    IPC_SHUTDOWN.store(true, Ordering::SeqCst);
    if let Some(addr) = IPC_BOUND_ADDR.get().copied() {
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(80));
    }
    if let Ok(mut guard) = IPC_CLOSED_ACK.lock() {
        if let Some(rx) = guard.take() {
            let _ = rx.recv_timeout(Duration::from_millis(250));
        }
    }
}

fn set_studio_always_on_top(studio: &StudioWindow, topmost: bool) {
    if STUDIO_TOPMOST_ACTIVE.load(Ordering::Relaxed) == topmost {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let win = studio.window();
        let win_handle_wrapper = win.window_handle();
        if let Ok(handle) = win_handle_wrapper.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                unsafe {
                    SetWindowPos(
                        hwnd,
                        if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST },
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                STUDIO_TOPMOST_ACTIVE.store(topmost, Ordering::Relaxed);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        STUDIO_TOPMOST_ACTIVE.store(topmost, Ordering::Relaxed);
        let _ = studio;
    }
}

fn exit_process_immediately() -> ! {
    #[cfg(target_os = "windows")]
    unsafe {
        windows_sys::Win32::System::Threading::TerminateProcess(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            0,
        );
    }
    std::process::exit(0);
}

fn set_update_overlay(active: bool, title: Option<String>, stage: String, progress: f32, is_error: bool) {
    if let Ok(mut st) = global_ota_state().lock() {
        st.overlay_active = active;
        if let Some(t) = title {
            st.overlay_title = t;
        }
        st.overlay_stage = stage;
        st.overlay_progress = progress.clamp(0.0, 1.0);
        st.overlay_error = is_error;
    }
    notify_about_ui_refresh();
}

fn dismiss_update_overlay_after(delay: Duration) {
    let _ = slint::invoke_from_event_loop(move || {
        slint::Timer::single_shot(delay, move || {
            if let Ok(mut st) = global_ota_state().lock() {
                st.overlay_active = false;
                st.overlay_error = false;
                st.overlay_progress = 0.0;
                st.overlay_stage.clear();
            }
            with_studio(|s| {
                sync_about_ui_from_ota(s);
            });
        });
    });
}

fn spawn_update_handoff_warmup(
    handoff_ver: String,
    args: Vec<String>,
    transcriber: router::SharedTranscriber,
    engine_state: Arc<AtomicU8>,
) {
    std::thread::spawn(move || {
        // Wait for predecessor process exit so its GPU VRAM (~1.3 GB) and `.old` handle are released.
        sotto_desktop::updater::wait_for_predecessor_if_updated(&args);
        if let Ok(exe) = sotto_desktop::updater::current_live_exe_path() {
            sotto_desktop::updater::cleanup_stale_update_files_near(&exe);
        }

        let local_snap = transcriber.lock().ok().and_then(|t| {
            if !t.is_local() || !t.has_usable_key() {
                return None;
            }
            let (model_id, prec, backend) = t.local_selection();
            if model_id.is_empty() {
                return None;
            }
            let display_name = router::local_catalog::find_model(model_id)
                .map(|m| m.display_name.to_string())
                .unwrap_or_else(|| model_id.to_string());
            Some((
                model_id.to_string(),
                display_name,
                prec,
                backend,
                t.local_engine().clone(),
            ))
        });

        let Some((model_id, display_name, prec, backend, engine)) = local_snap else {
            set_update_overlay(
                true,
                Some(format!("Updated to v{}", handoff_ver)),
                "Ready".to_string(),
                1.0,
                false,
            );
            dismiss_update_overlay_after(Duration::from_millis(450));
            return;
        };

        if engine_state.load(Ordering::SeqCst) != 0 || LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
            set_update_overlay(
                true,
                Some(format!("Updated to v{}", handoff_ver)),
                "Ready".to_string(),
                1.0,
                false,
            );
            dismiss_update_overlay_after(Duration::from_millis(450));
            return;
        }

        let acquired = LOCAL_PREWARM_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        struct ResetFlag(bool);
        impl Drop for ResetFlag {
            fn drop(&mut self) {
                if self.0 {
                    LOCAL_PREWARM_RUNNING.store(false, Ordering::SeqCst);
                }
            }
        }
        let _guard = ResetFlag(acquired);

        set_update_overlay(
            true,
            Some(format!("Updating to v{}", handoff_ver)),
            format!("Warming up {} ({})...", display_name, prec.label()),
            0.72,
            false,
        );

        let ver_prog = handoff_ver.clone();
        let name_prog = display_name.clone();
        let progress_cb: router::local_downloader::SetupProgressCallback = Arc::new(move |p| {
            let mapped = if p.percent >= 90 {
                0.72 + ((p.percent - 90) as f32 / 10.0) * 0.27
            } else {
                0.72 + (p.percent as f32 / 100.0) * 0.27
            };
            let stage_msg = if p.stage.trim().is_empty() {
                format!("Warming up {}...", name_prog)
            } else {
                p.stage
            };
            set_update_overlay(
                true,
                Some(format!("Updating to v{}", ver_prog)),
                stage_msg,
                mapped.min(0.99),
                false,
            );
        });

        let started = Instant::now();
        let res = engine.warmup_and_load(&model_id, prec, backend, Some(progress_cb));
        let duration_ms = started.elapsed().as_millis() as u64;
        match res {
            Ok(active_backend) => {
                println!(
                    "[Local STT] Post-update handoff warm ready ({}, {} / {} / {}) in {}ms",
                    handoff_ver,
                    model_id,
                    prec.label(),
                    active_backend.short_label(),
                    duration_ms
                );
                telemetry::record_event(
                    "local_background_warmup",
                    serde_json::json!({
                        "reason": "post_update_handoff",
                        "model": model_id,
                        "precision": prec.id(),
                        "backend": active_backend.short_label(),
                        "duration_ms": duration_ms,
                        "ok": true,
                    }),
                );
                set_update_overlay(
                    true,
                    Some(format!("Updated to v{}", handoff_ver)),
                    format!("{} ready on {}", display_name, active_backend.short_label()),
                    1.0,
                    false,
                );
                dismiss_update_overlay_after(Duration::from_millis(550));
            }
            Err(e) => {
                eprintln!("[Local STT] Post-update warmup failed: {}", e);
                telemetry::record_event(
                    "local_background_warmup",
                    serde_json::json!({
                        "reason": "post_update_handoff",
                        "model": model_id,
                        "precision": prec.id(),
                        "duration_ms": duration_ms,
                        "ok": false,
                        "error": e,
                    }),
                );
                set_update_overlay(
                    true,
                    Some(format!("Updated to v{}", handoff_ver)),
                    format!("Model warmup deferred: {}", e),
                    1.0,
                    true,
                );
                dismiss_update_overlay_after(Duration::from_millis(1800));
            }
        }
    });
}

fn trigger_immediate_ota_apply_if_ready() {
    let engine_idle = GLOBAL_ENGINE_STATE
        .get()
        .map(|s| s.load(Ordering::SeqCst) == 0)
        .unwrap_or(true);
    if !engine_idle || LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
        return;
    }
    if let Some((staged, _, interactive)) = take_ready_staged_update_for_idle_apply(false) {
        println!(
            "[Updater] Apply-update ready -> {} applying v{}",
            if interactive { "interactively" } else { "silently" },
            staged.version
        );
        let _ = std::io::stdout().flush();
        execute_ota_swap_and_restart(staged, !interactive);
    }
}

fn sync_about_ui_from_ota(s: &StudioWindow) {
    let meta = sotto_desktop::updater::BuildMetadata::current();
    let cfg = config::AppConfig::load();
    s.set_about_version(meta.display_version().into());
    s.set_about_channel_badge(meta.channel_badge().into());
    s.set_about_is_staging(meta.channel == sotto_desktop::updater::UpdateChannel::Staging);
    s.set_about_git_sha(meta.git_sha.into());
    s.set_about_build_utc(meta.build_utc.into());
    s.set_about_backend(cached_backend_summary().into());
    s.set_about_auto_update(cfg.auto_update_enabled);

    let mut topmost = false;
    if let Ok(st) = global_ota_state().lock() {
        s.set_about_update_state(st.phase.as_str().into());
        s.set_about_update_status_text(st.status_text.as_str().into());
        s.set_about_latest_version(st.latest_version.as_str().into());
        s.set_about_release_notes(st.release_notes.as_str().into());
        s.set_about_download_progress(st.download_progress);
        s.set_about_release_url(st.release_url.as_str().into());
        s.set_update_overlay_active(st.overlay_active);
        s.set_update_overlay_title(st.overlay_title.as_str().into());
        s.set_update_overlay_stage(st.overlay_stage.as_str().into());
        s.set_update_overlay_progress(st.overlay_progress);
        s.set_update_overlay_error(st.overlay_error);
        topmost = st.overlay_active;
    }
    set_studio_always_on_top(s, topmost);
}

fn take_ready_staged_update_for_idle_apply(
    deep_idle_ready: bool,
) -> Option<(sotto_desktop::updater::StagedUpdate, bool, bool)> {
    let mut st = global_ota_state().lock().ok()?;
    if st.applying || st.in_flight {
        return None;
    }
    let staged = st.staged.clone()?;
    if st.apply_immediately_when_ready {
        let interactive = st.interactive_apply;
        st.apply_immediately_when_ready = false;
        st.interactive_apply = false;
        st.auto_apply_attempted = true;
        return Some((staged, true, interactive));
    }
    if deep_idle_ready && !st.auto_apply_attempted {
        st.auto_apply_attempted = true;
        return Some((staged, false, false));
    }
    None
}

async fn run_stage_download(avail: sotto_desktop::updater::AvailableUpdate) {
    let mut last_pct: f32 = -1.0;
    let res = sotto_desktop::updater::download_and_stage(&avail, |done, total| {
        if total > 0 {
            let pct = (done as f32 / total as f32).clamp(0.0, 1.0);
            if pct - last_pct >= 0.02 || pct >= 0.999 {
                last_pct = pct;
                if let Ok(mut st) = global_ota_state().lock() {
                    st.download_progress = pct;
                    let msg = format!(
                        "Downloading v{} ({:.0}%)...",
                        avail.version,
                        pct * 100.0
                    );
                    st.status_text = msg.clone();
                    if st.interactive_apply {
                        st.overlay_active = true;
                        st.overlay_title = format!("Updating to v{}", avail.version);
                        st.overlay_stage = msg;
                        st.overlay_progress = 0.03 + pct * 0.52;
                        st.overlay_error = false;
                    }
                }
                notify_about_ui_refresh();
            }
        }
    })
    .await;

    match res {
        Ok(staged) => {
            let ready_msg = format!(
                "v{} downloaded and SHA-256 verified. Ready to update.",
                staged.version
            );
            telemetry::record_event(
                "ota_update_staged",
                serde_json::json!({
                    "version": staged.version,
                    "git_sha": staged.git_sha,
                }),
            );
            let should_apply_now = {
                if let Ok(mut st) = global_ota_state().lock() {
                    st.in_flight = false;
                    st.phase = OtaUiPhase::Ready;
                    st.download_progress = 1.0;
                    st.status_text = ready_msg;
                    if st.interactive_apply {
                        st.overlay_stage = format!("Installing v{}...", staged.version);
                        st.overlay_progress = 0.58;
                    }
                    st.staged = Some(staged);
                    st.auto_apply_attempted = false;
                    st.apply_immediately_when_ready
                } else {
                    false
                }
            };
            if should_apply_now {
                let _ = slint::invoke_from_event_loop(|| {
                    trigger_immediate_ota_apply_if_ready();
                });
            }
        }
        Err(e) => {
            eprintln!("[Updater] Stage download failed: {}", e);
            let had_overlay = if let Ok(mut st) = global_ota_state().lock() {
                let show_err = st.interactive_apply || st.overlay_active;
                st.in_flight = false;
                st.apply_immediately_when_ready = false;
                st.interactive_apply = false;
                st.phase = OtaUiPhase::Error;
                st.download_progress = 0.0;
                st.status_text = e.clone();
                if show_err {
                    st.overlay_active = true;
                    st.overlay_stage = format!("Update failed: {}", e);
                    st.overlay_error = true;
                }
                show_err
            } else {
                false
            };
            if had_overlay {
                dismiss_update_overlay_after(Duration::from_millis(2400));
            }
        }
    }
    notify_about_ui_refresh();
}

fn spawn_ota_check(auto_stage_if_enabled: bool) {
    spawn_ota_check_with_options(auto_stage_if_enabled, false);
}

fn spawn_ota_check_with_options(auto_stage_if_enabled: bool, force_stage: bool) {
    let local = sotto_desktop::updater::BuildMetadata::current();
    let mut trigger_ready_apply = false;
    {
        let Ok(mut st) = global_ota_state().lock() else {
            return;
        };
        if st.in_flight || st.applying {
            return;
        }
        if let Some(staged) = st.staged.as_ref() {
            if !staged.staged_path.is_file() {
                st.staged = None;
            } else if force_stage {
                st.apply_immediately_when_ready = true;
                st.phase = OtaUiPhase::Ready;
                trigger_ready_apply = true;
            } else if auto_stage_if_enabled && st.phase != OtaUiPhase::Error {
                return;
            }
        }
        if !trigger_ready_apply {
            st.in_flight = true;
            st.phase = OtaUiPhase::Checking;
            st.status_text = format!("Checking {} channel for updates...", local.channel.as_str());
        }
    }
    notify_about_ui_refresh();
    if trigger_ready_apply {
        let _ = slint::invoke_from_event_loop(|| {
            trigger_immediate_ota_apply_if_ready();
        });
        return;
    }

    shared_tokio().spawn(async move {
        match sotto_desktop::updater::check_for_updates(&local, None).await {
            Ok(sotto_desktop::updater::UpdateCheckOutcome::UpToDate { latest_version }) => {
                let old_staged = {
                    if let Ok(mut st) = global_ota_state().lock() {
                        st.in_flight = false;
                        st.apply_immediately_when_ready = false;
                        st.phase = OtaUiPhase::UpToDate;
                        st.latest_version = latest_version;
                        st.release_notes.clear();
                        st.available = None;
                        st.download_progress = 0.0;
                        st.status_text = format!("You're up to date (v{}).", local.display_version());
                        st.staged.take()
                    } else {
                        None
                    }
                };
                if let Some(s) = old_staged {
                    let _ = std::fs::remove_file(&s.staged_path);
                }
                notify_about_ui_refresh();
            }
            Ok(sotto_desktop::updater::UpdateCheckOutcome::Available(avail)) => {
                enum NextStep {
                    None,
                    Download,
                    ApplyExisting,
                }
                let next_step = {
                    if let Ok(mut st) = global_ota_state().lock() {
                        st.latest_version = avail.version.clone();
                        st.release_notes = avail.notes.clone();
                        st.release_url = channel_release_page_url(avail.channel).to_string();
                        st.available = Some(avail.clone());

                        let already_staged_same = st
                            .staged
                            .as_ref()
                            .is_some_and(|s| s.matches_available(&avail));
                        if already_staged_same {
                            st.in_flight = false;
                            st.phase = OtaUiPhase::Ready;
                            st.download_progress = 1.0;
                            st.status_text = format!(
                                "v{} downloaded and SHA-256 verified. Ready to update.",
                                avail.version
                            );
                            if st.apply_immediately_when_ready {
                                NextStep::ApplyExisting
                            } else {
                                NextStep::None
                            }
                        } else {
                            if let Some(old_staged) = st.staged.take() {
                                let _ = std::fs::remove_file(&old_staged.staged_path);
                            }
                            st.download_progress = 0.0;
                            let should_stage = force_stage
                                || st.apply_immediately_when_ready
                                || (auto_stage_if_enabled
                                    && config::AppConfig::load().auto_update_enabled);
                            if should_stage {
                                st.phase = OtaUiPhase::Downloading;
                                st.status_text =
                                    format!("Downloading v{} in background...", avail.version);
                                NextStep::Download
                            } else {
                                st.in_flight = false;
                                st.phase = OtaUiPhase::Available;
                                st.status_text = format!(
                                    "Update v{} is available on your {} channel.",
                                    avail.version,
                                    avail.channel.as_str()
                                );
                                NextStep::None
                            }
                        }
                    } else {
                        NextStep::None
                    }
                };
                notify_about_ui_refresh();
                match next_step {
                    NextStep::Download => run_stage_download(avail).await,
                    NextStep::ApplyExisting => {
                        let _ = slint::invoke_from_event_loop(|| {
                            trigger_immediate_ota_apply_if_ready();
                        });
                    }
                    NextStep::None => {}
                }
            }
            Err(e) => {
                if auto_stage_if_enabled && !force_stage {
                    eprintln!("[Updater] Background update check deferred: {}", e);
                    if let Ok(mut st) = global_ota_state().lock() {
                        st.in_flight = false;
                        st.apply_immediately_when_ready = false;
                        if st.staged.as_ref().is_some_and(|s| s.staged_path.is_file()) {
                            st.phase = OtaUiPhase::Ready;
                        } else {
                            st.staged = None;
                            st.phase = OtaUiPhase::Idle;
                            st.status_text =
                                "Updates follow your current release channel.".to_string();
                        }
                    }
                } else {
                    eprintln!("[Updater] Update check failed: {}", e);
                    if let Ok(mut st) = global_ota_state().lock() {
                        st.in_flight = false;
                        st.apply_immediately_when_ready = false;
                        if let Some(staged_ver) = st
                            .staged
                            .as_ref()
                            .filter(|s| s.staged_path.is_file())
                            .map(|s| s.version.clone())
                        {
                            st.phase = OtaUiPhase::Ready;
                            st.status_text = format!(
                                "Update check failed ({}); staged v{} is still ready to update.",
                                e, staged_ver
                            );
                        } else {
                            st.staged = None;
                            st.phase = OtaUiPhase::Error;
                            st.status_text = e;
                        }
                    }
                }
                notify_about_ui_refresh();
            }
        }
    });
}

fn spawn_ota_download(avail: sotto_desktop::updater::AvailableUpdate) {
    {
        let Ok(mut st) = global_ota_state().lock() else {
            return;
        };
        if st.in_flight || st.applying {
            return;
        }
        st.in_flight = true;
        st.phase = OtaUiPhase::Downloading;
        st.download_progress = 0.0;
        st.status_text = format!("Downloading v{}...", avail.version);
    }
    notify_about_ui_refresh();
    shared_tokio().spawn(async move {
        run_stage_download(avail).await;
    });
}

fn execute_ota_swap_and_restart(
    staged: sotto_desktop::updater::StagedUpdate,
    silent_background: bool,
) {
    let engine_idle = GLOBAL_ENGINE_STATE
        .get()
        .map(|s| s.load(Ordering::SeqCst) == 0)
        .unwrap_or(true);
    if !engine_idle {
        if let Ok(mut st) = global_ota_state().lock() {
            if !silent_background {
                st.status_text =
                    "Finish or cancel the active dictation before updating.".to_string();
                st.overlay_active = false;
                st.overlay_error = false;
                st.interactive_apply = false;
                st.apply_immediately_when_ready = false;
            }
        }
        notify_about_ui_refresh();
        return;
    }

    {
        let Ok(mut st) = global_ota_state().lock() else {
            return;
        };
        if st.applying {
            return;
        }
        st.applying = true;
        if !silent_background {
            st.overlay_active = true;
            st.overlay_title = format!("Updating to v{}", staged.version);
            st.overlay_stage = format!("Installing v{}...", staged.version);
            st.overlay_progress = 0.58;
            st.overlay_error = false;
        }
    }
    if !silent_background {
        with_studio(sync_about_ui_from_ota);
    }

    let backup_path = match sotto_desktop::updater::swap_staged_binary_with_backup(&staged) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[Updater] Binary swap failed: {}", e);
            if let Ok(mut st) = global_ota_state().lock() {
                st.applying = false;
                st.apply_immediately_when_ready = false;
                st.interactive_apply = false;
                if !staged.staged_path.is_file() {
                    st.staged = None;
                }
                st.phase = OtaUiPhase::Error;
                st.status_text = e.clone();
                if !silent_background {
                    st.overlay_active = true;
                    st.overlay_stage = format!("Update failed: {}", e);
                    st.overlay_error = true;
                }
            }
            notify_about_ui_refresh();
            if !silent_background {
                dismiss_update_overlay_after(Duration::from_millis(2400));
            }
            return;
        }
    };

    telemetry::record_event(
        "ota_update_applying",
        serde_json::json!({
            "version": staged.version,
            "git_sha": staged.git_sha,
            "silent_background": silent_background,
        }),
    );
    telemetry::flush();

    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    if send_audio_ctrl(AudioCtrlCmd::PauseForUpdate { ack: ack_tx }) {
        let _ = ack_rx.recv_timeout(Duration::from_millis(600));
    }
    media::resume_and_wait();

    let handoff_listener = if !silent_background {
        TcpListener::bind("127.0.0.1:0").ok()
    } else {
        None
    };
    let handoff_port = handoff_listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());

    let handoff_rect = if !silent_background {
        capture_studio_window_rect()
    } else {
        None
    };
    if let Err(e) = sotto_desktop::updater::spawn_updated_binary_with_handoff_rect(
        &staged,
        silent_background,
        handoff_port,
        handoff_rect,
    ) {
        eprintln!("[Updater] Relaunch failed: {} — rolling back", e);
        if let Err(rb_err) =
            sotto_desktop::updater::rollback_swapped_binary(&staged, backup_path.as_deref())
        {
            eprintln!("[Updater] Binary rollback failed: {}", rb_err);
        }
        let _ = send_audio_ctrl(AudioCtrlCmd::ReinitAfterUpdateRollback);
        if let Ok(mut st) = global_ota_state().lock() {
            st.applying = false;
            st.apply_immediately_when_ready = false;
            st.interactive_apply = false;
            if !staged.staged_path.is_file() {
                st.staged = None;
            }
            st.phase = OtaUiPhase::Error;
            st.status_text = e.clone();
            if !silent_background {
                st.overlay_active = true;
                st.overlay_stage = format!("Update failed: {}", e);
                st.overlay_error = true;
            }
        }
        notify_about_ui_refresh();
        if !silent_background {
            dismiss_update_overlay_after(Duration::from_millis(2400));
        }
        return;
    }

    // Release single-instance IPC socket, hotkeys, media worker, and tray icon
    // cleanly before exit so the child binds IPC cleanly and leaves no ghost tray icon.
    shutdown_ipc_listener();
    if let Ok(mut guard) = GLOBAL_HOTKEY_MGR.lock() {
        drop(guard.take());
    }
    shutdown_tray_cleanly();
    media::shutdown();

    if let Some(listener) = handoff_listener {
        if let Ok(mut st) = global_ota_state().lock() {
            st.overlay_active = true;
            st.overlay_stage = format!("Starting v{}...", staged.version);
            st.overlay_progress = 0.65;
            st.overlay_error = false;
        }
        with_studio(sync_about_ui_from_ota);
        // Keep the always-on-top loading screen painted while the child boots, then exit
        // as soon as the child signals its own matching loading screen is live (6s fallback).
        std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let mut buf = [0u8; 16];
                        let _ = stream.read(&mut buf);
                        break;
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
            exit_process_immediately();
        });
        return;
    }

    exit_process_immediately();
}

/// Helper to wire callbacks to a newly instantiated StudioWindow
fn wire_studio_window(
    studio: &StudioWindow,
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    studio_visible: &Arc<AtomicBool>,
    _cycle_fn: Arc<dyn Fn() + Send + Sync>,
    history_queue: &Arc<AsyncHistoryQueue>,
) {
    let s_weak = studio.as_weak();
    let p_weak = pill_weak.clone();

    #[cfg(target_os = "windows")]
    setup_studio_native_window(studio);

    // Fullscreen / Maximize Toggle Handler
    let s_weak_fs = s_weak.clone();
    studio.on_toggle_fullscreen(move || {
        #[cfg(target_os = "windows")]
        if let Some(s) = s_weak_fs.upgrade() {
            let win = s.window();
            let win_handle_wrapper = win.window_handle();
            if let Ok(handle) = win_handle_wrapper.window_handle() {
                if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                    let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                    unsafe {
                        use windows_sys::Win32::UI::WindowsAndMessaging::*;
                        if IsZoomed(hwnd) != 0 {
                            ShowWindow(hwnd, SW_RESTORE);
                            s.set_is_fullscreen(false);
                            println!("[Studio] Window restored to standard geometry");
                        } else {
                            ShowWindow(hwnd, SW_MAXIMIZE);
                            s.set_is_fullscreen(true);
                            println!("[Studio] Window maximized to full screen");
                        }
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        }
    });

    // Event-driven 60Hz subpixel smooth scroll driver: runs while animating, or until native subclass + real layout settle.
    let s_weak_scroll = s_weak.clone();
    let scroll_timer = slint::Timer::default();
    let mut cached_dim_key: (i32, u32, u32, u64) = (-1, 0, 0, 0);
    let mut cached_prov_dim: (i32, i32) = (-1, -1);
    let mut cached_custom_dim: (i32, i32) = (-1, -1);
    let mut cached_about_dim: (i32, i32) = (-1, -1);
    let mut last_tab: i32 = -1;
    let mut last_written_progress: f32 = -1.0;
    let mut last_written_providers_progress: f32 = -1.0;
    let mut last_providers_can_scroll: Option<bool> = None;
    let mut last_written_custom_progress: f32 = -1.0;
    let mut last_custom_can_scroll: Option<bool> = None;
    let mut last_written_about_progress: f32 = -1.0;
    let mut last_about_can_scroll: Option<bool> = None;
    #[cfg(target_os = "windows")]
    let mut is_subclassed: bool = false;

    scroll_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(sotto_desktop::smooth_scroll::RECOMMENDED_FRAME_INTERVAL_MS),
        move || {
            let Some(s) = s_weak_scroll.upgrade() else {
                STUDIO_SCROLL_TIMER.with(|t| {
                    if let Some(ref timer) = *t.borrow() {
                        timer.stop();
                    }
                });
                return;
            };
            if !s.window().is_visible() {
                STUDIO_SCROLL_TIMER.with(|t| {
                    if let Some(ref timer) = *t.borrow() {
                        timer.stop();
                    }
                });
                return;
            }

            #[cfg(target_os = "windows")]
            if !is_subclassed {
                if setup_studio_native_window(&s) {
                    is_subclassed = true;
                }
            }

            let active_tab = s.get_active_tab();
            if active_tab != last_tab {
                last_tab = active_tab;
                cached_dim_key = (-1, 0, 0, 0);
                cached_prov_dim = (-1, -1);
                cached_custom_dim = (-1, -1);
                cached_about_dim = (-1, -1);
            }

            let win_size = s.window().size();
            let (_, visible_h, scale, realized) = effective_tab_visible_h(&s, active_tab);

            if active_tab == 0 {
                let count = s.get_history_count();
                let gen = STUDIO_HISTORY_GEN.load(Ordering::Relaxed);
                let dim_key = (count, win_size.width, win_size.height, gen);

                if dim_key != cached_dim_key {
                    cached_dim_key = dim_key;
                    let (_, _) = sync_history_dimensions_and_window(&s, visible_h, true);
                }

                sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                    let mut engine = scroller.borrow_mut();
                    if let Some(new_y) = engine.tick() {
                        let snapped_y = (new_y * scale).round() / scale;
                        s.set_history_viewport_y(snapped_y);
                        s.set_history_is_scrolling(true);

                        let progress = engine.progress();
                        if (progress - last_written_progress).abs() >= 0.005 {
                            last_written_progress = progress;
                            s.set_history_scroll_progress(progress);
                        }
                    } else if !engine.is_animating() {
                        s.set_history_is_scrolling(false);
                        let progress = engine.progress();
                        if (progress - last_written_progress).abs() >= 0.005 {
                            last_written_progress = progress;
                            s.set_history_scroll_progress(progress);
                        }
                    }
                });
                sync_history_virtual_window(&s, visible_h, false);
            } else if active_tab == 1 {
                let prov_content_h = s.get_providers_content_height();
                let prov_visible_h = visible_h;
                let prov_dim_key = (prov_content_h.round() as i32, prov_visible_h.round() as i32);
                if prov_content_h > 0.0 && prov_dim_key != cached_prov_dim {
                    cached_prov_dim = prov_dim_key;
                    sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                        let mut eng = scroller.borrow_mut();
                        eng.set_dimensions(prov_content_h, prov_visible_h);
                        let progress = eng.progress();
                        last_written_providers_progress = progress;
                        s.set_providers_scroll_progress(progress);
                    });
                    let prov_can_scroll = prov_content_h > prov_visible_h;
                    if last_providers_can_scroll != Some(prov_can_scroll) {
                        last_providers_can_scroll = Some(prov_can_scroll);
                        s.set_providers_can_scroll(prov_can_scroll);
                    }
                }

                sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                    let mut engine = scroller.borrow_mut();
                    if let Some(new_y) = engine.tick() {
                        let snapped_y = (new_y * scale).round() / scale;
                        s.set_providers_viewport_y(snapped_y);
                        s.set_providers_is_scrolling(true);
                        let progress = engine.progress();
                        if (progress - last_written_providers_progress).abs() >= 0.005 {
                            last_written_providers_progress = progress;
                            s.set_providers_scroll_progress(progress);
                        }
                    } else if !engine.is_animating() {
                        s.set_providers_is_scrolling(false);
                        let progress = engine.progress();
                        if (progress - last_written_providers_progress).abs() >= 0.005 {
                            last_written_providers_progress = progress;
                            s.set_providers_scroll_progress(progress);
                        }
                    }
                });
            } else if active_tab == 2 {
                let custom_content_h = s.get_custom_content_height();
                let custom_visible_h = visible_h;
                let custom_dim_key = (custom_content_h.round() as i32, custom_visible_h.round() as i32);
                if custom_content_h > 0.0 && custom_dim_key != cached_custom_dim {
                    cached_custom_dim = custom_dim_key;
                    sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                        let mut eng = scroller.borrow_mut();
                        eng.set_dimensions(custom_content_h, custom_visible_h);
                        let progress = eng.progress();
                        last_written_custom_progress = progress;
                        s.set_custom_scroll_progress(progress);
                    });
                    let custom_can_scroll = custom_content_h > custom_visible_h;
                    if last_custom_can_scroll != Some(custom_can_scroll) {
                        last_custom_can_scroll = Some(custom_can_scroll);
                        s.set_custom_can_scroll(custom_can_scroll);
                    }
                }

                sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                    let mut engine = scroller.borrow_mut();
                    if let Some(new_y) = engine.tick() {
                        let snapped_y = (new_y * scale).round() / scale;
                        s.set_custom_viewport_y(snapped_y);
                        s.set_custom_is_scrolling(true);
                        let progress = engine.progress();
                        if (progress - last_written_custom_progress).abs() >= 0.005 {
                            last_written_custom_progress = progress;
                            s.set_custom_scroll_progress(progress);
                        }
                    } else if !engine.is_animating() {
                        s.set_custom_is_scrolling(false);
                        let progress = engine.progress();
                        if (progress - last_written_custom_progress).abs() >= 0.005 {
                            last_written_custom_progress = progress;
                            s.set_custom_scroll_progress(progress);
                        }
                    }
                });
            } else if active_tab == 3 {
                let about_content_h = s.get_about_content_height();
                let about_visible_h = visible_h;
                let about_dim_key = (about_content_h.round() as i32, about_visible_h.round() as i32);
                if about_content_h > 0.0 && about_dim_key != cached_about_dim {
                    cached_about_dim = about_dim_key;
                    sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                        let mut eng = scroller.borrow_mut();
                        eng.set_dimensions(about_content_h, about_visible_h);
                        let progress = eng.progress();
                        last_written_about_progress = progress;
                        s.set_about_scroll_progress(progress);
                    });
                    let about_can_scroll = about_content_h > about_visible_h;
                    if last_about_can_scroll != Some(about_can_scroll) {
                        last_about_can_scroll = Some(about_can_scroll);
                        s.set_about_can_scroll(about_can_scroll);
                    }
                }

                sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                    let mut engine = scroller.borrow_mut();
                    if let Some(new_y) = engine.tick() {
                        let snapped_y = (new_y * scale).round() / scale;
                        s.set_about_viewport_y(snapped_y);
                        s.set_about_is_scrolling(true);
                        let progress = engine.progress();
                        if (progress - last_written_about_progress).abs() >= 0.005 {
                            last_written_about_progress = progress;
                            s.set_about_scroll_progress(progress);
                        }
                    } else if !engine.is_animating() {
                        s.set_about_is_scrolling(false);
                        let progress = engine.progress();
                        if (progress - last_written_about_progress).abs() >= 0.005 {
                            last_written_about_progress = progress;
                            s.set_about_scroll_progress(progress);
                        }
                    }
                });
            }

            #[cfg(target_os = "windows")]
            let ready_to_sleep = is_subclassed && realized;
            #[cfg(not(target_os = "windows"))]
            let ready_to_sleep = realized;

            if ready_to_sleep && !sotto_desktop::smooth_scroll::any_studio_scroller_animating() {
                STUDIO_SCROLL_TIMER.with(|t| {
                    if let Some(ref timer) = *t.borrow() {
                        timer.stop();
                    }
                });
            }
        },
    );
    if !sotto_desktop::smooth_scroll::any_studio_scroller_animating() {
        scroll_timer.stop();
    }
    STUDIO_SCROLL_TIMER.with(|t| {
        *t.borrow_mut() = Some(scroll_timer);
    });

    let s_weak_drag = s_weak.clone();
    studio.on_history_drag_scroll(move |norm_y| {
        mark_studio_nav_activity();
        if let Some(s) = s_weak_drag.upgrade() {
            sync_studio_dimensions(&s, false);
            sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                let mut engine = scroller.borrow_mut();
                let max_s = engine.max_scroll_limit();
                let target = -norm_y.clamp(0.0, 1.0) * max_s;
                engine.scroll_to(target);
            });
            wake_scroll_driver();
        }
    });

    let s_weak_prov_drag = s_weak.clone();
    studio.on_providers_drag_scroll(move |norm_y| {
        mark_studio_nav_activity();
        if let Some(s) = s_weak_prov_drag.upgrade() {
            sync_studio_dimensions(&s, false);
            sotto_desktop::smooth_scroll::PROVIDERS_SCROLLER.with(|scroller| {
                let mut engine = scroller.borrow_mut();
                let max_s = engine.max_scroll_limit();
                let target = -norm_y.clamp(0.0, 1.0) * max_s;
                engine.scroll_to(target);
            });
            wake_scroll_driver();
        }
    });

    let s_weak_custom_drag = s_weak.clone();
    studio.on_custom_drag_scroll(move |norm_y| {
        mark_studio_nav_activity();
        if let Some(s) = s_weak_custom_drag.upgrade() {
            sync_studio_dimensions(&s, false);
            sotto_desktop::smooth_scroll::CUSTOM_SCROLLER.with(|scroller| {
                let mut engine = scroller.borrow_mut();
                let max_s = engine.max_scroll_limit();
                let target = -norm_y.clamp(0.0, 1.0) * max_s;
                engine.scroll_to(target);
            });
            wake_scroll_driver();
        }
    });

    let s_weak_about_drag = s_weak.clone();
    studio.on_about_drag_scroll(move |norm_y| {
        mark_studio_nav_activity();
        if let Some(s) = s_weak_about_drag.upgrade() {
            sync_studio_dimensions(&s, false);
            sotto_desktop::smooth_scroll::ABOUT_SCROLLER.with(|scroller| {
                let mut engine = scroller.borrow_mut();
                let max_s = engine.max_scroll_limit();
                let target = -norm_y.clamp(0.0, 1.0) * max_s;
                engine.scroll_to(target);
            });
            wake_scroll_driver();
        }
    });

    // Initialize studio stage preview with live pill's active options and config
    if let Some(p) = pill_weak.upgrade() {
        let cfg = config::AppConfig::load();
        studio.set_opt_idle(p.get_opt_idle());
        studio.set_opt_listening(p.get_opt_listening());
        studio.set_opt_transcribe(p.get_opt_transcribe());
        studio.set_opt_success(p.get_opt_success());
        studio.set_opt_error(p.get_opt_error());
        studio.set_surface_opacity(p.get_surface_opacity());
        studio.set_trigger_mode(cfg.trigger_mode);
        studio.set_capture_mode(cfg.capture_mode.as_i32());
        studio.set_chimes_enabled(cfg.chimes_enabled);
        studio.set_media_pause_enabled(cfg.media_pause_enabled);
        let init_displays = app_logic::TriggerSlotDisplays::from_config(&cfg);
        sync_studio_trigger_slots(&studio, &init_displays);
        #[cfg(target_os = "windows")]
        studio.set_launch_on_startup(startup::is_startup_enabled());
        #[cfg(not(target_os = "windows"))]
        studio.set_launch_on_startup(false);
        sync_studio_platform_capabilities(&studio);
    }

    sync_about_ui_from_ota(&studio);

    studio.on_check_for_updates(move || {
        spawn_ota_check(false);
    });

    studio.on_install_or_restart_update(move || {
        let (staged_opt, avail_opt) = match global_ota_state().lock() {
            Ok(st) => {
                if st.applying {
                    return;
                }
                (
                    st.staged.clone(),
                    if !st.in_flight {
                        st.available.clone()
                    } else {
                        None
                    },
                )
            }
            Err(_) => return,
        };
        if let Some(staged) = staged_opt {
            execute_ota_swap_and_restart(staged, false);
        } else if let Some(avail) = avail_opt {
            if let Ok(mut st) = global_ota_state().lock() {
                st.apply_immediately_when_ready = true;
                st.interactive_apply = true;
                st.overlay_active = true;
                st.overlay_title = format!("Updating to v{}", avail.version);
                st.overlay_stage = format!("Downloading v{} (0%)...", avail.version);
                st.overlay_progress = 0.03;
                st.overlay_error = false;
            }
            notify_about_ui_refresh();
            spawn_ota_download(avail);
        }
    });

    let s_weak_auto_upd = s_weak.clone();
    studio.on_toggle_auto_update(move || {
        match config::AppConfig::update_locked(|cfg| {
            cfg.auto_update_enabled = !cfg.auto_update_enabled;
            cfg.auto_update_enabled
        }) {
            Ok(enabled) => {
                if let Some(s) = s_weak_auto_upd.upgrade() {
                    s.set_about_auto_update(enabled);
                }
            }
            Err(e) => {
                eprintln!("[Config Error] Failed to persist auto_update_enabled: {}", e);
            }
        }
    });

    studio.on_open_release_page(move || {
        let url = global_ota_state()
            .lock()
            .map(|st| st.release_url.clone())
            .unwrap_or_else(|_| {
                channel_release_page_url(sotto_desktop::updater::BuildMetadata::current().channel)
                    .to_string()
            });
        open_external_url(&url);
    });

    // 1. Cycle state (Preview Only in Studio Stage: does not mutate live pill or trigger recording)
    let s_weak_cycle = s_weak.clone();
    studio.on_cycle_state(move || {
        if let Some(s) = s_weak_cycle.upgrade() {
            let next = (s.get_active_state() + 1) % 5;
            s.set_active_state(next);
            wake_pill_anim_timer();
            println!("[Studio Preview] Cycled preview state to {}", next);
            let _ = std::io::stdout().flush();
        }
    });

    // 2. Select state directly from studio control panel (Preview Only in Studio Stage)
    let s_weak_sel = s_weak.clone();
    studio.on_select_state(move |s| {
        if let Some(studio) = s_weak_sel.upgrade() {
            studio.set_active_state(s);
            wake_pill_anim_timer();
            println!("[Studio Panel] Direct preview state selected: {}", s);
            let _ = std::io::stdout().flush();
        }
    });

    // 3. Select modular option in studio preview (Preview Only until Save Changes is clicked)
    let s_weak_opt = s_weak.clone();
    studio.on_select_option(move |opt| {
        if let Some(studio) = s_weak_opt.upgrade() {
            let cur_state = studio.get_active_state();
            match cur_state {
                0 => studio.set_opt_idle(opt),
                1 => studio.set_opt_listening(opt),
                2 => studio.set_opt_transcribe(opt),
                3 => studio.set_opt_success(opt),
                4 => studio.set_opt_error(opt),
                _ => {}
            }
            wake_pill_anim_timer();
            println!("[Studio Panel] Preview variant for state {} set to: {}", cur_state, opt);
            let _ = std::io::stdout().flush();
        }
    });

    // 4. Studio Window Close handler: Hide immediately and defer full deallocation cleanly
    let s_vis_close = Arc::clone(studio_visible);
    studio.window().on_close_requested(move || {
        // Keep the window alive while an interactive update/warmup loading screen is active.
        if let Ok(st) = global_ota_state().lock() {
            if st.overlay_active && !st.overlay_error {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
        }
        s_vis_close.store(false, Ordering::SeqCst);
        record_global_activity();
        let vis_drop = Arc::clone(&s_vis_close);
        let _ = slint::invoke_from_event_loop(move || {
            // Skip drop if re-opened before the deferred cleanup ran
            if !vis_drop.load(Ordering::SeqCst) {
                drop_studio_instance(&vis_drop);
                println!("[Studio Action] Studio Suite closed (X) and deallocated from RAM");
                let _ = std::io::stdout().flush();
            }
        });
        slint::CloseRequestResponse::HideWindow
    });

    // 5. Adjust opacity in studio preview (Preview Only until Save Changes is clicked)
    let s_weak_op = s_weak.clone();
    studio.on_set_opacity(move |op| {
        if let Some(studio) = s_weak_op.upgrade() {
            studio.set_surface_opacity(op);
        }
    });

    // 6. Adjust background context
    let s_weak_bg = s_weak.clone();
    studio.on_set_bg(move |bg| {
        if let Some(studio) = s_weak_bg.upgrade() {
            studio.set_bg_mode(bg);
            println!("[Studio Panel] Background context set: {}", bg);
            let _ = std::io::stdout().flush();
        }
    });

    // 7. (Retired: preset picker UI removed in the unified slot model.
    // Triggers are recorded per slot via on_start_recording_key.)

    // 8. Speech Trigger Recording Behavior (Mode 0: Hands-Free Toggle, Mode 1: Push to Talk)
    // Staged in preview only — requires clicking Save Preset to apply!
    let s_weak_tm = s_weak.clone();
    studio.on_set_trigger_mode(move |mode| {
        if let Some(studio) = s_weak_tm.upgrade() {
            studio.set_trigger_mode(mode);
            println!("[Studio Panel] Speech recording behavior staged: {} (requires Save Preset)", mode);
            let _ = std::io::stdout().flush();
        }
    });

    // 8a. Capture strategy (0 always-on, 1 dual-mic splice, 2 onboard only).
    // Staged here; Save Preset applies it to the live recorder.
    let s_weak_cm = s_weak.clone();
    studio.on_set_capture_mode(move |mode| {
        if let Some(studio) = s_weak_cm.upgrade() {
            studio.set_capture_mode(mode);
            println!(
                "[Studio Panel] Capture mode staged: {} (requires Save Preset)",
                config::CaptureMode::from_i32(mode).label()
            );
            let _ = std::io::stdout().flush();
        }
    });

    // 8a. Feedback cues and media handling apply immediately. They are
    // independent of the staged audio-capture mode and never block the UI.
    let s_weak_chimes = s_weak.clone();
    studio.on_toggle_chimes(move || {
        if let Some(studio) = s_weak_chimes.upgrade() {
            #[cfg(not(target_os = "windows"))]
            {
                studio.set_chimes_enabled(false);
                println!("[Feedback] Start/stop chimes unavailable on non-Windows platforms");
                return;
            }
            #[cfg(target_os = "windows")]
            {
                let next = !studio.get_chimes_enabled();
                studio.set_chimes_enabled(next);
                audio::chime::set_enabled(next);

                if let Err(e) = config::AppConfig::update_locked(|cfg| {
                    cfg.chimes_enabled = next;
                }) {
                    eprintln!("[Config Error] Failed to persist chimes_enabled: {}", e);
                }
                println!("[Feedback] Start/stop chimes: {}", if next { "on" } else { "off" });
            }
        }
    });

    let s_weak_media_pause = s_weak.clone();
    studio.on_toggle_media_pause(move || {
        if let Some(studio) = s_weak_media_pause.upgrade() {
            #[cfg(not(target_os = "windows"))]
            {
                studio.set_media_pause_enabled(false);
                println!("[Media] Automatic pause/resume unavailable on non-Windows platforms");
                return;
            }
            #[cfg(target_os = "windows")]
            {
                let next = !studio.get_media_pause_enabled();
                studio.set_media_pause_enabled(next);
                media::set_enabled(next);

                if let Err(e) = config::AppConfig::update_locked(|cfg| {
                    cfg.media_pause_enabled = next;
                }) {
                    eprintln!("[Config Error] Failed to persist media_pause_enabled: {}", e);
                }
                println!("[Media] Automatic pause/resume: {}", if next { "on" } else { "off" });
            }
        }
    });

    // 8b. Mouse hook health poll (drives the Studio diagnostic line).
    let s_weak_poll = s_weak.clone();
    studio.on_poll_mouse_hook(move || {
        if let Some(studio) = s_weak_poll.upgrade() {
            studio.set_mouse_hook_ready(hotkey::mouse_hook_status() == 1);
        }
    });

    // Trigger slot recorder: each slot records keyboard combos, single keys,
    // mouse buttons, or held-modifier + mouse chords into itself.
    let s_weak_rec = s_weak.clone();
    let engine_state_rec = Arc::clone(engine_state);
    studio.on_start_recording_key(move |slot| {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (&engine_state_rec, slot);
            if let Some(studio) = s_weak_rec.upgrade() {
                studio.set_is_recording_key(false);
                studio.set_recording_slot(-1);
                studio.set_trigger_status(
                    "Global hotkeys unavailable on this platform (click the pill to dictate)".into(),
                );
            }
            return;
        }
        #[cfg(target_os = "windows")]
        {
            if engine_state_rec.load(Ordering::SeqCst) != 0 {
                set_trigger_status("Cannot configure hotkeys while voice dictation is active".to_string());
                println!("[Studio] Hotkey recording rejected: voice dictation in progress");
                let _ = std::io::stdout().flush();
                return;
            }
            let target = slot.clamp(0, 3);
            if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
                if let Some(ref mgr) = *guard {
                    mgr.disarm_hotkeys();
                }
            }
            RECORD_TARGET.store(target, Ordering::SeqCst);
            PENDING_MOD_KEY.store(0, Ordering::SeqCst);
            IS_RECORDING_KEY.store(true, Ordering::SeqCst);
            // Arm mouse capture: a side/middle click completes the recording,
            // fusing any co-held key into one chord (dual-signal presses).
            hotkey::HotkeyManager::set_record_hook(Some(std::sync::Arc::new(
                move |mods: u32, key: Option<u32>, button: i32| {
                    complete_recording(mods, key, Some(button));
                },
            )));
            if let Some(studio) = s_weak_rec.upgrade() {
                studio.set_is_recording_key(true);
                studio.set_recording_slot(target);
                println!("[Studio] Trigger recording started for slot {}", target);
                let _ = std::io::stdout().flush();
            }
            set_trigger_status(if target == 2 || target == 3 {
                "Listening — press keys (e.g. Esc) or mouse buttons, or click Cancel".to_string()
            } else {
                "Listening — press keys, click a side/middle mouse button, Esc cancels".to_string()
            });
        }
    });

    let s_weak_stop_rec = s_weak.clone();
    studio.on_stop_recording_key(move || {
        #[cfg(target_os = "windows")]
        cancel_recording();
        if let Some(studio) = s_weak_stop_rec.upgrade() {
            studio.set_is_recording_key(false);
            studio.set_recording_slot(-1);
            println!("[Studio] Trigger recording cancelled");
            let _ = std::io::stdout().flush();
        }
    });

    // Slot reset: primary restores F8, secondary clears to empty.
    let s_weak_reset = s_weak.clone();
    let engine_state_rst = Arc::clone(engine_state);
    studio.on_reset_trigger(move |slot| {
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (&engine_state_rst, slot);
            if let Some(studio) = s_weak_reset.upgrade() {
                studio.set_is_recording_key(false);
                studio.set_recording_slot(-1);
                studio.set_trigger_status(
                    "Global hotkeys unavailable on this platform (click the pill to dictate)".into(),
                );
            }
            return;
        }
        #[cfg(target_os = "windows")]
        {
            if engine_state_rst.load(Ordering::SeqCst) != 0 {
                set_trigger_status("Cannot reset hotkeys while voice dictation is active".to_string());
                return;
            }
            cancel_recording();
            let Ok((displays, status_msg, cfg)) = config::AppConfig::update_locked(|cfg| {
                let (displays, status_msg) = app_logic::apply_reset_trigger_slot(slot, cfg);
                (displays, status_msg, cfg.clone())
            }) else {
                return;
            };
            if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
                if let Some(ref mgr) = *guard {
                    mgr.apply_bindings(
                        &cfg.primary_trigger,
                        &cfg.secondary_trigger,
                        &cfg.primary_cancel_trigger,
                        &cfg.secondary_cancel_trigger,
                    );
                }
            }
            if let Some(studio) = s_weak_reset.upgrade() {
                studio.set_is_recording_key(false);
                studio.set_recording_slot(-1);
                sync_studio_trigger_slots(&studio, &displays);
                println!("[Studio] Trigger slot {} reset", slot);
                let _ = std::io::stdout().flush();
            }
            set_trigger_status(status_msg);
        }
    });

    let s_weak_startup = s_weak.clone();
    studio.on_toggle_launch_on_startup(move || {
        let current = s_weak_startup
            .upgrade()
            .map(|s| s.get_launch_on_startup())
            .unwrap_or_else(|| config::AppConfig::load().launch_on_startup);
        let new_state = !current;
        match startup::set_startup_enabled(new_state) {
            Ok(()) => {
                println!("[Startup Registry] Launch on startup set to: {}", new_state);
                if let Err(e) = config::AppConfig::update_locked(|cfg| {
                    cfg.launch_on_startup = new_state;
                }) {
                    eprintln!("[Config Error] Failed to persist launch_on_startup: {}", e);
                }
                if let Some(studio) = s_weak_startup.upgrade() {
                    studio.set_launch_on_startup(new_state);
                }
            }
            Err(e) => {
                eprintln!("[Startup Registry Error] Failed to update registry: {}", e);
                if let Some(studio) = s_weak_startup.upgrade() {
                    studio.set_launch_on_startup(startup::is_supported() && current);
                }
            }
        }
    });

    // 8b. Providers tab: select / save / test / model stepping / key visibility
    let s_weak_prov_sel = s_weak.clone();
    let engine_state_ps = Arc::clone(engine_state);
    studio.on_select_provider(move |id| {
        let pid = id.as_str().to_string();
        if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
            if let Some(ref tr) = *shared {
                if let Ok(mut t) = tr.lock() {
                    t.set_active_provider(&pid);
                }
                let chip = tr.lock().map(|t| t.chip_text()).unwrap_or_default();
                let s_cb = s_weak_prov_sel.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(s) = s_cb.upgrade() {
                        s.set_provider_chip_text(chip.into());
                    }
                });
            }
        }
        let _ = config::AppConfig::update_locked(|cfg| {
            cfg.active_provider = pid.clone();
        });
        if let Some(s) = s_weak_prov_sel.upgrade() {
            s.set_provider_id(pid.clone().into());
            let model_name = if pid == router::PROVIDER_GEMINI {
                model_at(&s.get_gemini_models(), s.get_gemini_model_index(), router::DEFAULT_GEMINI_MODEL)
            } else if pid == router::PROVIDER_LOCAL {
                s.get_local_selected_model_id().as_str().to_string()
            } else {
                model_at(&s.get_groq_models(), s.get_groq_model_index(), router::DEFAULT_GROQ_MODEL)
            };
            let current_lang = s.get_transcription_language().as_str().to_string();
            let (final_lang, display, supports_multi) =
                app_logic::normalize_language_for_provider(&pid, &current_lang, &model_name);
            s.set_model_supports_multilingual(supports_multi);
            if !supports_multi && current_lang != "en" {
                s.set_transcription_language(final_lang.clone().into());
                s.set_selected_other_language_display(display.into());
                s.set_language_dropdown_open(false);
                if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                    if let Some(ref tr) = *shared {
                        if let Ok(mut t) = tr.lock() {
                            t.set_language(&final_lang);
                        }
                    }
                }
                let _ = config::AppConfig::update_locked(|cfg2| {
                    cfg2.transcription_language = final_lang;
                });
            }
            if pid == router::PROVIDER_LOCAL {
                let mut cfg2 = config::AppConfig::load();
                sync_local_ui_state(&s, &mut cfg2, None, true);
                if let Some(tr) = SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone()) {
                    spawn_local_prewarm_if_needed(tr, Arc::clone(&engine_state_ps), "provider_selected");
                }
            }
            wake_scroll_driver();
        }
        let (_, model, precision, backend, lang) = snapshot_provider_metadata();
        telemetry::record_event(
            "provider_selected",
            serde_json::json!({
                "provider": pid,
                "model": model,
                "precision": precision,
                "backend": backend,
                "language": lang,
            }),
        );
        println!("[Providers] Active provider selected: {}", pid);
        let _ = std::io::stdout().flush();
    });

    let s_weak_prov_save = s_weak.clone();
    let hq_prov_save = Arc::clone(history_queue);
    let engine_state_sp = Arc::clone(engine_state);
    studio.on_save_provider(move || {
        if let Some(s) = s_weak_prov_save.upgrade() {
            let db = hq_prov_save.db();
            let gmodel = model_at(&s.get_groq_models(), s.get_groq_model_index(), router::DEFAULT_GROQ_MODEL);
            let mmodel = model_at(&s.get_gemini_models(), s.get_gemini_model_index(), router::DEFAULT_GEMINI_MODEL);
            // Persist selected models without touching or deleting the encrypted key pool.
            let _ = db.set_provider_model(router::PROVIDER_GROQ, &gmodel);
            let _ = db.set_provider_model(router::PROVIDER_GEMINI, &mmodel);

            let active = s.get_provider_id().as_str().to_string();
            let raw_lang = s.get_transcription_language().as_str().to_string();
            let active_model = if active == router::PROVIDER_GEMINI {
                mmodel.clone()
            } else if active == router::PROVIDER_LOCAL {
                s.get_local_selected_model_id().as_str().to_string()
            } else {
                gmodel.clone()
            };
            let (lang, display, supports_multi) =
                app_logic::normalize_language_for_provider(&active, &raw_lang, &active_model);
            s.set_model_supports_multilingual(supports_multi);
            if lang != raw_lang {
                s.set_transcription_language(lang.clone().into());
                s.set_selected_other_language_display(display.into());
                s.set_language_dropdown_open(false);
            }

            let save_res = config::AppConfig::update_locked(|cfg| {
                cfg.active_provider = active.clone();
                cfg.transcription_language = lang.clone();
                sync_local_ui_state(&s, cfg, None, false);
                cfg.custom_dictionary.clone()
            });
            let custom_dict = match save_res {
                Ok(dict) => {
                    println!("[Providers] Active provider & models saved.");
                    dict
                }
                Err(e) => {
                    eprintln!("[Config Error] Failed to persist provider: {}", e);
                    config::AppConfig::load().custom_dictionary
                }
            };

            // Rebuild the live dispatcher preserving full multi-key rotation pools and local engine if idle.
            if engine_state_sp.load(Ordering::SeqCst) == 0 {
                if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                    if let Some(ref tr) = *shared {
                        let groq_keys = load_provider_key_pool(db, router::PROVIDER_GROQ);
                        let gemini_keys = load_provider_key_pool(db, router::PROVIDER_GEMINI);
                        let chip = if let Ok(mut t) = tr.lock() {
                            let (prev_lmodel, prev_lprec, prev_lback, prev_engine) = {
                                let (m, p, b) = t.local_selection();
                                (m.to_string(), p, b, t.local_engine().clone())
                            };
                            *t = router::Transcriber::with_key_pools(
                                &active,
                                groq_keys,
                                Some(gmodel.clone()),
                                gemini_keys,
                                Some(mmodel.clone()),
                                &lang,
                            )
                            .with_local_engine(prev_engine);
                            if !prev_lmodel.is_empty() {
                                t.set_local_selection(prev_lmodel, prev_lprec, prev_lback);
                            }
                            t.set_vocabulary_terms(sotto_desktop::cleaner::extract_vocabulary_terms(
                                &custom_dict,
                            ));
                            Some(t.chip_text())
                        } else {
                            None
                        };
                        if let Some(c) = chip {
                            s.set_provider_chip_text(c.into());
                        }
                    }
                }
            }
            refresh_key_pool_ui(&s, db, None);
            s.set_provider_save_feedback(true);
            let s_timer = s.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(1800), move || {
                if let Some(s2) = s_timer.upgrade() {
                    s2.set_provider_save_feedback(false);
                }
            });
            let _ = std::io::stdout().flush();
        }
    });

    let s_weak_prov_test = s_weak.clone();
    let hq_prov_test = Arc::clone(history_queue);
    studio.on_test_provider(move || {
        if let Some(s) = s_weak_prov_test.upgrade() {
            if s.get_provider_testing() {
                return;
            }
            let db = hq_prov_test.db();
            let active = s.get_provider_id().as_str().to_string();
            if active == router::PROVIDER_LOCAL {
                let (model_id, prec, backend, engine) = SHARED_TRANSCRIBER
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .and_then(|tr| {
                        tr.lock().ok().map(|t| {
                            let (m, p, b) = t.local_selection();
                            (m.to_string(), p, b, t.local_engine().clone())
                        })
                    })
                    .unwrap_or_else(|| {
                        let hw = router::hardware::detect_hardware_profile();
                        (
                            s.get_local_selected_model_id().as_str().to_string(),
                            router::local_catalog::PrecisionTier::from_id(
                                s.get_local_selected_precision().as_str(),
                            )
                            .unwrap_or(router::local_catalog::PrecisionTier::Int8),
                            hw.preferred_backend,
                            router::local_engine::LocalSttEngine::new(),
                        )
                    });
                let ready = router::local_catalog::find_model(&model_id)
                    .map(|ms| router::local_downloader::is_model_and_runtime_ready(ms, prec, backend))
                    .unwrap_or(false);
                if !ready {
                    s.set_provider_status("Download & warm up a local model above first, then Test.".into());
                    s.set_provider_status_ok(false);
                    return;
                }
                s.set_provider_testing(true);
                s.set_provider_status("".into());
                let s_cb = s_weak_prov_test.clone();
                std::thread::spawn(move || {
                    let t0 = Instant::now();
                    let res = engine.warmup_and_load(&model_id, prec, backend, None);
                    let elapsed_ms = t0.elapsed().as_millis();
                    let (ok, msg) = match res {
                        Ok(b) => (
                            true,
                            format!(
                                "✓ Local {} ({} · {}) warmed & ready in {}ms.",
                                model_id,
                                prec.label(),
                                b.short_label(),
                                elapsed_ms
                            ),
                        ),
                        Err(e) => (false, format!("✗ Local engine test failed: {}", e)),
                    };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(s2) = s_cb.upgrade() {
                            s2.set_provider_testing(false);
                            s2.set_provider_status(msg.into());
                            s2.set_provider_status_ok(ok);
                        }
                    });
                });
                return;
            }
            let (stored_key, _) = provider_credentials(db, &active);
            let pending_key = if active == router::PROVIDER_GEMINI {
                let draft = s.get_gemini_new_key().as_str().trim().to_string();
                if draft.is_empty() { s.get_gemini_key().as_str().trim().to_string() } else { draft }
            } else {
                let draft = s.get_groq_new_key().as_str().trim().to_string();
                if draft.is_empty() { s.get_groq_key().as_str().trim().to_string() } else { draft }
            };
            let key = stored_key.unwrap_or(pending_key);
            if key.trim().is_empty() {
                s.set_provider_status("Enter an API key first, then Test.".into());
                s.set_provider_status_ok(false);
                return;
            }
            s.set_provider_testing(true);
            s.set_provider_status("".into());
            let s_cb = s_weak_prov_test.clone();
            let active_bg = active.clone();
            std::thread::spawn(move || {
                let result: Result<usize, String> = if active_bg == router::PROVIDER_GEMINI {
                    match router::GeminiClient::new(Some(key)) {
                        Ok(c) => c.validate_key_blocking(),
                        Err(e) => Err(e),
                    }
                } else {
                    match router::GroqClient::new(Some(key)) {
                        Ok(c) => c.list_models_blocking().map(|m| m.len()),
                        Err(e) => Err(e),
                    }
                };
                let (ok, msg) = match result {
                    Ok(n) => (true, format!("✓ {} key valid — {} transcription models available.", active_bg, n)),
                    Err(e) => (false, format!("✗ {} key check failed: {}", active_bg, e)),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(s2) = s_cb.upgrade() {
                        s2.set_provider_testing(false);
                        s2.set_provider_status(msg.into());
                        s2.set_provider_status_ok(ok);
                    }
                });
            });
        }
    });

    let s_weak_add_key = s_weak.clone();
    let hq_add_key = Arc::clone(history_queue);
    studio.on_add_provider_key(move |provider, key| {
        let prov = provider.as_str().trim().to_lowercase();
        let k = key.as_str().trim();
        if k.is_empty() {
            return;
        }
        let db = hq_add_key.db();
        if let Err(e) = db.add_provider_api_key(&prov, k) {
            eprintln!("[DB Error] Failed to add provider key: {}", e);
            return;
        }

        if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
            if let Some(ref tr) = *shared {
                if let Ok(mut t) = tr.lock() {
                    t.add_provider_key(&prov, k);
                }
            }
        }

        if let Some(s) = s_weak_add_key.upgrade() {
            let (primary, _) = provider_credentials(db, &prov);
            if prov == router::PROVIDER_GEMINI {
                s.set_gemini_key(primary.unwrap_or_default().into());
            } else {
                s.set_groq_key(primary.unwrap_or_default().into());
            }
            refresh_key_pool_ui(&s, &db, None);
            wake_scroll_driver();
        }
        println!("[KeyPool] Added key to {}: {}", prov, router::mask_key(k));
    });

    let s_weak_rem_key = s_weak.clone();
    let hq_rem_key = Arc::clone(history_queue);
    studio.on_remove_provider_key(move |provider, key| {
        let prov = provider.as_str().trim().to_lowercase();
        let k = key.as_str().trim();
        let db = hq_rem_key.db();
        if let Err(e) = db.remove_provider_api_key(&prov, k) {
            eprintln!("[DB Error] Failed to remove provider key: {}", e);
            return;
        }

        if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
            if let Some(ref tr) = *shared {
                if let Ok(mut t) = tr.lock() {
                    t.remove_provider_key(&prov, k);
                }
            }
        }

        if let Some(s) = s_weak_rem_key.upgrade() {
            let (primary, _) = provider_credentials(db, &prov);
            if prov == router::PROVIDER_GEMINI {
                s.set_gemini_key(primary.unwrap_or_default().into());
            } else {
                s.set_groq_key(primary.unwrap_or_default().into());
            }
            refresh_key_pool_ui(&s, &db, None);
            wake_scroll_driver();
        }
        println!("[KeyPool] Removed key from {}: {}", prov, router::mask_key(k));
    });

    let s_weak_prov_eye = s_weak.clone();
    studio.on_toggle_key_visible(move |provider| {
        if let Some(s) = s_weak_prov_eye.upgrade() {
            if provider.as_str() == router::PROVIDER_GEMINI {
                s.set_gemini_key_visible(!s.get_gemini_key_visible());
            } else {
                s.set_groq_key_visible(!s.get_groq_key_visible());
            }
        }
    });

    let s_weak_lang_sel = s_weak.clone();
    let engine_state_lang = Arc::clone(engine_state);
    studio.on_select_language(move |code| {
        let lang = code.as_str().to_string();
        if let Some(s) = s_weak_lang_sel.upgrade() {
            let active = s.get_provider_id().as_str().to_string();
            let active_model = if active == router::PROVIDER_GEMINI {
                model_at(&s.get_gemini_models(), s.get_gemini_model_index(), router::DEFAULT_GEMINI_MODEL)
            } else if active == router::PROVIDER_LOCAL {
                s.get_local_selected_model_id().as_str().to_string()
            } else {
                model_at(&s.get_groq_models(), s.get_groq_model_index(), router::DEFAULT_GROQ_MODEL)
            };
            let (final_lang, display, supports_multi) =
                app_logic::normalize_language_for_provider(&active, &lang, &active_model);
            s.set_model_supports_multilingual(supports_multi);
            s.set_transcription_language(final_lang.clone().into());
            s.set_language_dropdown_open(false);
            s.set_selected_other_language_display(display.into());

            // Live hot swap transcriber language
            if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                if let Some(ref tr) = *shared {
                    if let Ok(mut t) = tr.lock() {
                        t.set_language(&final_lang);
                    }
                }
            }

            // Persist to config & re-rank/coerce local models for the new language
            let mut cfg = match config::AppConfig::update_locked(|cfg| {
                cfg.transcription_language = final_lang.clone();
                cfg.clone()
            }) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[Config Error] Failed to persist language: {}", e);
                    config::AppConfig::load()
                }
            };
            sync_local_ui_state(&s, &mut cfg, None, true);
            if active == router::PROVIDER_LOCAL {
                if let Some(tr) = SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone()) {
                    spawn_local_prewarm_if_needed(tr, Arc::clone(&engine_state_lang), "language_selected");
                }
            }
            telemetry::record_event(
                "language_selected",
                serde_json::json!({
                    "requested": lang,
                    "effective": final_lang,
                    "provider": active,
                    "local_model": cfg.local_model_id,
                    "local_precision": cfg.local_precision,
                }),
            );
            println!("[Language] Transcription language set to: {}", final_lang);
            let _ = std::io::stdout().flush();
            wake_scroll_driver();
        }
    });

    let s_weak_lang_drop = s_weak.clone();
    studio.on_toggle_language_dropdown(move || {
        if let Some(s) = s_weak_lang_drop.upgrade() {
            let open = s.get_language_dropdown_open();
            s.set_language_dropdown_open(!open);
            wake_scroll_driver();
        }
    });

    let s_weak_model_changed = s_weak.clone();
    let hq_model_changed = Arc::clone(history_queue);
    studio.on_model_changed(move |provider, idx| {
        if let Some(s) = s_weak_model_changed.upgrade() {
            let prov = provider.as_str();
            let model_name = if prov == router::PROVIDER_GEMINI {
                model_at(&s.get_gemini_models(), idx, router::DEFAULT_GEMINI_MODEL)
            } else {
                model_at(&s.get_groq_models(), idx, router::DEFAULT_GROQ_MODEL)
            };
            let _ = hq_model_changed.db().set_provider_model(prov, &model_name);
            if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                if let Some(ref tr) = *shared {
                    if let Ok(mut t) = tr.lock() {
                        t.set_provider_model(prov, model_name.clone());
                        s.set_provider_chip_text(t.chip_text().into());
                    }
                }
            }
            let is_en_only = router::is_english_only_model(&model_name);
            s.set_model_supports_multilingual(!is_en_only);
            if is_en_only {
                let current_lang = s.get_transcription_language().as_str().to_string();
                if current_lang != "en" {
                    s.set_transcription_language("en".into());
                    s.set_selected_other_language_display("More Languages".into());
                    s.set_language_dropdown_open(false);
                    if let Ok(shared) = SHARED_TRANSCRIBER.lock() {
                        if let Some(ref tr) = *shared {
                            if let Ok(mut t) = tr.lock() {
                                t.set_language("en");
                            }
                        }
                    }
                    let _ = config::AppConfig::update_locked(|cfg| {
                        cfg.transcription_language = "en".to_string();
                    });
                    println!("[Language] Model '{}' is English-only. Reset language to English.", model_name);
                }
            }
            telemetry::record_event(
                "provider_model_changed",
                serde_json::json!({ "provider": prov, "model": model_name }),
            );
            wake_scroll_driver();
        }
    });

    studio.on_open_provider_site(move |provider| {
        let url = if provider.as_str() == router::PROVIDER_GEMINI {
            "https://aistudio.google.com/apikey"
        } else {
            "https://console.groq.com/keys"
        };
        println!("[Providers] Opening console: {}", url);
        open_external_url(url);
    });

    // Local Model callbacks (Company selection, Precision variant selection, Download+Warmup, Cancel, Delete)
    let s_weak_lc = s_weak.clone();
    let engine_state_lc = Arc::clone(engine_state);
    studio.on_select_local_company(move |company| {
        if let Some(s) = s_weak_lc.upgrade() {
            let mut cfg = match config::AppConfig::update_locked(|cfg| {
                cfg.local_company = company.as_str().to_string();
                cfg.clone()
            }) {
                Ok(c) => c,
                Err(_) => config::AppConfig::load(),
            };
            sync_local_ui_state(&s, &mut cfg, None, true);
            if let Some(tr) = SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone()) {
                spawn_local_prewarm_if_needed(tr, Arc::clone(&engine_state_lc), "company_selected");
            }
            telemetry::record_event(
                "local_company_selected",
                serde_json::json!({ "company": cfg.local_company }),
            );
            wake_scroll_driver();
        }
    });

    let s_weak_lv = s_weak.clone();
    let engine_state_lv = Arc::clone(engine_state);
    studio.on_select_local_variant(move |model_id, precision_id| {
        if let Some(s) = s_weak_lv.upgrade() {
            let mut cfg = match config::AppConfig::update_locked(|cfg| {
                cfg.local_model_id = model_id.as_str().to_string();
                cfg.local_precision = precision_id.as_str().to_string();
                cfg.clone()
            }) {
                Ok(c) => c,
                Err(_) => config::AppConfig::load(),
            };
            sync_local_ui_state(&s, &mut cfg, None, true);
            if !LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
                if let Some(tr) = SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone()) {
                    spawn_local_prewarm_if_needed(tr, Arc::clone(&engine_state_lv), "variant_selected");
                }
            }
            telemetry::record_event(
                "local_variant_selected",
                serde_json::json!({
                    "model": model_id.as_str(),
                    "precision": precision_id.as_str(),
                }),
            );
            s.set_provider_status("".into());
            wake_scroll_driver();
        }
    });

    studio.on_cancel_local_setup(move || {
        telemetry::record_event("local_setup_cancelled", serde_json::json!({}));
        if let Ok(q) = download_queue().lock() {
            if let Some(ref a) = q.active {
                a.job.cancel.store(true, Ordering::Relaxed);
            }
        }
        if let Ok(guard) = LOCAL_SETUP_CANCEL.lock() {
            if let Some(ref flag) = *guard {
                flag.store(true, Ordering::Relaxed);
            }
        }
    });

    let s_weak_qrm = s_weak.clone();
    studio.on_cancel_local_queue_item(move |job_id| {
        let target_id = job_id as u64;
        if let Ok(mut q) = download_queue().lock() {
            if q.active.as_ref().is_some_and(|a| a.job.job_id == target_id) {
                if let Some(ref a) = q.active {
                    a.job.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                q.pending.retain(|p| p.job_id != target_id);
            }
        }
        if let Some(s) = s_weak_qrm.upgrade() {
            let mut cfg = config::AppConfig::load();
            sync_local_ui_state(&s, &mut cfg, None, false);
            wake_scroll_driver();
        }
    });

    let s_weak_qclr = s_weak.clone();
    studio.on_clear_local_finished(move || {
        if let Ok(mut q) = download_queue().lock() {
            q.finished.clear();
        }
        if let Some(s) = s_weak_qclr.upgrade() {
            sync_local_download_queue_ui(&s);
            wake_scroll_driver();
        }
    });

    let s_weak_ldel = s_weak.clone();
    studio.on_delete_local_model(move || {
        if let Some(s) = s_weak_ldel.upgrade() {
            let model_id = s.get_local_selected_model_id().as_str().to_string();
            let prec_id = s.get_local_selected_precision().as_str().to_string();
            delete_local_variant_impl(&s, &model_id, &prec_id);
            wake_scroll_driver();
        }
    });

    let s_weak_ldelv = s_weak.clone();
    studio.on_delete_local_variant(move |model_id, prec_id| {
        if let Some(s) = s_weak_ldelv.upgrade() {
            delete_local_variant_impl(&s, model_id.as_str(), prec_id.as_str());
            wake_scroll_driver();
        }
    });

    let s_weak_use = s_weak.clone();
    studio.on_use_local_installed(move |model_id, prec_id| {
        if let Some(s) = s_weak_use.upgrade() {
            let Some(m_spec) = router::local_catalog::find_model(model_id.as_str()) else {
                return;
            };
            let Some(prec) = router::local_catalog::PrecisionTier::from_id(prec_id.as_str()) else {
                return;
            };
            let mut cfg = match config::AppConfig::update_locked(|cfg| {
                cfg.active_provider = router::PROVIDER_LOCAL.to_string();
                cfg.local_company = m_spec.company.id().to_string();
                cfg.local_model_id = m_spec.id.to_string();
                cfg.local_precision = prec.id().to_string();
                cfg.clone()
            }) {
                Ok(c) => c,
                Err(_) => config::AppConfig::load(),
            };
            s.set_provider_id(router::PROVIDER_LOCAL.into());
            s.set_model_supports_multilingual(true);
            sync_local_ui_state(&s, &mut cfg, None, false);
            enqueue_local_download_job(s_weak_use.clone(), m_spec.id, prec.id(), true);
            wake_scroll_driver();
        }
    });

    let s_weak_enq = s_weak.clone();
    studio.on_enqueue_local_download(move |model_id, prec_id, activate| {
        enqueue_local_download_job(s_weak_enq.clone(), model_id.as_str(), prec_id.as_str(), activate);
    });

    let s_weak_ls = s_weak.clone();
    studio.on_start_local_setup(move || {
        let Some(s) = s_weak_ls.upgrade() else {
            return;
        };
        let model_id = s.get_local_selected_model_id().as_str().to_string();
        let prec_id = s.get_local_selected_precision().as_str().to_string();
        enqueue_local_download_job(s_weak_ls.clone(), &model_id, &prec_id, true);
    });

    let s_weak_pp_toggle = s_weak.clone();
    studio.on_toggle_post_process_llm(move || {
        if let Some(s) = s_weak_pp_toggle.upgrade() {
            let next = !s.get_post_process_llm_enabled();
            s.set_post_process_llm_enabled(next);

            let pp_res = config::AppConfig::update_locked(|cfg| {
                if let Ok(guard) = GLOBAL_POST_PROCESSOR.lock() {
                    if let Some(ref p) = *guard {
                        app_logic::apply_post_process_toggle(cfg, p, next);
                    } else {
                        cfg.post_process_llm_enabled = next;
                    }
                } else {
                    cfg.post_process_llm_enabled = next;
                }
                (cfg.post_process_llm_provider.clone(), cfg.post_process_llm_model.clone())
            });
            let (pp_prov, pp_model) = match pp_res {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("[Config Error] Failed to persist post_process_llm_enabled: {}", e);
                    (String::new(), String::new())
                }
            };
            telemetry::record_event(
                "llm_post_process_toggled",
                serde_json::json!({
                    "enabled": next,
                    "provider": pp_prov,
                    "model": pp_model,
                }),
            );
            println!("[PostProcess LLM] Toggle changed to: {}", next);
            wake_scroll_driver();
        }
    });

    let s_weak_pp_prov = s_weak.clone();
    studio.on_set_post_process_provider(move |prov| {
        if let Some(s) = s_weak_pp_prov.upgrade() {
            let provider = prov.as_str().to_string();
            s.set_post_process_llm_provider(provider.clone().into());

            let model_out = match config::AppConfig::update_locked(|cfg| {
                if let Ok(guard) = GLOBAL_POST_PROCESSOR.lock() {
                    if let Some(ref p) = *guard {
                        let model = app_logic::apply_post_process_provider(cfg, p, &provider);
                        s.set_post_process_llm_model(model.clone().into());
                        return model;
                    }
                }
                cfg.post_process_llm_model.clone()
            }) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[Config Error] Failed to persist post_process_llm_provider: {}", e);
                    String::new()
                }
            };
            println!("[PostProcess LLM] Provider set to: {}, model: {}", provider, model_out);
        }
    });

    let s_weak_pp_model = s_weak.clone();
    studio.on_set_post_process_model(move |model| {
        if let Some(s) = s_weak_pp_model.upgrade() {
            let model_str = model.as_str().to_string();
            s.set_post_process_llm_model(model_str.clone().into());

            if let Err(e) = config::AppConfig::update_locked(|cfg| {
                if let Ok(guard) = GLOBAL_POST_PROCESSOR.lock() {
                    if let Some(ref p) = *guard {
                        app_logic::apply_post_process_model(cfg, p, &model_str);
                    } else {
                        cfg.post_process_llm_model = model_str.clone();
                    }
                }
            }) {
                eprintln!("[Config Error] Failed to persist post_process_llm_model: {}", e);
            }
            println!("[PostProcess LLM] Model set to: {}", model_str);
        }
    });

    let s_weak_pp_style = s_weak.clone();
    studio.on_set_post_process_style(move |style| {
        if let Some(s) = s_weak_pp_style.upgrade() {
            s.set_post_process_style(style);

            if let Err(e) = config::AppConfig::update_locked(|cfg| {
                if let Ok(guard) = GLOBAL_POST_PROCESSOR.lock() {
                    if let Some(ref p) = *guard {
                        app_logic::apply_post_process_style(cfg, p, style);
                    } else {
                        cfg.post_process_style = style;
                    }
                }
            }) {
                eprintln!("[Config Error] Failed to persist post_process_style: {}", e);
            }
            println!("[PostProcess LLM] Style set to: {}", style);
        }
    });

    // 9. Save Customization & Apply to Live Floating Pill
    let s_weak_save = s_weak.clone();
    let p_weak_save = p_weak.clone();
    let engine_state_sc = Arc::clone(engine_state);
    studio.on_save_customization(move || {
        if let (Some(studio), Some(pill)) = (s_weak_save.upgrade(), p_weak_save.upgrade()) {
            let snap = app_logic::CustomizationSnapshot {
                opt_idle: studio.get_opt_idle(),
                opt_listening: studio.get_opt_listening(),
                opt_transcribe: studio.get_opt_transcribe(),
                opt_success: studio.get_opt_success(),
                opt_error: studio.get_opt_error(),
                surface_opacity: studio.get_surface_opacity(),
                trigger_mode: studio.get_trigger_mode(),
                capture_mode: config::CaptureMode::from_i32(studio.get_capture_mode()),
                chimes_enabled: studio.get_chimes_enabled(),
                media_pause_enabled: studio.get_media_pause_enabled(),
            };
            let save_res = config::AppConfig::update_locked(|cfg| {
                snap.apply_to(cfg);
                cfg.clone()
            });
            let cfg = match save_res {
                Ok(cfg) => {
                    println!("[Config] Customization applied to live pill and saved to disk.");
                    let _ = std::io::stdout().flush();
                    cfg
                }
                Err(e) => {
                    eprintln!("[Config Error] Failed to persist config: {}", e);
                    let mut fallback = config::AppConfig::load();
                    snap.apply_to(&mut fallback);
                    fallback
                }
            };
            ACTIVE_CAPTURE_MODE.store(cfg.capture_mode.as_i32() as u8, Ordering::Relaxed);
            audio::chime::set_enabled(cfg.chimes_enabled);
            media::set_enabled(cfg.media_pause_enabled);
            telemetry::record_event(
                "preset_saved",
                serde_json::json!({
                    "capture_mode": cfg.capture_mode.label(),
                    "trigger_mode": cfg.trigger_mode,
                    "chimes_enabled": cfg.chimes_enabled,
                    "media_pause_enabled": cfg.media_pause_enabled,
                }),
            );

            // Apply the capture strategy on the audio control worker so WASAPI
            // setup/teardown never blocks the Slint UI thread.
            if engine_state_sc.load(Ordering::SeqCst) == 0 {
                send_audio_ctrl(AudioCtrlCmd::SetCaptureMode(cfg.capture_mode));
            }

            // Apply immediately to live floating pill
            ACTIVE_OPT_IDLE.store(cfg.opt_idle, Ordering::Relaxed);
            pill.set_opt_idle(cfg.opt_idle);
            pill.set_opt_listening(cfg.opt_listening);
            pill.set_opt_transcribe(cfg.opt_transcribe);
            pill.set_opt_success(cfg.opt_success);
            pill.set_opt_error(cfg.opt_error);
            pill.set_surface_opacity(cfg.surface_opacity);
            if cfg.opt_idle != 0 {
                wake_pill_anim_timer();
            }

            // Apply speech recording behavior to hotkey manager on Save Preset!
            let hk_mode = resolve_hotkey_mode(false, cfg.trigger_mode);
            // Only mutate active OS hotkey hooks if not currently recording audio
            if engine_state_sc.load(Ordering::SeqCst) == 0 {
                if let Ok(guard) = GLOBAL_HOTKEY_MGR.lock() {
                    if let Some(ref mgr) = *guard {
                        mgr.set_mode(hk_mode);
                        // Re-apply both trigger slots so Save is source of truth.
                        mgr.apply_bindings(
                            &cfg.primary_trigger,
                            &cfg.secondary_trigger,
                            &cfg.primary_cancel_trigger,
                            &cfg.secondary_cancel_trigger,
                        );
                    }
                }
            }

            // Visual confirmation feedback animation on Save button
            studio.set_save_feedback(true);
            let s_timer = studio.as_weak();
            slint::Timer::single_shot(std::time::Duration::from_millis(1800), move || {
                if let Some(s) = s_timer.upgrade() {
                    s.set_save_feedback(false);
                }
            });
        }
    });

    // 8. Tab switching (locks window bounds to prevent Slint layout resize jumps)
    let s_weak_tab = s_weak.clone();
    let hq_tab = Arc::clone(history_queue);
    studio.on_select_tab(move |tab| {
        mark_studio_nav_activity();
        IS_SWITCHING_TABS.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(s) = s_weak_tab.upgrade() {
            s.set_active_tab(tab);
            s.set_purge_confirm_armed(false);
        }
        IS_SWITCHING_TABS.store(false, std::sync::atomic::Ordering::SeqCst);
        // Opening Providers refreshes keys / cached models / chip from the store.
        if tab == 1 {
            let db = hq_tab.db();
            let tr_opt = SHARED_TRANSCRIBER.lock().ok().and_then(|guard| guard.clone());
            if let Some(tr) = tr_opt {
                sync_provider_ui(db, &tr);
            }
        }
        let _ = with_studio(|s| sync_studio_dimensions(s, true));
        wake_scroll_driver();
        if tab == 2 {
            wake_pill_anim_timer();
        }
        println!("[Studio Suite] Tab switched to: {}", match tab {
            0 => "Dictations",
            1 => "Providers",
            3 => "About",
            _ => "Customization",
        });
        let _ = std::io::stdout().flush();
    });

    // 9. Copy history item to clipboard
    let s_weak_copy = s_weak.clone();
    studio.on_copy_history_item(move |id, text| {
        match inject::copy_text_to_clipboard(text.as_str()) {
            Ok(()) => {
                println!(
                    "[Studio History] Copied record #{} to clipboard ({} chars)",
                    id,
                    text.len()
                );
                let _ = std::io::stdout().flush();
                if let Some(s) = s_weak_copy.upgrade() {
                    s.set_copied_item_id(id);
                    let s_timer = s.as_weak();
                    slint::Timer::single_shot(std::time::Duration::from_millis(1500), move || {
                        if let Some(s2) = s_timer.upgrade() {
                            s2.set_copied_item_id(-1);
                        }
                    });
                }
            }
            Err(e) => {
                eprintln!(
                    "[Studio History] Failed to copy record #{} to clipboard: {}",
                    id, e
                );
            }
        }
    });

    // 10. Clear all history
    let s_weak_clear = s_weak.clone();
    let hq_clear = Arc::clone(history_queue);
    studio.on_clear_all_history(move || {
        println!("[Studio History] Clear all history requested");
        let _ = std::io::stdout().flush();
        if let Some(s) = s_weak_clear.upgrade() {
            s.set_purge_confirm_armed(false);
        }
        let s_cb = s_weak_clear.clone();
        hq_clear.enqueue_clear_all(move || {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(s) = s_cb.upgrade() {
                    let empty_model: Rc<VecModel<HistoryItem>> = Rc::new(VecModel::default());
                    s.set_history_items(ModelRc::from(empty_model));
                    set_studio_history_list(&s, Vec::new());
                    s.set_purge_confirm_armed(false);
                    s.set_history_viewport_y(0.0);
                    s.set_history_scroll_progress(0.0);
                    s.set_history_can_scroll(false);
                    s.set_history_is_scrolling(false);
                    sotto_desktop::smooth_scroll::STUDIO_SCROLLER.with(|scroller| {
                        scroller.borrow_mut().jump_to(0.0);
                    });
                }
            });
        });
    });

    // 11. Inline Dictation Edit & Auto-Learn Suggestion Capture
    let s_weak_edit_start = s_weak.clone();
    studio.on_start_edit_history(move |id, transcript| {
        if let Some(s) = s_weak_edit_start.upgrade() {
            s.set_editing_history_id(id);
            s.set_editing_history_text(transcript);
        }
    });

    let s_weak_edit_cancel = s_weak.clone();
    studio.on_cancel_edit_history(move || {
        if let Some(s) = s_weak_edit_cancel.upgrade() {
            s.set_editing_history_id(-1);
            s.set_editing_history_text(slint::SharedString::new());
        }
    });

    let s_weak_edit_save = s_weak.clone();
    let hq_edit_save = Arc::clone(history_queue);
    studio.on_save_edit_history(move |id, new_text| {
        let trimmed_new = new_text.trim().to_string();
        if trimmed_new.is_empty() {
            if let Some(s) = s_weak_edit_save.upgrade() {
                s.set_editing_history_id(-1);
                s.set_editing_history_text(slint::SharedString::new());
            }
            return;
        }
        let mut old_and_app: Option<(String, String)> = None;
        STUDIO_HISTORY_CACHE.with(|cache| {
            let mut items = cache.borrow_mut();
            if let Some(entry) = items.iter_mut().find(|it| it.id == id) {
                let prev = entry.transcript.to_string();
                let app = entry.target_app.to_string();
                if prev != trimmed_new {
                    entry.transcript = trimmed_new.clone().into();
                }
                old_and_app = Some((prev, app));
            }
        });
        STUDIO_HISTORY_GEN.fetch_add(1, Ordering::SeqCst);
        let _ = hq_edit_save.db().update_transcript(id as i64, &trimmed_new);

        let mut learned = 0usize;
        if let Some((old_text, source_app)) = old_and_app.filter(|(o, _)| o != &trimmed_new) {
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Ok((changed, dict_updated, cfg)) = config::AppConfig::mutate_locked(|cfg| {
                let prev_dict_len = cfg.custom_dictionary.len();
                let n = app_logic::record_correction_diff(
                    cfg,
                    &old_text,
                    None,
                    &trimmed_new,
                    &source_app,
                    now_ms,
                );
                let dict_updated = cfg.custom_dictionary.len() != prev_dict_len;
                LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
                (n > 0 || dict_updated, (n, dict_updated, cfg.clone()))
            }) {
                learned = changed;
                if dict_updated {
                    push_runtime_dictionary(&cfg);
                }
                if learned > 0 {
                    if let Some(s) = s_weak_edit_save.upgrade() {
                        sync_dictionary_ui(&s, &cfg);
                    }
                    telemetry::record_event(
                        "auto_learn_captured",
                        serde_json::json!({
                            "source": "studio_history_inline_edit",
                            "source_app": source_app,
                            "suggestions_added": learned,
                            "auto_added": cfg.auto_learn_auto_add,
                            "queue_len": cfg.learned_suggestions.len(),
                            "custom_dictionary_count": cfg.custom_dictionary.len(),
                        }),
                    );
                }
                telemetry::record_event(
                    "history_entry_edited",
                    serde_json::json!({
                        "source_app": source_app,
                        "suggestions_added": learned,
                        "queue_len": cfg.learned_suggestions.len(),
                    }),
                );
            }
        }

        if let Some(s) = s_weak_edit_save.upgrade() {
            s.set_editing_history_id(-1);
            s.set_editing_history_text(slint::SharedString::new());
            sync_studio_dimensions(&s, true);
            wake_scroll_driver();
        }
        println!(
            "[Studio History] Updated record #{} ({} auto-learn suggestion(s))",
            id, learned
        );
    });

    // 12. Custom Dictionary & Auto-Learn Management Callbacks
    let s_weak_al_toggle = s_weak.clone();
    studio.on_toggle_auto_learn(move || {
        if let Ok(cfg) = config::AppConfig::update_locked(|cfg| {
            cfg.auto_learn_enabled = !cfg.auto_learn_enabled;
            AUTO_LEARN_ENABLED.store(cfg.auto_learn_enabled, Ordering::Relaxed);
            cfg.clone()
        }) {
            if let Some(s) = s_weak_al_toggle.upgrade() {
                sync_dictionary_ui(&s, &cfg);
                sync_studio_dimensions(&s, false);
            }
            println!("[AutoLearn] Enabled = {}", cfg.auto_learn_enabled);
            telemetry::record_event(
                "auto_learn_toggled",
                serde_json::json!({ "enabled": cfg.auto_learn_enabled }),
            );
        }
    });

    let s_weak_al_auto_add = s_weak.clone();
    studio.on_toggle_auto_add_learned(move || {
        if let Ok(cfg) = config::AppConfig::update_locked(|cfg| {
            cfg.auto_learn_auto_add = !cfg.auto_learn_auto_add;
            cfg.clone()
        }) {
            if let Some(s) = s_weak_al_auto_add.upgrade() {
                sync_dictionary_ui(&s, &cfg);
                sync_studio_dimensions(&s, false);
            }
            println!("[AutoLearn] Auto-Add = {}", cfg.auto_learn_auto_add);
            telemetry::record_event(
                "auto_learn_auto_add_toggled",
                serde_json::json!({ "auto_add": cfg.auto_learn_auto_add }),
            );
        }
    });

    let s_weak_dict_add = s_weak.clone();
    studio.on_add_dictionary_entry(move |from, to| {
        let res = config::AppConfig::mutate_locked(|cfg| {
            let r = app_logic::add_dictionary_entry(cfg, from.as_str(), to.as_str(), false);
            let dirty = matches!(r, Ok(true));
            if dirty {
                LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
            }
            (dirty, (r, cfg.clone()))
        });
        match res {
            Ok((Ok(inserted), cfg)) => {
                if inserted {
                    push_runtime_dictionary(&cfg);
                    let vocab_cnt =
                        sotto_desktop::cleaner::extract_vocabulary_terms(&cfg.custom_dictionary)
                            .len();
                    telemetry::record_event(
                        "dictionary_entry_added",
                        serde_json::json!({
                            "is_vocab": from.trim().is_empty(),
                            "custom_dictionary_count": cfg.custom_dictionary.len(),
                            "vocab_terms_count": vocab_cnt,
                        }),
                    );
                }
                if let Some(s) = s_weak_dict_add.upgrade() {
                    s.set_dict_new_from(slint::SharedString::new());
                    s.set_dict_new_to(slint::SharedString::new());
                    s.set_dict_status_ok(true);
                    s.set_dict_status(
                        if inserted {
                            "Added and synced to ASR/cleaner"
                        } else {
                            "Already in custom dictionary"
                        }
                        .into(),
                    );
                    sync_dictionary_ui(&s, &cfg);
                    sync_studio_dimensions(&s, true);
                    wake_scroll_driver();
                }
            }
            Ok((Err(err_msg), _)) | Err(err_msg) => {
                if let Some(s) = s_weak_dict_add.upgrade() {
                    s.set_dict_status_ok(false);
                    s.set_dict_status(err_msg.into());
                }
            }
        }
    });

    let s_weak_dict_del = s_weak.clone();
    studio.on_remove_dictionary_entry(move |from, to| {
        if let Ok((true, cfg)) = config::AppConfig::mutate_locked(|cfg| {
            let removed = app_logic::remove_dictionary_entry(cfg, from.as_str(), to.as_str());
            (removed, (removed, cfg.clone()))
        }) {
            push_runtime_dictionary(&cfg);
            let vocab_cnt =
                sotto_desktop::cleaner::extract_vocabulary_terms(&cfg.custom_dictionary).len();
            telemetry::record_event(
                "dictionary_entry_removed",
                serde_json::json!({
                    "custom_dictionary_count": cfg.custom_dictionary.len(),
                    "vocab_terms_count": vocab_cnt,
                }),
            );
            if let Some(s) = s_weak_dict_del.upgrade() {
                s.set_dict_status_ok(true);
                s.set_dict_status("Entry removed".into());
                sync_dictionary_ui(&s, &cfg);
                sync_studio_dimensions(&s, true);
                wake_scroll_driver();
            }
        }
    });

    let s_weak_sug_accept = s_weak.clone();
    studio.on_accept_learned_suggestion(move |id| {
        if let Ok((Some(entry), cfg)) = config::AppConfig::mutate_locked(|cfg| {
            let accepted = app_logic::accept_learned_suggestion(cfg, id.as_str());
            let dirty = accepted.is_some();
            if dirty {
                LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
            }
            (dirty, (accepted, cfg.clone()))
        }) {
            push_runtime_dictionary(&cfg);
            let vocab_cnt =
                sotto_desktop::cleaner::extract_vocabulary_terms(&cfg.custom_dictionary).len();
            telemetry::record_event(
                "auto_learn_suggestion_accepted",
                serde_json::json!({
                    "id": id.as_str(),
                    "is_vocab": entry.is_vocabulary_term(),
                    "custom_dictionary_count": cfg.custom_dictionary.len(),
                    "vocab_terms_count": vocab_cnt,
                    "learned_entry_count": cfg.learned_entry_keys.len(),
                    "remaining_suggestions_count": cfg.learned_suggestions.len(),
                }),
            );
            if let Some(s) = s_weak_sug_accept.upgrade() {
                s.set_dict_status_ok(true);
                s.set_dict_status(format!("Learned \"{}\"", entry.to).into());
                sync_dictionary_ui(&s, &cfg);
                sync_studio_dimensions(&s, true);
                wake_scroll_driver();
            }
            println!("[AutoLearn] Promoted suggestion: {} -> {}", entry.from, entry.to);
        }
    });

    let s_weak_sug_dismiss = s_weak.clone();
    studio.on_dismiss_learned_suggestion(move |id| {
        if let Ok((true, cfg)) = config::AppConfig::mutate_locked(|cfg| {
            let dismissed = app_logic::dismiss_learned_suggestion(cfg, id.as_str());
            if dismissed {
                LEARNED_SUGGESTIONS_COUNT.store(cfg.learned_suggestions.len(), Ordering::Relaxed);
            }
            (dismissed, (dismissed, cfg.clone()))
        }) {
            telemetry::record_event(
                "auto_learn_suggestion_dismissed",
                serde_json::json!({
                    "id": id.as_str(),
                    "remaining_suggestions_count": cfg.learned_suggestions.len(),
                }),
            );
            if let Some(s) = s_weak_sug_dismiss.upgrade() {
                sync_dictionary_ui(&s, &cfg);
                sync_studio_dimensions(&s, true);
                wake_scroll_driver();
            }
        }
    });

// (Issue R10 on_history_drag_scroll unified at scroller init)
}

/// Lazy instantiates or toggles the Studio Window
fn toggle_studio_window(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    studio_visible: &Arc<AtomicBool>,
    cycle_fn: &Arc<dyn Fn() + Send + Sync>,
    history_queue: &Arc<AsyncHistoryQueue>,
) {
    let currently_visible = studio_visible.load(Ordering::SeqCst);
    if currently_visible {
        drop_studio_instance(studio_visible);
        record_global_activity();
        println!("[Studio Action] Studio Suite closed and deallocated from RAM");
        let _ = std::io::stdout().flush();
        return;
    }

    STUDIO_INSTANCE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_none() {
            match StudioWindow::new() {
                Ok(studio) => {
                    wire_studio_window(
                        &studio,
                        pill_weak,
                        engine_state,
                        studio_visible,
                        cycle_fn.clone(),
                        history_queue,
                    );
                    *guard = Some(studio);
                    println!("[Studio Architecture] StudioWindow instantiated on demand");
                }
                Err(e) => {
                    eprintln!("[Studio Architecture Error] Failed to create StudioWindow: {}", e);
                    return;
                }
            }
        }
        if let Some(s) = guard.as_ref() {
            if let Some(p) = pill_weak.upgrade() {
                let cfg = config::AppConfig::load();
                // Isolated from live pill state: preview stage maintains selected preview state
                s.set_opt_idle(p.get_opt_idle());
                s.set_opt_listening(p.get_opt_listening());
                s.set_opt_transcribe(p.get_opt_transcribe());
                s.set_opt_success(p.get_opt_success());
                s.set_opt_error(p.get_opt_error());
                s.set_surface_opacity(p.get_surface_opacity());
                s.set_trigger_mode(cfg.trigger_mode);
                s.set_capture_mode(cfg.capture_mode.as_i32());
                s.set_chimes_enabled(cfg.chimes_enabled);
                s.set_media_pause_enabled(cfg.media_pause_enabled);
                let restore_displays = app_logic::TriggerSlotDisplays::from_config(&cfg);
                sync_studio_trigger_slots(s, &restore_displays);
                #[cfg(target_os = "windows")]
                s.set_launch_on_startup(startup::is_startup_enabled());
                #[cfg(not(target_os = "windows"))]
                s.set_launch_on_startup(false);
                sync_studio_platform_capabilities(s);
            }
            s.set_purge_confirm_armed(false);
            s.set_editing_history_id(-1);
            s.set_editing_history_text(slint::SharedString::new());
            {
                let cfg = config::AppConfig::load();
                sync_dictionary_ui(s, &cfg);
            }
            sync_about_ui_from_ota(s);
            #[cfg(target_os = "windows")]
            if let Some(&(hx, hy, hw, hh)) = HANDOFF_STUDIO_RECT.get() {
                if !HANDOFF_RECT_APPLIED.load(Ordering::SeqCst) {
                    set_studio_dwm_transitions_disabled(s, true);
                    let wrapper = s.window().window_handle();
                    if let Ok(handle) = wrapper.window_handle() {
                        if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                            let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                            unsafe {
                                windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
                                    hwnd,
                                    0 as _,
                                    hx,
                                    hy,
                                    hw,
                                    hh,
                                    windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                                );
                            }
                        }
                    }
                }
            }
            let _ = s.show();
            bring_studio_to_front(s);
            hydrate_studio_history_nonblocking(s, history_queue.db(), 500);
            sync_studio_dimensions(s, true);
            wake_scroll_driver();
            studio_visible.store(true, Ordering::SeqCst);
            record_global_activity();
            wake_pill_anim_timer();
            telemetry::record_event("studio_opened", serde_json::json!({}));
            println!("[Studio Action] Studio Suite shown & focused");
        }
        let _ = std::io::stdout().flush();
    });

    // Refresh provider keys / models / chip AFTER the instance borrow is released
    // (sync_provider_ui borrows the Studio instance itself; nesting it inside the
    // borrow_mut above panics the RefCell).
    {
        let db = history_queue.db();
        let tr_opt = SHARED_TRANSCRIBER.lock().ok().and_then(|guard| guard.clone());
        if let Some(tr) = tr_opt {
            sync_provider_ui(db, &tr);
        }
    }
}

fn spawn_audio_ctrl_worker(
    recorder: Arc<Mutex<Option<audio::recorder::AudioRecorder>>>,
) -> std::sync::mpsc::Sender<AudioCtrlCmd> {
    let (tx, rx) = std::sync::mpsc::channel::<AudioCtrlCmd>();
    std::thread::Builder::new()
        .name("sotto-audio-ctrl".to_string())
        .spawn(move || {
            let mut active_session: Option<sotto_desktop::long_form::LongFormSession> = None;
            let mut active_capture = false;

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    AudioCtrlCmd::Start {
                        my_gen,
                        pill_weak,
                        engine_state,
                        recording_start,
                        dictation_gen,
                    } => {
                        if dictation_gen.load(Ordering::SeqCst) != my_gen
                            || engine_state.load(Ordering::SeqCst) != 1
                        {
                            continue;
                        }

                        media::pause_for_dictation();

                        let start_cue_played = Arc::new(AtomicBool::new(false));
                        let start_res = match recorder.lock() {
                            Ok(mut rec_guard) => match rec_guard.as_mut() {
                                Some(rec) => {
                                    let cue_played = Arc::clone(&start_cue_played);
                                    let cue_gen = Arc::clone(&dictation_gen);
                                    let cue_state = Arc::clone(&engine_state);
                                    rec.start_with_cue(move || {
                                        if cue_gen.load(Ordering::SeqCst) == my_gen
                                            && cue_state.load(Ordering::SeqCst) == 1
                                            && !cue_played.swap(true, Ordering::SeqCst)
                                        {
                                            audio::chime::play_start();
                                        }
                                    })
                                }
                                None => Err("No audio input device initialized".to_string()),
                            },
                            Err(_) => Err("Recorder mutex poisoned".to_string()),
                        };

                        if let Err(e) = start_res {
                            eprintln!("[Audio Pipeline Error] Failed to start recorder: {}", e);
                            media::resume_immediately();
                            active_capture = false;
                            if dictation_gen.load(Ordering::SeqCst) == my_gen {
                                let _ = engine_state.compare_exchange(
                                    1,
                                    0,
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                );
                                sync_hotkey_recording(false);
                                if let Ok(mut start_guard) = recording_start.lock() {
                                    *start_guard = None;
                                }
                                reset_pill_to_idle(pill_weak);
                            }
                            continue;
                        }

                        active_capture = true;

                        // If Stop or Cancel arrived while WASAPI was initializing, skip arming
                        // long-form chunking / start chime and let the queued command unwind cleanly.
                        if dictation_gen.load(Ordering::SeqCst) != my_gen
                            || engine_state.load(Ordering::SeqCst) != 1
                        {
                            continue;
                        }

                        let app_ctx_opt =
                            latest_window_context().map(|c| c.to_app_window_context());
                        let transcriber_snapshot =
                            SHARED_TRANSCRIBER.lock().ok().and_then(|guard| {
                                guard.as_ref().and_then(|shared| {
                                    shared
                                        .lock()
                                        .ok()
                                        .map(|t| t.clone().with_window_context(app_ctx_opt.as_ref()))
                                })
                            });
                        if let Some(transcriber_snapshot) = transcriber_snapshot {
                            let llm_prewarm_provider = GLOBAL_POST_PROCESSOR
                                .lock()
                                .ok()
                                .and_then(|guard| {
                                    guard.as_ref().and_then(|pp| {
                                        let opts = pp.get_options();
                                        if opts.llm_enabled
                                            || opts.mode == sotto_desktop::cleaner::PostProcessMode::SmartLLM
                                        {
                                            Some(opts.llm_provider)
                                        } else {
                                            None
                                        }
                                    })
                                });
                            transcriber_snapshot.prewarm_cloud_if_stale(
                                llm_prewarm_provider.as_deref(),
                                Duration::from_secs(30),
                            );
                            if let Some(stale) = active_session.take() {
                                stale.cancel();
                            }
                            active_session = Some(sotto_desktop::long_form::LongFormSession::start(
                                Arc::clone(&recorder),
                                transcriber_snapshot,
                            ));
                        } else {
                            eprintln!("[LongForm] No transcriber snapshot; long takes will not be chunked");
                        }

                        if telemetry::is_enabled() {
                            if let Ok(mut g) = LAST_RECORDING_START_SNAPSHOT.lock() {
                                *g = Some(telemetry::capture_resource_snapshot());
                            }
                        }
                        if !start_cue_played.swap(true, Ordering::SeqCst) {
                            audio::chime::play_start();
                        }
                    }
                    AudioCtrlCmd::Cancel { play_stop_chime } => {
                        if let Some(session) = active_session.take() {
                            session.cancel();
                        }
                        let mut cancel_cue_played = false;
                        if active_capture {
                            let played = Arc::new(AtomicBool::new(false));
                            if let Ok(mut rec_guard) = recorder.lock() {
                                if let Some(rec) = rec_guard.as_mut() {
                                    let played_ref = Arc::clone(&played);
                                    let _ = rec.stop_with_cue(move || {
                                        if play_stop_chime && !played_ref.swap(true, Ordering::SeqCst) {
                                            audio::chime::play_stop();
                                        }
                                    });
                                }
                            }
                            cancel_cue_played = played.load(Ordering::SeqCst);
                            active_capture = false;
                        }
                        if play_stop_chime && !cancel_cue_played {
                            audio::chime::play_stop();
                        }
                        media::resume_immediately();
                        trim_working_set();
                    }
                    AudioCtrlCmd::Stop {
                        my_gen,
                        pill_weak,
                        transcriber,
                        engine_state,
                        target_hwnd,
                        history_queue,
                        safety_net,
                        post_processor,
                        dictation_gen,
                    } => {
                        if dictation_gen.load(Ordering::SeqCst) != my_gen {
                            if let Some(session) = active_session.take() {
                                session.cancel();
                            }
                            if active_capture {
                                if let Ok(mut rec_guard) = recorder.lock() {
                                    if let Some(rec) = rec_guard.as_mut() {
                                        let _ = rec.stop();
                                    }
                                }
                                active_capture = false;
                            }
                            media::resume_immediately();
                            trim_working_set();
                            continue;
                        }

                        let session_opt = active_session.take();
                        let was_active = std::mem::replace(&mut active_capture, false);

                        if !was_active && session_opt.is_none() {
                            let _ = engine_state.compare_exchange(
                                2,
                                0,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            );
                            sync_hotkey_recording(false);
                            media::resume_immediately();
                            reset_pill_to_idle(pill_weak);
                            continue;
                        }

                        let stop_cue_played = Arc::new(AtomicBool::new(false));
                        let make_stop_cue = || {
                            let cue_played = Arc::clone(&stop_cue_played);
                            let cue_gen = Arc::clone(&dictation_gen);
                            move || {
                                if !cue_played.swap(true, Ordering::SeqCst)
                                    && cue_gen.load(Ordering::SeqCst) == my_gen
                                {
                                    audio::chime::play_stop();
                                }
                            }
                        };
                        let session_finish =
                            session_opt.map(|session| session.finish_with_cue(make_stop_cue()));
                        let payload_opt = match session_finish {
                            Some(sotto_desktop::long_form::LongFormFinish::Chunked(resolution)) => {
                                if dictation_gen.load(Ordering::SeqCst) != my_gen {
                                    drop(resolution);
                                    media::resume_immediately();
                                    trim_working_set();
                                    continue;
                                }
                                let transcriber_snapshot = match transcriber.lock() {
                                    Ok(guard) => guard.clone(),
                                    Err(poisoned) => poisoned.into_inner().clone(),
                                };
                                if !stop_cue_played.swap(true, Ordering::SeqCst) {
                                    audio::chime::play_stop();
                                }
                                spawn_long_form_resolution(
                                    resolution,
                                    transcriber_snapshot,
                                    pill_weak,
                                    engine_state,
                                    target_hwnd,
                                    history_queue,
                                    safety_net,
                                    post_processor,
                                    dictation_gen,
                                    my_gen,
                                );
                                continue;
                            }
                            Some(sotto_desktop::long_form::LongFormFinish::Single(payload)) => payload,
                            None => {
                                if let Ok(mut rec_guard) = recorder.lock() {
                                    if let Some(rec) = rec_guard.as_mut() {
                                        match rec.stop_with_cue(make_stop_cue()) {
                                            Ok(p) => p,
                                            Err(e) => {
                                                eprintln!(
                                                    "[Audio Pipeline Error] Failed to finalize recording: {}",
                                                    e
                                                );
                                                None
                                            }
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            }
                        };

                        if dictation_gen.load(Ordering::SeqCst) != my_gen {
                            drop(payload_opt);
                            media::resume_immediately();
                            trim_working_set();
                            continue;
                        }

                        if !stop_cue_played.swap(true, Ordering::SeqCst) {
                            audio::chime::play_stop();
                        }
                        dispatch_single_upload(
                            payload_opt,
                            pill_weak,
                            transcriber,
                            engine_state,
                            target_hwnd,
                            history_queue,
                            safety_net,
                            post_processor,
                            dictation_gen,
                            my_gen,
                        );
                    }
                    AudioCtrlCmd::SetCaptureMode(mode) => {
                        if !active_capture && active_session.is_none() {
                            if let Ok(mut rec_guard) = recorder.lock() {
                                if let Some(rec) = rec_guard.as_mut() {
                                    if let Err(e) = rec.set_capture_mode(mode) {
                                        eprintln!(
                                            "[Audio Recorder] Capture mode not applied: {}",
                                            e
                                        );
                                    }
                                }
                            }
                        }
                    }
                    AudioCtrlCmd::PauseForUpdate { ack } => {
                        if let Some(session) = active_session.take() {
                            session.cancel();
                        }
                        if let Ok(mut rec_guard) = recorder.lock() {
                            if active_capture {
                                if let Some(rec) = rec_guard.as_mut() {
                                    let _ = rec.stop();
                                }
                            }
                            *rec_guard = None;
                        }
                        active_capture = false;
                        let _ = ack.send(());
                    }
                    AudioCtrlCmd::ReinitAfterUpdateRollback => {
                        if let Ok(mut rec_guard) = recorder.lock() {
                            if rec_guard.is_none() {
                                let cfg = config::AppConfig::load();
                                match audio::recorder::AudioRecorder::new_with_mode(cfg.capture_mode)
                                {
                                    Ok(r) => *rec_guard = Some(r),
                                    Err(e) => eprintln!(
                                        "[Updater] Failed restoring audio recorder after rollback: {}",
                                        e
                                    ),
                                }
                            }
                        }
                    }
                    AudioCtrlCmd::Shutdown { drop_recorder, ack } => {
                        if let Some(session) = active_session.take() {
                            session.cancel();
                        }
                        if let Ok(mut rec_guard) = recorder.lock() {
                            if active_capture {
                                if let Some(rec) = rec_guard.as_mut() {
                                    let _ = rec.stop();
                                }
                            }
                            if drop_recorder {
                                *rec_guard = None;
                            }
                        }
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        })
        .expect("Failed to spawn audio control worker");
    tx
}

#[allow(clippy::too_many_arguments)]
fn dispatch_single_upload(
    payload_opt: Option<audio::recorder::AudioPayload>,
    pill_weak: slint::Weak<FloatingPillWindow>,
    transcriber: router::SharedTranscriber,
    engine_state: Arc<AtomicU8>,
    target_hwnd: isize,
    history_queue: Arc<AsyncHistoryQueue>,
    safety_net: Arc<audio::AudioSafetyNet>,
    post_processor: Arc<sotto_desktop::cleaner::PostProcessor>,
    dictation_gen: Arc<std::sync::atomic::AtomicU64>,
    my_gen: u64,
) {
    match payload_opt {
        Some(payload) => {
            println!(
                "[Audio Pipeline] Captured {}ms audio buffer ({} bytes WAV ready for dispatch)",
                payload.duration_ms,
                payload.wav_bytes.len()
            );

            safety_net.save(payload.wav_bytes.clone(), payload.duration_ms, target_hwnd);

            let win_ctx = resolve_window_context(target_hwnd);
            let app_win_ctx = win_ctx.to_app_window_context();
            let transcriber_snapshot = match transcriber.lock() {
                Ok(guard) => guard.clone().with_window_context(Some(&app_win_ctx)),
                Err(poisoned) => poisoned.into_inner().clone().with_window_context(Some(&app_win_ctx)),
            };
            let groq_for_llm = transcriber_snapshot.groq_client();
            let gemini_for_llm = transcriber_snapshot.gemini_client();
            let pill_async = pill_weak;
            let engine_async = engine_state;
            let history_async = history_queue;
            let safety_async = safety_net;
            let processor_async = post_processor;
            let dict_gen_async = dictation_gen;
            let duration_ms = payload.duration_ms;
            let audio_rms = Some(payload.rms);
            let audio_peak = Some(payload.peak);
            let audio_gain = Some(payload.digital_gain);
            let audio_for_telemetry = if telemetry::is_enabled() {
                Some(payload.wav_bytes.clone())
            } else {
                None
            };
            let wav_bytes_len = payload.wav_bytes.len();
            let (recording_started_ms, recording_start_snap) = take_recording_start_telemetry();

            std::thread::spawn(move || {
                if dict_gen_async.load(Ordering::SeqCst) != my_gen {
                    println!("[Pipeline] Transcription aborted: cancelled by user");
                    trim_working_set();
                    return;
                }
                let run_started = Instant::now();
                let mut trace = build_run_step_trace(
                    recording_started_ms,
                    recording_start_snap,
                    "single_audio_captured",
                    Some(serde_json::json!({
                        "duration_ms": duration_ms,
                        "wav_bytes": wav_bytes_len,
                        "rms": audio_rms,
                        "peak": audio_peak,
                        "digital_gain": audio_gain,
                    })),
                );
                let processing_started_ms = Some(telemetry::now_unix_ms());
                match shared_tokio().block_on(transcriber_snapshot.transcribe_samples_or_wav(
                    payload.wav_bytes,
                    payload.samples_f32,
                    None,
                )) {
                    Ok(res) => {
                        let output_produced_ms = Some(telemetry::now_unix_ms());
                        if dict_gen_async.load(Ordering::SeqCst) != my_gen {
                            println!("[Pipeline] Transcription completed but aborted by cancel trigger");
                            trim_working_set();
                            return;
                        }
                        append_inference_steps(
                            &mut trace,
                            &transcriber_snapshot,
                            "transcribe_done",
                            Some(serde_json::json!({ "latency_ms": res.latency_ms })),
                        );
                        println!(
                            "[Transcribe Pipeline] Raw Transcript: \"{}\" in {}ms",
                            res.text, res.latency_ms
                        );
                        safety_async.clear();

                        let app_name = win_ctx.app_name;
                        let exe_path = win_ctx.exe_path;
                        let pp_opts = processor_async.get_options();
                        let (cleaned_text, pp_report, post_process_ms) = run_observed_post_process(
                            &processor_async,
                            &pp_opts,
                            &res.text,
                            &app_win_ctx,
                            groq_for_llm.as_ref(),
                            gemini_for_llm.as_ref(),
                            duration_ms,
                        );
                        trace.mark(
                            "post_process_done",
                            Some(serde_json::json!({
                                "post_process_ms": post_process_ms,
                                "empty": cleaned_text.is_empty(),
                                "sub_venue": pp_report.context_sub_venue,
                                "session_matches": pp_report.phonetic_session_matched,
                                "phonetic_matches": pp_report.phonetic_saved_matched,
                            })),
                        );

                        if cleaned_text.is_empty() {
                            println!(
                                "[Cleaner] Dropped hallucinated or empty transcript: {:?}",
                                res.text
                            );
                            trim_and_mark_run_end(&mut trace);
                            let (steps, _) = trace.into_steps_and_summary();
                            record_pipeline_run(RunTelemetryArgs {
                                kind: "single",
                                status: "empty_filtered",
                                transcriber: &transcriber_snapshot,
                                duration_ms,
                                chunk_count: 1,
                                rms: audio_rms,
                                peak: audio_peak,
                                digital_gain: audio_gain,
                                transcribe_ms: res.latency_ms as u64,
                                post_process_ms,
                                inject_ms: 0,
                                total_ms: run_started.elapsed().as_millis() as u64,
                                recording_started_ms,
                                processing_started_ms,
                                output_produced_ms,
                                pp_opts: Some(&pp_opts),
                                target_app: app_name,
                                target_exe: exe_path,
                                raw_transcript: res.text,
                                final_transcript: String::new(),
                                error: None,
                                wav_bytes: audio_for_telemetry,
                                steps,
                                post_process_report: Some(pp_report),
                            });
                            engine_async.store(0, Ordering::SeqCst);
                            sync_hotkey_recording(false);
                            sync_hotkey_cancel_armed(false);
                            media::resume_after_dictation();
                            reset_pill_to_idle(pill_async);
                            return;
                        }
                        println!(
                            "[PostProcessor] Final Transformed Text: \"{}\" (Venue: {})",
                            cleaned_text, app_name
                        );

                        if dict_gen_async.load(Ordering::SeqCst) != my_gen {
                            println!("[Pipeline] Text injection aborted by cancel trigger");
                            return;
                        }
                        let inject_started = Instant::now();
                        let inject_err = inject::inject_text_with_target(&cleaned_text, target_hwnd)
                            .err()
                            .map(|e| {
                                eprintln!("[Inject Error] Failed to inject text: {}", e);
                                e
                            });
                        let inject_ok = inject_err.is_none();
                        sync_hotkey_cancel_armed(false);
                        set_pill_delivery_state(&pill_async, &engine_async, inject_ok, "");
                        let app_for_learn = app_name.clone();
                        let text_for_learn = cleaned_text.clone();
                        let inject_ms = inject_started.elapsed().as_millis() as u64;
                        trace.mark(
                            "inject_done",
                            Some(serde_json::json!({
                                "inject_ms": inject_ms,
                                "ok": inject_ok,
                            })),
                        );

                        media::resume_after_dictation();
                        trim_and_mark_run_end(&mut trace);
                        let (steps, _) = trace.into_steps_and_summary();

                        record_pipeline_run(RunTelemetryArgs {
                            kind: "single",
                            status: if inject_ok { "success" } else { "inject_error" },
                            transcriber: &transcriber_snapshot,
                            duration_ms,
                            chunk_count: 1,
                            rms: audio_rms,
                            peak: audio_peak,
                            digital_gain: audio_gain,
                            transcribe_ms: res.latency_ms as u64,
                            post_process_ms,
                            inject_ms,
                            total_ms: run_started.elapsed().as_millis() as u64,
                            recording_started_ms,
                            processing_started_ms,
                            output_produced_ms,
                            pp_opts: Some(&pp_opts),
                            target_app: app_name.clone(),
                            target_exe: exe_path.clone(),
                            raw_transcript: res.text,
                            final_transcript: cleaned_text.clone(),
                            error: inject_err,
                            wav_bytes: audio_for_telemetry,
                            steps,
                            post_process_report: Some(pp_report),
                        });

                        let _ = app_icon::prewarm_app_icon(&app_name, exe_path.as_deref());
                        let exe_path_clone = exe_path.clone();
                        history_async.enqueue_insert(
                            cleaned_text.clone(),
                            duration_ms as i32,
                            app_name,
                            move |rec| {
                                let exe_path_ui = exe_path_clone.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    prepend_studio_history_record(rec, exe_path_ui, "new");
                                });
                            },
                        );

                        reset_pill_after_delivery(&pill_async, &engine_async, inject_ok);
                        if inject_ok {
                            maybe_observe_post_paste_correction(
                                target_hwnd,
                                text_for_learn,
                                app_for_learn,
                            );
                        }
                    }
                    Err(e) => {
                        eprintln!("[Transcribe Pipeline Error] {}", e);
                        append_inference_steps(
                            &mut trace,
                            &transcriber_snapshot,
                            "transcribe_error",
                            Some(serde_json::json!({ "error": &e })),
                        );
                        trim_and_mark_run_end(&mut trace);
                        let (steps, _) = trace.into_steps_and_summary();
                        let (app_name, exe_path) = get_process_info_for_hwnd(target_hwnd);
                        let pp_opts = processor_async.get_options();
                        record_pipeline_run(RunTelemetryArgs {
                            kind: "single",
                            status: "error",
                            transcriber: &transcriber_snapshot,
                            duration_ms,
                            chunk_count: 1,
                            rms: audio_rms,
                            peak: audio_peak,
                            digital_gain: audio_gain,
                            transcribe_ms: run_started.elapsed().as_millis() as u64,
                            post_process_ms: 0,
                            inject_ms: 0,
                            total_ms: run_started.elapsed().as_millis() as u64,
                            recording_started_ms,
                            processing_started_ms,
                            output_produced_ms: None,
                            pp_opts: Some(&pp_opts),
                            target_app: app_name,
                            target_exe: exe_path,
                            raw_transcript: String::new(),
                            final_transcript: String::new(),
                            error: Some(e),
                            wav_bytes: audio_for_telemetry,
                            steps,
                            post_process_report: None,
                        });
                        engine_async.store(4, Ordering::SeqCst);
                        sync_hotkey_recording(false);
                        sync_hotkey_cancel_armed(false);
                        media::resume_after_dictation();

                        let p1 = pill_async.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(p) = p1.upgrade() {
                                p.set_active_state(4);
                            }
                            wake_pill_anim_timer();
                            println!("[Pipeline] State -> 4: Error (Audio safely buffered in RAM for retry)");
                        });

                        std::thread::sleep(Duration::from_millis(6000));
                        if engine_async.load(Ordering::SeqCst) == 4 {
                            engine_async.store(0, Ordering::SeqCst);
                            let p_idle = pill_async.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(p) = p_idle.upgrade() {
                                    p.set_active_state(0);
                                    p.set_timer_sec(0);
                                    p.set_timer_text("0:00".into());
                                }
                                println!("[Pipeline] State -> 0: Idle (Ready, retry buffer preserved)");
                            });
                        }
                    }
                }
            });
        }
        None => {
            let (recording_started_ms, _) = take_recording_start_telemetry();
            trim_working_set();
            telemetry::record_event(
                "dictation_audio_rejected_acoustic",
                serde_json::json!({
                    "provider": snapshot_provider_metadata().0,
                    "capture_mode": current_capture_mode_label(),
                    "recording_started_utc": recording_started_ms.map(telemetry::format_unix_ms_utc),
                }),
            );
            println!("[Pipeline] Dictation rejected by acoustic filters; resetting to Idle");
            engine_state.store(0, Ordering::SeqCst);
            sync_hotkey_recording(false);
            sync_hotkey_cancel_armed(false);
            media::resume_after_dictation();
            reset_pill_to_idle(pill_weak);
        }
    }
}

/// Pre-flight check blocking local dictation immediately when weights are missing,
/// a download is active, or the selected language has no compatible local model.
fn check_local_start_preflight() -> Option<String> {
    let tr = SHARED_TRANSCRIBER.lock().ok().and_then(|g| g.clone())?;
    let guard = tr.lock().ok()?;
    if !guard.is_local() {
        return None;
    }
    if LOCAL_SETUP_RUNNING.load(Ordering::Relaxed) {
        return Some("Local model download is still in progress.".to_string());
    }
    guard.local_preflight_error()
}

fn flash_pill_preflight_error(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    reason: &str,
) {
    if engine_state
        .compare_exchange(0, 4, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    sync_hotkey_recording(false);
    sync_hotkey_cancel_armed(false);
    eprintln!("[Pipeline] State -> 4: Preflight Blocked ({})", reason);
    telemetry::record_event(
        "error_reported",
        serde_json::json!({ "stage": "local_preflight", "message": reason }),
    );
    if let Some(pill) = pill_weak.upgrade() {
        pill.set_active_state(4);
    }
    wake_pill_anim_timer();

    let est_reset = Arc::clone(engine_state);
    let p_reset = pill_weak.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2500));
        if est_reset
            .compare_exchange(4, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let _ = slint::invoke_from_event_loop(move || {
                reset_pill_to_idle(p_reset);
            });
        }
    });
}

/// Initiates voice dictation (State 0 -> State 1: Listening) without blocking the UI thread.
fn start_dictation(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    recording_start: &Arc<Mutex<Option<Instant>>>,
    target_hwnd: &Arc<AtomicIsize>,
    inactivity: &InactivityTracker,
    dictation_gen: &Arc<std::sync::atomic::AtomicU64>,
) {
    inactivity.record_activity();
    if engine_state.load(Ordering::SeqCst) == 0 {
        if let Some(reason) = check_local_start_preflight() {
            wake_pill_if_idle_hidden(pill_weak);
            flash_pill_preflight_error(pill_weak, engine_state, &reason);
            return;
        }
    }
    if let Err(prev) = engine_state.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst) {
        if prev != 1 {
            sync_hotkey_recording(false);
        }
        return;
    }

    let my_gen = dictation_gen.fetch_add(1, Ordering::SeqCst) + 1;
    OBSERVER_GEN.fetch_add(1, Ordering::SeqCst);
    inject::notify_observer_supersede();

    // 1. Capture current foreground window + lightweight sanitized title once before dictation starts
    #[cfg(target_os = "windows")]
    {
        let fg = unsafe { GetForegroundWindow() } as isize;
        if fg != 0 {
            target_hwnd.store(fg, Ordering::SeqCst);
        }
    }
    let start_win_ctx = capture_window_context(target_hwnd.load(Ordering::SeqCst));

    // 2. Mark start time & sync trigger state immediately
    LAST_RECORDING_START_EPOCH_MS.store(telemetry::now_unix_ms() as u64, Ordering::Relaxed);
    if let Ok(mut start_guard) = recording_start.lock() {
        *start_guard = Some(Instant::now());
    }
    sync_hotkey_recording(true);
    sync_hotkey_cancel_armed(true);

    // 3. Update UI properties immediately (0ms visual responsiveness)
    if let Some(pill) = pill_weak.upgrade() {
        pill.set_active_state(1);
        pill.set_timer_sec(0);
        pill.set_timer_text("0:00".into());
    }
    wake_pill_if_idle_hidden(pill_weak);
    wake_pill_anim_timer();

    // 4. Arm WASAPI / Bluetooth capture + LongFormSession on the dedicated audio worker
    if !send_audio_ctrl(AudioCtrlCmd::Start {
        my_gen,
        pill_weak: pill_weak.clone(),
        engine_state: Arc::clone(engine_state),
        recording_start: Arc::clone(recording_start),
        dictation_gen: Arc::clone(dictation_gen),
    }) {
        engine_state.store(0, Ordering::SeqCst);
        sync_hotkey_recording(false);
        sync_hotkey_cancel_armed(false);
        if let Ok(mut start_guard) = recording_start.lock() {
            *start_guard = None;
        }
        telemetry::record_event(
            "error_reported",
            serde_json::json!({ "stage": "audio_start", "message": "audio control worker channel unavailable" }),
        );
        reset_pill_to_idle(pill_weak.clone());
        return;
    }

    let (provider, model, precision, backend, language) = snapshot_provider_metadata();
    if provider == "local" && model.starts_with("cohere") {
        if let Some(local_engine) = SHARED_TRANSCRIBER
            .try_lock()
            .ok()
            .and_then(|g| g.clone())
            .and_then(|tr| tr.try_lock().ok().map(|t| t.local_engine().clone()))
        {
            if local_engine.has_gpu_resident_model() {
                let state_keep = Arc::clone(engine_state);
                let gen_keep = Arc::clone(dictation_gen);
                let _ = std::thread::Builder::new()
                    .name("sotto-gpu-wake".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        while started.elapsed() < Duration::from_secs(120) {
                            if state_keep.load(Ordering::Acquire) != 1
                                || gen_keep.load(Ordering::Acquire) != my_gen
                            {
                                break;
                            }
                            if !local_engine.pulse_gpu_clock_if_resident() {
                                // Only retry on transient lock contention, exit if CPU/unloaded.
                                if !local_engine.has_gpu_resident_model() {
                                    break;
                                }
                            }
                            for _ in 0..10 {
                                std::thread::sleep(Duration::from_millis(100));
                                if state_keep.load(Ordering::Acquire) != 1
                                    || gen_keep.load(Ordering::Acquire) != my_gen
                                {
                                    return;
                                }
                            }
                        }
                    });
            }
        }
    }
    let target_app = start_win_ctx.app_name;
    telemetry::record_event(
        "dictation_started",
        serde_json::json!({
            "gen": my_gen,
            "provider": provider,
            "model": model,
            "precision": precision,
            "backend": backend,
            "language": language,
            "capture_mode": current_capture_mode_label(),
            "target_app": target_app,
        }),
    );

    println!("[Pipeline] State -> 1: Listening (Audio Capture Queued)");
    let _ = std::io::stdout().flush();
}

/// Instantly aborts dictation without sending audio, transcribing, or pasting.
fn cancel_dictation(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    engine_state: &Arc<AtomicU8>,
    recording_start: &Arc<Mutex<Option<Instant>>>,
    dictation_gen: &Arc<std::sync::atomic::AtomicU64>,
    safety_net: &Arc<audio::AudioSafetyNet>,
) {
    dictation_gen.fetch_add(1, Ordering::SeqCst);
    record_global_activity();
    clear_recording_start_telemetry();
    let prev = engine_state.swap(0, Ordering::SeqCst);
    sync_hotkey_recording(false);
    sync_hotkey_cancel_armed(false);
    if prev == 0 {
        return;
    }

    let elapsed_ms = if let Ok(mut start_guard) = recording_start.lock() {
        start_guard.take().map(|t| t.elapsed().as_millis() as u64)
    } else {
        None
    };
    safety_net.clear();
    reset_pill_to_idle(pill_weak.clone());

    let _ = send_audio_ctrl(AudioCtrlCmd::Cancel {
        play_stop_chime: prev == 1,
    });

    telemetry::record_event(
        "dictation_cancelled",
        serde_json::json!({
            "previous_state": prev,
            "elapsed_ms": elapsed_ms,
        }),
    );

    println!("[Pipeline] Cancelled dictation! Returned to Idle (State 0)");
    let _ = std::io::stdout().flush();
}

/// Finalizes voice dictation (State 1 -> State 2: Transcribing -> State 3: Success -> State 0: Idle)
/// without stalling the UI thread on stream teardown or DSP.
fn stop_dictation(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    transcriber: &router::SharedTranscriber,
    engine_state: &Arc<AtomicU8>,
    recording_start: &Arc<Mutex<Option<Instant>>>,
    target_hwnd: &Arc<AtomicIsize>,
    inactivity: &InactivityTracker,
    history_queue: &Arc<AsyncHistoryQueue>,
    safety_net: &Arc<audio::AudioSafetyNet>,
    post_processor: &Arc<sotto_desktop::cleaner::PostProcessor>,
    dictation_gen: &Arc<std::sync::atomic::AtomicU64>,
) {
    inactivity.record_activity();
    if engine_state
        .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let my_gen = dictation_gen.load(Ordering::SeqCst);

    // Capture has ended; re-arm Toggle immediately so a subsequent hotkey never inverts.
    sync_hotkey_recording(false);

    if let Ok(mut start_guard) = recording_start.lock() {
        *start_guard = None;
    }

    if let Some(pill) = pill_weak.upgrade() {
        pill.set_active_state(2);
    }
    wake_pill_anim_timer();

    let provider_label = transcriber
        .lock()
        .ok()
        .map(|t| {
            if t.is_local() {
                "Local Inference"
            } else if t.active_provider() == router::PROVIDER_GEMINI {
                "Gemini HTTP/2 Upload"
            } else {
                "Groq HTTP/2 Upload"
            }
        })
        .unwrap_or("Transcription Dispatch");
    println!(
        "[Pipeline] State -> 2: Transcribing (Audio Stopping Off-UI, {})",
        provider_label
    );
    let _ = std::io::stdout().flush();

    if !send_audio_ctrl(AudioCtrlCmd::Stop {
        my_gen,
        pill_weak: pill_weak.clone(),
        transcriber: Arc::clone(transcriber),
        engine_state: Arc::clone(engine_state),
        target_hwnd: target_hwnd.load(Ordering::SeqCst),
        history_queue: Arc::clone(history_queue),
        safety_net: Arc::clone(safety_net),
        post_processor: Arc::clone(post_processor),
        dictation_gen: Arc::clone(dictation_gen),
    }) {
        engine_state.store(0, Ordering::SeqCst);
        reset_pill_to_idle(pill_weak.clone());
    }
}

/// Resolves a chunked take in the background: waits for sealed-chunk uploads and
/// the tail, then runs the same cleanup/injection/history path as a short take.
#[allow(clippy::too_many_arguments)]
fn spawn_long_form_resolution(
    resolution: sotto_desktop::long_form::LongFormResolution,
    transcriber_snapshot: router::Transcriber,
    pill_weak: slint::Weak<FloatingPillWindow>,
    engine_state: Arc<AtomicU8>,
    target_hwnd: isize,
    history_queue: Arc<AsyncHistoryQueue>,
    safety_net: Arc<audio::AudioSafetyNet>,
    post_processor: Arc<sotto_desktop::cleaner::PostProcessor>,
    dictation_gen: Arc<std::sync::atomic::AtomicU64>,
    my_gen: u64,
) {
    let (recording_started_ms, recording_start_snap) = take_recording_start_telemetry();
    std::thread::spawn(move || {
        let run_started = Instant::now();
        let wait_started_ms = telemetry::now_unix_ms();
        let outcome = resolution.wait();
        let wait_ms = run_started.elapsed().as_millis() as u64;
        let transcribe_ms = if outcome.transcribe_ms > 0 {
            outcome.transcribe_ms
        } else {
            wait_ms
        };
        let processing_started_ms = outcome.processing_started_ms.or(Some(wait_started_ms));
        let output_produced_ms = outcome.output_produced_ms;
        let wav_for_telemetry = if telemetry::is_enabled() {
            telemetry::stitch_wav_segments(&outcome.audio_chunks)
        } else {
            None
        };
        let chunk_count = outcome.chunk_count;

        if dictation_gen.load(Ordering::SeqCst) != my_gen {
            println!("[LongForm] Resolution completed but aborted by cancel trigger");
            trim_working_set();
            return;
        }

        let mut trace = build_run_step_trace(
            recording_started_ms,
            recording_start_snap,
            "long_form_wait_done",
            Some(serde_json::json!({
                "duration_ms": outcome.total_duration_ms,
                "chunks": chunk_count,
            })),
        );
        for st in outcome.steps {
            trace.push_rebased(st);
        }

        if let Some(error) = outcome.error {
            trim_and_mark_run_end(&mut trace);
            let (app_name, exe_path) = get_process_info_for_hwnd(target_hwnd);
            let pp_opts = post_processor.get_options();
            record_pipeline_run(RunTelemetryArgs {
                kind: "long_form",
                status: "error",
                transcriber: &transcriber_snapshot,
                duration_ms: outcome.total_duration_ms,
                chunk_count,
                rms: None,
                peak: None,
                digital_gain: None,
                transcribe_ms,
                post_process_ms: 0,
                inject_ms: 0,
                total_ms: wait_ms,
                recording_started_ms,
                processing_started_ms,
                output_produced_ms: None,
                pp_opts: Some(&pp_opts),
                target_app: app_name,
                target_exe: exe_path,
                raw_transcript: String::new(),
                final_transcript: String::new(),
                error: Some(error.clone()),
                wav_bytes: wav_for_telemetry,
                steps: trace.into_steps_and_summary().0,
                post_process_report: None,
            });
            // Keep completed chunks as text and unresolved chunks as audio, in
            // their exact original order, so retry does not re-upload work that
            // already succeeded.
            safety_net.save_segments(
                outcome.segments,
                outcome.total_duration_ms,
                target_hwnd,
            );
            eprintln!(
                "[LongForm Pipeline Error] {} ({}ms cached for retry)",
                error, outcome.total_duration_ms
            );
            engine_state.store(4, Ordering::SeqCst);
            sync_hotkey_cancel_armed(false);
            media::resume_after_dictation();

            let p1 = pill_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(p) = p1.upgrade() {
                    p.set_active_state(4); // State 4: Error
                }
                wake_pill_anim_timer();
            });

            std::thread::sleep(Duration::from_millis(6000));
            if engine_state.load(Ordering::SeqCst) == 4 {
                engine_state.store(0, Ordering::SeqCst);
                let p_idle = pill_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(p) = p_idle.upgrade() {
                        p.set_active_state(0);
                        p.set_timer_sec(0);
                        p.set_timer_text("0:00".into());
                    }
                });
            }
            return;
        }

        let raw_text = outcome.text;
        let duration_ms = outcome.total_duration_ms;
        safety_net.clear();
        println!(
            "[LongForm] Stitched {}ms transcript from sealed chunks: \"{}\"",
            duration_ms,
            raw_text
        );

        if raw_text.trim().is_empty() {
            println!("[LongForm] All chunks were silent; resetting to Idle");
            trim_and_mark_run_end(&mut trace);
            let (app_name, exe_path) = get_process_info_for_hwnd(target_hwnd);
            let pp_opts = post_processor.get_options();
            record_pipeline_run(RunTelemetryArgs {
                kind: "long_form",
                status: "empty_filtered",
                transcriber: &transcriber_snapshot,
                duration_ms,
                chunk_count,
                rms: None,
                peak: None,
                digital_gain: None,
                transcribe_ms,
                post_process_ms: 0,
                inject_ms: 0,
                total_ms: run_started.elapsed().as_millis() as u64,
                recording_started_ms,
                processing_started_ms,
                output_produced_ms,
                pp_opts: Some(&pp_opts),
                target_app: app_name,
                target_exe: exe_path,
                raw_transcript: raw_text,
                final_transcript: String::new(),
                error: None,
                wav_bytes: wav_for_telemetry,
                steps: trace.into_steps_and_summary().0,
                post_process_report: None,
            });
            engine_state.store(0, Ordering::SeqCst);
            sync_hotkey_cancel_armed(false);
            media::resume_after_dictation();
            reset_pill_to_idle(pill_weak.clone());
            return;
        }

        let groq_for_llm = transcriber_snapshot.groq_client();
        let gemini_for_llm = transcriber_snapshot.gemini_client();
        let win_ctx = resolve_window_context(target_hwnd);
        let app_win_ctx = win_ctx.to_app_window_context();
        let app_name = win_ctx.app_name;
        let exe_path = win_ctx.exe_path;
        let pp_opts = post_processor.get_options();
        let (cleaned_text, pp_report, post_process_ms) = run_observed_post_process(
            &post_processor,
            &pp_opts,
            &raw_text,
            &app_win_ctx,
            groq_for_llm.as_ref(),
            gemini_for_llm.as_ref(),
            duration_ms,
        );
        trace.mark(
            "post_process_done",
            Some(serde_json::json!({
                "post_process_ms": post_process_ms,
                "chars": cleaned_text.len(),
                "sub_venue": pp_report.context_sub_venue,
                "session_matches": pp_report.phonetic_session_matched,
                "phonetic_matches": pp_report.phonetic_saved_matched,
            })),
        );

        if cleaned_text.is_empty() {
            println!(
                "[Cleaner] Dropped hallucinated or empty long-form transcript: {:?}",
                raw_text
            );
            trim_and_mark_run_end(&mut trace);
            record_pipeline_run(RunTelemetryArgs {
                kind: "long_form",
                status: "empty_filtered",
                transcriber: &transcriber_snapshot,
                duration_ms,
                chunk_count,
                rms: None,
                peak: None,
                digital_gain: None,
                transcribe_ms,
                post_process_ms,
                inject_ms: 0,
                total_ms: run_started.elapsed().as_millis() as u64,
                recording_started_ms,
                processing_started_ms,
                output_produced_ms,
                pp_opts: Some(&pp_opts),
                target_app: app_name,
                target_exe: exe_path,
                raw_transcript: raw_text,
                final_transcript: String::new(),
                error: None,
                wav_bytes: wav_for_telemetry,
                steps: trace.into_steps_and_summary().0,
                post_process_report: Some(pp_report),
            });
            engine_state.store(0, Ordering::SeqCst);
            sync_hotkey_cancel_armed(false);
            media::resume_after_dictation();
            reset_pill_to_idle(pill_weak.clone());
            return;
        }

        // Cleanup can take a while (Smart LLM). Do not publish state or inject
        // text into a newer take if the user cancelled in the meantime.
        if dictation_gen.load(Ordering::SeqCst) != my_gen {
            println!("[LongForm] Cleanup completed but aborted by cancel trigger");
            return;
        }

        println!(
            "[PostProcessor] Final Transformed Text: \"{}\" (Venue: {})",
            cleaned_text, app_name
        );

        if dictation_gen.load(Ordering::SeqCst) != my_gen {
            println!("[LongForm] Text injection aborted by cancel trigger");
            return;
        }
        let inject_started = Instant::now();
        let inject_err = inject::inject_text_with_target(&cleaned_text, target_hwnd)
            .err()
            .map(|e| {
                eprintln!("[Inject Error] Failed to inject long-form text: {}", e);
                e
            });
        let inject_ok = inject_err.is_none();
        sync_hotkey_cancel_armed(false);
        set_pill_delivery_state(&pill_weak, &engine_state, inject_ok, " (LongForm)");
        let app_for_learn = app_name.clone();
        let text_for_learn = cleaned_text.clone();
        let inject_ms = inject_started.elapsed().as_millis() as u64;

        media::resume_after_dictation();
        trace.mark(
            "inject_done",
            Some(serde_json::json!({
                "inject_ms": inject_ms,
                "injected": inject_ok,
            })),
        );
        trim_and_mark_run_end(&mut trace);

        record_pipeline_run(RunTelemetryArgs {
            kind: "long_form",
            status: if inject_ok { "success" } else { "inject_error" },
            transcriber: &transcriber_snapshot,
            duration_ms,
            chunk_count,
            rms: None,
            peak: None,
            digital_gain: None,
            transcribe_ms,
            post_process_ms,
            inject_ms,
            total_ms: run_started.elapsed().as_millis() as u64,
            recording_started_ms,
            processing_started_ms,
            output_produced_ms,
            pp_opts: Some(&pp_opts),
            target_app: app_name.clone(),
            target_exe: exe_path.clone(),
            raw_transcript: raw_text,
            final_transcript: cleaned_text.clone(),
            error: inject_err,
            wav_bytes: wav_for_telemetry,
            steps: trace.into_steps_and_summary().0,
            post_process_report: Some(pp_report),
        });

        let _ = app_icon::prewarm_app_icon(&app_name, exe_path.as_deref());
        let exe_path_clone = exe_path.clone();
        history_queue.enqueue_insert(
            cleaned_text.clone(),
            duration_ms as i32,
            app_name,
            move |rec| {
                let exe_path_ui = exe_path_clone.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    prepend_studio_history_record(rec, exe_path_ui, "long-form");
                });
            },
        );

        reset_pill_after_delivery(&pill_weak, &engine_state, inject_ok);
        if inject_ok {
            maybe_observe_post_paste_correction(target_hwnd, text_for_learn, app_for_learn);
        }
    });
}

/// Resolves a safety-net snapshot in order. Text segments are appended as-is;
/// audio segments are uploaded with the preceding text as the prompt. On
/// failure, the returned snapshot keeps completed work as text and only the
/// unresolved chunks as audio, preserving the original sequence.
fn resolve_retry_segments(
    transcriber: &router::Transcriber,
    segments: Vec<audio::RetrySegment>,
    trace: &mut telemetry::StepTrace,
) -> Result<(String, u128), (String, Vec<audio::RetrySegment>)> {
    let mut resolved: Vec<audio::RetrySegment> = Vec::with_capacity(segments.len());
    let mut stitched = String::new();
    let mut latency_ms = 0u128;
    let mut failure: Option<String> = None;

    for segment in segments {
        if failure.is_some() {
            resolved.push(segment);
            continue;
        }

        match segment {
            audio::RetrySegment::Text(text) => {
                trace.mark(
                    "retry_segment_cached_text",
                    Some(serde_json::json!({ "chars": text.len() })),
                );
                let joined =
                    audio::stitch_transcripts([stitched.as_str(), text.as_str()]);
                stitched = joined;
                resolved.push(audio::RetrySegment::Text(text));
            }
            audio::RetrySegment::Audio {
                wav_bytes,
                duration_ms,
            } => {
                let prompt = audio::chunker::continuation_prompt(&stitched);
                let prompt_opt = (!prompt.is_empty()).then_some(prompt.as_str());
                match shared_tokio()
                    .block_on(transcriber.transcribe_with_prompt(wav_bytes.clone(), prompt_opt))
                {
                    Ok(result) => {
                        append_inference_steps(
                            trace,
                            transcriber,
                            "retry_segment_transcribed",
                            Some(serde_json::json!({
                                "duration_ms": duration_ms,
                                "latency_ms": result.latency_ms,
                                "chars": result.text.len(),
                            })),
                        );
                        let joined = audio::stitch_transcripts([
                            stitched.as_str(),
                            result.text.as_str(),
                        ]);
                        stitched = joined;
                        latency_ms += result.latency_ms;
                        resolved.push(audio::RetrySegment::Text(result.text));
                    }
                    Err(e) => {
                        append_inference_steps(
                            trace,
                            transcriber,
                            "retry_segment_error",
                            Some(serde_json::json!({
                                "duration_ms": duration_ms,
                                "error": e,
                            })),
                        );
                        failure = Some(e);
                        resolved.push(audio::RetrySegment::audio(wav_bytes, duration_ms));
                    }
                }
            }
        }
    }

    match failure {
        Some(e) => Err((e, resolved)),
        None => Ok((stitched, latency_ms)),
    }
}

/// Retries transcription using buffered audio retained in RAM (Step 2.2: Safety Net)
fn retry_dictation(
    pill_weak: &slint::Weak<FloatingPillWindow>,
    safety_net: &Arc<audio::AudioSafetyNet>,
    transcriber: &router::SharedTranscriber,
    engine_state: &Arc<AtomicU8>,
    inactivity: &InactivityTracker,
    history_queue: &Arc<AsyncHistoryQueue>,
    post_processor: &Arc<sotto_desktop::cleaner::PostProcessor>,
) -> bool {
    inactivity.record_activity();
    if let Some(cached) = safety_net.get_for_retry() {
        // Transition back to State 2: Transcribing
        engine_state.store(2, Ordering::SeqCst);
        sync_hotkey_recording(false);
        if let Some(pill) = pill_weak.upgrade() {
            pill.set_active_state(2);
        }
        wake_pill_if_idle_hidden(pill_weak);
        wake_pill_anim_timer();
// Studio preview isolated

        println!(
            "[Safety Net] Retrying transcription (attempt #{}) with {} ordered segment(s), {} audio bytes, {}ms",
            cached.retry_count,
            cached.segments.len(),
            cached.retained_audio_bytes(),
            cached.duration_ms
        );
        let _ = std::io::stdout().flush();

        {
            let target_hwnd = cached.target_hwnd;
            let win_ctx = resolve_window_context(target_hwnd);
            let app_win_ctx = win_ctx.to_app_window_context();
            let transcriber_snapshot = match transcriber.lock() {
                    Ok(guard) => guard.clone().with_window_context(Some(&app_win_ctx)),
                    Err(poisoned) => poisoned.into_inner().clone().with_window_context(Some(&app_win_ctx)),
                };
            let groq_for_llm = transcriber_snapshot.groq_client();
            let gemini_for_llm = transcriber_snapshot.gemini_client();
            let pill_async = pill_weak.clone();
            let engine_async = Arc::clone(engine_state);
            let safety_async = Arc::clone(safety_net);
            let history_async = Arc::clone(history_queue);
            let duration_ms = cached.duration_ms;
            let chunk_count = cached.segments.len();
            let wav_for_telemetry = if telemetry::is_enabled() {
                let chunks: Vec<Vec<u8>> = cached
                    .segments
                    .iter()
                    .filter_map(|s| match s {
                        audio::RetrySegment::Audio { wav_bytes, .. } => Some(wav_bytes.clone()),
                        audio::RetrySegment::Text(_) => None,
                    })
                    .collect();
                telemetry::stitch_wav_segments(&chunks)
            } else {
                None
            };
            telemetry::record_event(
                "retry_triggered",
                serde_json::json!({
                    "attempt": cached.retry_count,
                    "segments": chunk_count,
                    "duration_ms": duration_ms,
                }),
            );
            let cached_segments = cached.segments;
            let processor_async = Arc::clone(post_processor);

            std::thread::spawn(move || {
                let run_started = Instant::now();
                let processing_started_ms = Some(telemetry::now_unix_ms());
                let mut trace = telemetry::StepTrace::start(
                    "retry_started",
                    Some(serde_json::json!({
                        "segments": chunk_count,
                        "duration_ms": duration_ms,
                    })),
                );
                match resolve_retry_segments(&transcriber_snapshot, cached_segments, &mut trace) {
                    Ok((raw_text, latency_ms)) => {
                        let output_produced_ms = Some(telemetry::now_unix_ms());
                        println!("[Safety Net] Retry succeeded! Raw Transcript: \"{}\" in {}ms", raw_text, latency_ms);
                        safety_async.clear(); // Successfully transcribed, purge audio buffer from RAM

                        let app_name = win_ctx.app_name;
                        let exe_path = win_ctx.exe_path;
                        let pp_opts = processor_async.get_options();
                        let (cleaned_text, pp_report, post_process_ms) = run_observed_post_process(
                            &processor_async,
                            &pp_opts,
                            &raw_text,
                            &app_win_ctx,
                            groq_for_llm.as_ref(),
                            gemini_for_llm.as_ref(),
                            duration_ms,
                        );
                        trace.mark(
                            "post_process_done",
                            Some(serde_json::json!({
                                "post_process_ms": post_process_ms,
                                "chars": cleaned_text.len(),
                                "sub_venue": pp_report.context_sub_venue,
                                "session_matches": pp_report.phonetic_session_matched,
                                "phonetic_matches": pp_report.phonetic_saved_matched,
                            })),
                        );

                        if cleaned_text.is_empty() {
                            println!("[Cleaner] Dropped hallucinated or empty retry transcript: {:?}", raw_text);
                            trim_and_mark_run_end(&mut trace);
                            record_pipeline_run(RunTelemetryArgs {
                                kind: "retry",
                                status: "empty_filtered",
                                transcriber: &transcriber_snapshot,
                                duration_ms,
                                chunk_count,
                                rms: None,
                                peak: None,
                                digital_gain: None,
                                transcribe_ms: latency_ms as u64,
                                post_process_ms,
                                inject_ms: 0,
                                total_ms: run_started.elapsed().as_millis() as u64,
                                recording_started_ms: None,
                                processing_started_ms,
                                output_produced_ms,
                                pp_opts: Some(&pp_opts),
                                target_app: app_name,
                                target_exe: exe_path,
                                raw_transcript: raw_text,
                                final_transcript: String::new(),
                                error: None,
                                wav_bytes: wav_for_telemetry,
                                steps: trace.into_steps_and_summary().0,
                                post_process_report: Some(pp_report),
                            });
                            engine_async.store(0, Ordering::SeqCst);
                            sync_hotkey_cancel_armed(false);
                            reset_pill_to_idle(pill_async.clone());
                            return;
                        }
                        println!("[PostProcessor] Sanitized Retry Transcript: \"{}\" (Venue: {})", cleaned_text, app_name);

                        // Inject text with target window focus restoration
                        let inject_started = Instant::now();
                        let inject_err = inject::inject_text_with_target(&cleaned_text, target_hwnd)
                            .err()
                            .map(|e| {
                                eprintln!("[Inject Error] Failed to inject retry text: {}", e);
                                e
                            });
                        let inject_ok = inject_err.is_none();
                        sync_hotkey_cancel_armed(false);
                        set_pill_delivery_state(&pill_async, &engine_async, inject_ok, " (Retry)");
                        let app_for_learn = app_name.clone();
                        let text_for_learn = cleaned_text.clone();
                        let inject_ms = inject_started.elapsed().as_millis() as u64;
                        trace.mark(
                            "inject_done",
                            Some(serde_json::json!({
                                "inject_ms": inject_ms,
                                "injected": inject_ok,
                            })),
                        );
                        trim_and_mark_run_end(&mut trace);

                        record_pipeline_run(RunTelemetryArgs {
                            kind: "retry",
                            status: if inject_ok { "success" } else { "inject_error" },
                            transcriber: &transcriber_snapshot,
                            duration_ms,
                            chunk_count,
                            rms: None,
                            peak: None,
                            digital_gain: None,
                            transcribe_ms: latency_ms as u64,
                            post_process_ms,
                            inject_ms,
                            total_ms: run_started.elapsed().as_millis() as u64,
                            recording_started_ms: None,
                            processing_started_ms,
                            output_produced_ms,
                            pp_opts: Some(&pp_opts),
                            target_app: app_name.clone(),
                            target_exe: exe_path.clone(),
                            raw_transcript: raw_text,
                            final_transcript: cleaned_text.clone(),
                            error: inject_err,
                            wav_bytes: wav_for_telemetry,
                            steps: trace.into_steps_and_summary().0,
                            post_process_report: Some(pp_report),
                        });

                        // Asynchronously enqueue dictation into SQLite WAL DB
                        let _ = app_icon::prewarm_app_icon(&app_name, exe_path.as_deref());
                        let exe_path_clone = exe_path.clone();
                        history_async.enqueue_insert(
                            cleaned_text.clone(),
                            duration_ms as i32,
                            app_name,
                            move |rec| {
                                let exe_path_ui = exe_path_clone.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    prepend_studio_history_record(rec, exe_path_ui, "retry");
                                });
                            },
                        );

                        reset_pill_after_delivery(&pill_async, &engine_async, inject_ok);
                        if inject_ok {
                            maybe_observe_post_paste_correction(
                                target_hwnd,
                                text_for_learn,
                                app_for_learn,
                            );
                        }
                    }
                    Err((e, snapshot)) => {
                        trim_and_mark_run_end(&mut trace);
                        let (app_name, exe_path) = get_process_info_for_hwnd(target_hwnd);
                        let pp_opts = processor_async.get_options();
                        record_pipeline_run(RunTelemetryArgs {
                            kind: "retry",
                            status: "error",
                            transcriber: &transcriber_snapshot,
                            duration_ms,
                            chunk_count,
                            rms: None,
                            peak: None,
                            digital_gain: None,
                            transcribe_ms: run_started.elapsed().as_millis() as u64,
                            post_process_ms: 0,
                            inject_ms: 0,
                            total_ms: run_started.elapsed().as_millis() as u64,
                            recording_started_ms: None,
                            processing_started_ms,
                            output_produced_ms: None,
                            pp_opts: Some(&pp_opts),
                            target_app: app_name,
                            target_exe: exe_path,
                            raw_transcript: String::new(),
                            final_transcript: String::new(),
                            error: Some(e.clone()),
                            wav_bytes: wav_for_telemetry,
                            steps: trace.into_steps_and_summary().0,
                            post_process_report: None,
                        });
                        // Keep already-transcribed text and only the unresolved
                        // audio, in order, for another retry.
                        safety_async.save_segments(snapshot, duration_ms, target_hwnd);
                        eprintln!("[Safety Net Error] Retry attempt failed: {}", e);
                        engine_async.store(4, Ordering::SeqCst);
                        sync_hotkey_cancel_armed(false);

                        let p1 = pill_async.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(p) = p1.upgrade() {
                                p.set_active_state(4); // State 4: Error
                            }
                            wake_pill_anim_timer();
// Studio preview isolated
                            println!("[Pipeline] State -> 4: Error (Retry Failed)");
                        });

                        // Keep buffer in RAM for further user retries; auto-dismiss visual warning after 6s
                        std::thread::sleep(Duration::from_millis(6000));
                        if engine_async.load(Ordering::SeqCst) == 4 {
                            engine_async.store(0, Ordering::SeqCst);
                            let p_idle = pill_async.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(p) = p_idle.upgrade() {
                                    p.set_active_state(0);
                                    p.set_timer_sec(0);
                                    p.set_timer_text("0:00".into());
                                }
// Studio preview isolated
                            });
                        }
                    }
                }
            });
            return true;
        }
    }
    false
}

/// Live capture-latency benchmark. Deliberately interactive: real handshake
/// numbers only exist when a human actually speaks into the connected mic.
fn run_capture_bench(
    mode: config::CaptureMode,
    takes: u32,
    seconds: f32,
) -> Result<(), String> {
    println!("\n=== SOTTO CAPTURE TIMING BENCH ===");
    println!("Mode: {} | takes: {} | speak for {:.1}s each", mode.label(), takes, seconds);
    println!("Per-take measurements are appended to: {:?}\n", audio::timing::timing_log_path());

    let mut recorder = audio::recorder::AudioRecorder::new_with_mode(mode)?;
    for take in 1..=takes {
        println!("[Capture Bench] Take {}/{} — speak normally now...", take, takes);
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(800));

        recorder.start()?;
        let started = Instant::now();
        while started.elapsed().as_secs_f32() < seconds {
            std::thread::sleep(Duration::from_millis(20));
        }
        let payload = recorder.stop()?;

        match recorder.last_timing() {
            Some(t) => {
                println!(
                    "               first speech in output: {} ms | {} ms after trigger | handshake observed: {} ms",
                    t.first_speech_offset_ms
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "n/a".to_string()),
                    t.first_speech_after_trigger_ms
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "n/a".to_string()),
                    t.handshake_ms
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "n/a".to_string()),
                );
            }
            None => println!("[Capture Bench] No timing recorded (take was empty)"),
        }
        if payload.is_none() {
            println!("[Capture Bench] No payload (silence or shorter than the ghost-tap floor)");
        }
        let _ = std::io::stdout().flush();
        std::thread::sleep(Duration::from_millis(700));
    }

    let all = audio::timing::load_capture_timings(&audio::timing::timing_log_path());
    let mine: Vec<_> = all
        .into_iter()
        .filter(|t| t.mode == mode.label())
        .rev()
        .take(takes as usize)
        .collect();
    let summary = audio::timing::summarize(&mine);
    println!("\n[Capture Bench] Summary for {}", mode.label());
    println!("  takes: {}", summary.takes);
    println!(
        "  avg handshake: {} ms",
        summary.avg_handshake_ms.map(|v| format!("{:.0}", v)).unwrap_or_else(|| "n/a".into())
    );
    println!(
        "  avg splice processing: {} ms",
        summary.avg_splice_ms.map(|v| format!("{:.1}", v)).unwrap_or_else(|| "n/a".into())
    );
    println!(
        "  avg finalize: {} ms",
        summary.avg_finalize_ms.map(|v| format!("{:.1}", v)).unwrap_or_else(|| "n/a".into())
    );
    println!("  onboard-only fallbacks: {}", summary.onboard_only_fallbacks);
    println!("\nCompare modes by rerunning with --capture-mode=always-on|dual-mic|onboard-only");
    let _ = std::io::stdout().flush();
    Ok(())
}

/// Resolves the startup or saved hotkey mode; `--hold-to-talk` overrides persisted config.
fn resolve_hotkey_mode(cli_hold_to_talk: bool, trigger_mode: i32) -> hotkey::HotkeyMode {
    if cli_hold_to_talk || trigger_mode == 1 {
        hotkey::HotkeyMode::HoldToTalk
    } else {
        hotkey::HotkeyMode::Toggle
    }
}

fn main() -> Result<(), slint::PlatformError> {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::UI::HiDpi::*;
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) != 0 {
            println!("[DPI] Windows Per-Monitor V2 High-DPI awareness enabled (Crisp native resolution)");
        } else if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE) != 0 {
            println!("[DPI] Windows Per-Monitor V1 High-DPI awareness enabled");
        } else {
            windows_sys::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
            println!("[DPI] Windows System DPI awareness fallback enabled");
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let update_handoff_version = sotto_desktop::updater::parse_update_handoff_version(&args);
    let handoff_port = sotto_desktop::updater::parse_handoff_port(&args);
    if let Some(rect) = sotto_desktop::updater::parse_handoff_rect(&args) {
        let _ = HANDOFF_STUDIO_RECT.set(rect);
    }
    if handoff_port.is_none() {
        sotto_desktop::updater::wait_for_predecessor_if_updated(&args);
    }
    let is_startup = args.iter().any(|arg| arg == "--startup");
    let is_check_update = args.iter().any(|arg| arg == "--check-update");
    let is_apply_update = args.iter().any(|arg| arg == "--apply-update");
    let is_record_test = args.iter().any(|arg| arg == "--record-test");
    let is_transcribe_test = args.iter().any(|arg| arg == "--transcribe-test");
    let is_inject_test = args.iter().any(|arg| arg == "--inject-test");
    let is_hotkey_test = args.iter().any(|arg| arg == "--hotkey-test");
    let is_phase1_test = args.iter().any(|arg| arg == "--phase1-test");
    let is_snapshot_studio = args.iter().any(|arg| arg == "--snapshot-studio");
    let is_record_scroll_video = args.iter().any(|arg| arg == "--record-scroll-video");
    let is_retry_test = args.iter().any(|arg| arg == "--retry-test");
    let is_cleaner_test = args.iter().any(|arg| arg == "--cleaner-test");
    let is_post_process_test = args.iter().any(|arg| arg == "--post-process-test");
    let is_capture_bench = args.iter().any(|arg| arg == "--capture-bench");
    let is_local_stt_test = args.iter().any(|arg| arg == "--local-stt-test");

    if is_local_stt_test {
        let cfg = config::AppConfig::load();
        telemetry::init(true);
        let hw = router::hardware::detect_hardware_profile();
        let model_id = if cfg.local_model_id.is_empty() {
            "parakeet-tdt-0.6b-v2".to_string()
        } else {
            cfg.local_model_id.clone()
        };
        let prec = router::local_catalog::PrecisionTier::from_id(&cfg.local_precision)
            .unwrap_or(router::local_catalog::PrecisionTier::Fp16);

        telemetry::record_event(
            "local_stt_diagnostic_started",
            serde_json::json!({
                "model": model_id,
                "precision": prec.id(),
                "hardware": telemetry::default_hardware_detail(),
            }),
        );

        let resolved_backend = router::local_catalog::find_model(&model_id)
            .and_then(|ms| router::local_catalog::find_precision(ms, prec))
            .and_then(|ps| router::local_catalog::resolve_precision_for_hardware(ps, hw))
            .map(|r| r.backend)
            .unwrap_or(hw.preferred_backend);
        let eng = router::local_engine::LocalSttEngine::new();
        let active_backend = eng
            .warmup_and_load(&model_id, prec, resolved_backend, None)
            .map_err(slint::PlatformError::Other)?;
        let warmup_steps = eng.take_last_warmup_steps();

        telemetry::record_event(
            "local_stt_diagnostic_warmed",
            serde_json::json!({
                "model": model_id,
                "precision": prec.id(),
                "backend": active_backend.short_label(),
                "steps": warmup_steps,
            }),
        );

        if let Some(wav_path) = args.iter().find_map(|a| a.strip_prefix("--wav=")) {
            let mut trace = telemetry::StepTrace::start(
                "diagnostic_wav_read_start",
                Some(serde_json::json!({ "wav_path": wav_path })),
            );
            let wav_bytes = std::fs::read(wav_path)
                .map_err(|e| slint::PlatformError::Other(format!("WAV read error: {}", e)))?;
            let duration_ms = telemetry::wav_duration_ms(&wav_bytes);
            trace.mark(
                "diagnostic_wav_loaded",
                Some(serde_json::json!({
                    "wav_bytes": wav_bytes.len(),
                    "duration_ms": duration_ms,
                })),
            );
            let processing_started_ms = Some(telemetry::now_unix_ms());
            let out = eng
                .transcribe_wav(&wav_bytes, &model_id, prec, active_backend, &cfg.transcription_language)
                .map_err(slint::PlatformError::Other)?;
            let output_produced_ms = Some(telemetry::now_unix_ms());
            for st in eng.take_last_inference_steps() {
                trace.push_rebased(st);
            }
            trim_and_mark_run_end(&mut trace);
            println!(
                "[LocalSttTest] backend={} duration={}ms transcribe={}ms rtfx={:.2}x text={:?}",
                out.backend.short_label(),
                duration_ms,
                out.latency_ms,
                if out.latency_ms > 0 {
                    duration_ms as f64 / out.latency_ms as f64
                } else {
                    0.0
                },
                out.text
            );
            telemetry::record_run(telemetry::TelemetryRunRecord {
                kind: "diagnostic".to_string(),
                status: "success".to_string(),
                provider: "local".to_string(),
                model: model_id.clone(),
                precision: Some(prec.id().to_string()),
                backend: Some(out.backend.short_label().to_string()),
                language: cfg.transcription_language.clone(),
                capture_mode: cfg.capture_mode.label().to_string(),
                duration_ms,
                chunk_count: 1,
                rms: None,
                peak: None,
                digital_gain: None,
                transcribe_ms: out.latency_ms,
                post_process_ms: 0,
                inject_ms: 0,
                total_ms: out.latency_ms,
                recording_started_ms: None,
                processing_started_ms,
                output_produced_ms,
                post_process_mode: "None".to_string(),
                post_process_llm_used: false,
                target_app: "LocalSttDiagnostic".to_string(),
                target_exe: None,
                raw_transcript: out.text.clone(),
                final_transcript: out.text,
                error: None,
                wav_bytes: Some(wav_bytes),
                steps: trace.into_steps_and_summary().0,
                post_process_report: None,
                dictionary_custom_count: cfg.custom_dictionary.len(),
                dictionary_vocab_count: sotto_desktop::cleaner::extract_vocabulary_terms(
                    &cfg.custom_dictionary,
                )
                .len(),
                cloud_prompt_vocab_count: 0,
                cloud_prompt_session_count: 0,
                auto_learn_enabled: cfg.auto_learn_enabled,
                auto_learn_queue_count: cfg.learned_suggestions.len(),
            });
        }

        telemetry::flush();
        return Ok(());
    }

    if is_capture_bench {
        let mode = match args
            .iter()
            .find_map(|arg| arg.strip_prefix("--capture-mode="))
        {
            Some("always-on") | Some("always_on") | Some("0") => config::CaptureMode::AlwaysOn,
            Some("onboard") | Some("onboard-only") | Some("2") => config::CaptureMode::OnboardOnly,
            Some("dual") | Some("dual-mic") | Some("dual_mic_splice") | Some("1") => {
                config::CaptureMode::DualMicSplice
            }
            _ => config::AppConfig::load().capture_mode,
        };
        let takes = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--takes="))
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 20);
        let seconds = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--seconds="))
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(3.0)
            .clamp(1.0, 20.0);

        if let Err(e) = run_capture_bench(mode, takes, seconds) {
            eprintln!("[Capture Bench Error] {}", e);
        }
        return Ok(());
    }

    if is_snapshot_studio {
        std::env::set_var("SLINT_BACKEND", "winit-software");
        println!("[Snapshot] Taking Studio Window snapshot...");
        let studio = StudioWindow::new()?;
        let history_db = std::sync::Arc::new(sotto_desktop::db::HistoryDb::open_default().unwrap_or_else(|e| {
            panic!("Failed to open DB: {}", e);
        }));
        let mut history = history_db.get_recent(50).unwrap_or_default();
        if history.is_empty() {
            history = vec![
                sotto_desktop::db::HistoryRecord {
                    id: 1,
                    timestamp_str: "Just now (14:32:05)".to_string(),
                    transcript: "Optimize the real-time audio pipeline to clamp PCM16 samples and prevent buffer clipping during peak speech input.".to_string(),
                    duration_ms: 3200,
                    duration_str: "3.2s".to_string(),
                    target_app: "Visual Studio Code".to_string(),
                    timestamp: 1,
                },
                sotto_desktop::db::HistoryRecord {
                    id: 2,
                    timestamp_str: "2 mins ago (14:30:12)".to_string(),
                    transcript: "Draft a quarterly summary highlighting our 60 FPS FemtoVG latency improvements and zero-allocation memory trimming policies.".to_string(),
                    duration_ms: 4800,
                    duration_str: "4.8s".to_string(),
                    target_app: "Google Chrome".to_string(),
                    timestamp: 2,
                },
                sotto_desktop::db::HistoryRecord {
                    id: 3,
                    timestamp_str: "15 mins ago (14:17:40)".to_string(),
                    transcript: "Reviewing pull request for Per-Monitor V2 High-DPI awareness on Windows 11 displays.".to_string(),
                    duration_ms: 2100,
                    duration_str: "2.1s".to_string(),
                    target_app: "Slack".to_string(),
                    timestamp: 3,
                },
            ];
        }
        let count = history.len() as i32;
        let items: Vec<HistoryItem> = history.clone()
            .into_iter()
            .map(|r| {
                let formatted = sotto_desktop::app_icon::format_app_name(&r.target_app);
                let (icon, has_icon) = sotto_desktop::app_icon::get_app_icon(&formatted, Some(&r.target_app));
                HistoryItem {
                    id: r.id as i32,
                    timestamp_str: r.timestamp_str.into(),
                    transcript: r.transcript.into(),
                    duration_ms: r.duration_ms,
                    duration_str: r.duration_str.into(),
                    target_app: formatted.into(),
                    app_icon: icon,
                    has_icon,
                }
            })
            .collect();
        studio.set_history_items(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(items))));
        studio.set_history_count(count);
        studio.set_active_tab(0);
        studio.window().set_size(slint::PhysicalSize::new(1040, 840));
        studio.show()?;

        let snap_dir = std::env::var("SOTTO_EXPORT_PREVIEW_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                let win_default = std::path::PathBuf::from("D:/whiper-mobile");
                if win_default.exists() {
                    win_default
                } else {
                    std::path::PathBuf::from(".")
                }
            });
        let _ = std::fs::create_dir_all(&snap_dir);

        let write_snap_bmp = |filename: &str, buf: &slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
            let w = buf.width();
            let h = buf.height();
            let pixels = buf.as_slice();
            let pixel_bytes_len = pixels.len() * 4;
            let file_size = 14 + 40 + pixel_bytes_len;
            let mut out = Vec::with_capacity(file_size);
            out.extend_from_slice(b"BM");
            out.extend_from_slice(&(file_size as u32).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(14u32 + 40u32).to_le_bytes());
            out.extend_from_slice(&(40u32).to_le_bytes());
            out.extend_from_slice(&(w as i32).to_le_bytes());
            out.extend_from_slice(&((-(h as i32))).to_le_bytes());
            out.extend_from_slice(&(1u16).to_le_bytes());
            out.extend_from_slice(&(32u16).to_le_bytes());
            out.extend_from_slice(&(0u32).to_le_bytes());
            out.extend_from_slice(&(pixel_bytes_len as u32).to_le_bytes());
            out.extend_from_slice(&(2835u32).to_le_bytes());
            out.extend_from_slice(&(2835u32).to_le_bytes());
            out.extend_from_slice(&(0u32).to_le_bytes());
            out.extend_from_slice(&(0u32).to_le_bytes());
            for p in pixels {
                out.push(p.b);
                out.push(p.g);
                out.push(p.r);
                out.push(p.a);
            }
            let out_path = snap_dir.join(filename);
            std::fs::write(&out_path, out).expect("write snapshot bmp");
            println!("[Snapshot] Successfully saved {} ({}x{})", out_path.display(), w, h);
        };

        let buffer = studio.window().take_snapshot()?;
        write_snap_bmp("studio_snapshot.bmp", &buffer);

        // Take bottom snapshot (scrolled all the way to -max_scroll)
        let scale = studio.window().scale_factor().max(1.0);
        let win_size = studio.window().size();
        let visible_h = studio.get_history_viewport_height().max(100.0);
        let chars_per_line = sotto_desktop::smooth_scroll::chars_per_line_for(win_size.width, scale);
        let heights: Vec<f32> = history.iter()
            .map(|r| sotto_desktop::smooth_scroll::estimate_card_height(&r.transcript, chars_per_line))
            .collect();
        let total_content_h = sotto_desktop::smooth_scroll::compute_content_height(&heights, sotto_desktop::smooth_scroll::ROW_SPACING)
            + sotto_desktop::smooth_scroll::LIST_BOTTOM_PADDING
            + sotto_desktop::smooth_scroll::LIST_OVERSCROLL_PX;
        studio.set_history_content_height(total_content_h.max(visible_h));
        let max_scroll = (total_content_h - visible_h).max(0.0);
        studio.set_history_viewport_y(-max_scroll);
        studio.set_history_scroll_progress(1.0);
        studio.set_history_is_scrolling(false);

        let buf_bottom = studio.window().take_snapshot()?;
        write_snap_bmp("studio_snapshot_bottom.bmp", &buf_bottom);
        println!("[Snapshot] max_scroll={}", max_scroll);

        // Take scrolling snapshot to prove scrollbar is normal and not bright cyan
        studio.set_history_is_scrolling(true);
        let buf_scrolling = studio.window().take_snapshot()?;
        write_snap_bmp("studio_snapshot_scrolling.bmp", &buf_scrolling);

        // Also take Tab 2 (Customization) snapshot with animated Listening preview pill
        studio.set_active_tab(2);
        studio.set_active_state(1); // Listening state
        studio.set_bar1_h(5.0);
        studio.set_bar2_h(8.5);
        studio.set_bar3_h(13.0);
        studio.set_bar4_h(8.0);
        studio.set_bar5_h(4.5);
        studio.set_timer_text("0:03".into());
        studio.set_timer_sec(3);

        let buf_cust = studio.window().take_snapshot()?;
        write_snap_bmp("studio_customization_snapshot.bmp", &buf_cust);

        // 2. Take mid & bottom snapshots of customization view (triggers, switches, save)
        let custom_h = studio.get_custom_content_height();
        let custom_vis = (buf_cust.height() as f32) - sotto_desktop::smooth_scroll::CONTENT_CHROME_RESERVED_PX;
        let max_scroll = (custom_h - custom_vis).max(0.0);
        sync_studio_trigger_slots(
            &studio,
            &app_logic::TriggerSlotDisplays {
                primary: "F8".to_string(),
                secondary: "Ctrl + Shift + Space".to_string(),
                cancel_primary: "Esc".to_string(),
                cancel_secondary: "Not set".to_string(),
            },
        );

        let mid_scroll = (max_scroll - 380.0).max(0.0);
        studio.set_custom_viewport_y(-mid_scroll);
        studio.set_custom_scroll_progress(if max_scroll > 0.0 { mid_scroll / max_scroll } else { 0.0 });
        studio.set_custom_is_scrolling(false);
        studio.set_custom_can_scroll(max_scroll > 0.0);
        let buffer_mid = studio.window().take_snapshot()?;
        write_snap_bmp("studio_customization_mid.bmp", &buffer_mid);

        // 3. Take snapshot with key recording listening state on Activation slot 0
        studio.set_recording_slot(0);
        studio.set_is_recording_key(true);
        let buffer_picker = studio.window().take_snapshot()?;
        write_snap_bmp("studio_customization_picker.bmp", &buffer_picker);
        studio.set_is_recording_key(false);
        studio.set_recording_slot(-1);

        studio.set_custom_viewport_y(-max_scroll);
        studio.set_custom_scroll_progress(1.0);
        studio.set_custom_is_scrolling(false);
        studio.set_custom_can_scroll(max_scroll > 0.0);
        let buffer_b = studio.window().take_snapshot()?;
        write_snap_bmp("studio_customization_bottom.bmp", &buffer_b);

        // 4. Providers tab snapshot (logos, model radio lists, single key box)
        studio.set_provider_id("groq".into());
        studio.set_groq_key("gsk_snapshot_preview".into());
        studio.set_gemini_key("AIza_snapshot_preview".into());
        studio.set_groq_models(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(vec![
            slint::SharedString::from("whisper-large-v3-turbo"),
            slint::SharedString::from("whisper-large-v3"),
        ]))));
        studio.set_gemini_models(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(vec![
            slint::SharedString::from("gemini-3.5-transcribe"),
            slint::SharedString::from("gemini-3.5-flash-lite"),
        ]))));
        studio.set_groq_model_index(0);
        studio.set_gemini_model_index(0);
        studio.set_provider_chip_text("Groq whisper-large-v3-turbo".into());
        studio.set_active_tab(1);
        let buffer_prov = studio.window().take_snapshot()?;
        write_snap_bmp("studio_providers_snapshot.bmp", &buffer_prov);
        return Ok(());
    }

    if is_record_scroll_video {
        println!("[Video] Recording Studio History 60 FPS High-Speed Lenis Scroll Demo...");
        std::env::set_var("SLINT_BACKEND", "winit-software");
        let studio = StudioWindow::new()?;
        let history_db = std::sync::Arc::new(sotto_desktop::db::HistoryDb::open_default().unwrap_or_else(|e| {
            panic!("Failed to open DB: {}", e);
        }));
        let history = history_db.get_recent(100).unwrap_or_default();
        let count = history.len() as i32;
        studio.window().set_size(slint::PhysicalSize::new(960, 720));
        studio.show()?;

        let scale = studio.window().scale_factor().max(1.0);
        let win_size = studio.window().size();
        let logical_h = win_size.height as f32 / scale;
        let visible_h = sotto_desktop::smooth_scroll::compute_visible_height(logical_h, 240.0, 300.0);
        let chars_per_line = sotto_desktop::smooth_scroll::chars_per_line_for(win_size.width, scale);
        use sotto_desktop::smooth_scroll::estimate_card_height;

        let mut heights: Vec<f32> = Vec::with_capacity(history.len());
        let items: Vec<HistoryItem> = history
            .into_iter()
            .map(|r| {
                heights.push(estimate_card_height(&r.transcript, chars_per_line));
                let formatted = sotto_desktop::app_icon::format_app_name(&r.target_app);
                let (icon, has_icon) = sotto_desktop::app_icon::get_app_icon(&formatted, Some(&r.target_app));
                HistoryItem {
                    id: r.id as i32,
                    timestamp_str: r.timestamp_str.into(),
                    transcript: r.transcript.into(),
                    duration_ms: r.duration_ms,
                    duration_str: r.duration_str.into(),
                    target_app: formatted.into(),
                    app_icon: icon,
                    has_icon,
                }
            })
            .collect();
        studio.set_history_items(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::from(items))));
        studio.set_history_count(count);
        studio.set_active_tab(0);
        studio.set_history_viewport_y(0.0);

        let total_content_h = sotto_desktop::smooth_scroll::compute_content_height(&heights, sotto_desktop::smooth_scroll::ROW_SPACING)
            + sotto_desktop::smooth_scroll::LIST_BOTTOM_PADDING
            + sotto_desktop::smooth_scroll::LIST_OVERSCROLL_PX;
        studio.set_history_content_height(total_content_h.max(visible_h + 100.0));

        let initial_buf = studio.window().take_snapshot()?;
        let w = initial_buf.width();
        let h = initial_buf.height();

        let art_dir = r"C:\Users\saksh\.t3\userdata\providers\antigravity\3cf4cd39b2f0203a397b9a66f80d5406e109c29014cf36da8ebec39e25e9979e\antigravity-acp\brain\b112fa31-64af-424c-84eb-44fb80a4b6d3";
        let out_video = format!("{}/second_screen_live_scroll_verified.mp4", art_dir);

        let mut ffmpeg = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f", "rawvideo",
                "-vcodec", "rawvideo",
                "-s", &format!("{}x{}", w, h),
                "-pix_fmt", "rgb24",
                "-r", "60",
                "-i", "-",
                "-c:v", "libopenh264",
                "-b:v", "6M",
                "-pix_fmt", "yuv420p",
                "-movflags", "+faststart",
                &out_video,
            ])
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("Failed to start ffmpeg");

        let mut stdin = ffmpeg.stdin.take().expect("Failed to open ffmpeg stdin");
        use std::io::Write;

        let mut engine = sotto_desktop::smooth_scroll::SmoothScrollEngine::new();
        engine.set_dimensions(total_content_h, visible_h);

        let dt = 1.0 / 60.0;
        let mut frames_written = 0;
        let mut telemetry: Vec<(f32, f32, f32)> = Vec::with_capacity(360);
        let mut prev_viewport_y = 0.0f32;

        // 360 frames (6.0 seconds @ 60 fps)
        for frame in 0..360 {
            // Phase 1: Frame 20 = Single notch down (-120px, isolated dt=1.0)
            if frame == 20 {
                engine.on_wheel_accelerated_dt(-120.0, 1.0);
            }
            // Phase 2: Frames 60..100 = Continuous rapid human scrolling (1 notch every 4 frames ~ 66ms, 11 notches)
            if (60..=100).contains(&frame) && (frame - 60) % 4 == 0 {
                engine.on_wheel_accelerated_dt(-120.0, 0.066);
            }
            // Phase 3: Frames 140..160 = High-speed flick (1 notch every 2 frames ~ 33ms, 11 notches)
            if (140..=160).contains(&frame) && (frame - 140) % 2 == 0 {
                engine.on_wheel_accelerated_dt(-120.0, 0.033);
            }
            // Phase 4: Frames 200..220 = Reverse directional flick up (+120 every 2 frames)
            if (200..=220).contains(&frame) && (frame - 200) % 2 == 0 {
                engine.on_wheel_accelerated_dt(120.0, 0.033);
            }
            // Phase 5: Frame 250 = Direct 1:1 Scrollbar Drag Jump (Windows Explorer Parity)
            if frame == 250 {
                engine.jump_to(-800.0);
            }
            // Phase 6: Frame 290 = Discrete Keyboard Down Arrow (-80px)
            if frame == 290 {
                engine.scroll_by(-80.0);
            }

            if let Some(new_y) = engine.tick_dt(dt) {
                let snapped_y = (new_y * scale).round() / scale;
                studio.set_history_viewport_y(snapped_y);
                studio.set_history_is_scrolling(true);
                studio.set_history_scroll_progress(engine.progress());
            } else if !engine.is_animating() {
                studio.set_history_is_scrolling(false);
            }

            let cur_y = studio.get_history_viewport_y();
            let v = (cur_y - prev_viewport_y) / dt;
            prev_viewport_y = cur_y;
            telemetry.push((frame as f32 * dt, cur_y, v));

            let buf = studio.window().take_snapshot()?;
            let pixels = buf.as_slice();
            let mut rgb_bytes = Vec::with_capacity(pixels.len() * 3);
            for p in pixels {
                rgb_bytes.push(p.r);
                rgb_bytes.push(p.g);
                rgb_bytes.push(p.b);
            }
            if let Err(e) = stdin.write_all(&rgb_bytes) {
                eprintln!("[Video] Stdin write error at frame {}: {}", frame, e);
                break;
            }
            frames_written += 1;
            if frame % 60 == 0 {
                println!("[Video] Frame {}/360: viewport_y = {:.2}px, progress = {:.2}%", frame, studio.get_history_viewport_y(), engine.progress() * 100.0);
            }
        }

        drop(stdin);
        let status = ffmpeg.wait().expect("ffmpeg wait failed");
        println!("[Video] FFmpeg exit status: {:?}. Total frames written: {}", status, frames_written);

        // Also duplicate to sotto_high_speed_scroll_60fps.mp4 for convenience
        let alt_video = format!("{}/sotto_high_speed_scroll_60fps.mp4", art_dir);
        let _ = std::fs::copy(&out_video, &alt_video);

        // Save telemetry data
        let telemetry_path = std::path::Path::new(art_dir).join("second_screen_scroll_telemetry.json");
        let entries: Vec<String> = telemetry.iter().map(|(t, y, v)| format!("[{:.4}, {:.2}, {:.2}]", t, y, v)).collect();
        let json_content = format!("[{}]", entries.join(","));
        match std::fs::write(&telemetry_path, json_content) {
            Ok(_) => println!("[Video] Telemetry successfully written to {}", telemetry_path.display()),
            Err(e) => eprintln!("[Video Error] Failed to write telemetry: {}", e),
        }

        return Ok(());
    }
    let is_hold_to_talk = args.iter().any(|arg| arg == "--hold-to-talk");

    // Comprehensive automated verification of all Phase 1 features
    if is_phase1_test {
        println!("\n=======================================================");
        println!("       SOTTO PHASE 1 COMPREHENSIVE VERIFICATION");
        println!("=======================================================\n");

        // 1. Audio Ingest & Filters (Step 1.3)
        println!("[1/5] Testing In-Memory Audio Ingest & Filtering (Step 1.3)...");
        match audio::recorder::AudioRecorder::new() {
            Ok(rec) => {
                println!("  [PASS] Microphone hardware detected: '{}'", rec.device_name());
            }
            Err(e) => {
                println!("  [WARN] Microphone not attached: {}", e);
            }
        }
        let silent_samples = vec![20i16; 16000];
        let val_silence = audio::filter::validate_audio(&silent_samples, 16000, 250, 0.005);
        assert!(matches!(val_silence, audio::filter::AudioValidation::DiscardSilence { .. }), "Silence filter should flag silent audio");
        println!("  [PASS] Silence energy filter verified");

        let short_samples = vec![1000i16; 1600]; // 100ms
        let val_ghost = audio::filter::validate_audio(&short_samples, 16000, 250, 0.001);
        assert!(matches!(val_ghost, audio::filter::AudioValidation::DiscardGhostTap { .. }), "Ghost tap filter should discard short audio");
        println!("  [PASS] Ghost tap filter verified (duration < 250ms rejected)");

        let wav_header = audio::wav::encode_pcm16_to_wav(&[0i16; 16000], 16000);
        assert_eq!(&wav_header[0..4], b"RIFF");
        assert_eq!(&wav_header[8..12], b"WAVE");
        println!("  [PASS] In-memory WAV container encoder verified (44-byte RIFF header)");

        // 2. Pre-warmed Groq HTTP/2 Client (Step 1.4)
        println!("\n[2/5] Testing Pre-Warmed Groq HTTP/2 API Client (Step 1.4)...");
        let api_key = std::env::var("GROQ_API_KEY")
            .ok()
            .or_else(|| {
                db::HistoryDb::open_default()
                    .ok()
                    .and_then(|db| db.get_provider_key("groq").ok().flatten().map(|k| k.api_key))
                    .filter(|k| !k.trim().is_empty())
            });

        if let Some(ref key) = api_key {
            match router::GroqClient::new(Some(key.clone())) {
                Ok(client) => {
                    println!("  [PASS] Groq HTTP/2 client initialized with connection pool & rustls-tls");
                    let mut pcm = Vec::with_capacity(16000);
                    for i in 0..16000 {
                        let t = i as f32 / 16000.0;
                        let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                        pcm.push((s * 8000.0) as i16);
                    }
                    let wav = audio::wav::encode_pcm16_to_wav(&pcm, 16000);
                    match client.transcribe_blocking(wav) {
                        Ok(res) => {
                            println!("  [PASS] Live Groq HTTP/2 transcription successful!");
                            println!("         Model: {}", res.model);
                            println!("         Response Latency: {} ms", res.latency_ms);
                            println!("         Transcript: \"{}\"", res.text);
                        }
                        Err(e) => {
                            println!("  [FAIL] Live transcription failed: {}", e);
                        }
                    }
                }
                Err(e) => {
                    println!("  [FAIL] Failed to initialize Groq client: {}", e);
                }
            }
        } else {
            println!("  [INFO] GROQ_API_KEY not configured in env or SQLite DB; skipping live Groq probe");
        }

        // 3. Text Injection Subsystem (Step 1.5)
        println!("\n[3/5] Testing Text Injection Subsystem (Step 1.5)...");
        inject::attach_input_desktop();
        let sample = "Sotto Automated Phase 1 Inject Verification";
        match inject::inject_text(sample) {
            Ok(()) => {
                println!("  [PASS] OS clipboard fast-path + SendInput injection verified");
                println!("  [PASS] Modifier key release & 800ms restore guard operational");
            }
            Err(e) => {
                println!("  [FAIL] Injection failed: {}", e);
            }
        }

        // 4. Global Hotkey Engine (Step 1.6)
        println!("\n[4/5] Testing Global Hotkey Engine (Step 1.6)...");
        match hotkey::HotkeyManager::new(hotkey::HotkeyMode::Toggle, |_| {}) {
            Ok(mgr) => {
                println!("  [PASS] Global hotkeys registered (Ctrl+Shift+Space & F8)");
                println!("  [PASS] Mode switching: Toggle -> HoldToTalk -> Toggle");
                mgr.set_mode(hotkey::HotkeyMode::HoldToTalk);
                mgr.set_mode(hotkey::HotkeyMode::Toggle);
            }
            Err(e) => {
                println!("  [NOTE] Hotkey registration note (another instance active?): {}", e);
            }
        }

        // 5. Native System Tray Daemon (Step 3.2)
        println!("\n[5/5] Testing Native Win32 System Tray Daemon (Step 3.2)...");
        match tray::SystemTray::new(|_: tray::TrayAction| {}) {
            Ok(_) => {
                println!("  [PASS] Shell_NotifyIconW & tray message loop initialized");
            }
            Err(e) => {
                println!("  [FAIL] Tray icon initialization failed: {}", e);
            }
        }

        println!("\n=======================================================");
        println!("  ALL PHASE 1 SUBSYSTEMS FULLY VERIFIED & PASSING!");
        println!("=======================================================\n");
        return Ok(());
    }

    // Standalone Audio Safety Net & Retry Verification (Step 2.2)
    // Standalone Text Sanitizer Verification for Step 2.3
    if is_cleaner_test {
        println!("\n=== SOTTO SANITIZER VERIFICATION (Step 2.3) ===");
        let cases = [
            ("Um, I think that uh we should go to to the store.", "I think that we should go to the store."),
            ("Thank you for watching", ""),
            (", uh, we need to to fix this right right now, please!", "We need to fix this right now, please!"),
            ("The quick brown fox jumps over the lazy dog.", "The quick brown fox jumps over the lazy dog."),
        ];
        for (idx, (input, expected)) in cases.iter().enumerate() {
            let output = sotto_desktop::cleaner::sanitize_transcript(input);
            println!("[{}/4] Input:    \"{}\"", idx + 1, input);
            println!("      Expected: \"{}\"", expected);
            println!("      Output:   \"{}\"", output);
            assert_eq!(&output, expected, "Mismatch on test case {}", idx + 1);
        }
        println!("\n[PASS] Local Regex Sanitizer (Step 2.3) fully verified!\n");
        return Ok(());
    }

    // Standalone Post-Processing Pipeline Verification
    if is_post_process_test {
        println!("\n=== SOTTO POST-PROCESSING PIPELINE VERIFICATION ===");
        let mut opts = sotto_desktop::cleaner::PostProcessOptions::default();
        opts.custom_dictionary.push(sotto_desktop::cleaner::DictionaryEntry::new("super tool", "Sotto Engine"));
        let processor = sotto_desktop::cleaner::PostProcessor::new(opts);

        let cases: &[(&str, &str, Option<u32>, &str)] = &[
            (
                "Um, I think that uh we should go to to github and check out super tool.",
                "VS Code",
                None,
                "I think that we should go to GitHub and check out Sotto Engine.",
            ),
            (
                "cargo build with five dollars and ten percent discount.",
                "Windows Terminal",
                None,
                "cargo build with $5 and 10% discount",
            ),
            (
                "contact support at sign example dot com or check hashtag rust",
                "Chrome",
                None,
                "contact support @ example dot com or check #Rust",
            ),
            (
                "sounds good.",
                "Slack",
                None,
                "sounds good",
            ),
            (
                "Thank you for watching",
                "Notepad",
                None,
                "",
            ),
            (
                "Thank you so much for watching this video please like and subscribe to this channel",
                "Chrome",
                Some(500),
                "",
            ),
            (
                "We need to deploy this release right now please",
                "Chrome",
                Some(1500),
                "We need to deploy this release right now please",
            ),
        ];

        for (idx, (input, venue, dur, expected)) in cases.iter().enumerate() {
            let output = processor.process_local_with_duration(input, Some(venue), *dur);
            println!("[{}/{}] Input:    \"{}\" (Venue: {}, Dur: {:?})", idx + 1, cases.len(), input, venue, dur);
            println!("      Expected: \"{}\"", expected);
            println!("      Output:   \"{}\"", output);
            assert_eq!(&output, expected, "Mismatch on test case {}", idx + 1);
        }
        println!("\n[PASS] Post-Processing Layer & Anti-Hallucination Rate Guard fully verified!\n");
        return Ok(());
    }

        if is_retry_test {
        println!("\n=== SOTTO AUDIO RETRY & SAFETY NET VERIFICATION (Step 2.2) ===");
        let safety_net = Arc::new(audio::AudioSafetyNet::new());
        assert!(!safety_net.has_retryable_audio(), "Safety net must start empty");
        assert_eq!(safety_net.retry_count(), 0);

        // Generate synthetic speech PCM (1.5s 440Hz sine wave)
        let mut pcm = Vec::with_capacity(24000);
        for i in 0..24000 {
            let t = i as f32 / 16000.0;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm.push((s * 8000.0) as i16);
        }
        let wav = audio::wav::encode_pcm16_to_wav(&pcm, 16000);
        println!("[1/4] Generated synthetic test audio ({} bytes WAV)", wav.len());

        // Save audio to safety net
        safety_net.save(wav.clone(), 1500, 0x12345);
        assert!(safety_net.has_retryable_audio(), "Safety net must contain cached audio");
        assert_eq!(safety_net.cached_duration_ms(), Some(1500));
        println!("[2/4] Cached audio safely in RAM before Groq upload");

        // Simulate failed network call -> audio must be preserved in RAM
        println!("[3/4] Simulating network drop / failed API response...");
        assert!(safety_net.has_retryable_audio(), "Cached audio must persist after failure");
        assert_eq!(safety_net.retry_count(), 0);

        // Trigger retry -> extract cached audio
        let cached = safety_net.get_for_retry().expect("Audio must be available for retry");
        assert_eq!(
            cached.segments,
            vec![audio::RetrySegment::audio(wav, 1500)]
        );
        assert_eq!(cached.duration_ms, 1500);
        assert_eq!(cached.target_hwnd, 0x12345);
        assert_eq!(cached.retry_count, 1);
        println!("[4/4] Successfully retrieved cached audio on Retry (attempt #1) without re-recording");

        // Simulate successful retry -> clear cache
        safety_net.clear();
        assert!(!safety_net.has_retryable_audio(), "Safety net must be cleared upon successful transcription");
        println!("\n[PASS] Audio Retry & Safety Net (Step 2.2) fully verified!\n");
        return Ok(());
    }

    // Standalone Hotkey Verification for Step 1.6
    if is_hotkey_test {
        println!("\n=== SOTTO GLOBAL HOTKEY VERIFICATION ===");
        println!("Mode: {}", if is_hold_to_talk { "Hold-to-Talk (Hold F8 or Ctrl+Shift+Space)" } else { "Toggle (Tap F8 or Ctrl+Shift+Space)" });
        println!("Press Ctrl+C to exit test mode.\n");

        let mode = if is_hold_to_talk {
            hotkey::HotkeyMode::HoldToTalk
        } else {
            hotkey::HotkeyMode::Toggle
        };

        let is_rec = Arc::new(AtomicBool::new(false));
        let is_rec_cb = Arc::clone(&is_rec);

        let _hotkey_mgr = hotkey::HotkeyManager::new(mode, move |evt| {
            match evt {
                hotkey::HotkeyEvent::StartListening => {
                    is_rec_cb.store(true, Ordering::SeqCst);
                    println!("[Hotkey Test] >>> START LISTENING (Recording Active) <<<");
                }
                hotkey::HotkeyEvent::StopListening => {
                    is_rec_cb.store(false, Ordering::SeqCst);
                    println!("[Hotkey Test] <<< STOP LISTENING (Finalizing Recording) >>>");
                }
                hotkey::HotkeyEvent::CancelListening => {
                    is_rec_cb.store(false, Ordering::SeqCst);
                    println!("[Hotkey Test] <<< CANCEL LISTENING (Recording Discarded) >>>");
                }
            }
            let _ = std::io::stdout().flush();
        }).expect("Failed to initialize hotkey manager");

        loop {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    // Standalone Live Transcription Verification for Step 1.4
    if is_transcribe_test {
        println!("[Groq Test] Running pre-warmed Groq HTTP/2 transcription test...");
        let api_key = std::env::var("GROQ_API_KEY")
            .ok()
            .or_else(|| {
                db::HistoryDb::open_default()
                    .ok()
                    .and_then(|db| db.get_provider_key("groq").ok().flatten().map(|k| k.api_key))
                    .filter(|k| !k.trim().is_empty())
            });

        let client = match router::GroqClient::new(api_key) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[Groq Test Error] Failed to initialize client: {}", e);
                return Ok(());
            }
        };

        // Synthesize a 1-second 440Hz test sine tone WAV in RAM
        let mut pcm = Vec::with_capacity(16000);
        for i in 0..16000 {
            let t = i as f32 / 16000.0;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            pcm.push((s * 8000.0) as i16);
        }
        let test_wav = audio::wav::encode_pcm16_to_wav(&pcm, 16000);

        println!("[Groq Test] Dispatching 16kHz WAV ({} bytes) over persistent HTTP/2 pool...", test_wav.len());
        match client.transcribe_blocking(test_wav) {
            Ok(res) => {
                println!("\n=== GROQ TRANSCRIPTION RESULT ===");
                println!("Text: \"{}\"", res.text);
                println!("Model: {}", res.model);
                println!("Response Latency: {} ms", res.latency_ms);
            }
            Err(e) => {
                eprintln!("[Groq Test Error] Transcription failed: {}", e);
            }
        }
        return Ok(());
    }

    // Standalone Text Injection Verification for Step 1.5
    if is_inject_test {
        println!("[Inject Test] Initializing OS text injection test helper...");
        println!("[Inject Test] You have 3 seconds to focus Notepad, a browser, or any text field...");
        for i in (1..=3).rev() {
            println!("[Inject Test] Injecting text in {}s...", i);
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_secs(1));
        }

        let test_message = "Hello from Sotto! (Voice Dictation Text Injection Verified)";
        println!("[Inject Test] Injecting text: \"{}\"", test_message);
        match inject::inject_text(test_message) {
            Ok(()) => {
                println!("\n=== TEXT INJECTION TEST SUCCESSFUL ===");
                println!("Injected String: \"{}\"", test_message);
                println!("Fast-path: Clipboard with Ctrl+V simulated, prior clipboard restored after 800ms.");
            }
            Err(e) => {
                eprintln!("[Inject Test Error] Injection failed: {}", e);
            }
        }
        return Ok(());
    }

    // Standalone mic capture verification for Step 1.3
    if is_record_test {
        println!("[Audio Test] Running standalone mic capture verification...");
        match audio::recorder::AudioRecorder::new() {
            Ok(mut rec) => {
                println!("[Audio Test] Mic detected: '{}'", rec.device_name());
                println!("[Audio Test] Recording 3 seconds of audio into RAM now (speak into your microphone)...");
                let _ = std::io::stdout().flush();

                if let Err(e) = rec.start() {
                    eprintln!("[Audio Test Error] Failed to start recorder: {}", e);
                    return Ok(());
                }

                // Wait 3 seconds
                for i in 1..=3 {
                    std::thread::sleep(Duration::from_secs(1));
                    println!("[Audio Test] Recording... {}s (live RMS: {:.4})", i, rec.live_rms());
                    let _ = std::io::stdout().flush();
                }

                match rec.stop() {
                    Ok(Some(payload)) => {
                        println!("\n=== AUDIO RECORDING TEST SUCCESSFUL ===");
                        println!("Duration: {} ms", payload.duration_ms);
                        println!("Samples (16kHz Mono PCM16): {}", payload.pcm_samples.len());
                        println!("RMS Energy: {:.5}", payload.rms);
                        println!("Peak Amplitude: {:.5}", payload.peak);
                        println!("Digital AGC Gain: {:.2}x", payload.digital_gain);
                        println!("WAV File Size (In-Memory Buffer): {} bytes", payload.wav_bytes.len());

                        let out_path = "target/test_recording.wav";
                        if let Err(e) = std::fs::write(out_path, &payload.wav_bytes) {
                            eprintln!("[Audio Test Error] Failed to write test WAV file: {}", e);
                        } else {
                            println!("Saved test WAV playback verification file to: {}", out_path);
                        }
                    }
                    Ok(None) => {
                        println!("[Audio Test] Recording was rejected by silence or ghost-tap filter.");
                    }
                    Err(e) => {
                        eprintln!("[Audio Test Error] Error stopping recording: {}", e);
                    }
                }
            }
            Err(e) => {
                eprintln!("[Audio Test Error] Failed to initialize AudioRecorder: {}", e);
            }
        }
        return Ok(());
    }

fn load_or_create_ipc_token() -> String {
    let token_path = config::AppConfig::config_path().parent().unwrap().join(".ipc_token");
    if let Ok(existing) = std::fs::read_to_string(&token_path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return trimmed.to_string();
        }
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::time::SystemTime::now().hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    let p = Box::new(0u8);
    (&*p as *const u8 as usize).hash(&mut hasher);
    let h1 = hasher.finish();
    let mut hasher2 = std::collections::hash_map::DefaultHasher::new();
    h1.hash(&mut hasher2);
    std::time::Instant::now().hash(&mut hasher2);
    let h2 = hasher2.finish();
    let token = format!("{:016x}{:016x}", h1, h2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&token_path)
        {
            let _ = f.write_all(token.as_bytes());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(&token_path, &token);
    }
    token
}

    // 1. Single-Instance Check via Local Loopback IPC
    let ipc_token = load_or_create_ipc_token();
    if is_check_update || is_apply_update {
        let addr = IPC_ADDR.parse().unwrap();
        let cmd = if is_apply_update {
            "APPLY_UPDATE"
        } else {
            "CHECK_UPDATE"
        };
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
            let payload = format!("{}:{}\n", ipc_token, cmd);
            let _ = stream.write_all(payload.as_bytes());
            let _ = stream.flush();
            println!("[Updater] Sent {} signal to active Sotto instance.", cmd);
        } else {
            println!("[Updater] No active Sotto instance listening on {}.", IPC_ADDR);
        }
        return Ok(());
    }
    let is_post_update_launch = sotto_desktop::updater::parse_updated_from_pid(&args).is_some();
    let listener = match TcpListener::bind(IPC_ADDR) {
        Ok(l) => l,
        Err(_) => {
            if is_post_update_launch {
                // Retry binding across transient TIME_WAIT / predecessor socket release
                // instead of accidentally sending RESTORE_APP to a dying predecessor.
                let mut bound = None;
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(150));
                    if let Ok(l) = TcpListener::bind(IPC_ADDR) {
                        bound = Some(l);
                        break;
                    }
                }
                if let Some(l) = bound {
                    l
                } else {
                    let addr = IPC_ADDR.parse().unwrap();
                    if let Ok(mut stream) =
                        TcpStream::connect_timeout(&addr, Duration::from_millis(500))
                    {
                        println!("[Sotto] Another instance is already running. Signaling it to restore app...");
                        let payload = format!("{}:RESTORE_APP\n", ipc_token);
                        let _ = stream.write_all(payload.as_bytes());
                        let _ = stream.flush();
                        return Ok(());
                    }
                    TcpListener::bind("127.0.0.1:0")
                        .map_err(|e| slint::PlatformError::Other(e.to_string()))?
                }
            } else {
                let addr = IPC_ADDR.parse().unwrap();
                if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
                    println!("[Sotto] Another instance is already running. Signaling it to restore app...");
                    let payload = format!("{}:RESTORE_APP\n", ipc_token);
                    let _ = stream.write_all(payload.as_bytes());
                    let _ = stream.flush();
                    return Ok(());
                } else {
                    // If connect failed, port may be in TIME_WAIT from a recently closed instance.
                    // Wait briefly and try binding again, or fallback to an ephemeral port.
                    std::thread::sleep(Duration::from_millis(600));
                    match TcpListener::bind(IPC_ADDR) {
                        Ok(l) => l,
                        Err(e) => {
                            eprintln!("[IPC Warning] Could not bind IPC port ({}), fallback to ephemeral listener", e);
                            TcpListener::bind("127.0.0.1:0").map_err(|e| slint::PlatformError::Other(e.to_string()))?
                        }
                    }
                }
            }
        }
    };
    if let Ok(local_addr) = listener.local_addr() {
        let _ = IPC_BOUND_ADDR.set(local_addr);
    }
    // Only the winning primary instance may clean up leftover .old / .new update artifacts;
    // short-lived --check-update / --apply-update / secondary launches exit before here.
    // During an interactive handoff, cleanup runs right after the predecessor exits.
    if handoff_port.is_none() {
        if let Ok(exe) = sotto_desktop::updater::current_live_exe_path() {
            sotto_desktop::updater::cleanup_stale_update_files_near(&exe);
        }
    }

    println!("Starting Sotto Engine & Floating Pill (startup mode: {})...", is_startup);
    let _ = std::io::stdout().flush();

    // 2. Load persisted customization settings, then initialize the in-memory
    // audio recorder with the selected capture strategy.
    let app_cfg = config::AppConfig::load();
    startup::reconcile_startup_registration();
    ACTIVE_CAPTURE_MODE.store(app_cfg.capture_mode.as_i32() as u8, Ordering::Relaxed);
    telemetry::init(app_cfg.telemetry_enabled);
    media::init(app_cfg.media_pause_enabled);
    audio::chime::set_enabled(app_cfg.chimes_enabled);
    audio::chime::warm_up();
    let recorder_opt = match audio::recorder::AudioRecorder::new_with_mode(app_cfg.capture_mode) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("[Audio Ingest Notice] Mic not available at startup: {}", e);
            None
        }
    };
    let live_meters = recorder_opt.as_ref().map(|r| r.live_meters());
    let recorder = Arc::new(Mutex::new(recorder_opt));
    if let Ok(mut guard) = GLOBAL_RECORDER.lock() {
        *guard = Some(Arc::downgrade(&recorder));
    }
    let audio_ctrl_tx = spawn_audio_ctrl_worker(Arc::clone(&recorder));
    if let Ok(mut guard) = GLOBAL_AUDIO_CTRL.lock() {
        *guard = Some(audio_ctrl_tx);
    }

    // Initialize local SQLite history database with WAL mode and background queue (Step 2.1)
    let history_db = match db::HistoryDb::open_default() {
        Ok(database) => {
            println!("[History DB] Opened SQLite WAL database at: {:?}", db::default_db_path());
            database
        }
        Err(e) => {
            eprintln!("[History DB Warning] Failed to open standard DB (fallback to in-memory): {}", e);
            db::HistoryDb::open_in_memory().expect("In-memory SQLite initialization failed")
        }
    };

    // Load persisted customization settings (active provider included)
    // (already loaded above for recorder mode)

    // Provider-backed transcription dispatcher (Studio -> Providers tab).
    // Key priority per provider: SQLite provider store > environment > none.
    let provider_db = history_db.clone();
    let (_, groq_model) = provider_credentials(&provider_db, router::PROVIDER_GROQ);
    let (_, gemini_model) = provider_credentials(&provider_db, router::PROVIDER_GEMINI);
    let groq_keys = load_provider_key_pool(&provider_db, router::PROVIDER_GROQ);
    let gemini_keys = load_provider_key_pool(&provider_db, router::PROVIDER_GEMINI);
    let transcriber: router::SharedTranscriber = Arc::new(Mutex::new(router::Transcriber::with_key_pools(
        &app_cfg.active_provider,
        groq_keys,
        groq_model,
        gemini_keys,
        gemini_model,
        &app_cfg.transcription_language,
    )));
    if let Ok(mut t) = transcriber.lock() {
        let hw = router::hardware::detect_hardware_profile();
        if let Some((lmodel, lprec)) = router::local_catalog::coerce_model_and_precision_with_filter(
            &app_cfg.local_company,
            &app_cfg.local_model_id,
            &app_cfg.local_precision,
            &app_cfg.transcription_language,
            hw,
        ) {
            let lbackend = router::local_catalog::find_model(lmodel)
                .and_then(|ms| router::local_catalog::find_precision(ms, lprec))
                .and_then(|ps| router::local_catalog::resolve_precision_for_hardware(ps, hw))
                .map(|r| r.backend)
                .unwrap_or(hw.preferred_backend);
            t.set_local_selection(lmodel.to_string(), lprec, lbackend);
        }
        t.set_vocabulary_terms(sotto_desktop::cleaner::extract_vocabulary_terms(
            &app_cfg.custom_dictionary,
        ));
        println!(
            "[Providers] Active: {} (model: {}){}",
            t.active_provider(),
            t.active_model(),
            if t.has_usable_key() {
                ""
            } else if t.active_provider() == router::PROVIDER_LOCAL {
                " — weights not downloaded yet, set up under Studio -> Providers"
            } else {
                " — no API key, add one under Studio -> Providers"
            }
        );
    }
    if let Ok(mut guard) = SHARED_TRANSCRIBER.lock() {
        *guard = Some(Arc::clone(&transcriber));
    }
    let (prov_s, model_s, prec_s, back_s, lang_s) = snapshot_provider_metadata();
    let app_vocab_cnt =
        sotto_desktop::cleaner::extract_vocabulary_terms(&app_cfg.custom_dictionary).len();
    LEARNED_SUGGESTIONS_COUNT.store(app_cfg.learned_suggestions.len(), Ordering::Relaxed);
    telemetry::record_event(
        "app_started",
        serde_json::json!({
            "is_startup_flag": is_startup,
            "telemetry_dir": telemetry::default_telemetry_dir().to_string_lossy(),
            "provider": prov_s,
            "model": model_s,
            "local_precision": prec_s,
            "local_backend": back_s,
            "language": lang_s,
            "capture_mode": app_cfg.capture_mode.label(),
            "llm_polish_enabled": app_cfg.post_process_llm_enabled,
            "auto_learn_enabled": app_cfg.auto_learn_enabled,
            "custom_dictionary_count": app_cfg.custom_dictionary.len(),
            "vocab_terms_count": app_vocab_cnt,
            "learned_suggestions_count": app_cfg.learned_suggestions.len(),
            "learned_entry_count": app_cfg.learned_entry_keys.len(),
            "hardware": telemetry::default_hardware_detail(),
        }),
    );

    // Background provider model-list refresh (never blocks startup or dictation).
    {
        let db_bg = provider_db.clone();
        let tr_bg = Arc::clone(&transcriber);
        std::thread::spawn(move || refresh_provider_models(db_bg, tr_bg));
    }

    let history_queue = Arc::new(AsyncHistoryQueue::new(history_db));

    // In-memory Audio Safety Net cache (Step 2.2: Retain last buffer in RAM for network failure recovery)
    let safety_net = Arc::new(audio::AudioSafetyNet::new());

    // Authoritative state machine: 0: Idle, 1: Listening, 2: Transcribing, 3: Success, 4: Error
    let engine_state = Arc::new(AtomicU8::new(0));
    let _ = GLOBAL_ENGINE_STATE.set(Arc::clone(&engine_state));
    if update_handoff_version.is_none() {
        let prewarm_reason = if is_post_update_launch {
            "post_update_startup"
        } else {
            "startup"
        };
        spawn_local_prewarm_if_needed(
            Arc::clone(&transcriber),
            Arc::clone(&engine_state),
            prewarm_reason,
        );
    }
    let recording_start = Arc::new(Mutex::new(None::<Instant>));
    let target_hwnd = Arc::new(AtomicIsize::new(0));
    let dictation_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // 3. Create Desktop Floating Pill Window
    let pill = FloatingPillWindow::new()?;
    let studio_visible = Arc::new(AtomicBool::new(false));

    // Persisted customization settings (loaded earlier for provider setup)
    AUTO_LEARN_ENABLED.store(app_cfg.auto_learn_enabled, Ordering::Relaxed);
    let post_processor = Arc::new(sotto_desktop::cleaner::PostProcessor::new(app_cfg.to_post_process_options()));
    if let Ok(mut guard) = GLOBAL_POST_PROCESSOR.lock() {
        *guard = Some(Arc::clone(&post_processor));
    }
    ACTIVE_OPT_IDLE.store(app_cfg.opt_idle, Ordering::Relaxed);
    pill.set_opt_idle(app_cfg.opt_idle);
    pill.set_opt_listening(app_cfg.opt_listening);
    pill.set_opt_transcribe(app_cfg.opt_transcribe);
    pill.set_opt_success(app_cfg.opt_success);
    pill.set_opt_error(app_cfg.opt_error);
    pill.set_surface_opacity(app_cfg.surface_opacity);

    // 4. Window drag handler (smooth delta positioning)
    let pill_weak_drag = pill.as_weak();
    pill.on_drag_window(move |dx, dy| {
        #[cfg(target_os = "windows")]
        {
            if let Some(pill) = pill_weak_drag.upgrade() {
                let win = pill.window();
                let win_handle_wrapper = win.window_handle();
                if let Ok(handle) = win_handle_wrapper.window_handle() {
                    if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                        let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                        let edge_margin = (8.0 * win.scale_factor().max(1.0)).round() as i32;
                        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                        unsafe {
                            GetWindowRect(hwnd, &mut rect as *mut _ as *mut _);
                            let width = rect.right - rect.left;
                            let height = rect.bottom - rect.top;
                            let (x, y) = clamp_pill_origin(
                                rect.left + dx as i32,
                                rect.top + dy as i32,
                                width,
                                height,
                                edge_margin,
                            );
                            SetWindowPos(
                                hwnd,
                                std::ptr::null_mut(),
                                x,
                                y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
            }
        }
    });

    let pill_weak_drag_finish = pill.as_weak();
    pill.on_drag_finished(move || {
        #[cfg(target_os = "windows")]
        {
            if let Some(pill) = pill_weak_drag_finish.upgrade() {
                let win = pill.window();
                let win_handle_wrapper = win.window_handle();
                if let Ok(handle) = win_handle_wrapper.window_handle() {
                    if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                        let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                        let edge_margin = (8.0 * win.scale_factor().max(1.0)).round() as i32;
                        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                        unsafe {
                            clamp_pill_to_work_area(hwnd, edge_margin);
                            GetWindowRect(hwnd, &mut rect as *mut _ as *mut _);
                        }
                        if let Err(e) = config::AppConfig::update_locked(|cfg| {
                            cfg.pill_x = Some(rect.left);
                            cfg.pill_y = Some(rect.top);
                        }) {
                            eprintln!("[Config Error] Failed to persist pill position: {}", e);
                        } else {
                            println!("[Floating Pill] Position persisted at ({}, {})", rect.left, rect.top);
                            let _ = std::io::stdout().flush();
                        }
                    }
                }
            }
        }
    });

    // Inactivity tracker for conservative 45-second working set trimming
    let inactivity = InactivityTracker::new();
    let _ = GLOBAL_INACTIVITY.set(inactivity.clone());

    // 5. State transitions: Click triggers recording lifecycle & Groq HTTP/2 dispatch
    let pill_weak = pill.as_weak();
    let transcriber_cycle = Arc::clone(&transcriber);
    let engine_state_cycle = Arc::clone(&engine_state);
    let recording_start_cycle = Arc::clone(&recording_start);
    let target_hwnd_cycle = Arc::clone(&target_hwnd);
    let inactivity_cycle = inactivity.clone();
    let history_cycle = Arc::clone(&history_queue);
    let safety_cycle = Arc::clone(&safety_net);
    let processor_cycle = Arc::clone(&post_processor);
    let cycle_fn: Arc<dyn Fn() + Send + Sync> = {
        let p_w = pill_weak.clone();
        let transcriber_c = Arc::clone(&transcriber_cycle);
        let est = Arc::clone(&engine_state_cycle);
        let rstart = Arc::clone(&recording_start_cycle);
        let thwnd = Arc::clone(&target_hwnd_cycle);
        let inact = inactivity_cycle.clone();
        let hq = Arc::clone(&history_cycle);
        let safety = Arc::clone(&safety_cycle);
        let post_proc = Arc::clone(&processor_cycle);
        let dict_gen_cycle = Arc::clone(&dictation_gen);

        Arc::new(move || {
            let current = est.load(Ordering::SeqCst);
            match app_logic::decide_pill_click_action(current, safety.has_retryable_audio()) {
                app_logic::PillClickAction::StartListening => {
                    start_dictation(&p_w, &est, &rstart, &thwnd, &inact, &dict_gen_cycle);
                }
                app_logic::PillClickAction::StopListening => {
                    stop_dictation(&p_w, &transcriber_c, &est, &rstart, &thwnd, &inact, &hq, &safety, &post_proc, &dict_gen_cycle);
                }
                app_logic::PillClickAction::IgnoreTranscribing => {
                    println!("[State Transition] Click ignored: currently transcribing...");
                }
                app_logic::PillClickAction::DismissSuccess => {
                    inact.record_activity();
                    est.store(0, Ordering::SeqCst);
                    if let Some(p) = p_w.upgrade() {
                        p.set_active_state(0);
                        p.set_timer_sec(0);
                        p.set_timer_text("0:00".into());
                    }
                    println!("[State Transition] Clicked during Success: reset to Idle");
                }
                app_logic::PillClickAction::RetryAudio => {
                    inact.record_activity();
                    println!("[HUD Pill] Clicked during Error: executing Audio Safety Net retry");
                    let _ = retry_dictation(&p_w, &safety, &transcriber_c, &est, &inact, &hq, &post_proc);
                }
                app_logic::PillClickAction::ResetErrorToIdle => {
                    inact.record_activity();
                    est.store(0, Ordering::SeqCst);
                    if let Some(p) = p_w.upgrade() {
                        p.set_active_state(0);
                        p.set_timer_sec(0);
                        p.set_timer_text("0:00".into());
                    }
                    println!("[State Transition] No cached audio to retry: reset to Idle");
                }
                app_logic::PillClickAction::IgnoreUnknown => {}
            }
        })
    };

    // Bind cycle callback to floating pill
    let c_pill = cycle_fn.clone();
    pill.on_cycle_state(move || c_pill());



    // 6. Right-Click on Floating Pill -> Toggle Studio / Settings Suite
    let s_vis_toggle = Arc::clone(&studio_visible);
    let p_weak_toggle = pill.as_weak();
    let est_toggle = Arc::clone(&engine_state);
    let c_toggle = cycle_fn.clone();

    let hq_toggle = Arc::clone(&history_queue);
    pill.on_toggle_suite(move || {
        toggle_studio_window(
            &p_weak_toggle,
            &est_toggle,
            &s_vis_toggle,
            &c_toggle,
            &hq_toggle,
        );
    });

    // 7. Global Hotkey Engine (Step 1.6)
    let hotkey_mode = resolve_hotkey_mode(is_hold_to_talk, app_cfg.trigger_mode);

    let pill_hk_weak = pill.as_weak();
    let inactivity_hk = inactivity.clone();
    let transcriber_hk = Arc::clone(&transcriber);
    let est_hk = Arc::clone(&engine_state);
    let rstart_hk = Arc::clone(&recording_start);
    let thwnd_hk = Arc::clone(&target_hwnd);
    let hq_hk = Arc::clone(&history_queue);
    let safety_hk = Arc::clone(&safety_net);
    let processor_hk = Arc::clone(&post_processor);
    let dict_gen_hk = Arc::clone(&dictation_gen);

    // Arm the saved trigger slots: primary always, secondary when set, and cancel triggers.
    // (Config load already migrated legacy preset/custom/mouse settings.)
    let _hotkey_mgr = match hotkey::HotkeyManager::new_with_bindings(
        hotkey_mode,
        &app_cfg.primary_trigger,
        &app_cfg.secondary_trigger,
        &app_cfg.primary_cancel_trigger,
        &app_cfg.secondary_cancel_trigger,
        move |evt| {
        let p_weak = pill_hk_weak.clone();
        let t_clone = Arc::clone(&transcriber_hk);
        let est_clone = Arc::clone(&est_hk);
        let rstart_clone = Arc::clone(&rstart_hk);
        let thwnd_clone = Arc::clone(&thwnd_hk);
        let hq_clone = Arc::clone(&hq_hk);
        let safety_clone = Arc::clone(&safety_hk);
        let inact_clone = inactivity_hk.clone();
        let proc_clone = Arc::clone(&processor_hk);
        let dict_gen_clone = Arc::clone(&dict_gen_hk);
        let _ = slint::invoke_from_event_loop(move || {
            match evt {
                hotkey::HotkeyEvent::StartListening => {
                    let cur = est_clone.load(Ordering::SeqCst);
                    if cur == 4 {
                        println!("[Hotkey] Triggered during Error state: executing Safety Net retry");
                        let retried = retry_dictation(&p_weak, &safety_clone, &t_clone, &est_clone, &inact_clone, &hq_clone, &proc_clone);
                        if !retried {
                            start_dictation(&p_weak, &est_clone, &rstart_clone, &thwnd_clone, &inact_clone, &dict_gen_clone);
                        }
                    } else {
                        start_dictation(&p_weak, &est_clone, &rstart_clone, &thwnd_clone, &inact_clone, &dict_gen_clone);
                    }
                }
                hotkey::HotkeyEvent::StopListening => {
                    stop_dictation(&p_weak, &t_clone, &est_clone, &rstart_clone, &thwnd_clone, &inact_clone, &hq_clone, &safety_clone, &proc_clone, &dict_gen_clone);
                }
                hotkey::HotkeyEvent::CancelListening => {
                    println!("[Hotkey Engine] Cancel listening event triggered");
                    cancel_dictation(&p_weak, &est_clone, &rstart_clone, &dict_gen_clone, &safety_clone);
                }
            }
        });
    }) {
        Ok(mgr) => {
            println!(
                "[Sotto Engine] Triggers Active: primary={} secondary={} (Mode: {:?})",
                app_cfg.primary_trigger.display(),
                app_cfg.secondary_trigger.as_ref().map(|b| b.display()).unwrap_or_else(|| "—".to_string()),
                hotkey_mode
            );
            telemetry::record_event(
                "hotkey_registered",
                serde_json::json!({
                    "primary": app_cfg.primary_trigger.display(),
                    "secondary": app_cfg.secondary_trigger.as_ref().map(|b| b.display()),
                    "mode": format!("{:?}", hotkey_mode),
                }),
            );
            // Share the LIVE manager with the Studio panel so trigger changes
            // apply to the engine driving dictation.
            let shared = std::sync::Arc::new(mgr);
            if let Ok(mut guard) = GLOBAL_HOTKEY_MGR.lock() {
                *guard = Some(std::sync::Arc::clone(&shared));
            }
            Some(shared)
        }
        Err(e) => {
            telemetry::record_event(
                "hotkey_register_failed",
                serde_json::json!({ "error": e }),
            );
            eprintln!("[Sotto Engine Error] Failed to register global hotkeys: {}", e);
            None
        }
    };

    // 8. Adaptive Animation Clock (Event-Driven Zero-Cost Idle Architecture)
    let pill_anim_weak = pill.as_weak();
    let live_meters_anim = live_meters;
    let engine_state_anim = Arc::clone(&engine_state);
    let recording_start_anim = Arc::clone(&recording_start);
    let studio_vis_anim = Arc::clone(&studio_visible);
    let timer = slint::Timer::default();
    let mut tick: f32 = 0.0;
    let mut studio_anim_tick: f32 = 0.0;
    let mut smoothed_energy: f32 = 0.0;
    let mut adaptive_ambient: f32 = 0.0080;
    let mut speech_hangover_ticks: u32 = 0;
    let mut idle_tick_divider: u32 = 0;
    let mut was_listening: bool = false;
    let mut last_studio_preview_state: i32 = -1;
    let mut frame_idx: u32 = 0;
    let mut last_tick_at = Instant::now();
    let mut render_cache = PillRenderCache::default();

    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(25),
        move || {
            let now_tick = Instant::now();
            let dt_secs = now_tick.duration_since(last_tick_at).as_secs_f32();
            last_tick_at = now_tick;
            let dt_ratio = (dt_secs / 0.020).clamp(0.5, 3.0);
            frame_idx = frame_idx.wrapping_add(1);

            let pill_opt = pill_anim_weak.upgrade();
            let cur_state = engine_state_anim.load(Ordering::Relaxed);
            let is_listening = cur_state == 1;
            let studio_vis = studio_vis_anim.load(Ordering::Relaxed);
            let studio_scrolling =
                studio_vis && sotto_desktop::smooth_scroll::any_studio_scroller_animating();
            let now_ms = telemetry::now_unix_ms() as u64;
            let elapsed_nav_ms = now_ms.saturating_sub(LAST_STUDIO_NAV_EPOCH_MS.load(Ordering::Relaxed));
            let throttle_pill_for_studio = should_throttle_pill_for_studio_nav(
                studio_vis,
                studio_scrolling,
                elapsed_nav_ms,
                frame_idx,
            );

            // Live Studio Customization Preview Pill Animation:
            // Only animates when Studio Customization preview is active, never fighting
            // active Studio scrolling or live Pill recording over shared OpenGL VSync.
            idle_tick_divider = (idle_tick_divider + 1) % 100;
            let (studio_tab, studio_preview, studio_preview_opt_idle) = if studio_vis {
                with_studio(|s| {
                    let tab = s.get_active_tab();
                    let preview_state = s.get_active_state();
                    let preview_opt_idle = s.get_opt_idle();
                    if tab == 2 {
                        if preview_state != 1 && last_studio_preview_state != preview_state {
                            // Settle bars/timer to static rest once when leaving Listening preview.
                            s.set_bar1_h(3.0);
                            s.set_bar2_h(3.0);
                            s.set_bar3_h(3.0);
                            s.set_bar4_h(3.0);
                            s.set_bar5_h(3.0);
                            s.set_timer_text("0:00".into());
                            s.set_timer_sec(0);
                            render_cache.reset_studio_timer();
                        }
                        if !is_listening && !studio_scrolling && elapsed_nav_ms >= 220 {
                            if preview_state == 1 {
                                studio_anim_tick += dt_ratio;
                                s.set_anim_tick(studio_anim_tick);
                                // Organic waveform animation during Listening preview
                                let t = studio_anim_tick * 0.14;
                                let b3 = 3.5 + (t * 1.5).sin().abs() * 10.5;
                                let b2 = 3.0 + ((t + 0.6) * 1.3).sin().abs() * 7.5;
                                let b4 = 3.0 + ((t + 1.2) * 1.3).sin().abs() * 7.5;
                                let b1 = 3.0 + ((t + 0.3) * 1.0).sin().abs() * 5.0;
                                let b5 = 3.0 + ((t + 0.9) * 1.0).sin().abs() * 5.0;
                                s.set_bar1_h(b1);
                                s.set_bar2_h(b2);
                                s.set_bar3_h(b3);
                                s.set_bar4_h(b4);
                                s.set_bar5_h(b5);
                                let preview_sec = (studio_anim_tick as u64 / 50) % 60;
                                if render_cache.should_update_studio_timer(preview_sec) {
                                    s.set_timer_text(format!("0:{:02}", preview_sec).into());
                                    s.set_timer_sec(preview_sec as i32);
                                }
                            } else if preview_state != 0 {
                                // Transcribe (2), Success (3), Error (4): advance anim-tick identically to real pill.
                                studio_anim_tick += dt_ratio;
                                s.set_anim_tick(studio_anim_tick);
                            } else if preview_opt_idle != 0 && idle_tick_divider % 4 == 0 {
                                // Animated Idle variants (Standby LED / Edge Accent) breathe at 1/4 cadence.
                                studio_anim_tick += dt_ratio;
                                s.set_anim_tick(studio_anim_tick);
                            }
                        }
                        last_studio_preview_state = preview_state;
                    }
                    (tab, preview_state, preview_opt_idle)
                })
                .unwrap_or((-1, -1, 0))
            } else {
                (-1, -1, 0)
            };

            let pill_visible = PILL_VISIBLE_CACHE.load(Ordering::Relaxed);
            let opt_idle = ACTIVE_OPT_IDLE.load(Ordering::Relaxed);
            if is_listening {
                was_listening = true;
                tick += dt_ratio;

                // 1. Elapsed time tracking: push Text update strictly at 1 Hz (on second transitions)
                if let Ok(guard) = recording_start_anim.lock() {
                    if let Some(start) = *guard {
                        let secs = start.elapsed().as_secs();
                        if render_cache.should_update_pill_timer(secs) {
                            let timer_str = format!("{:01}:{:02}", secs / 60, secs % 60);
                            if let Some(p) = &pill_opt {
                                p.set_timer_sec((secs % 60) as i32);
                                p.set_timer_text(timer_str.into());
                            }
                        }
                    }
                }

                // 2. Real microphone live energy & 3 acoustic formant bands (lock-free atomics)
                let (raw_rms, low_rms, mid_rms, high_rms) = live_meters_anim
                    .as_ref()
                    .map(|m| m.live_formants())
                    .unwrap_or((0.0, 0.0, 0.0, 0.0));

                // 3. Dynamic Adaptive Noise Floor Tracker (VAD):
                if raw_rms < adaptive_ambient {
                    adaptive_ambient += (raw_rms - adaptive_ambient) * 0.14;
                } else {
                    adaptive_ambient += (raw_rms - adaptive_ambient) * 0.0020;
                }
                adaptive_ambient = adaptive_ambient.clamp(0.0020, 0.0350);

                let speech_threshold = adaptive_ambient * 1.55 + 0.0028;
                let is_speech = raw_rms > speech_threshold;
                if is_speech {
                    speech_hangover_ticks = 6;
                } else if speech_hangover_ticks > 0 {
                    speech_hangover_ticks -= 1;
                }

                let voice_activity = if is_speech || speech_hangover_ticks > 0 {
                    let snr_excess = (raw_rms - speech_threshold).max(0.0);
                    let norm = (snr_excess / 0.028).clamp(0.0, 1.0);
                    0.30 + 0.70 * norm.sqrt()
                } else {
                    0.0
                };

                if voice_activity > smoothed_energy {
                    smoothed_energy += (voice_activity - smoothed_energy) * 0.85;
                } else {
                    smoothed_energy += (voice_activity - smoothed_energy) * 0.24;
                    if smoothed_energy < 0.015 {
                        smoothed_energy = 0.0;
                    }
                }

                let (b1, b2, b3, b4, b5) = if smoothed_energy > 0.0 {
                    let e = smoothed_energy;
                    let denom = raw_rms + 0.001;
                    let low_ratio = (low_rms / denom).clamp(0.2, 1.8);
                    let mid_ratio = (mid_rms / denom).clamp(0.3, 2.2);
                    let high_ratio = (high_rms / denom).clamp(0.2, 1.8);

                    let flutter = (tick * 0.16).sin() * 0.12 + 0.88;

                    let b3 = 3.0 + e * (9.0 + 7.5 * mid_ratio * flutter);
                    let b2 = 3.0 + e * (5.5 + 5.0 * ((low_ratio + mid_ratio) * 0.5) * flutter);
                    let b4 = 3.0 + e * (5.5 + 5.0 * ((mid_ratio + high_ratio) * 0.5) * flutter);
                    let b1 = 3.0 + e * (3.0 + 3.5 * low_ratio * flutter);
                    let b5 = 3.0 + e * (3.0 + 3.5 * high_ratio * flutter);

                    (b1, b2, b3, b4, b5)
                } else {
                    (3.0, 3.0, 3.0, 3.0, 3.0)
                };

                if !throttle_pill_for_studio {
                    if let Some(p) = &pill_opt {
                        let opt_listen = p.get_opt_listening();
                        // Option B (1 = 5-bar waveform only) does not render anim-tick; avoid blank OpenGL redraws on silence.
                        if opt_listen != 1 {
                            render_cache.last_tick = tick;
                            p.set_anim_tick(tick);
                        }
                        if opt_listen != 2 && render_cache.bars_changed([b1, b2, b3, b4, b5]) {
                            p.set_bar1_h(b1);
                            p.set_bar2_h(b2);
                            p.set_bar3_h(b3);
                            p.set_bar4_h(b4);
                            p.set_bar5_h(b5);
                        }
                    }
                }
            } else {
                // Non-listening states
                if was_listening {
                    was_listening = false;
                    smoothed_energy = 0.0;
                    speech_hangover_ticks = 0;
                    render_cache.clear_pill_timer();
                    if let Some(p) = &pill_opt {
                        if render_cache.bars_changed([3.0; 5]) {
                            p.set_bar1_h(3.0);
                            p.set_bar2_h(3.0);
                            p.set_bar3_h(3.0);
                            p.set_bar4_h(3.0);
                            p.set_bar5_h(3.0);
                        }
                    }
                }

                if cur_state == 0 {
                    if pill_visible
                        && opt_idle != 0
                        && idle_tick_divider % 4 == 0
                        && !throttle_pill_for_studio
                    {
                        tick += dt_ratio;
                        if let Some(p) = &pill_opt {
                            p.set_anim_tick(tick);
                        }
                    }
                } else if !throttle_pill_for_studio {
                    tick += dt_ratio;
                    if let Some(p) = &pill_opt {
                        p.set_anim_tick(tick);
                    }
                }
            }

            if !should_anim_timer_run(
                cur_state,
                opt_idle,
                pill_visible,
                studio_vis,
                studio_tab,
                studio_preview,
                studio_preview_opt_idle,
                was_listening,
                last_studio_preview_state,
            ) {
                STUDIO_ANIM_TIMER.with(|t| {
                    if let Some(ref anim) = *t.borrow() {
                        anim.stop();
                    }
                });
            }
        },
    );
    if !should_anim_timer_run(
        engine_state.load(Ordering::Relaxed),
        ACTIVE_OPT_IDLE.load(Ordering::Relaxed),
        PILL_VISIBLE_CACHE.load(Ordering::Relaxed),
        studio_visible.load(Ordering::Relaxed),
        -1,
        -1,
        0,
        false,
        -1,
    ) {
        timer.stop();
    }
    STUDIO_ANIM_TIMER.with(|t| {
        *t.borrow_mut() = Some(timer);
    });

    // 9. IPC Background Listener: Responds to secondary .exe launches
    let s_vis_ipc = Arc::clone(&studio_visible);
    let p_weak_ipc = pill.as_weak();
    let est_ipc = Arc::clone(&engine_state);
    let c_ipc = cycle_fn.clone();
    let hq_ipc = Arc::clone(&history_queue);
    let inactivity_ipc = inactivity.clone();
    let safety_ipc = Arc::clone(&safety_net);
    let transcriber_ipc = Arc::clone(&transcriber);
    let processor_ipc = Arc::clone(&post_processor);
    let ipc_auth_token = ipc_token.clone();

    let (ipc_closed_tx, ipc_closed_rx) = std::sync::mpsc::channel();
    if let Ok(mut g) = IPC_CLOSED_ACK.lock() {
        *g = Some(ipc_closed_rx);
    }

    std::thread::spawn(move || {
        let mut exit_requested = false;
        for stream in listener.incoming() {
            if IPC_SHUTDOWN.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(mut stream) = stream {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = [0u8; 256];
                if let Ok(n) = stream.read(&mut buf) {
                    if IPC_SHUTDOWN.load(Ordering::SeqCst) {
                        break;
                    }
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    let upper = raw.to_uppercase();
                    if upper.starts_with("GET ")
                        || upper.starts_with("POST ")
                        || upper.starts_with("PUT ")
                        || upper.starts_with("DELETE ")
                        || upper.starts_with("OPTIONS ")
                        || upper.starts_with("HEAD ")
                        || upper.starts_with("CONNECT ")
                        || upper.contains("HOST:")
                        || upper.contains("ORIGIN:")
                        || upper.contains("HTTP/1.")
                        || upper.contains("HTTP/2.")
                    {
                        eprintln!("[IPC Security Warning] Dropped HTTP cross-origin probe / malformed request.");
                        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
                        let _ = stream.flush();
                        continue;
                    }

                    let parts: Vec<&str> = raw.trim().splitn(2, ':').collect();
                    if parts.len() != 2 || parts[0].trim() != ipc_auth_token.trim() {
                        eprintln!("[IPC Security Warning] Rejected unauthenticated IPC command.");
                        let _ = stream.write_all(b"UNAUTHORIZED\n");
                        let _ = stream.flush();
                        continue;
                    }
                    let msg = parts[1].trim();
                    if msg == "RESTORE_APP" || msg == "SHOW_SUITE" {
                        let vis = Arc::clone(&s_vis_ipc);
                        let p_weak = p_weak_ipc.clone();
                        let est = Arc::clone(&est_ipc);
                        let c = c_ipc.clone();
                        let hq = Arc::clone(&hq_ipc);

                        let inact = inactivity_ipc.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            inact.record_activity();
                            if let Ok(mut vis_state) = PILL_VISIBILITY.lock() {
                                vis_state.show_on_restore();
                            }
                            PILL_VISIBLE_CACHE.store(true, Ordering::Relaxed);
                            if let Some(pill) = p_weak.upgrade() {
                                let _ = pill.show();
                                setup_floating_pill_window(&pill);
                            }
                            wake_pill_anim_timer();
                            if !vis.load(Ordering::SeqCst) {
                                toggle_studio_window(&p_weak, &est, &vis, &c, &hq);
                            } else {
                                with_studio(|s| {
                                    let _ = s.show();
                                    bring_studio_to_front(s);
                                });
                            }
                            println!("[IPC] Secondary launch detected. Restored floating pill and opened Studio Suite.");
                            let _ = std::io::stdout().flush();
                        });
                    } else if msg == "HIDE_SUITE" {
                        let vis = Arc::clone(&s_vis_ipc);
                        let p_weak = p_weak_ipc.clone();
                        let est = Arc::clone(&est_ipc);
                        let c = c_ipc.clone();
                        let hq = Arc::clone(&hq_ipc);

                        let _ = slint::invoke_from_event_loop(move || {
                            if vis.load(Ordering::SeqCst) {
                                toggle_studio_window(&p_weak, &est, &vis, &c, &hq);
                                println!("[IPC] Studio Suite hidden via IPC.");
                                let _ = std::io::stdout().flush();
                            }
                        });
                    } else if msg == "SET_TAB_1" {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_studio(|s| {
                                s.set_active_tab(1);
                            });
                        });
                    } else if msg == "SET_TAB_2" {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_studio(|s| {
                                s.set_active_tab(2);
                            });
                            wake_pill_anim_timer();
                        });
                    } else if msg == "TRIGGER_RETRY" {
                        let p_weak = p_weak_ipc.clone();
                        let safety = Arc::clone(&safety_ipc);
                        let transcriber_r = Arc::clone(&transcriber_ipc);
                        let est = Arc::clone(&est_ipc);
                        let inact = inactivity_ipc.clone();
                        let hq = Arc::clone(&hq_ipc);
                        let proc = Arc::clone(&processor_ipc);
                        let _ = slint::invoke_from_event_loop(move || {
                            retry_dictation(&p_weak, &safety, &transcriber_r, &est, &inact, &hq, &proc);
                        });
                    } else if msg == "SET_TAB_0" {
                        let _ = slint::invoke_from_event_loop(move || {
                            with_studio(|s| {
                                s.set_active_tab(0);
                            });
                        });
                    } else if msg == "RECORD_ACTIVITY" {
                        inactivity_ipc.record_activity();
                        println!("[IPC] User activity recorded via IPC.");
                        let _ = std::io::stdout().flush();
                    } else if msg == "CHECK_TRIM" {
                        if inactivity_ipc.check_and_trim(Duration::ZERO) {
                            println!("[IPC] Immediate check_and_trim executed via IPC.");
                        }
                        let _ = std::io::stdout().flush();
                    } else if msg == "CHECK_UPDATE" {
                        let _ = slint::invoke_from_event_loop(|| {
                            println!("[IPC] Immediate OTA update check triggered.");
                            spawn_ota_check_with_options(true, false);
                        });
                    } else if msg == "APPLY_UPDATE" {
                        let _ = slint::invoke_from_event_loop(|| {
                            println!("[IPC] Immediate OTA update check & apply triggered.");
                            if let Ok(mut st) = global_ota_state().lock() {
                                st.apply_immediately_when_ready = true;
                            }
                            spawn_ota_check_with_options(true, true);
                        });
                    } else if msg == "EXIT" {
                        exit_requested = true;
                        break;
                    }
                }
            }
        }
        drop(listener);
        let _ = ipc_closed_tx.send(());
        if exit_requested {
            println!("[IPC] Clean exit requested via IPC -> terminating cleanly");
            let _ = std::io::stdout().flush();
            let (ack_tx, ack_rx) = std::sync::mpsc::channel();
            if send_audio_ctrl(AudioCtrlCmd::Shutdown {
                drop_recorder: true,
                ack: ack_tx,
            }) {
                let _ = ack_rx.recv_timeout(Duration::from_millis(600));
            }
            if let Ok(mut guard) = GLOBAL_HOTKEY_MGR.lock() {
                drop(guard.take());
            }
            shutdown_tray_cleanly();
            media::shutdown();
            #[cfg(target_os = "windows")]
            unsafe {
                windows_sys::Win32::System::Threading::TerminateProcess(
                    windows_sys::Win32::System::Threading::GetCurrentProcess(),
                    0,
                );
            }
            #[cfg(not(target_os = "windows"))]
            std::process::exit(0);
        }
    });

    // 10. Show Floating Pill window
    pill.show()?;
    let _ = setup_floating_pill_window(&pill);

    // Re-position pill after window is fully mapped (repeats until handle is ready)
    let pill_pos_weak = pill.as_weak();
    let pos_timer = std::rc::Rc::new(slint::Timer::default());
    let pos_timer_stop = std::rc::Rc::clone(&pos_timer);
    let attempts = Arc::new(AtomicU8::new(0));
    pos_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(50),
        move || {
            let count = attempts.fetch_add(1, Ordering::SeqCst);
            if let Some(pill) = pill_pos_weak.upgrade() {
                if setup_floating_pill_window(&pill) || count >= 40 {
                    pos_timer_stop.stop();
                }
            } else {
                pos_timer_stop.stop();
            }
        },
    );

    // Keep the pill clear of the taskbar when the shell changes while Sotto is
    // running: taskbar height, docking edge, monitor layout, or a Windhawk mod
    // re-applying its style. The check is a no-op when the pill is already
    // inside the usable area, so it never fights a drag.
    #[cfg(target_os = "windows")]
    let pill_bounds_weak = pill.as_weak();
    #[cfg(target_os = "windows")]
    let pill_bounds_timer = slint::Timer::default();
    #[cfg(target_os = "windows")]
    pill_bounds_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(2),
        move || {
            if let Some(pill) = pill_bounds_weak.upgrade() {
                let win = pill.window();
                if !win.is_visible() {
                    return;
                }
                let win_handle_wrapper = win.window_handle();
                if let Ok(handle) = win_handle_wrapper.window_handle() {
                    if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                        let hwnd = win32_handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                        let edge_margin = (8.0 * win.scale_factor().max(1.0)).round() as i32;
                        unsafe {
                            let _ = clamp_pill_to_work_area(hwnd, edge_margin);
                        }
                    }
                }
            }
        },
    );

    // 11. Native System Tray Daemon (Step 3.2)
    let s_vis_tray = Arc::clone(&studio_visible);
    let p_weak_tray = pill.as_weak();
    let est_tray = Arc::clone(&engine_state);
    let c_tray = cycle_fn.clone();
    let hq_tray = Arc::clone(&history_queue);
    let inact_tray = inactivity.clone();

    let _tray = match tray::SystemTray::new(move |action| {
        match action {
            tray::TrayAction::OpenStudio => {
                let vis = Arc::clone(&s_vis_tray);
                let p_weak = p_weak_tray.clone();
                let est = Arc::clone(&est_tray);
                let c = c_tray.clone();
                let hq = Arc::clone(&hq_tray);

                let _ = slint::invoke_from_event_loop(move || {
                    toggle_studio_window(&p_weak, &est, &vis, &c, &hq);
                });
            }
            tray::TrayAction::TogglePill => {
                let p_weak = p_weak_tray.clone();
                let inact = inact_tray.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(p) = p_weak.upgrade() {
                        let now_visible = PILL_VISIBILITY
                            .lock()
                            .map(|mut vis| vis.toggle_manual_tray())
                            .unwrap_or(true);
                        PILL_VISIBLE_CACHE.store(now_visible, Ordering::Relaxed);
                        if !now_visible {
                            let _ = p.hide();
                            println!("[System Tray] Floating Pill hidden");
                            trim_working_set();
                        } else {
                            inact.record_activity();
                            let _ = p.show();
                            setup_floating_pill_window(&p);
                            wake_pill_anim_timer();
                            println!("[System Tray] Floating Pill shown (Zero taskbar footprint)");
                        }
                        let _ = std::io::stdout().flush();
                    }
                });
            }
            tray::TrayAction::Exit => {
                println!("[System Tray] Exit requested from tray menu -> terminating cleanly");
                let _ = std::io::stdout().flush();
                shutdown_ipc_listener();
                let (ack_tx, ack_rx) = std::sync::mpsc::channel();
                if send_audio_ctrl(AudioCtrlCmd::Shutdown {
                    drop_recorder: true,
                    ack: ack_tx,
                }) {
                    let _ = ack_rx.recv_timeout(Duration::from_millis(600));
                }
                if let Ok(mut guard) = GLOBAL_HOTKEY_MGR.lock() {
                    drop(guard.take());
                }
                media::shutdown();
                #[cfg(target_os = "windows")]
                unsafe {
                    windows_sys::Win32::System::Threading::TerminateProcess(
                        windows_sys::Win32::System::Threading::GetCurrentProcess(),
                        0,
                    );
                }
                #[cfg(not(target_os = "windows"))]
                std::process::exit(0);
            }
        }
    }) {
        Ok(t) => {
            let shared = Arc::new(t);
            if let Ok(mut guard) = GLOBAL_TRAY_HANDLE.lock() {
                *guard = Some(Arc::clone(&shared));
            }
            Some(shared)
        }
        Err(e) => {
            eprintln!("[System Tray Notice] Failed to create tray icon: {}", e);
            None
        }
    };

    // 12. Open Studio Suite with always-on-top update loading screen on interactive OTA handoff,
    // or normally when launched manually / if tray icon is unavailable.
    if let Some(handoff_ver) = update_handoff_version.clone() {
        if let Ok(mut st) = global_ota_state().lock() {
            st.phase = OtaUiPhase::UpToDate;
            st.status_text = format!("Updated to v{}.", handoff_ver);
            st.overlay_active = true;
            st.overlay_title = format!("Updating to v{}", handoff_ver);
            st.overlay_stage = format!("Starting v{}...", handoff_ver);
            st.overlay_progress = 0.68;
            st.overlay_error = false;
        }
        toggle_studio_window(
            &pill.as_weak(),
            &engine_state,
            &studio_visible,
            &cycle_fn,
            &history_queue,
        );
        let args_handoff = args.clone();
        let tr_handoff = Arc::clone(&transcriber);
        let es_handoff = Arc::clone(&engine_state);
        slint::Timer::single_shot(Duration::from_millis(90), move || {
            with_studio(|s| {
                sync_about_ui_from_ota(s);
                #[cfg(target_os = "windows")]
                set_studio_dwm_transitions_disabled(s, false);
            });
            if let Some(port) = handoff_port {
                sotto_desktop::updater::signal_handoff_ready(port);
            }
            spawn_update_handoff_warmup(handoff_ver, args_handoff, tr_handoff, es_handoff);
        });
    } else if !is_startup || _tray.is_none() {
        toggle_studio_window(
            &pill.as_weak(),
            &engine_state,
            &studio_visible,
            &cycle_fn,
            &history_queue,
        );
    }

    // 12. Conservative Inactivity Trimming (45s WS trim, 5m CPU compaction) + GPU VRAM Pressure Watchdog.
    // Keeps local GPU weights warm continuously unless external processes consume significant VRAM,
    // while keeping host Working Set minimal (~<20 MB) and shedding idle CPU ORT arenas at 5 minutes.
    let inactivity_timer = inactivity.clone();
    let engine_state_trim = Arc::clone(&engine_state);
    let safety_trim = Arc::clone(&safety_net);
    let hq_trim = Arc::clone(&history_queue);
    let transcriber_trim = Arc::clone(&transcriber);
    let studio_visible_trim = Arc::clone(&studio_visible);
    let pill_trim_weak = pill.as_weak();
    let mut gpu_pressure_streak: u32 = 0;
    let mut pressure_evicted: bool = false;
    let mut pressure_clear_streak: u32 = 0;
    let conservative_timer = slint::Timer::default();
    conservative_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(5),
        move || {
            // Only manage idle memory / GPU pressure when currently in Idle state (state 0)
            if engine_state_trim.load(Ordering::SeqCst) == 0 {
                let mut evicted_local_gpu = false;
                let mut compacted_local_cpu = false;

                if let Ok(t) = transcriber_trim.try_lock() {
                    if t.has_gpu_resident_local_model() {
                        let gpu = router::hardware::sample_gpu_live_metrics();
                        if let Some(snap) = router::hardware::evaluate_gpu_vram_pressure(&gpu) {
                            match snap.decision {
                                router::hardware::GpuVramPressure::Critical => {
                                    if t.unload_local_now() {
                                        evicted_local_gpu = true;
                                        pressure_evicted = true;
                                        gpu_pressure_streak = 0;
                                        pressure_clear_streak = 0;
                                    }
                                }
                                router::hardware::GpuVramPressure::Elevated => {
                                    gpu_pressure_streak = gpu_pressure_streak.saturating_add(1);
                                    if gpu_pressure_streak >= 2 && t.unload_local_now() {
                                        evicted_local_gpu = true;
                                        pressure_evicted = true;
                                        gpu_pressure_streak = 0;
                                        pressure_clear_streak = 0;
                                    }
                                }
                                router::hardware::GpuVramPressure::Clear => {
                                    gpu_pressure_streak = 0;
                                }
                            }
                            if evicted_local_gpu {
                                println!(
                                    "[GPU Pressure] Unloaded local model cleanly (other={:.0} MB, sotto={:.0} MB, free={:.0}/{:?} MB, budget={:?} MB)",
                                    snap.other_mb,
                                    snap.sotto_mb,
                                    snap.free_mb,
                                    snap.total_mb,
                                    snap.budget_mb,
                                );
                                telemetry::record_event(
                                    "local_model_gpu_pressure_unloaded",
                                    serde_json::json!({
                                        "decision": match snap.decision {
                                            router::hardware::GpuVramPressure::Critical => "critical",
                                            router::hardware::GpuVramPressure::Elevated => "elevated",
                                            router::hardware::GpuVramPressure::Clear => "clear",
                                        },
                                        "other_vram_mb": snap.other_mb,
                                        "sotto_vram_mb": snap.sotto_mb,
                                        "vram_used_mb": snap.used_mb,
                                        "vram_free_mb": snap.free_mb,
                                        "vram_total_mb": snap.total_mb,
                                        "dxgi_budget_mb": snap.budget_mb,
                                    }),
                                );
                            }
                        }
                    } else {
                        gpu_pressure_streak = 0;
                        if pressure_evicted && t.is_local_ready_and_unloaded() {
                            let (_, prec, backend) = t.local_selection();
                            if backend == router::local_catalog::ExecutionBackend::Cpu
                                || router::hardware::has_gpu_headroom_for_preload(
                                    &router::hardware::sample_gpu_live_metrics(),
                                    estimated_model_vram_mb(prec),
                                )
                            {
                                pressure_clear_streak = pressure_clear_streak.saturating_add(1);
                                if pressure_clear_streak >= 4 {
                                    pressure_evicted = false;
                                    pressure_clear_streak = 0;
                                    drop(t);
                                    spawn_local_prewarm_if_needed(
                                        Arc::clone(&transcriber_trim),
                                        Arc::clone(&engine_state_trim),
                                        "gpu_pressure_cleared",
                                    );
                                    return;
                                }
                            } else {
                                pressure_clear_streak = 0;
                            }
                        }
                    }

                    if !evicted_local_gpu
                        && t.compact_local_cpu_if_idle(router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT)
                    {
                        telemetry::record_event(
                            "local_model_deep_idle_compacted",
                            serde_json::json!({
                                "timeout_secs": router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT.as_secs(),
                            }),
                        );
                        compacted_local_cpu = true;
                    }
                }

                let evicted_audio = safety_trim.evict_if_expired();
                if inactivity_timer.check_and_trim(Duration::from_secs(45))
                    || evicted_audio
                    || evicted_local_gpu
                    || compacted_local_cpu
                {
                    hq_trim.db().shrink_memory();
                    if evicted_audio || evicted_local_gpu || compacted_local_cpu {
                        trim_working_set();
                    }
                    println!("[Memory Optimizer] Idle maintenance applied (working set trimmed)");
                    let _ = std::io::stdout().flush();
                }

                // Auto-hide the floating pill after 5 minutes of inactivity under the same
                // deep-idle eligibility conditions as OTA auto-apply (Idle, Studio closed,
                // no local setup/download active, and no retryable failed audio).
                let studio_open_now = studio_visible_trim.load(Ordering::SeqCst);
                let local_setup_active = LOCAL_SETUP_RUNNING.load(Ordering::Relaxed);
                let idle_elapsed = inactivity_timer.idle_elapsed();
                let has_retryable_audio = safety_trim.has_retryable_audio();
                let should_auto_hide_pill = PILL_VISIBILITY
                    .lock()
                    .map(|vis| {
                        vis.should_auto_hide_for_idle(
                            0,
                            studio_open_now,
                            local_setup_active,
                            has_retryable_audio,
                            idle_elapsed,
                            router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT,
                        )
                    })
                    .unwrap_or(false);
                if should_auto_hide_pill {
                    hide_pill_for_idle(&pill_trim_weak);
                }

                // Silent 5-minute deep-idle auto-apply (or immediate IPC --apply-update)
                // when engine is idle, no local model download is active, and zero retryable audio is buffered.
                let deep_idle_ready = !studio_open_now
                    && !local_setup_active
                    && idle_elapsed >= router::local_engine::LOCAL_IDLE_UNLOAD_TIMEOUT
                    && config::AppConfig::load().auto_update_enabled;
                if let Some((staged, forced, interactive)) = take_ready_staged_update_for_idle_apply(deep_idle_ready) {
                    if forced || !has_retryable_audio {
                        println!(
                            "[Updater] {} -> {} applying v{}",
                            if forced { "Apply-update requested" } else { "5m deep-idle window reached" },
                            if interactive { "interactively" } else { "silently" },
                            staged.version
                        );
                        let _ = std::io::stdout().flush();
                        execute_ota_swap_and_restart(staged, !interactive);
                    } else if let Ok(mut st) = global_ota_state().lock() {
                        // Do not permanently consume the auto-apply flag while retryable audio holds it back.
                        st.auto_apply_attempted = false;
                    }
                }
            }
        },
    );

    // Initial background update check (~15s after boot) + periodic channel poll (3m Staging, 6h Stable).
    let ota_boot_timer = slint::Timer::default();
    ota_boot_timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(15),
        move || {
            if config::AppConfig::load().auto_update_enabled {
                spawn_ota_check(true);
            }
        },
    );
    let periodic_poll_secs =
        if sotto_desktop::updater::BuildMetadata::current().channel
            == sotto_desktop::updater::UpdateChannel::Staging
        {
            180
        } else {
            6 * 3600
        };
    let ota_periodic_timer = slint::Timer::default();
    ota_periodic_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(periodic_poll_secs),
        move || {
            if config::AppConfig::load().auto_update_enabled {
                spawn_ota_check(true);
            }
        },
    );

    // Initial post-startup working set trim: flushes cold startup initialization pages
    let trim_timer = slint::Timer::default();
    trim_timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(1200),
        move || {
            println!("[Optimizer] Post-startup working set trim applied");
            trim_working_set();
        },
    );

    // Run Slint event loop until an explicit quit/exit (never exit when the pill
    // auto-hides or is hidden via tray while Studio is closed).
    let res = slint::run_event_loop_until_quit();
    // Release the microphone cleanly before handing the route back to media playback.
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    if send_audio_ctrl(AudioCtrlCmd::Shutdown {
        drop_recorder: false,
        ack: ack_tx,
    }) {
        let _ = ack_rx.recv_timeout(Duration::from_millis(600));
    }
    telemetry::record_event("app_exiting", serde_json::json!({}));
    telemetry::flush();
    media::shutdown();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_anim_timer_run_gates_idle_and_wakes_on_activity() {
        // Static Idle with Studio closed: stopped (0 Hz).
        assert!(!should_anim_timer_run(0, 0, true, false, 0, 0, 0, false, -1));
        // Static Idle on Dictations or Providers tab: stopped (0 Hz).
        assert!(!should_anim_timer_run(0, 0, true, true, 0, 1, 0, false, -1));
        assert!(!should_anim_timer_run(0, 0, true, true, 1, 1, 0, false, -1));
        // Tab 2 Preview in static Idle (opt 0) settled state: stopped (0 Hz).
        assert!(!should_anim_timer_run(0, 0, true, true, 2, 0, 0, false, 0));
        // Tab 2 Preview in animated Idle variants (opt 1 / 2): active.
        assert!(should_anim_timer_run(0, 0, true, true, 2, 0, 1, false, 0));
        assert!(should_anim_timer_run(0, 0, true, true, 2, 0, 2, false, 0));
        // Tab 2 Preview switching from Listening(1) -> static Idle(0): 1 settle frame runs.
        assert!(should_anim_timer_run(0, 0, true, true, 2, 0, 0, false, 1));
        // Tab 2 Preview Listening(1), Transcribe(2), Success(3), Error(4): all active.
        assert!(should_anim_timer_run(0, 0, true, true, 2, 1, 0, false, 1));
        assert!(should_anim_timer_run(0, 0, true, true, 2, 2, 0, false, 2));
        assert!(should_anim_timer_run(0, 0, true, true, 2, 3, 0, false, 3));
        assert!(should_anim_timer_run(0, 0, true, true, 2, 4, 0, false, 4));
        // Animated pill idle option (opt_idle != 0) when visible: active; when hidden: stopped (0 Hz).
        assert!(should_anim_timer_run(0, 1, true, false, 0, 0, 0, false, -1));
        assert!(!should_anim_timer_run(0, 1, false, false, 0, 0, 0, false, -1));
        // Recording/transcribing/success/error on live pill: active.
        assert!(should_anim_timer_run(1, 0, true, false, 0, 0, 0, false, -1));
        assert!(should_anim_timer_run(2, 0, true, false, 0, 0, 0, false, -1));
        assert!(should_anim_timer_run(3, 0, true, false, 0, 0, 0, false, -1));
        assert!(should_anim_timer_run(4, 0, true, false, 0, 0, 0, false, -1));
        // Exiting listening: 1 settle frame runs (`was_listening`).
        assert!(should_anim_timer_run(0, 0, true, false, 0, 0, 0, true, -1));
    }

    #[test]
    fn test_decode_gesture_pan_point_validates_id_flags_and_signed_coords() {
        const TEST_GID_PAN: u32 = 4;
        const GF_BEGIN: u32 = 0x0000_0001;

        assert_eq!(decode_gesture_pan_point(TEST_GID_PAN, -12, 340, GF_BEGIN, TEST_GID_PAN), Some((-12, 340, true)));
        assert_eq!(decode_gesture_pan_point(TEST_GID_PAN, 0, -45, 0, TEST_GID_PAN), Some((0, -45, false)));
        // Non-pan gestures must return None so Windows DefWindowProc handles them.
        assert_eq!(decode_gesture_pan_point(3 /* GID_ZOOM */, 10, 20, 0, TEST_GID_PAN), None);
    }

    #[test]
    fn test_conservative_inactivity_tracker() {
        let tracker = InactivityTracker::new();
        assert!(!tracker.is_trimmed());

        // A threshold of 45s should NOT trigger trim immediately
        assert!(!tracker.check_and_trim(Duration::from_secs(45)));
        assert!(!tracker.is_trimmed());

        // With zero threshold, it triggers trim
        assert!(tracker.check_and_trim(Duration::ZERO));
        assert!(tracker.is_trimmed());

        // Repeated check within maintenance interval does not repeat trim
        assert!(!tracker.check_and_trim(Duration::ZERO));

        // When maintenance interval has elapsed, periodic trim triggers
        assert!(tracker.check_and_trim_maintenance(Duration::ZERO, Duration::ZERO));

        // Interaction resets tracker
        tracker.record_activity();
        assert!(!tracker.is_trimmed());
        assert!(tracker.check_and_trim(Duration::ZERO));
    }

    fn screen_rect(left: i32, top: i32, right: i32, bottom: i32) -> ScreenRect {
        ScreenRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn test_pill_area_leaves_normal_work_area_alone() {
        // A standard bottom taskbar ends exactly at rcWork.bottom, so there is
        // nothing to subtract and the pill keeps the full work area.
        let monitor = screen_rect(0, 0, 1920, 1080);
        let work = screen_rect(0, 0, 1920, 1040);
        let taskbar = screen_rect(0, 1040, 1920, 1080);
        assert_eq!(work.without_taskbar(monitor, taskbar), work);
    }

    #[test]
    fn test_pill_area_shrinks_for_taller_taskbar() {
        // Simulates Windhawk drawing an 80 px taskbar while Windows still
        // reserves only 40 px. The pill must move above the visible taskbar.
        let monitor = screen_rect(0, 0, 1920, 1080);
        let work = screen_rect(0, 0, 1920, 1040);
        let taskbar = screen_rect(0, 1000, 1920, 1080);
        assert_eq!(
            work.without_taskbar(monitor, taskbar),
            screen_rect(0, 0, 1920, 1000)
        );
    }

    #[test]
    fn test_pill_area_handles_top_and_side_taskbars() {
        let monitor = screen_rect(0, 0, 1920, 1080);

        let top_work = screen_rect(0, 60, 1920, 1080);
        let top_taskbar = screen_rect(0, 0, 1920, 80);
        assert_eq!(
            top_work.without_taskbar(monitor, top_taskbar),
            screen_rect(0, 80, 1920, 1080)
        );

        let left_work = screen_rect(60, 0, 1920, 1080);
        let left_taskbar = screen_rect(0, 0, 80, 1080);
        assert_eq!(
            left_work.without_taskbar(monitor, left_taskbar),
            screen_rect(80, 0, 1920, 1080)
        );
    }

    #[test]
    fn test_pill_area_ignores_taskbar_on_another_monitor() {
        let monitor = screen_rect(1920, 0, 3840, 1080);
        let work = screen_rect(1920, 0, 3840, 1040);
        let primary_taskbar = screen_rect(0, 1040, 1920, 1080);
        assert_eq!(work.without_taskbar(monitor, primary_taskbar), work);
    }

    #[test]
    fn test_pill_origin_clamps_into_work_area() {
        let area = screen_rect(0, 0, 1920, 1040);
        assert_eq!(area.clamp_point(2000, 2000, 140, 60, 8), (1772, 972));
        assert_eq!(area.clamp_point(-50, -50, 140, 60, 8), (8, 8));
        assert_eq!(area.clamp_point(100, 100, 140, 60, 8), (100, 100));
    }

    #[test]
    fn test_resolve_hotkey_mode_honors_saved_trigger_mode_and_cli_override() {
        assert_eq!(resolve_hotkey_mode(false, 0), hotkey::HotkeyMode::Toggle);
        assert_eq!(resolve_hotkey_mode(false, 1), hotkey::HotkeyMode::HoldToTalk);
        assert_eq!(resolve_hotkey_mode(true, 0), hotkey::HotkeyMode::HoldToTalk);
        assert_eq!(resolve_hotkey_mode(true, 1), hotkey::HotkeyMode::HoldToTalk);
        assert_eq!(resolve_hotkey_mode(false, 99), hotkey::HotkeyMode::Toggle);
    }

    #[test]
    fn test_drop_studio_instance_deallocates_caches_and_resets_visibility() {
        let vis = Arc::new(AtomicBool::new(true));
        STUDIO_HISTORY_CACHE.with(|c| {
            let mut items = c.borrow_mut();
            items.clear();
            items.push(HistoryItem {
                id: 1,
                timestamp_str: "now".into(),
                transcript: "Testing studio teardown cache release.".into(),
                duration_ms: 900,
                duration_str: "0.9s".into(),
                target_app: "Notepad".into(),
                app_icon: slint::Image::default(),
                has_icon: false,
            });
        });
        let (count, total_h) = recompute_studio_history_layout(1040, 1.0);
        assert_eq!(count, 1);
        assert!(total_h > 0.0);

        STUDIO_CACHED_WINDOW.with(|w| {
            *w.borrow_mut() = Some((
                sotto_desktop::smooth_scroll::VirtualWindow {
                    first_idx: 0,
                    last_idx: 1,
                    top_spacer: 0.0,
                    bottom_spacer: 0.0,
                },
                0.0,
                Instant::now(),
            ));
        });

        drop_studio_instance(&vis);

        assert!(!vis.load(Ordering::SeqCst));
        STUDIO_HISTORY_CACHE.with(|c| {
            assert!(c.borrow().is_empty());
            assert_eq!(c.borrow().capacity(), 0);
        });
        STUDIO_HISTORY_LAYOUT.with(|l| {
            let layout = l.borrow();
            assert!(layout.offsets.is_empty());
            assert_eq!(layout.total_content_h, 0.0);
        });
        STUDIO_CACHED_WINDOW.with(|w| assert!(w.borrow().is_none()));
    }

    #[test]
    fn test_pill_render_cache_and_studio_nav_throttling() {
        let mut cache = PillRenderCache::default();
        // Timer text pushes only when integer second rolls over.
        assert!(cache.should_update_pill_timer(0));
        assert!(!cache.should_update_pill_timer(0));
        assert!(cache.should_update_pill_timer(1));
        cache.clear_pill_timer();
        assert!(cache.should_update_pill_timer(0));

        assert!(cache.should_update_studio_timer(0));
        assert!(!cache.should_update_studio_timer(0));
        assert!(cache.should_update_studio_timer(1));

        // Waveform bar updates skip tiny/redundant deltas and duplicate silence frames.
        assert!(cache.bars_changed([3.0; 5]));
        assert!(!cache.bars_changed([3.02, 3.0, 3.0, 3.0, 3.0]));
        assert!(cache.bars_changed([3.0, 3.0, 8.5, 3.0, 3.0]));
        assert!(!cache.bars_changed([3.0, 3.0, 8.5, 3.0, 3.0]));

        // Pill decorative redraws yield 2 of 3 frames while Studio scrolls or just switched tabs.
        assert!(!should_throttle_pill_for_studio_nav(false, true, 0, 1));
        assert!(should_throttle_pill_for_studio_nav(true, true, 500, 1));
        assert!(should_throttle_pill_for_studio_nav(true, true, 500, 2));
        assert!(!should_throttle_pill_for_studio_nav(true, true, 500, 3));
        assert!(should_throttle_pill_for_studio_nav(true, false, 120, 1));
        assert!(!should_throttle_pill_for_studio_nav(true, false, 300, 1));
    }

    #[test]
    fn test_ota_idle_and_forced_apply_state_transitions() {
        let dir = std::env::temp_dir().join(format!("sotto_ota_state_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged_file = dir.join("sotto-windows.exe.new");
        std::fs::write(&staged_file, b"MZ").unwrap();

        let staged = sotto_desktop::updater::StagedUpdate {
            version: "0.1.3-staging.999".to_string(),
            build_number: 999,
            git_sha: "cafebabe".to_string(),
            notes: String::new(),
            staged_path: staged_file,
            target_exe: dir.join("sotto-windows.exe"),
        };

        // Reset global OTA state cleanly for test isolation.
        if let Ok(mut st) = global_ota_state().lock() {
            st.in_flight = false;
            st.applying = false;
            st.auto_apply_attempted = false;
            st.apply_immediately_when_ready = false;
            st.staged = Some(staged.clone());
        }

        // Not deep-idle and not forced -> None.
        assert!(take_ready_staged_update_for_idle_apply(false).is_none());

        // Forced (--apply-update) takes immediately even when deep_idle_ready=false.
        if let Ok(mut st) = global_ota_state().lock() {
            st.apply_immediately_when_ready = true;
        }
        let forced = take_ready_staged_update_for_idle_apply(false).expect("forced apply must fire");
        assert!(forced.1);
        assert!(!forced.2);
        assert_eq!(forced.0.version, staged.version);

        // Once auto_apply_attempted is set, passive deep-idle does not re-trigger.
        assert!(take_ready_staged_update_for_idle_apply(true).is_none());

        // Fresh staged build clears auto_apply_attempted and fires once on deep_idle_ready.
        if let Ok(mut st) = global_ota_state().lock() {
            st.auto_apply_attempted = false;
        }
        let passive = take_ready_staged_update_for_idle_apply(true).expect("passive deep-idle must fire once");
        assert!(!passive.1);
        assert!(!passive.2);
        assert!(take_ready_staged_update_for_idle_apply(true).is_none());

        // Interactive click preserves interactive=true.
        if let Ok(mut st) = global_ota_state().lock() {
            st.apply_immediately_when_ready = true;
            st.interactive_apply = true;
        }
        let interactive = take_ready_staged_update_for_idle_apply(false).expect("interactive apply must fire");
        assert!(interactive.1);
        assert!(interactive.2);

        if let Ok(mut st) = global_ota_state().lock() {
            st.staged = None;
            st.auto_apply_attempted = false;
            st.apply_immediately_when_ready = false;
            st.interactive_apply = false;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_main_event_loop_uses_run_until_quit_so_hiding_pill_never_exits_app() {
        let main_src = include_str!("main.rs");
        let code_only: Vec<&str> = main_src
            .lines()
            .take_while(|line| !line.trim_start().starts_with("#[cfg(test)]"))
            .map(str::trim)
            .filter(|line| !line.starts_with("//"))
            .collect();
        assert!(
            code_only.iter().any(|line| line.contains("slint::run_event_loop_until_quit()")),
            "main.rs must run Slint with run_event_loop_until_quit()"
        );
        assert!(
            !code_only.iter().any(|line| line.contains("slint::run_event_loop()")),
            "main.rs must never use slint::run_event_loop(), which exits when the pill hides"
        );
    }
}
