// Copyright (c) 2026 Sotto
// Tiny synthesized dictation cues, played from memory through winmm.
//
// Design notes:
//   - Two pure sine bells a perfect fourth apart: G4 -> C5 on start, C5 -> G4
//     on stop. This mirrors the reference "digital success" cue, whose measured
//     notes were 394 Hz and 526 Hz (a 4:3 interval) with almost no harmonics.
//   - The reference's signature is the contrast between a fast, soft attack and
//     a long, smooth exponential ring. We keep that shape but shorten the tail
//     so a dictation cue never competes with the first spoken syllable.
//   - The second bell enters 87 ms after the first and both decay with a 68 ms
//     time constant. A short cosine fade closes the buffer, so the shortened
//     tail ends at silence instead of clicking.
//   - No square waves, no hard clipping, no system "ding", and no MP3 asset.
//     WAVs are synthesized once at first use and kept in static storage because
//     PlaySoundW(SND_MEMORY | SND_ASYNC) reads the buffer asynchronously.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const SAMPLE_RATE: u32 = 48_000;
const TOTAL_MS: u32 = 300;
const NOTE_START_S: f32 = 0.005;
const SECOND_NOTE_DELAY_S: f32 = 0.087;
const ATTACK_S: f32 = 0.004;
const DECAY_S: f32 = 0.068;
const FADE_OUT_S: f32 = 0.025;
const PEAK: f32 = 0.16;

// Equal-tempered G4 and C5. The reference measured ~394 Hz and ~527 Hz, which
// is the same perfect-fourth interval with roughly ten cents of tuning offset.
const G4_HZ: f32 = 392.00;
const C5_HZ: f32 = 523.25;

static ENABLED: AtomicBool = AtomicBool::new(true);
static LAST_START_CHIME_MS: AtomicU64 = AtomicU64::new(0);
static LAST_STOP_CHIME_MS: AtomicU64 = AtomicU64::new(0);
static START_WAV: OnceLock<Vec<u8>> = OnceLock::new();
static STOP_WAV: OnceLock<Vec<u8>> = OnceLock::new();

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Returns true when chimes are enabled or a start/stop cue fired within `max_age_ms`.
pub fn recent_chime_window(max_age_ms: u64) -> bool {
    if enabled() {
        return true;
    }
    let now = now_epoch_ms();
    let last_start = LAST_START_CHIME_MS.load(Ordering::Relaxed);
    let last_stop = LAST_STOP_CHIME_MS.load(Ordering::Relaxed);
    (last_start > 0 && now.saturating_sub(last_start) <= max_age_ms)
        || (last_stop > 0 && now.saturating_sub(last_stop) <= max_age_ms)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChimeSuppressResult {
    pub head_suppressed: bool,
    pub tail_suppressed: bool,
    pub muted_frames: usize,
    pub notched_spans: usize,
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

fn start_wav() -> &'static [u8] {
    START_WAV.get_or_init(|| {
        crate::audio::wav::encode_pcm16_to_wav(&synthesize(G4_HZ, C5_HZ), SAMPLE_RATE)
    })
}

fn stop_wav() -> &'static [u8] {
    STOP_WAV.get_or_init(|| {
        crate::audio::wav::encode_pcm16_to_wav(&synthesize(C5_HZ, G4_HZ), SAMPLE_RATE)
    })
}

/// Pre-synthesizes start and stop cue buffers so the first take has zero synthesis overhead.
pub fn warm_up() {
    if enabled() {
        let _ = start_wav();
        let _ = stop_wav();
    }
}

/// Soft rising fourth: "I am listening."
pub fn play_start() {
    if enabled() {
        LAST_START_CHIME_MS.store(now_epoch_ms(), Ordering::Relaxed);
        play_wav(start_wav());
    }
}

/// Soft falling fourth: "take captured."
pub fn play_stop() {
    if enabled() {
        LAST_STOP_CHIME_MS.store(now_epoch_ms(), Ordering::Relaxed);
        play_wav(stop_wav());
    }
}

fn goertzel_power(samples: &[f32], sample_rate: u32, freq_hz: f32) -> f32 {
    if samples.is_empty() || sample_rate == 0 {
        return 0.0;
    }
    let omega = std::f32::consts::TAU * freq_hz / sample_rate as f32;
    let coeff = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in samples {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let mag_sq = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
    let n = samples.len() as f32;
    (mag_sq / (n * n)) * 2.0
}

fn apply_biquad_notch_pass(samples: &mut [f32], sample_rate: f32, freq_hz: f32, q: f32) {
    let w0 = std::f32::consts::TAU * freq_hz / sample_rate;
    let sin_w0 = w0.sin();
    let cos_w0 = w0.cos();
    let alpha = sin_w0 / (2.0 * q);
    let a0 = 1.0 + alpha;
    let b0 = 1.0 / a0;
    let b1 = (-2.0 * cos_w0) / a0;
    let b2 = 1.0 / a0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;

    let (mut x1, mut x2, mut y1, mut y2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for s in samples.iter_mut() {
        let x = *s;
        let y = b0 * x + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        x2 = x1;
        x1 = x;
        y2 = y1;
        y1 = y;
        *s = y;
    }
}

/// Zero-phase (forward + backward) high-Q biquad notch filter at `freq_hz`.
fn apply_zero_phase_notch(samples: &mut [f32], sample_rate: u32, freq_hz: f32, q: f32) {
    if samples.len() < 8 || sample_rate == 0 || freq_hz >= sample_rate as f32 * 0.45 {
        return;
    }
    apply_biquad_notch_pass(samples, sample_rate as f32, freq_hz, q);
    samples.reverse();
    apply_biquad_notch_pass(samples, sample_rate as f32, freq_hz, q);
    samples.reverse();
}

#[derive(Clone, Copy)]
struct ChimeSpan {
    start: usize,
    end: usize,
    has_g4: bool,
    has_c5: bool,
    is_head: bool,
}

fn detect_chime_spans_in_window(
    samples: &[f32],
    sample_rate: u32,
    win_start: usize,
    win_end: usize,
    is_head: bool,
) -> Vec<ChimeSpan> {
    let win_len = (sample_rate as usize * 50) / 1000;
    let hop_len = (sample_rate as usize * 25) / 1000;
    if win_len < 160 || hop_len == 0 || win_end.saturating_sub(win_start) < win_len {
        return Vec::new();
    }

    // (start, end, g4_cand, c5_cand, g4_ultra, c5_ultra)
    let mut frames: Vec<(usize, usize, bool, bool, bool, bool)> = Vec::new();
    let mut pos = win_start;
    while pos + win_len <= win_end {
        let seg = &samples[pos..pos + win_len];
        let p_tot: f32 = seg.iter().map(|&v| v * v).sum::<f32>() / seg.len() as f32;
        if p_tot >= 1e-7 {
            let eg4 = goertzel_power(seg, sample_rate, G4_HZ);
            let ec5 = goertzel_power(seg, sample_rate, C5_HZ);
            let eg4_h2 = goertzel_power(seg, sample_rate, G4_HZ * 2.0);
            let ec5_h2 = goertzel_power(seg, sample_rate, C5_HZ * 2.0);
            let e260 = goertzel_power(seg, sample_rate, 260.0);
            let e455 = goertzel_power(seg, sample_rate, 455.0);
            let e620 = goertzel_power(seg, sample_rate, 620.0);
            let e720 = goertzel_power(seg, sample_rate, 720.0);

            let tg4 = eg4 / ((e260 + e455 + e720) / 3.0).max(1e-12);
            let tc5 = ec5 / ((e455 + e620 + e720) / 3.0).max(1e-12);
            let pg4 = eg4 / p_tot;
            let pc5 = ec5 / p_tot;
            let h2g = eg4_h2 / eg4.max(1e-12);
            let h2c = ec5_h2 / ec5.max(1e-12);

            let g4_cand = tg4 >= 12.0 && pg4 >= 0.14 && h2g <= 0.30;
            let c5_cand = tc5 >= 12.0 && pc5 >= 0.14 && h2c <= 0.30;
            let g4_ultra = tg4 >= 50.0 && pg4 >= 0.45 && h2g <= 0.10;
            let c5_ultra = tc5 >= 50.0 && pc5 >= 0.45 && h2c <= 0.10;
            frames.push((pos, pos + win_len, g4_cand, c5_cand, g4_ultra, c5_ultra));
        } else {
            frames.push((pos, pos + win_len, false, false, false, false));
        }
        pos += hop_len;
    }

    let pre_pad = (sample_rate as usize * 15) / 1000;
    let post_pad = (sample_rate as usize * 40) / 1000;
    let merge_gap = (sample_rate as usize * 50) / 1000;
    let mut spans: Vec<ChimeSpan> = Vec::new();

    for idx in 0..frames.len() {
        let (s, e, g4, c5, g4u, c5u) = frames[idx];
        let lo = idx.saturating_sub(14);
        let hi = (idx + 15).min(frames.len());
        let paired_g4 = g4 && frames[lo..hi].iter().any(|f| f.3);
        let paired_c5 = c5 && frames[lo..hi].iter().any(|f| f.2);
        if !(g4u || c5u || paired_g4 || paired_c5) {
            continue;
        }
        let sp_start = s.saturating_sub(pre_pad);
        let sp_end = (e + post_pad).min(samples.len());
        let span_g4 = g4 || g4u;
        let span_c5 = c5 || c5u;
        if let Some(last) = spans.last_mut() {
            if sp_start <= last.end + merge_gap {
                last.end = last.end.max(sp_end);
                last.has_g4 |= span_g4;
                last.has_c5 |= span_c5;
                continue;
            }
        }
        spans.push(ChimeSpan {
            start: sp_start,
            end: sp_end,
            has_g4: span_g4,
            has_c5: span_c5,
            is_head,
        });
    }

    spans
}

fn frame_energy(slice: &[f32]) -> f32 {
    if slice.is_empty() {
        return 0.0;
    }
    slice.iter().map(|&v| v * v).sum::<f32>() / slice.len() as f32
}

/// Detects and removes Sotto's synthesized start/stop sine bells (`G4 = 392 Hz`, `C5 = 523.25 Hz`)
/// from the leading and/or trailing `1200 ms` windows of a 16 kHz mono capture before AGC.
///
/// Uses a zero-phase Q=10 notch across detected chime spans so overlapping speech is preserved,
/// and smoothly attenuates chime-only frames where the notch removes >= 65% of frame energy.
pub fn suppress_chime_bleed_f32(
    samples: &mut [f32],
    sample_rate: u32,
    check_head: bool,
    check_tail: bool,
) -> ChimeSuppressResult {
    let mut result = ChimeSuppressResult::default();
    if samples.is_empty() || sample_rate == 0 || (!check_head && !check_tail) {
        return result;
    }

    let edge_window = (sample_rate as usize * 1200) / 1000;
    let mut spans: Vec<ChimeSpan> = Vec::new();
    if check_head {
        let end = edge_window.min(samples.len());
        spans.extend(detect_chime_spans_in_window(samples, sample_rate, 0, end, true));
    }
    if check_tail {
        let start = samples.len().saturating_sub(edge_window);
        // Avoid double-scanning the exact same range on short clips (< 1.2s) already checked as head.
        if !check_head || start > 0 {
            spans.extend(detect_chime_spans_in_window(
                samples,
                sample_rate,
                start,
                samples.len(),
                false,
            ));
        }
    }
    if spans.is_empty() {
        return result;
    }

    // Merge any overlapping head/tail spans cleanly.
    spans.sort_by_key(|s| s.start);
    let mut merged: Vec<ChimeSpan> = Vec::with_capacity(spans.len());
    for sp in spans {
        if let Some(last) = merged.last_mut() {
            if sp.start <= last.end {
                last.end = last.end.max(sp.end);
                last.has_g4 |= sp.has_g4;
                last.has_c5 |= sp.has_c5;
                last.is_head |= sp.is_head;
                continue;
            }
        }
        merged.push(sp);
    }

    let fade_len = (sample_rate as usize * 10) / 1000;
    let frame_len = (sample_rate as usize * 20) / 1000;

    for sp in merged {
        let seg_len = sp.end.saturating_sub(sp.start);
        if seg_len < 16 {
            continue;
        }
        let original = samples[sp.start..sp.end].to_vec();
        let mut processed = original.clone();
        if sp.has_g4 {
            apply_zero_phase_notch(&mut processed, sample_rate, G4_HZ, 10.0);
        }
        if sp.has_c5 {
            apply_zero_phase_notch(&mut processed, sample_rate, C5_HZ, 10.0);
        }

        // Mute chime-only 20 ms frames (>= 65% of energy was pure G4/C5 bell tone),
        // keeping overlapping speech intact.
        if frame_len > 0 && seg_len >= frame_len {
            let mut off = 0usize;
            while off + frame_len <= seg_len {
                let e_before = frame_energy(&original[off..off + frame_len]);
                let e_after = frame_energy(&processed[off..off + frame_len]);
                if e_before > 1e-7 && e_after <= e_before * 0.35 {
                    let f_fade = (sample_rate as usize * 4).div_ceil(1000).min(frame_len / 2);
                    for k in 0..frame_len {
                        let gain = if k < f_fade {
                            0.5 * (1.0 + (std::f32::consts::PI * k as f32 / f_fade as f32).cos())
                        } else if k >= frame_len - f_fade {
                            let rem = frame_len - 1 - k;
                            0.5 * (1.0 + (std::f32::consts::PI * rem as f32 / f_fade as f32).cos())
                        } else {
                            0.0
                        };
                        processed[off + k] *= gain;
                    }
                    result.muted_frames += 1;
                }
                off += frame_len;
            }
        }

        // Smooth boundary crossfade so notching never introduces edge clicks.
        let boundary_fade = fade_len.min(seg_len / 2);
        for k in 0..seg_len {
            let blend = if k < boundary_fade {
                (k as f32 + 1.0) / (boundary_fade as f32 + 1.0)
            } else if k >= seg_len - boundary_fade {
                ((seg_len - k) as f32) / (boundary_fade as f32 + 1.0)
            } else {
                1.0
            };
            samples[sp.start + k] = original[k] * (1.0 - blend) + processed[k] * blend;
        }

        result.notched_spans += 1;
        if sp.is_head {
            result.head_suppressed = true;
        } else {
            result.tail_suppressed = true;
        }
    }

    result
}

fn synthesize(first_hz: f32, second_hz: f32) -> Vec<i16> {
    let samples = (SAMPLE_RATE as f32 * TOTAL_MS as f32 / 1000.0) as usize;
    let total_s = TOTAL_MS as f32 / 1000.0;
    let fade_start_s = total_s - FADE_OUT_S;
    let mut floats = Vec::with_capacity(samples);
    let mut peak = 0.0f32;

    for index in 0..samples {
        let t = index as f32 / SAMPLE_RATE as f32;
        let first = bell(t - NOTE_START_S, first_hz);
        let second = bell(t - NOTE_START_S - SECOND_NOTE_DELAY_S, second_hz);
        let mut value = first + second;

        // Close the shortened ring smoothly. Without this the exponential tail
        // would be chopped at roughly -27 dB and could click on small speakers.
        if t > fade_start_s {
            let fade = ((total_s - t) / FADE_OUT_S).clamp(0.0, 1.0);
            value *= fade * fade * (3.0 - 2.0 * fade);
        }

        peak = peak.max(value.abs());
        floats.push(value);
    }

    // Normalize in float space before the i16 conversion. Converting first
    // would saturate the overlapping bells and make the final cue quieter than
    // intended.
    let gain = if peak > 0.0 { PEAK / peak } else { 0.0 };
    floats
        .into_iter()
        .map(|value| {
            (value * gain * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16
        })
        .collect()
}

fn bell(t: f32, hz: f32) -> f32 {
    if t < 0.0 {
        return 0.0;
    }

    // A raised-cosine attack removes the leading edge without softening the
    // "struck glass" transient that gives the reference its digital character.
    let attack = (t / ATTACK_S).clamp(0.0, 1.0);
    let attack = attack * attack * (3.0 - 2.0 * attack);
    let decay = (-t / DECAY_S).exp();
    (std::f32::consts::TAU * hz * t).sin() * attack * decay
}

#[cfg(target_os = "windows")]
fn play_wav(bytes: &'static [u8]) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

    // winmm plays asynchronously; a tiny thread keeps first-use driver setup
    // off the hotkey path. The buffer is static, so it outlives playback.
    let _ = std::thread::Builder::new()
        .name("sotto-chime".to_string())
        .spawn(move || unsafe {
            let ok = PlaySoundW(
                bytes.as_ptr() as *const u16,
                std::ptr::null_mut(),
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
            if ok == 0 {
                eprintln!("[Chime] PlaySoundW rejected the in-memory cue");
            }
        });
}

#[cfg(not(target_os = "windows"))]
fn play_wav(_bytes: &'static [u8]) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::wav::parse_wav_header;

    fn goertzel_energy(pcm: &[i16], hz: f32) -> f32 {
        let omega = std::f32::consts::TAU * hz / SAMPLE_RATE as f32;
        let coeff = 2.0 * omega.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &sample in pcm {
            let s0 = sample as f32 / i16::MAX as f32 + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        (s1 * s1 + s2 * s2 - coeff * s1 * s2).sqrt()
    }

    #[test]
    fn cues_are_short_and_quiet() {
        for pcm in [synthesize(G4_HZ, C5_HZ), synthesize(C5_HZ, G4_HZ)] {
            let duration_ms = pcm.len() as u32 * 1000 / SAMPLE_RATE;
            assert!(
                (280..=330).contains(&duration_ms),
                "cue duration should stay near 300 ms, got {duration_ms}"
            );
            let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            let peak_ratio = peak as f32 / i16::MAX as f32;
            assert!(
                (0.13..=0.19).contains(&peak_ratio),
                "cue peak should stay soft, got {peak_ratio}"
            );
            assert!(pcm.iter().any(|s| *s != 0), "cue must contain audio");
        }
    }

    #[test]
    fn cues_keep_the_two_note_fourth_signature() {
        let start = synthesize(G4_HZ, C5_HZ);
        let stop = synthesize(C5_HZ, G4_HZ);
        let first_window =
            (0.010 * SAMPLE_RATE as f32) as usize..(0.075 * SAMPLE_RATE as f32) as usize;
        let second_window =
            (0.110 * SAMPLE_RATE as f32) as usize..(0.220 * SAMPLE_RATE as f32) as usize;

        let start_first_g4 = goertzel_energy(&start[first_window.clone()], G4_HZ);
        let start_first_c5 = goertzel_energy(&start[first_window.clone()], C5_HZ);
        let start_second_g4 = goertzel_energy(&start[second_window.clone()], G4_HZ);
        let start_second_c5 = goertzel_energy(&start[second_window.clone()], C5_HZ);
        assert!(
            start_first_g4 > start_first_c5 * 4.0,
            "start cue must open on G4 (G4 {start_first_g4}, C5 {start_first_c5})"
        );
        assert!(
            start_second_c5 > start_second_g4 * 2.0,
            "start cue must answer on C5 (C5 {start_second_c5}, G4 {start_second_g4})"
        );

        let stop_first_g4 = goertzel_energy(&stop[first_window.clone()], G4_HZ);
        let stop_first_c5 = goertzel_energy(&stop[first_window.clone()], C5_HZ);
        let stop_second_g4 = goertzel_energy(&stop[second_window.clone()], G4_HZ);
        let stop_second_c5 = goertzel_energy(&stop[second_window.clone()], C5_HZ);
        assert!(
            stop_first_c5 > stop_first_g4 * 4.0,
            "stop cue must open on C5 (C5 {stop_first_c5}, G4 {stop_first_g4})"
        );
        assert!(
            stop_second_g4 > stop_second_c5 * 2.0,
            "stop cue must answer on G4 (G4 {stop_second_g4}, C5 {stop_second_c5})"
        );

        assert!((C5_HZ / G4_HZ - 4.0 / 3.0).abs() < 0.01);
    }

    #[test]
    fn start_and_stop_are_distinct() {
        let start = synthesize(G4_HZ, C5_HZ);
        let stop = synthesize(C5_HZ, G4_HZ);
        assert_ne!(start, stop);
    }

    #[test]
    fn cues_have_soft_edges_and_a_clean_decay() {
        for pcm in [synthesize(G4_HZ, C5_HZ), synthesize(C5_HZ, G4_HZ)] {
            let head = pcm[..8].iter().map(|s| s.unsigned_abs()).max().unwrap();
            let tail = pcm[pcm.len() - 8..]
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap();
            assert!(head < 500, "cue must start near silence, got {head}");
            assert!(tail < 500, "cue must end near silence, got {tail}");

            let early =
                &pcm[(0.090 * SAMPLE_RATE as f32) as usize..(0.130 * SAMPLE_RATE as f32) as usize];
            let late =
                &pcm[(0.260 * SAMPLE_RATE as f32) as usize..(0.290 * SAMPLE_RATE as f32) as usize];
            let early_rms = (early.iter().map(|s| (*s as f64).powi(2)).sum::<f64>()
                / early.len() as f64)
                .sqrt();
            let late_rms =
                (late.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / late.len() as f64).sqrt();
            assert!(
                late_rms < early_rms * 0.25,
                "cue should decay smoothly (early {early_rms}, late {late_rms})"
            );
        }
    }

    #[test]
    fn cues_are_valid_wav_images() {
        let wav = crate::audio::wav::encode_pcm16_to_wav(&synthesize(G4_HZ, C5_HZ), SAMPLE_RATE);
        let header = parse_wav_header(&wav).expect("cue must be a valid PCM WAV");
        assert_eq!(header.num_channels, 1);
        assert_eq!(header.sample_rate, SAMPLE_RATE);
        assert_eq!(header.bits_per_sample, 16);
    }

    fn synthesize_at_16k(first_hz: f32, second_hz: f32, amp: f32) -> Vec<f32> {
        let sr = 16_000u32;
        let len = (sr * TOTAL_MS) as usize / 1000;
        let total_s = TOTAL_MS as f32 / 1000.0;
        let fade_start_s = total_s - FADE_OUT_S;
        (0..len)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let mut v = bell(t - NOTE_START_S, first_hz)
                    + bell(t - NOTE_START_S - SECOND_NOTE_DELAY_S, second_hz);
                if t > fade_start_s {
                    let fade = ((total_s - t) / FADE_OUT_S).clamp(0.0, 1.0);
                    v *= fade * fade * (3.0 - 2.0 * fade);
                }
                v * amp
            })
            .collect()
    }

    fn broadband_speech(len: usize, sr: u32) -> Vec<f32> {
        (0..len)
            .map(|i| {
                let t = i as f32 / sr as f32;
                let a = (std::f32::consts::TAU * 220.0 * t).sin() * 0.04;
                let b = (std::f32::consts::TAU * 690.0 * t).sin() * 0.03;
                let c = (std::f32::consts::TAU * 1150.0 * t).sin() * 0.02;
                a + b + c
            })
            .collect()
    }

    #[test]
    fn suppress_chime_bleed_removes_head_and_tail_chimes_and_preserves_speech() {
        let sr = 16_000u32;
        let mut buf = vec![0.0005f32; 1_600]; // 100ms room tone
        let start_chime = synthesize_at_16k(G4_HZ, C5_HZ, 0.06);
        let speech = broadband_speech(16_000 * 2, sr); // 2.0s speech
        let stop_chime = synthesize_at_16k(C5_HZ, G4_HZ, 0.06);
        let speech_start = buf.len() + start_chime.len() + 1_600;
        let speech_end = speech_start + speech.len();
        buf.extend_from_slice(&start_chime);
        buf.extend(vec![0.0005f32; 1_600]);
        buf.extend_from_slice(&speech);
        buf.extend(vec![0.0005f32; 1_600]);
        let tail_start = buf.len();
        buf.extend_from_slice(&stop_chime);
        buf.extend(vec![0.0005f32; 1_600]);

        let head_e_before = frame_energy(&buf[1_600..1_600 + start_chime.len()]);
        let tail_e_before = frame_energy(&buf[tail_start..tail_start + stop_chime.len()]);
        let speech_e_before = frame_energy(&buf[speech_start..speech_end]);

        let res = suppress_chime_bleed_f32(&mut buf, sr, true, true);
        assert!(res.head_suppressed, "expected start chime suppression");
        assert!(res.tail_suppressed, "expected stop chime suppression");
        assert!(res.muted_frames >= 2, "expected chime-only frames muted");

        let head_e_after = frame_energy(&buf[1_600..1_600 + start_chime.len()]);
        let tail_e_after = frame_energy(&buf[tail_start..tail_start + stop_chime.len()]);
        let speech_e_after = frame_energy(&buf[speech_start..speech_end]);

        assert!(
            head_e_after < head_e_before * 0.05,
            "start chime not strongly suppressed: before={head_e_before}, after={head_e_after}"
        );
        assert!(
            tail_e_after < tail_e_before * 0.05,
            "stop chime not strongly suppressed: before={tail_e_before}, after={tail_e_after}"
        );
        assert!(
            (speech_e_after - speech_e_before).abs() < speech_e_before * 0.01,
            "speech outside chime windows must stay untouched"
        );
    }

    #[test]
    fn suppress_chime_bleed_ignores_clean_speech_without_chime() {
        let sr = 16_000u32;
        let mut buf = broadband_speech(16_000 * 3, sr);
        let before = buf.clone();
        let res = suppress_chime_bleed_f32(&mut buf, sr, true, true);
        assert_eq!(res.notched_spans, 0);
        assert_eq!(buf, before);
    }
}
