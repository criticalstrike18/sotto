// Copyright (c) 2026 Sotto
// Shared lightweight process & GPU resource sampler compiled for all builds
// (including default/release and `sotto-eval` without `local-telemetry`),
// without touching disk or enabling telemetry logging.

use serde::Serialize;
#[cfg(target_os = "linux")]
use std::fs;

#[derive(Debug, Clone, Serialize, Default)]
pub struct ResourceSnapshot {
    pub ram_ws_mb: f64,
    pub ram_private_mb: f64,
    pub ram_peak_ws_mb: f64,
    pub system_ram_avail_mb: u64,
    pub cpu_time_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vram_used_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vram_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_proc_vram_mb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_util_pct: Option<u32>,
}

pub(crate) fn round_tenth(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Captures process memory, CPU time, and GPU metrics including DXGI VRAM usage.
pub fn capture_resource_snapshot() -> ResourceSnapshot {
    capture_resource_snapshot_impl(true)
}

/// Captures process memory, CPU time, and fast NVML GPU metrics without DXGI enumeration.
pub fn capture_resource_snapshot_fast() -> ResourceSnapshot {
    capture_resource_snapshot_impl(false)
}

/// Captures lightweight process memory and CPU time only (no GPU/NVML/DXGI queries).
pub fn capture_process_resource_snapshot() -> ResourceSnapshot {
    let (ram_ws_mb, ram_private_mb, ram_peak_ws_mb, system_ram_avail_mb, cpu_time_ms) =
        sample_process_mem_and_cpu();
    ResourceSnapshot {
        ram_ws_mb,
        ram_private_mb,
        ram_peak_ws_mb,
        system_ram_avail_mb,
        cpu_time_ms,
        cpu_pct: None,
        gpu_vram_used_mb: None,
        gpu_vram_total_mb: None,
        gpu_proc_vram_mb: None,
        gpu_util_pct: None,
    }
}

fn capture_resource_snapshot_impl(include_dxgi: bool) -> ResourceSnapshot {
    let (ram_ws_mb, ram_private_mb, ram_peak_ws_mb, system_ram_avail_mb, cpu_time_ms) =
        sample_process_mem_and_cpu();
    let gpu = if include_dxgi {
        crate::router::hardware::sample_gpu_live_metrics()
    } else {
        crate::router::hardware::sample_gpu_fast_metrics()
    };
    ResourceSnapshot {
        ram_ws_mb,
        ram_private_mb,
        ram_peak_ws_mb,
        system_ram_avail_mb,
        cpu_time_ms,
        cpu_pct: None,
        gpu_vram_used_mb: gpu.vram_used_mb,
        gpu_vram_total_mb: gpu.vram_total_mb,
        gpu_proc_vram_mb: gpu.proc_vram_mb,
        gpu_util_pct: gpu.util_pct,
    }
}

#[cfg(target_os = "windows")]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn K32GetProcessMemoryInfo(
            hProcess: HANDLE,
            ppsmemCounters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let (mut ws_mb, mut priv_mb, mut peak_ws_mb) = (0.0, 0.0, 0.0);
    let mut avail_mb = 0u64;
    let mut cpu_ms = 0u64;

    unsafe {
        let proc_h = GetCurrentProcess();
        let mut pmc: ProcessMemoryCountersEx = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        if K32GetProcessMemoryInfo(proc_h, &mut pmc, pmc.cb) != 0 {
            const MIB: f64 = 1024.0 * 1024.0;
            ws_mb = round_tenth(pmc.WorkingSetSize as f64 / MIB);
            priv_mb = round_tenth(pmc.PrivateUsage as f64 / MIB);
            peak_ws_mb = round_tenth(pmc.PeakWorkingSetSize as f64 / MIB);
        }

        let mut c = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut e = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut k = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut u = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        if GetProcessTimes(proc_h, &mut c, &mut e, &mut k, &mut u) != 0 {
            let kt = ((k.dwHighDateTime as u64) << 32) | (k.dwLowDateTime as u64);
            let ut = ((u.dwHighDateTime as u64) << 32) | (u.dwLowDateTime as u64);
            cpu_ms = kt.saturating_add(ut) / 10_000;
        }

        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            avail_mb = ms.ullAvailPhys / (1024 * 1024);
        }
    }
    (ws_mb, priv_mb, peak_ws_mb, avail_mb, cpu_ms)
}

#[cfg(target_os = "linux")]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    let mut ws_mb = 0.0;
    let mut peak_ws_mb = 0.0;
    let mut priv_mb = 0.0;
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("VmRSS:") {
                let kb = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                ws_mb = round_tenth(kb / 1024.0);
            } else if let Some(v) = line.strip_prefix("VmHWM:") {
                let kb = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                peak_ws_mb = round_tenth(kb / 1024.0);
            } else if let Some(v) = line.strip_prefix("RssAnon:") {
                let kb = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                priv_mb = round_tenth(kb / 1024.0);
            }
        }
    }
    (ws_mb, priv_mb.max(ws_mb), peak_ws_mb.max(ws_mb), 0, 0)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn sample_process_mem_and_cpu() -> (f64, f64, f64, u64, u64) {
    (0.0, 0.0, 0.0, 0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_snapshot_samples_live_process_memory() {
        let snap = capture_resource_snapshot();
        let fast = capture_resource_snapshot_fast();
        assert!(snap.ram_ws_mb >= 0.0);
        assert!(fast.ram_ws_mb >= 0.0);
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            assert!(snap.ram_ws_mb > 0.0, "working set should be positive");
            assert!(snap.ram_peak_ws_mb >= snap.ram_ws_mb);
            assert!(fast.ram_ws_mb > 0.0);
        }
    }
}
