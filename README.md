<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="desktop/assets/icons/sotto-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="desktop/assets/icons/sotto-light.svg" />
  <img alt="Sotto" src="desktop/assets/icons/sotto-dark.svg" width="420" />
</picture>

Native Rust + Slint voice dictation for Windows and Linux — offline NVIDIA Parakeet/Canary inference (TensorRT-RTX, CUDA, CPU) plus BYOK Groq & Gemini, shipped in standalone single-file binaries (23.51 MiB Windows / 20.61 MiB Linux).

[![Release](https://img.shields.io/github/v/release/criticalstrike18/sotto?display_name=tag)](https://github.com/criticalstrike18/sotto/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Changelog](https://img.shields.io/badge/changelog-v0.1.2-black.svg)](CHANGELOG.md)

</div>

---

Sotto turns global hotkeys (`F8` or `Ctrl+Shift+Space`, `Esc` to cancel) into instant text injection into whichever window has focus. It runs locally on your GPU or CPU using quantized NVIDIA NeMo ONNX models—or routes to Groq / Google Gemini with your own API keys—without shipping Electron, Node.js, Python, or a WebView runtime.

## Why Sotto Exists

Most desktop dictation apps either bundle a ~250 MB–2.5 GB Electron/Python stack, lock offline models behind cloud subscriptions, or drop long recordings when a headset microphone sleeps mid-sentence. Sotto was built around three constraints:

- **Offline first, cloud optional**: Run NVIDIA Parakeet TDT (`0.6b-v2`, `0.6b-v3`, `110m`) or Canary `1b-v2` locally with automatic hardware detection (`TensorRT-RTX`, `CUDA`, `CPU`) and SHA-256 verified artifact downloads, or switch per-provider to BYOK Groq / Gemini.
- **Keep long captures reliable**: `DualMicSplice` capture listens to your selected input alongside the onboard mic failover and splits long takes along pauses via `long_form` + `audio::chunker` so multi-minute dictation keeps streaming even if a wireless mic stalls.
- **Stay out of your RAM and GPU**: Discrete TensorRT-RTX encoder frame buckets (`400`, `900`, `1500`, `2150`, `2700`), `300s` deep-idle GPU/CPU model compaction, and Win32 `SetProcessWorkingSetSize` trimming (`InactivityTracker`) bring physical working set back down to single-digit megabytes between dictations.

---

## Local & Cloud Providers

### Offline Local STT (`desktop/src/router/local_catalog.rs`)

| Model ID | Architecture / Scope | Precisions | Open ASR Leaderboard WER |
| :--- | :--- | :--- | :--- |
| `parakeet-tdt-0.6b-v2` | Parakeet TDT 0.6B v2 (English) | INT8 / FP16 / FP32 | `6.05%` |
| `parakeet-tdt-0.6b-v3` | Parakeet TDT 0.6B v3 (25 European languages + auto-detect) | INT8 / FP16 / FP32 | `6.34%` (EN) |
| `canary-1b-v2` | Canary 1B v2 (25 European languages) | INT8 / FP16 / FP32 | `6.18%` (EN) |
| `parakeet-tdt_ctc-110m` | Parakeet TDT-CTC 110M (English, lightweight) | INT8 / FP16 / FP32 | `8.50%` |

Execution backends (`ExecutionBackend`):
- **TensorRT-RTX (`TensorRtRtx`)** & **CUDA (`Cuda`)** on supported NVIDIA GPUs, with automatic CPU fallback.
- **CPU (`Cpu`)** via ONNX Runtime when no compatible GPU backend is active.
- Warmup pre-compiles fixed encoder frame buckets (`[400, 900, 1500, 2150, 2700]`) so arbitrary recording lengths don't keep allocating new TensorRT engines in host commit memory.

### Cloud BYOK (`desktop/src/router/groq.rs`, `desktop/src/router/gemini.rs`)

- **Groq**: Default STT `whisper-large-v3-turbo` with multi-key rotation (`KeyPool`) and optional LLM cleanup (`qwen/qwen3.8-27b`).
- **Google Gemini**: Default STT `gemini-3.5-transcribe` with optional LLM post-processing (`gemini-2.5-flash`).
- **Fast local cleanup (`LocalFast`)**: Zero-network deterministic sanitizer, punctuation/casing rules, and custom dictionary replacement before paste/keystroke injection.

---

## Measured Benchmarks (v0.1.2)

All numbers below come directly from v0.1.2 `--release` runs executed on December 3, 2026 — **zero synthetic extrapolations**. Reproduction commands are included in [Build & Verification](#build--verification).

### End-to-End Local Eval (`sotto-eval --release`, 3 consecutive runs)

- **Dataset**: [`criticalstrike18/sotto-evals`](https://github.com/criticalstrike18/sotto-evals) → `desktop/evals/golden_clips.jsonl` — 30 real spoken audio clips totaling **816.52 s** (~13.6 minutes). Clone the public dataset into `desktop/evals/` to reproduce.
- **Hardware / Config**: NVIDIA RTX 3050 Laptop GPU (4 GB VRAM), Windows 11, `parakeet-tdt-0.6b-v2` (`FP16`, `TensorRT-RTX`, `--trim-between`)

| Metric | Run 1 | Run 2 | Run 3 | Notes |
| :--- | :---: | :---: | :---: | :--- |
| Engine Warmup | `3194 ms` | `2501 ms` | `2942 ms` | Cold ONNX/TRT session init |
| Total Transcription Time | `23956 ms` | `23234 ms` | `23269 ms` | Across all 30 clips (`816.52 s` audio) |
| **Throughput (`RTFx`)** | **`34.08x`** | **`35.14x`** | **`35.09x`** | Real-time factor (higher is faster) |
| **WER (`raw_strict`)** | `3.65%` | `3.65%` | `3.65%` | Exact token comparison |
| **WER (`raw_norm`)** | `3.00%` | `3.00%` | `3.00%` | Normalized vs raw gold (`2.02%` vs clean baseline) |
| **CER** | `2.52%` | `2.52%` | `2.52%` | Character error rate (`10/30` exact clip match) |
| **GPU VRAM** | `1288.0 MB` | `1288.0 MB` | `1288.0 MB` | Warm FP16 TensorRT-RTX footprint |
| **Trimmed Working Set** | `3.5 MB` | `3.2 MB` | `3.3 MB` | End-of-run trimmed WS (`2128.5–2145.1 MB` host Private Commit while warm) |

### Live Staging Long-Form Session Telemetry (`v0.1.2` build `2026-12-02T18:32:21Z`)

- **66.07 s multi-chunk dictation (4 chunks)**: Transcribed in `2235 ms` (**`29.56x` RTFx**), post-run trimmed Working Set **`6.2 MB`**, `1326–1340 MB` VRAM.
- **88.47 s multi-chunk dictation (4 chunks)**: Transcribed in `3259 ms` (**`27.15x` RTFx**), post-run trimmed Working Set **`2.4 MB`**.

### Headless Rust Pipeline (`cargo test --release --test pipeline_perf`, 3 runs, 9/9 passing)

| Stage | Measured Range (3 runs) | Notes |
| :--- | :--- | :--- |
| Hotkey plan dispatch (`x1000`) | `0.733 – 1.068 ms` | `~0.73 – 1.07 µs/op` |
| 48 kHz stereo to mono downmix | `1.166 – 1.411 ms` | Native slice fold |
| 48 kHz to 16 kHz sinc resample | `61.606 – 79.275 ms` | `62.69x – 80.67x` RTFx |
| Dual-mic take splice | `1.777 – 2.320 ms` | Cross-fade stitch |
| HPF + trim + AGC WAV prep | `2.455 – 2.955 ms` | Ready for ONNX / HTTP multipart |
| `LocalFast` text sanitizer (`x100`) | `7.414 – 9.689 ms` | `~74 – 97 µs/op` |
| SQLite history insert + query (`x100`) | `2.835 – 3.378 ms` | `~28 – 34 µs/op` |
| End-to-end offline capture-to-DB | `65.954 – 83.269 ms` | Full pipeline excluding STT inference |
| **Shipped Release Binaries** | **`23.51 MiB`** Win / **`20.61 MiB`** Linux | CI `--release` assets (`24,649,728 B` `sotto-windows.exe` / `21,611,056 B` `sotto-linux`; `16.49 MiB` / `17,292,800 B` local MSVC build), `lto = "fat"`, `opt-level = "s"`, `strip = true` |

---

## How Sotto Compares

Competitor figures below reflect verified GitHub API metadata and live GitHub Release asset sizes checked on December 2–3, 2026 (no unmeasured competitor runtime RAM/latency claims).

### Rust-Based Open-Source Dictation Apps

| App | Repo / Stars | Latest Release | UI & Runtime Stack | Speech Backends | Shipped Artifact Sizes | OS Support | License |
| :--- | :--- | :---: | :--- | :--- | :--- | :--- | :---: |
| **Sotto** | `criticalstrike18/sotto` | **`v0.1.2`** | **Pure Rust + Slint** (native GUI, no WebView) | Local Parakeet/Canary (TRT-RTX / CUDA / CPU) + BYOK Groq & Gemini | **`23.51 MiB`** Win `.exe` / **`20.61 MiB`** Linux (`16.49 MiB` local MSVC build) | Win / Linux (macOS staging) | `MIT / Apache-2.0` |
| **Handy** | [`cjpais/Handy`](https://github.com/cjpais/Handy) (**41,184★**) | `v0.10.2` | Rust + Tauri v2 + React WebView | Local `whisper-rs` & Parakeet v3 (CPU) + Silero VAD | `16.6 MB` Win setup, `31.4 MB` `.msi`, `118.3 MB` AppImage | Win / macOS / Linux | `MIT` |
| **Hex** | [`anomalyco/hex`](https://github.com/anomalyco/hex) (**9,442★**) | `v3.5.2` | Rust + Rune UI (`wgpu`/`winit`) + `transcribe.cpp` | Local Whisper / Parakeet / Qwen3-ASR | `76.4–85.1 MB` Linux tarballs, `34.1 MB` `.deb` (Win source-only) | macOS / Linux / Win source | `MIT` |
| **Whispering** | [`epicenter-so/epicenter`](https://github.com/epicenter-so/epicenter) (**4,853★**) | `v7.11.0` | Rust + Tauri + Web frontend | Local + Cloud | `12.8 MB` Win setup, `22.7 MB` `.msi`, `97.4 MB` AppImage | Win / macOS / Linux | `AGPL-3.0` |
| **OpenLess** | [`Open-Less/openless`](https://github.com/Open-Less/openless) (**4,216★**) | `v2.0.4-tauri` | Rust + Tauri (`egui` on Linux) | Local + Cloud ASR + LLM rewrite | `22.0 MB` Win setup, `25.8 MB` `.deb`, `33.8 MB` `.dmg` | Win / macOS / Linux / Mobile | `AGPL-3.0` |
| **Voxtype** | [`peteonrails/voxtype`](https://github.com/peteonrails/voxtype) (**1,851★**) | `v1.3.2` | Rust daemon/CLI + Wayland/X11 | Local Whisper / Parakeet / Cohere / Moonshine / SenseVoice | `25.3 MB` Linux aarch64 tarball | Linux only | `MIT` |
| **VoiceTypr** | [`ideaplexa/voicetypr`](https://github.com/ideaplexa/voicetypr) (**749★**) | `v2.0.13` | Rust + Tauri v2 + React WebView | Local (`whisper-rs` / macOS Parakeet) + Cloud | `409.8 MB` Win setup, `73.8–88.6 MB` `.dmg` | Win / macOS | `AGPL-3.0` |

### Popular Non-Rust & Commercial Dictation Apps

| App | Repo / Stars (or Vendor) | Latest Release | Stack | Speech Backends | Shipped Artifact Sizes | OS Support | License / Pricing |
| :--- | :--- | :---: | :--- | :--- | :--- | :--- | :---: |
| **Buzz** | [`chidiwilliams/buzz`](https://github.com/chidiwilliams/buzz) (**23,251★**) | `v1.4.5` | Python + PyQt6 + PyTorch / `whisper.cpp` | Local Whisper variants | ~`2.57 GB` Win installers (`4.2 MB + 1998.5 MB + 567.2 MB`), `447.6 MB` `.dmg` | Win / macOS / Linux | `MIT` |
| **OpenWhispr** | [`OpenWhispr/openwhispr`](https://github.com/OpenWhispr/openwhispr) (**12,553★**) | `v1.12.2` | JavaScript + Electron + Node.js | Local + Cloud | `268.4 MB` Win setup, `464.2 MB` `.deb` | Win / macOS / Linux | `MIT` |
| **Const-me/Whisper** | [`Const-me/Whisper`](https://github.com/Const-me/Whisper) (**10,716★**) | `1.12.0` | C++ + DirectCompute | Local GPU (desktop utility window, no floating pill dictation UX) | `0.5 MB` (`WhisperDesktop.zip`) | Windows only | `MPL-2.0` |
| **VoiceInk** | [`Beingpax/VoiceInk`](https://github.com/Beingpax/VoiceInk) (**7,263★**) | `v2.27` | Swift (native Apple) | Local Whisper / Parakeet + LLM cleanup | `37.5 MB` `.dmg` | macOS only | `GPL-3.0` |
| **Wispr Flow** | Wispr | Commercial | Electron desktop + Cloud | Cloud-only (account & internet required) | Hosted installer | Win / macOS / iOS / Android | Subscription |
| **Superwhisper** | Superwhisper | Commercial | Native / Hybrid desktop | Hybrid Local + Cloud | Hosted installer | Win / macOS / iOS / Android | Subscription / Lifetime |
| **Aqua Voice** | Aqua | Commercial | Desktop + Cloud (`Avalon`) | Cloud-tuned for jargon/code | Hosted installer | Win / macOS / iOS / Android | Subscription |
| **Typeless** | Typeless | Commercial | Desktop / Web | Cloud AI rewrite & structuring | Hosted installer | Win / macOS / iOS / Android / Web | Subscription |

**Trade-offs at a glance:**
- **Vs. Tauri / Electron apps (Handy, Whispering, OpenLess, OpenWhispr, Wispr Flow)**: Tauri apps delegate UI to Edge WebView2 (`msedgewebview2.exe`), and Electron ships Chromium + Node.js (`268+ MB`). Sotto renders its floating pill and Studio UI natively via Slint in a single standalone executable (`23.51 MiB` Windows / `20.61 MiB` Linux).
- **Vs. GPU / OS specialization**: Sotto ships first-class **Windows & Linux NVIDIA TensorRT-RTX + CUDA** acceleration for Parakeet TDT & Canary alongside CPU fallback; macOS builds currently live in `staging-test` rather than tagged public `.dmg` releases today (whereas VoiceInk targets macOS exclusively, Voxtype targets Linux exclusively, and Handy/OpenWhispr/commercial tools ship signed macOS releases).

---

## Quickstart

### Windows / Linux Binary

1. Grab `sotto-windows.exe` or `sotto-linux` from [GitHub Releases](https://github.com/criticalstrike18/sotto/releases).
2. Run the executable directly — Sotto places its tray icon in the system tray and keeps a lightweight floating pill ready.
3. Open **Studio -> Providers** and pick one of:
   - **Local** (`parakeet-tdt-0.6b-v2`, `parakeet-tdt-0.6b-v3`, `canary-1b-v2`, or `parakeet-tdt_ctc-110m`): click **Download** and Sotto fetches verified ONNX Runtime + model artifacts into the shared data directory.
   - **Groq** or **Gemini**: add one or more API keys (`KeyPool`).
4. Hold or toggle your dictation shortcut (**`F8`** primary or **`Ctrl+Shift+Space`** secondary; **`Esc`** cancels) and speak.

### Single-Instance Loopback IPC

Launching a second instance forwards control to the running process over authenticated loopback TCP (`127.0.0.1:49281`, token stored in `.ipc_token` inside Sotto's app data directory). Supported internal IPC commands: `RESTORE_APP`, `SHOW_SUITE`, `HIDE_SUITE`, `SET_TAB_0`, `SET_TAB_1`, `SET_TAB_2`, `TRIGGER_RETRY`, `RECORD_ACTIVITY`, `CHECK_TRIM`.

---

## Build & Verification

Requires **Rust 1.85+** (MSVC toolchain on Windows; ALSA/X11/Wayland dev packages on Linux).

```bash
# Release binary (zero staging telemetry recorder; matches tagged releases)
cargo build --manifest-path desktop/Cargo.toml --release --bin sotto-windows

# Full test suite (unit, integration, SQLite, cleaner, UI golden/components)
cargo test --manifest-path desktop/Cargo.toml --no-fail-fast

# Release pipeline microbenchmarks (9/9 headless stages)
cargo test --manifest-path desktop/Cargo.toml --release --test pipeline_perf -- --nocapture

# Local 30-clip accuracy & speed evaluation (requires local model artifacts)
git clone https://github.com/criticalstrike18/sotto-evals.git desktop/evals
cargo run --manifest-path desktop/Cargo.toml --release --bin sotto-eval -- \
  --dataset=desktop/evals/golden_clips.jsonl --trim-between
```

### Release Branch Hygiene (`release-main` / `v*` Tags)

Diagnostic run/telemetry recording (`desktop/src/telemetry/recorder.rs`) is strictly gated behind `--features local-telemetry` for `dev` and `staging-test` builds. The CI workflow (`.github/workflows/desktop.yml`) enforces that `desktop/src/telemetry/recorder.rs` does **not** exist on `release-main` or `v*` release tags; release builds compile exclusively against `desktop/src/telemetry/noop.rs`.

---

## Architecture Map

| Module | Purpose |
| :--- | :--- |
| `desktop/src/main.rs` | Slint Studio & Pill lifecycle, hotkey loop, tray menu, loopback IPC (`127.0.0.1:49281`), idle maintenance |
| `desktop/src/audio/recorder.rs` | Microphone capture, `DualMicSplice` onboard failover, RMS/peak meters, payload sealing |
| `desktop/src/audio/chunker.rs` | Pause-aware splitting and transcript boundary stitching |
| `desktop/src/long_form.rs` | Background streaming worker for multi-chunk dictation |
| `desktop/src/router/local_catalog.rs` | Model & precision specs (`parakeet-tdt-0.6b-v2/v3`, `canary-1b-v2`, `parakeet-tdt_ctc-110m`) |
| `desktop/src/router/local_downloader.rs` | SHA-256 verified ONNX Runtime & model downloader |
| `desktop/src/router/local_engine.rs` | TensorRT-RTX / CUDA / CPU inference, frame bucketing, 300s idle unload |
| `desktop/src/router/groq.rs` & `gemini.rs` | HTTP/2 BYOK STT & LLM cleanup clients with `KeyPool` rotation |
| `desktop/src/cleaner/` | `LocalFast` deterministic sanitizer, casing, formatting, custom dictionary |
| `desktop/src/inject/` | Clipboard-safe / synthetic keystroke text injection |
| `desktop/src/db/` | WAL SQLite history and provider config/key store |
| `desktop/src/bin/sotto_eval.rs` | Reproducible 30-clip WER / CER / RTFx / RAM / VRAM benchmark runner |

---

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
