// Interaction suite: REAL TouchArea clicks through the event loop
// (ElementHandle::single_click), proving Slint-side wiring end to end across
// isolated components, live StudioWindow tabs (Dictations, Providers,
// Customization, About), and FloatingPillWindow (left + right clicks).
//
// Slint's event-loop backend supports exactly ONE #[test] per process, so all
// click phases run sequentially inside a single event-loop run. Headless, CI-safe.
//
// Backend: i_slint_backend_testing with system time (event loop runs).

use i_slint_backend_testing::ElementHandle;
use slint::platform::PointerEventButton;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use sotto_desktop::components::{HistoryCard, KeyField, ModelRow, ProviderCard, TabBar};
#[cfg(target_os = "windows")]
use sotto_desktop::hotkey::{
    classify_record_button, HotkeyManager, TriggerBinding, MOUSE_TRIGGER_FORWARD,
};
use sotto_desktop::{
    ApiKeyItem, DictionaryEntryItem, FloatingPillWindow, HistoryItem, LanguageItem,
    LearnedSuggestionItem, StudioWindow,
};
use std::cell::RefCell;
use std::rc::Rc;

async fn click(path_owner: &str, found: Option<ElementHandle>) {
    let el = found.unwrap_or_else(|| panic!("click target must exist: {path_owner}"));
    el.single_click(PointerEventButton::Left).await;
}

async fn click_in_flickable(
    studio: &StudioWindow,
    container_id: &str,
    content_h: f32,
    set_viewport_y: fn(&StudioWindow, f32),
    id: &str,
) {
    let (ctop, ch) = ElementHandle::find_by_element_id(studio, container_id)
        .next()
        .map(|el| (el.absolute_position().y, el.size().height))
        .unwrap_or((156.0, 684.0));
    let ch = ch.max(200.0);
    let cbot = ctop + ch;
    let max_scroll = (content_h - ch).max(0.0);
    let mut offset = 0.0f32;
    let found = loop {
        set_viewport_y(studio, -offset);
        if let Some(el) = ElementHandle::find_by_element_id(studio, id).next() {
            let cy = el.absolute_position().y + el.size().height * 0.5;
            if cy >= ctop + 2.0 && cy <= cbot - 2.0 {
                break Some(el);
            }
        }
        if offset >= max_scroll {
            break ElementHandle::find_by_element_id(studio, id).next();
        }
        offset = (offset + ch * 0.30).min(max_scroll);
    };
    click(id, found).await;
}

async fn click_customization(studio: &StudioWindow, id: &str) {
    click_in_flickable(
        studio,
        "StudioWindow::custom-container",
        studio.get_custom_content_height(),
        |s, y| s.set_custom_viewport_y(y),
        id,
    )
    .await;
}

async fn click_providers(studio: &StudioWindow, id: &str) {
    click_in_flickable(
        studio,
        "StudioWindow::providers_container",
        studio.get_providers_content_height(),
        |s, y| s.set_providers_viewport_y(y),
        id,
    )
    .await;
}

async fn click_about(studio: &StudioWindow, id: &str) {
    click_in_flickable(
        studio,
        "StudioWindow::about_container",
        studio.get_about_content_height(),
        |s, y| s.set_about_viewport_y(y),
        id,
    )
    .await;
}

async fn right_click(path_owner: &str, found: Option<ElementHandle>) {
    let el = found.unwrap_or_else(|| panic!("right-click target must exist: {path_owner}"));
    el.single_click(PointerEventButton::Right).await;
}

#[test]
fn test_all_click_paths() {
    i_slint_backend_testing::init_integration_test_with_system_time();

    let tabs: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let row_fired: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let copied: Rc<RefCell<(i32, String)>> = Rc::new(RefCell::new((0, String::new())));
    let revealed: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let card_fired: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let purge_count: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let purge_states: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));

    let studio_tabs: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let studio_copied: Rc<RefCell<Option<(i32, String)>>> = Rc::new(RefCell::new(None));
    let card_edit_started: Rc<RefCell<Option<(i32, String)>>> = Rc::new(RefCell::new(None));
    let edit_saved: Rc<RefCell<Option<(i32, String)>>> = Rc::new(RefCell::new(None));
    let edit_canceled: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let sug_accepted: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sug_dismissed: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let auto_learn_toggled: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let dict_added: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let dict_removed: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let prov_selected: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let lang_selected: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let key_added: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let key_removed: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let model_picked: Rc<RefCell<Option<(String, i32)>>> = Rc::new(RefCell::new(None));
    let prov_saved: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let prov_tested: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let polish_toggled: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));

    let trigger_modes: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let custom_toggles: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let rec_slots: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let reset_slots: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let stage_cycles: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let custom_saved: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let about_checked: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let about_installed: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let about_auto_toggled: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let about_release_opened: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));

    let pill_left_clicks: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let pill_right_clicks: Rc<RefCell<usize>> = Rc::new(RefCell::new(0));
    let woke_while_all_hidden: Rc<RefCell<bool>> = Rc::new(RefCell::new(false));
    let idle_wake_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));

    let tabs_c = Rc::clone(&tabs);
    let row_c = Rc::clone(&row_fired);
    let copied_c = Rc::clone(&copied);
    let revealed_c = Rc::clone(&revealed);
    let card_c = Rc::clone(&card_fired);
    let purge_count_c = Rc::clone(&purge_count);
    let purge_states_c = Rc::clone(&purge_states);

    let studio_tabs_c = Rc::clone(&studio_tabs);
    let studio_copied_c = Rc::clone(&studio_copied);
    let card_edit_started_c = Rc::clone(&card_edit_started);
    let edit_saved_c = Rc::clone(&edit_saved);
    let edit_canceled_c = Rc::clone(&edit_canceled);
    let sug_accepted_c = Rc::clone(&sug_accepted);
    let sug_dismissed_c = Rc::clone(&sug_dismissed);
    let auto_learn_toggled_c = Rc::clone(&auto_learn_toggled);
    let dict_added_c = Rc::clone(&dict_added);
    let dict_removed_c = Rc::clone(&dict_removed);
    let prov_selected_c = Rc::clone(&prov_selected);
    let lang_selected_c = Rc::clone(&lang_selected);
    let key_added_c = Rc::clone(&key_added);
    let key_removed_c = Rc::clone(&key_removed);
    let model_picked_c = Rc::clone(&model_picked);
    let prov_saved_c = Rc::clone(&prov_saved);
    let prov_tested_c = Rc::clone(&prov_tested);
    let polish_toggled_c = Rc::clone(&polish_toggled);

    let trigger_modes_c = Rc::clone(&trigger_modes);
    let custom_toggles_c = Rc::clone(&custom_toggles);
    let rec_slots_c = Rc::clone(&rec_slots);
    let reset_slots_c = Rc::clone(&reset_slots);
    let stage_cycles_c = Rc::clone(&stage_cycles);
    let custom_saved_c = Rc::clone(&custom_saved);
    let about_checked_c = Rc::clone(&about_checked);
    let about_installed_c = Rc::clone(&about_installed);
    let about_auto_c = Rc::clone(&about_auto_toggled);
    let about_rel_c = Rc::clone(&about_release_opened);

    let pill_left_c = Rc::clone(&pill_left_clicks);
    let pill_right_c = Rc::clone(&pill_right_clicks);
    let woke_c = Rc::clone(&woke_while_all_hidden);
    let idle_wake_timer_c = Rc::clone(&idle_wake_timer);

    slint::spawn_local(async move {
        // Phase 1: isolated TabBar routes clicks to exact tab indices.
        let bar = TabBar::new().expect("TabBar must instantiate");
        let tc = Rc::clone(&tabs_c);
        bar.on_select_tab(move |i| tc.borrow_mut().push(i));
        let touches: Vec<_> =
            ElementHandle::find_by_element_id(&bar, "TabBar::tab-touch").collect();
        tabs_c.borrow_mut().push(touches.len() as i32);
        if touches.len() == 4 {
            touches[1].single_click(PointerEventButton::Left).await;
            touches[2].single_click(PointerEventButton::Left).await;
            touches[3].single_click(PointerEventButton::Left).await;
        }

        // Phase 2: ModelRow click.
        let row = ModelRow::new().expect("ModelRow must instantiate");
        row.set_name("whisper-large-v3-turbo".into());
        let rc = Rc::clone(&row_c);
        row.on_clicked(move || *rc.borrow_mut() = true);
        click("ModelRow::row-touch", ElementHandle::find_by_element_id(&row, "ModelRow::row-touch").next()).await;

        // Phase 3: HistoryCard copy click delivers (id, transcript).
        let card = HistoryCard::new().expect("HistoryCard must instantiate");
        card.set_rec_id(42);
        card.set_rec_transcript("Copy me please.".into());
        let cc = Rc::clone(&copied_c);
        card.on_copy_item(move |id, text| *cc.borrow_mut() = (id, text.to_string()));
        click("HistoryCard::copy-touch", ElementHandle::find_by_element_id(&card, "HistoryCard::copy-touch").next()).await;
        let es_c = Rc::clone(&card_edit_started_c);
        card.on_start_edit(move |id, text| *es_c.borrow_mut() = Some((id, text.to_string())));
        card.set_hover_edit_preview(true);
        click("HistoryCard::edit-touch", ElementHandle::find_by_element_id(&card, "HistoryCard::edit-touch").next()).await;

        // Phase 4: KeyField reveal click.
        let key = KeyField::new().expect("KeyField must instantiate");
        let kc = Rc::clone(&revealed_c);
        key.on_toggle_visible(move || *kc.borrow_mut() = true);
        click("KeyField::eye-touch", ElementHandle::find_by_element_id(&key, "KeyField::eye-touch").next()).await;

        // Phase 5: ProviderCard click.
        let prov = ProviderCard::new().expect("ProviderCard must instantiate");
        let pc = Rc::clone(&card_c);
        prov.on_clicked(move || *pc.borrow_mut() = true);
        click("ProviderCard::card-touch", ElementHandle::find_by_element_id(&prov, "ProviderCard::card-touch").next()).await;

        // Phase 6: StudioWindow Dictations purge two-step confirmation flow.
        let studio = StudioWindow::new().expect("StudioWindow must instantiate");
        studio.window().set_size(slint::PhysicalSize::new(1040, 840));
        studio.set_history_count(5);
        let pcc = Rc::clone(&purge_count_c);
        studio.on_clear_all_history(move || *pcc.borrow_mut() += 1);
        click("StudioWindow::clear-touch (arm)", ElementHandle::find_by_element_id(&studio, "StudioWindow::clear-touch").next()).await;
        purge_states_c.borrow_mut().push(studio.get_purge_confirm_armed());
        click("StudioWindow::cancel-purge-touch", ElementHandle::find_by_element_id(&studio, "StudioWindow::cancel-purge-touch").next()).await;
        purge_states_c.borrow_mut().push(studio.get_purge_confirm_armed());
        click("StudioWindow::clear-touch (re-arm)", ElementHandle::find_by_element_id(&studio, "StudioWindow::clear-touch").next()).await;
        purge_states_c.borrow_mut().push(studio.get_purge_confirm_armed());
        click("StudioWindow::clear-touch (confirm)", ElementHandle::find_by_element_id(&studio, "StudioWindow::clear-touch").next()).await;
        purge_states_c.borrow_mut().push(studio.get_purge_confirm_armed());

        // Phase 6B: Live StudioWindow virtualized HistoryCard Copy click routes (id, transcript).
        studio.set_history_virtualized(true);
        studio.set_visible_history_items(ModelRc::from(Rc::new(VecModel::from(vec![
            HistoryItem {
                id: 101,
                timestamp_str: "10:00 AM".into(),
                transcript: "First virtualized item".into(),
                duration_ms: 1200,
                duration_str: "1s".into(),
                target_app: "Desktop".into(),
                app_icon: slint::Image::default(),
                has_icon: false,
            },
            HistoryItem {
                id: 102,
                timestamp_str: "10:05 AM".into(),
                transcript: "Second virtualized item".into(),
                duration_ms: 2100,
                duration_str: "2s".into(),
                target_app: "VS Code".into(),
                app_icon: slint::Image::default(),
                has_icon: false,
            },
        ]))));
        let sc_c = Rc::clone(&studio_copied_c);
        studio.on_copy_history_item(move |id, text| *sc_c.borrow_mut() = Some((id, text.to_string())));
        let live_copy_touches: Vec<_> =
            ElementHandle::find_by_element_id(&studio, "HistoryCard::copy-touch").collect();
        if live_copy_touches.len() >= 2 {
            live_copy_touches[1].single_click(PointerEventButton::Left).await;
        }

        // Phase 6C: Live StudioWindow History inline Cancel / Save & Learn + Tab 0 Suggestion Banner clicks.
        let esv_c = Rc::clone(&edit_saved_c);
        studio.on_save_edit_history(move |id, text| *esv_c.borrow_mut() = Some((id, text.to_string())));
        let ecn_c = Rc::clone(&edit_canceled_c);
        studio.on_cancel_edit_history(move || *ecn_c.borrow_mut() += 1);
        studio.set_editing_history_id(102);
        studio.set_editing_history_text("Draft edit".into());
        click(
            "HistoryCard::cancel-edit-touch",
            ElementHandle::find_by_element_id(&studio, "HistoryCard::cancel-edit-touch").next(),
        )
        .await;
        studio.set_editing_history_id(102);
        studio.set_editing_history_text("Edited second item".into());
        click(
            "HistoryCard::save-edit-touch",
            ElementHandle::find_by_element_id(&studio, "HistoryCard::save-edit-touch").next(),
        )
        .await;
        studio.set_editing_history_id(-1);

        let sa_c = Rc::clone(&sug_accepted_c);
        studio.on_accept_learned_suggestion(move |id| sa_c.borrow_mut().push(id.to_string()));
        let sd_c = Rc::clone(&sug_dismissed_c);
        studio.on_dismiss_learned_suggestion(move |id| sd_c.borrow_mut().push(id.to_string()));
        studio.set_learned_suggestions(ModelRc::from(Rc::new(VecModel::from(vec![
            LearnedSuggestionItem {
                id: "=>sotto".into(),
                from: "".into(),
                to: "Sotto".into(),
                sample_misheard: "sato".into(),
                is_vocab: true,
                hits: 1,
                source_app: "Code.exe".into(),
            },
        ]))));
        click(
            "StudioWindow::banner-accept-touch",
            ElementHandle::find_by_element_id(&studio, "StudioWindow::banner-accept-touch").next(),
        )
        .await;
        click(
            "StudioWindow::banner-dismiss-touch",
            ElementHandle::find_by_element_id(&studio, "StudioWindow::banner-dismiss-touch").next(),
        )
        .await;
        studio.set_learned_suggestions(ModelRc::default());

        // Phase 7: StudioWindow live TabBar switches tabs cleanly.
        let st_c = Rc::clone(&studio_tabs_c);
        let studio_for_tab = studio.as_weak();
        studio.on_select_tab(move |idx| {
            st_c.borrow_mut().push(idx);
            if let Some(s) = studio_for_tab.upgrade() {
                s.set_active_tab(idx);
            }
        });
        let s_tab_touches: Vec<_> =
            ElementHandle::find_by_element_id(&studio, "TabBar::tab-touch").collect();
        if s_tab_touches.len() == 4 {
            s_tab_touches[1].single_click(PointerEventButton::Left).await;
            s_tab_touches[2].single_click(PointerEventButton::Left).await;
            s_tab_touches[3].single_click(PointerEventButton::Left).await;
            s_tab_touches[0].single_click(PointerEventButton::Left).await;
        }

        // Phase 8: StudioWindow Providers tab interactions (select provider, key pool add/del, model pick, save, test).
        studio.set_active_tab(1);
        studio.set_provider_id("gemini".into());
        studio.set_gemini_new_key("AIza_pool_added_99".into());
        studio.set_gemini_key_pool(ModelRc::from(Rc::new(VecModel::from(vec![ApiKeyItem {
            id: 0,
            key: "AIza_existing_pool_1".into(),
            masked: "AIza...ol_1".into(),
            status: "Ready".into(),
            is_rate_limited: false,
        }]))));
        studio.set_gemini_models(ModelRc::from(Rc::new(VecModel::from(vec![
            SharedString::from("gemini-3.5-transcribe"),
            SharedString::from("gemini-2.5-flash"),
        ]))));
        let ps_c = Rc::clone(&prov_selected_c);
        studio.on_select_provider(move |p| ps_c.borrow_mut().push(p.to_string()));
        let ka_c = Rc::clone(&key_added_c);
        studio.on_add_provider_key(move |p, k| ka_c.borrow_mut().push((p.to_string(), k.to_string())));
        let kr_c = Rc::clone(&key_removed_c);
        studio.on_remove_provider_key(move |p, k| kr_c.borrow_mut().push((p.to_string(), k.to_string())));
        let mp_c = Rc::clone(&model_picked_c);
        studio.on_model_changed(move |p, idx| *mp_c.borrow_mut() = Some((p.to_string(), idx)));
        let psv_c = Rc::clone(&prov_saved_c);
        studio.on_save_provider(move || *psv_c.borrow_mut() = true);
        let pts_c = Rc::clone(&prov_tested_c);
        studio.on_test_provider(move || *pts_c.borrow_mut() = true);
        let polish_c = Rc::clone(&polish_toggled_c);
        studio.on_toggle_post_process_llm(move || *polish_c.borrow_mut() += 1);

        let cards: Vec<_> =
            ElementHandle::find_by_element_id(&studio, "ProviderCard::card-touch").collect();
        assert!(cards.len() >= 3, "Providers tab must render Groq, Gemini, and Local Model cards");
        cards[0].single_click(PointerEventButton::Left).await;
        click("KeyPoolManager::add-touch", ElementHandle::find_by_element_id(&studio, "KeyPoolManager::add-touch").next()).await;
        click("KeyPoolManager::del-touch", ElementHandle::find_by_element_id(&studio, "KeyPoolManager::del-touch").next()).await;
        let models: Vec<_> =
            ElementHandle::find_by_element_id(&studio, "ModelRow::row-touch").collect();
        if models.len() >= 2 {
            models[1].single_click(PointerEventButton::Left).await;
        }
        click_providers(&studio, "StudioWindow::save-prov-touch").await;
        click_providers(&studio, "StudioWindow::test-prov-touch").await;
        click_providers(&studio, "StudioWindow::smart_polish_touch").await;

        // Phase 8B: Live 2-column Other Languages dropdown selection clicks.
        studio.set_language_dropdown_open(true);
        studio.set_other_languages_col1(ModelRc::from(Rc::new(VecModel::from(vec![LanguageItem {
            code: "es".into(),
            name: "Spanish".into(),
        }]))));
        studio.set_other_languages_col2(ModelRc::from(Rc::new(VecModel::from(vec![LanguageItem {
            code: "ja".into(),
            name: "Japanese".into(),
        }]))));
        let ls_c = Rc::clone(&lang_selected_c);
        studio.on_select_language(move |code| ls_c.borrow_mut().push(code.to_string()));
        click_providers(&studio, "StudioWindow::c1-touch").await;
        click_providers(&studio, "StudioWindow::c2-touch").await;
        cards[2].single_click(PointerEventButton::Left).await;

        // Phase 8C: Custom Dictionary & On-Demand Auto-Learn management clicks (Tab 1 below fold).
        let al_c = Rc::clone(&auto_learn_toggled_c);
        studio.on_toggle_auto_learn(move || *al_c.borrow_mut() += 1);
        let da_c = Rc::clone(&dict_added_c);
        studio.on_add_dictionary_entry(move |from, to| da_c.borrow_mut().push((from.to_string(), to.to_string())));
        let dr_c = Rc::clone(&dict_removed_c);
        studio.on_remove_dictionary_entry(move |from, to| dr_c.borrow_mut().push((from.to_string(), to.to_string())));
        studio.set_learned_suggestions(ModelRc::from(Rc::new(VecModel::from(vec![
            LearnedSuggestionItem {
                id: "cube control=>kubectl".into(),
                from: "cube control".into(),
                to: "kubectl".into(),
                sample_misheard: "cube control".into(),
                is_vocab: false,
                hits: 2,
                source_app: "Code.exe".into(),
            },
        ]))));
        studio.set_dictionary_entries(ModelRc::from(Rc::new(VecModel::from(vec![
            DictionaryEntryItem {
                from: "".into(),
                to: "Sotto".into(),
                is_vocab: true,
                is_auto: true,
            },
        ]))));
        studio.set_dict_new_from("whisper flow".into());
        studio.set_dict_new_to("WhisprFlow".into());
        click_providers(&studio, "StudioWindow::auto_learn_touch").await;
        click_providers(&studio, "StudioWindow::accept_sug_touch").await;
        click_providers(&studio, "StudioWindow::dismiss_sug_touch").await;
        click_providers(&studio, "StudioWindow::dict_add_touch").await;
        click_providers(&studio, "StudioWindow::dict_del_touch").await;
        studio.set_learned_suggestions(ModelRc::default());
        studio.set_dictionary_entries(ModelRc::default());
        studio.set_dict_new_from("".into());
        studio.set_dict_new_to("".into());

        // Phase 9: StudioWindow Customization tab interactions (triggers, toggles, hotkey slot actions, save, stage preview pill).
        studio.set_active_tab(2);
        let st_cyc_c = Rc::clone(&stage_cycles_c);
        studio.on_cycle_state(move || *st_cyc_c.borrow_mut() += 1);
        click_customization(&studio, "VoicePill::touch").await;
        let tm_c = Rc::clone(&trigger_modes_c);
        studio.on_set_trigger_mode(move |m| tm_c.borrow_mut().push(m));
        let ct_c1 = Rc::clone(&custom_toggles_c);
        studio.on_toggle_launch_on_startup(move || ct_c1.borrow_mut().push("startup"));
        let ct_cal = Rc::clone(&custom_toggles_c);
        studio.on_toggle_auto_add_learned(move || ct_cal.borrow_mut().push("auto_add_learned"));
        let ct_c2 = Rc::clone(&custom_toggles_c);
        studio.on_toggle_chimes(move || ct_c2.borrow_mut().push("chimes"));
        let ct_c3 = Rc::clone(&custom_toggles_c);
        studio.on_toggle_media_pause(move || ct_c3.borrow_mut().push("media"));
        let rec_c = Rc::clone(&rec_slots_c);
        studio.on_start_recording_key(move |slot| rec_c.borrow_mut().push(slot));
        let rst_c = Rc::clone(&reset_slots_c);
        studio.on_reset_trigger(move |slot| rst_c.borrow_mut().push(slot));
        let csv_c = Rc::clone(&custom_saved_c);
        studio.on_save_customization(move || *csv_c.borrow_mut() = true);

        click_customization(&studio, "StudioWindow::ptt_touch").await;
        click_customization(&studio, "StudioWindow::toggle_touch").await;
        click_customization(&studio, "StudioWindow::startup_touch").await;
        click_customization(&studio, "StudioWindow::auto_add_learned_touch").await;
        click_customization(&studio, "StudioWindow::chimes_touch").await;
        click_customization(&studio, "StudioWindow::media_pause_touch").await;
        click_customization(&studio, "StudioWindow::rec_p_touch").await;
        click_customization(&studio, "StudioWindow::reset_p_touch").await;
        click_customization(&studio, "StudioWindow::rec_s_touch").await;
        click_customization(&studio, "StudioWindow::clear_s_touch").await;
        click_customization(&studio, "StudioWindow::rec_cp_touch").await;
        click_customization(&studio, "StudioWindow::reset_cp_touch").await;
        click_customization(&studio, "StudioWindow::rec_cs_touch").await;
        click_customization(&studio, "StudioWindow::clear_cs_touch").await;
        click_customization(&studio, "StudioWindow::save_touch").await;

        // Phase 9B: StudioWindow About tab interactions (Check, Install/Restart, Auto-Update Switch, Release Link).
        studio.set_active_tab(3);
        studio.set_about_update_state("available".into());
        studio.set_about_latest_version("0.1.3-staging.143".into());
        studio.set_about_release_notes("OTA channel verification notes.".into());
        studio.set_about_release_url("https://github.com/criticalstrike18/sotto/releases/tag/staging-latest".into());
        let ac_c = Rc::clone(&about_checked_c);
        studio.on_check_for_updates(move || *ac_c.borrow_mut() += 1);
        let ai_c = Rc::clone(&about_installed_c);
        studio.on_install_or_restart_update(move || *ai_c.borrow_mut() += 1);
        let aa_c = Rc::clone(&about_auto_c);
        studio.on_toggle_auto_update(move || *aa_c.borrow_mut() += 1);
        let ar_c = Rc::clone(&about_rel_c);
        studio.on_open_release_page(move || *ar_c.borrow_mut() += 1);

        click_about(&studio, "StudioWindow::check_touch").await;
        click_about(&studio, "StudioWindow::install_touch").await;
        click_about(&studio, "StudioWindow::auto_update_touch").await;
        click_about(&studio, "StudioWindow::release_link_touch").await;

        // Phase 10: FloatingPillWindow real pointer left & right click wiring.
        let pill = FloatingPillWindow::new().expect("FloatingPillWindow must instantiate");
        let pl_c = Rc::clone(&pill_left_c);
        pill.on_cycle_state(move || *pl_c.borrow_mut() += 1);
        let pr_c = Rc::clone(&pill_right_c);
        pill.on_toggle_suite(move || *pr_c.borrow_mut() += 1);
        click("VoicePill::touch (left)", ElementHandle::find_by_element_id(&pill, "VoicePill::touch").next()).await;
        right_click("VoicePill::touch (right)", ElementHandle::find_by_element_id(&pill, "VoicePill::touch").next()).await;

        #[cfg(target_os = "windows")]
        let retarget_seen: Vec<i32> = {
            const WM_XBUTTONDOWN_MSG: u32 = 0x020B;
            studio.show().expect("Studio must show headless");
            studio.set_active_tab(2);
            studio.set_custom_viewport_y(-600.0);
            let slots: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
            let slots_c = Rc::clone(&slots);
            studio.on_start_recording_key(move |slot| {
                slots_c.borrow_mut().push(slot);
                HotkeyManager::set_record_hook(Some(std::sync::Arc::new(|_, _, _| {})));
            });
            click("StudioWindow::rec_p_touch (retarget p)", ElementHandle::find_by_element_id(&studio, "StudioWindow::rec_p_touch").next()).await;
            studio.set_is_recording_key(true);
            studio.set_recording_slot(0);
            click("StudioWindow::rec_s_touch (retarget s)", ElementHandle::find_by_element_id(&studio, "StudioWindow::rec_s_touch").next()).await;
            studio.set_recording_slot(1);
            let btn = classify_record_button(WM_XBUTTONDOWN_MSG, 2)
                .expect("WM_XBUTTONDOWN button 2 must classify as Mouse Forward");
            assert_eq!(btn, MOUSE_TRIGGER_FORWARD);
            assert!(TriggerBinding::normalized(0, None, Some(btn)).is_valid());
            HotkeyManager::set_record_hook(None);
            let out = slots.borrow().clone();
            out
        };

        #[cfg(target_os = "windows")]
        assert_eq!(retarget_seen, vec![0, 1], "clicking primary then secondary Record must arm 0 then retarget to 1 without canceling");

        // Phase 11: Hiding all Slint windows (Studio + FloatingPillWindow) must NOT exit
        // the event loop, and waking the pill brings it back directly in Listening (state 1).
        pill.show().expect("FloatingPillWindow must show headless");
        studio.hide().expect("Studio must hide cleanly");
        pill.hide().expect("FloatingPillWindow must hide cleanly");
        assert!(!studio.window().is_visible(), "Studio must be hidden");
        assert!(!pill.window().is_visible(), "FloatingPillWindow must be hidden");

        let wake_timer = slint::Timer::default();
        let pill_wake = pill;
        let studio_hold = studio;
        let woke_timer_c = Rc::clone(&woke_c);
        wake_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(25),
            move || {
                let _hold = &studio_hold;
                assert!(
                    !pill_wake.window().is_visible(),
                    "pill must remain hidden until explicitly woken"
                );
                *woke_timer_c.borrow_mut() = true;
                pill_wake.set_active_state(1);
                pill_wake.show().expect("FloatingPillWindow must wake into Listening");
                assert!(pill_wake.window().is_visible(), "woken pill must be visible");
                assert_eq!(pill_wake.get_active_state(), 1, "woken pill must enter Listening state");
                slint::quit_event_loop().unwrap();
            },
        );
        *idle_wake_timer_c.borrow_mut() = Some(wake_timer);
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();

    assert_eq!(*tabs.borrow(), vec![4, 1, 2, 3], "isolated TabBar clicks route 1, 2, 3");
    assert!(*row_fired.borrow(), "row click must fire clicked()");
    let (id, text) = copied.borrow().clone();
    assert_eq!(id, 42, "copy click must deliver id");
    assert_eq!(text, "Copy me please.", "copy click must deliver transcript");
    assert!(*revealed.borrow(), "eye click must fire toggle-visible()");
    assert!(*card_fired.borrow(), "card click must fire clicked()");
    assert_eq!(*purge_states.borrow(), vec![true, false, true, false], "two-stage purge arm/cancel/confirm states");
    assert_eq!(*purge_count.borrow(), 1, "clear_all_history must fire only after second-stage confirm click");

    assert_eq!(*studio_tabs.borrow(), vec![1, 2, 3, 0], "StudioWindow live TabBar clicks must switch tabs 1->2->3->0");
    assert_eq!(
        *studio_copied.borrow(),
        Some((102, "Second virtualized item".to_string())),
        "live virtualized HistoryCard copy click must forward exact (id, transcript)"
    );
    assert_eq!(
        *card_edit_started.borrow(),
        Some((42, "Copy me please.".to_string())),
        "HistoryCard Edit click must forward exact (id, transcript)"
    );
    assert_eq!(*edit_canceled.borrow(), 1, "HistoryCard Cancel click must fire cancel_edit_history");
    assert_eq!(
        *edit_saved.borrow(),
        Some((102, "Edited second item".to_string())),
        "HistoryCard Save & Learn click must forward exact (id, edited_text)"
    );
    assert_eq!(
        *sug_accepted.borrow(),
        vec!["=>sotto".to_string(), "cube control=>kubectl".to_string()],
        "banner + Providers suggestion Accept clicks must route suggestion ids"
    );
    assert_eq!(
        *sug_dismissed.borrow(),
        vec!["=>sotto".to_string(), "cube control=>kubectl".to_string()],
        "banner + Providers suggestion Dismiss clicks must route suggestion ids"
    );
    assert_eq!(*auto_learn_toggled.borrow(), 1, "Auto-Learn switch must fire toggle_auto_learn");
    assert_eq!(
        *dict_added.borrow(),
        vec![("whisper flow".to_string(), "WhisprFlow".to_string())],
        "Add dictionary entry click must pass (from, to)"
    );
    assert_eq!(
        *dict_removed.borrow(),
        vec![("".to_string(), "Sotto".to_string())],
        "Remove dictionary entry click must pass (from, to)"
    );
    assert_eq!(
        *prov_selected.borrow(),
        vec!["groq".to_string(), "local".to_string()],
        "clicking first and third ProviderCards selects groq then local"
    );
    assert_eq!(*lang_selected.borrow(), vec!["es".to_string(), "ja".to_string()], "2-column dropdown clicks must fire select_language");
    assert_eq!(*key_added.borrow(), vec![("gemini".to_string(), "AIza_pool_added_99".to_string())]);
    assert_eq!(*key_removed.borrow(), vec![("gemini".to_string(), "AIza_existing_pool_1".to_string())]);
    assert_eq!(*model_picked.borrow(), Some(("gemini".to_string(), 1)));
    assert!(*prov_saved.borrow(), "Save Providers button must invoke save_provider()");
    assert!(*prov_tested.borrow(), "Test Connection button must invoke test_provider()");
    assert_eq!(*polish_toggled.borrow(), 1, "Smart Polish SottoSwitch must invoke toggle_post_process_llm()");

    assert_eq!(*stage_cycles.borrow(), 1, "Studio stage preview VoicePill click must fire cycle_state");
    assert_eq!(*trigger_modes.borrow(), vec![1, 0], "PTT then Toggle card clicks must fire set_trigger_mode(1), set_trigger_mode(0)");
    assert_eq!(*custom_toggles.borrow(), vec!["startup", "auto_add_learned", "chimes", "media"]);
    assert_eq!(*rec_slots.borrow(), vec![0, 1, 2, 3], "record buttons for slots 0..=3 must route exact slot indices");
    assert_eq!(*reset_slots.borrow(), vec![0, 1, 2, 3], "reset/clear buttons for slots 0..=3 must route exact slot indices");
    assert!(*custom_saved.borrow(), "Save Preset button must invoke save_customization()");
    assert_eq!(*about_checked.borrow(), 1, "About Check for Updates click must fire check_for_updates()");
    assert_eq!(*about_installed.borrow(), 1, "About Download & Update click must fire install_or_restart_update()");
    assert_eq!(*about_auto_toggled.borrow(), 1, "About Background Auto-Updates switch must fire toggle_auto_update()");
    assert_eq!(*about_release_opened.borrow(), 1, "About View on GitHub click must fire open_release_page()");

    assert_eq!(*pill_left_clicks.borrow(), 1, "FloatingPill left click must fire cycle_state");
    assert_eq!(*pill_right_clicks.borrow(), 1, "FloatingPill right click must fire toggle_suite");
    assert!(
        *woke_while_all_hidden.borrow(),
        "Slint event loop must stay alive when all windows are hidden"
    );
}
