//! Resource limits for the launcher process (RAM cap, CPU cap, memory trim).
//! The on-screen FPS / CPU / RAM stats display was removed.

use std::sync::{Mutex, OnceLock};

#[cfg(windows)]
fn read_process_memory_mb() -> Option<f32> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) == 0 {
            return None;
        }
        Some((pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)) as f32)
    }
}

#[cfg(not(windows))]
fn read_process_memory_mb() -> Option<f32> {
    None
}

pub fn current_process_ram_mb() -> Option<f32> {
    read_process_memory_mb()
}

pub fn max_video_cache_for_ram_limit(ram_limit_mb: Option<u32>) -> usize {
    match ram_limit_mb {
        None => 8,
        Some(mb) if mb <= 192 => 1,
        Some(mb) if mb <= 320 => 2,
        Some(mb) if mb <= 640 => 4,
        Some(_) => 6,
    }
}

pub fn compute_cpu_rate_param(cpu_limit_pct: Option<u8>) -> Option<u32> {
    cpu_limit_pct
        .map(|pct| pct.clamp(10, 100))
        .filter(|&pct| pct < 100)
        .map(|pct| (pct as u32) * 100)
}

#[cfg(windows)]
pub fn trim_process_memory() -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe { K32EmptyWorkingSet(GetCurrentProcess()) != 0 }
}

#[cfg(not(windows))]
pub fn trim_process_memory() -> bool {
    false
}

#[cfg(windows)]
fn ensure_cpu_limit_job() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    static JOB_HANDLE: OnceLock<Option<isize>> = OnceLock::new();
    let stored = *JOB_HANDLE.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        // Allow spawned RobloxPlayerBeta.exe processes to break away uncapped.
        let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const ext).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            windows_sys::Win32::Foundation::CloseHandle(job);
            return None;
        }
        Some(job as isize)
    });
    stored.map(|v| v as windows_sys::Win32::Foundation::HANDLE)
}

#[cfg(windows)]
pub fn apply_resource_limits(ram_limit_mb: Option<u32>, cpu_limit_pct: Option<u8>) {
    use windows_sys::Win32::System::JobObjects::{
        JobObjectCpuRateControlInformation, SetInformationJobObject,
        JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
    };
    use windows_sys::Win32::System::Memory::{
        SetProcessWorkingSetSizeEx, QUOTA_LIMITS_HARDWS_MAX_DISABLE,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
    };

    static LAST_APPLIED: OnceLock<Mutex<Option<(Option<u32>, Option<u8>)>>> = OnceLock::new();
    let norm_ram = ram_limit_mb.map(|mb| mb.clamp(128, 4096));
    let norm_cpu = cpu_limit_pct.map(|p| p.clamp(10, 100)).filter(|&p| p < 100);
    let next = (norm_ram, norm_cpu);

    let cache = LAST_APPLIED.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = cache.lock() {
        if *guard == Some(next) {
            return;
        }
        *guard = Some(next);
    }

    unsafe {
        let proc_h = GetCurrentProcess();
        if let Some(mb) = norm_ram {
            let max_ws = (mb as usize).saturating_mul(1024 * 1024);
            let min_ws = (16 * 1024 * 1024usize).min(max_ws / 4);
            let _ = SetProcessWorkingSetSizeEx(
                proc_h,
                min_ws,
                max_ws,
                QUOTA_LIMITS_HARDWS_MAX_DISABLE,
            );
            if read_process_memory_mb().is_some_and(|cur| cur > mb as f32) {
                let _ = trim_process_memory();
            }
        } else {
            let _ = SetProcessWorkingSetSizeEx(
                proc_h,
                usize::MAX,
                usize::MAX,
                QUOTA_LIMITS_HARDWS_MAX_DISABLE,
            );
        }

        if let Some(job) = ensure_cpu_limit_job() {
            let mut info: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = std::mem::zeroed();
            if let Some(rate) = compute_cpu_rate_param(norm_cpu) {
                info.ControlFlags =
                    JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
                info.Anonymous.CpuRate = rate;
            }
            let _ = SetInformationJobObject(
                job,
                JobObjectCpuRateControlInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            );
        }

        let prio = if norm_cpu.is_some_and(|p| p <= 50) {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            NORMAL_PRIORITY_CLASS
        };
        let _ = SetPriorityClass(proc_h, prio);
    }
}

#[cfg(not(windows))]
pub fn apply_resource_limits(_ram_limit_mb: Option<u32>, _cpu_limit_pct: Option<u8>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_limit_helpers_compute_valid_budgets_and_cpu_rates() {
        assert_eq!(compute_cpu_rate_param(None), None);
        assert_eq!(compute_cpu_rate_param(Some(100)), None);
        assert_eq!(compute_cpu_rate_param(Some(50)), Some(5000));
        assert_eq!(compute_cpu_rate_param(Some(5)), Some(1000));

        assert_eq!(max_video_cache_for_ram_limit(None), 8);
        assert_eq!(max_video_cache_for_ram_limit(Some(160)), 1);
        assert_eq!(max_video_cache_for_ram_limit(Some(256)), 2);
        assert_eq!(max_video_cache_for_ram_limit(Some(512)), 4);
        assert_eq!(max_video_cache_for_ram_limit(Some(1024)), 6);
    }
}
