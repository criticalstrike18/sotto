// Copyright (c) 2026 Sotto
// Silence, Ghost-Tap Filter, 80Hz Rumble Highpass & Adaptive Soft-Knee AGC Booster

pub const MIN_RECORDING_MS: u32 = 250;
pub const SILENCE_RMS_THRESHOLD: f32 = 0.0006; // ~ -64dBFS (Ultra-sensitive to distant & whispered voice)

#[derive(Debug, Clone, PartialEq)]
pub enum AudioValidation {
    Valid {
        duration_ms: u32,
        rms: f32,
        peak: f32,
    },
    DiscardGhostTap {
        duration_ms: u32,
    },
    DiscardSilence {
        rms: f32,
    },
}

/// 2nd-Order Butterworth High-Pass Filter (Biquad IIR) for removing DC offset,
/// 50/60 Hz mains hum, desk vibrations, and laptop fan rumble.
pub struct BiquadHighPass {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl BiquadHighPass {
    pub fn new(cutoff_hz: f32, sample_rate: f32) -> Self {
        let w0 = 2.0 * std::f32::consts::PI * cutoff_hz / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * std::f32::consts::FRAC_1_SQRT_2);

        let b0 = (1.0 + cos_w0) / 2.0;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) / 2.0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }

    pub fn process_slice(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }
}

/// Target active-speech RMS sweet spot for NeMo/Parakeet acoustic encoders (~ -23.7 dBFS),
/// preserving healthy plosive headroom while avoiding soft-knee saturation and flat-top clipping.
pub const TARGET_VOCAL_ACTIVE_RMS: f32 = 0.065;

/// Strips deterministic leading exact-zero init blocks (e.g. ~350 ms WASAPI/driver resume zeros)
/// while retaining `keep_pad_ms` of leading silence so the first consonant never starts abruptly.
pub fn strip_leading_exact_zeros_f32(
    samples: &mut Vec<f32>,
    sample_rate: u32,
    min_zero_ms: u32,
    keep_pad_ms: u32,
) -> usize {
    if samples.is_empty() || sample_rate == 0 {
        return 0;
    }
    let min_zero_samples = (sample_rate as usize * min_zero_ms as usize) / 1000;
    let keep_pad_samples = (sample_rate as usize * keep_pad_ms as usize) / 1000;
    let first_nonzero = samples.iter().position(|&s| s.abs() > 0.0).unwrap_or(samples.len());
    if first_nonzero < min_zero_samples || first_nonzero <= keep_pad_samples {
        return 0;
    }
    let drop_len = first_nonzero - keep_pad_samples;
    samples.drain(0..drop_len);
    drop_len
}

/// Noise-relative trailing silence trim for Parakeet/Cohere/NeMo/Whisper encoders.
/// Computes a 15th-percentile noise floor and 80th-percentile active-speech level so
/// it strips:
/// 1. Steady post-speech room hum / trailing decay
/// 2. Isolated trailing clicks (<= 40 ms)
/// 3. Isolated low-energy breath/noise bursts (<= 560 ms) separated from speech by >= 360 ms of quiet
/// while keeping loud final spoken words and `pad_ms` of natural decay untouched.
pub fn trim_trailing_silence_adaptive_f32(
    samples: &mut Vec<f32>,
    sample_rate: u32,
    pad_ms: u32,
) -> usize {
    let frame_len = (sample_rate as usize * 20) / 1000;
    if frame_len == 0 || samples.len() < frame_len * 4 {
        return 0;
    }
    let energies: Vec<f32> = samples
        .chunks_exact(frame_len)
        .map(compute_rms_f32)
        .collect();
    let mut sorted = energies.clone();
    let nf = percentile_f32(&mut sorted, 15);
    let p80 = percentile_f32(&mut sorted, 80);
    let threshold = (nf * 2.5).max((p80 * 0.22).min(0.025)).max(0.0020);
    let active: Vec<bool> = energies.iter().map(|&e| e >= threshold).collect();

    let mut end_f = active.len();
    while end_f > 0 && !active[end_f - 1] {
        end_f -= 1;
    }
    if end_f == 0 {
        return 0;
    }

    // Peel off isolated trailing clicks (<= 40ms) or weak breath/noise bursts (<= 560ms)
    // preceded by >= 360ms of quiet room tone. Preserve real loud final words (>= 0.72 * p80).
    if energies.len() >= 10 {
        while end_f > 0 {
            let mut run_start = end_f;
            let mut bridged_gap = false;
            while run_start > 0 {
                if active[run_start - 1] {
                    run_start -= 1;
                    bridged_gap = false;
                } else if !bridged_gap && run_start >= 2 && active[run_start - 2] {
                    run_start -= 1;
                    bridged_gap = true;
                } else {
                    break;
                }
            }
            let run_len = end_f - run_start;
            let mut q_start = run_start;
            while q_start > 0 && !active[q_start - 1] {
                q_start -= 1;
            }
            let quiet_before = run_start - q_start;
            if q_start > 0 && run_len <= 2 {
                end_f = q_start;
                continue;
            }
            if q_start > 0 && quiet_before >= 18 && run_len <= 28 {
                let burst_peak = energies[run_start..end_f]
                    .iter()
                    .copied()
                    .fold(0.0f32, f32::max);
                if burst_peak < p80 * 0.72 {
                    end_f = q_start;
                    continue;
                }
            }
            break;
        }
    }

    let pad_samples = (sample_rate as usize * pad_ms as usize) / 1000;
    let safe_end = (end_f * frame_len + pad_samples).min(samples.len());
    if safe_end < samples.len() {
        let trimmed = samples.len() - safe_end;
        samples.truncate(safe_end);
        trimmed
    } else {
        0
    }
}

/// Checks whether an unpadded clip contains sustained speech-level energy above room noise,
/// blocking residual room tone / chime-only ghost takes from being amplified by AGC and decoded.
pub fn has_speech_above_noise_f32(samples: &[f32], sample_rate: u32) -> bool {
    let frame_len = (sample_rate as usize * 20) / 1000;
    if frame_len == 0 || samples.len() < frame_len * 10 {
        return true;
    }
    let mut energies: Vec<f32> = samples
        .chunks_exact(frame_len)
        .map(compute_rms_f32)
        .filter(|&e| e > 1e-6)
        .collect();
    if energies.len() < 10 {
        return false;
    }
    let nf = percentile_f32(&mut energies, 15);
    let max_frame = energies.iter().copied().fold(0.0f32, f32::max);
    if max_frame < 0.0025 {
        return false;
    }
    let gate = (nf * 2.5).max(0.0020);
    let active_frames = energies.iter().filter(|&&e| e >= gate).count();
    active_frames >= 3
}

/// Ensures at least `pad_ms` of quiet edge margin at both start and end when audio begins/ends
/// abruptly, avoiding consonant truncation on 80 ms Conformer encoder frames.
pub fn ensure_edge_silence_pad_f32(
    samples: &mut Vec<f32>,
    sample_rate: u32,
    pad_ms: u32,
) {
    let edge_samples = (sample_rate as usize * 20) / 1000;
    let pad_samples = (sample_rate as usize * pad_ms as usize) / 1000;
    if edge_samples == 0 || pad_samples == 0 || samples.len() < edge_samples * 2 {
        return;
    }
    let active_est = compute_rms_f32(samples);
    let abrupt_gate = (active_est * 0.4).max(0.006);
    if compute_rms_f32(&samples[..edge_samples]) >= abrupt_gate {
        let mut padded = Vec::with_capacity(pad_samples + samples.len());
        padded.resize(pad_samples, 0.0);
        padded.extend_from_slice(samples);
        *samples = padded;
    }
    if compute_rms_f32(&samples[samples.len() - edge_samples..]) >= abrupt_gate {
        samples.resize(samples.len() + pad_samples, 0.0);
    }
}

/// Computes the normalized Root Mean Square (RMS) energy in `[0.0, 1.0]` for `f32` samples.
pub fn compute_rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let x = s as f64;
            x * x
        })
        .sum();

    ((sum_sq / (samples.len() as f64)).sqrt() as f32).min(1.0)
}

/// Computes the normalized peak amplitude in `[0.0, 1.0]` for `f32` samples.
pub fn compute_peak_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    samples
        .iter()
        .map(|&s| s.abs())
        .fold(0.0f32, f32::max)
        .min(1.0)
}

/// Computes the normalized Root Mean Square (RMS) energy in `[0.0, 1.0]`.
pub fn compute_rms(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let norm = (s as f64) / 32768.0;
            norm * norm
        })
        .sum();

    ((sum_sq / (samples.len() as f64)).sqrt() as f32).min(1.0)
}

/// Computes the normalized peak amplitude in `[0.0, 1.0]`.
pub fn compute_peak(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    let max_abs = samples.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0);
    ((max_abs as f32) / 32768.0).min(1.0)
}

fn validate_metrics(len: usize, sample_rate: u32, min_duration_ms: u32, silence_threshold_rms: f32, rms: f32, peak: f32) -> AudioValidation {
    if sample_rate == 0 || len == 0 {
        return AudioValidation::DiscardGhostTap { duration_ms: 0 };
    }

    let duration_ms = ((len as f64) / (sample_rate as f64) * 1000.0) as u32;
    if duration_ms < min_duration_ms {
        return AudioValidation::DiscardGhostTap { duration_ms };
    }
    if rms < silence_threshold_rms {
        return AudioValidation::DiscardSilence { rms };
    }

    AudioValidation::Valid {
        duration_ms,
        rms,
        peak,
    }
}

/// Inspects recording duration and RMS energy in `f32` to filter out accidental key taps and silence.
pub fn validate_audio_f32(
    samples: &[f32],
    sample_rate: u32,
    min_duration_ms: u32,
    silence_threshold_rms: f32,
) -> AudioValidation {
    validate_metrics(
        samples.len(),
        sample_rate,
        min_duration_ms,
        silence_threshold_rms,
        compute_rms_f32(samples),
        compute_peak_f32(samples),
    )
}

/// Inspects recording duration and RMS energy to filter out accidental key taps and silence.
pub fn validate_audio(
    samples: &[i16],
    sample_rate: u32,
    min_duration_ms: u32,
    silence_threshold_rms: f32,
) -> AudioValidation {
    validate_metrics(
        samples.len(),
        sample_rate,
        min_duration_ms,
        silence_threshold_rms,
        compute_rms(samples),
        compute_peak(samples),
    )
}

fn trailing_silence_truncate_len<T>(
    samples: &[T],
    sample_rate: u32,
    speech_threshold_rms: f32,
    pad_ms: u32,
    frame_rms_fn: impl Fn(&[T]) -> f32,
) -> Option<usize> {
    if samples.is_empty() || sample_rate == 0 {
        return None;
    }
    let frame_samples = (sample_rate as usize * 20) / 1000;
    if frame_samples == 0 || samples.len() <= frame_samples {
        return None;
    }

    let pad_samples = (sample_rate as usize * pad_ms as usize) / 1000;
    let mut last_speech_idx = None;
    let mut end_idx = samples.len();
    while end_idx >= frame_samples {
        let start_idx = end_idx - frame_samples;
        if frame_rms_fn(&samples[start_idx..end_idx]) >= speech_threshold_rms {
            last_speech_idx = Some(end_idx);
            break;
        }
        end_idx = start_idx;
    }

    let speech_end = last_speech_idx?;
    let safe_end = (speech_end + pad_samples).min(samples.len());
    (safe_end < samples.len()).then_some(safe_end)
}

/// Trims trailing silence from an `f32` buffer before quantization so quiet decay
/// is evaluated in full dynamic range.
pub fn trim_trailing_silence_f32(
    samples: &mut Vec<f32>,
    sample_rate: u32,
    speech_threshold_rms: f32,
    pad_ms: u32,
) -> usize {
    if let Some(safe_end) = trailing_silence_truncate_len(
        samples,
        sample_rate,
        speech_threshold_rms,
        pad_ms,
        compute_rms_f32,
    ) {
        let trimmed = samples.len() - safe_end;
        samples.truncate(safe_end);
        trimmed
    } else {
        0
    }
}

/// Trims trailing silence from the end of a PCM16 buffer to prevent Whisper from
/// hallucinating endings (such as "thanks", "thank you", or YouTube outro phrases)
/// during room noise or pauses after speech has stopped.
///
/// Keeps `pad_ms` (e.g. 100ms) of acoustic decay after the last detected speech frame.
pub fn trim_trailing_silence(
    samples: &mut Vec<i16>,
    sample_rate: u32,
    speech_threshold_rms: f32,
    pad_ms: u32,
) -> usize {
    if let Some(safe_end) = trailing_silence_truncate_len(
        samples,
        sample_rate,
        speech_threshold_rms,
        pad_ms,
        compute_rms,
    ) {
        let trimmed = samples.len() - safe_end;
        samples.truncate(safe_end);
        trimmed
    } else {
        0
    }
}

fn percentile_f32(values: &mut [f32], pct: usize) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let idx = ((values.len() - 1) * pct.min(100)) / 100;
    let (_, &mut val, _) = values.select_nth_unstable_by(idx, |a, b| {
        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
    });
    val
}

/// Speech-Aware Dynamic Automatic Gain Control (AGC) in `f32` with Tanh Soft-Knee Limiter.
/// Evaluates active-speech RMS and 98th-percentile 20ms frame peaks so isolated transient
/// clicks (mouse/keyboard taps) never starve quiet speech, while compressing transients > 0.85.
pub fn apply_digital_gain_f32(samples: &mut [f32], target_peak: f32, max_gain: f32) -> f32 {
    if samples.is_empty() {
        return 1.0;
    }

    let raw_peak = compute_peak_f32(samples);
    let raw_rms = compute_rms_f32(samples);
    if raw_peak < 0.0005 {
        return 1.0;
    }

    const FRAME_LEN: usize = 320; // 20 ms @ 16 kHz
    let (active_rms, noise_floor, sustained_peak) = if samples.len() >= FRAME_LEN * 2 {
        let mut frame_rms = Vec::with_capacity(samples.len() / FRAME_LEN);
        let mut frame_peaks = Vec::with_capacity(samples.len() / FRAME_LEN);
        for chunk in samples.chunks_exact(FRAME_LEN) {
            let mut sum_sq = 0.0f64;
            let mut pk = 0.0f32;
            for &s in chunk {
                let x = s as f64;
                sum_sq += x * x;
                pk = pk.max(s.abs());
            }
            frame_rms.push((sum_sq / FRAME_LEN as f64).sqrt() as f32);
            frame_peaks.push(pk);
        }
        let mut rms_sorted = frame_rms.clone();
        let nf = percentile_f32(&mut rms_sorted, 15);
        let sus_pk = percentile_f32(&mut frame_peaks, 98).max(0.0005);

        let speech_gate = (nf * 2.2).max(0.0015);
        let click_ceiling = (sus_pk * 1.5).max(0.01);
        let mut active_sq = 0.0f64;
        let mut active_count = 0usize;
        for (&r, &pk) in frame_rms.iter().zip(frame_peaks.iter()) {
            // Exclude isolated transient clicks above 98th-percentile frame peak from speech RMS.
            if r >= speech_gate && pk <= click_ceiling {
                active_sq += (r as f64) * (r as f64);
                active_count += 1;
            }
        }
        let act_rms = if active_count >= 3 || (active_count > 0 && active_count * 10 >= frame_rms.len()) {
            (active_sq / active_count as f64).sqrt() as f32
        } else {
            // Fallback to median frame RMS so a single outlier spike never skews continuous speech.
            percentile_f32(&mut rms_sorted, 50).max(0.0005)
        };
        (act_rms, nf, sus_pk)
    } else {
        (raw_rms, raw_rms, raw_peak)
    };

    if sustained_peak >= target_peak && active_rms >= TARGET_VOCAL_ACTIVE_RMS {
        return 1.0;
    }

    // Do not amplify already-loud speech (e.g. active_rms >= 0.085) unless an explicit
    // high peak-limiting target (>0.80) was requested (e.g. soft-knee compression tests).
    if active_rms >= TARGET_VOCAL_ACTIVE_RMS && target_peak <= 0.80 && raw_peak >= 0.35 {
        return 1.0;
    }

    let peak_gain = (target_peak / sustained_peak.max(0.0005)).max(1.0);
    let rms_gain = if active_rms > 0.0005 {
        (TARGET_VOCAL_ACTIVE_RMS / active_rms).max(1.0)
    } else {
        peak_gain
    };

    // Cap live speech (`target_peak <= 0.80`) strictly at `peak_gain` (never `* 1.6` overdrive
    // into soft-knee flat-top clipping) while keeping quiet speech well-normalized for NeMo's
    // per-feature mel normalization. Callers requesting explicit high-peak limiting (> 0.80)
    // still engage the soft-knee limiter above 0.85.
    let mut desired_gain = if target_peak > 0.80 {
        rms_gain.max(peak_gain)
    } else {
        rms_gain.min(peak_gain)
    };
    // Avoid over-amplifying room hiss / breath noise into phantom words ("Mm.", "Uh.").
    if noise_floor > 0.0005 && active_rms > noise_floor * 1.5 {
        let noise_cap = (0.012 / noise_floor).max(1.0);
        desired_gain = desired_gain.min(noise_cap);
    }
    let applied_gain = desired_gain.min(max_gain).max(1.0);

    if applied_gain <= 1.01 {
        return 1.0;
    }

    let knee_threshold = 0.85f32;
    let inv_knee = 1.0 / (1.0 - knee_threshold);

    for s in samples.iter_mut() {
        let x = *s * applied_gain;
        let abs_x = x.abs();
        let y = if abs_x <= knee_threshold {
            x
        } else {
            let over = abs_x - knee_threshold;
            let compressed = knee_threshold + (1.0 - knee_threshold) * (over * inv_knee).tanh();
            if x >= 0.0 { compressed } else { -compressed }
        };
        *s = y.clamp(-0.98, 0.98);
    }

    applied_gain
}

/// Speech-Aware Dynamic Automatic Gain Control (AGC) with Tanh Soft-Knee Limiter.
pub fn apply_digital_gain(samples: &mut [i16], target_peak: f32, max_gain: f32) -> f32 {
    if samples.is_empty() {
        return 1.0;
    }
    let mut floats: Vec<f32> = samples.iter().map(|&s| (s as f32) / 32768.0).collect();
    let gain = apply_digital_gain_f32(&mut floats, target_peak, max_gain);
    if gain > 1.0 {
        for (dst, &src) in samples.iter_mut().zip(floats.iter()) {
            let clamped = src.clamp(-1.0, 1.0);
            *dst = if clamped >= 0.0 {
                (clamped * 32767.0).round() as i16
            } else {
                (clamped * 32768.0).round() as i16
            };
        }
    }
    gain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ghost_tap_filter() {
        // 100ms of 16kHz audio = 1600 samples (< 250ms min)
        let short_audio = vec![5000i16; 1600];
        let res = validate_audio(&short_audio, 16000, 250, SILENCE_RMS_THRESHOLD);
        assert_eq!(res, AudioValidation::DiscardGhostTap { duration_ms: 100 });
    }

    #[test]
    fn test_silence_filter() {
        // 500ms of absolute silence
        let silent_audio = vec![0i16; 8000];
        let res = validate_audio(&silent_audio, 16000, 250, SILENCE_RMS_THRESHOLD);
        assert_eq!(res, AudioValidation::DiscardSilence { rms: 0.0 });
    }

    #[test]
    fn test_valid_speech_audio() {
        // 1 second of audible signal
        let speech: Vec<i16> = (0..16000)
            .map(|i| {
                let t = (i as f32) / 16000.0;
                ((t * 300.0 * 2.0 * std::f32::consts::PI).sin() * 8000.0) as i16
            })
            .collect();

        let res = validate_audio(&speech, 16000, 250, SILENCE_RMS_THRESHOLD);
        match res {
            AudioValidation::Valid { duration_ms, rms, peak } => {
                assert_eq!(duration_ms, 1000);
                assert!(rms > 0.1);
                assert!(peak > 0.2);
            }
            other => panic!("Expected Valid, got {:?}", other),
        }
    }

    #[test]
    fn test_digital_gain_quiet_speech() {
        let mut quiet = vec![1000i16; 4000];
        let gain = apply_digital_gain(&mut quiet, 0.6, 3.0);
        assert!(gain > 1.0);
        assert!(quiet[0] > 1000);
    }

    #[test]
    fn test_highpass_dc_rejection() {
        let mut hp = BiquadHighPass::new(80.0, 16000.0);
        // Constant DC offset of 0.5
        let mut dc = vec![0.5f32; 1600]; // 100ms
        hp.process_slice(&mut dc);
        // After settling, DC should be close to 0.0
        let last_samples = &dc[1500..];
        for &s in last_samples {
            assert!(s.abs() < 0.005, "DC offset not rejected: {}", s);
        }
    }

    #[test]
    fn test_highpass_passes_speech_frequencies() {
        let mut hp = BiquadHighPass::new(80.0, 16000.0);
        // 1000 Hz tone (vocal formant region)
        let mut tone: Vec<f32> = (0..1600)
            .map(|i| {
                let t = (i as f32) / 16000.0;
                (t * 1000.0 * 2.0 * std::f32::consts::PI).sin()
            })
            .collect();
        hp.process_slice(&mut tone);
        // After settling, 1000Hz amplitude should be near 1.0
        let settled_peak = tone[800..].iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!((settled_peak - 1.0).abs() < 0.05, "1000Hz tone attenuated: {}", settled_peak);
    }

    #[test]
    fn test_soft_knee_limiting_no_hard_clipping() {
        // Feed high amplitude audio that requires compression
        let mut audio: Vec<i16> = (0..1600)
            .map(|i| {
                let t = (i as f32) / 1600.0;
                ((t * 200.0 * 2.0 * std::f32::consts::PI).sin() * 20000.0) as i16
            })
            .collect();
        let gain = apply_digital_gain(&mut audio, 0.90, 4.0);
        assert!(gain > 1.0);
        // Confirm no samples exceed 32767
        let peak = compute_peak(&audio);
        assert!(peak <= 1.0);
    }

    #[test]
    fn test_trim_trailing_silence() {
        // 1 second of speech (16000 samples with strong amplitude) followed by 1 second of silence
        let mut audio = Vec::with_capacity(32000);
        for i in 0..16000 {
            let t = (i as f32) / 16000.0;
            audio.push(((t * 300.0 * 2.0 * std::f32::consts::PI).sin() * 8000.0) as i16);
        }
        // 16000 samples of low amplitude silence (room noise)
        audio.extend(vec![10i16; 16000]);

        assert_eq!(audio.len(), 32000);
        // Trim trailing silence with 100ms (1600 samples) padding
        let trimmed = trim_trailing_silence(&mut audio, 16000, 0.003, 100);
        assert!(trimmed > 0);
        // Target length should be around 16000 + 1600 = 17600
        assert_eq!(audio.len(), 17600);
        assert_eq!(trimmed, 14400); // 900ms of dead silence trimmed
    }

    #[test]
    fn test_f32_agc_boosts_quiet_speech_despite_isolated_click() {
        // 2 seconds of quiet speech (~0.005 RMS) + one 1ms isolated click peaking at 0.90.
        let mut samples: Vec<f32> = (0..32_000)
            .map(|i| {
                let t = (i as f32) / 16000.0;
                (t * 260.0 * 2.0 * std::f32::consts::PI).sin() * 0.007
            })
            .collect();
        for s in &mut samples[8000..8016] {
            *s = 0.90;
        }
        let gain = apply_digital_gain_f32(&mut samples, 0.72, 24.0);
        assert!(
            gain > 8.0,
            "Isolated click must not prevent boosting quiet speech, got gain={}",
            gain
        );
        let boosted_speech_rms = compute_rms_f32(&samples[16000..32000]);
        assert!(boosted_speech_rms > 0.05, "Speech RMS remained too low: {}", boosted_speech_rms);
        assert!(compute_peak_f32(&samples) <= 1.0);
    }

    #[test]
    fn test_adaptive_trim_removes_isolated_click_and_weak_breath_tail() {
        let sr = 16_000u32;
        let mut audio = Vec::new();
        // 2.0s of active speech
        for i in 0..(sr * 2) {
            let t = i as f32 / sr as f32;
            audio.push((t * 250.0 * std::f32::consts::TAU).sin() * 0.12);
        }
        // 0.8s room tone
        audio.extend(vec![0.001f32; (sr as f32 * 0.8) as usize]);
        // 0.3s weak breath/noise burst (~0.03 RMS << 0.72 * p80)
        for i in 0..(sr as f32 * 0.3) as usize {
            let t = i as f32 / sr as f32;
            audio.push((t * 310.0 * std::f32::consts::TAU).sin() * 0.04);
        }
        let orig_len = audio.len();
        let trimmed = trim_trailing_silence_adaptive_f32(&mut audio, sr, 150);
        assert!(trimmed > (sr as usize * 800) / 1000, "expected breath tail trimmed, got {trimmed}");
        assert!(audio.len() < orig_len);
        assert!(audio.len() >= (sr * 2) as usize);
    }

    #[test]
    fn test_adaptive_trim_preserves_loud_final_word_after_pause() {
        let sr = 16_000u32;
        let mut audio = Vec::new();
        for i in 0..(sr * 2) {
            let t = i as f32 / sr as f32;
            audio.push((t * 250.0 * std::f32::consts::TAU).sin() * 0.12);
        }
        audio.extend(vec![0.001f32; (sr as f32 * 0.6) as usize]);
        // Loud real final word (300ms @ 0.11 amp)
        for i in 0..(sr as f32 * 0.3) as usize {
            let t = i as f32 / sr as f32;
            audio.push((t * 260.0 * std::f32::consts::TAU).sin() * 0.11);
        }
        let orig_len = audio.len();
        let trimmed = trim_trailing_silence_adaptive_f32(&mut audio, sr, 150);
        assert_eq!(trimmed, 0, "loud final word after pause must not be trimmed");
        assert_eq!(audio.len(), orig_len);
    }

    #[test]
    fn test_has_speech_above_noise_rejects_room_noise_and_accepts_speech() {
        let sr = 16_000u32;
        let room_noise: Vec<f32> = (0..6400)
            .map(|i| if i % 2 == 0 { 0.0015 } else { -0.0014 })
            .collect();
        assert!(!has_speech_above_noise_f32(&room_noise, sr));

        let mut quiet_speech = room_noise.clone();
        for i in 2000..4400 {
            let t = i as f32 / sr as f32;
            quiet_speech[i] = (t * 240.0 * std::f32::consts::TAU).sin() * 0.008;
        }
        assert!(has_speech_above_noise_f32(&quiet_speech, sr));
    }
}

