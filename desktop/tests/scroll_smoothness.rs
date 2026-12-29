// Lenis-parity smoothness tests for SmoothScrollEngine.
// See desktop/SCROLL_ISSUES.md. Each test encodes one clause of the contract.
// Engine uses Instant::now internally, so ticks are paced with real sleeps
// (~8ms ≈ production timer, ~16ms ≈ 60fps display rate).

use sotto_desktop::smooth_scroll::SmoothScrollEngine;
use std::time::Duration;

fn test_engine() -> SmoothScrollEngine {
    let mut e = SmoothScrollEngine::new();
    // Roomy scroll area: 2000px content, 600px viewport => max_scroll 1400.
    e.set_dimensions(2000.0, 600.0);
    e
}

/// Pump simulated ticks at exact `frame` cadence until settled or timeout. Returns (frames, positions).
fn pump_to_settle(e: &mut SmoothScrollEngine, frame: Duration, timeout: Duration) -> (usize, Vec<f32>) {
    let dt = frame.as_secs_f32();
    let max_frames = ((timeout.as_secs_f32() / dt).ceil() as usize).clamp(1, 600);
    let mut frames = 0usize;
    let mut positions = vec![e.current_y()];
    while frames < max_frames {
        match e.tick_dt(dt) {
            Some(y) => {
                frames += 1;
                positions.push(y);
            }
            None => break,
        }
    }
    (frames, positions)
}

fn max_step(positions: &[f32]) -> f32 {
    positions
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0f32, f32::max)
}

#[test]
fn test_single_notch_down_converges_to_120px() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-120.0, 1.0); // scroll down one notch
    let (frames, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!(frames > 2, "must animate over multiple frames, not snap (got {frames})");
    let final_y = *positions.last().unwrap();
    assert!((final_y - -120.0).abs() < 0.5, "single notch must land at -120, got {final_y}");
}

#[test]
fn test_single_notch_up_from_bottom() {
    let mut e = test_engine();
    // Go to bottom first.
    e.on_wheel_accelerated_dt(-10000.0, 1.0);
    let _ = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!(e.current_y() < -1000.0);
    // One notch up.
    let before = e.current_y();
    e.on_wheel_accelerated_dt(120.0, 1.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let after = *positions.last().unwrap();
    assert!((after - (before + 120.0)).abs() < 0.5, "one notch up must add +120, {before}->{after}");
}

#[test]
fn test_motion_is_monotonic_no_jitter() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-240.0, 1.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    for w in positions.windows(2) {
        assert!(w[1] <= w[0] + 0.001, "scrolling down must never move back up: {w:?}");
    }
}

#[test]
fn test_no_overshoot_past_target() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-120.0, 1.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    for y in &positions {
        assert!(*y >= -120.5, "exponential lerp must not overshoot target: {y}");
        assert!(*y <= 0.5, "must not bounce above start: {y}");
    }
}

#[test]
fn test_per_frame_step_bounded_single_notch() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-120.0, 1.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    let step = max_step(&positions);
    assert!(step < 65.0, "single notch max step must be Lenis-like (<65px), got {step}");
    assert!(step > 0.5, "must actually move each frame, got {step}");
}

#[test]
fn test_settles_within_lenis_time_budget() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-360.0, 1.0);
    let frame = Duration::from_millis(16);
    let (frames, _) = pump_to_settle(&mut e, frame, Duration::from_secs(2));
    let simulated = frame.mul_f32(frames as f32);
    assert!(simulated < Duration::from_millis(1500), "must settle in <1.5s like Lenis, took {simulated:?}");
    assert!(frames >= 3, "must take >=3 frames (not instant), took {frames}");
    // After settle, tick returns None (engine at rest).
    assert!(e.tick().is_none(), "settled engine must return None");
}

#[test]
fn test_top_clamp_never_positive() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(120.0, 1.0); // scroll up while already at top
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_millis(500));
    for y in positions {
        assert!(y <= 0.001, "must never scroll above top (y>0): {y}");
    }
    assert!(e.current_y().abs() < 0.5);
}

#[test]
fn test_bottom_clamp_never_beyond_max() {
    let mut e = test_engine(); // max_scroll = 1400
    e.on_wheel_accelerated_dt(-10000.0, 1.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    for y in positions {
        assert!(y >= -1400.5, "must never scroll past bottom: {y}");
    }
    assert!((e.current_y() - -1400.0).abs() < 0.5);
}

#[test]
fn test_rapid_burst_accumulates_then_glides() {
    let mut e = test_engine();
    for _ in 0..5 {
        e.on_wheel_accelerated_dt(-120.0, 1.0); // 5 notches in quick succession
    }
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(3));
    let final_y = *positions.last().unwrap();
    assert!((final_y - -600.0).abs() < 1.0, "5x burst must target -600, got {final_y}");
    let step = max_step(&positions);
    assert!(step < 130.0, "burst max step bounded (no teleport), got {step}");
}

#[test]
fn test_high_res_trackpad_deltas_proportional() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-30.0, 1.0); // small precision-touchpad delta
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!((final_y - -30.0).abs() < 0.5, "small delta must move proportionally, got {final_y}");
}

#[test]
fn test_direction_reversal_mid_flight_no_snap() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-240.0, 1.0);
    for _ in 0..4 {
        let _ = e.tick_dt(0.016);
    }
    let mid = e.current_y();
    assert!(mid < -1.0, "must have started moving down, at {mid}");
    e.on_wheel_accelerated_dt(120.0, 1.0); // reverse one notch mid-flight
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    let step = max_step(&positions);
    assert!(step < 65.0, "reversal must not teleport, max step {step}");
    let final_y = *positions.last().unwrap();
    assert!((final_y - -120.0).abs() < 1.0, "net -240+120 must land at -120, got {final_y}");
}

#[test]
fn test_stall_dt_clamp_no_teleport() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-120.0, 1.0);
    // Simulate a blocked UI thread (>50ms clamp threshold) to exercise real Instant::now clamping.
    std::thread::sleep(Duration::from_millis(65));
    let y_after_stall = e.tick().unwrap_or(e.current_y());
    let step = y_after_stall.abs();
    assert!(step < 90.0, "post-stall step must be clamped (no teleport), got {step}");
    assert!(y_after_stall > -120.0, "must not snap instantly to target after stall");
}
#[test]
fn test_scroll_by_keyboard_navigation_step() {
    let mut e = test_engine();
    e.scroll_by(-80.0); // ArrowDown
    let (frames, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!(frames > 2);
    let final_y = *positions.last().unwrap();
    assert!((final_y - -80.0).abs() < 0.5);

    // ArrowUp
    e.scroll_by(80.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!(final_y.abs() < 0.5);
}

#[test]
fn test_scroll_to_programmatic_glide() {
    let mut e = test_engine();
    e.scroll_to(-500.0);
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!((final_y - -500.0).abs() < 0.5);

    // Scroll to top
    e.scroll_to_top();
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!(final_y.abs() < 0.5);

    // Scroll to bottom (-1400)
    e.scroll_to_bottom();
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!((final_y - -1400.0).abs() < 0.5);
}

#[test]
fn test_page_down_and_up() {
    let mut e = test_engine(); // visible_h = 600, 80% = 480
    e.scroll_page_down();
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!((final_y - -480.0).abs() < 0.5);

    e.scroll_page_up();
    let (_, positions) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    let final_y = *positions.last().unwrap();
    assert!(final_y.abs() < 0.5);
}

#[test]
fn test_scroll_progress_normalization() {
    let mut e = test_engine(); // max_scroll = 1400
    assert_eq!(e.progress(), 0.0);

    e.scroll_to(-700.0);
    let _ = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!((e.progress() - 0.5).abs() < 0.02);

    e.scroll_to_bottom();
    let _ = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!((e.progress() - 1.0).abs() < 0.01);
}

#[test]
fn test_micro_jitter_deadband_rejection() {
    let mut e = test_engine();
    e.on_wheel_accelerated_dt(0.1, 1.0); // palm noise below JITTER_DEADBAND_PX
    assert_eq!(e.target_y(), 0.0);
    assert!(!e.is_animating());
}

#[test]
fn test_animation_is_frame_rate_independent_and_idle_at_rest() {
    fn run_dt(frame: Duration) -> f32 {
        let mut e = test_engine();
        e.on_wheel_accelerated_dt(-360.0, 1.0);
        let _ = pump_to_settle(&mut e, frame, Duration::from_secs(3));
        assert!(!e.is_animating());
        for _ in 0..25 {
            assert!(e.tick_dt(frame.as_secs_f32()).is_none(), "settled engine must emit zero ticks");
        }
        e.current_y()
    }
    let at_8ms = run_dt(Duration::from_millis(8));
    let at_16ms = run_dt(Duration::from_millis(16));
    assert!((at_8ms - at_16ms).abs() < 1.0, "8ms vs 16ms diverged: {at_8ms} vs {at_16ms}");
    assert!((at_8ms - -360.0).abs() < 0.5);
}

#[test]
fn test_shrinking_content_reclamps_and_zero_content_lock() {
    use sotto_desktop::smooth_scroll::{compute_content_height, compute_visible_height, MIN_VISIBLE_PX};

    assert_eq!(compute_content_height(&[], 10.0), 0.0);
    assert!((compute_content_height(&[150.0], 10.0) - 150.0).abs() < 0.01);
    assert!((compute_content_height(&[100.0, 100.0], -5.0) - 200.0).abs() < 0.01);
    assert!((compute_visible_height(150.0, 220.0, MIN_VISIBLE_PX) - MIN_VISIBLE_PX).abs() < 0.01);

    let mut empty = SmoothScrollEngine::new();
    empty.set_dimensions(400.0, 600.0);
    assert_eq!(empty.progress(), 0.0);
    assert_eq!(empty.max_scroll_limit(), 0.0);
    empty.on_wheel_accelerated_dt(-120.0, 1.0);
    assert_eq!(empty.target_y(), 0.0);

    let mut e = test_engine();
    e.on_wheel_accelerated_dt(-10000.0, 1.0);
    let _ = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    assert!((e.current_y() - -1400.0).abs() < 0.5);

    e.set_dimensions(800.0, 600.0);
    assert!(e.target_y() >= -200.5, "target must re-clamp to -200, got {}", e.target_y());
    let _ = pump_to_settle(&mut e, Duration::from_millis(8), Duration::from_secs(2));
    assert!((e.current_y() - -200.0).abs() < 1.0);
}

#[test]
fn test_large_list_settle_and_anchor_scroll_stability() {
    use sotto_desktop::smooth_scroll::{compute_content_height, CARD_BASE_HEIGHT, ROW_SPACING};

    let heights = vec![140.0f32; 200];
    let content_h = compute_content_height(&heights, 10.0);
    let mut e = SmoothScrollEngine::new();
    e.set_dimensions(content_h, 600.0);
    e.on_wheel_accelerated_dt(-1200.0, 1.0);
    let (frames, _) = pump_to_settle(&mut e, Duration::from_millis(16), Duration::from_secs(2));
    assert!(frames * 16 < 1500 && frames < 120);
    assert!((e.current_y() - -1200.0).abs() < 0.5);

    let mut eng = SmoothScrollEngine::new();
    eng.set_dimensions(3000.0, 600.0);
    eng.scroll_to(-500.0);
    let _ = pump_to_settle(&mut eng, Duration::from_millis(16), Duration::from_secs(2));
    assert!((eng.current_y() - -500.0).abs() < 1.0);

    let inserted_h = CARD_BASE_HEIGHT + ROW_SPACING;
    eng.shift_anchor(-inserted_h);
    assert!((eng.current_y() - -(500.0 + inserted_h)).abs() < 1.0);
    assert!(!eng.is_animating(), "shift_anchor must not trigger an unwanted glide");
}

#[test]
fn test_estimator_table_cpls_gestures_and_aspect_ratios() {
    use sotto_desktop::smooth_scroll::{
        chars_per_line_for, compute_content_height, compute_visible_height,
        estimate_card_height, gesture_pan_delta, CARD_BASE_HEIGHT, LINE_HEIGHT_PX,
        LIST_BOTTOM_PADDING, LIST_OVERSCROLL_PX, ROW_SPACING,
    };

    assert!((estimate_card_height("hello", 40) - CARD_BASE_HEIGHT).abs() < 0.01);
    assert!((estimate_card_height("", 40) - CARD_BASE_HEIGHT).abs() < 0.01);
    assert!((estimate_card_height("a\nb\nc", 40) - (CARD_BASE_HEIGHT + 2.0 * LINE_HEIGHT_PX)).abs() < 0.01);
    assert!((estimate_card_height(&"x".repeat(100), 40) - (CARD_BASE_HEIGHT + 2.0 * LINE_HEIGHT_PX)).abs() < 0.01);
    assert!((estimate_card_height(&"\u{65e5}".repeat(30), 15) - (CARD_BASE_HEIGHT + 3.0 * LINE_HEIGHT_PX)).abs() < 0.01);
    assert!(estimate_card_height("hello", 0) > 0.0);

    let wrapped = estimate_card_height(
        "The quick brown fox jumps over the lazy dog and types words in the dictation studio.",
        25,
    );
    assert!(wrapped >= CARD_BASE_HEIGHT + 3.0 * LINE_HEIGHT_PX);

    assert_eq!(chars_per_line_for(1440, 1.0), 205);
    assert!(chars_per_line_for(0, 1.0) >= 15);
    assert!(chars_per_line_for(800, 0.0) >= 15);

    let mut last = (0, 0);
    assert_eq!(gesture_pan_delta((10, -5), &mut last, true), (0.0, 0.0));
    assert_eq!(gesture_pan_delta((10, 25), &mut last, false), (0.0, 30.0));
    assert_eq!(gesture_pan_delta((4, -25), &mut last, false), (-6.0, -50.0));

    let transcript = "Dictation test with several realistic sentences to check resizing behavior across multiple screen sizes.";
    let mut last_cpl = usize::MAX;
    let mut last_height = 0.0f32;
    for w in [1920, 1440, 1040, 900, 760] {
        let cpl = chars_per_line_for(w, 1.0);
        let h = estimate_card_height(transcript, cpl);
        assert!(cpl <= last_cpl && h >= last_height);
        last_cpl = cpl;
        last_height = h;
    }

    let sample_transcripts = [
        "First dictation note.",
        "Second note: The quick brown fox jumps over the lazy dog and produces smooth voice text.",
        "Third note: Short reply.",
        "Fourth note: Comprehensive report on audio streaming latency and whisper transcription accuracy on Windows 11.",
        "Fifth note: Final item at the bottom of the list.",
    ];
    for (w, h) in [(760, 600), (1040, 840), (1920, 1080), (800, 1200)] {
        let cpl = chars_per_line_for(w, 1.0);
        let heights: Vec<f32> = sample_transcripts.iter().map(|t| estimate_card_height(t, cpl)).collect();
        let content_h = compute_content_height(&heights, ROW_SPACING);
        let total_content_h = content_h + LIST_BOTTOM_PADDING + LIST_OVERSCROLL_PX;
        let visible_h = compute_visible_height(h as f32, 156.0, 100.0);

        let mut scroller = SmoothScrollEngine::new();
        scroller.set_dimensions(total_content_h, visible_h);
        scroller.scroll_to_bottom();
        let max_scroll = (total_content_h - visible_h).max(0.0);
        assert!((scroller.target_y() - (-max_scroll)).abs() < 0.001);
        assert!(total_content_h - content_h >= 16.0 + LIST_OVERSCROLL_PX);
    }
}
