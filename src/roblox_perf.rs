//! Keeps RobloxPlayerBeta.exe light on the CPU using only supported,
//! outside-the-process controls:
//!
//! * Windows process priority and CPU affinity, set through the normal
//!   Win32 APIs (what Task Manager's "Set priority" / "Set affinity" do).
//!   Limiting the cores Roblox may run on caps its total CPU use without
//!   capping its frame rate;
//! * the user's own FPS limit, if they picked one, written to the
//!   `FramerateCap` Roblox reads from `GlobalBasicSettings_*.xml` (the same
//!   value as the in-game "Maximum Frame Rate" slider). The old
//!   `DFIntTaskSchedulerTargetFps` FastFlag is no longer on Roblox's
//!   allowlist and is ignored by current clients.
//!
//! Nothing here injects into, reads the memory of, or patches Roblox.

use std::env;
use std::fs;
use std::path::PathBuf;

use crate::types::Settings;

/// Frame-rate cap low-CPU mode uses when the user hasn't picked one. Most of
/// an uncapped Roblox's CPU goes into frames above this that nobody sees.
pub const LOW_CPU_DEFAULT_FPS: u32 = 60;

/// The cap that should be written before a launch, if any.
pub fn effective_fps_cap(settings: &Settings) -> Option<u32> {
    match settings.target_fps {
        Some(fps) => Some(fps),
        None if settings.roblox_low_cpu => Some(LOW_CPU_DEFAULT_FPS),
        None => None,
    }
}

/// How many cores Roblox may use for a CPU share in percent, or `None` for
/// no limit. Rounds down so Roblox stays at or under the share, but always
/// leaves it at least 2 cores so games stay smooth.
pub fn cores_for_share(total_cores: u32, share_pct: Option<u8>) -> Option<u8> {
    let pct = u32::from(share_pct?.clamp(10, 100));
    if pct >= 100 || total_cores <= 2 {
        return None;
    }
    let cores = (total_cores * pct / 100).max(2);
    if cores >= total_cores {
        None
    } else {
        u8::try_from(cores).ok()
    }
}

fn roblox_local_dir() -> Option<PathBuf> {
    if let Ok(base) = env::var("LOCALAPPDATA") {
        return Some(PathBuf::from(base).join("Roblox"));
    }
    env::var("USERPROFILE").ok().map(|p| {
        PathBuf::from(p)
            .join("AppData")
            .join("Local")
            .join("Roblox")
    })
}

/// Finds the newest `GlobalBasicSettings_<N>.xml` (highest N) Roblox uses.
fn find_global_settings_file() -> Option<PathBuf> {
    let dir = roblox_local_dir()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(num) = name
            .strip_prefix("GlobalBasicSettings_")
            .and_then(|r| r.strip_suffix(".xml"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(b, _)| num > *b) {
            best = Some((num, entry.path()));
        }
    }
    best.map(|(_, p)| p)
}

/// Returns the settings XML with `FramerateCap` set to `cap`, or `None` when
/// the text doesn't look like a Roblox settings file (left untouched then).
pub fn set_framerate_cap_xml(text: &str, cap: u32) -> Option<String> {
    let new_elem = format!("<int name=\"FramerateCap\">{cap}</int>");
    let open = "<int name=\"FramerateCap\">";
    if let Some(start) = text.find(open) {
        let close_rel = text[start..].find("</int>")?;
        let end = start + close_rel + "</int>".len();
        if text[start..end] == new_elem {
            return Some(text.to_string());
        }
        let mut out = String::with_capacity(text.len() + 8);
        out.push_str(&text[..start]);
        out.push_str(&new_elem);
        out.push_str(&text[end..]);
        return Some(out);
    }
    // No cap saved yet: add it to the first Properties block (UserGameSettings).
    let props_end = text.find("</Properties>")?;
    let line_start = text[..props_end].rfind('\n').map_or(0, |i| i + 1);
    let indent: String = text[line_start..props_end]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let mut out = String::with_capacity(text.len() + new_elem.len() + 8);
    out.push_str(&text[..line_start]);
    out.push_str(&indent);
    out.push('\t');
    out.push_str(&new_elem);
    out.push('\n');
    out.push_str(&text[line_start..]);
    Some(out)
}

/// Writes the frame-rate cap into Roblox's own settings file. Must run while
/// Roblox is closed (it rewrites the file on exit), so call it before launch.
/// Does nothing if Roblox hasn't created the file yet.
pub fn apply_framerate_cap(cap: u32) -> Result<(), String> {
    let Some(path) = find_global_settings_file() else {
        return Ok(());
    };
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let Some(updated) = set_framerate_cap_xml(&text, cap) else {
        return Ok(());
    };
    if updated != text {
        fs::write(&path, updated).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn apply_framerate_cap_from_settings(settings: &Settings) -> Result<(), String> {
    match effective_fps_cap(settings) {
        Some(cap) => apply_framerate_cap(cap),
        None => Ok(()),
    }
}

/// Picks `cores` processors from `system_mask`, preferring the highest-numbered
/// ones so core 0 (where Windows services most interrupts) stays free.
/// Returns `None` when no restriction is needed.
pub fn pick_affinity_mask(system_mask: usize, cores: u8) -> Option<usize> {
    let available = system_mask.count_ones();
    let want = u32::from(cores);
    if want == 0 || want >= available {
        return None;
    }
    let mut mask = 0usize;
    let mut picked = 0;
    for bit in (0..usize::BITS).rev() {
        let b = 1usize << bit;
        if system_mask & b != 0 {
            mask |= b;
            picked += 1;
            if picked == want {
                break;
            }
        }
    }
    Some(mask)
}

/// What the launcher enforces on Roblox player processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RobloxLimits {
    pub low_cpu: bool,
    /// Share of CPU cores Roblox may run on, in percent (None = all).
    pub cpu_share: Option<u8>,
    /// Hard CPU-time cap in percent of the machine (None = not throttled).
    pub hard_cap: Option<u8>,
    /// Max RAM (working set) in MB (None = no limit).
    pub ram_mb: Option<u32>,
}

impl RobloxLimits {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            low_cpu: s.roblox_low_cpu,
            cpu_share: s.roblox_cpu_share.filter(|_| s.roblox_low_cpu),
            hard_cap: s
                .roblox_cpu_share
                .filter(|_| s.roblox_low_cpu && s.roblox_strict_cpu_cap),
            ram_mb: s.roblox_ram_limit_mb.filter(|_| s.roblox_low_cpu),
        }
    }
}

/// Result of the last attempt to limit a Roblox process, for the settings page.
pub const STATUS_NONE: u8 = 0;
pub const STATUS_FULL: u8 = 1;
pub const STATUS_PARTIAL: u8 = 2;
pub const STATUS_DENIED: u8 = 3;
pub static LAST_LIMIT_STATUS: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(STATUS_NONE);

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_WORKINGSET,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessAffinityMask, OpenProcess, SetPriorityClass, SetProcessAffinityMask,
        BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    struct JobState {
        handle: isize,
        applied: Option<RobloxLimits>,
        /// Whether Windows accepted the RAM (working set) limit on the job.
        ram_limit_ok: bool,
    }

    fn job() -> Option<&'static Mutex<JobState>> {
        static JOB: OnceLock<Option<Mutex<JobState>>> = OnceLock::new();
        JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                None
            } else {
                Some(Mutex::new(JobState {
                    handle: h as isize,
                    applied: None,
                    ram_limit_ok: false,
                }))
            }
        })
        .as_ref()
    }

    /// Sets the job's limits. The optional strict CPU limit is a hard cap on
    /// the total CPU time of every process in the job (it can drop FPS). The RAM limit caps the working set
    /// (physical memory in use): above it Windows moves pages out instead of
    /// failing allocations, so Roblox slows down rather than crashing.
    unsafe fn configure_job(state: &mut JobState, limits: RobloxLimits) {
        if state.applied == Some(limits) {
            return;
        }
        let h = state.handle as HANDLE;
        unsafe {
            let mut cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = std::mem::zeroed();
            if let Some(pct) = limits.hard_cap.map(|p| p.clamp(5, 100)).filter(|&p| p < 100) {
                cpu.ControlFlags =
                    JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
                cpu.Anonymous.CpuRate = u32::from(pct) * 100;
            }
            let _ = SetInformationJobObject(
                h,
                JobObjectCpuRateControlInformation,
                (&raw const cpu).cast(),
                std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            );

            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            if let Some(mb) = limits.ram_mb {
                let max = (mb as usize).saturating_mul(1024 * 1024);
                ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_WORKINGSET;
                ext.BasicLimitInformation.MinimumWorkingSetSize = (64usize << 20).min(max / 4);
                ext.BasicLimitInformation.MaximumWorkingSetSize = max;
            }
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                (&raw const ext).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0;
            state.ram_limit_ok = ok && limits.ram_mb.is_some();
        }
        state.applied = Some(limits);
    }

    unsafe fn set_priority_and_affinity(h: HANDLE, limits: RobloxLimits) {
        unsafe {
            let prio = if limits.low_cpu {
                BELOW_NORMAL_PRIORITY_CLASS
            } else {
                NORMAL_PRIORITY_CLASS
            };
            let _ = SetPriorityClass(h, prio);
            let mut proc_mask: usize = 0;
            let mut sys_mask: usize = 0;
            if GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask) != 0 && sys_mask != 0 {
                let target = cores_for_share(sys_mask.count_ones(), limits.cpu_share)
                    .and_then(|n| pick_affinity_mask(sys_mask, n))
                    .unwrap_or(sys_mask);
                if target != proc_mask {
                    let _ = SetProcessAffinityMask(h, target);
                }
            }
        }
    }

    /// Applies `limits` to one Roblox player process: priority, cores, and
    /// membership of the launcher's limit job (hard CPU cap + RAM cap).
    pub fn limit_roblox_process(pid: u32, limits: RobloxLimits) -> bool {
        unsafe {
            let full = OpenProcess(
                PROCESS_SET_QUOTA
                    | PROCESS_TERMINATE
                    | PROCESS_SET_INFORMATION
                    | PROCESS_QUERY_LIMITED_INFORMATION,
                FALSE,
                pid,
            );
            let h = if full.is_null() {
                OpenProcess(
                    PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                    FALSE,
                    pid,
                )
            } else {
                full
            };
            if h.is_null() {
                LAST_LIMIT_STATUS.store(STATUS_DENIED, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            set_priority_and_affinity(h, limits);

            let mut in_job = false;
            if !full.is_null() {
                if let Some(lock) = job() {
                    if let Ok(mut state) = lock.lock() {
                        configure_job(&mut state, limits);
                        let jh = state.handle as HANDLE;
                        let mut already = FALSE;
                        let _ = IsProcessInJob(h, jh, &mut already);
                        in_job = already != FALSE || AssignProcessToJobObject(jh, h) != 0;
                    }
                }
            }
            CloseHandle(h);
            let status = if in_job { STATUS_FULL } else { STATUS_PARTIAL };
            LAST_LIMIT_STATUS.store(status, std::sync::atomic::Ordering::Relaxed);
            true
        }
    }

    /// Re-applies changed limits to the job so running processes pick them up.
    pub fn refresh_job(limits: RobloxLimits) {
        if let Some(lock) = job() {
            if let Ok(mut state) = lock.lock() {
                unsafe { configure_job(&mut state, limits) };
            }
        }
    }

    /// Fallback for when Windows refused the job's RAM limit or the process
    /// couldn't join the job: trims the working set once it goes over the
    /// limit. Pages move to the standby list, so nothing is lost.
    pub fn trim_if_over(pid: u32, ram_mb: u32) {
        if job()
            .and_then(|j| j.lock().ok().map(|s| s.ram_limit_ok))
            .unwrap_or(false)
            && LAST_LIMIT_STATUS.load(std::sync::atomic::Ordering::Relaxed) == STATUS_FULL
        {
            return;
        }
        unsafe {
            let h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if h.is_null() {
                return;
            }
            let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0
                && pmc.WorkingSetSize > (ram_mb as usize) << 20
            {
                let _ = K32EmptyWorkingSet(h);
            }
            CloseHandle(h);
        }
    }
}

#[cfg(windows)]
pub use win::{limit_roblox_process, refresh_job, trim_if_over};

#[cfg(not(windows))]
pub fn limit_roblox_process(_pid: u32, _limits: RobloxLimits) -> bool {
    false
}
#[cfg(not(windows))]
pub fn refresh_job(_limits: RobloxLimits) {}
#[cfg(not(windows))]
pub fn trim_if_over(_pid: u32, _ram_mb: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "<roblox version=\"4\">\n\t<Item class=\"UserGameSettings\" referent=\"RBX1\">\n\t\t<Properties>\n\t\t\t<int name=\"FramerateCap\">-1</int>\n\t\t\t<bool name=\"Fullscreen\">false</bool>\n\t\t</Properties>\n\t</Item>\n</roblox>\n";

    #[test]
    fn replaces_existing_cap() {
        let out = set_framerate_cap_xml(SAMPLE, 60).unwrap();
        assert!(out.contains("<int name=\"FramerateCap\">60</int>"));
        assert!(!out.contains(">-1<"));
        assert!(out.contains("Fullscreen"));
    }

    #[test]
    fn inserts_missing_cap() {
        let text = SAMPLE.replace("\t\t\t<int name=\"FramerateCap\">-1</int>\n", "");
        let out = set_framerate_cap_xml(&text, 144).unwrap();
        assert!(out.contains("\t\t\t<int name=\"FramerateCap\">144</int>\n\t\t</Properties>"));
    }

    #[test]
    fn ignores_unrelated_text() {
        assert_eq!(set_framerate_cap_xml("hello", 60), None);
    }

    #[test]
    fn affinity_prefers_high_cores() {
        assert_eq!(pick_affinity_mask(0b1111_1111, 4), Some(0b1111_0000));
        assert_eq!(pick_affinity_mask(0b1111, 4), None);
        assert_eq!(pick_affinity_mask(0b1011, 2), Some(0b1010));
        assert_eq!(pick_affinity_mask(0b1111, 0), None);
    }

    #[test]
    fn low_cpu_defaults_to_60_fps() {
        let mut s = Settings::default();
        assert!(s.roblox_low_cpu);
        assert_eq!(effective_fps_cap(&s), Some(60));
        s.target_fps = Some(144);
        assert_eq!(effective_fps_cap(&s), Some(144));
        s.target_fps = None;
        s.roblox_low_cpu = false;
        assert_eq!(effective_fps_cap(&s), None);
    }

    #[test]
    fn cpu_share_to_cores() {
        assert_eq!(cores_for_share(8, Some(50)), Some(4));
        assert_eq!(cores_for_share(12, Some(75)), Some(9));
        assert_eq!(cores_for_share(16, Some(25)), Some(4));
        assert_eq!(cores_for_share(4, Some(25)), Some(2));
        assert_eq!(cores_for_share(2, Some(50)), None);
        assert_eq!(cores_for_share(8, None), None);
        assert_eq!(cores_for_share(3, Some(75)), Some(2));
        assert_eq!(cores_for_share(8, Some(30)), Some(2));
        assert_eq!(cores_for_share(12, Some(30)), Some(3));
        assert_eq!(cores_for_share(16, Some(30)), Some(4));
    }
}
