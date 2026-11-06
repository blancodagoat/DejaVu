//! The sensors behind the idle gate (`dejavu_core::idle`): fullscreen and game in the
//! foreground, battery, and the CPU and GPU load that is not our own work. One
//! [`IdleSensors::sample`] a second on the jobs thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use dejavu_core::idle::{PAUSE_AVG_S, Sample, is_game_foreground};
use dejavu_core::log;
use windows::Win32::Foundation::{FILETIME, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_VALID_DATA, PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER,
    PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCollectQueryData,
    PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, GetSystemTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
};
use windows::core::{Owned, w};

use crate::native;

fn ticks(t: FILETIME) -> u64 {
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

/// True when this process is DejaVu itself (its windows are never "a fullscreen app").
/// A test binary is not, so a test's own window counts.
fn this_is_dejavu() -> bool {
    static IS: OnceLock<bool> = OnceLock::new();
    *IS.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .is_some_and(|s| s.eq_ignore_ascii_case("dejavu"))
    })
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// True when the foreground window covers its whole monitor (borderless fullscreen,
/// which `SHQueryUserNotificationState` misses). The desktop, the taskbar, DejaVu's own
/// windows and cloaked windows never count.
fn foreground_covers_monitor() -> bool {
    let h = unsafe { GetForegroundWindow() };
    if h.is_invalid() {
        return false;
    }
    if matches!(
        class_name(h).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd"
    ) {
        return false;
    }
    if this_is_dejavu() {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        if pid == unsafe { GetCurrentProcessId() } {
            return false;
        }
    }
    let mut cloaked = 0u32;
    let got = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    if got.is_ok() && cloaked != 0 {
        return false;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &mut r) }.is_err() {
        return false;
    }
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
    if !unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        return false;
    }
    let m = mi.rcMonitor;
    r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
}

/// True when a fullscreen app or a presentation runs (`SHQueryUserNotificationState`
/// busy, D3D fullscreen or presentation mode), or the foreground window covers its
/// whole monitor.
pub fn fullscreen_now() -> bool {
    let quns = unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| {
        matches!(
            s,
            QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE
        )
    });
    quns || foreground_covers_monitor()
}

/// `ACLineStatus == 0` is battery; 255 (unknown) counts as AC.
/// `(available, total)` physical memory in bytes (`GlobalMemoryStatusEx`); `None` when
/// the call fails.
pub fn physical_memory() -> Option<(u64, u64)> {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: an out-param of the struct's own type with `dwLength` set as required.
    unsafe { GlobalMemoryStatusEx(&mut m) }.ok()?;
    Some((m.ullAvailPhys, m.ullTotalPhys))
}

fn on_battery() -> bool {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
}

/// Kernel plus user time of `pid` in 100 ns ticks; `None` when it can't be opened.
fn process_busy(pid: u32) -> Option<u64> {
    let (mut c, mut e, mut k, mut u) = Default::default();
    if pid == unsafe { GetCurrentProcessId() } {
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }.ok()?;
    } else {
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        // Closed on every path out of this function.
        let h = unsafe { Owned::new(h) };
        unsafe { GetProcessTimes(*h, &mut c, &mut e, &mut k, &mut u) }.ok()?;
    }
    Some(ticks(k) + ticks(u))
}

/// The `pid_NNNN` in a `GPU Engine` instance name.
fn instance_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// `\GPU Engine(*engtype_3D)\Utilization Percentage`, per pid.
struct GpuQuery {
    query: Owned<PDH_HQUERY>,
    counter: PDH_HCOUNTER,
    buf: Vec<u64>,
}

// SAFETY: the PDH handles are used only through `&mut self` by the one thread that owns
// the sensors at a time; PDH query handles are not tied to the creating thread.
unsafe impl Send for GpuQuery {}

impl GpuQuery {
    fn open() -> Option<GpuQuery> {
        let mut q = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(None, 0, &mut q) } != 0 {
            return None;
        }
        let query = unsafe { Owned::new(q) };
        let mut counter = PDH_HCOUNTER::default();
        let path = w!("\\GPU Engine(*engtype_3D)\\Utilization Percentage");
        if unsafe { PdhAddEnglishCounterW(*query, path, 0, &mut counter) } != 0 {
            return None;
        }
        // A rate counter needs a first collection before it formats.
        if unsafe { PdhCollectQueryData(*query) } != 0 {
            return None;
        }
        Some(GpuQuery {
            query,
            counter,
            buf: Vec::new(),
        })
    }

    /// Collects and sums the 3D engine use per pid. `None` on a PDH failure.
    fn read(&mut self) -> Option<HashMap<u32, f32>> {
        if unsafe { PdhCollectQueryData(*self.query) } != 0 {
            return None;
        }
        // PDH_FMT_NOCAP100 (0x8000): a busy engine may read over 100 before the sum is capped.
        let fmt = PDH_FMT(PDH_FMT_DOUBLE.0 | 0x8000);
        let mut out = HashMap::new();
        for _ in 0..3 {
            let mut bytes = (self.buf.len() * 8) as u32;
            let mut count = 0u32;
            let items = self.buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    fmt,
                    &mut bytes,
                    &mut count,
                    (!self.buf.is_empty()).then_some(items),
                )
            };
            if status == PDH_MORE_DATA {
                self.buf = vec![0u64; (bytes as usize).div_ceil(8) + 64];
                continue;
            }
            if status != 0 {
                return None;
            }
            // SAFETY: on success PDH wrote `count` items at the start of `buf`, whose
            // name pointers point further into `buf`; `buf` is u64-aligned.
            let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
            for item in items {
                if item.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA {
                    continue;
                }
                let Some(pid) = (unsafe { item.szName.to_string() })
                    .ok()
                    .as_deref()
                    .and_then(instance_pid)
                else {
                    continue;
                };
                let v = unsafe { item.FmtValue.Anonymous.doubleValue } as f32;
                if v.is_finite() && v > 0.0 {
                    *out.entry(pid).or_insert(0.0) += v;
                }
            }
            return Some(out);
        }
        None
    }
}

/// The sensors. Not `Sync`: one owner calls [`IdleSensors::sample`] once a second.
pub struct IdleSensors {
    exclude_pids: Arc<Mutex<Vec<u32>>>,
    known_games: Arc<RwLock<HashSet<String>>>,
    fg_pid: u32,
    fg_name: String,
    system: Option<(u64, u64)>,
    procs: HashMap<u32, u64>,
    gpu: Option<GpuQuery>,
    gpu_logged: bool,
    gpu_history: VecDeque<HashMap<u32, f32>>,
}

impl IdleSensors {
    /// `exclude_pids`: our own work (this process, the media worker), left out of the
    /// loads. `known_games`: the process-name keys that already name clips.
    pub fn new(
        exclude_pids: Arc<Mutex<Vec<u32>>>,
        known_games: Arc<RwLock<HashSet<String>>>,
    ) -> IdleSensors {
        let gpu = GpuQuery::open();
        let mut s = IdleSensors {
            exclude_pids,
            known_games,
            fg_pid: u32::MAX,
            fg_name: String::new(),
            system: None,
            procs: HashMap::new(),
            gpu_logged: false,
            gpu,
            gpu_history: VecDeque::new(),
        };
        if s.gpu.is_none() {
            s.log_gpu_unavailable();
        }
        s
    }

    fn log_gpu_unavailable(&mut self) {
        if !self.gpu_logged {
            self.gpu_logged = true;
            log::write("idle: GPU load unavailable");
        }
    }

    /// System busy percent minus the excluded pids' busy time, clamped to 0..100.
    /// `None` on the first call (no delta yet) or when the system times can't be read.
    fn cpu_other(&mut self, exclude: &[u32]) -> Option<f32> {
        let (mut idle, mut kernel, mut user) = Default::default();
        let read = unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) };
        let mut procs = HashMap::new();
        for &pid in exclude {
            if let Some(t) = process_busy(pid) {
                procs.insert(pid, t);
            }
        }
        let prev_procs = std::mem::replace(&mut self.procs, procs);
        if read.is_err() {
            self.system = None;
            return None;
        }
        // Kernel time includes idle time; the sum is wall time times the CPU count, so
        // the excluded share is normalised by the logical CPU count.
        let now = (ticks(idle), ticks(kernel) + ticks(user));
        let (prev_idle, prev_total) = self.system.replace(now)?;
        let total = now.1.saturating_sub(prev_total);
        if total == 0 {
            return None;
        }
        let busy = total.saturating_sub(now.0.saturating_sub(prev_idle));
        let ours: u64 = self
            .procs
            .iter()
            .filter_map(|(pid, t)| prev_procs.get(pid).map(|p| t.saturating_sub(*p)))
            .sum();
        let pct = busy.saturating_sub(ours) as f64 * 100.0 / total as f64;
        Some(pct.clamp(0.0, 100.0) as f32)
    }

    /// Other 3D load, summed over the pids not excluded and capped at 100.
    fn gpu_other(&mut self, exclude: &[u32]) -> Option<f32> {
        let per_pid = self.gpu.as_mut().and_then(GpuQuery::read);
        // A failed read (no data yet, instances changing) is `None` for this tick only;
        // the query stays open.
        let Some(per_pid) = per_pid else {
            self.log_gpu_unavailable();
            return None;
        };
        let other: f32 = per_pid
            .iter()
            .filter(|(pid, _)| !exclude.contains(pid))
            .map(|(_, v)| v)
            .sum();
        if self.gpu_history.len() == PAUSE_AVG_S {
            self.gpu_history.pop_front();
        }
        self.gpu_history.push_back(per_pid);
        Some(other.min(100.0))
    }

    /// The pid's own 3D engine use averaged over the last `PAUSE_AVG_S` samples; `None`
    /// when PDH is unavailable or no sample was taken yet.
    #[doc(hidden)]
    pub fn pid_gpu_avg(&self, pid: u32) -> Option<f32> {
        if self.gpu.is_none() || self.gpu_history.is_empty() {
            return None;
        }
        let sum: f32 = self
            .gpu_history
            .iter()
            .map(|m| m.get(&pid).copied().unwrap_or(0.0))
            .sum();
        Some(sum / self.gpu_history.len() as f32)
    }

    pub fn sample(&mut self) -> Sample {
        let exclude = crate::com::lock(&self.exclude_pids).clone();
        let fullscreen = fullscreen_now();
        let on_battery = on_battery();
        let cpu_other = self.cpu_other(&exclude);
        let gpu_other = self.gpu_other(&exclude);
        let pid = native::foreground_pid();
        if pid != self.fg_pid {
            // A process snapshot: only when the foreground pid changes.
            self.fg_pid = pid;
            self.fg_name = native::app_name(pid);
        }
        let fg_gpu = self.pid_gpu_avg(pid);
        let game_foreground = {
            let known = self
                .known_games
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            is_game_foreground(&self.fg_name, &known, fg_gpu)
        };
        Sample {
            fullscreen,
            game_foreground,
            on_battery,
            cpu_other,
            gpu_other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::instance_pid;

    #[test]
    fn instance_names_give_their_pid() {
        assert_eq!(
            instance_pid("pid_1234_luid_0x00000000_0x0000D1C2_phys_0_eng_0_engtype_3D"),
            Some(1234)
        );
        assert_eq!(instance_pid("pid_7"), Some(7));
        assert_eq!(instance_pid("luid_0x0_phys_0"), None);
        assert_eq!(instance_pid("pid_x"), None);
    }
}
