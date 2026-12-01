// Copyright (c) 2026 Sotto
// Headless Offline Per-Step Performance & Regression Budget Suite
//
// Measures every non-network step of the dictation pipeline strictly in memory:
// 1. Hotkey binding planning & inject mode classification (no OS hooks / SendInput)
// 2. Stereo 48 kHz downmix & Blackman-windowed sinc resampling to 16 kHz
// 3. Dual-mic cross-correlation alignment & crossfade splice
// 4. High-pass filtering, trailing silence trim, speech validation, AGC & WAV encode
// 5. Long-form pause-aware chunk splitting, preparation & transcript stitching
// 6. LocalFast text post-processing (fillers, punctuation, IDE/prose formatting)
// 7. In-memory SQLite dictation history insert, query & shrink_memory
// 8. OS/GPU resource snapshot & StepTrace overhead
// 9. Aggregate 5-second end-to-end offline capture-to-DB pipeline breakdown
//
// Zero OS side effects: never installs global hooks, opens clipboard, injects keys,
// opens WASAPI devices, hits network endpoints, or writes to %APPDATA%.

use std::hint::black_box;
use std::time::Instant;

use sotto_desktop::audio::chunker::{
    continuation_prompt, plan_chunk_split_f32, prepare_chunk_f32, stitch_transcripts,
    wav_bytes_for_samples, PreparedChunk, SplitPlan, MIN_PAUSE_MS, RELAXED_PAUSE_MS,
};
use sotto_desktop::audio::filter::{
    apply_digital_gain_f32, trim_trailing_silence_f32, validate_audio_f32, AudioValidation,
    BiquadHighPass, MIN_RECORDING_MS, SILENCE_RMS_THRESHOLD,
};
use sotto_desktop::audio::resample::{
    downmix_interleaved_to_mono, float_to_pcm16, resample_linear, resample_sinc,
    TARGET_SAMPLE_RATE,
};
use sotto_desktop::audio::splice::{
    first_speech_index, splice_takes, SpliceConfig, SpliceOutcome, DEFAULT_SPEECH_RMS,
};
use sotto_desktop::audio::wav::{encode_pcm16_to_wav, parse_wav_header};
use sotto_desktop::cleaner::{PostProcessOptions, PostProcessor};
use sotto_desktop::db::HistoryDb;
use sotto_desktop::hotkey::{plan_binding, TriggerBinding};
use sotto_desktop::inject::should_use_direct_typing;
use sotto_desktop::telemetry::{
    capture_resource_snapshot, capture_resource_snapshot_fast, ResourceSnapshot, StepTrace,
};

fn measure_step<T>(
    step_name: &str,
    budget_ms: f64,
    describe: impl FnOnce(&T, f64) -> String,
    op: impl FnOnce() -> T,
) -> T {
    let start = Instant::now();
    let result = op();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let detail = describe(&result, elapsed_ms);
    println!(
        "[PERF] step={:<34} elapsed={:>7.3}ms budget={:>6.1}ms | {}",
        step_name, elapsed_ms, budget_ms, detail
    );
    assert!(
        elapsed_ms <= budget_ms,
        "Step '{}' exceeded performance budget: {:.3}ms > {:.1}ms ({})",
        step_name,
        elapsed_ms,
        budget_ms,
        detail
    );
    result
}

/// Deterministic speech-like waveform with syllabic AM modulation so
/// cross-correlation peaks sharply without ambiguous periodicity.
fn synth_speech_mono(sample_rate: u32, duration_secs: f32, amp: f32) -> Vec<f32> {
    let len = (sample_rate as f32 * duration_secs) as usize;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let t = i as f32 / sample_rate as f32;
        let tau = std::f32::consts::TAU;
        // Syllabic envelope (~3.5 Hz) + slow cadence modulation (~1.1 Hz) so lags remain unique.
        let env = 0.25
            + 0.75 * (0.5 + 0.5 * (tau * 3.5 * t).sin()) * (0.65 + 0.35 * (tau * 1.13 * t).cos());
        let carrier = 0.55 * (tau * (185.0 + 35.0 * (tau * 1.7 * t).sin()) * t).sin()
            + 0.30 * (tau * 370.0 * t).sin()
            + 0.15 * (tau * 740.0 * t).sin();
        out.push(amp * env * carrier);
    }
    out
}

fn synth_stereo_48k(duration_secs: f32) -> Vec<f32> {
    let mono = synth_speech_mono(48_000, duration_secs, 0.28);
    let mut stereo = Vec::with_capacity(mono.len() * 2);
    for s in mono {
        stereo.push(s);
        stereo.push(s * 0.92);
    }
    stereo
}

#[test]
fn perf_01_hotkey_planning_and_inject_routing() {
    let bindings = [
        TriggerBinding::f8(),
        TriggerBinding::ctrl_shift_space(),
        TriggerBinding::mouse_back(),
        TriggerBinding::normalized(0x0002, None, Some(2)),
    ];
    let (plans_ok, _) = measure_step(
        "01a_hotkey_plan_x1000",
        50.0,
        |&(count, _): &(usize, usize), ms| {
            format!("ops={}, {:.2}us/op", count, (ms * 1000.0) / count as f64)
        },
        || {
            let mut valid = 0usize;
            for _ in 0..250 {
                for b in &bindings {
                    let plan = plan_binding(b);
                    let label = b.display();
                    if !label.is_empty() && !format!("{plan:?}").is_empty() {
                        valid += 1;
                    }
                }
            }
            (valid, valid)
        },
    );
    assert_eq!(plans_ok, 1000);

    let samples = [
        "hello world",
        "Check `pipeline_perf.rs` please.",
        "Line one\nLine two",
        "Café résumé naïve",
        "This transcript is intentionally longer than sixty characters so hybrid routing chooses instant Ctrl+V.",
    ];
    let direct_hits = measure_step(
        "01b_inject_routing_x1000",
        50.0,
        |&hits: &usize, ms| format!("direct_hits={}, {:.2}us/batch", hits, ms * 1000.0 / 200.0),
        || {
            let mut hits = 0usize;
            for _ in 0..200 {
                for text in &samples {
                    if black_box(should_use_direct_typing(text)) {
                        hits += 1;
                    }
                }
            }
            hits
        },
    );
    // Short single-line Unicode/ASCII strings use direct typing; multiline & >60-char strings use clipboard.
    assert_eq!(direct_hits, 600);
}

#[test]
fn perf_02_audio_downmix_and_resample() {
    let stereo_48k = synth_stereo_48k(5.0);
    let mono_48k = measure_step(
        "02a_downmix_48k_stereo_5s",
        100.0,
        |out: &Vec<f32>, _| format!("in={} -> out={} samples", stereo_48k.len(), out.len()),
        || downmix_interleaved_to_mono(&stereo_48k, 2),
    );
    assert_eq!(mono_48k.len(), 240_000);

    let resampled_sinc = measure_step(
        "02b_resample_sinc_48k_to_16k_5s",
        1500.0,
        |out: &Vec<f32>, ms| {
            format!(
                "out={} samples, rtf={:.2}x",
                out.len(),
                5000.0 / ms.max(0.001)
            )
        },
        || resample_sinc(&mono_48k, 48_000, TARGET_SAMPLE_RATE),
    );
    assert_eq!(resampled_sinc.len(), 80_000);

    let resampled_linear = measure_step(
        "02c_resample_linear_48k_to_16k_5s",
        250.0,
        |out: &Vec<f32>, ms| {
            format!(
                "out={} samples, rtf={:.2}x",
                out.len(),
                5000.0 / ms.max(0.001)
            )
        },
        || resample_linear(&mono_48k, 48_000, TARGET_SAMPLE_RATE),
    );
    assert_eq!(resampled_linear.len(), 80_000);
}

#[test]
fn perf_03_dual_mic_align_and_splice() {
    let speech = synth_speech_mono(TARGET_SAMPLE_RATE, 4.0, 0.25);

    // Onboard starts 200ms (3,200 samples) before speech; BT has 300ms (4,800 samples)
    // warmup silence before the same speech => true lag = 3,200 - 4,800 = -1,600 samples.
    let mut onboard = vec![0.0001f32; 3_200];
    onboard.extend_from_slice(&speech);

    let mut bt = vec![0.0f32; 4_800];
    bt.extend(speech.iter().map(|&s| s * 0.85));

    let bt_speech = measure_step(
        "03a_bt_first_speech_detect",
        100.0,
        |idx: &Option<usize>, _| format!("bt_speech_idx={idx:?}"),
        || first_speech_index(&bt, TARGET_SAMPLE_RATE, DEFAULT_SPEECH_RMS, 40),
    )
    .expect("BT speech onset must be detected");

    let predicted_lag = 3_200 - 4_800 + 240; // Slightly off wall-clock prior (15 ms error).
    let outcome = measure_step(
        "03b_splice_takes_4s",
        500.0,
        |o: &SpliceOutcome, _| {
            format!(
                "lag={:?}, conf={:.3}, out_samples={}, fallback={:?}",
                o.lag_samples,
                o.confidence,
                o.samples.len(),
                o.fallback
            )
        },
        || splice_takes(&onboard, &bt, bt_speech, predicted_lag, SpliceConfig::default()),
    );
    assert!(outcome.fallback.is_none(), "unexpected fallback: {:?}", outcome.fallback);
    assert!(outcome.confidence > 0.75, "low correlation: {}", outcome.confidence);
    assert!(outcome.lag_samples.is_some());
}

#[test]
fn perf_04_filter_trim_agc_and_wav_encode() {
    let speech = synth_speech_mono(TARGET_SAMPLE_RATE, 5.0, 0.14);
    let mut raw = Vec::with_capacity(speech.len() + 9_600);
    // Inject DC offset + 35 Hz low-frequency rumble removed by 80 Hz HPF.
    for (i, &s) in speech.iter().enumerate() {
        let t = i as f32 / TARGET_SAMPLE_RATE as f32;
        let rumble = 0.03 * (std::f32::consts::TAU * 35.0 * t).sin();
        raw.push(0.02 + rumble + s);
    }
    raw.extend(std::iter::repeat_n(0.0f32, 9_600)); // 600ms trailing silence

    let wav_bytes = measure_step(
        "04_hpf_trim_validate_agc_wav_5s",
        300.0,
        |wav: &Vec<u8>, _| format!("wav_bytes={}", wav.len()),
        || {
            let mut buf = raw;
            let mut hpf = BiquadHighPass::new(80.0, TARGET_SAMPLE_RATE as f32);
            hpf.process_slice(&mut buf);
            let _trimmed = trim_trailing_silence_f32(
                &mut buf,
                TARGET_SAMPLE_RATE,
                SILENCE_RMS_THRESHOLD,
                120,
            );
            let validation = validate_audio_f32(
                &buf,
                TARGET_SAMPLE_RATE,
                MIN_RECORDING_MS,
                SILENCE_RMS_THRESHOLD,
            );
            assert!(
                matches!(validation, AudioValidation::Valid { .. }),
                "expected valid audio, got {validation:?}"
            );
            let _gain = apply_digital_gain_f32(&mut buf, 0.85, 16.0);
            let pcm16 = float_to_pcm16(&buf);
            encode_pcm16_to_wav(&pcm16, TARGET_SAMPLE_RATE)
        },
    );

    let header = parse_wav_header(&wav_bytes).expect("encoded WAV header must parse cleanly");
    assert_eq!(header.sample_rate, TARGET_SAMPLE_RATE);
    assert_eq!(header.num_channels, 1);
}

#[test]
fn perf_05_long_form_pause_chunker_and_stitch() {
    let sr = TARGET_SAMPLE_RATE as usize;
    let seg1 = synth_speech_mono(TARGET_SAMPLE_RATE, 24.0, 0.25);
    let pause = vec![0.0f32; (sr as f32 * 1.1) as usize];
    let seg2 = synth_speech_mono(TARGET_SAMPLE_RATE, 18.0, 0.25);

    let mut long_audio = Vec::with_capacity(seg1.len() + pause.len() + seg2.len());
    long_audio.extend_from_slice(&seg1);
    long_audio.extend_from_slice(&pause);
    long_audio.extend_from_slice(&seg2);

    let soft_bytes = wav_bytes_for_samples(sr * 20);
    let hard_bytes = wav_bytes_for_samples(sr * 40);

    let plan = measure_step(
        "05a_plan_chunk_split_43s",
        300.0,
        |p: &Option<SplitPlan>, _| format!("plan={p:?}"),
        || {
            plan_chunk_split_f32(
                &long_audio,
                soft_bytes,
                hard_bytes,
                MIN_PAUSE_MS,
                RELAXED_PAUSE_MS,
                15_000,
            )
        },
    )
    .expect("pause around 25s must produce a split plan");

    let chunk_samples = long_audio[..plan.sample_index].to_vec();
    let prepared = measure_step(
        "05b_prepare_chunk_25s",
        500.0,
        |c: &Option<PreparedChunk>, _| {
            let c = c.as_ref().unwrap();
            format!(
                "wav={}KB, duration={}ms, gain={:.2}",
                c.wav_bytes.len() / 1024,
                c.duration_ms,
                c.digital_gain
            )
        },
        || prepare_chunk_f32(chunk_samples, false),
    )
    .expect("chunk must validate and encode");
    assert!(prepared.samples_f32.is_none());

    let stitched = measure_step(
        "05c_prompt_and_stitch_x200",
        100.0,
        |s: &String, ms| format!("len={}, {:.2}us/iter", s.len(), ms * 1000.0 / 200.0),
        || {
            let parts = [
                "First sentence ending cleanly.",
                "second chunk continues,",
                "with proper punctuation!",
                "and dash-joined words -",
                "keep going smoothly.",
            ];
            let mut last = String::new();
            for _ in 0..200 {
                let joined = stitch_transcripts(parts);
                let _prompt = continuation_prompt(&joined);
                last = joined;
            }
            last
        },
    );
    assert!(stitched.contains("First sentence ending cleanly."));
}

#[test]
fn perf_06_post_process_local_fast() {
    let processor = PostProcessor::new(PostProcessOptions::default());
    let inputs = [
        ("um so basically we should uh deploy the fix before friday", Some("Slack"), Some(4200)),
        ("open file desktop slash src slash main dot rs and check line forty two", Some("Cursor"), Some(5100)),
        ("you know i think the latency dropped from two hundred ms to forty ms", Some("Notes"), Some(3800)),
        ("please send an email to engineering about the new release notes", Some("Outlook"), Some(3400)),
    ];

    let total_chars = measure_step(
        "06_post_process_local_fast_x100",
        250.0,
        |&chars: &usize, ms| format!("out_chars={}, {:.3}ms/100_calls", chars, ms),
        || {
            let mut chars = 0usize;
            for _ in 0..25 {
                for &(raw, app, dur) in &inputs {
                    let cleaned = processor.process_local_with_duration(raw, app, dur);
                    assert!(!cleaned.is_empty());
                    chars += cleaned.len();
                }
            }
            chars
        },
    );
    assert!(total_chars > 0);
}

#[test]
fn perf_07_history_db_in_memory_ops() {
    let db = HistoryDb::open_in_memory().expect("in-memory sqlite db must open");

    let count = measure_step(
        "07_history_db_100_insert_and_query",
        500.0,
        |&cnt: &usize, ms| format!("rows={}, {:.3}ms/op", cnt, ms / 100.0),
        || {
            for i in 0..100 {
                db.insert(
                    &format!("Dictation sample number {i} testing offline SQLite insert throughput."),
                    2500 + (i as i32) * 10,
                    "Visual Studio Code",
                )
                .expect("insert must succeed");
            }
            let recent = db.get_recent(25).expect("get_recent must succeed");
            assert_eq!(recent.len(), 25);
            let cnt = db.get_count().expect("get_count must succeed");
            db.shrink_memory();
            cnt
        },
    );
    assert_eq!(count, 100);
}

#[test]
fn perf_08_telemetry_snapshot_and_trace() {
    let fast = measure_step(
        "08a_capture_resource_snapshot_fast",
        150.0,
        |snap: &ResourceSnapshot, _| {
            format!(
                "ram_ws={:.1}MB, ram_priv={:.1}MB, cpu_ms={}",
                snap.ram_ws_mb, snap.ram_private_mb, snap.cpu_time_ms
            )
        },
        capture_resource_snapshot_fast,
    );
    assert!(fast.ram_ws_mb >= 0.0);

    let full = measure_step(
        "08b_capture_resource_snapshot_full",
        350.0,
        |snap: &ResourceSnapshot, _| {
            format!(
                "ram_ws={:.1}MB, ram_priv={:.1}MB, cpu_ms={}",
                snap.ram_ws_mb, snap.ram_private_mb, snap.cpu_time_ms
            )
        },
        capture_resource_snapshot,
    );
    assert!(full.ram_ws_mb >= 0.0);

    let step_count = measure_step(
        "08c_step_trace_x100",
        100.0,
        |&steps: &usize, ms| format!("recorded_steps={}, {:.2}us/trace", steps, ms * 10.0),
        || {
            let mut total = 0usize;
            for _ in 0..100 {
                let mut trace = StepTrace::start("capture_started", None);
                for name in [
                    "audio_downmix",
                    "audio_resample",
                    "audio_filter",
                    "audio_encode_wav",
                    "post_process",
                    "inject_route",
                ] {
                    let _ = black_box(trace.mark(name, None));
                }
                let (steps, _summary) = trace.into_steps_and_summary();
                total += steps.len();
            }
            total
        },
    );
    let _ = step_count;
}

#[test]
fn perf_09_end_to_end_offline_pipeline_budget() {
    let stereo_48k = synth_stereo_48k(5.0);
    let processor = PostProcessor::new(PostProcessOptions::default());
    let db = HistoryDb::open_in_memory().expect("in-memory db must open");

    let (wav_len, cleaned, direct_type) = measure_step(
        "09_e2e_offline_5s_capture_to_db",
        2500.0,
        |(wav_len, text, direct): &(usize, String, bool), ms| {
            format!(
                "wav={}KB, cleaned_len={}, direct_type={}, overhead_ms={:.2}",
                wav_len / 1024,
                text.len(),
                direct,
                ms
            )
        },
        || {
            let mono_48k = downmix_interleaved_to_mono(&stereo_48k, 2);
            let mut mono_16k = resample_sinc(&mono_48k, 48_000, TARGET_SAMPLE_RATE);

            let mut hpf = BiquadHighPass::new(80.0, TARGET_SAMPLE_RATE as f32);
            hpf.process_slice(&mut mono_16k);
            let _ = trim_trailing_silence_f32(
                &mut mono_16k,
                TARGET_SAMPLE_RATE,
                SILENCE_RMS_THRESHOLD,
                120,
            );
            let validation = validate_audio_f32(
                &mono_16k,
                TARGET_SAMPLE_RATE,
                MIN_RECORDING_MS,
                SILENCE_RMS_THRESHOLD,
            );
            assert!(matches!(validation, AudioValidation::Valid { .. }));
            let _ = apply_digital_gain_f32(&mut mono_16k, 0.85, 16.0);

            let pcm16 = float_to_pcm16(&mono_16k);
            let wav = encode_pcm16_to_wav(&pcm16, TARGET_SAMPLE_RATE);
            assert!(parse_wav_header(&wav).is_ok());

            let cleaned = processor.process_local_with_duration(
                "um this is an offline end to end pipeline benchmark test",
                Some("Notepad"),
                Some(5000),
            );
            let direct = should_use_direct_typing(&cleaned);
            let _ = db
                .insert(&cleaned, 5000, "Notepad")
                .expect("in-memory DB save must succeed");

            (wav.len(), cleaned, direct)
        },
    );

    assert!(wav_len > 100_000);
    assert!(!cleaned.is_empty());
    let _ = direct_type;
}
