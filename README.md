<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="desktop/assets/icons/sotto-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="desktop/assets/icons/sotto-light.svg" />
  <img alt="Sotto" src="desktop/assets/icons/sotto-dark.svg" width="400" />
</picture>

Native Rust + Slint voice dictation for Windows and Linux — local NVIDIA Parakeet/Canary & Cohere Transcribe 2.0 inference (TensorRT-RTX, CUDA, CPU) plus optional BYOK Groq & Gemini, engineered for low idle RAM and fast capture-to-paste overhead.

[![Release](https://img.shields.io/github/v/release/criticalstrike18/sotto?display_name=tag)](https://github.com/criticalstrike18/sotto/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

</div>

---

Sotto runs quietly in your system tray as a native desktop app. Trigger your configured dictation shortcut, speak into any mic, and Sotto inserts cleaned text into whichever window is focused—without bundling Electron, Chromium, WebView2, Node.js, or Python.

## Core Design

- **Offline first, cloud optional**: Run quantized NVIDIA NeMo ONNX models locally on TensorRT-RTX, CUDA, or CPU, or route to your own Groq / Google Gemini API keys (`KeyPool` multi-key support).
- **Dual-Mic Splice failover (`DualMicSplice` + `long_form`)**: Monitors your chosen microphone alongside an onboard mic failover stream and splits long takes along speech pauses so wireless headsets don't drop audio mid-sentence.
- **Native GUI, zero browser helper**: Built directly in Rust + Slint (`renderer-skia-opengl` on Windows MSVC; `renderer-femtovg` on Linux/GNU) with no hidden Chromium/WebView process running in memory.

---

## RAM, CPU & GPU Optimization

Most desktop voice apps keep a Chromium, WebView2, or Python runtime resident in memory (Windows users report apps like Wispr Flow idling around **~800 MB**) or leave inference buffers pinned indefinitely. Sotto manages both host RAM and GPU VRAM explicitly:

| Subsystem | How Sotto Optimizes It | Measured Behavior (`v0.1.2`) |
| :--- | :--- | :--- |
| **Idle Host RAM** | Pure Rust + Slint native UI; `InactivityTracker` trims dormant OS pages via Win32 `SetProcessWorkingSetSize` after `45s` of inactivity and after runs | **`~2.3–8.8 MB`** trimmed physical Working Set between dictations |
| **GPU VRAM Lifecycle** | Keeps local models warm for instant follow-up dictation, then automatically unloads GPU sessions and compacts CPU state after **`300s` (5 min)** idle (`LOCAL_IDLE_UNLOAD_TIMEOUT`), with automatic GPU -> CPU fallback | **0 MB VRAM** held once deep-idle unloads |
| **Host Commit Stability** | TensorRT-RTX encoders quantize audio to **5 fixed frame buckets** (`400`, `900`, `1500`, `2150`, `2700`) instead of recompiling engines for every arbitrary clip duration | Prevents steady host Private Commit growth across varied dictation lengths |
| **CPU Audio & Text Pipeline** | Single-pass 48 kHz -> 16 kHz sinc resampling, non-blocking start/stop chimes, `DualMicSplice` alignment, HPF/AGC, deterministic `LocalFast` cleanup, and WAL SQLite | **`~66–83 ms`** end-to-end CPU pipeline overhead (excluding external STT inference) |

---

## Supported Models & Cleanup

### Local Offline STT (`desktop/src/router/local_catalog.rs`)

| Model ID | Scope | Precisions | Backends |
| :--- | :--- | :--- | :--- |
| `parakeet-tdt-0.6b-v2` | English | `INT8` / `FP16` / `FP32` | TensorRT-RTX, CUDA, CPU |
| `parakeet-tdt-0.6b-v3` | 25 European languages + auto-detect | `INT8` / `FP16` / `FP32` | TensorRT-RTX, CUDA, CPU |
| `canary-1b-v2` | 25 European languages | `INT8` / `FP16` / `FP32` | TensorRT-RTX, CUDA, CPU |
| `parakeet-tdt_ctc-110m` | English (lightweight) | `INT8` / `FP16` / `FP32` | TensorRT-RTX, CUDA, CPU |
| `cohere-transcribe-2.0` | 14 languages (2B) | `Q4F16` / `Q4` | CUDA GPU, CPU (`Q4`) |
| `cohere-transcribe-2.0-nano` | 14 languages (450M, fast) | `Q4F16` | CUDA GPU |

### Cloud BYOK & Post-Processing

- **Groq**: Default STT `whisper-large-v3` with multi-key rotation and optional Smart Polish LLM (`openai/gpt-oss-120b` default).
- **Google Gemini**: Dedicated transcription models (`gemini-transcribe-1` default, `gemini-3.5-transcribe`) with optional Smart Polish LLM (`gemini-3.5-flash-lite` default).
- **Built-in Cleanup (`LocalFast`)**: Zero-network sanitizer, chime suppression, casing/punctuation normalization, window-title context, custom dictionary, and opt-in auto-learn.

---

## How Sotto Compares

All open-source rows were verified directly against their repository source trees (`GitHub API`, checked December 3, 2026).  
Legend: `✓` supported · `✗` not supported · `WIP` partial / in progress · `—` proprietary / unverified.

### 1. Stack, Run Footprint, License & OS Support

| App | Stars | Stack | Run / Bundle Footprint | License | Win | macOS | Linux | Mobile |
| :--- | :---: | :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| **Sotto** | — | Rust + Slint | No WebView · `~2–9 MB` idle WS | `MIT / Apache-2.0` | `✓` | `WIP` | `WIP` | `✗` |
| [**Handy**](https://github.com/cjpais/Handy) | `41.2k` | Rust + Tauri v2 | `17–118 MB` + WebView2 | `MIT` | `✓` | `✓` | `✓` | `✗` |
| [**Buzz**](https://github.com/chidiwilliams/buzz) | `23.3k` | Python + PyQt6 | `~2.57 GB` Win / `448 MB` Mac | `MIT` | `✓` | `✓` | `✓` | `✗` |
| [**OpenWhispr**](https://github.com/OpenWhispr/openwhispr) | `12.6k` | JS + Electron | `268–464 MB` (Chromium) | `MIT` | `✓` | `✓` | `✓` | `✓` |
| [**Const-me/Whisper**](https://github.com/Const-me/Whisper) | `10.7k` | C++ + Direct3D | `~0.5 MB` zip (no pill UX) | `MPL-2.0` | `✓` | `✗` | `✗` | `✗` |
| [**Hex**](https://github.com/anomalyco/hex) | `9.5k` | Rust + Rune (`wgpu`) | Native GUI (no WebView) | `MIT` | `✓` | `✓` | `✓` | `✓` |
| [**VoiceInk**](https://github.com/Beingpax/VoiceInk) | `7.3k` | Swift native | `~38 MB` dmg | `GPL-3.0` | `✗` | `✓` | `✗` | `✗` |
| [**Whispering**](https://github.com/epicenter-so/epicenter) | `4.9k` | Rust + Tauri + Web | `13–97 MB` + WebView2 | `AGPL-3.0` | `✓` | `✓` | `✓` | `✗` |
| [**OpenLess**](https://github.com/Open-Less/openless) | `4.2k` | Rust + Tauri / `egui` | `22–34 MB` + WebView2 | `AGPL-3.0` | `✓` | `✓` | `✓` | `✓` |
| [**Voxtype**](https://github.com/peteonrails/voxtype) | `1.9k` | Rust CLI / daemon | `~25 MB` daemon tarball | `MIT` | `✗` | `✗` | `✓` | `✗` |
| [**VoiceTypr**](https://github.com/ideaplexa/voicetypr) | `749` | Rust + Tauri v2 | `~410 MB` Win / `74–89 MB` Mac | `AGPL-3.0` | `✓` | `✓` | `✗` | `✗` |
| **Wispr Flow** | — | Desktop wrapper | `~800 MB` Win idle RAM (reported) | Commercial | `✓` | `✓` | `✗` | `✓` |
| **Superwhisper** | — | Native / Hybrid | Hosted installer | Commercial | `✓` | `✓` | `✗` | `✓` |
| **Aqua Voice** | — | Desktop / Mobile | Hosted installer | Commercial | `✓` | `✓` | `✗` | `✓` |
| **Typeless** | — | Desktop / Web | Hosted installer | Commercial | `✓` | `✓` | `✓` | `✓` |

*(On Sotto, macOS builds run in `staging-test` and Linux builds compile the GUI binary, while global hotkeys and OS text injection outside Windows are still `WIP`.)*

### 2. Core Audio, Inference & Runtime Matrix

| App | Zero WebView | Dual-Mic Splice | Pause Chunking | Neural VAD | Offline GPU | Idle Unload | Cloud BYOK | LLM Cleanup |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Sotto** | `✓` | `✓` | `✓` | `✗` | `✓` | `✓` | `✓` | `✓` |
| **Handy** | `✗` | `✗` | `✓` | `✓` | `✓` | `✓` | `✗` | `✓` |
| **Buzz** | `✗` | `✗` | `✓` | `✓` | `✓` | `✗` | `✓` | `✓` |
| **OpenWhispr** | `✗` | `✗` | `✓` | `✓` | `✓` | `—` | `✓` | `✓` |
| **Const-me/Whisper** | `✓` | `✗` | `✗` | `✗` | `✓` | `✗` | `✗` | `✗` |
| **Hex** | `✓` | `✗` | `✓` | `✗` | `✓` | `✓` | `✗` | `✓` |
| **VoiceInk** | `✓` | `✗` | `✗` | `✓` | `✓` | `✗` | `✓` | `✓` |
| **Whispering** | `✗` | `✗` | `✗` | `✗` | `✓` | `✗` | `✓` | `✓` |
| **OpenLess** | `✗` | `✗` | `✗` | `✓` | `✓` | `✗` | `✓` | `✓` |
| **Voxtype** | `✓` | `✗` | `✓` | `✓` | `✓` | `✓` | `✓` | `✓` |
| **VoiceTypr** | `✗` | `✗` | `✓` | `✗` | `✓` | `—` | `✓` | `✓` |
| **Wispr Flow** | `✗` | `—` | `—` | `—` | `✗` | `—` | `✗` | `✓` |
| **Superwhisper** | `—` | `—` | `—` | `—` | `✓` | `—` | `✓` | `✓` |
| **Aqua Voice** | `—` | `—` | `—` | `—` | `✗` | `—` | `✗` | `✓` |
| **Typeless** | `—` | `—` | `—` | `—` | `✗` | `—` | `✗` | `✓` |

### 3. Desktop Workflow & Missing Capabilities Matrix

This table highlights features shipped by competitors today so our roadmap is transparent:

| App | Auto Media Pause / Duck | App / Screen Context | Auto-Learn Dict | Selected-Text Ask | Meeting / Diarize | CLI & File Transcribe | Native Wayland |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Sotto** | `✓` *(Win)* | `✓` *(Win title)* | `✓` *(Win)* | `✗` | `✗` | `✗` | `✗` |
| **Handy** | `✓` | `✗` | `✗` | `✗` | `✗` | `✓` | `✓` |
| **Buzz** | `✗` | `✗` | `✗` | `✗` | `✓` | `✓` | `✗` |
| **OpenWhispr** | `✓` | `✓` | `✓` | `✓` | `✓` | `✓` | `✓` |
| **Const-me/Whisper** | `✗` | `✗` | `✗` | `✗` | `✗` | `✓` | `✗` |
| **Hex** | `✓` | `✓` | `✓` | `✗` | `✓` | `✓` | `✓` |
| **VoiceInk** | `✓` | `✓` | `✓` | `✓` | `✗` | `✓` | `✗` |
| **Whispering** | `✗` | `✗` | `✗` | `✗` | `✗` | `✓` | `✓` |
| **OpenLess** | `✓` | `✓` | `✗` | `✓` | `✗` | `✓` | `✓` |
| **Voxtype** | `✓` | `✗` | `✗` | `✗` | `✓` | `✓` | `✓` |
| **VoiceTypr** | `✓` | `✓` | `✗` | `✗` | `✗` | `✓` | `✗` |
| **Wispr Flow** | `—` | `✓` | `—` | `✗` | `—` | `✗` | `✗` |
| **Superwhisper** | `—` | `✓` | `—` | `✗` | `✓` | `—` | `✗` |
| **Aqua Voice** | `—` | `✓` | `✗` | `✓` | `✓` | `✓` | `✗` |
| **Typeless** | `—` | `✓` | `✗` | `✓` | `✗` | `✗` | `✗` |

---

## Quickstart

1. Download the release from [GitHub Releases](https://github.com/criticalstrike18/sotto/releases) and launch it directly (runs in the system tray).
2. Open **Studio -> Providers** and pick either:
   - **Local** (`parakeet-tdt-0.6b-v2`, `parakeet-tdt-0.6b-v3`, `canary-1b-v2`, `parakeet-tdt_ctc-110m`, `cohere-transcribe-2.0`, or `cohere-transcribe-2.0-nano`) — Sotto downloads verified ONNX Runtime and model files automatically.
   - **Groq** or **Gemini** — add your own API key(s).
3. Configure your preferred hands-free toggle / push-to-talk shortcut in **Studio -> Customization**, focus any text field, and dictate.

---

## Build & Verify

Requires **Rust 1.85+** (`x86_64-pc-windows-msvc` for Windows Skia OpenGL builds, or ALSA/X11/Wayland dev libraries on Linux).

```bash
# Release binary
cargo build --manifest-path desktop/Cargo.toml --release --bin sotto-windows

# Full test suite
cargo test --manifest-path desktop/Cargo.toml --no-fail-fast

# Release CPU/RAM pipeline microbenchmarks
cargo test --manifest-path desktop/Cargo.toml --release --test pipeline_perf -- --nocapture

# Local 30-clip accuracy & speed evaluation (requires local model artifacts)
git clone https://github.com/criticalstrike18/sotto-evals.git desktop/evals
cargo run --manifest-path desktop/Cargo.toml --release --bin sotto-eval -- \
  --dataset=desktop/evals/golden_clips.jsonl --trim-between
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
