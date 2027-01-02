// Copyright (c) 2026 Sotto
// On-demand downloader & SHA-256 verifier for ONNX / TensorRT-RTX / CUDA runtimes
// and NVIDIA NeMo ONNX speech model weights.

use crate::router::local_catalog::{
    ExecutionBackend, LocalModelSpec, ModelArtifact, PrecisionSpec, PrecisionTier,
};
use crate::router::shared_http_client;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DOWNLOAD_CONNECT_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_MAX_ATTEMPTS: usize = 4;
const DISK_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct LocalSetupProgress {
    pub percent: u8,
    pub stage: String,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
    pub bytes_per_sec: f64,
    pub eta_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledLocalVariant {
    pub model_id: String,
    pub display_name: String,
    pub precision: PrecisionTier,
    pub backend: ExecutionBackend,
    pub size_bytes: u64,
    pub has_trt_cache: bool,
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

pub fn installed_runtime_bytes(backend: ExecutionBackend) -> u64 {
    if !is_runtime_ready(backend) {
        return 0;
    }
    dir_size_bytes(&runtime_dir(backend))
}

pub fn list_installed_models(hw: &crate::router::local_catalog::HardwareProfile) -> Vec<InstalledLocalVariant> {
    let mut out = Vec::new();
    for model in crate::router::local_catalog::LOCAL_MODEL_CATALOG {
        for prec_spec in model.precisions {
            if !is_model_downloaded(model, prec_spec.precision) {
                continue;
            }
            let backend = crate::router::local_catalog::resolve_precision_for_hardware(prec_spec, hw)
                .map(|r| r.backend)
                .unwrap_or(ExecutionBackend::Cpu);
            let mdir = model_dir(model.id, prec_spec.precision);
            let cache_dir = tensorrt_cache_dir(model.id, prec_spec.precision);
            let cache_bytes = if cache_dir.exists() {
                dir_size_bytes(&cache_dir)
            } else {
                0
            };
            out.push(InstalledLocalVariant {
                model_id: model.id.to_string(),
                display_name: model.display_name.to_string(),
                precision: prec_spec.precision,
                backend,
                size_bytes: dir_size_bytes(&mdir).saturating_add(cache_bytes),
                has_trt_cache: cache_bytes > 0,
            });
        }
    }
    out
}

pub fn format_speed_bps(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return String::new();
    }
    if bps >= 1_048_576.0 {
        format!("{:.1} MB/s", bps / 1_048_576.0)
    } else if bps >= 1024.0 {
        format!("{:.0} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps)
    }
}

pub fn format_eta_compact(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

pub type SetupProgressCallback = Arc<dyn Fn(LocalSetupProgress) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct RuntimeWheelSpec {
    pub filename: &'static str,
    pub url: &'static str,
    pub expected_bytes: u64,
    pub sha256: &'static str,
}

pub const RUNTIME_MANIFEST_VERSION: &str = "1.23.2";

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const TRT_RTX_WHEELS: &[RuntimeWheelSpec] = &[
    RuntimeWheelSpec {
        filename: "onnxruntime_trt_rtx-1.23.2-cp312-cp312-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/6f/59/b53ef70f02b188e0f6d27446f325cb513616503f0032e25975f993058826/onnxruntime_trt_rtx-1.23.2-cp312-cp312-win_amd64.whl",
        expected_bytes: 81_586_056,
        sha256: "b46a7ac24814776ca75558bf851636691b805c4a5fab2be85d92a533508905de",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cuda_runtime_cu12-12.9.79-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/59/df/e7c3a360be4f7b93cee39271b792669baeb3846c58a4df6dfcf187a7ffab/nvidia_cuda_runtime_cu12-12.9.79-py3-none-win_amd64.whl",
        expected_bytes: 3_591_604,
        sha256: "8e018af8fa02363876860388bd10ccb89eb9ab8fb0aa749aaf58430a9f7c4891",
    },
];

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const CUDA_WHEELS: &[RuntimeWheelSpec] = &[
    RuntimeWheelSpec {
        filename: "onnxruntime_gpu-1.23.2-cp312-cp312-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/87/da/2685c79e5ea587beddebe083601fead0bdf3620bc2f92d18756e7de8a636/onnxruntime_gpu-1.23.2-cp312-cp312-win_amd64.whl",
        expected_bytes: 244_508_327,
        sha256: "fe925a84b00e291e0ad3fac29bfd8f8e06112abc760cdc82cb711b4f3935bd95",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cuda_runtime_cu12-12.9.79-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/59/df/e7c3a360be4f7b93cee39271b792669baeb3846c58a4df6dfcf187a7ffab/nvidia_cuda_runtime_cu12-12.9.79-py3-none-win_amd64.whl",
        expected_bytes: 3_591_604,
        sha256: "8e018af8fa02363876860388bd10ccb89eb9ab8fb0aa749aaf58430a9f7c4891",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cublas_cu12-12.9.2.10-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/20/e2/fc9a0e985249d873150276d5afb02e39a66817fedbf1a385724393e505ed/nvidia_cublas_cu12-12.9.2.10-py3-none-win_amd64.whl",
        expected_bytes: 553_162_896,
        sha256: "623f43027d40d44ceadf0043f002bd25cf353e8f13ce90b9a87057019f560661",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/52/de/823919be3b9d0ccbf1f784035423c5f18f4267fb0123558d58b813c6ec86/nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-win_amd64.whl",
        expected_bytes: 76_408_187,
        sha256: "72972ebdcf504d69462d3bcd67e7b81edd25d0fb85a2c46d3ea3517666636349",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cufft_cu12-11.4.1.4-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/20/ee/29955203338515b940bd4f60ffdbc073428f25ef9bfbce44c9a066aedc5c/nvidia_cufft_cu12-11.4.1.4-py3-none-win_amd64.whl",
        expected_bytes: 200_067_309,
        sha256: "8e5bfaac795e93f80611f807d42844e8e27e340e0cde270dcb6c65386d795b80",
    },
    RuntimeWheelSpec {
        filename: "nvidia_curand_cu12-10.3.10.19-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/e5/98/1bd66fd09cbe1a5920cb36ba87029d511db7cca93979e635fd431ad3b6c0/nvidia_curand_cu12-10.3.10.19-py3-none-win_amd64.whl",
        expected_bytes: 68_774_847,
        sha256: "e8129e6ac40dc123bd948e33d3e11b4aa617d87a583fa2f21b3210e90c743cde",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cudnn_cu12-9.28.1.4-py3-none-win_amd64.whl",
        url: "https://files.pythonhosted.org/packages/c7/bd/1d6709d2223e99f04079f16005f8ae6e11a14ee16b5eab6833686cf72fe1/nvidia_cudnn_cu12-9.28.1.4-py3-none-win_amd64.whl",
        expected_bytes: 696_300_805,
        sha256: "3467aafa9b260e6adf5fbbfc0e21d180133305b42032aa1160be2d3142bb8b09",
    },
];

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const CUDA_WHEELS: &[RuntimeWheelSpec] = &[
    RuntimeWheelSpec {
        filename: "onnxruntime_gpu-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/6c/d9/b7140a4f1615195938c7e358c0804bb84271f0d6886b5cbf105c6cb58aae/onnxruntime_gpu-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
        expected_bytes: 300_509_596,
        sha256: "4f2d1f720685d729b5258ec1b36dee1de381b8898189908c98cbeecdb2f2b5c2",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cuda_runtime_cu12-12.9.79-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/bc/46/a92db19b8309581092a3add7e6fceb4c301a3fd233969856a8cbf042cd3c/nvidia_cuda_runtime_cu12-12.9.79-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        expected_bytes: 3_493_179,
        sha256: "25bba2dfb01d48a9b59ca474a1ac43c6ebf7011f1b0b8cc44f54eb6ac48a96c3",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/7b/ea/9b6c36aef90766eebb4763aded157039e797ae9789c9c216e960d1d3cd47/nvidia_cublas_cu12-12.9.3.13-py3-none-manylinux_2_27_x86_64.whl",
        expected_bytes: 581_217_458,
        sha256: "d7d51055f161b317c7105ddaae90e71eda059026074ffef93cf7cde2886bfe72",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/b8/85/e4af82cc9202023862090bfca4ea827d533329e925c758f0cde964cb54b7/nvidia_cuda_nvrtc_cu12-12.9.86-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl",
        expected_bytes: 89_568_129,
        sha256: "210cf05005a447e29214e9ce50851e83fc5f4358df8b453155d5e1918094dcb4",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cufft_cu12-11.4.1.4-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/95/f4/61e6996dd20481ee834f57a8e9dca28b1869366a135e0d42e2aa8493bdd4/nvidia_cufft_cu12-11.4.1.4-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl",
        expected_bytes: 200_877_592,
        sha256: "c67884f2a7d276b4b80eb56a79322a95df592ae5e765cf1243693365ccab4e28",
    },
    RuntimeWheelSpec {
        filename: "nvidia_curand_cu12-10.3.10.19-py3-none-manylinux_2_27_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/31/44/193a0e171750ca9f8320626e8a1f2381e4077a65e69e2fb9708bd479e34a/nvidia_curand_cu12-10.3.10.19-py3-none-manylinux_2_27_x86_64.whl",
        expected_bytes: 68_295_626,
        sha256: "49b274db4780d421bd2ccd362e1415c13887c53c214f0d4b761752b8f9f6aa1e",
    },
    RuntimeWheelSpec {
        filename: "nvidia_cudnn_cu12-9.28.1.4-py3-none-manylinux_2_27_x86_64.whl",
        url: "https://files.pythonhosted.org/packages/2a/16/be895437624ae0400bda2b4bb69336cdb43346545e54edb15389d193a3b3/nvidia_cudnn_cu12-9.28.1.4-py3-none-manylinux_2_27_x86_64.whl",
        expected_bytes: 716_579_350,
        sha256: "cbcf6f33c77fef3aa61d3fec36f2e89b07eb27d65b9f369c1adf3cfee08c2c21",
    },
];

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[RuntimeWheelSpec {
    filename: "onnxruntime-1.23.2-cp312-cp312-win_amd64.whl",
    url: "https://files.pythonhosted.org/packages/c0/b4/569d298f9fc4d286c11c45e85d9ffa9e877af12ace98af8cab52396e8f46/onnxruntime-1.23.2-cp312-cp312-win_amd64.whl",
    expected_bytes: 13_470_528,
    sha256: "25de5214923ce941a3523739d34a520aac30f21e631de53bba9174dc9c004435",
}];

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[RuntimeWheelSpec {
    filename: "onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/ef/88/9cc25d2bafe6bc0d4d3c1db3ade98196d5b355c0b273e6a5dc09c5d5d0d5/onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl",
    expected_bytes: 17_382_649,
    sha256: "0f9b4ae77f8e3c9bee50c27bc1beede83f786fe1d52e99ac85aa8d65a01e9b77",
}];

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[RuntimeWheelSpec {
    filename: "onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_aarch64.manylinux_2_28_aarch64.whl",
    url: "https://files.pythonhosted.org/packages/b0/c5/b0f0a0e0e4f281f29a8414fb584e904e5cb8d45f1b24cf3f16dc55cf1782/onnxruntime-1.23.2-cp312-cp312-manylinux_2_27_aarch64.manylinux_2_28_aarch64.whl",
    expected_bytes: 15_226_915,
    sha256: "76ff670550dc23e58ea9bc53b5149b99a44e63b34b524f7b8547469aaa0dcb8c",
}];

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[RuntimeWheelSpec {
    filename: "onnxruntime-1.23.2-cp312-cp312-macosx_13_0_arm64.whl",
    url: "https://files.pythonhosted.org/packages/1b/9e/f748cd64161213adeef83d0cb16cb8ace1e62fa501033acdd9f9341fff57/onnxruntime-1.23.2-cp312-cp312-macosx_13_0_arm64.whl",
    expected_bytes: 17_195_929,
    sha256: "b8f029a6b98d3cf5be564d52802bb50a8489ab73409fa9db0bf583eabb7c2321",
}];

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[RuntimeWheelSpec {
    filename: "onnxruntime-1.23.2-cp312-cp312-macosx_13_0_x86_64.whl",
    url: "https://files.pythonhosted.org/packages/d1/fc/d6e10fa8a4842fd40529e387c11fb9594c0fd0f2411548e2fa9a0df5c6ef/onnxruntime-1.23.2-cp312-cp312-macosx_13_0_x86_64.whl",
    expected_bytes: 19_157_705,
    sha256: "218295a8acae83905f6f1aed8cacb8e3eb3bd7513a13fe4ba3b2664a19fc4a6b",
}];

#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64")
)))]
const CPU_WHEELS: &[RuntimeWheelSpec] = &[];

#[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
const TRT_RTX_WHEELS: &[RuntimeWheelSpec] = &[];

#[cfg(not(any(
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64")
)))]
const CUDA_WHEELS: &[RuntimeWheelSpec] = &[];

pub fn has_wheels_for_platform(os: &str, arch: &str, backend: ExecutionBackend) -> bool {
    match backend {
        ExecutionBackend::TensorRtRtx => os == "windows" && arch == "x86_64",
        ExecutionBackend::Cuda => (os == "windows" || os == "linux") && arch == "x86_64",
        ExecutionBackend::Cpu => {
            (os == "windows" && arch == "x86_64")
                || (os == "linux" && matches!(arch, "x86_64" | "aarch64"))
                || (os == "macos" && matches!(arch, "aarch64" | "x86_64"))
        }
    }
}

pub fn has_wheels_for_backend(backend: ExecutionBackend) -> bool {
    has_wheels_for_platform(std::env::consts::OS, std::env::consts::ARCH, backend)
}

pub fn runtime_wheels_for_backend(backend: ExecutionBackend) -> &'static [RuntimeWheelSpec] {
    match backend {
        ExecutionBackend::TensorRtRtx => TRT_RTX_WHEELS,
        ExecutionBackend::Cuda => CUDA_WHEELS,
        ExecutionBackend::Cpu => CPU_WHEELS,
    }
}

/// Root persistent Sotto application data directory (`%APPDATA%\Sotto` / `~/.config/Sotto`).
pub fn sotto_data_root() -> PathBuf {
    crate::config::AppConfig::config_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(".sotto"))
}

pub fn runtime_dir(backend: ExecutionBackend) -> PathBuf {
    sotto_data_root().join("runtime").join(backend.id())
}

pub fn shared_models_dir() -> PathBuf {
    sotto_data_root().join("models").join("_shared")
}

pub fn model_dir(model_id: &str, precision: PrecisionTier) -> PathBuf {
    sotto_data_root()
        .join("models")
        .join(model_id)
        .join(precision.id())
}

pub fn tensorrt_cache_dir(model_id: &str, precision: PrecisionTier) -> PathBuf {
    sotto_data_root()
        .join("trt_cache")
        .join(format!("{}_{}", model_id, precision.id()))
}

pub fn ort_library_filename() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "onnxruntime.dll"
    }
    #[cfg(target_os = "linux")]
    {
        "libonnxruntime.so"
    }
    #[cfg(target_os = "macos")]
    {
        "libonnxruntime.dylib"
    }
}

pub fn ort_library_path(backend: ExecutionBackend) -> PathBuf {
    runtime_dir(backend).join(ort_library_filename())
}

/// Resolves which downloaded runtime folder should serve `requested`.
/// Note that the TensorRT-RTX and CUDA ONNX Runtime builds also contain `CPUExecutionProvider`,
/// so if a GPU runtime was already downloaded in this Sotto installation, CPU variants reuse it
/// cleanly (matching `ort`'s single-library-per-process dynamic loader).
pub fn resolve_installed_runtime_backend(requested: ExecutionBackend) -> Option<ExecutionBackend> {
    if is_runtime_ready(requested) {
        return Some(requested);
    }
    if requested == ExecutionBackend::Cpu {
        if is_runtime_ready(ExecutionBackend::TensorRtRtx) {
            return Some(ExecutionBackend::TensorRtRtx);
        }
        if is_runtime_ready(ExecutionBackend::Cuda) {
            return Some(ExecutionBackend::Cuda);
        }
    }
    None
}

pub fn is_runtime_ready(backend: ExecutionBackend) -> bool {
    let wheels = runtime_wheels_for_backend(backend);
    if wheels.is_empty() {
        return false;
    }
    let dir = runtime_dir(backend);
    let marker = dir.join(".runtime_ready.version");
    let lib_ok = ort_library_path(backend).is_file();
    if !lib_ok {
        return false;
    }
    fs::read_to_string(marker)
        .map(|s| s.trim() == RUNTIME_MANIFEST_VERSION)
        .unwrap_or(false)
}

pub fn artifact_target_path(
    model: &LocalModelSpec,
    precision: PrecisionTier,
    artifact: &ModelArtifact,
) -> PathBuf {
    if artifact.shared_slot {
        shared_models_dir().join(artifact.filename)
    } else {
        model_dir(model.id, precision).join(artifact.filename)
    }
}

pub fn is_artifact_present_and_valid(path: &Path, artifact: &ModelArtifact) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() == 0 {
        return false;
    }
    // LFS binary weights have deterministic exact sizes; tiny text metadata may vary line endings slightly.
    if artifact.sha256.is_some() && meta.len() != artifact.expected_bytes {
        return false;
    }
    if artifact.filename.ends_with(".onnx") && meta.len() < 128 {
        return false;
    }
    if artifact.filename == "config.json" {
        let Ok(raw) = fs::read(path) else {
            return false;
        };
        if serde_json::from_slice::<serde_json::Value>(&raw).is_err() {
            return false;
        }
    }
    true
}

pub fn is_model_downloaded(model: &LocalModelSpec, precision: PrecisionTier) -> bool {
    let Some(spec) = crate::router::local_catalog::find_precision(model, precision) else {
        return false;
    };
    spec.artifacts
        .iter()
        .all(|a| is_artifact_present_and_valid(&artifact_target_path(model, precision, a), a))
}

pub fn is_model_and_runtime_ready(
    model: &LocalModelSpec,
    precision: PrecisionTier,
    backend: ExecutionBackend,
) -> bool {
    resolve_installed_runtime_backend(backend).is_some() && is_model_downloaded(model, precision)
}

pub fn delete_model_weights(model_id: &str, precision: PrecisionTier) -> Result<(), String> {
    let dir = model_dir(model_id, precision);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("Failed to remove {:?}: {}", dir, e))?;
    }
    // Remove empty parent `models/<model_id>` directory when last precision is deleted.
    if let Some(parent) = dir.parent() {
        if parent.exists()
            && fs::read_dir(parent)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
        {
            let _ = fs::remove_dir(parent);
        }
    }
    let cache = tensorrt_cache_dir(model_id, precision);
    if cache.exists() {
        let _ = fs::remove_dir_all(&cache);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalStorageEstimate {
    /// Bytes still needing network transfer (missing runtime wheels + missing model artifacts).
    pub remaining_download_bytes: u64,
    /// Full installed footprint on disk (weights + shared assets + extracted runtime + TRT cache).
    pub total_disk_footprint_bytes: u64,
    /// Additional free disk space needed from the current state to complete setup and warmup.
    pub additional_disk_required_bytes: u64,
}

fn part_path_for(dest: &Path) -> PathBuf {
    dest.with_extension(format!(
        "{}.part",
        dest.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ))
}

fn existing_part_len_clamped(dest: &Path, expected_bytes: u64) -> u64 {
    let part = part_path_for(dest);
    let Ok(meta) = fs::metadata(&part) else {
        return 0;
    };
    if expected_bytes > 0 && meta.len() > expected_bytes {
        0
    } else {
        meta.len()
    }
}

pub fn runtime_download_bytes_for(os: &str, arch: &str, backend: ExecutionBackend) -> u64 {
    if os == std::env::consts::OS && arch == std::env::consts::ARCH {
        return runtime_wheels_for_backend(backend)
            .iter()
            .map(|w| w.expected_bytes)
            .sum();
    }
    if !has_wheels_for_platform(os, arch, backend) {
        return 0;
    }
    match backend {
        ExecutionBackend::TensorRtRtx => 89_000_000,
        ExecutionBackend::Cuda => 1_975_000_000,
        ExecutionBackend::Cpu => 18_000_000,
    }
}

pub fn estimated_runtime_extracted_bytes_for(os: &str, arch: &str, backend: ExecutionBackend) -> u64 {
    let dl = runtime_download_bytes_for(os, arch, backend);
    match backend {
        ExecutionBackend::TensorRtRtx => dl.saturating_mul(21) / 10,
        ExecutionBackend::Cuda => dl.saturating_mul(18) / 10,
        ExecutionBackend::Cpu => dl.saturating_mul(20) / 10,
    }
}

pub fn estimated_trt_cache_bytes(precision: &PrecisionSpec, backend: ExecutionBackend) -> u64 {
    if backend != ExecutionBackend::TensorRtRtx {
        return 0;
    }
    let encoder_bytes: u64 = precision
        .artifacts
        .iter()
        .filter(|a| !a.shared_slot && a.filename.contains("encoder"))
        .map(|a| a.expected_bytes)
        .sum();
    // Precompiled TensorRT-RTX EPContext engine closely tracks ~1.05x encoder weights.
    encoder_bytes.saturating_mul(11) / 10
}

fn is_trt_cache_present(model_id: &str, precision: PrecisionTier) -> bool {
    tensorrt_cache_dir(model_id, precision)
        .join("ep_ctx")
        .join("encoder_ep_ctx.onnx")
        .is_file()
}

/// Computes remaining download bytes, total installed disk footprint, and additional
/// free space required right now for `model` + `precision` on `requested_backend`.
pub fn estimate_local_storage(
    model: &LocalModelSpec,
    precision: &PrecisionSpec,
    requested_backend: ExecutionBackend,
) -> LocalStorageEstimate {
    let target_backend = resolve_installed_runtime_backend(requested_backend).unwrap_or(requested_backend);
    let runtime_missing = !is_runtime_ready(target_backend);
    let runtime_dl = if runtime_missing {
        runtime_download_bytes_for(std::env::consts::OS, std::env::consts::ARCH, target_backend)
    } else {
        0
    };
    let runtime_extracted_full = estimated_runtime_extracted_bytes_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        target_backend,
    );
    let max_wheel_dl = if runtime_missing {
        runtime_wheels_for_backend(target_backend)
            .iter()
            .map(|w| w.expected_bytes)
            .max()
            .unwrap_or(0)
    } else {
        0
    };

    let mut missing_artifact_dl: u64 = 0;
    let mut missing_artifact_disk: u64 = 0;
    let mut full_artifacts_bytes: u64 = 0;
    for a in precision.artifacts {
        full_artifacts_bytes = full_artifacts_bytes.saturating_add(a.expected_bytes);
        let target = artifact_target_path(model, precision.precision, a);
        if !is_artifact_present_and_valid(&target, a) {
            missing_artifact_dl = missing_artifact_dl.saturating_add(a.expected_bytes);
            let already_part = existing_part_len_clamped(&target, a.expected_bytes);
            missing_artifact_disk = missing_artifact_disk
                .saturating_add(a.expected_bytes.saturating_sub(already_part));
        }
    }

    let trt_cache_full = estimated_trt_cache_bytes(precision, target_backend);
    let trt_cache_missing = if target_backend == ExecutionBackend::TensorRtRtx
        && !is_trt_cache_present(model.id, precision.precision)
    {
        trt_cache_full
    } else {
        0
    };

    let remaining_download_bytes = runtime_dl.saturating_add(missing_artifact_dl);
    let total_disk_footprint_bytes = full_artifacts_bytes
        .saturating_add(runtime_extracted_full)
        .saturating_add(trt_cache_full);

    let additional_runtime_disk = if runtime_missing {
        runtime_extracted_full.saturating_add(max_wheel_dl)
    } else {
        0
    };
    let raw_needed = additional_runtime_disk
        .saturating_add(missing_artifact_disk)
        .saturating_add(trt_cache_missing);
    let additional_disk_required_bytes = if raw_needed > 0 {
        raw_needed.saturating_add(DISK_HEADROOM_BYTES)
    } else {
        0
    };

    LocalStorageEstimate {
        remaining_download_bytes,
        total_disk_footprint_bytes,
        additional_disk_required_bytes,
    }
}

pub fn format_bytes_human(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GB", bytes as f64 / 1_073_741_824.0)
    } else {
        format!("{} MB", bytes.saturating_add(524_288) / 1_048_576)
    }
}

fn existing_ancestor_for_disk_query(path: &Path) -> PathBuf {
    for anc in path.ancestors() {
        if !anc.as_os_str().is_empty() && anc.exists() {
            return anc.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Returns free disk space in bytes available to the caller for the volume containing `path`.
pub fn available_disk_bytes_for_path(path: &Path) -> Option<u64> {
    let query_dir = existing_ancestor_for_disk_query(path);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = query_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            return Some(free_avail);
        }
        None
    }
    #[cfg(unix)]
    {
        let out = std::process::Command::new("df")
            .arg("-kP")
            .arg("--")
            .arg(&query_dir)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let data_line = stdout.lines().nth(1)?;
        let avail_kb: u64 = data_line.split_whitespace().nth(3)?.parse().ok()?;
        Some(avail_kb.saturating_mul(1024))
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = query_dir;
        None
    }
}

fn validate_disk_space(
    target_dir: &Path,
    available_bytes: Option<u64>,
    required_bytes: u64,
) -> Result<(), String> {
    if required_bytes == 0 {
        return Ok(());
    }
    if let Some(avail) = available_bytes {
        if avail < required_bytes {
            return Err(format!(
                "Insufficient free disk space in {:?}: need ~{} (weights + runtime + engine cache), only {} available.",
                target_dir,
                format_bytes_human(required_bytes),
                format_bytes_human(avail),
            ));
        }
    }
    Ok(())
}

/// Pre-flight check verifying enough free disk space exists before starting large downloads.
pub fn check_free_disk_space(target_dir: &Path, required_bytes: u64) -> Result<(), String> {
    if required_bytes == 0 {
        return Ok(());
    }
    let avail = available_disk_bytes_for_path(target_dir);
    validate_disk_space(target_dir, avail, required_bytes)
}

/// Downloads required runtime wheels (if not cached) and missing/corrupt model files,
/// reporting monotonic progress in `0..=90%` (leaving `90..=100%` for engine initialization + warmup)
/// and recording per-step RAM / CPU / GPU telemetry into `events.jsonl`.
pub async fn download_runtime_and_model(
    model: &LocalModelSpec,
    precision: &PrecisionSpec,
    backend: ExecutionBackend,
    cancel: Arc<AtomicBool>,
    progress: SetupProgressCallback,
) -> Result<ExecutionBackend, String> {
    let mut trace = crate::telemetry::StepTrace::start(
        "download_preflight",
        Some(serde_json::json!({
            "model": model.id,
            "precision": precision.precision.id(),
            "requested_backend": backend.short_label(),
        })),
    );
    // Reuse GPU runtime for CPU tier if GPU runtime is already installed, OR use exact backend if missing.
    let target_backend = resolve_installed_runtime_backend(backend).unwrap_or(backend);
    let runtime_missing = !is_runtime_ready(target_backend);
    let wheels = if runtime_missing {
        runtime_wheels_for_backend(target_backend)
    } else {
        &[][..]
    };

    if runtime_missing && wheels.is_empty() {
        return Err(format!(
            "No prebuilt {} runtime wheels for {} {}",
            backend.short_label(),
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }

    let missing_artifacts: Vec<&ModelArtifact> = precision
        .artifacts
        .iter()
        .filter(|a| !is_artifact_present_and_valid(&artifact_target_path(model, precision.precision, a), a))
        .collect();

    let total_bytes: u64 = wheels.iter().map(|w| w.expected_bytes).sum::<u64>()
        + missing_artifacts.iter().map(|a| a.expected_bytes).sum::<u64>();

    let storage_est = estimate_local_storage(model, precision, backend);
    check_free_disk_space(&sotto_data_root(), storage_est.additional_disk_required_bytes)?;

    if total_bytes == 0 {
        trace.mark_and_emit(
            "local_setup_step",
            "download_cached",
            Some(serde_json::json!({
                "model": model.id,
                "precision": precision.precision.id(),
                "backend": target_backend.short_label(),
                "total_bytes": 0,
            })),
        );
        progress(LocalSetupProgress {
            percent: 90,
            stage: "Weights verified. Initializing inference engine...".to_string(),
            bytes_downloaded: 0,
            bytes_total: 0,
            bytes_per_sec: 0.0,
            eta_seconds: None,
        });
        return Ok(target_backend);
    }

    trace.mark_and_emit(
        "local_setup_step",
        "download_plan_ready",
        Some(serde_json::json!({
            "model": model.id,
            "precision": precision.precision.id(),
            "backend": target_backend.short_label(),
            "wheels_to_fetch": wheels.len(),
            "artifacts_to_fetch": missing_artifacts.len(),
            "total_bytes": total_bytes,
        })),
    );

    let mut downloaded_so_far: u64 = 0;
    let client = shared_http_client()?;

    // 1. Runtime wheels (if not already present on machine)
    if runtime_missing {
        let rt_dir = runtime_dir(target_backend);
        fs::create_dir_all(&rt_dir)
            .map_err(|e| format!("Failed creating runtime dir {:?}: {}", rt_dir, e))?;

        let wheel_staging = rt_dir.join("_wheels");
        fs::create_dir_all(&wheel_staging)
            .map_err(|e| format!("Failed creating runtime staging dir: {}", e))?;

        for wheel in wheels {
            if cancel.load(Ordering::Relaxed) {
                return Err("Download cancelled".to_string());
            }
            let whl_path = wheel_staging.join(wheel.filename);
            let need_fetch = !file_matches_sha256(&whl_path, wheel.expected_bytes, wheel.sha256);
            if need_fetch {
                trace.mark_and_emit(
                    "local_setup_step",
                    "runtime_wheel_download_start",
                    Some(serde_json::json!({
                        "file": wheel.filename,
                        "expected_bytes": wheel.expected_bytes,
                    })),
                );
                let stage_label = format!(
                    "Downloading {} runtime ({})...",
                    target_backend.short_label(),
                    wheel.filename.split('-').next().unwrap_or("runtime")
                );
                download_file_verified(
                    client,
                    wheel.url,
                    &whl_path,
                    wheel.expected_bytes,
                    Some(wheel.sha256),
                    downloaded_so_far,
                    total_bytes,
                    &stage_label,
                    &cancel,
                    &progress,
                )
                .await?;
                trace.mark_and_emit(
                    "local_setup_step",
                    "runtime_wheel_verified",
                    Some(serde_json::json!({
                        "file": wheel.filename,
                        "bytes": wheel.expected_bytes,
                    })),
                );
            }
            downloaded_so_far = downloaded_so_far.saturating_add(wheel.expected_bytes);

            progress(LocalSetupProgress {
                percent: scale_download_pct(downloaded_so_far, total_bytes),
                stage: format!("Extracting {} libraries...", target_backend.short_label()),
                bytes_downloaded: downloaded_so_far,
                bytes_total: total_bytes,
                bytes_per_sec: 0.0,
                eta_seconds: None,
            });

            extract_wheel_libraries(&whl_path, &rt_dir)?;
            let _ = fs::remove_file(&whl_path);
            trace.mark_and_emit(
                "local_setup_step",
                "runtime_wheel_extracted",
                Some(serde_json::json!({ "file": wheel.filename })),
            );
        }

        let _ = fs::remove_dir_all(&wheel_staging);
        if !ort_library_path(target_backend).is_file() {
            return Err(format!(
                "Extracted runtime in {:?} is missing {}",
                rt_dir,
                ort_library_filename()
            ));
        }
        fs::write(rt_dir.join(".runtime_ready.version"), RUNTIME_MANIFEST_VERSION)
            .map_err(|e| format!("Failed writing runtime marker: {}", e))?;
        trace.mark_and_emit(
            "local_setup_step",
            "runtime_ready",
            Some(serde_json::json!({ "backend": target_backend.short_label() })),
        );
    }

    // 2. Model weights & tokenizer / preprocessor
    let target_model_dir = model_dir(model.id, precision.precision);
    fs::create_dir_all(&target_model_dir)
        .map_err(|e| format!("Failed creating model dir {:?}: {}", target_model_dir, e))?;
    fs::create_dir_all(shared_models_dir())
        .map_err(|e| format!("Failed creating shared dir: {}", e))?;

    for artifact in missing_artifacts {
        if cancel.load(Ordering::Relaxed) {
            return Err("Download cancelled".to_string());
        }
        trace.mark_and_emit(
            "local_setup_step",
            "artifact_download_start",
            Some(serde_json::json!({
                "file": artifact.filename,
                "expected_bytes": artifact.expected_bytes,
            })),
        );
        let dst = artifact_target_path(model, precision.precision, artifact);
        let stage_label = format!(
            "Downloading {} {} ({})...",
            model.display_name,
            precision.precision.label(),
            artifact.filename
        );
        download_file_verified(
            client,
            artifact.url,
            &dst,
            artifact.expected_bytes,
            artifact.sha256,
            downloaded_so_far,
            total_bytes,
            &stage_label,
            &cancel,
            &progress,
        )
        .await?;
        downloaded_so_far = downloaded_so_far.saturating_add(artifact.expected_bytes);
        trace.mark_and_emit(
            "local_setup_step",
            "artifact_verified",
            Some(serde_json::json!({
                "file": artifact.filename,
                "bytes": artifact.expected_bytes,
                "downloaded_so_far": downloaded_so_far,
                "total_bytes": total_bytes,
            })),
        );
    }

    trace.mark_and_emit(
        "local_setup_step",
        "download_phase_complete",
        Some(serde_json::json!({
            "model": model.id,
            "precision": precision.precision.id(),
            "total_bytes": total_bytes,
        })),
    );

    progress(LocalSetupProgress {
        percent: 90,
        stage: "Download verified. Configuring engine & running warmup...".to_string(),
        bytes_downloaded: total_bytes,
        bytes_total: total_bytes,
        bytes_per_sec: 0.0,
        eta_seconds: None,
    });

    Ok(target_backend)
}

fn scale_download_pct(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 90;
    }
    ((done.saturating_mul(90)) / total).min(90) as u8
}

fn hash_file_contents(path: &Path) -> std::io::Result<(u64, Sha256)> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut len: u64 = 0;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len = len.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    Ok((len, hasher))
}

fn content_range_starts_at(headers: &reqwest::header::HeaderMap, expected_start: u64) -> bool {
    let Some(val) = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(rest) = val.trim().strip_prefix("bytes ") else {
        return false;
    };
    let Some((start_str, _)) = rest.split_once('-') else {
        return false;
    };
    start_str.trim().parse::<u64>().ok() == Some(expected_start)
}

fn verify_and_promote_part(
    part_path: &Path,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: Option<&str>,
    written: u64,
    hasher: Sha256,
) -> Result<(), String> {
    if written == 0 {
        let _ = fs::remove_file(part_path);
        return Err("Downloaded empty file".to_string());
    }
    if let Some(expected_hash) = expected_sha256 {
        if expected_bytes > 0 && written != expected_bytes {
            let _ = fs::remove_file(part_path);
            return Err(format!(
                "Size mismatch for {}: expected {} bytes, got {}",
                dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                expected_bytes,
                written
            ));
        }
        let actual_hash = format_hex_lower(&hasher.finalize());
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            let _ = fs::remove_file(part_path);
            return Err(format!(
                "SHA-256 verification failed for {}: expected {}, got {}",
                dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                expected_hash,
                actual_hash
            ));
        }
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(part_path, dest)
        .map_err(|e| format!("Failed promoting {:?} -> {:?}: {}", part_path, dest, e))
}

#[allow(clippy::too_many_arguments)]
async fn download_file_verified(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: Option<&str>,
    base_done: u64,
    total_bytes: u64,
    stage: &str,
    cancel: &AtomicBool,
    progress: &SetupProgressCallback,
) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {:?}: {}", parent, e))?;
    }
    let part_path = part_path_for(dest);

    // Fast path: if a complete `.part` already exists from an interrupted run,
    // verify and promote it without touching the network.
    if let Ok(meta) = fs::metadata(&part_path) {
        if expected_bytes > 0 && meta.len() > expected_bytes {
            let _ = fs::remove_file(&part_path);
        } else if expected_bytes > 0 && meta.len() == expected_bytes {
            if let Some(expected_hash) = expected_sha256 {
                if let Ok((len, hasher)) = hash_file_contents(&part_path) {
                    if verify_and_promote_part(&part_path, dest, expected_bytes, Some(expected_hash), len, hasher).is_ok() {
                        let done = base_done.saturating_add(len).min(total_bytes);
                        progress(LocalSetupProgress {
                            percent: scale_download_pct(done, total_bytes),
                            stage: stage.to_string(),
                            bytes_downloaded: done,
                            bytes_total: total_bytes,
                            bytes_per_sec: 0.0,
                            eta_seconds: None,
                        });
                        return Ok(());
                    }
                }
            }
        }
    }

    let mut cached_hash: Option<(u64, Sha256)> = None;
    let mut last_err = String::new();

    for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Err("Download cancelled".to_string());
        }

        let mut resume_from = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if expected_bytes > 0 && resume_from > expected_bytes {
            let _ = fs::remove_file(&part_path);
            cached_hash = None;
            resume_from = 0;
        }

        let mut req = client.get(url);
        if resume_from > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={}-", resume_from));
        }

        let resp = match tokio::time::timeout(DOWNLOAD_CONNECT_HEADER_TIMEOUT, req.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                last_err = format!("Network error fetching {}: {}", url, e);
                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(last_err);
            }
            Err(_) => {
                last_err = format!("Timed out waiting for headers from {}", url);
                if attempt < DOWNLOAD_MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && resume_from > 0 {
            let _ = fs::remove_file(&part_path);
            cached_hash = None;
            last_err = format!("HTTP 416 restarting {}", url);
            if attempt < DOWNLOAD_MAX_ATTEMPTS {
                continue;
            }
            return Err(last_err);
        }

        if !status.is_success() {
            let msg = format!("HTTP {} fetching {}", status, url);
            let retryable = status.is_server_error()
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::REQUEST_TIMEOUT;
            if retryable && attempt < DOWNLOAD_MAX_ATTEMPTS {
                last_err = msg;
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                continue;
            }
            return Err(msg);
        }

        let can_resume = resume_from > 0
            && status == reqwest::StatusCode::PARTIAL_CONTENT
            && content_range_starts_at(resp.headers(), resume_from);

        let (mut file, mut hasher, mut written) = if can_resume {
            let h = if expected_sha256.is_some() {
                if let Some((cached_len, ref cached_h)) = cached_hash {
                    if cached_len == resume_from {
                        cached_h.clone()
                    } else {
                        let (_, fresh_h) = hash_file_contents(&part_path)
                            .map_err(|e| format!("Failed hashing partial {:?}: {}", part_path, e))?;
                        fresh_h
                    }
                } else {
                    let (_, fresh_h) = hash_file_contents(&part_path)
                        .map_err(|e| format!("Failed hashing partial {:?}: {}", part_path, e))?;
                    fresh_h
                }
            } else {
                Sha256::new()
            };
            let f = OpenOptions::new()
                .append(true)
                .open(&part_path)
                .map_err(|e| format!("Failed opening partial file {:?}: {}", part_path, e))?;
            let current_done = base_done.saturating_add(resume_from).min(total_bytes);
            progress(LocalSetupProgress {
                percent: scale_download_pct(current_done, total_bytes),
                stage: format!("{} (Resuming)", stage),
                bytes_downloaded: current_done,
                bytes_total: total_bytes,
                bytes_per_sec: 0.0,
                eta_seconds: None,
            });
            (f, h, resume_from)
        } else {
            let f = File::create(&part_path)
                .map_err(|e| format!("Failed creating staging file {:?}: {}", part_path, e))?;
            (f, Sha256::new(), 0)
        };

        let mut last_report = Instant::now();
        let mut speed_window_start = Instant::now();
        let mut speed_window_bytes: u64 = 0;
        let mut smoothed_bps: f64 = 0.0;
        let mut resp = resp;
        let mut stream_err: Option<String> = None;

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = file.flush();
                return Err("Download cancelled".to_string());
            }
            match tokio::time::timeout(DOWNLOAD_CHUNK_IDLE_TIMEOUT, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    let chunk_len = chunk.len() as u64;
                    let next_written = written.saturating_add(chunk_len);
                    if expected_bytes > 0 && next_written > expected_bytes {
                        drop(file);
                        let _ = fs::remove_file(&part_path);
                        return Err(format!(
                            "Size mismatch for {}: stream exceeded expected {} bytes",
                            dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                            expected_bytes
                        ));
                    }
                    file.write_all(&chunk)
                        .map_err(|e| format!("Disk write error on {:?}: {}", part_path, e))?;
                    if expected_sha256.is_some() {
                        hasher.update(&chunk);
                    }
                    written = next_written;
                    speed_window_bytes = speed_window_bytes.saturating_add(chunk_len);

                    if last_report.elapsed() >= Duration::from_millis(120) {
                        let dt = speed_window_start.elapsed().as_secs_f64();
                        if dt >= 0.25 {
                            let inst_bps = (speed_window_bytes as f64) / dt;
                            smoothed_bps = if smoothed_bps <= 0.0 {
                                inst_bps
                            } else {
                                smoothed_bps * 0.65 + inst_bps * 0.35
                            };
                            speed_window_start = Instant::now();
                            speed_window_bytes = 0;
                        }
                        let current_done = base_done.saturating_add(written).min(total_bytes);
                        let eta_seconds = if smoothed_bps > 1024.0 && total_bytes > current_done {
                            Some(((total_bytes - current_done) as f64 / smoothed_bps).ceil() as u64)
                        } else {
                            None
                        };
                        progress(LocalSetupProgress {
                            percent: scale_download_pct(current_done, total_bytes),
                            stage: stage.to_string(),
                            bytes_downloaded: current_done,
                            bytes_total: total_bytes,
                            bytes_per_sec: smoothed_bps,
                            eta_seconds,
                        });
                        last_report = Instant::now();
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    stream_err = Some(format!("Stream error reading {}: {}", url, e));
                    break;
                }
                Err(_) => {
                    stream_err = Some(format!(
                        "Stream stalled (no data for {}s) reading {}",
                        DOWNLOAD_CHUNK_IDLE_TIMEOUT.as_secs(),
                        url
                    ));
                    break;
                }
            }
        }

        file.flush()
            .map_err(|e| format!("Disk flush error on {:?}: {}", part_path, e))?;
        drop(file);

        if let Some(err) = stream_err {
            if cancel.load(Ordering::Relaxed) {
                return Err("Download cancelled".to_string());
            }
            cached_hash = Some((written, hasher));
            last_err = err;
            if attempt < DOWNLOAD_MAX_ATTEMPTS {
                eprintln!(
                    "[Local Download] {} — resuming from {} bytes (attempt {}/{})",
                    last_err, written, attempt + 1, DOWNLOAD_MAX_ATTEMPTS
                );
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                continue;
            }
            return Err(last_err);
        }

        verify_and_promote_part(&part_path, dest, expected_bytes, expected_sha256, written, hasher)?;
        let final_done = base_done.saturating_add(written).min(total_bytes);
        progress(LocalSetupProgress {
            percent: scale_download_pct(final_done, total_bytes),
            stage: stage.to_string(),
            bytes_downloaded: final_done,
            bytes_total: total_bytes,
            bytes_per_sec: smoothed_bps,
            eta_seconds: None,
        });
        return Ok(());
    }

    Err(if last_err.is_empty() {
        format!("Download failed for {}", url)
    } else {
        last_err
    })
}

fn file_matches_sha256(path: &Path, expected_bytes: u64, expected_sha256: &str) -> bool {
    let Ok((len, hasher)) = hash_file_contents(path) else {
        return false;
    };
    len == expected_bytes
        && format_hex_lower(&hasher.finalize()).eq_ignore_ascii_case(expected_sha256)
}

fn format_hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn is_extractable_shared_lib(zip_entry_name: &str) -> bool {
    let lower = zip_entry_name.to_ascii_lowercase();
    let fname = Path::new(&lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if fname.is_empty() || fname.contains("pybind11") || fname.ends_with(".pyd") {
        return false;
    }
    if fname.ends_with(".dll") || fname.ends_with(".dylib") || fname.ends_with(".so") {
        return true;
    }
    // Versioned Linux ELF shared objects (e.g. libonnxruntime.so.1.23.2, libcudart.so.12, libcudnn_ops.so.9)
    if let Some(pos) = fname.find(".so.") {
        let suffix = &fname[pos + 4..];
        return !suffix.is_empty()
            && suffix.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    }
    false
}

fn extract_wheel_libraries(wheel_path: &Path, out_dir: &Path) -> Result<(), String> {
    let file = File::open(wheel_path)
        .map_err(|e| format!("Failed opening wheel {:?}: {}", wheel_path, e))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("Invalid wheel zip {:?}: {}", wheel_path, e))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Zip entry read error: {}", e))?;
        if !entry.is_file() {
            continue;
        }
        let Ok(name_cow) = entry.name() else {
            continue;
        };
        let name = name_cow.into_owned();
        if !is_extractable_shared_lib(&name) {
            continue;
        }
        let Some(fname) = Path::new(&name).file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let out_path = out_dir.join(fname);
        let mut out_file = File::create(&out_path)
            .map_err(|e| format!("Failed writing runtime library {:?}: {}", out_path, e))?;
        std::io::copy(&mut entry, &mut out_file)
            .map_err(|e| format!("Failed extracting {}: {}", fname, e))?;
        out_file
            .flush()
            .map_err(|e| format!("Flush error on {}: {}", fname, e))?;
        drop(out_file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
        }

        // Provide unversioned libonnxruntime.so / libonnxruntime.dylib alias when wheel stores versioned filename.
        #[cfg(target_os = "linux")]
        if fname.starts_with("libonnxruntime.so.") {
            let alias = out_dir.join("libonnxruntime.so");
            if !alias.exists() {
                let _ = fs::copy(&out_path, &alias);
            }
        }
        #[cfg(target_os = "macos")]
        if fname.starts_with("libonnxruntime.") && fname.ends_with(".dylib") && fname != "libonnxruntime.dylib" {
            let alias = out_dir.join("libonnxruntime.dylib");
            if !alias.exists() {
                let _ = fs::copy(&out_path, &alias);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extractable_shared_lib_filter() {
        assert!(is_extractable_shared_lib("onnxruntime/capi/onnxruntime.dll"));
        assert!(is_extractable_shared_lib("onnxruntime/capi/tensorrt_rtx_1_2.dll"));
        assert!(is_extractable_shared_lib("onnxruntime/capi/libonnxruntime.so.1.23.2"));
        assert!(is_extractable_shared_lib("nvidia/cuda_runtime/lib/libcudart.so.12"));
        assert!(is_extractable_shared_lib("onnxruntime/capi/libonnxruntime.1.23.2.dylib"));
        assert!(!is_extractable_shared_lib("onnxruntime/capi/onnxruntime_pybind11_state.pyd"));
        assert!(!is_extractable_shared_lib("onnxruntime/capi/onnxruntime_pybind11_state.cpython-312-x86_64-linux-gnu.so"));
        assert!(!is_extractable_shared_lib("onnxruntime/capi/version_info.py"));
    }

    #[test]
    fn test_scale_download_pct_bounds() {
        assert_eq!(scale_download_pct(0, 1000), 0);
        assert_eq!(scale_download_pct(500, 1000), 45);
        assert_eq!(scale_download_pct(1000, 1000), 90);
        assert_eq!(scale_download_pct(1500, 1000), 90);
        assert_eq!(scale_download_pct(0, 0), 90);
    }

    #[test]
    fn test_free_disk_space_check_and_validation() {
        let tmp = std::env::temp_dir();
        let avail = available_disk_bytes_for_path(&tmp);
        #[cfg(target_os = "windows")]
        assert!(avail.unwrap_or(0) > 0, "Windows GetDiskFreeSpaceExW should report free space");

        assert!(validate_disk_space(&tmp, Some(2_000_000_000), 1_000_000_000).is_ok());
        let err = validate_disk_space(&tmp, Some(500_000_000), 3_000_000_000).unwrap_err();
        assert!(err.contains("Insufficient free disk space"));
        assert!(validate_disk_space(&tmp, None, 3_000_000_000).is_ok());
    }

    #[test]
    fn test_download_resume_range_and_sha256() {
        use std::net::TcpListener;

        let payload: Vec<u8> = (0..131_072u32).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let mut expected_hasher = Sha256::new();
        expected_hasher.update(&payload);
        let expected_sha = format_hex_lower(&expected_hasher.finalize());
        let total = payload.len();
        let split = 48_000usize;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let payload_srv = payload.clone();
        let seen_range = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_range_srv = Arc::clone(&seen_range);

        let server = std::thread::spawn(move || {
            for req_idx in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]).to_string();

                if req_idx == 0 {
                    // Send partial body under Content-Length so client sees truncated stream.
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        total
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&payload_srv[..split]);
                    let _ = stream.flush();
                } else {
                    for line in req_str.lines() {
                        if line.to_ascii_lowercase().starts_with("range:") {
                            *seen_range_srv.lock().unwrap() = Some(line.trim().to_string());
                        }
                    }
                    let rem = total - split;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        split,
                        total - 1,
                        total,
                        rem
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&payload_srv[split..]);
                    let _ = stream.flush();
                }
            }
        });

        let test_dir = std::env::temp_dir().join(format!("sotto_dl_resume_{}", std::process::id()));
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();
        let dest = test_dir.join("weights.bin");

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");
        let rt = crate::router::shared_runtime().expect("shared runtime");
        let cancel = Arc::new(AtomicBool::new(false));
        let progress: SetupProgressCallback = Arc::new(|_| {});
        let url = format!("http://{}/weights.bin", addr);

        let res = rt.block_on(download_file_verified(
            &client,
            &url,
            &dest,
            total as u64,
            Some(&expected_sha),
            0,
            total as u64,
            "Testing resume",
            &cancel,
            &progress,
        ));
        server.join().expect("server thread");

        assert!(res.is_ok(), "resumed download should succeed: {:?}", res);
        let range_hdr = seen_range.lock().unwrap().clone().unwrap_or_default();
        assert!(
            range_hdr.to_ascii_lowercase().contains(&format!("bytes={}-", split)),
            "expected Range header from offset {}, got {:?}",
            split,
            range_hdr
        );
        assert!(dest.is_file());
        assert!(!part_path_for(&dest).exists(), "promoted .part should be moved");
        assert!(file_matches_sha256(&dest, total as u64, &expected_sha));

        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_download_cancel_preserves_part_file() {
        let test_dir = std::env::temp_dir().join(format!("sotto_dl_cancel_{}", std::process::id()));
        let _ = fs::remove_dir_all(&test_dir);
        fs::create_dir_all(&test_dir).unwrap();
        let dest = test_dir.join("model.onnx");
        let part = part_path_for(&dest);
        fs::write(&part, b"partial-bytes-to-keep").unwrap();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let rt = crate::router::shared_runtime().unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let progress: SetupProgressCallback = Arc::new(|_| {});

        let err = rt
            .block_on(download_file_verified(
                &client,
                "http://127.0.0.1:9/unused",
                &dest,
                100,
                None,
                0,
                100,
                "Cancelled test",
                &cancel,
                &progress,
            ))
            .unwrap_err();
        assert!(err.contains("cancelled"));
        assert!(part.is_file(), "cancel must preserve .part for HTTP Range resume");
        let _ = fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_speed_eta_and_dir_size_helpers() {
        assert_eq!(format_speed_bps(0.0), "");
        assert_eq!(format_speed_bps(512_000.0), "500 KB/s");
        assert_eq!(format_speed_bps(18.4 * 1_048_576.0), "18.4 MB/s");
        assert_eq!(format_eta_compact(45), "45s");
        assert_eq!(format_eta_compact(72), "1m 12s");
        assert_eq!(format_eta_compact(3720), "1h 2m");

        let dir = std::env::temp_dir().join(format!("sotto_dirsz_{}", std::process::id()));
        let sub = dir.join("onnx");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.join("a.bin"), vec![0u8; 100]).unwrap();
        fs::write(sub.join("b.bin"), vec![0u8; 250]).unwrap();
        assert_eq!(dir_size_bytes(&dir), 350);
        let _ = fs::remove_dir_all(&dir);
    }
}
