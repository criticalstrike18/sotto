# Changelog

All notable changes to Sotto are documented in this file.

## [0.1.3] - 2026-12-29

### Added
- **Cohere Transcribe 2.0 & 2.0 Nano Local Inference (`router/local_engine.rs`, `router/local_catalog.rs`)**:
  - Added `cohere-transcribe-2.0` (`Q4F16` / `Q4`, 2B, 14 languages) and `cohere-transcribe-2.0-nano` (`Q4F16`, 450M, 14 languages) running on CUDA GPU or CPU, with pure-Rust Slaney log-mel feature extraction and tokenizer support.
  - Added `All Engines` local model filter pill, accuracy-ranked model lists across Local / Groq / Gemini / Smart Polish, and multi-model FIFO download queueing.
- **2-Channel OTA Updates, Seamless Overlay & Window Handoff (`updater.rs`, `main.rs`, `ui/hud.slint`)**:
  - Added `About` tab with isolated `staging` / `stable` OTA channels, compressed `.zip` binary downloads (raw fallback), SHA-256 verification, background auto-updates, `--check-update` / `--apply-update` IPC commands, and integrated post-update model warmup.
  - Added pixel-matched `--handoff-rect` window placement and DWM transition suppression for smoother click-to-update swaps.
- **Closed-Loop Auto-Learn, Window Context & Multi-Format Atomic Clipboard (`auto_learn`, `cleaner/`, `inject/windows.rs`)**:
  - Added lightweight Win32 window title context for cleaner formatting and ASR prompt biasing.
  - Added inline edit & on-demand Win32 / Chromium contenteditable UIA observer with an opt-in Auto-Add to Dictionary toggle in **Customization**.
  - Added multi-format atomic clipboard restoration and 5-minute floating pill auto-hide that wakes directly into recording.

### Performance
- **Cohere CUDA GPU-Resident `IoBinding` (`router/local_engine.rs`)**:
  - Kept `last_hidden_state`, frozen cross-attention encoder K/V, and growing self-attention decoder K/V resident on CUDA VRAM via ORT `IoBinding`, leaving unused `word_timestamp_logits` / `word_boundary_logits` unbound and extracting only the final `logits` row directly in `f16`.
  - Tuned CUDA EP for 4 GB GPUs (`ConvAlgorithmSearch::Heuristic`, `with_conv_max_workspace(false)`, `with_tf32(true)`, `with_memory_pattern(false)` on decoder).
  - Reduced Cohere live decode latency from **`16.95 → 9.71 ms/tok`** (`-43%`), warm diagnostic RTFx to **`19.76x–21.87x`** (`-31%` to `-32%` on 13–25s clips, `100%` identical transcripts), and process VRAM to **`2,398–2,516 MB`** (`~1.3 GB` headroom on RTX 3050 4 GB).
- **Cohere Pure-Rust Log-Mel Optimization (`router/local_engine.rs`)**:
  - Replaced dense `128 × 257` mel multiplication with sparse `(start_k, weights)` bands, cached the Hann window and 512-point FFT tables, fused trig-free Irwin-Hall dither + preemphasis into one pass, and switched normalization to sequential cache-friendly slices.
  - Cut live `prep` median from **`42.0 → 4.5 ms`** (`97 → 23 ms` on 25s, `45 → 11 ms` on 13.4s).
- **Deep-Idle Decoder Retention (`router/local_engine.rs`)**:
  - Stopped `compact_cpu_if_idle` from evicting Cohere's ~113 MB CUDA decoder after 5 minutes idle, eliminating **`562–620 ms`** reload stalls while preserving VRAM-pressure eviction and CPU-decoder compaction.
- **Cloud & CI Speed**: Added Gemini HTTP/2 prewarming, native transcription config, and parallelized Windows/Linux CI build/test jobs.

### Fixed
- **Audio Preprocessing & Prompt Hygiene (`audio/chime.rs`, `audio/filter.rs`, `router/gemini.rs`, `router/groq.rs`)**:
  - Added zero-phase biquad notch + chime-only frame muting before AGC to suppress Sotto's `G4`/`C5` start/stop chimes without clipping overlapping speech.
  - Upgraded adaptive trailing click/noise-tail trimming and non-speech gating, and removed `"App:"` / active-window prose leaks from dedicated transcription prompts.
- **Catalog SHA-256 Integrity (`router/local_catalog.rs`)**: Synced Cohere 2.0 `Q4F16` decoder SHA-256, `nemo128.onnx`, and 19 stale `istupakov/*` hashes/sizes directly from HuggingFace (`87/87` verified, `0` mismatches) with a catalog validation test.
- **Model Defaults & Filtering (`router/gemini.rs`, `router/groq.rs`)**:
  - Restricted Gemini Transcription strictly to dedicated unary transcribe models (`gemini-transcribe-1` default, `gemini-3.5-transcribe`); kept `gemini-3.5-flash-lite` as default Smart Polish LLM (`openai/gpt-oss-120b` default for Groq).
- **Download Manager & Alignment UI (`ui/hud.slint`, `ui/components/types.slint`, `main.rs`)**:
  - Simplified Download Manager to flat hairline `DOWNLOADS` rows with auto-queueing, removed the redundant `INSTALLED` card, surfaced `Active` and `Delete` directly inside local model selector rows, and vertically centered the Action Bar `Delete` button.
- **Cleaner, Auto-Learn & Reliability**: Fixed dictionary/auto-learn self-poisoning loops, AGC clipping, chunk seam spacing/capitalization, HKCU startup path reconciliation, Slint event-loop lifetime when the pill hides, and Windows `HANDOFF_RECT_APPLIED` cfg gating.

## [0.1.2] - 2026-12-03

### Added
- **Local Offline Speech-to-Text Engine (`router/local_engine.rs`, `router/local_catalog.rs`, `router/local_downloader.rs`)**:
  - Offline ONNX Runtime inference with hardware probing (`router/hardware.rs`) for NVIDIA **TensorRT-RTX**, **CUDA**, and **CPU** fallback.
  - Catalog support for `parakeet-tdt-0.6b-v2` (EN), `parakeet-tdt-0.6b-v3` (25 European languages + auto-detect), `canary-1b-v2` (25 European languages), and `parakeet-tdt_ctc-110m` (EN) in `INT8`, `FP16`, and `FP32` with SHA-256 verified downloads and cross-OS data paths.
  - Discrete TensorRT-RTX encoder frame bucketing (`[400, 900, 1500, 2150, 2700]`) and `300s` deep-idle GPU unload / CPU compaction (`LOCAL_IDLE_UNLOAD_TIMEOUT`).
- **Evaluation & Benchmark Tooling**:
  - Added `sotto-eval` (`desktop/src/bin/sotto_eval.rs`) for 30-clip WAV evaluation across WER (`raw_strict`, `raw_norm`, `clean_norm`), CER, RTFx, GPU VRAM, and trimmed process memory.
  - Added headless `pipeline_perf` release benchmark suite (`desktop/tests/pipeline_perf.rs`) and isolated OS hotkey/injection unit tests.

### Fixed
- **Long-Recording Capture on `DualMicSplice` (`audio/recorder.rs`)**: Fixed multi-chunk captures losing onboard audio registration after chunk 1 during extended recordings.
- **Studio Responsiveness & Chimes (`main.rs`, `audio/chime.rs`)**: Eliminated UI lag in Studio while actively recording on the Pill and parallelized start/stop feedback chimes.
- **Downloader, Language Routing & Sanitizer (`router/local_downloader.rs`, `router/transcriber.rs`, `cleaner/sanitizer.rs`)**: Hardened artifact downloads/extraction, local language parameter routing, and `LocalFast` sanitizer casing edge cases.
- **Staging Telemetry Isolation (`telemetry/mod.rs`, `telemetry/noop.rs`, `.github/workflows/desktop.yml`)**: Isolated diagnostic run recording behind `--features local-telemetry` so tagged releases ship strictly with `noop.rs` and live resource measurement (`telemetry/resources.rs`).

### Docs & Verified Metrics (v0.1.2, 3x Release Verification)
- `sotto-eval` (30 golden WAV clips / `816.52 s`, `parakeet-tdt-0.6b-v2`, `FP16`, `TensorRT-RTX`, RTX 3050 Laptop 4 GB): `34.08x–35.14x RTFx`, `3.65% raw_strict` / `3.00% raw_norm` WER, `2.52% CER`, `1288.0 MB` VRAM, `3.2–3.5 MB` end trimmed Working Set.
- `pipeline_perf` (`--release`): `9/9 passed` across 3 consecutive runs (`65.95–83.27 ms` end-to-end offline capture-to-DB excluding STT).
- Shipped release binaries (without `local-telemetry`): `sotto-windows.exe` `24,649,728` bytes (`23.51 MiB`), `sotto-linux` `21,611,056` bytes (`20.61 MiB`); local MSVC `--release` build `17,292,800` bytes (`16.49 MiB`).
