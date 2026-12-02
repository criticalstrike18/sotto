# Changelog

All notable changes to Sotto are documented in this file.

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
