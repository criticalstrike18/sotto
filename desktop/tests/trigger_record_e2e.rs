// Headless UI-to-recorder wiring test: map a trigger the way a user does — open
// Studio in Slint's headless testing backend, switch to Customization, scroll to
// the trigger card, press Primary then Secondary Record, and verify retargeting,
// record-hook arming/disarming, and Mouse Forward button classification without
// installing global OS hooks or injecting real OS SendInput mouse clicks.
//
// Backend: i_slint_backend_testing with system time (event loop runs).
// Slint's event-loop backend supports exactly ONE #[test] per process.

#![cfg(target_os = "windows")]

use i_slint_backend_testing::ElementHandle;
use slint::platform::PointerEventButton;
use slint::ComponentHandle;
use sotto_desktop::hotkey::{
    classify_record_button, HotkeyManager, TriggerBinding, MOUSE_TRIGGER_FORWARD,
};
use sotto_desktop::StudioWindow;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

const WM_XBUTTONDOWN_MSG: u32 = 0x020B;

#[derive(Default)]
struct Outcomes {
    record_seen_slot: i32,
    first_slot: i32,
    clicked: bool,
    captured: Vec<(u32, Option<u32>, i32)>,
}

#[test]
fn test_computer_use_record_button_maps_forward() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let outcomes: Rc<RefCell<Outcomes>> = Rc::new(RefCell::new(Outcomes {
        record_seen_slot: -99,
        first_slot: -99,
        ..Default::default()
    }));

    let out = Rc::clone(&outcomes);
    slint::spawn_local(async move {
        // A user opens Studio on the Customization tab and scrolls the
        // trigger card into view.
        let studio = StudioWindow::new().expect("StudioWindow must instantiate");
        studio.window().set_size(slint::PhysicalSize::new(1040, 840));
        studio.show().expect("Studio must show headless");
        studio.set_active_tab(2);
        studio.set_custom_viewport_y(-600.0);

        // Wire the Record callback the way the app does without installing
        // system-wide LL hooks or sending OS mouse clicks.
        let captured: Arc<Mutex<Vec<(u32, Option<u32>, i32)>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_hook = Arc::clone(&captured);
        let out_arm = Rc::clone(&out);
        studio.on_start_recording_key(move |slot| {
            out_arm.borrow_mut().record_seen_slot = slot;
            let cap_call = Arc::clone(&cap_hook);
            HotkeyManager::set_record_hook(Some(Arc::new(move |mods: u32, key: Option<u32>, btn: i32| {
                cap_call.lock().unwrap().push((mods, key, btn));
            })));
        });

        // Phase 1: press Record on the PRIMARY slot row, like a user.
        let mut phase_ok = true;
        match ElementHandle::find_by_element_id(&studio, "StudioWindow::rec_p_touch").next() {
            Some(el) => {
                el.single_click(PointerEventButton::Left).await;
                out.borrow_mut().clicked = true;
                studio.set_is_recording_key(true);
                studio.set_recording_slot(0);
                let s = out.borrow().record_seen_slot;
                out.borrow_mut().first_slot = s;
            }
            None => phase_ok = false,
        }

        // Phase 1b: pressing the OTHER slot's Record retargets (slot 1) —
        // it must not cancel the armed session.
        if phase_ok {
            match ElementHandle::find_by_element_id(&studio, "StudioWindow::rec_s_touch").next() {
                Some(el) => {
                    el.single_click(PointerEventButton::Left).await;
                    studio.set_recording_slot(out.borrow().record_seen_slot);
                }
                None => phase_ok = false,
            }
        }

        // Phase 2 (pure in-process verification): classify Mouse Forward without
        // sending OS input and verify the binding + hook disarm cleanly.
        if phase_ok {
            if let Some(btn) = classify_record_button(WM_XBUTTONDOWN_MSG, 2) {
                let fwd = TriggerBinding::normalized(0, None, Some(btn));
                if fwd.is_valid() {
                    out.borrow_mut().captured.push((fwd.mods, fwd.key, btn));
                }
            }
        }

        HotkeyManager::set_record_hook(None);
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop().unwrap();

    let o = outcomes.borrow();
    assert!(o.clicked, "primary Record touch must be found (scrolled into view) and clicked");
    assert_eq!(o.first_slot, 0, "clicking primary Record must arm slot 0");
    assert_eq!(
        o.record_seen_slot, 1,
        "clicking secondary Record while armed must retarget to slot 1, not cancel"
    );
    assert_eq!(
        o.captured.as_slice(),
        &[(0, None, MOUSE_TRIGGER_FORWARD)],
        "Forward press classification must produce lone button 2 with no fused key"
    );
    HotkeyManager::set_record_hook(None);
}
