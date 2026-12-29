// Copyright (c) 2026 Sotto
// Data-driven catalog of open-source local STT models, ONNX artifact manifests,
// per-language WER benchmarks, and hardware/precision compatibility rules.

use serde::{Deserialize, Serialize};

/// Inference company / family grouping inside the Local Model provider panel.
/// Structured so additional vendors (Whisper, Moonshine, SenseVoice) can be
/// plugged in cleanly without rewriting UI or routing logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LocalCompany {
    Nvidia,
    Cohere,
}

impl LocalCompany {
    pub fn id(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Cohere => "cohere",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id.trim().to_ascii_lowercase().as_str() {
            "cohere" => Self::Cohere,
            _ => Self::Nvidia,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Cohere => "Cohere",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Nvidia => "NeMo Parakeet & Canary · TensorRT-RTX / CUDA / CPU",
            Self::Cohere => "Transcribe 2.0 · CUDA GPU / CPU",
        }
    }
}

pub const ALL_LOCAL_COMPANIES: &[LocalCompany] = &[LocalCompany::Nvidia, LocalCompany::Cohere];

/// Weight precision tiers surfaced per model, filtered dynamically to match host silicon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PrecisionTier {
    Int8,
    Fp16,
    Fp32,
    Q4f16,
    Q4,
}

impl PrecisionTier {
    pub fn id(self) -> &'static str {
        match self {
            Self::Int8 => "int8",
            Self::Fp16 => "fp16",
            Self::Fp32 => "fp32",
            Self::Q4f16 => "q4f16",
            Self::Q4 => "q4",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Int8 => "INT8",
            Self::Fp16 => "FP16",
            Self::Fp32 => "FP32",
            Self::Q4f16 => "Q4F16",
            Self::Q4 => "Q4",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "int8" => Some(Self::Int8),
            "fp16" | "float16" => Some(Self::Fp16),
            "fp32" | "float32" => Some(Self::Fp32),
            "q4f16" | "q4_f16" => Some(Self::Q4f16),
            "q4" | "q4f32" => Some(Self::Q4),
            _ => None,
        }
    }
}

/// ONNX execution provider selected for a weight variant on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecutionBackend {
    TensorRtRtx,
    Cuda,
    Cpu,
}

impl ExecutionBackend {
    pub fn id(self) -> &'static str {
        match self {
            Self::TensorRtRtx => "tensorrt-rtx",
            Self::Cuda => "cuda",
            Self::Cpu => "cpu",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::TensorRtRtx => "TensorRT-RTX",
            Self::Cuda => "CUDA GPU",
            Self::Cpu => "CPU",
        }
    }
}

/// Model decoding architecture inside ORT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LocalModelArch {
    NemoConformerTdt,
    NemoConformerAed,
    CohereAsrV2,
}

/// Detailed hardware capabilities detected on the host machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDeviceInfo {
    pub name: String,
    pub vendor_id: u32,
    pub vram_total_mb: u64,
    pub vram_free_mb: u64,
    pub is_nvidia: bool,
    pub is_rtx_tensorrt_capable: bool,
    pub compute_capability: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub os: String,
    pub arch: String,
    pub system_ram_total_mb: u64,
    pub system_ram_avail_mb: u64,
    pub cpu_threads: u32,
    pub has_avx2: bool,
    pub gpus: Vec<GpuDeviceInfo>,
    pub best_gpu: Option<GpuDeviceInfo>,
    pub preferred_backend: ExecutionBackend,
    pub capability_summary: String,
}

/// Single downloadable file belonging to a model precision variant.
#[derive(Debug, Clone, Copy)]
pub struct ModelArtifact {
    pub filename: &'static str,
    pub url: &'static str,
    pub expected_bytes: u64,
    /// Hex-encoded lowercase SHA-256 for LFS weights / preprocessor when verified.
    pub sha256: Option<&'static str>,
    /// Shared folder key (e.g., "_shared") so nemo80/nemo128 only download once.
    pub shared_slot: bool,
}

/// Precision-specific artifact set and hardware resource gates.
#[derive(Debug, Clone, Copy)]
pub struct PrecisionSpec {
    pub precision: PrecisionTier,
    /// Minimum GPU dedicated VRAM (MiB) required to run comfortably on TensorRT-RTX / CUDA.
    pub min_gpu_vram_mb: u64,
    /// Minimum system RAM (MiB) required when executing on GPU (model load + host staging).
    pub min_host_ram_for_gpu_mb: u64,
    /// Minimum system RAM (MiB) required when executing on CPU. `None` if GPU is required (FP16 / Q4F16).
    pub min_cpu_ram_mb: Option<u64>,
    /// Whether this weight graph can be compiled with TensorRT-RTX on RTX GPUs.
    /// Set `false` for `MatMulNBits` quantized graphs so they execute on CUDA EP directly.
    pub allow_tensorrt_rtx: bool,
    pub encoder_filename: &'static str,
    pub decoder_filename: &'static str,
    pub artifacts: &'static [ModelArtifact],
}

impl PrecisionSpec {
    pub fn total_download_bytes(&self) -> u64 {
        self.artifacts.iter().map(|a| a.expected_bytes).sum()
    }
}

/// Language accuracy & WER entry for ranking models per target language.
#[derive(Debug, Clone, Copy)]
pub struct LanguageBenchmark {
    pub lang_code: &'static str,
    /// Word Error Rate percentage (lower is better), from Open ASR Leaderboard / FLEURS / NeMo cards.
    pub wer_pct: f32,
    pub benchmark_source: &'static str,
}

#[derive(Debug, Clone)]
pub struct LocalModelSpec {
    pub id: &'static str,
    pub company: LocalCompany,
    pub display_name: &'static str,
    pub arch: LocalModelArch,
    pub param_summary: &'static str,
    pub features_size: u32,
    pub preprocessor_filename: &'static str,
    pub supported_languages: &'static [&'static str],
    pub language_scope_badge: &'static str,
    pub benchmarks: &'static [LanguageBenchmark],
    pub default_multilingual_wer_pct: f32,
    pub precisions: &'static [PrecisionSpec],
}

/// Resolved precision option ready for UI rendering or download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPrecisionOption {
    pub precision: PrecisionTier,
    pub backend: ExecutionBackend,
    pub download_mb: u64,
    pub badge: String,
    pub tooltip: String,
}

/// Model view entry ranked for the active language and filtered for host hardware.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedLocalModel {
    pub id: String,
    pub display_name: String,
    pub company: LocalCompany,
    pub rank: usize,
    pub wer_pct: f32,
    pub accuracy_pct: f32,
    pub wer_label: String,
    pub language_scope_badge: String,
    pub param_summary: String,
    pub supports_language: bool,
    pub available_precisions: Vec<ResolvedPrecisionOption>,
}

/// Official 25 European languages supported by NVIDIA Parakeet-TDT-0.6b-v3 and Canary-1b-v2.
pub const NVIDIA_25_EU_LANGUAGES: &[&str] = &[
    "en", "bg", "hr", "cs", "da", "nl", "et", "fi", "fr", "de", "el", "hu", "it",
    "lv", "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
];

/// Official 14 languages supported by Cohere Transcribe 2.0 and 2.0 Nano.
pub const COHERE_14_LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

pub const ENGLISH_ONLY: &[&str] = &["en"];

// Shared NeMo feature extractors (`nemo80.onnx` and `nemo128.onnx`)
const NEMO80_SHARED: ModelArtifact = ModelArtifact {
    filename: "nemo80.onnx",
    url: "https://huggingface.co/ysdede/parakeet-tdt-0.6b-v2-onnx/resolve/main/nemo80.onnx",
    expected_bytes: 91_151,
    sha256: Some("e61cf3ec2bf647046d8074fab77557961aab5b464023127523da6538027e3b0d"),
    shared_slot: true,
};

const NEMO128_SHARED: ModelArtifact = ModelArtifact {
    filename: "nemo128.onnx",
    url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/nemo128.onnx",
    expected_bytes: 138_778,
    sha256: Some("52a876971ab68a567d3654ae5790234601146ca2808381204e00fdc5b99a3c07"),
    shared_slot: true,
};

// ---------------------------------------------------------------------------
// 1. parakeet-tdt_ctc-110m (English only, ultra-fast lightweight)
// ---------------------------------------------------------------------------
const PARAKEET_110M_INT8_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.int8.onnx",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/encoder-model.int8.onnx",
        expected_bytes: 131_112_569,
        sha256: Some("5a7f8c7dcba5b224b967b7b42ce4f1c84e91bc623d0cc76d954c6e0317f1325e"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.int8.onnx",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/decoder_joint-model.int8.onnx",
        expected_bytes: 5_367_901,
        sha256: Some("e1b261a5888667e38d8f700d55ea51171117e14b1e2ee5ebd22f2957dc4fe4c8"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/vocab.txt",
        expected_bytes: 9_953,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/config.json",
        expected_bytes: 119,
        sha256: None,
        shared_slot: false,
    },
    NEMO80_SHARED,
];

const PARAKEET_110M_FP16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.fp16.onnx",
        url: "https://huggingface.co/shockz1/parakeet-tdt_ctc-110m-fp16-onnx/resolve/main/encoder-model.fp16.onnx",
        expected_bytes: 228_563_328,
        sha256: Some("6698ff4eb582a410e64a0d7dd04f666b30e2fbcd577be57f892c27399d17680c"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.fp16.onnx",
        url: "https://huggingface.co/shockz1/parakeet-tdt_ctc-110m-fp16-onnx/resolve/main/decoder_joint-model.fp16.onnx",
        expected_bytes: 10_679_587,
        sha256: Some("79f71d8ef6f162e4cee3ee794e763a9c7ebbaedb9a2466cef416dcc96a1e4246"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/shockz1/parakeet-tdt_ctc-110m-fp16-onnx/resolve/main/vocab.txt",
        expected_bytes: 9_953,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/shockz1/parakeet-tdt_ctc-110m-fp16-onnx/resolve/main/config.json",
        expected_bytes: 119,
        sha256: None,
        shared_slot: false,
    },
    NEMO80_SHARED,
];

const PARAKEET_110M_FP32_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.onnx",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/encoder-model.onnx",
        expected_bytes: 636_557,
        sha256: Some("1b0f1ca345ab8ec99019926a136484bf5ba0d9e333346b2e06f2ec3aa9c30eb5"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "encoder-model.onnx_data",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/encoder-model.onnx_data",
        expected_bytes: 455_456_768,
        sha256: Some("41e2c18e5d8e7acb89f0c9ef20e00bd44c1fdcdaa9c65d55180475605f2a0843"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.onnx",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/decoder_joint-model.onnx",
        expected_bytes: 4_125,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.onnx_data",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/decoder_joint-model.onnx_data",
        expected_bytes: 21_346_840,
        sha256: Some("f6a4993ca694447ea1b511d116d0f6c678a081d38bd1098230f98b803b4a7a6e"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/vocab.txt",
        expected_bytes: 9_953,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx/resolve/main/config.json",
        expected_bytes: 119,
        sha256: None,
        shared_slot: false,
    },
    NEMO80_SHARED,
];

const PARAKEET_110M_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Int8,
        min_gpu_vram_mb: 1_500,
        min_host_ram_for_gpu_mb: 4_000,
        min_cpu_ram_mb: Some(4_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.int8.onnx",
        decoder_filename: "decoder_joint-model.int8.onnx",
        artifacts: PARAKEET_110M_INT8_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp16,
        min_gpu_vram_mb: 2_000,
        min_host_ram_for_gpu_mb: 4_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.fp16.onnx",
        decoder_filename: "decoder_joint-model.fp16.onnx",
        artifacts: PARAKEET_110M_FP16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp32,
        min_gpu_vram_mb: 3_000,
        min_host_ram_for_gpu_mb: 6_000,
        min_cpu_ram_mb: Some(8_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.onnx",
        decoder_filename: "decoder_joint-model.onnx",
        artifacts: PARAKEET_110M_FP32_FILES,
    },
];

// ---------------------------------------------------------------------------
// 2. parakeet-tdt-0.6b-v2 (English flagship, #1 WER 6.05%)
// ---------------------------------------------------------------------------
const PARAKEET_V2_INT8_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/encoder-model.int8.onnx",
        expected_bytes: 636_386_400,
        sha256: Some("4aa078000b297e76b2620d1d07becfb1fd612971845fd3e27fcca35e9114d89d"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/decoder_joint-model.int8.onnx",
        expected_bytes: 9_716_793,
        sha256: Some("097d6c656ab40d266b8030c369a4d836934cb7f3aaea7b8827a37784a1b6ee19"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/vocab.txt",
        expected_bytes: 9_384,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/config.json",
        expected_bytes: 221,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V2_FP16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.fp16.onnx",
        url: "https://huggingface.co/ysdede/parakeet-tdt-0.6b-v2-onnx/resolve/main/encoder-model.fp16.onnx",
        expected_bytes: 1_238_960_452,
        sha256: Some("ad8bb0acaec339c32ffbdedb869bd60f7103d0f6c00e56c7a2c2ab57df7462a2"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.fp16.onnx",
        url: "https://huggingface.co/ysdede/parakeet-tdt-0.6b-v2-onnx/resolve/main/decoder_joint-model.fp16.onnx",
        expected_bytes: 17_901_718,
        sha256: Some("0d2010c41e0e77b7af04a038f795fbbe907baf7c174217e786c80e4cd7fc134d"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/ysdede/parakeet-tdt-0.6b-v2-onnx/resolve/main/vocab.txt",
        expected_bytes: 10_409,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/ysdede/parakeet-tdt-0.6b-v2-onnx/resolve/main/config.json",
        expected_bytes: 101,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V2_FP32_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/encoder-model.onnx",
        expected_bytes: 3_410_015,
        sha256: Some("81107a685fe531b58219307cc59d10028d9253c65eade7aafac4f5c1827c86e9"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "encoder-model.onnx.data",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/encoder-model.onnx.data",
        expected_bytes: 2_476_376_064,
        sha256: Some("82da3f8696afb2aabf0502061d585caedb1ed66219d9d5953d5b24fa1ffeafe0"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/decoder_joint-model.onnx",
        expected_bytes: 35_792_060,
        sha256: Some("4ded50ac400a360b8a31eee9ea1598799a42ca94475aa997fb58ae41cc502276"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/vocab.txt",
        expected_bytes: 9_384,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/main/config.json",
        expected_bytes: 221,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V2_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Int8,
        min_gpu_vram_mb: 2_000,
        min_host_ram_for_gpu_mb: 6_000,
        min_cpu_ram_mb: Some(6_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.int8.onnx",
        decoder_filename: "decoder_joint-model.int8.onnx",
        artifacts: PARAKEET_V2_INT8_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp16,
        min_gpu_vram_mb: 3_500,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.fp16.onnx",
        decoder_filename: "decoder_joint-model.fp16.onnx",
        artifacts: PARAKEET_V2_FP16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp32,
        min_gpu_vram_mb: 6_000,
        min_host_ram_for_gpu_mb: 12_000,
        min_cpu_ram_mb: Some(14_500),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.onnx",
        decoder_filename: "decoder_joint-model.onnx",
        artifacts: PARAKEET_V2_FP32_FILES,
    },
];

// ---------------------------------------------------------------------------
// 3. parakeet-tdt-0.6b-v3 (25 EU languages, high-speed multilingual TDT)
// ---------------------------------------------------------------------------
const PARAKEET_V3_INT8_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.int8.onnx",
        expected_bytes: 636_386_400,
        sha256: Some("9aae7296cc0207f48dab8f983a8a359ec21cf7bdc224d0e70af1a817681cc441"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.int8.onnx",
        expected_bytes: 23_543_873,
        sha256: Some("4a4a463225c6fb65618ce2d26b4a38e825a372a170b7dcbc1cd23a3e6d6dc5b0"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt",
        expected_bytes: 93_939,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/config.json",
        expected_bytes: 221,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V3_FP16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.fp16.onnx",
        url: "https://huggingface.co/visuall/parakeet-tdt-0.6b-v3-onnx-fp16/resolve/main/encoder-model.fp16.onnx",
        expected_bytes: 1_238_960_245,
        sha256: Some("d7d3fcfee48f83e2c3a7940a08f4093dcb671a37b029cbcecd3c97cb8b20eb33"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.fp16.onnx",
        url: "https://huggingface.co/visuall/parakeet-tdt-0.6b-v3-onnx-fp16/resolve/main/decoder_joint-model.fp16.onnx",
        expected_bytes: 36_266_140,
        sha256: Some("b33a73b7c1d71b9d5a0911f5cb478be3dcbf79f53355c531ab1cd1dcd68ad8ef"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/visuall/parakeet-tdt-0.6b-v3-onnx-fp16/resolve/main/vocab.txt",
        expected_bytes: 93_939,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/config.json",
        expected_bytes: 221,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V3_FP32_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.onnx",
        expected_bytes: 3_410_015,
        sha256: Some("81107a685fe531b58219307cc59d10028d9253c65eade7aafac4f5c1827c86e9"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "encoder-model.onnx.data",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.onnx.data",
        expected_bytes: 2_476_376_064,
        sha256: Some("81b62fa5b3f59c1efa380f7f8cf7ad58b524b77b1a7a4885b0f215212d0fc949"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder_joint-model.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.onnx",
        expected_bytes: 72_520_894,
        sha256: Some("71908bef686a06e9be1c75479cc9137bd577709ad1384bd197e432c1dc1da583"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt",
        expected_bytes: 93_939,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/config.json",
        expected_bytes: 221,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const PARAKEET_V3_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Int8,
        min_gpu_vram_mb: 2_000,
        min_host_ram_for_gpu_mb: 6_000,
        min_cpu_ram_mb: Some(6_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.int8.onnx",
        decoder_filename: "decoder_joint-model.int8.onnx",
        artifacts: PARAKEET_V3_INT8_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp16,
        min_gpu_vram_mb: 3_500,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.fp16.onnx",
        decoder_filename: "decoder_joint-model.fp16.onnx",
        artifacts: PARAKEET_V3_FP16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp32,
        min_gpu_vram_mb: 6_000,
        min_host_ram_for_gpu_mb: 12_000,
        min_cpu_ram_mb: Some(14_500),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.onnx",
        decoder_filename: "decoder_joint-model.onnx",
        artifacts: PARAKEET_V3_FP32_FILES,
    },
];

// ---------------------------------------------------------------------------
// 4. canary-1b-v2 (25 EU languages, highest multilingual EU accuracy)
// ---------------------------------------------------------------------------
const CANARY_1B_INT8_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.int8.onnx",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/encoder-model.int8.onnx",
        expected_bytes: 859_612_949,
        sha256: Some("8817ff81aaeda5d1062c20b04a269a0beae25f9ee28c205a9369d5ff732621b2"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder-model.int8.onnx",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/decoder-model.int8.onnx",
        expected_bytes: 190_306_760,
        sha256: Some("f4cec97997d86581d3756986538864ee49b27bb3f03bea25569d5eb836bb955c"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/vocab.txt",
        expected_bytes: 208_022,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/config.json",
        expected_bytes: 193,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const CANARY_1B_FP16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.fp16.onnx",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/encoder-model.fp16.onnx",
        expected_bytes: 4_779_102,
        sha256: Some("5d9b692779ea6e1d55d869c07c9a86c80b5f2c73d305098ca2b0de2f155b4658"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "encoder-model.fp16.onnx.data",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/encoder-model.fp16.onnx.data",
        expected_bytes: 1_642_313_216,
        sha256: Some("7ab7b1482da9afdcace5a47de453ff240c0fe85fc6782f96e9f742c2549ace24"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder-model.fp16.onnx",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/decoder-model.fp16.onnx",
        expected_bytes: 322_261,
        sha256: Some("97f4457a1a96fde0dfd15981cd4891b7d74915ac249c0aed8e66a3fc933ce75b"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder-model.fp16.onnx.data",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/decoder-model.fp16.onnx.data",
        expected_bytes: 337_993_728,
        sha256: Some("926debd967e6c4d1ff8253fb720277872b67e65ffca0b440470347ea078f7ad3"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/vocab.txt",
        expected_bytes: 208_022,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/romaindurif/canary-1b-v2-onnx-fp16/resolve/main/config.json",
        expected_bytes: 68,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const CANARY_1B_FP32_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "encoder-model.onnx",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/encoder-model.onnx",
        expected_bytes: 5_071_240,
        sha256: Some("528fb739525f1d408690e8711f793f83b518a32b277a8e7e700b4a98c7e3ade0"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "encoder-model.onnx.data",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/encoder-model.onnx.data",
        expected_bytes: 3_351_805_952,
        sha256: Some("dec9341db5de0a5eb106fe9b2bd6e8d396bdeb30c60a0acb76a0109af1e94100"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "decoder-model.onnx",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/decoder-model.onnx",
        expected_bytes: 542_204_179,
        sha256: Some("4194d9ed38cdd4a4d67639711fd9058cf9eeaeece65390c5fe7bbf3c7ec26d83"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "vocab.txt",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/vocab.txt",
        expected_bytes: 208_022,
        sha256: None,
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/istupakov/canary-1b-v2-onnx/resolve/main/config.json",
        expected_bytes: 193,
        sha256: None,
        shared_slot: false,
    },
    NEMO128_SHARED,
];

const CANARY_1B_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Int8,
        min_gpu_vram_mb: 3_000,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: Some(8_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.int8.onnx",
        decoder_filename: "decoder-model.int8.onnx",
        artifacts: CANARY_1B_INT8_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp16,
        min_gpu_vram_mb: 5_000,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.fp16.onnx",
        decoder_filename: "decoder-model.fp16.onnx",
        artifacts: CANARY_1B_FP16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Fp32,
        min_gpu_vram_mb: 7_500,
        min_host_ram_for_gpu_mb: 16_000,
        min_cpu_ram_mb: Some(24_000),
        allow_tensorrt_rtx: true,
        encoder_filename: "encoder-model.onnx",
        decoder_filename: "decoder-model.onnx",
        artifacts: CANARY_1B_FP32_FILES,
    },
];

// ---------------------------------------------------------------------------
// 5. cohere-transcribe-2.0 (2B, 14 languages, #1 open EN WER 4.39%)
// ---------------------------------------------------------------------------
const COHERE_2_0_Q4F16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "onnx/encoder_model_q4f16.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4f16.onnx",
        expected_bytes: 3_301_187,
        sha256: Some("2a0e972336883731f0caab78be198de2b63b7ddb54dba9b17bf23024ddd4e418"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4f16.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4f16.onnx_data",
        expected_bytes: 1_073_306_346,
        sha256: Some("437bacdd3352dca85ccd84d16e767fda236d92aa23f9688eae7cad3f2ee9c28b"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4f16.onnx_data_1",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4f16.onnx_data_1",
        expected_bytes: 421_171_200,
        sha256: Some("a00ed04a556a708989e4c345e0f7288605c4e0a33db6516b3b0f63540bab7dca"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4f16.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/decoder_model_merged_q4f16.onnx",
        expected_bytes: 600_311,
        sha256: Some("f5cbb1489368998fccfa248463c4dc52b2aa80c382e71ef72336f3b8619ca3d5"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4f16.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/decoder_model_merged_q4f16.onnx_data",
        expected_bytes: 118_489_088,
        sha256: Some("68ae51c928a3415fb040ad97690f2aa3d6956e4be93607aee53fdd6887adc0e0"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/config.json",
        expected_bytes: 2_314,
        sha256: Some("645d69ec3aa6b45c2075e560cd8e1d47aeabe9cbf226f9dce20592a12b01d697"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "generation_config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/generation_config.json",
        expected_bytes: 250,
        sha256: Some("66f1c7bee7c16a0ec29b660a9c178693aa3aebc527b5b49491eae5485f947bf4"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/tokenizer.json",
        expected_bytes: 1_816_684,
        sha256: Some("e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5"),
        shared_slot: false,
    },
];

const COHERE_2_0_Q4_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "onnx/encoder_model_q4.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4.onnx",
        expected_bytes: 2_067_265,
        sha256: Some("34dbbc4dff74a1cf1e419f65494bad993953e125fa385cf9f32cf12a008773bf"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4.onnx_data",
        expected_bytes: 1_073_694_164,
        sha256: Some("6e94aa110c11a693595ddbd338454807fb67af1b7c7d4f3113008b278bd3422f"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4.onnx_data_1",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/encoder_model_q4.onnx_data_1",
        expected_bytes: 1_047_756_800,
        sha256: Some("8b083a54bbb5f4acdb043a2465b09b1c3a9fa11807f6bf5d629ba82eeb06f5e7"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/decoder_model_merged_q4.onnx",
        expected_bytes: 455_346,
        sha256: Some("3feaf38843453f8d214ebfa74fe71fae1f2e34bdbc1a42a4568f53ff6599fb7d"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/onnx/decoder_model_merged_q4.onnx_data",
        expected_bytes: 161_583_104,
        sha256: Some("02df5f34e56c9df9731cb07df306f28893d20eeb0f6a605296be9084b0792e3c"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/config.json",
        expected_bytes: 2_314,
        sha256: Some("645d69ec3aa6b45c2075e560cd8e1d47aeabe9cbf226f9dce20592a12b01d697"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "generation_config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/generation_config.json",
        expected_bytes: 250,
        sha256: Some("66f1c7bee7c16a0ec29b660a9c178693aa3aebc527b5b49491eae5485f947bf4"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-ONNX/resolve/main/tokenizer.json",
        expected_bytes: 1_816_684,
        sha256: Some("e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5"),
        shared_slot: false,
    },
];

const COHERE_2_0_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Q4f16,
        min_gpu_vram_mb: 3_000,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: false,
        encoder_filename: "onnx/encoder_model_q4f16.onnx",
        decoder_filename: "onnx/decoder_model_merged_q4f16.onnx",
        artifacts: COHERE_2_0_Q4F16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Q4,
        min_gpu_vram_mb: 4_000,
        min_host_ram_for_gpu_mb: 8_000,
        min_cpu_ram_mb: Some(8_000),
        allow_tensorrt_rtx: false,
        encoder_filename: "onnx/encoder_model_q4.onnx",
        decoder_filename: "onnx/decoder_model_merged_q4.onnx",
        artifacts: COHERE_2_0_Q4_FILES,
    },
];

// ---------------------------------------------------------------------------
// 6. cohere-transcribe-2.0-nano (450M, 14 languages, fast EN WER 5.22%)
// ---------------------------------------------------------------------------
const COHERE_2_0_NANO_Q4F16_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "onnx/encoder_model_q4f16.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/encoder_model_q4f16.onnx",
        expected_bytes: 1_393_159,
        sha256: Some("2ba39f89770b172014a910b8e4f13fc628ed9f054121652abb12ef208b48c798"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4f16.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/encoder_model_q4f16.onnx_data",
        expected_bytes: 290_239_210,
        sha256: Some("1b842e5a9edefae5767f213df14843905eb82339597979017364449dfe1120a9"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4f16.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/decoder_model_merged_q4f16.onnx",
        expected_bytes: 306_852,
        sha256: Some("c11232d0faf9643a03a08d9626ca32458f9ffea1553b5df05d946b89d356e4ad"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4f16.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/decoder_model_merged_q4f16.onnx_data",
        expected_bytes: 80_740_352,
        sha256: Some("474b1beb46251fb40f73445571130406609401a7573e04d6bbffb96778e30040"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/config.json",
        expected_bytes: 2_312,
        sha256: Some("4d9f603b73edac55973388bf1bbca680b5d1b9f10a600c894cfb928afef840d6"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "generation_config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/generation_config.json",
        expected_bytes: 250,
        sha256: Some("66f1c7bee7c16a0ec29b660a9c178693aa3aebc527b5b49491eae5485f947bf4"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/tokenizer.json",
        expected_bytes: 1_816_684,
        sha256: Some("e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5"),
        shared_slot: false,
    },
];

const COHERE_2_0_NANO_Q4_FILES: &[ModelArtifact] = &[
    ModelArtifact {
        filename: "onnx/encoder_model_q4.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/encoder_model_q4.onnx",
        expected_bytes: 963_817,
        sha256: Some("785079b9d128be0c60875457f9d532d54a3877f9872a508618951c5806341030"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/encoder_model_q4.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/encoder_model_q4.onnx_data",
        expected_bytes: 423_022_036,
        sha256: Some("455bd3e0856f847048a851f46bdbd1ae1b4e270ba2b1f0e9268bfc94a5e4cfaa"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4.onnx",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/decoder_model_merged_q4.onnx",
        expected_bytes: 231_730,
        sha256: Some("4cfefda868de8c21a6dc61f1b02866fa9a6a2a6adc665f3fa2ed7d7d4aae2a87"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "onnx/decoder_model_merged_q4.onnx_data",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/onnx/decoder_model_merged_q4.onnx_data",
        expected_bytes: 119_590_912,
        sha256: Some("f16753ba8f7be5743b85430768d2f956aee6cf88bd16ca858e2234488a385a67"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/config.json",
        expected_bytes: 2_312,
        sha256: Some("4d9f603b73edac55973388bf1bbca680b5d1b9f10a600c894cfb928afef840d6"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "generation_config.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/generation_config.json",
        expected_bytes: 250,
        sha256: Some("66f1c7bee7c16a0ec29b660a9c178693aa3aebc527b5b49491eae5485f947bf4"),
        shared_slot: false,
    },
    ModelArtifact {
        filename: "tokenizer.json",
        url: "https://huggingface.co/onnx-community/cohere-transcribe-2.0-nano-ONNX/resolve/main/tokenizer.json",
        expected_bytes: 1_816_684,
        sha256: Some("e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5"),
        shared_slot: false,
    },
];

const COHERE_2_0_NANO_PRECISIONS: &[PrecisionSpec] = &[
    PrecisionSpec {
        precision: PrecisionTier::Q4f16,
        min_gpu_vram_mb: 1_500,
        min_host_ram_for_gpu_mb: 6_000,
        min_cpu_ram_mb: None,
        allow_tensorrt_rtx: false,
        encoder_filename: "onnx/encoder_model_q4f16.onnx",
        decoder_filename: "onnx/decoder_model_merged_q4f16.onnx",
        artifacts: COHERE_2_0_NANO_Q4F16_FILES,
    },
    PrecisionSpec {
        precision: PrecisionTier::Q4,
        min_gpu_vram_mb: 2_000,
        min_host_ram_for_gpu_mb: 6_000,
        min_cpu_ram_mb: Some(6_000),
        allow_tensorrt_rtx: false,
        encoder_filename: "onnx/encoder_model_q4.onnx",
        decoder_filename: "onnx/decoder_model_merged_q4.onnx",
        artifacts: COHERE_2_0_NANO_Q4_FILES,
    },
];

pub const LOCAL_MODEL_CATALOG: &[LocalModelSpec] = &[
    LocalModelSpec {
        id: "parakeet-tdt-0.6b-v2",
        company: LocalCompany::Nvidia,
        display_name: "Parakeet TDT 0.6B v2",
        arch: LocalModelArch::NemoConformerTdt,
        param_summary: "600M · Punctuation & Caps · Best English WER",
        features_size: 128,
        preprocessor_filename: "nemo128.onnx",
        supported_languages: ENGLISH_ONLY,
        language_scope_badge: "EN",
        benchmarks: &[LanguageBenchmark {
            lang_code: "en",
            wer_pct: 6.05,
            benchmark_source: "Open ASR Leaderboard",
        }],
        default_multilingual_wer_pct: 6.05,
        precisions: PARAKEET_V2_PRECISIONS,
    },
    LocalModelSpec {
        id: "canary-1b-v2",
        company: LocalCompany::Nvidia,
        display_name: "Canary 1B v2",
        arch: LocalModelArch::NemoConformerAed,
        param_summary: "1B · Multilingual AED · Highest EU Accuracy",
        features_size: 128,
        preprocessor_filename: "nemo128.onnx",
        supported_languages: NVIDIA_25_EU_LANGUAGES,
        language_scope_badge: "25 EU",
        benchmarks: &[
            LanguageBenchmark { lang_code: "en", wer_pct: 6.18, benchmark_source: "Open ASR Leaderboard" },
            LanguageBenchmark { lang_code: "es", wer_pct: 3.45, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "de", wer_pct: 4.30, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "fr", wer_pct: 4.80, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "it", wer_pct: 3.55, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "pt", wer_pct: 4.40, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "nl", wer_pct: 5.20, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "pl", wer_pct: 4.85, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "ru", wer_pct: 5.10, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "uk", wer_pct: 5.60, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "sv", wer_pct: 5.90, benchmark_source: "FLEURS / MCV" },
        ],
        default_multilingual_wer_pct: 5.40,
        precisions: CANARY_1B_PRECISIONS,
    },
    LocalModelSpec {
        id: "parakeet-tdt-0.6b-v3",
        company: LocalCompany::Nvidia,
        display_name: "Parakeet TDT 0.6B v3",
        arch: LocalModelArch::NemoConformerTdt,
        param_summary: "600M · Fast Multilingual · Auto Language Detection",
        features_size: 128,
        preprocessor_filename: "nemo128.onnx",
        supported_languages: NVIDIA_25_EU_LANGUAGES,
        language_scope_badge: "25 EU",
        benchmarks: &[
            LanguageBenchmark { lang_code: "en", wer_pct: 6.34, benchmark_source: "Open ASR Leaderboard" },
            LanguageBenchmark { lang_code: "es", wer_pct: 3.90, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "de", wer_pct: 5.00, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "fr", wer_pct: 5.20, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "it", wer_pct: 3.85, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "pt", wer_pct: 4.90, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "nl", wer_pct: 6.10, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "pl", wer_pct: 5.50, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "ru", wer_pct: 5.70, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "uk", wer_pct: 6.40, benchmark_source: "FLEURS / MCV" },
            LanguageBenchmark { lang_code: "sv", wer_pct: 6.80, benchmark_source: "FLEURS / MCV" },
        ],
        default_multilingual_wer_pct: 6.10,
        precisions: PARAKEET_V3_PRECISIONS,
    },
    LocalModelSpec {
        id: "parakeet-tdt_ctc-110m",
        company: LocalCompany::Nvidia,
        display_name: "Parakeet TDT-CTC 110M",
        arch: LocalModelArch::NemoConformerTdt,
        param_summary: "110M · Ultra-Lightweight · Lowest Memory",
        features_size: 80,
        preprocessor_filename: "nemo80.onnx",
        supported_languages: ENGLISH_ONLY,
        language_scope_badge: "EN",
        benchmarks: &[LanguageBenchmark {
            lang_code: "en",
            wer_pct: 8.50,
            benchmark_source: "NVIDIA NeMo Benchmark",
        }],
        default_multilingual_wer_pct: 8.50,
        precisions: PARAKEET_110M_PRECISIONS,
    },
    LocalModelSpec {
        id: "cohere-transcribe-2.0",
        company: LocalCompany::Cohere,
        display_name: "Cohere Transcribe 2.0",
        arch: LocalModelArch::CohereAsrV2,
        param_summary: "2B · 14 Langs · Clean/Punctuated · Best Open EN WER",
        features_size: 128,
        preprocessor_filename: "",
        supported_languages: COHERE_14_LANGUAGES,
        language_scope_badge: "14 LANG",
        benchmarks: &[
            LanguageBenchmark { lang_code: "en", wer_pct: 4.39, benchmark_source: "Open ASR Leaderboard (7 sets)" },
            LanguageBenchmark { lang_code: "es", wer_pct: 2.06, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "fr", wer_pct: 2.73, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "de", wer_pct: 2.45, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "it", wer_pct: 1.21, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "pt", wer_pct: 2.57, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "nl", wer_pct: 3.48, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "pl", wer_pct: 2.72, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "el", wer_pct: 4.05, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "ar", wer_pct: 3.23, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "ja", wer_pct: 2.28, benchmark_source: "FLEURS CER" },
            LanguageBenchmark { lang_code: "ko", wer_pct: 2.28, benchmark_source: "FLEURS CER" },
            LanguageBenchmark { lang_code: "vi", wer_pct: 3.05, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "zh", wer_pct: 6.84, benchmark_source: "FLEURS CER" },
        ],
        default_multilingual_wer_pct: 2.99,
        precisions: COHERE_2_0_PRECISIONS,
    },
    LocalModelSpec {
        id: "cohere-transcribe-2.0-nano",
        company: LocalCompany::Cohere,
        display_name: "Cohere Transcribe 2.0 Nano",
        arch: LocalModelArch::CohereAsrV2,
        param_summary: "450M · 14 Langs · Fast CUDA & CPU · Strong en-IN",
        features_size: 128,
        preprocessor_filename: "",
        supported_languages: COHERE_14_LANGUAGES,
        language_scope_badge: "14 LANG",
        benchmarks: &[
            LanguageBenchmark { lang_code: "en", wer_pct: 5.22, benchmark_source: "Open ASR Leaderboard (7 sets)" },
            LanguageBenchmark { lang_code: "es", wer_pct: 2.68, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "fr", wer_pct: 4.31, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "de", wer_pct: 3.68, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "it", wer_pct: 1.73, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "pt", wer_pct: 3.55, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "nl", wer_pct: 4.80, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "pl", wer_pct: 5.44, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "el", wer_pct: 7.38, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "ar", wer_pct: 4.35, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "ja", wer_pct: 4.17, benchmark_source: "FLEURS CER" },
            LanguageBenchmark { lang_code: "ko", wer_pct: 2.67, benchmark_source: "FLEURS CER" },
            LanguageBenchmark { lang_code: "vi", wer_pct: 5.54, benchmark_source: "FLEURS" },
            LanguageBenchmark { lang_code: "zh", wer_pct: 8.83, benchmark_source: "FLEURS CER" },
        ],
        default_multilingual_wer_pct: 4.51,
        precisions: COHERE_2_0_NANO_PRECISIONS,
    },
];

pub fn find_model(model_id: &str) -> Option<&'static LocalModelSpec> {
    let trimmed = model_id.trim();
    LOCAL_MODEL_CATALOG.iter().find(|m| m.id == trimmed)
}

pub fn find_precision(model: &LocalModelSpec, precision: PrecisionTier) -> Option<&'static PrecisionSpec> {
    model.precisions.iter().find(|p| p.precision == precision)
}

pub fn normalize_language_code(lang_code: &str) -> String {
    let trimmed = lang_code.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return "en".to_string();
    }
    if trimmed == "auto" {
        return "auto".to_string();
    }
    trimmed
        .split(|c| c == '-' || c == '_')
        .next()
        .unwrap_or("en")
        .to_string()
}

pub fn supports_language(model: &LocalModelSpec, lang_code: &str) -> bool {
    let norm = normalize_language_code(lang_code);
    if norm == "auto" {
        return matches!(
            model.arch,
            LocalModelArch::NemoConformerTdt | LocalModelArch::CohereAsrV2
        ) && model.supported_languages.len() > 1;
    }
    model.supported_languages.iter().any(|&l| l == norm)
}

pub fn wer_for_language(model: &LocalModelSpec, lang_code: &str) -> (f32, &'static str) {
    let norm = normalize_language_code(lang_code);
    if norm == "auto" {
        return (model.default_multilingual_wer_pct, "Multilingual Auto-Detect");
    }
    if let Some(b) = model.benchmarks.iter().find(|b| b.lang_code == norm) {
        return (b.wer_pct, b.benchmark_source);
    }
    (model.default_multilingual_wer_pct, "FLEURS Multilingual Avg")
}

pub fn format_compact_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.2} GB", mb as f64 / 1024.0)
    } else {
        format!("{} MB", mb)
    }
}

/// Evaluates whether a precision variant can comfortably execute on `hw` and
/// returns the execution backend + UI badge it will use.
pub fn resolve_precision_for_hardware(
    spec: &PrecisionSpec,
    hw: &HardwareProfile,
) -> Option<ResolvedPrecisionOption> {
    use crate::router::local_downloader::{
        estimated_runtime_extracted_bytes_for, estimated_trt_cache_bytes, format_bytes_human,
        has_wheels_for_platform, runtime_download_bytes_for,
    };

    let weights_bytes = spec.total_download_bytes();
    let weights_mb = (weights_bytes + 524_288) / 1_048_576;
    let size_label = format_compact_mb(weights_mb);

    // 1. NVIDIA GPU path (TensorRT-RTX or CUDA, only when wheels exist for host OS/arch)
    if let Some(gpu) = hw.best_gpu.as_ref().filter(|g| g.is_nvidia) {
        let gpu_backend = if spec.allow_tensorrt_rtx
            && gpu.is_rtx_tensorrt_capable
            && has_wheels_for_platform(&hw.os, &hw.arch, ExecutionBackend::TensorRtRtx)
        {
            Some(ExecutionBackend::TensorRtRtx)
        } else if has_wheels_for_platform(&hw.os, &hw.arch, ExecutionBackend::Cuda) {
            Some(ExecutionBackend::Cuda)
        } else {
            None
        };

        if let Some(gpu_backend) = gpu_backend {
            // Allow 10% tolerance for WDDM / display reservation so nominal 4GB/6GB/8GB cards match cleanly.
            let vram_effective_mb = gpu.vram_total_mb + (gpu.vram_total_mb / 10);
            if vram_effective_mb >= spec.min_gpu_vram_mb
                && hw.system_ram_total_mb >= spec.min_host_ram_for_gpu_mb
            {
                let rt_dl = runtime_download_bytes_for(&hw.os, &hw.arch, gpu_backend);
                let rt_ext = estimated_runtime_extracted_bytes_for(&hw.os, &hw.arch, gpu_backend);
                let trt_cache = estimated_trt_cache_bytes(spec, gpu_backend);
                let download_mb = (weights_bytes.saturating_add(rt_dl) + 524_288) / 1_048_576;
                let disk_bytes = weights_bytes
                    .saturating_add(rt_ext)
                    .saturating_add(trt_cache);
                let badge = size_label;
                let tooltip = format!(
                    "{} {} on {} ({:.1} GB VRAM) · {} weights + {} runtime (~{} total disk)",
                    spec.precision.label(),
                    gpu_backend.short_label(),
                    gpu.name,
                    gpu.vram_total_mb as f64 / 1024.0,
                    format_bytes_human(weights_bytes),
                    format_bytes_human(rt_dl),
                    format_bytes_human(disk_bytes),
                );
                return Some(ResolvedPrecisionOption {
                    precision: spec.precision,
                    backend: gpu_backend,
                    download_mb,
                    badge,
                    tooltip,
                });
            }
        }
    }

    // 2. CPU fallback path (only for INT8, or FP32 on higher-RAM hosts; FP16 requires GPU)
    if let Some(min_cpu_ram) = spec.min_cpu_ram_mb {
        if has_wheels_for_platform(&hw.os, &hw.arch, ExecutionBackend::Cpu)
            && hw.system_ram_total_mb >= min_cpu_ram
        {
            let rt_dl = runtime_download_bytes_for(&hw.os, &hw.arch, ExecutionBackend::Cpu);
            let rt_ext =
                estimated_runtime_extracted_bytes_for(&hw.os, &hw.arch, ExecutionBackend::Cpu);
            let download_mb = (weights_bytes.saturating_add(rt_dl) + 524_288) / 1_048_576;
            let disk_bytes = weights_bytes.saturating_add(rt_ext);
            let badge = if hw.best_gpu.as_ref().is_some_and(|g| g.is_nvidia) {
                format!("{} · CPU", size_label)
            } else {
                size_label
            };
            let tooltip = format!(
                "{} on {} CPU threads ({:.1} GB RAM) · ~{} total disk",
                spec.precision.label(),
                hw.cpu_threads,
                hw.system_ram_total_mb as f64 / 1024.0,
                format_bytes_human(disk_bytes),
            );
            return Some(ResolvedPrecisionOption {
                precision: spec.precision,
                backend: ExecutionBackend::Cpu,
                download_mb,
                badge,
                tooltip,
            });
        }
    }

    None
}

/// Returns models for `company` (or all companies when `company` is `None`) that:
/// 1) support `lang_code`, and
/// 2) have at least one precision tier runnable on `hw`,
/// ranked best-first (lowest WER / highest accuracy for `lang_code`).
fn ranked_models_filtered(
    company: Option<LocalCompany>,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Vec<RankedLocalModel> {
    let mut matching: Vec<(f32, &'static LocalModelSpec, Vec<ResolvedPrecisionOption>)> =
        LOCAL_MODEL_CATALOG
            .iter()
            .filter(|m| {
                company.map(|c| m.company == c).unwrap_or(true)
                    && supports_language(m, lang_code)
            })
            .filter_map(|m| {
                let options: Vec<ResolvedPrecisionOption> = m
                    .precisions
                    .iter()
                    .filter_map(|p| resolve_precision_for_hardware(p, hw))
                    .collect();
                if options.is_empty() {
                    None
                } else {
                    let (wer, _) = wer_for_language(m, lang_code);
                    Some((wer, m, options))
                }
            })
            .collect();

    matching.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.id.cmp(b.1.id))
    });

    matching
        .into_iter()
        .enumerate()
        .map(|(idx, (wer_pct, m, options))| {
            let accuracy_pct = (100.0 - wer_pct).clamp(0.0, 100.0);
            RankedLocalModel {
                id: m.id.to_string(),
                display_name: m.display_name.to_string(),
                company: m.company,
                rank: idx + 1,
                wer_pct,
                accuracy_pct,
                wer_label: format!("{wer:.2}% WER · {acc:.1}% acc", wer = wer_pct, acc = accuracy_pct),
                language_scope_badge: m.language_scope_badge.to_string(),
                param_summary: m.param_summary.to_string(),
                supports_language: true,
                available_precisions: options,
            }
        })
        .collect()
}

pub fn ranked_models_for_language_and_hardware(
    company: LocalCompany,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Vec<RankedLocalModel> {
    ranked_models_filtered(Some(company), lang_code, hw)
}

pub fn ranked_all_models_for_language_and_hardware(
    lang_code: &str,
    hw: &HardwareProfile,
) -> Vec<RankedLocalModel> {
    ranked_models_filtered(None, lang_code, hw)
}

/// Picks the best default `(model_id, precision)` for the current language and hardware.
pub fn recommended_default_selection(
    company: LocalCompany,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Option<(&'static str, PrecisionTier)> {
    recommended_default_for_filter(Some(company), lang_code, hw)
}

fn recommended_default_for_filter(
    company: Option<LocalCompany>,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Option<(&'static str, PrecisionTier)> {
    let ranked = ranked_models_filtered(company, lang_code, hw);
    let best = ranked.first()?;
    let model_spec = find_model(&best.id)?;

    // Prefer GPU FP16 / Q4F16 when TensorRT-RTX / CUDA fits comfortably; otherwise INT8 / Q4.
    let preferred_precision = if best
        .available_precisions
        .iter()
        .any(|p| p.precision == PrecisionTier::Fp16 && p.backend != ExecutionBackend::Cpu)
    {
        PrecisionTier::Fp16
    } else if best
        .available_precisions
        .iter()
        .any(|p| p.precision == PrecisionTier::Q4f16 && p.backend != ExecutionBackend::Cpu)
    {
        PrecisionTier::Q4f16
    } else if best
        .available_precisions
        .iter()
        .any(|p| p.precision == PrecisionTier::Int8)
    {
        PrecisionTier::Int8
    } else if best
        .available_precisions
        .iter()
        .any(|p| p.precision == PrecisionTier::Q4)
    {
        PrecisionTier::Q4
    } else {
        best.available_precisions.first()?.precision
    };

    Some((model_spec.id, preferred_precision))
}

/// Ensures `(model_id, precision)` matches `filter` (`"all"`, `"nvidia"`, or `"cohere"`)
/// and is compatible with `lang_code` and `hw`, falling back to the highest-accuracy match.
pub fn coerce_model_and_precision_with_filter(
    filter: &str,
    model_id: &str,
    precision_id: &str,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Option<(&'static str, PrecisionTier)> {
    let company = match filter.trim().to_ascii_lowercase().as_str() {
        "all" => None,
        "cohere" => Some(LocalCompany::Cohere),
        _ => Some(LocalCompany::Nvidia),
    };
    if let Some(m) = find_model(model_id) {
        if company.map(|c| m.company == c).unwrap_or(true) && supports_language(m, lang_code) {
            if let Some(req_p) = PrecisionTier::from_id(precision_id) {
                if let Some(spec) = find_precision(m, req_p) {
                    if resolve_precision_for_hardware(spec, hw).is_some() {
                        return Some((m.id, req_p));
                    }
                }
            }
            let options: Vec<ResolvedPrecisionOption> = m
                .precisions
                .iter()
                .filter_map(|p| resolve_precision_for_hardware(p, hw))
                .collect();
            if let Some(best_opt) = options
                .iter()
                .find(|p| p.precision == PrecisionTier::Q4f16 && p.backend != ExecutionBackend::Cpu)
                .or_else(|| options.iter().find(|p| p.precision == PrecisionTier::Int8))
                .or_else(|| options.iter().find(|p| p.precision == PrecisionTier::Q4))
                .or_else(|| options.first())
            {
                return Some((m.id, best_opt.precision));
            }
        }
    }

    recommended_default_for_filter(company, lang_code, hw)
}

/// Ensures `(model_id, precision)` belongs to `company` and is compatible with `lang_code`
/// and `hw`, falling back to the best valid choice inside `company`.
pub fn coerce_model_and_precision_for_company(
    company: LocalCompany,
    model_id: &str,
    precision_id: &str,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Option<(&'static str, PrecisionTier)> {
    if let Some(m) = find_model(model_id) {
        if m.company == company && supports_language(m, lang_code) {
            if let Some(req_p) = PrecisionTier::from_id(precision_id) {
                if let Some(spec) = find_precision(m, req_p) {
                    if resolve_precision_for_hardware(spec, hw).is_some() {
                        return Some((m.id, req_p));
                    }
                }
            }
            let options: Vec<ResolvedPrecisionOption> = m
                .precisions
                .iter()
                .filter_map(|p| resolve_precision_for_hardware(p, hw))
                .collect();
            if let Some(best_opt) = options
                .iter()
                .find(|p| p.precision == PrecisionTier::Q4f16 && p.backend != ExecutionBackend::Cpu)
                .or_else(|| options.iter().find(|p| p.precision == PrecisionTier::Int8))
                .or_else(|| options.iter().find(|p| p.precision == PrecisionTier::Q4))
                .or_else(|| options.first())
            {
                return Some((m.id, best_opt.precision));
            }
        }
    }

    recommended_default_selection(company, lang_code, hw)
}

/// Ensures `(model_id, precision)` is compatible with `lang_code` and `hw`, returning
/// an automatic valid choice when the configured pair is unsupported.
pub fn coerce_model_and_precision(
    model_id: &str,
    precision_id: &str,
    lang_code: &str,
    hw: &HardwareProfile,
) -> Option<(&'static str, PrecisionTier)> {
    let company = find_model(model_id)
        .map(|m| m.company)
        .unwrap_or(LocalCompany::Nvidia);
    coerce_model_and_precision_for_company(company, model_id, precision_id, lang_code, hw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw_rtx_12gb_32gb_ram() -> HardwareProfile {
        let gpu = GpuDeviceInfo {
            name: "NVIDIA GeForce RTX 4070".to_string(),
            vendor_id: 0x10DE,
            vram_total_mb: 12_288,
            vram_free_mb: 11_000,
            is_nvidia: true,
            is_rtx_tensorrt_capable: true,
            compute_capability: Some((8, 9)),
        };
        HardwareProfile {
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            system_ram_total_mb: 32_768,
            system_ram_avail_mb: 24_000,
            cpu_threads: 16,
            has_avx2: true,
            gpus: vec![gpu.clone()],
            best_gpu: Some(gpu),
            preferred_backend: if cfg!(target_os = "windows") {
                ExecutionBackend::TensorRtRtx
            } else {
                ExecutionBackend::Cuda
            },
            capability_summary: "RTX 4070 · 12.0 GB VRAM".to_string(),
        }
    }

    fn hw_cpu_only(ram_mb: u64) -> HardwareProfile {
        HardwareProfile {
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            system_ram_total_mb: ram_mb,
            system_ram_avail_mb: ram_mb / 2,
            cpu_threads: 8,
            has_avx2: true,
            gpus: vec![],
            best_gpu: None,
            preferred_backend: ExecutionBackend::Cpu,
            capability_summary: format!("CPU · {:.0} GB RAM", ram_mb as f64 / 1024.0),
        }
    }

    #[test]
    fn test_english_ranking_puts_parakeet_v2_first() {
        let hw = hw_rtx_12gb_32gb_ram();
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &hw);
        let ids: Vec<&str> = ranked.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "parakeet-tdt-0.6b-v2",
                "canary-1b-v2",
                "parakeet-tdt-0.6b-v3",
                "parakeet-tdt_ctc-110m",
            ]
        );
    }

    #[test]
    fn test_french_filters_english_models_and_ranks_canary_first() {
        let hw = hw_rtx_12gb_32gb_ram();
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "fr", &hw);
        let ids: Vec<&str> = ranked.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["canary-1b-v2", "parakeet-tdt-0.6b-v3"]);
    }

    #[test]
    fn test_unsupported_language_returns_empty_nvidia_list() {
        let hw = hw_rtx_12gb_32gb_ram();
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "hi", &hw);
        assert!(ranked.is_empty());
    }

    #[test]
    fn test_low_ram_cpu_hides_fp16_and_heavy_fp32() {
        let hw = hw_cpu_only(8_192); // 8 GB CPU-only
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &hw);
        let v2 = ranked.iter().find(|m| m.id == "parakeet-tdt-0.6b-v2").unwrap();
        let v2_precisions: Vec<PrecisionTier> =
            v2.available_precisions.iter().map(|p| p.precision).collect();
        assert_eq!(v2_precisions, vec![PrecisionTier::Int8]);

        let m110 = ranked.iter().find(|m| m.id == "parakeet-tdt_ctc-110m").unwrap();
        let m110_precisions: Vec<PrecisionTier> =
            m110.available_precisions.iter().map(|p| p.precision).collect();
        assert_eq!(m110_precisions, vec![PrecisionTier::Int8, PrecisionTier::Fp32]);
    }

    #[test]
    fn test_high_ram_cpu_surfaces_fp32() {
        let hw = hw_cpu_only(32_768); // 32 GB CPU-only
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &hw);
        let canary = ranked.iter().find(|m| m.id == "canary-1b-v2").unwrap();
        let precisions: Vec<PrecisionTier> =
            canary.available_precisions.iter().map(|p| p.precision).collect();
        // FP16 stays hidden on CPU-only; INT8 and FP32 appear on 32GB host.
        assert_eq!(precisions, vec![PrecisionTier::Int8, PrecisionTier::Fp32]);
    }

    #[test]
    fn test_rtx_12gb_surfaces_all_three_precisions_for_0_6b() {
        let hw = hw_rtx_12gb_32gb_ram();
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &hw);
        let v2 = ranked.iter().find(|m| m.id == "parakeet-tdt-0.6b-v2").unwrap();
        let precisions: Vec<PrecisionTier> =
            v2.available_precisions.iter().map(|p| p.precision).collect();
        assert_eq!(
            precisions,
            vec![PrecisionTier::Int8, PrecisionTier::Fp16, PrecisionTier::Fp32]
        );
    }

    #[test]
    fn test_4gb_rtx_hides_heavy_fp32_on_gpu() {
        let mut hw = hw_rtx_12gb_32gb_ram();
        hw.best_gpu.as_mut().unwrap().vram_total_mb = 4_096;
        hw.system_ram_total_mb = 8_192; // Moderate RAM: no CPU FP32 for 0.6B/1B either
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &hw);
        let v2 = ranked.iter().find(|m| m.id == "parakeet-tdt-0.6b-v2").unwrap();
        let precisions: Vec<PrecisionTier> =
            v2.available_precisions.iter().map(|p| p.precision).collect();
        assert_eq!(precisions, vec![PrecisionTier::Int8, PrecisionTier::Fp16]);
    }

    #[test]
    fn test_cross_os_platform_wheel_gating() {
        let mut mac_intel = hw_cpu_only(16_384);
        mac_intel.os = "macos".to_string();
        mac_intel.arch = "x86_64".to_string();
        let ranked_mac = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &mac_intel);
        assert!(!ranked_mac.is_empty(), "Intel macOS must offer CPU-compatible local models");

        let mut linux_arm = hw_rtx_12gb_32gb_ram();
        linux_arm.os = "linux".to_string();
        linux_arm.arch = "aarch64".to_string();
        let ranked_arm = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "en", &linux_arm);
        assert!(
            ranked_arm.iter().all(|m| m.available_precisions.iter().all(|p| p.backend == ExecutionBackend::Cpu)),
            "Linux aarch64 lacks CUDA wheels and must route to CPU cleanly"
        );
    }

    #[test]
    fn test_auto_language_routes_to_multilingual_parakeet_v3() {
        assert_eq!(normalize_language_code("auto"), "auto");
        assert_eq!(normalize_language_code(" AUTO "), "auto");
        assert_eq!(normalize_language_code(""), "en");
        assert_eq!(normalize_language_code("en-US"), "en");

        let hw = hw_rtx_12gb_32gb_ram();
        let ranked = ranked_models_for_language_and_hardware(LocalCompany::Nvidia, "auto", &hw);
        let ids: Vec<&str> = ranked.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["parakeet-tdt-0.6b-v3"],
            "auto language detection must select multilingual parakeet-v3, not English-only or prompted AED"
        );
    }

    #[test]
    fn test_resolve_precision_includes_runtime_and_disk_estimate() {
        let hw = hw_rtx_12gb_32gb_ram();
        let v2 = find_model("parakeet-tdt-0.6b-v2").unwrap();
        let fp16 = find_precision(v2, PrecisionTier::Fp16).unwrap();
        let opt = resolve_precision_for_hardware(fp16, &hw).unwrap();
        let raw_weights_mb = (fp16.total_download_bytes() + 524_288) / 1_048_576;
        assert!(
            opt.download_mb > raw_weights_mb,
            "download_mb ({}) must exceed raw weights ({}) because GPU runtime wheels are included",
            opt.download_mb,
            raw_weights_mb
        );
        assert!(opt.tooltip.contains("total disk"));
    }

    #[test]
    fn test_cohere_models_select_cuda_on_rtx_and_q4_on_cpu() {
        let mut rtx_4gb = hw_rtx_12gb_32gb_ram();
        rtx_4gb.best_gpu.as_mut().unwrap().vram_total_mb = 4_096;
        rtx_4gb.system_ram_total_mb = 16_384;

        let ranked_en = ranked_models_for_language_and_hardware(LocalCompany::Cohere, "en", &rtx_4gb);
        let ids: Vec<&str> = ranked_en.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["cohere-transcribe-2.0", "cohere-transcribe-2.0-nano"]);
        for m in &ranked_en {
            assert!(
                m.available_precisions
                    .iter()
                    .all(|p| p.backend == ExecutionBackend::Cuda),
                "Cohere MatMulNBits graphs must select CUDA EP instead of TensorRT-RTX on RTX GPUs"
            );
        }

        let ranked_ja = ranked_models_for_language_and_hardware(LocalCompany::Cohere, "ja", &rtx_4gb);
        assert_eq!(ranked_ja.len(), 2);
        let ranked_auto = ranked_models_for_language_and_hardware(LocalCompany::Cohere, "auto", &rtx_4gb);
        assert_eq!(ranked_auto.len(), 2);
        let ranked_hi = ranked_models_for_language_and_hardware(LocalCompany::Cohere, "hi", &rtx_4gb);
        assert!(ranked_hi.is_empty());

        let cpu_8gb = hw_cpu_only(8_192);
        let ranked_cpu = ranked_models_for_language_and_hardware(LocalCompany::Cohere, "en", &cpu_8gb);
        assert_eq!(ranked_cpu.len(), 2);
        for m in &ranked_cpu {
            let precs: Vec<PrecisionTier> =
                m.available_precisions.iter().map(|p| p.precision).collect();
            assert_eq!(precs, vec![PrecisionTier::Q4]);
            assert_eq!(m.available_precisions[0].backend, ExecutionBackend::Cpu);
        }

        let coerced = coerce_model_and_precision_for_company(
            LocalCompany::Cohere,
            "parakeet-tdt-0.6b-v2",
            "fp16",
            "en",
            &rtx_4gb,
        );
        assert_eq!(coerced, Some(("cohere-transcribe-2.0", PrecisionTier::Q4f16)));

        let all_en = ranked_all_models_for_language_and_hardware("en", &rtx_4gb);
        let all_ids: Vec<&str> = all_en.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            all_ids,
            vec![
                "cohere-transcribe-2.0",
                "cohere-transcribe-2.0-nano",
                "parakeet-tdt-0.6b-v2",
                "canary-1b-v2",
                "parakeet-tdt-0.6b-v3",
                "parakeet-tdt_ctc-110m",
            ]
        );
        assert_eq!(
            coerce_model_and_precision_with_filter("all", "unknown", "fp16", "en", &rtx_4gb),
            Some(("cohere-transcribe-2.0", PrecisionTier::Q4f16))
        );
    }

    #[test]
    fn test_all_catalog_artifacts_have_valid_sha256_and_sizes() {
        for model in LOCAL_MODEL_CATALOG {
            for prec in model.precisions {
                assert!(!prec.artifacts.is_empty(), "{} has empty artifacts", model.id);
                for art in prec.artifacts {
                    assert!(
                        art.expected_bytes > 0,
                        "{} / {} has zero expected_bytes",
                        model.id,
                        art.filename
                    );
                    assert!(
                        art.url.starts_with("https://huggingface.co/"),
                        "{} / {} unexpected URL {}",
                        model.id,
                        art.filename,
                        art.url
                    );
                    if let Some(sha) = art.sha256 {
                        assert_eq!(
                            sha.len(),
                            64,
                            "{} / {} sha256 length must be 64, got {}",
                            model.id,
                            art.filename,
                            sha.len()
                        );
                        assert!(
                            sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                            "{} / {} sha256 must be lowercase hex: {}",
                            model.id,
                            art.filename,
                            sha
                        );
                    }
                }
            }
        }
    }
}
