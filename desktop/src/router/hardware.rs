// Copyright (c) 2026 Sotto
// Host silicon & memory capability detection for local ONNX / TensorRT-RTX / CUDA STT.

use crate::router::local_catalog::{ExecutionBackend, GpuDeviceInfo, HardwareProfile};
use std::ffi::{CStr, c_char, c_int, c_uint};
use std::sync::OnceLock;

static CACHED_HARDWARE: OnceLock<HardwareProfile> = OnceLock::new();

/// Returns cached host hardware profile (detects DXGI/NVML GPUs, VRAM, RAM, and CPU threads once).
pub fn detect_hardware_profile() -> &'static HardwareProfile {
    CACHED_HARDWARE.get_or_init(probe_hardware_profile_uncached)
}

/// Performs a live hardware probe without altering global cache (used in tests and telemetry).
pub fn probe_hardware_profile_uncached() -> HardwareProfile {
    let (system_ram_total_mb, system_ram_avail_mb) = detect_system_ram_mb();
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    let has_avx2 = detect_avx2();
    let mut gpus = detect_gpus();

    // Sort NVIDIA GPUs first, then RTX-capable, then highest dedicated VRAM.
    gpus.sort_by(|a, b| {
        b.is_nvidia
            .cmp(&a.is_nvidia)
            .then_with(|| b.is_rtx_tensorrt_capable.cmp(&a.is_rtx_tensorrt_capable))
            .then_with(|| b.vram_total_mb.cmp(&a.vram_total_mb))
    });

    let best_gpu = gpus.first().cloned();
    let preferred_backend = select_preferred_backend(best_gpu.as_ref());
    let capability_summary =
        format_capability_summary(best_gpu.as_ref(), system_ram_total_mb, cpu_threads, has_avx2, preferred_backend);

    HardwareProfile {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        system_ram_total_mb,
        system_ram_avail_mb,
        cpu_threads,
        has_avx2,
        gpus,
        best_gpu,
        preferred_backend,
        capability_summary,
    }
}

pub fn select_preferred_backend(best_gpu: Option<&GpuDeviceInfo>) -> ExecutionBackend {
    use crate::router::local_downloader::has_wheels_for_backend;
    if let Some(gpu) = best_gpu.filter(|g| g.is_nvidia) {
        if gpu.is_rtx_tensorrt_capable && has_wheels_for_backend(ExecutionBackend::TensorRtRtx) {
            return ExecutionBackend::TensorRtRtx;
        }
        if has_wheels_for_backend(ExecutionBackend::Cuda) {
            return ExecutionBackend::Cuda;
        }
    }
    ExecutionBackend::Cpu
}

/// Checks whether a GPU name/compute capability supports TensorRT-RTX (Turing RTX 20xx / SM 7.5+ RT-enabled).
pub fn is_nvidia_rtx_tensorrt_capable(name: &str, cc: Option<(u32, u32)>) -> bool {
    let upper = name.to_ascii_uppercase();
    let explicitly_rtx = upper.contains("RTX")
        || upper.contains("T4")
        || upper.contains("L4")
        || upper.contains("L40")
        || upper.contains("A10")
        || upper.contains("A40")
        || upper.contains("A100")
        || upper.contains("H100")
        || upper.contains("H200")
        || upper.contains("B200");

    if explicitly_rtx {
        return cc.map(|(maj, min)| maj > 7 || (maj == 7 && min >= 5)).unwrap_or(true);
    }
    // Non-RTX GTX cards (e.g. GTX 1060/1080 Pascal, GTX 1650/1660 without RTX branding) stay on CUDA/CPU.
    false
}

fn format_capability_summary(
    best_gpu: Option<&GpuDeviceInfo>,
    ram_total_mb: u64,
    cpu_threads: u32,
    has_avx2: bool,
    backend: ExecutionBackend,
) -> String {
    let ram_gb = ram_total_mb as f64 / 1024.0;
    if let Some(gpu) = best_gpu.filter(|g| g.is_nvidia) {
        let vram_gb = gpu.vram_total_mb as f64 / 1024.0;
        let short_name = gpu
            .name
            .strip_prefix("NVIDIA GeForce ")
            .or_else(|| gpu.name.strip_prefix("NVIDIA "))
            .unwrap_or(&gpu.name);
        return format!(
            "{} · {:.1} GB VRAM · {}",
            short_name,
            vram_gb,
            backend.short_label()
        );
    }

    if let Some(gpu) = best_gpu {
        let short_name = gpu.name.trim();
        return format!(
            "CPU ({} threads{}) · {:.0} GB RAM · Display GPU: {}",
            cpu_threads,
            if has_avx2 { ", AVX2" } else { "" },
            ram_gb,
            short_name
        );
    }

    format!(
        "CPU ({} threads{}) · {:.1} GB RAM · ONNX CPU",
        cpu_threads,
        if has_avx2 { ", AVX2" } else { "" },
        ram_gb
    )
}

fn detect_avx2() -> bool {
    #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
    {
        std::is_x86_feature_detected!("avx2")
    }
    #[cfg(target_arch = "aarch64")]
    {
        true
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
fn detect_system_ram_mb() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut st: MEMORYSTATUSEX = std::mem::zeroed();
        st.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut st) != 0 {
            return (
                st.ullTotalPhys / (1024 * 1024),
                st.ullAvailPhys / (1024 * 1024),
            );
        }
    }
    (8_192, 4_096)
}

#[cfg(target_os = "linux")]
fn detect_system_ram_mb() -> (u64, u64) {
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
        if total_kb > 0 {
            return (total_kb / 1024, (avail_kb / 1024).max(total_kb / 2048));
        }
    }
    (8_192, 4_096)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn detect_system_ram_mb() -> (u64, u64) {
    if let Ok(out) = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
    {
        if out.status.success() {
            if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                let total_mb = bytes / (1024 * 1024);
                return (total_mb, total_mb / 2);
            }
        }
    }
    (8_192, 4_096)
}

#[cfg(target_os = "windows")]
fn detect_gpus() -> Vec<GpuDeviceInfo> {
    let mut gpus = probe_nvml_gpus();
    let dxgi = probe_dxgi_gpus();

    for d in dxgi {
        let exists = gpus.iter().any(|g| {
            g.vendor_id == d.vendor_id
                && (g.name.eq_ignore_ascii_case(&d.name)
                    || (g.is_nvidia && d.is_nvidia && g.vram_total_mb.abs_diff(d.vram_total_mb) < 1024))
        });
        if !exists {
            gpus.push(d);
        }
    }
    gpus
}

#[cfg(target_os = "windows")]
fn probe_dxgi_gpus() -> Vec<GpuDeviceInfo> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };

    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };

    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 || desc.VendorId == 0x1414 {
            continue;
        }
        let nul = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..nul]).trim().to_string();
        if name.is_empty() {
            continue;
        }
        let vram_total_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
        let is_nvidia = desc.VendorId == 0x10DE;
        let is_rtx_tensorrt_capable = is_nvidia && is_nvidia_rtx_tensorrt_capable(&name, None);
        out.push(GpuDeviceInfo {
            name,
            vendor_id: desc.VendorId,
            vram_total_mb,
            vram_free_mb: vram_total_mb,
            is_nvidia,
            is_rtx_tensorrt_capable,
            compute_capability: None,
        });
    }
    out
}

#[cfg(not(target_os = "windows"))]
fn detect_gpus() -> Vec<GpuDeviceInfo> {
    let mut gpus = probe_nvml_gpus();
    #[cfg(target_os = "linux")]
    if gpus.is_empty() {
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if !s.starts_with("card") || s.contains('-') {
                    continue;
                }
                let dev = entry.path().join("device");
                let vendor = std::fs::read_to_string(dev.join("vendor")).unwrap_or_default();
                let vendor_id = u32::from_str_radix(
                    vendor.trim().trim_start_matches("0x"),
                    16,
                )
                .unwrap_or(0);
                if vendor_id == 0 {
                    continue;
                }
                let vram_bytes = std::fs::read_to_string(dev.join("mem_info_vram_total"))
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                let is_nvidia = vendor_id == 0x10DE;
                let name = if is_nvidia {
                    "NVIDIA GPU".to_string()
                } else {
                    format!("GPU (0x{:04x})", vendor_id)
                };
                gpus.push(GpuDeviceInfo {
                    name,
                    vendor_id,
                    vram_total_mb: vram_bytes / (1024 * 1024),
                    vram_free_mb: vram_bytes / (1024 * 1024),
                    is_nvidia,
                    is_rtx_tensorrt_capable: false,
                    compute_capability: None,
                });
            }
        }
    }
    gpus
}

/// Probes NVIDIA GPUs via dynamically loaded `nvml.dll` / `libnvidia-ml.so.1`
/// so compute capability & free/total VRAM are retrieved cleanly with zero build-time link dependency.
fn probe_nvml_gpus() -> Vec<GpuDeviceInfo> {
    #[repr(C)]
    struct NvmlMemory {
        total: u64,
        free: u64,
        used: u64,
    }
    type NvmlDevice = *mut std::ffi::c_void;
    type FnInit = unsafe extern "C" fn() -> c_int;
    type FnShutdown = unsafe extern "C" fn() -> c_int;
    type FnGetCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
    type FnGetHandle = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
    type FnGetName = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_int;
    type FnGetMemory = unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> c_int;
    type FnGetCC = unsafe extern "C" fn(NvmlDevice, *mut c_int, *mut c_int) -> c_int;

    #[cfg(target_os = "windows")]
    let candidates = [
        "nvml.dll",
        r"C:\Windows\System32\nvml.dll",
    ];
    #[cfg(target_os = "linux")]
    let candidates = ["libnvidia-ml.so.1", "libnvidia-ml.so"];
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let candidates: [&str; 0] = [];

    let lib = candidates
        .iter()
        .find_map(|p| unsafe { libloading::Library::new(*p) }.ok());
    let Some(lib) = lib else {
        return Vec::new();
    };

    let mut out = Vec::new();
    unsafe {
        let Ok(init) = lib.get::<FnInit>(b"nvmlInit_v2\0") else {
            return out;
        };
        if init() != 0 {
            return out;
        }
        let shutdown = lib.get::<FnShutdown>(b"nvmlShutdown\0").ok();

        if let (Ok(get_count), Ok(get_handle), Ok(get_name), Ok(get_mem)) = (
            lib.get::<FnGetCount>(b"nvmlDeviceGetCount_v2\0"),
            lib.get::<FnGetHandle>(b"nvmlDeviceGetHandleByIndex_v2\0"),
            lib.get::<FnGetName>(b"nvmlDeviceGetName\0"),
            lib.get::<FnGetMemory>(b"nvmlDeviceGetMemoryInfo\0"),
        ) {
            let get_cc = lib.get::<FnGetCC>(b"nvmlDeviceGetCudaComputeCapability\0").ok();
            let mut count = 0u32;
            if get_count(&mut count) == 0 {
                for i in 0..count {
                    let mut dev: NvmlDevice = std::ptr::null_mut();
                    if get_handle(i, &mut dev) != 0 || dev.is_null() {
                        continue;
                    }
                    let mut buf = [0 as c_char; 96];
                    if get_name(dev, buf.as_mut_ptr(), buf.len() as c_uint) != 0 {
                        continue;
                    }
                    let name = CStr::from_ptr(buf.as_ptr())
                        .to_string_lossy()
                        .trim()
                        .to_string();
                    let mut mem = NvmlMemory {
                        total: 0,
                        free: 0,
                        used: 0,
                    };
                    let (vram_total_mb, vram_free_mb) = if get_mem(dev, &mut mem) == 0 {
                        (mem.total / (1024 * 1024), mem.free / (1024 * 1024))
                    } else {
                        (0, 0)
                    };
                    let cc = if let Some(ref fcc) = get_cc {
                        let (mut maj, mut min) = (0, 0);
                        if fcc(dev, &mut maj, &mut min) == 0 && maj > 0 {
                            Some((maj as u32, min as u32))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let is_rtx_tensorrt_capable = is_nvidia_rtx_tensorrt_capable(&name, cc);
                    out.push(GpuDeviceInfo {
                        name,
                        vendor_id: 0x10DE,
                        vram_total_mb,
                        vram_free_mb,
                        is_nvidia: true,
                        is_rtx_tensorrt_capable,
                        compute_capability: cc,
                    });
                }
            }
        }

        if let Some(sd) = shutdown {
            let _ = sd();
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct GpuLiveMetrics {
    pub vram_used_mb: Option<f64>,
    pub vram_total_mb: Option<u64>,
    pub proc_vram_mb: Option<f64>,
    pub proc_vram_budget_mb: Option<f64>,
    pub util_pct: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVramPressure {
    /// Plenty of VRAM headroom; safe to keep the local model warm.
    Clear,
    /// Other processes are consuming significant VRAM and headroom is tight.
    Elevated,
    /// Critical VRAM shortage or Windows DXGI budget squeeze; evict immediately.
    Critical,
}

#[derive(Debug, Clone)]
pub struct GpuPressureSnapshot {
    pub decision: GpuVramPressure,
    pub total_mb: u64,
    pub used_mb: f64,
    pub free_mb: f64,
    pub sotto_mb: f64,
    pub other_mb: f64,
    pub budget_mb: Option<f64>,
    pub used_pct: f64,
    pub other_pct: f64,
}

/// Evaluates whether external processes are taking up significant GPU VRAM and
/// starving headroom while Sotto has a model resident on the GPU.
pub fn evaluate_gpu_vram_pressure(metrics: &GpuLiveMetrics) -> Option<GpuPressureSnapshot> {
    let total_mb = metrics.vram_total_mb?;
    let used_mb = metrics.vram_used_mb?;
    if total_mb < 1024 {
        return None;
    }

    let total_f = total_mb as f64;
    let sotto_mb = metrics.proc_vram_mb.unwrap_or(0.0).max(0.0);
    let other_mb = (used_mb - sotto_mb).max(0.0);
    let free_mb = (total_f - used_mb).max(0.0);
    let used_pct = (used_mb / total_f).clamp(0.0, 1.0);
    let other_pct = (other_mb / total_f).clamp(0.0, 1.0);
    let budget_mb = metrics.proc_vram_budget_mb;

    let over_dxgi_budget = budget_mb
        .map(|b| b > 0.0 && sotto_mb >= 128.0 && sotto_mb >= b * 0.92)
        .unwrap_or(false);

    let critical =
        other_mb >= 256.0 && (over_dxgi_budget || (free_mb <= 320.0 && used_pct >= 0.90));

    let significant_other_vram = (total_f * 0.40).max(768.0);
    let low_free_threshold = (total_f * 0.22).clamp(512.0, 1536.0);
    let elevated = !critical
        && other_mb >= significant_other_vram
        && (used_pct >= 0.78 || free_mb <= low_free_threshold);

    let decision = if critical {
        GpuVramPressure::Critical
    } else if elevated {
        GpuVramPressure::Elevated
    } else {
        GpuVramPressure::Clear
    };

    Some(GpuPressureSnapshot {
        decision,
        total_mb,
        used_mb,
        free_mb,
        sotto_mb,
        other_mb,
        budget_mb,
        used_pct,
        other_pct,
    })
}

/// Returns true if the GPU currently has comfortable free VRAM to preload a local model.
pub fn has_gpu_headroom_for_preload(metrics: &GpuLiveMetrics, estimated_model_vram_mb: f64) -> bool {
    let Some(total_mb) = metrics.vram_total_mb else {
        return true;
    };
    let Some(used_mb) = metrics.vram_used_mb else {
        return true;
    };
    if total_mb < 1024 {
        return true;
    }
    let free_mb = (total_mb as f64 - used_mb).max(0.0);
    let sotto_mb = metrics.proc_vram_mb.unwrap_or(0.0).max(0.0);
    let other_mb = (used_mb - sotto_mb).max(0.0);
    let required_free = estimated_model_vram_mb + 450.0;
    let other_limit = (total_mb as f64 * 0.55).max(1024.0);
    free_mb >= required_free && other_mb <= other_limit
}

/// Samples live GPU VRAM usage, Sotto's per-process dedicated VRAM + WDDM budget (via DXGI),
/// and GPU compute utilization (via cached NVML on NVIDIA GPUs). Safe and fast on any OS/GPU.
pub fn sample_gpu_live_metrics() -> GpuLiveMetrics {
    let (vram_used_mb, vram_total_mb, util_pct) = sample_nvml_live_metrics();
    let (proc_vram_mb, proc_vram_budget_mb) = sample_dxgi_process_vram_info();
    GpuLiveMetrics {
        vram_used_mb,
        vram_total_mb,
        proc_vram_mb,
        proc_vram_budget_mb,
        util_pct,
    }
}

/// Fast-path GPU sampler using cached NVML handles only (skips DXGI adapter scan).
pub fn sample_gpu_fast_metrics() -> GpuLiveMetrics {
    let (vram_used_mb, vram_total_mb, util_pct) = sample_nvml_live_metrics();
    GpuLiveMetrics {
        vram_used_mb,
        vram_total_mb,
        proc_vram_mb: None,
        proc_vram_budget_mb: None,
        util_pct,
    }
}

#[cfg(target_os = "windows")]
fn sample_dxgi_process_vram_info() -> (Option<f64>, Option<f64>) {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory1,
    };

    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return (None, None);
    };
    let mut best_nvidia: Option<(u64, u64)> = None;
    let mut best_any: Option<(u64, u64)> = None;

    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 || desc.VendorId == 0x1414 {
            continue;
        }
        if let Ok(adapter3) = adapter.cast::<IDXGIAdapter3>() {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            if unsafe {
                adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
            }
            .is_ok()
            {
                let take_any = best_any
                    .map(|(u, _)| info.CurrentUsage >= u)
                    .unwrap_or(true);
                if take_any {
                    best_any = Some((info.CurrentUsage, info.Budget));
                }
                if desc.VendorId == 0x10DE {
                    let take_nv = best_nvidia
                        .map(|(u, _)| info.CurrentUsage >= u)
                        .unwrap_or(true);
                    if take_nv {
                        best_nvidia = Some((info.CurrentUsage, info.Budget));
                    }
                }
            }
        }
    }

    let Some((usage_bytes, budget_bytes)) = best_nvidia.or(best_any) else {
        return (None, None);
    };
    let to_mib = |bytes: u64| ((bytes as f64) / (1024.0 * 1024.0) * 10.0).round() / 10.0;
    (Some(to_mib(usage_bytes)), Some(to_mib(budget_bytes)))
}

#[cfg(not(target_os = "windows"))]
fn sample_dxgi_process_vram_info() -> (Option<f64>, Option<f64>) {
    (None, None)
}

fn sample_nvml_live_metrics() -> (Option<f64>, Option<u64>, Option<u32>) {
    #[repr(C)]
    struct NvmlMemory {
        total: u64,
        free: u64,
        used: u64,
    }
    #[repr(C)]
    struct NvmlUtilization {
        gpu: c_uint,
        memory: c_uint,
    }
    type NvmlDevice = *mut std::ffi::c_void;
    type FnInit = unsafe extern "C" fn() -> c_int;
    type FnGetCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
    type FnGetHandle = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
    type FnGetMemory = unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> c_int;
    type FnGetUtil = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> c_int;

    struct NvmlSampler {
        _lib: libloading::Library,
        device_usize: usize,
        get_memory: FnGetMemory,
        get_util: Option<FnGetUtil>,
    }

    static NVML_SAMPLER: OnceLock<Option<NvmlSampler>> = OnceLock::new();

    let sampler_opt = NVML_SAMPLER.get_or_init(|| {
        #[cfg(target_os = "windows")]
        let candidates = ["nvml.dll", r"C:\Windows\System32\nvml.dll"];
        #[cfg(target_os = "linux")]
        let candidates = ["libnvidia-ml.so.1", "libnvidia-ml.so"];
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let candidates: [&str; 0] = [];

        let lib = candidates
            .iter()
            .find_map(|p| unsafe { libloading::Library::new(*p) }.ok())?;

        unsafe {
            let init = *lib.get::<FnInit>(b"nvmlInit_v2\0").ok()?;
            if init() != 0 {
                return None;
            }
            let get_count = *lib.get::<FnGetCount>(b"nvmlDeviceGetCount_v2\0").ok()?;
            let get_handle = *lib.get::<FnGetHandle>(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?;
            let get_memory = *lib.get::<FnGetMemory>(b"nvmlDeviceGetMemoryInfo\0").ok()?;
            let get_util = lib.get::<FnGetUtil>(b"nvmlDeviceGetUtilizationRates\0").ok().map(|f| *f);

            let mut count = 0u32;
            if get_count(&mut count) != 0 || count == 0 {
                return None;
            }
            let mut dev: NvmlDevice = std::ptr::null_mut();
            if get_handle(0, &mut dev) != 0 || dev.is_null() {
                return None;
            }

            Some(NvmlSampler {
                _lib: lib,
                device_usize: dev as usize,
                get_memory,
                get_util,
            })
        }
    });

    let Some(sampler) = sampler_opt.as_ref() else {
        return (None, None, None);
    };

    let dev = sampler.device_usize as NvmlDevice;
    let mut mem = NvmlMemory {
        total: 0,
        free: 0,
        used: 0,
    };
    let (used_mb, total_mb) = unsafe {
        if (sampler.get_memory)(dev, &mut mem) == 0 {
            (
                Some(((mem.used as f64) / (1024.0 * 1024.0) * 10.0).round() / 10.0),
                Some(mem.total / (1024 * 1024)),
            )
        } else {
            (None, None)
        }
    };

    let util_pct = sampler.get_util.and_then(|get_util| {
        let mut util = NvmlUtilization { gpu: 0, memory: 0 };
        unsafe { (get_util)(dev, &mut util) == 0 }.then_some(util.gpu as u32)
    });

    (used_mb, total_mb, util_pct)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtx_and_gtx_classification() {
        assert!(is_nvidia_rtx_tensorrt_capable("NVIDIA GeForce RTX 4060 Laptop GPU", Some((8, 9))));
        assert!(is_nvidia_rtx_tensorrt_capable("NVIDIA GeForce RTX 2060", Some((7, 5))));
        assert!(is_nvidia_rtx_tensorrt_capable("NVIDIA RTX 5090", Some((12, 0))));
        assert!(!is_nvidia_rtx_tensorrt_capable("NVIDIA GeForce GTX 1080 Ti", Some((6, 1))));
        assert!(!is_nvidia_rtx_tensorrt_capable("NVIDIA GeForce GTX 1660 SUPER", Some((7, 5))));
        assert!(!is_nvidia_rtx_tensorrt_capable("AMD Radeon RX 7900 XTX", None));
    }

    #[test]
    fn test_probe_hardware_returns_valid_host_info() {
        let hw = probe_hardware_profile_uncached();
        assert!(hw.system_ram_total_mb >= 512);
        assert!(hw.cpu_threads >= 1);
        assert!(!hw.capability_summary.is_empty());
    }

    #[test]
    fn test_sample_gpu_live_metrics_safe_and_bounded() {
        let m = sample_gpu_live_metrics();
        if let (Some(used), Some(total)) = (m.vram_used_mb, m.vram_total_mb) {
            assert!(used >= 0.0);
            assert!(used <= total as f64 + 64.0);
        }
        if let Some(proc_mb) = m.proc_vram_mb {
            assert!(proc_mb >= 0.0);
        }
        if let Some(u) = m.util_pct {
            assert!(u <= 100);
        }
        if let Some(budget) = m.proc_vram_budget_mb {
            assert!(budget >= 0.0);
        }
    }

    #[test]
    fn test_gpu_vram_pressure_evaluation_thresholds() {
        // Normal idle desktop + Sotto (4 GB RTX 3050): ~300 MB other, 1288 MB Sotto
        let idle = GpuLiveMetrics {
            vram_used_mb: Some(1588.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(1288.0),
            proc_vram_budget_mb: Some(3369.0),
            util_pct: Some(2),
        };
        let snap_idle = evaluate_gpu_vram_pressure(&idle).unwrap();
        assert_eq!(snap_idle.decision, GpuVramPressure::Clear);

        // Brief desktop/browser spike (~1200 MB other, 1608 MB free) stays Clear
        let mild_spike = GpuLiveMetrics {
            vram_used_mb: Some(2488.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(1288.0),
            proc_vram_budget_mb: Some(3369.0),
            util_pct: Some(20),
        };
        assert_eq!(
            evaluate_gpu_vram_pressure(&mild_spike).unwrap().decision,
            GpuVramPressure::Clear
        );

        // Game / heavy GPU workload taking >= 2.0 GB on 4 GB GPU -> Elevated
        let heavy_other = GpuLiveMetrics {
            vram_used_mb: Some(3300.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(1288.0),
            proc_vram_budget_mb: Some(2100.0),
            util_pct: Some(95),
        };
        assert_eq!(
            evaluate_gpu_vram_pressure(&heavy_other).unwrap().decision,
            GpuVramPressure::Elevated
        );

        // Windows WDDM slashes Sotto budget below Sotto's usage -> Critical
        let dxgi_squeeze = GpuLiveMetrics {
            vram_used_mb: Some(3600.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(1288.0),
            proc_vram_budget_mb: Some(1200.0),
            util_pct: Some(99),
        };
        assert_eq!(
            evaluate_gpu_vram_pressure(&dxgi_squeeze).unwrap().decision,
            GpuVramPressure::Critical
        );

        // Auto-warm headroom check
        let empty_gpu = GpuLiveMetrics {
            vram_used_mb: Some(310.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(0.0),
            proc_vram_budget_mb: Some(3369.0),
            util_pct: Some(1),
        };
        assert!(has_gpu_headroom_for_preload(&empty_gpu, 1400.0));

        let busy_gpu = GpuLiveMetrics {
            vram_used_mb: Some(2900.0),
            vram_total_mb: Some(4096),
            proc_vram_mb: Some(0.0),
            proc_vram_budget_mb: Some(1400.0),
            util_pct: Some(90),
        };
        assert!(!has_gpu_headroom_for_preload(&busy_gpu, 1400.0));
    }
}
