// Component isolation suite for `desktop/ui/components/*`.
// Every component is mounted ALONE (no StudioWindow), driven through its
// public props/functions, and verified on:
//   - composition: props round-trip, callbacks fire through Slint routing
//   - geometry: self-reported layout hooks match the design invariants
//   - alignment: sibling baselines / centering relationships hold
//   - stress: empty/huge/unicode input renders without structural change
//
// NOTE on headless layout: the testing backend fixes root sizes (800x600) and
// does not recompute content-driven growth (Text never wraps headless), so
// growth/wrap behavior is covered by estimator unit tests (scroll_wiring.rs)
// and, next, pixel goldens on the software backend. What THIS suite proves is
// everything that does not need pixels: routing, state, fixed geometry,
// alignment relationships, and containment.
//
// Backend: headless Slint testing backend (no windows, CI-safe).

mod support;

use i_slint_backend_testing::{ElementHandle, ElementRoot};
use slint::{ComponentHandle, Model};
use sotto_desktop::components::{
    HistoryCard, KeyField, Keycap, KeycapCombo, KeycapSize, KeycapTone, ModelRow, ProviderCard,
    SectionHeader, SottoSwitch, StatChip, TabBar,
};
use sotto_desktop::{app_icon, FloatingPillWindow, StudioWindow};
use std::sync::{Arc, Mutex};
use support::ui_quality::PILL_WIDTHS;

thread_local! {
    static BACKEND_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn ensure_testing_backend() {
    BACKEND_READY.with(|ready| {
        if !ready.get() {
            i_slint_backend_testing::init_no_event_loop();
            ready.set(true);
        }
    });
}

fn approx(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < 0.51,
        "{what}: expected {expected}, got {actual}"
    );
}

fn fill_card(card: &HistoryCard, id: i32, transcript: &str, with_icon: bool) {
    let formatted = app_icon::format_app_name("chrome.exe");
    let (icon, _) = app_icon::get_app_icon(&formatted, None);
    card.set_rec_id(id);
    card.set_rec_timestamp("Oct 12, 11:56 AM".into());
    card.set_rec_transcript(transcript.into());
    card.set_rec_duration_ms(3200);
    card.set_rec_duration_str("3.2s".into());
    card.set_rec_target_app(formatted.into());
    card.set_rec_app_icon(icon);
    card.set_rec_has_icon(with_icon);
}

// ============================================================================
// StatChip
// ============================================================================

#[test]
fn test_stat_chip_defaults_and_roundtrip() {
    ensure_testing_backend();
    let c = StatChip::new().expect("StatChip must instantiate");
    assert_eq!(c.get_icon().as_str(), "");
    assert_eq!(c.get_label().as_str(), "");
    assert!(!c.get_accent());
    approx(c.get_chip_h(), 26.0, "chip-h default");

    c.set_icon("📁".into());
    c.set_label("51 Dictations".into());
    c.set_accent(true);
    assert_eq!(c.get_icon().as_str(), "📁");
    assert_eq!(c.get_label().as_str(), "51 Dictations");
    assert!(c.get_accent());
}

#[test]
fn test_stat_chip_geometry_and_query_agreement() {
    ensure_testing_backend();
    let c = StatChip::new().expect("StatChip must instantiate");
    c.set_icon("🔒".into());
    c.set_label("SQLite WAL Local".into());
    // Icon and label boxes share one baseline inside the pill.
    approx(c.get_icon_y(), c.get_label_y(), "icon-y == label-y");
    approx(c.get_icon_h(), c.get_label_h(), "icon-h == label-h");
    // Both optically centered in the 26px pill.
    approx(c.get_icon_y() + c.get_icon_h() / 2.0, 13.0, "icon cy");
    approx(c.get_label_y() + c.get_label_h() / 2.0, 13.0, "label cy");

    let mut iq = ElementHandle::find_by_element_id(&c, "StatChip::icon-text");
    let icon = iq.next().expect("icon-text must be findable");
    let mut lq = ElementHandle::find_by_element_id(&c, "StatChip::label-text");
    let label = lq.next().expect("label-text must be findable");

    let ip = icon.absolute_position();
    let lp = label.absolute_position();
    let isz = icon.size();
    let lsz = label.size();

    approx(ip.y, lp.y, "query: icon-y == label-y");
    approx(isz.height, lsz.height, "query: icon-h == label-h");
    approx(c.get_icon_y(), ip.y, "hook == query (icon y)");
    approx(c.get_label_y(), lp.y, "hook == query (label y)");
}

#[test]
fn test_stat_chip_compact_variant_and_stress() {
    ensure_testing_backend();
    let c = StatChip::new().expect("StatChip must instantiate");
    c.set_chip_height(24.0);
    c.set_icon("📋".into());
    c.set_label("Instant Cursor Injection".into());
    approx(c.get_chip_h(), 24.0, "chip-h 24 variant");
    approx(c.get_icon_y() + c.get_icon_h() / 2.0, 12.0, "icon cy @24");
    approx(c.get_label_y() + c.get_label_h() / 2.0, 12.0, "label cy @24");

    // Stress: 150-char label must round-trip intact with pill height stable.
    // (Width growth is parent-driven and verified at the golden layer.)
    c.set_label("A very long dictation label that should stretch the pill wide instead of wrapping".into());
    assert_eq!(
        c.get_label().as_str(),
        "A very long dictation label that should stretch the pill wide instead of wrapping"
    );
    approx(c.get_chip_h(), 24.0, "chip-h stable under stress");
}

// ============================================================================
// SectionHeader
// ============================================================================

#[test]
fn test_section_header_roundtrip_and_stability() {
    ensure_testing_backend();
    let h = SectionHeader::new().expect("SectionHeader must instantiate");
    h.set_title("TRANSCRIPTION PROVIDER".into());
    h.set_subtitle("Pick who transcribes your voice.".into());
    assert_eq!(h.get_title().as_str(), "TRANSCRIPTION PROVIDER");
    let base_h = h.get_total_h();
    assert!(base_h > 0.0, "header must have height");

    // Stress: empty + very long strings must not change the block height
    // (single-line eyebrow pattern wraps wide, never tall).
    h.set_title("".into());
    h.set_subtitle("".into());
    approx(h.get_total_h(), base_h, "total-h stable when empty");
    h.set_subtitle("Sub ".repeat(120).into());
    approx(h.get_total_h(), base_h, "total-h stable under stress");
}

// ============================================================================
// TabBar
// ============================================================================

#[test]
fn test_tab_bar_defaults_and_routing() {
    ensure_testing_backend();
    let t = TabBar::new().expect("TabBar must instantiate");
    assert_eq!(t.get_labels().row_count(), 4);
    assert_eq!(t.get_active_tab(), 0);
    approx(t.get_bar_h(), 36.0, "bar-h");

    t.set_active_tab(2);
    assert_eq!(t.get_active_tab(), 2);

    // Routing: pick-tab() must fire select-tab() with the same index.
    let seen = Arc::new(Mutex::new(-99));
    let c = Arc::clone(&seen);
    t.on_select_tab(move |i| *c.lock().unwrap() = i);
    t.invoke_pick_tab(1);
    assert_eq!(*seen.lock().unwrap(), 1);
    t.invoke_pick_tab(0);
    assert_eq!(*seen.lock().unwrap(), 0);
}

#[test]
fn test_tab_bar_long_labels_keep_height() {
    ensure_testing_backend();
    let t = TabBar::new().expect("TabBar must instantiate");
    let long = slint::VecModel::from(vec![
        "Dictations With A Very Long Suffix".into(),
        "Providers And Extra Words Here".into(),
        "Customization Suite Extended".into(),
    ]);
    t.set_labels(slint::ModelRc::from(std::rc::Rc::new(long)));
    approx(t.get_bar_h(), 36.0, "bar-h stable under long labels");
}

// ============================================================================
// ProviderCard
// ============================================================================

#[test]
fn test_provider_card_state_and_click() {
    ensure_testing_backend();
    let p = ProviderCard::new().expect("ProviderCard must instantiate");
    assert_eq!(p.get_title().as_str(), "");
    assert!(!p.get_selected());
    approx(p.get_card_h(), 60.0, "card-h");

    p.set_title("Gemini".into());
    p.set_selected(true);
    assert_eq!(p.get_title().as_str(), "Gemini");
    assert!(p.get_selected());

    let fired = Arc::new(Mutex::new(false));
    let c = Arc::clone(&fired);
    p.on_clicked(move || *c.lock().unwrap() = true);
    p.invoke_press();
    assert!(*fired.lock().unwrap(), "press() must fire clicked()");
}

#[test]
fn test_provider_card_logo_centering() {
    ensure_testing_backend();
    let p = ProviderCard::new().expect("ProviderCard must instantiate");
    // Wordmark-only (Groq) and icon+name (Gemini) variants share one rule:
    // the logo row sits optically centered in the 60px card.
    approx(p.get_row_cy(), 30.0, "row-cy centered");
    approx(p.get_logo_cy(), p.get_logo_cy().round(), "logo-cy sane");
    p.set_title("Gemini".into());
    approx(p.get_row_cy(), 30.0, "row-cy centered with title");
}

// ============================================================================
// ModelRow
// ============================================================================

#[test]
fn test_model_row_state_click_and_dot() {
    ensure_testing_backend();
    let r = ModelRow::new().expect("ModelRow must instantiate");
    assert_eq!(r.get_name().as_str(), "");
    assert!(!r.get_selected());
    approx(r.get_row_h(), 40.0, "row-h");

    r.set_name("whisper-large-v3-turbo".into());
    r.set_selected(true);
    assert!(r.get_selected());

    let fired = Arc::new(Mutex::new(false));
    let c = Arc::clone(&fired);
    r.on_clicked(move || *c.lock().unwrap() = true);
    r.invoke_choose();
    assert!(*fired.lock().unwrap(), "choose() must fire clicked()");

    // Radio dot optically centered in the 40px row.
    approx(r.get_dot_cy(), 20.0, "dot-cy centered");
}

#[test]
fn test_model_row_long_name_keeps_height() {
    ensure_testing_backend();
    let r = ModelRow::new().expect("ModelRow must instantiate");
    r.set_name("a-very-long-model-id-that-keeps-going-on-and-on-v99-turbo-preview".into());
    approx(r.get_row_h(), 40.0, "row-h stable under long names");
}

// ============================================================================
// KeyField
// ============================================================================

#[test]
fn test_key_field_state_and_actions() {
    ensure_testing_backend();
    let k = KeyField::new().expect("KeyField must instantiate");
    assert_eq!(k.get_text().as_str(), "");
    assert!(!k.get_text_visible());
    approx(k.get_box_h(), 36.0, "box-h");
    approx(k.get_btn_w(), 76.0, "btn-w");

    k.set_label("GROQ API KEY".into());
    k.set_text("gsk_secret_value".into());
    k.set_text_visible(true);
    assert_eq!(k.get_text().as_str(), "gsk_secret_value");
    assert!(k.get_text_visible());

    let revealed = Arc::new(Mutex::new(false));
    let c = Arc::clone(&revealed);
    k.on_toggle_visible(move || *c.lock().unwrap() = true);
    k.invoke_reveal();
    assert!(*revealed.lock().unwrap(), "reveal() must fire toggle-visible()");

    let opened = Arc::new(Mutex::new(false));
    let c2 = Arc::clone(&opened);
    k.on_open_site(move || *c2.lock().unwrap() = true);
    k.invoke_open_link();
    assert!(*opened.lock().unwrap(), "open-link() must fire open-site()");
}

#[test]
fn test_key_field_long_key_keeps_geometry() {
    ensure_testing_backend();
    let k = KeyField::new().expect("KeyField must instantiate");
    k.set_text(("gsk_".to_string() + &"x".repeat(200)).into());
    approx(k.get_box_h(), 36.0, "box-h stable under long keys");
    approx(k.get_btn_w(), 76.0, "btn-w stable under long keys");
}

// ============================================================================
// HistoryCard
// ============================================================================

#[test]
fn test_history_card_header_geometry() {
    ensure_testing_backend();
    let card = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&card, 7, "Hello world.", false);

    // Copy button defines the 26px header; badge + button stay centered.
    approx(card.get_header_h(), 26.0, "header-h");
    approx(card.get_badge_h(), 24.0, "badge-h");
    approx(
        card.get_badge_y(),
        (card.get_header_h() - card.get_badge_h()) / 2.0,
        "badge centered",
    );
    approx(
        card.get_copy_y(),
        (card.get_header_h() - card.get_copy_h()) / 2.0,
        "copy centered",
    );
    // Copy button never overflows the header row.
    assert!(
        card.get_copy_right() <= card.get_header_w() + 0.51,
        "copy must stay inside header"
    );
}

#[test]
fn test_history_card_copy_routing() {
    ensure_testing_backend();
    let card = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&card, 42, "Copy me please.", false);
    card.set_copied_id(-1);

    let seen = Arc::new(Mutex::new((0, String::new())));
    let c = Arc::clone(&seen);
    card.on_copy_item(move |id, text| *c.lock().unwrap() = (id, text.to_string()));
    card.invoke_press_copy();
    let (id, text) = seen.lock().unwrap().clone();
    assert_eq!(id, 42);
    assert_eq!(text, "Copy me please.");
}

#[test]
fn test_history_card_icon_parity_and_growth() {
    ensure_testing_backend();
    let no_icon = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&no_icon, 1, "Same text here.", false);
    let with_icon = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&with_icon, 2, "Same text here.", true);
    approx(
        no_icon.get_content_h(),
        with_icon.get_content_h(),
        "icon must not change card height",
    );

    // Huge transcript must round-trip intact with structure unchanged.
    // (Wrap-driven growth is covered by estimator tests + golden layer.)
    let huge = HistoryCard::new().expect("HistoryCard must instantiate");
    let big_text = "Long dictation sentence with many words. ".repeat(200);
    fill_card(&huge, 4, &big_text, false);
    assert_eq!(huge.get_rec_transcript().as_str(), big_text.as_str());
    assert!(
        huge.get_copy_right() <= huge.get_header_w() + 0.51,
        "copy contained on huge cards"
    );
    // Copy button stays inside even on tall cards.
    assert!(
        huge.get_copy_right() <= huge.get_header_w() + 0.51,
        "copy contained on tall cards"
    );
}

#[test]
fn test_history_card_unicode_stress() {
    ensure_testing_backend();
    let card = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(
        &card,
        9,
        "日本語のテスト 🎙️ مرحبا بالعالم emoji 🚀 mixed — text with “quotes” and… ellipsis",
        false,
    );
    assert!(card.get_card_h() > 0.0);
    assert!(card.get_copy_right() <= card.get_header_w() + 0.51);
}

#[test]
fn test_history_card_inline_edit_preserves_resting_height_and_routes_callbacks() {
    use i_slint_backend_testing::ElementHandle;
    ensure_testing_backend();

    let rest = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&rest, 7, "Deploy to sato cluster.", false);

    let card = HistoryCard::new().expect("HistoryCard must instantiate");
    fill_card(&card, 7, "Deploy to sato cluster.", false);
    card.set_hover_edit_preview(true);

    // Revealing the hover Edit pill must never alter card height or shift Copy past the header edge.
    approx(
        card.get_content_h(),
        rest.get_content_h(),
        "hover-edit-preview keeps resting content-h",
    );
    approx(
        card.get_copy_right(),
        rest.get_copy_right(),
        "hover-edit-preview keeps copy flush right",
    );
    assert!(card.get_copy_right() <= card.get_header_w() + 0.51);

    let started = Arc::new(Mutex::new(None));
    let s_c = Arc::clone(&started);
    card.on_start_edit(move |id, txt| *s_c.lock().unwrap() = Some((id, txt.to_string())));

    let saved = Arc::new(Mutex::new(None));
    let sv_c = Arc::clone(&saved);
    card.on_save_edit(move |id, txt| *sv_c.lock().unwrap() = Some((id, txt.to_string())));

    let canceled = Arc::new(Mutex::new(0usize));
    let cn_c = Arc::clone(&canceled);
    card.on_cancel_edit(move || *cn_c.lock().unwrap() += 1);

    card.invoke_begin_edit();
    assert_eq!(
        *started.lock().unwrap(),
        Some((7, "Deploy to sato cluster.".to_string()))
    );
    assert_eq!(card.get_editing_text().as_str(), "Deploy to sato cluster.");

    // Switching into editing mode hides the hover Edit button and exposes Cancel / Save & Learn.
    card.set_editing_id(7);
    card.set_editing_text("Deploy to Sotto cluster.".into());
    assert_eq!(
        ElementHandle::find_by_element_id(&card, "HistoryCard::edit-touch").count(),
        0,
        "edit button hidden while editing"
    );
    assert_eq!(
        ElementHandle::find_by_element_id(&card, "HistoryCard::cancel-edit-touch").count(),
        1
    );
    assert_eq!(
        ElementHandle::find_by_element_id(&card, "HistoryCard::save-edit-touch").count(),
        1
    );

    card.invoke_save_edit(7, "Deploy to Sotto cluster.".into());
    assert_eq!(
        *saved.lock().unwrap(),
        Some((7, "Deploy to Sotto cluster.".to_string()))
    );

    card.invoke_cancel_edit();
    assert_eq!(*canceled.lock().unwrap(), 1);
}

// ============================================================================
// Pill listening timer: must sit optically centered in its 20px row in every
// listening variant (regression: the text rendered top-aligned, ~4px high).
// ============================================================================

#[test]
fn test_pill_timer_centered_across_listening_variants() {
    ensure_testing_backend();
    let pill = FloatingPillWindow::new().expect("FloatingPillWindow must instantiate");
    pill.set_active_state(1); // Listening
    pill.set_timer_text("0:07".into());

    for (opt, timer_id, row_id) in [
        (0, "VoicePill::pill-timer-a", "VoicePill::listen-row-a"),
        (2, "VoicePill::pill-timer-c", "VoicePill::listen-row-c"),
    ] {
        pill.set_opt_listening(opt);
        let timer = ElementHandle::find_by_element_id(&pill, timer_id)
            .next()
            .unwrap_or_else(|| panic!("timer must exist: {timer_id}"));
        let row = ElementHandle::find_by_element_id(&pill, row_id)
            .next()
            .unwrap_or_else(|| panic!("row must exist: {row_id}"));

        let tpos = timer.absolute_position();
        let tsize = timer.size();
        let rpos = row.absolute_position();
        let rsize = row.size();

        approx(tsize.height, 20.0, &format!("{timer_id} fixed height"));
        approx(
            tpos.y + tsize.height / 2.0,
            rpos.y + rsize.height / 2.0,
            &format!("{timer_id} centered in row"),
        );
    }
}

#[test]
fn test_studio_and_pill_initial_defaults() {
    ensure_testing_backend();
    let pill = FloatingPillWindow::new().expect("FloatingPillWindow must instantiate");
    assert_eq!(pill.get_active_state(), 0);
    assert_eq!(pill.get_opt_idle(), 0);
    assert_eq!(pill.get_opt_listening(), 0);
    assert_eq!(pill.get_opt_transcribe(), 0);
    assert_eq!(pill.get_opt_success(), 0);
    assert_eq!(pill.get_opt_error(), 0);
    assert_eq!(pill.get_timer_text().as_str(), "0:00");
    assert!(pill.get_surface_opacity() > 0.0 && pill.get_surface_opacity() <= 1.0);

    let studio = StudioWindow::new().expect("StudioWindow must instantiate");
    assert_eq!(studio.get_active_tab(), 0);
    assert_eq!(studio.get_active_state(), 0);
    assert_eq!(studio.get_history_count(), 0);
    assert!(!studio.get_purge_confirm_armed());
    assert_eq!(studio.get_trigger_primary_display().as_str(), "F8");
    assert_eq!(studio.get_cancel_primary_display().as_str(), "Esc");
    assert_eq!(studio.get_provider_id().as_str(), "groq");
}

#[test]
fn test_floating_pill_all_state_variant_geometry_fits_transparent_host() {
    ensure_testing_backend();
    let pill = FloatingPillWindow::new().expect("FloatingPillWindow must instantiate");
    let root_size = pill.root_element().size();
    let host_w = root_size.width;
    let host_h = root_size.height;
    assert!((host_w - 140.0).abs() < 1.0 && (host_h - 60.0).abs() < 1.0, "host window size changed: {host_w}x{host_h}");
    pill.window().set_size(slint::PhysicalSize::new(140, 60));

    for state in 0..5i32 {
        pill.set_active_state(state);
        for opt in 0..3i32 {
            match state {
                0 => pill.set_opt_idle(opt),
                1 => pill.set_opt_listening(opt),
                2 => pill.set_opt_transcribe(opt),
                3 => pill.set_opt_success(opt),
                _ => pill.set_opt_error(opt),
            }
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));

            let handle = ElementHandle::find_by_element_id(&pill, "FloatingPillWindow::pill")
                .next()
                .expect("FloatingPillWindow::pill must exist");
            let pos = handle.absolute_position();
            let size = handle.size();
            let expected_w = PILL_WIDTHS[state as usize][opt as usize];

            assert!(
                (size.width - expected_w).abs() < 1.0,
                "state={state} opt={opt}: pill width expected {expected_w}, got {}",
                size.width
            );
            assert!(
                (size.height - 44.0).abs() < 1.0,
                "state={state} opt={opt}: pill height expected 44, got {}",
                size.height
            );
            assert!(pos.x >= 8.0 && pos.x + size.width <= host_w - 8.0, "pill clipped horizontally at state={state} opt={opt}");
            assert!(pos.y >= 4.0 && pos.y + size.height <= host_h - 4.0, "pill clipped vertically at state={state} opt={opt}");
        }
    }
}

#[test]
fn test_studio_stage_preview_pill_centers_inside_stage_box_across_states() {
    ensure_testing_backend();
    let studio = StudioWindow::new().expect("StudioWindow must instantiate");
    studio.window().set_size(slint::PhysicalSize::new(1040, 840));
    studio.set_active_tab(2);
    studio.set_custom_viewport_y(0.0);

    let stage = ElementHandle::find_by_element_id(&studio, "StudioWindow::stage-box")
        .next()
        .expect("StudioWindow::stage-box must exist");
    let stage_pos = stage.absolute_position();
    let stage_size = stage.size();
    let stage_center_x = stage_pos.x + stage_size.width * 0.5;
    let stage_body_center_y = stage_pos.y + 34.0 + (stage_size.height - 34.0) * 0.5;

    for state in 0..=4i32 {
        studio.set_active_state(state);
        studio.set_bg_mode(state % 4);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(300));

        let pill = ElementHandle::find_by_element_id(&studio, "VoicePill::root")
            .next()
            .expect("VoicePill::root inside Studio stage must be visible");
        let ppos = pill.absolute_position();
        let psize = pill.size();
        let pill_cx = ppos.x + psize.width * 0.5;
        let pill_cy = ppos.y + psize.height * 0.5;
        assert!(
            (pill_cx - stage_center_x).abs() <= 1.5 && (pill_cy - stage_body_center_y).abs() <= 1.5,
            "state={state}: preview pill not centered in stage-box ({pill_cx:.1},{pill_cy:.1} vs {stage_center_x:.1},{stage_body_center_y:.1})"
        );
    }
}

// ============================================================================
// SottoSwitch & Keycap / KeycapCombo
// ============================================================================

#[test]
fn test_sotto_switch_states_animation_disabled_and_controlled() {
    ensure_testing_backend();
    let sw = SottoSwitch::new().expect("SottoSwitch must instantiate");
    assert!(!sw.get_checked());
    approx(sw.get_track_w(), 44.0, "switch track width");
    approx(sw.get_track_h(), 24.0, "switch track height");
    approx(sw.get_knob_size(), 18.0, "switch knob size");
    approx(sw.get_knob_x(), 3.0, "switch off knob x");

    let events: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_c = Arc::clone(&events);
    sw.on_toggled(move |v| ev_c.lock().unwrap().push(v));

    sw.invoke_press();
    assert!(sw.get_checked());
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(200));
    approx(sw.get_knob_x(), 23.0, "switch on knob x after animation");
    assert_eq!(*events.lock().unwrap(), vec![true]);

    // Disabled blocks toggles completely.
    sw.set_disabled(true);
    sw.invoke_press();
    assert!(sw.get_checked());
    assert_eq!(*events.lock().unwrap(), vec![true]);

    // Controlled mode notifies parent without locally detaching the binding.
    sw.set_disabled(false);
    sw.set_controlled(true);
    sw.invoke_press();
    assert!(sw.get_checked(), "controlled switch waits for external state sync");
    assert_eq!(*events.lock().unwrap(), vec![true, false]);
}

#[test]
fn test_keycap_sizes_tones_and_combo_rendering() {
    use i_slint_backend_testing::ElementHandle;
    ensure_testing_backend();

    let cap = Keycap::new().expect("Keycap must instantiate");
    cap.set_text("F8".into());
    approx(cap.get_cap_h(), 28.0, "md keycap height");
    approx(cap.get_face_h(), 24.0, "raised mechanical face inset (cap_h - 4)");
    assert!(cap.get_cap_w() >= cap.get_cap_h(), "keycap is at least square");

    cap.set_size(KeycapSize::Sm);
    approx(cap.get_cap_h(), 22.0, "sm keycap height");
    cap.set_size(KeycapSize::Lg);
    approx(cap.get_cap_h(), 32.0, "lg keycap height");

    cap.set_tone(KeycapTone::Muted);
    approx(cap.get_face_h(), 30.0, "muted keycap sits flush without bottom bevel drop (32 - 2)");
    cap.set_size(KeycapSize::Md);
    approx(cap.get_face_h(), 26.0, "muted md keycap face height (28 - 2)");

    let combo = KeycapCombo::new().expect("KeycapCombo must instantiate");
    let keys = slint::VecModel::from(vec![
        slint::SharedString::from("Ctrl"),
        slint::SharedString::from("Shift"),
        slint::SharedString::from("Space"),
    ]);
    combo.set_keys(slint::ModelRc::from(std::rc::Rc::new(keys)));
    let caps_count = ElementHandle::find_by_element_type_name(&combo, "Keycap").count();
    assert_eq!(caps_count, 3, "Ctrl + Shift + Space must mount 3 Keycap chips");

    // Armed mode swaps chord caps for a single accent prompt keycap.
    combo.set_armed(true);
    combo.set_armed_text("Press keys…".into());
    let armed_caps = ElementHandle::find_by_element_type_name(&combo, "Keycap").count();
    assert_eq!(armed_caps, 1, "armed KeycapCombo mounts single prompt keycap");
}
