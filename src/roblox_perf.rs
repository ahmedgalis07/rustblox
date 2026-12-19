//! Keeps RobloxPlayerBeta.exe light on the CPU using only supported,
//! outside-the-process controls:
//!
//! * the frame-rate cap Roblox itself reads from `GlobalBasicSettings_*.xml`
//!   (the same value as the in-game "Maximum Frame Rate" slider). The old
//!   `DFIntTaskSchedulerTargetFps` FastFlag is no longer on Roblox's allowlist
//!   and is ignored by current clients, so this is the cap that works;
//! * Windows process priority and CPU affinity, set through the normal
//!   Win32 APIs (what Task Manager's "Set priority" / "Set affinity" do).
//!
//! Nothing here injects into, reads the memory of, or patches Roblox.

use std::env;
use std::fs;
use std::path::PathBuf;

use crate::types::Settings;

/// Frame-rate cap used by low-CPU mode when the user hasn't picked one.
pub const LOW_CPU_DEFAULT_FPS: u32 = 60;

/// The cap that should be written before a launch, if any.
pub fn effective_fps_cap(settings: &Settings) -> Option<u32> {
    match settings.target_fps {
        Some(fps) => Some(fps),
        None if settings.roblox_low_cpu => Some(LOW_CPU_DEFAULT_FPS),
        None => None,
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

/// Applies below-normal priority and (optionally) a core limit to one Roblox
/// player process. Returns true if the process could be opened. Settings that
/// are off restore the defaults (normal priority, all cores).
#[cfg(windows)]
pub fn tune_roblox_process(pid: u32, low_cpu: bool, cores: Option<u8>) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::Threading::{
        GetProcessAffinityMask, OpenProcess, SetPriorityClass, SetProcessAffinityMask,
        BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SET_INFORMATION,
    };

    unsafe {
        let h = OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            FALSE,
            pid,
        );
        if h.is_null() {
            return false;
        }
        let prio = if low_cpu {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            NORMAL_PRIORITY_CLASS
        };
        let _ = SetPriorityClass(h, prio);

        let mut proc_mask: usize = 0;
        let mut sys_mask: usize = 0;
        if GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask) != 0 && sys_mask != 0 {
            let target = cores
                .and_then(|n| pick_affinity_mask(sys_mask, n))
                .unwrap_or(sys_mask);
            if target != proc_mask {
                let _ = SetProcessAffinityMask(h, target);
            }
        }
        CloseHandle(h);
    }
    true
}

#[cfg(not(windows))]
pub fn tune_roblox_process(_pid: u32, _low_cpu: bool, _cores: Option<u8>) -> bool {
    false
}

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
    fn low_cpu_defaults_to_60() {
        let mut s = Settings::default();
        assert_eq!(effective_fps_cap(&s), Some(60));
        s.target_fps = Some(144);
        assert_eq!(effective_fps_cap(&s), Some(144));
        s.target_fps = None;
        s.roblox_low_cpu = false;
        assert_eq!(effective_fps_cap(&s), None);
    }
}
