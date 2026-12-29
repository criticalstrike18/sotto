// Copyright (c) 2026 Sotto
// Pause-aware long-recording chunk planner.
//
// The provider upload limit is a hard ~25 MB per request. A 16 kHz mono PCM16
// WAV reaches that budget after roughly 13.6 minutes, so a recording that is
// allowed to run longer must be cut into uploadable chunks. Cutting on a byte
// boundary clips a syllable in half and makes both Whisper halves hallucinate.
//
// This module is deliberately pure: it only inspects already-normalized 16 kHz
// mono PCM16 samples. It finds the last real pause before the byte budget so the
// recorder can seal a chunk while the user keeps talking, and it provides the
// small text helpers that keep the stitched transcript seamless.

use crate::audio::filter::{
    apply_digital_gain_f32, compute_rms, compute_rms_f32, validate_audio_f32, AudioValidation,
    BiquadHighPass, MIN_RECORDING_MS, SILENCE_RMS_THRESHOLD,
};
use crate::audio::resample::{float_to_pcm16, TARGET_SAMPLE_RATE};
use crate::audio::wav::encode_pcm16_to_wav;

/// Standard 44-byte PCM WAV header.
pub const WAV_HEADER_BYTES: usize = 44;

/// Never build a request larger than this. Providers reject files at/above
/// 25 MB; 24,000,000 bytes leaves room for multipart headers, the prompt, and
/// the model field without assuming the provider means MiB rather than MB.
pub const HARD_REQUEST_BYTES: usize = 24_000_000;

/// Start looking for a pause at this size. The gap between soft and hard is the
/// "safe search window": a normal speaker will pause at least once inside it,
/// so we almost never have to cut through a word at the hard limit.
pub const SOFT_REQUEST_BYTES: usize = 20_000_000;

/// A pause must be at least this long to be a deliberate chunk boundary.
pub const MIN_PAUSE_MS: u32 = 900;

/// If the buffer has already reached the hard limit and no long pause exists,
/// accept a shorter breath before falling back to a hard byte cut.
pub const RELAXED_PAUSE_MS: u32 = 400;

/// Do not create tiny chunks; a sealed chunk is worth a network round-trip.
pub const MIN_CHUNK_MS: u32 = 30_000;

/// Energy analysis frame. 20 ms matches the existing VAD/splice code.
pub const FRAME_MS: u32 = 20;

/// How much previous transcript to feed back as the next request's prompt.
/// Whisper's prompt is limited to roughly 224 tokens; 200 characters of the
/// tail is comfortably inside that budget and preserves tone and spelling.
pub const PROMPT_TAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitReason {
    /// Split at the end of a detected pause.
    Pause,
    /// No acceptable pause was found before the hard byte ceiling.
    HardLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitPlan {
    /// Number of 16 kHz samples that belong to the chunk being sealed.
    pub sample_index: usize,
    pub reason: SplitReason,
    /// Measured silence length for a pause split; zero for a hard cut.
    pub pause_ms: u32,
}

/// One normalized chunk ready for upload or local inference.
/// `samples_f32` is populated only when the active provider is Local so cloud
/// queues never hold an extra f32 copy alongside `wav_bytes`.
#[derive(Debug, Clone)]
pub struct PreparedChunk {
    pub wav_bytes: Vec<u8>,
    pub samples_f32: Option<Vec<f32>>,
    pub duration_ms: u32,
    pub rms: f32,
    pub peak: f32,
    pub digital_gain: f32,
}

pub fn wav_bytes_for_samples(samples: usize) -> usize {
    WAV_HEADER_BYTES + samples.saturating_mul(2)
}

pub fn samples_for_wav_bytes(bytes: usize) -> usize {
    bytes.saturating_sub(WAV_HEADER_BYTES) / 2
}

/// Chooses whether `samples` should be sealed into a chunk right now.
pub fn plan_chunk_split(
    samples: &[i16],
    soft_bytes: usize,
    hard_bytes: usize,
    min_pause_ms: u32,
    relaxed_pause_ms: u32,
    min_chunk_ms: u32,
) -> Option<SplitPlan> {
    plan_chunk_split_impl(
        samples,
        soft_bytes,
        hard_bytes,
        min_pause_ms,
        relaxed_pause_ms,
        min_chunk_ms,
        compute_rms,
    )
}

/// Float32 variant of [`plan_chunk_split`] used by the full-precision capture path.
pub fn plan_chunk_split_f32(
    samples: &[f32],
    soft_bytes: usize,
    hard_bytes: usize,
    min_pause_ms: u32,
    relaxed_pause_ms: u32,
    min_chunk_ms: u32,
) -> Option<SplitPlan> {
    plan_chunk_split_impl(
        samples,
        soft_bytes,
        hard_bytes,
        min_pause_ms,
        relaxed_pause_ms,
        min_chunk_ms,
        compute_rms_f32,
    )
}

fn plan_chunk_split_impl<T>(
    samples: &[T],
    soft_bytes: usize,
    hard_bytes: usize,
    min_pause_ms: u32,
    relaxed_pause_ms: u32,
    min_chunk_ms: u32,
    frame_rms_fn: impl Fn(&[T]) -> f32 + Copy,
) -> Option<SplitPlan> {
    if samples.is_empty() {
        return None;
    }

    let hard_samples = samples_for_wav_bytes(hard_bytes);
    let soft_samples = samples_for_wav_bytes(soft_bytes);
    if samples.len() < soft_samples {
        return None;
    }

    let min_chunk_samples =
        ((min_chunk_ms as u64 * TARGET_SAMPLE_RATE as u64) / 1000) as usize;
    let early_soft_floor = soft_samples.saturating_sub(TARGET_SAMPLE_RATE as usize * 2);

    // First choice: the latest deliberate pause between slightly before the soft threshold
    // and the hard ceiling, preferring natural sentence breaks over later hard cuts.
    if let Some(pause) = find_last_pause(
        samples,
        hard_samples.min(samples.len()),
        min_chunk_samples,
        min_pause_ms,
        frame_rms_fn,
    ) {
        if pause.sample_index >= early_soft_floor {
            return Some(pause);
        }
    }

    if samples.len() < hard_samples {
        return None;
    }

    // The buffer is already at the upload ceiling. Try a shorter breath before
    // resorting to a hard cut; this is still much better than slicing a word.
    if let Some(pause) = find_last_pause(
        samples,
        hard_samples,
        min_chunk_samples,
        relaxed_pause_ms,
        frame_rms_fn,
    ) {
        if pause.sample_index >= early_soft_floor {
            return Some(pause);
        }
    }

    // Last resort: snap hard cut to the lowest-energy 10ms frame within the last 1.0s
    // so syllables are least likely to be clipped right at `hard_samples`.
    let snap_window = (TARGET_SAMPLE_RATE as usize).min(hard_samples / 4);
    let snap_start = hard_samples.saturating_sub(snap_window);
    let snap_frame = ((TARGET_SAMPLE_RATE as u64 * 10) / 1000) as usize;
    let mut best_idx = hard_samples.max(1);
    let mut best_rms = f32::INFINITY;
    if snap_frame > 0 && hard_samples <= samples.len() && hard_samples >= snap_start + snap_frame {
        let mut pos = snap_start;
        while pos + snap_frame <= hard_samples {
            let rms = frame_rms_fn(&samples[pos..pos + snap_frame]);
            if rms < best_rms {
                best_rms = rms;
                best_idx = pos + snap_frame / 2;
            }
            pos += snap_frame;
        }
    }

    Some(SplitPlan {
        sample_index: best_idx.max(1),
        reason: SplitReason::HardLimit,
        pause_ms: 0,
    })
}

/// Finds the latest silence run that ends at or before `search_end` and lasts
/// at least `min_pause_ms`.
fn find_last_pause<T>(
    samples: &[T],
    search_end: usize,
    min_chunk_samples: usize,
    min_pause_ms: u32,
    frame_rms_fn: impl Fn(&[T]) -> f32,
) -> Option<SplitPlan> {
    let frame_len = ((TARGET_SAMPLE_RATE as u64 * FRAME_MS as u64) / 1000) as usize;
    if frame_len == 0 || samples.len() < frame_len {
        return None;
    }

    let search_end = search_end.min(samples.len());
    let frame_count = search_end / frame_len;
    if frame_count == 0 {
        return None;
    }

    // A frame is "silent" when it sits close to the room's noise floor. Using
    // a percentile keeps the detector working in quiet rooms and in noisy ones
    // without a user-facing sensitivity setting.
    let mut energies = Vec::with_capacity(frame_count);
    for idx in 0..frame_count {
        let start = idx * frame_len;
        energies.push(frame_rms_fn(&samples[start..start + frame_len]));
    }
    // Percentile selection reorders its input, so score a copy and keep the
    // time-ordered energies intact for the pause walk below.
    let mut sorted = energies.clone();
    let noise_floor = percentile(&mut sorted, 15).unwrap_or(0.0);
    let speech_p75 = percentile(&mut sorted, 75).unwrap_or(noise_floor);
    // Scale pause gate cleanly for both quiet un-gained mics (~0.0012 floor) and
    // louder/post-AGC audio (~0.018 floor) without ever creeping into active speech.
    let upper_cap = (speech_p75 * 0.65).clamp(0.0060, 0.045);
    let threshold = (noise_floor * 1.8).clamp(0.0012, upper_cap);

    let min_pause_samples = ((min_pause_ms as u64 * TARGET_SAMPLE_RATE as u64) / 1000) as usize;
    let mut best: Option<SplitPlan> = None;
    let mut run_start: Option<usize> = None;

    for (idx, &rms) in energies.iter().enumerate() {
        let start = idx * frame_len;
        let end = start + frame_len;

        if rms <= threshold {
            if run_start.is_none() {
                run_start = Some(start);
            }
        } else if let Some(run_begin) = run_start.take() {
            consider_run(
                run_begin,
                start,
                min_pause_samples,
                min_chunk_samples,
                search_end,
                &mut best,
            );
        }

        if end >= search_end {
            break;
        }
    }

    if let Some(run_begin) = run_start {
        consider_run(
            run_begin,
            search_end.min(frame_count * frame_len),
            min_pause_samples,
            min_chunk_samples,
            search_end,
            &mut best,
        );
    }

    best
}

fn consider_run(
    start: usize,
    end: usize,
    min_pause_samples: usize,
    min_chunk_samples: usize,
    search_end: usize,
    best: &mut Option<SplitPlan>,
) {
    if end < start || end > search_end {
        return;
    }
    let pause_samples = end - start;
    if pause_samples < min_pause_samples || end < min_chunk_samples {
        return;
    }
    // Split at the pause midpoint (retaining at least 150ms lead-in for chunk k+1 when
    // available) so the next chunk never starts flush on a consonant.
    let midpoint = start + pause_samples / 2;
    let lead_in_cap = end.saturating_sub((TARGET_SAMPLE_RATE as usize * 150) / 1000);
    let cut = midpoint.min(lead_in_cap.max(start));
    if best.map(|b| cut > b.sample_index).unwrap_or(true) {
        *best = Some(SplitPlan {
            sample_index: cut,
            reason: SplitReason::Pause,
            pause_ms: (pause_samples as u64 * 1000 / TARGET_SAMPLE_RATE as u64) as u32,
        });
    }
}

fn percentile(values: &mut [f32], pct: usize) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    let pct = pct.min(100);
    let index = ((values.len() - 1) * pct) / 100;
    let (_, &mut value, _) = values.select_nth_unstable_by(index, |a, b| {
        a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
    });
    Some(value)
}

/// Runs 80 Hz HPF, validation, and AGC directly in `f32` before quantizing once to PCM16 WAV.
/// Returns `None` for silence/ghost taps.
pub fn prepare_chunk_f32(mut mono: Vec<f32>, retain_f32: bool) -> Option<PreparedChunk> {
    if mono.is_empty() {
        return None;
    }

    let mut hp = BiquadHighPass::new(80.0, TARGET_SAMPLE_RATE as f32);
    hp.process_slice(&mut mono);
    match validate_audio_f32(
        &mono,
        TARGET_SAMPLE_RATE,
        MIN_RECORDING_MS,
        SILENCE_RMS_THRESHOLD,
    ) {
        AudioValidation::Valid {
            duration_ms,
            rms,
            peak,
        } => {
            let digital_gain = apply_digital_gain_f32(&mut mono, 0.72, 24.0);
            let pcm16 = float_to_pcm16(&mono);
            let wav_bytes = encode_pcm16_to_wav(&pcm16, TARGET_SAMPLE_RATE);
            Some(PreparedChunk {
                wav_bytes,
                samples_f32: retain_f32.then_some(mono),
                duration_ms,
                rms,
                peak,
                digital_gain,
            })
        }
        AudioValidation::DiscardGhostTap { duration_ms } => {
            println!(
                "[Chunker] Dropped short chunk: {}ms (minimum: {}ms)",
                duration_ms, MIN_RECORDING_MS
            );
            None
        }
        AudioValidation::DiscardSilence { rms } => {
            println!(
                "[Chunker] Dropped silent chunk: RMS {:.5} (threshold: {:.5})",
                rms, SILENCE_RMS_THRESHOLD
            );
            None
        }
    }
}

/// Applies the same 80 Hz rumble filter and speech-aware AGC used by the normal
/// finalizer, then validates the chunk. Returns `None` for silence/ghost taps.
pub fn prepare_chunk(pcm16: Vec<i16>) -> Option<PreparedChunk> {
    if pcm16.is_empty() {
        return None;
    }
    let mono: Vec<f32> = pcm16.iter().map(|&s| s as f32 / 32768.0).collect();
    prepare_chunk_f32(mono, false)
}

/// Returns the tail of `text` suitable for the next Whisper prompt. Keeps
/// whole words and never splits a UTF-8 code point.
pub fn continuation_prompt(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }

    let mut count = 0usize;
    let mut start = 0usize;
    for (idx, _) in text.char_indices().rev() {
        count += 1;
        if count > PROMPT_TAIL_CHARS {
            start = idx;
            break;
        }
    }

    if start > 0 {
        while let Some((idx, ch)) = text[start..].char_indices().next() {
            if ch.is_whitespace() {
                start += idx + ch.len_utf8();
                break;
            }
            start += ch.len_utf8();
        }
    }

    text[start..].trim().to_string()
}

/// Joins chunk transcripts without introducing double spaces, missing spaces,
/// or a space before terminal punctuation.
pub fn stitch_transcripts<'a, I>(parts: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = String::new();
    for part in parts {
        append_fragment(&mut out, part);
    }
    out
}

fn append_fragment(out: &mut String, fragment: &str) {
    let fragment = fragment.trim();
    if fragment.is_empty() {
        return;
    }
    if out.is_empty() {
        out.push_str(fragment);
        return;
    }

    let last = out.chars().last().unwrap_or(' ');
    let first = fragment.chars().next().unwrap_or(' ');
    let closes_word = last.is_whitespace() || last == '-';
    let leading_punctuation = matches!(first, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}');

    if !closes_word && !leading_punctuation {
        out.push(' ');
    }
    out.push_str(fragment);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = TARGET_SAMPLE_RATE as usize;

    fn speech(seconds: f32) -> Vec<i16> {
        let len = (SR as f32 * seconds) as usize;
        (0..len)
            .map(|i| {
                let t = i as f32 / SR as f32;
                ((t * 220.0 * 2.0 * std::f32::consts::PI).sin() * 9000.0) as i16
            })
            .collect()
    }

    fn silence(seconds: f32) -> Vec<i16> {
        vec![0; (SR as f32 * seconds) as usize]
    }

    fn limits(soft_secs: f32, hard_secs: f32) -> (usize, usize) {
        (
            wav_bytes_for_samples((SR as f32 * soft_secs) as usize),
            wav_bytes_for_samples((SR as f32 * hard_secs) as usize),
        )
    }

    #[test]
    fn waits_below_soft_threshold() {
        let (soft, hard) = limits(3.0, 5.0);
        let audio = speech(2.0);
        assert!(plan_chunk_split(&audio, soft, hard, 300, 150, 1000).is_none());
    }

    #[test]
    fn picks_latest_long_pause_before_the_budget() {
        let (soft, hard) = limits(3.0, 5.0);
        let mut audio = speech(2.0);
        audio.extend(silence(0.4));
        audio.extend(speech(2.0));
        audio.extend(silence(0.5));
        audio.extend(speech(1.0));

        let plan = plan_chunk_split(&audio, soft, hard, 300, 150, 1000).expect("pause split");
        assert_eq!(plan.reason, SplitReason::Pause);
        // Midpoint of the 0.5s pause spanning [4.4s, 4.9s] is ~4.65s (giving chunk k+1 ~250ms lead-in).
        let expected = ((2.0 + 0.4 + 2.0 + 0.25) * SR as f32) as usize;
        assert!(
            (plan.sample_index as i64 - expected as i64).abs() <= 320,
            "split {} expected ~{}",
            plan.sample_index,
            expected
        );
        assert!(plan.pause_ms >= 300);
    }

    #[test]
    fn ignores_pauses_before_the_soft_threshold() {
        let (soft, hard) = limits(4.0, 8.0);
        let mut audio = speech(1.0);
        audio.extend(silence(1.0));
        audio.extend(speech(5.0)); // no pause after the soft threshold
        let plan = plan_chunk_split(&audio, soft, hard, 300, 150, 1000);
        assert!(plan.is_none(), "must wait, not seal an early pause");
    }

    #[test]
    fn hard_cuts_when_no_pause_exists_at_the_ceiling() {
        let (soft, hard) = limits(2.0, 3.0);
        let audio = speech(4.0);
        let plan = plan_chunk_split(&audio, soft, hard, 300, 150, 1000).expect("hard split");
        assert_eq!(plan.reason, SplitReason::HardLimit);
        let hard_samples = samples_for_wav_bytes(hard);
        assert!(plan.sample_index <= hard_samples && plan.sample_index >= hard_samples - SR);
    }

    #[test]
    fn relaxed_pause_saves_a_word_at_the_ceiling() {
        let (soft, hard) = limits(2.0, 3.0);
        let mut audio = speech(2.5);
        audio.extend(silence(0.5)); // shorter than the 900 ms primary gate
        audio.extend(speech(1.0));
        let plan = plan_chunk_split(&audio, soft, hard, 900, 250, 1000).expect("relaxed pause");
        assert_eq!(plan.reason, SplitReason::Pause);
        assert!(plan.pause_ms >= 400);
    }

    #[test]
    fn continuation_prompt_keeps_whole_words_and_a_short_tail() {
        let text = "The deployment finished successfully. We should now verify the staging database before the release.";
        let prompt = continuation_prompt(text);
        assert!(prompt.chars().count() <= PROMPT_TAIL_CHARS);
        assert!(text.ends_with(&prompt));
        assert!(prompt.starts_with(char::is_uppercase) || prompt.starts_with("we"));
    }

    #[test]
    fn stitch_adds_spaces_and_preserves_punctuation() {
        let text = stitch_transcripts(["First sentence.", " Second sentence.", "third, part"]);
        assert_eq!(text, "First sentence. Second sentence. third, part");

        let punctuation = stitch_transcripts(["He said", ", quietly."]);
        assert_eq!(punctuation, "He said, quietly.");
    }

    #[test]
    fn prepare_chunk_drops_pure_silence() {
        assert!(prepare_chunk(silence(2.0)).is_none());
    }

    #[test]
    fn prepare_chunk_returns_a_valid_wav() {
        let chunk = prepare_chunk(speech(2.0)).expect("speech chunk");
        assert!(chunk.wav_bytes.len() > WAV_HEADER_BYTES);
        assert_eq!(chunk.duration_ms, 2000);
        let header = crate::audio::wav::parse_wav_header(&chunk.wav_bytes).expect("wav header");
        assert_eq!(header.sample_rate, TARGET_SAMPLE_RATE);
        assert_eq!(header.num_channels, 1);
    }

    #[test]
    fn finds_pause_in_louder_or_post_agc_audio_with_elevated_noise_floor() {
        let (soft, hard) = limits(3.0, 5.0);
        // Simulate a loud mic / post-AGC stream where room noise floor is ~0.018 and speech is ~0.10.
        let mut samples = Vec::new();
        let push_tone = |buf: &mut Vec<f32>, secs: f32, amp: f32| {
            let n = (SR as f32 * secs) as usize;
            for i in 0..n {
                let t = i as f32 / SR as f32;
                buf.push((t * 240.0 * 2.0 * std::f32::consts::PI).sin() * amp);
            }
        };
        push_tone(&mut samples, 2.0, 0.14);
        push_tone(&mut samples, 0.6, 0.025); // pause at ~0.0177 RMS (> old 0.0060 cap)
        push_tone(&mut samples, 1.5, 0.14);
        push_tone(&mut samples, 0.6, 0.025); // pause inside soft..hard window
        push_tone(&mut samples, 1.0, 0.14);

        let plan = plan_chunk_split_f32(&samples, soft, hard, 400, 200, 1000)
            .expect("pause split should succeed on elevated noise floor");
        assert_eq!(plan.reason, SplitReason::Pause);
        let split_sec = plan.sample_index as f32 / SR as f32;
        assert!(
            (split_sec - 4.4).abs() < 0.35,
            "expected split around 4.4s pause midpoint, got {}s",
            split_sec
        );
    }
}
