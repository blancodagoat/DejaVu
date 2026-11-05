//! StartupRegistry.cs: Start-with-Windows, via HKCU\...\Run or, for an elevated install,
//! a highest-run-level scheduled task. Windows itself is the single source of truth;
//! nothing is mirrored into config.json, so the check stays honest if the entry is
//! removed by something else. Exactly one of the two mechanisms may exist: both would
//! race at every logon.

use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use dejavu_core::shell::{
    self, SCHTASKS_DELETE, SCHTASKS_QUERY, SCHTASKS_QUERY_VERBOSE, run_value, schtasks_create,
};
use dejavu_win::paths;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::Globalization::{CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};
use windows::core::HSTRING;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// The Run value's name, shared with 1.4.
const RUN_NAME: &str = "DejaVu";
const SCHTASKS_WAIT_MS: u32 = 10_000;

/// Whether DejaVu starts with Windows: a non-empty Run value, else the task exists.
/// Can take up to 10 s (schtasks); never call it on the UI thread.
pub fn is_enabled() -> bool {
    is_enabled_on(&System::new())
}

/// Turns autostart on or off; true when the result is what was asked for.
pub fn try_set(enable: bool) -> bool {
    try_set_on(&System::new(), enable)
}

/// Call once at launch. The Run entry stores an absolute path, so moving, renaming or
/// re-downloading the exe silently breaks it: Windows skips missing startup targets
/// without a word. Rewriting the enabled entry with wherever the exe lives right now
/// keeps it working from any location, and migrates the mechanism when the elevation
/// state has changed.
pub fn repair() {
    repair_on(&System::new());
}

/// What the autostart rules act on: the real registry and schtasks, or a fake in tests.
trait Host {
    fn exe(&self) -> &Path;
    fn elevated(&self) -> bool;
    /// A non-empty string Run value exists. Any read error is "no".
    fn has_run_value(&self) -> bool;
    fn write_run_value(&self, data: &str) -> bool;
    /// Best effort: nothing to delete, or no access, is not an error.
    fn delete_run_value(&self);
    /// schtasks.exe with `args`; its stdout when it exited with code 0.
    fn schtasks(&self, args: &str) -> Option<String>;
}

fn is_enabled_on(h: &dyn Host) -> bool {
    h.has_run_value() || h.schtasks(SCHTASKS_QUERY).is_some()
}

fn repair_on(h: &dyn Host) {
    if is_enabled_on(h) {
        try_set_on(h, true);
    }
}

fn try_set_on(h: &dyn Host, enable: bool) -> bool {
    if !enable {
        h.delete_run_value();
        // Deleting a highest-level task needs elevation; from a normal process this
        // quietly fails and is_enabled stays honest about it.
        h.schtasks(SCHTASKS_DELETE);
        return !is_enabled_on(h);
    }

    // Windows never launches elevated apps from the Run key (it skips them without a
    // word), so an elevated install rides a highest-run-level scheduled task instead.
    // Non-elevated goes back to the Run key.
    if h.elevated() {
        let made = h.schtasks(&schtasks_create(h.exe())).is_some();
        if made {
            h.delete_run_value();
        }
        return made;
    }

    // The elevated task cannot be removed from here, and adding the Run value beside it
    // does not "double launch harmlessly": the two race at every logon, and when the
    // Run copy wins the mutex the session comes up non-elevated, where Windows withholds
    // the hotkey under every elevated window. repair runs on every launch, so one
    // non-elevated start would poison an elevated install permanently. The task wins.
    if h.schtasks(SCHTASKS_QUERY_VERBOSE)
        .is_some_and(|listing| shell::task_runs_exe(&listing, h.exe()))
    {
        h.delete_run_value();
        return true;
    }

    h.write_run_value(&run_value(h.exe()))
}

/// The real registry, schtasks.exe, exe path and elevation.
struct System {
    exe: PathBuf,
    name: &'static str,
}

impl System {
    fn new() -> System {
        System {
            exe: paths::exe_path(),
            name: RUN_NAME,
        }
    }
}

impl Host for System {
    fn exe(&self) -> &Path {
        &self.exe
    }

    fn elevated(&self) -> bool {
        crate::elevation::is_elevated()
    }

    fn has_run_value(&self) -> bool {
        read_run_value(self.name).is_some_and(|v| !v.is_empty())
    }

    fn write_run_value(&self, data: &str) -> bool {
        set_run_value(self.name, data)
    }

    fn delete_run_value(&self) {
        delete_run_value(self.name);
    }

    fn schtasks(&self, args: &str) -> Option<String> {
        schtasks(args)
    }
}

/// A string Run value (REG_SZ, or REG_EXPAND_SZ expanded, as .NET's `GetValue` reads
/// it), up to its first NUL. `None` when it is missing, another type, or unreadable.
fn read_run_value(name: &str) -> Option<String> {
    let key = HSTRING::from(RUN_KEY);
    let name = HSTRING::from(name);
    unsafe {
        // The value can change between the size query and the read; retry a few times.
        for _ in 0..4 {
            let mut bytes = 0u32;
            let e = RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut bytes),
            );
            if e != ERROR_SUCCESS {
                return None;
            }
            let mut buf = vec![0u16; (bytes as usize).div_ceil(2).max(1)];
            let mut got = (buf.len() * 2) as u32;
            let e = RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut got),
            );
            if e == ERROR_SUCCESS {
                let units = &buf[..(got as usize / 2).min(buf.len())];
                let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
                return Some(String::from_utf16_lossy(&units[..end]));
            }
            if e != windows::Win32::Foundation::ERROR_MORE_DATA {
                return None;
            }
        }
        None
    }
}

/// Writes the Run value as REG_SZ, creating the Run key if it is missing.
fn set_run_value(name: &str, data: &str) -> bool {
    let wide: Vec<u16> = data.encode_utf16().chain(Some(0)).collect();
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(wide.as_ptr().cast()),
            (wide.len() * 2) as u32,
        ) == ERROR_SUCCESS
    }
}

fn delete_run_value(name: &str) {
    unsafe {
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(name),
        );
    }
}

/// Runs schtasks.exe with `args` passed verbatim, no window. Stdout is drained before
/// the wait: a listing big enough to fill the pipe would block schtasks forever against
/// a wait that never returns. Waits 10 s; success is exit code 0. A schtasks still
/// running after that is left alone, as 1.4 did.
fn schtasks(args: &str) -> Option<String> {
    let mut child = Command::new("schtasks.exe")
        .raw_arg(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut raw = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut raw);
    }
    unsafe {
        WaitForSingleObject(HANDLE(child.as_raw_handle()), SCHTASKS_WAIT_MS);
    }
    let status = child.try_wait().ok()??;
    (status.code() == Some(0)).then(|| oem_to_string(&raw))
}

/// Console output is in the OEM code page.
fn oem_to_string(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    unsafe {
        let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
        let n = MultiByteToWideChar(CP_OEMCP, flags, bytes, None);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; n as usize];
        let n = MultiByteToWideChar(CP_OEMCP, flags, bytes, Some(&mut wide));
        String::from_utf16_lossy(&wide[..n.max(0) as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const EXE: &str = "C:\\Games\\DejaVu\\DejaVu.exe";

    /// A Run value and a task, in memory. `task` holds the exe the task runs.
    #[derive(Default)]
    struct Fake {
        elevated: bool,
        run: RefCell<Option<String>>,
        task: RefCell<Option<String>>,
        create_fails: bool,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Host for Fake {
        fn exe(&self) -> &Path {
            Path::new(EXE)
        }
        fn elevated(&self) -> bool {
            self.elevated
        }
        fn has_run_value(&self) -> bool {
            self.run.borrow().as_ref().is_some_and(|v| !v.is_empty())
        }
        fn write_run_value(&self, data: &str) -> bool {
            self.calls.borrow_mut().push(format!("write {data}"));
            *self.run.borrow_mut() = Some(data.to_string());
            true
        }
        fn delete_run_value(&self) {
            self.calls.borrow_mut().push("delete".into());
            *self.run.borrow_mut() = None;
        }
        fn schtasks(&self, args: &str) -> Option<String> {
            self.calls.borrow_mut().push(args.to_string());
            if args == SCHTASKS_QUERY {
                return self.task.borrow().as_ref().map(|_| String::new());
            }
            if args == SCHTASKS_QUERY_VERBOSE {
                return self
                    .task
                    .borrow()
                    .as_ref()
                    .map(|exe| format!("TaskName: \\DejaVu\r\nTask To Run: \"{exe}\"\r\n"));
            }
            if args == SCHTASKS_DELETE {
                // A highest-level task cannot be deleted from a normal process.
                if !self.elevated {
                    return None;
                }
                return self.task.borrow_mut().take().map(|_| String::new());
            }
            if args.starts_with("/Create ") {
                if self.create_fails || !self.elevated {
                    return None;
                }
                *self.task.borrow_mut() = Some(EXE.to_string());
                return Some(String::new());
            }
            panic!("unexpected schtasks {args}");
        }
    }

    #[test]
    fn enabled_by_the_run_value_without_asking_schtasks() {
        let h = Fake {
            run: RefCell::new(Some("\"x\"".into())),
            ..Default::default()
        };
        assert!(is_enabled_on(&h));
        assert!(h.calls().is_empty());
    }

    #[test]
    fn an_empty_run_value_falls_back_to_the_task() {
        let h = Fake {
            run: RefCell::new(Some(String::new())),
            ..Default::default()
        };
        assert!(!is_enabled_on(&h));
        assert_eq!(h.calls(), [SCHTASKS_QUERY]);
        h.task.replace(Some(EXE.into()));
        assert!(is_enabled_on(&h));
    }

    #[test]
    fn not_elevated_writes_the_quoted_run_value() {
        let h = Fake::default();
        assert!(try_set_on(&h, true));
        assert_eq!(
            h.calls(),
            [
                SCHTASKS_QUERY_VERBOSE.to_string(),
                format!("write \"{EXE}\"")
            ]
        );
        assert_eq!(
            h.run.borrow().as_deref(),
            Some("\"C:\\Games\\DejaVu\\DejaVu.exe\"")
        );
    }

    #[test]
    fn not_elevated_the_task_for_this_exe_wins_over_the_run_value() {
        let h = Fake {
            run: RefCell::new(Some("\"old\"".into())),
            task: RefCell::new(Some(EXE.to_lowercase())),
            ..Default::default()
        };
        assert!(try_set_on(&h, true));
        assert_eq!(h.calls(), [SCHTASKS_QUERY_VERBOSE, "delete"]);
        assert!(h.run.borrow().is_none());
        assert!(h.task.borrow().is_some());
    }

    #[test]
    fn not_elevated_a_task_for_a_moved_exe_does_not_count() {
        let h = Fake {
            task: RefCell::new(Some("C:\\Old\\DejaVu.exe".into())),
            ..Default::default()
        };
        assert!(try_set_on(&h, true));
        assert_eq!(h.run.borrow().as_deref(), Some(&*format!("\"{EXE}\"")));
    }

    #[test]
    fn elevated_creates_the_task_then_drops_the_run_value() {
        let h = Fake {
            elevated: true,
            run: RefCell::new(Some("\"x\"".into())),
            ..Default::default()
        };
        assert!(try_set_on(&h, true));
        assert_eq!(
            h.calls(),
            [schtasks_create(Path::new(EXE)), "delete".into()]
        );
        assert!(h.run.borrow().is_none());
        assert_eq!(h.task.borrow().as_deref(), Some(EXE));
    }

    #[test]
    fn elevated_a_failed_create_keeps_the_run_value() {
        let h = Fake {
            elevated: true,
            create_fails: true,
            run: RefCell::new(Some("\"x\"".into())),
            ..Default::default()
        };
        assert!(!try_set_on(&h, true));
        assert_eq!(h.calls(), [schtasks_create(Path::new(EXE))]);
        assert!(h.run.borrow().is_some());
    }

    #[test]
    fn off_deletes_both_and_reports_what_remains() {
        let h = Fake {
            elevated: true,
            run: RefCell::new(Some("\"x\"".into())),
            task: RefCell::new(Some(EXE.into())),
            ..Default::default()
        };
        assert!(try_set_on(&h, false));
        assert_eq!(h.calls(), ["delete", SCHTASKS_DELETE, SCHTASKS_QUERY]);
        // Not elevated: the task survives the delete, and off says so.
        let h = Fake {
            run: RefCell::new(Some("\"x\"".into())),
            task: RefCell::new(Some(EXE.into())),
            ..Default::default()
        };
        assert!(!try_set_on(&h, false));
        assert!(h.run.borrow().is_none());
    }

    #[test]
    fn repair_rewrites_only_an_enabled_entry() {
        let h = Fake::default();
        repair_on(&h);
        assert_eq!(h.calls(), [SCHTASKS_QUERY]);
        assert!(h.run.borrow().is_none());

        let h = Fake {
            run: RefCell::new(Some("\"C:\\moved\\DejaVu.exe\"".into())),
            ..Default::default()
        };
        repair_on(&h);
        assert_eq!(h.run.borrow().as_deref(), Some(&*format!("\"{EXE}\"")));

        // Elevated now: the Run value migrates to the task.
        let h = Fake {
            elevated: true,
            run: RefCell::new(Some("\"x\"".into())),
            ..Default::default()
        };
        repair_on(&h);
        assert!(h.run.borrow().is_none());
        assert!(h.task.borrow().is_some());
    }

    /// Removes the test value however the test ends.
    struct TestValue(String);

    impl Drop for TestValue {
        fn drop(&mut self) {
            delete_run_value(&self.0);
        }
    }

    #[test]
    fn real_run_value_round_trip_under_a_test_name() {
        // Never the real "DejaVu" value: a dev run must leave autostart as it found it.
        let v = TestValue(format!("DejaVu.Test.{}", std::process::id()));
        assert_ne!(v.0, RUN_NAME);
        assert_eq!(read_run_value(&v.0), None);
        let data = run_value(Path::new(
            "C:\\Users\\Jos\u{e9}\\Vid\u{e9}os \u{3a9}\\DejaVu.exe",
        ));
        assert!(set_run_value(&v.0, &data));
        assert_eq!(read_run_value(&v.0).as_deref(), Some(&*data));
        assert!(set_run_value(&v.0, ""));
        assert_eq!(read_run_value(&v.0).as_deref(), Some(""));
        delete_run_value(&v.0);
        assert_eq!(read_run_value(&v.0), None);
        // Deleting a missing value is quiet.
        delete_run_value(&v.0);
    }

    #[test]
    fn oem_decoding() {
        assert_eq!(oem_to_string(b""), "");
        assert_eq!(
            oem_to_string(b"Task To Run: C:\\x\\DejaVu.exe\r\n"),
            "Task To Run: C:\\x\\DejaVu.exe\r\n"
        );
    }

    #[test]
    #[ignore = "desktop"]
    fn schtasks_reports_a_missing_task_as_failure() {
        // A name no install uses; nothing is created.
        let name = format!("DejaVu.Test.NoSuchTask.{}", std::process::id());
        assert_eq!(schtasks(&format!("/Query /TN {name}")), None);
        assert_eq!(schtasks("/NoSuchSwitch"), None);
    }

    #[test]
    #[ignore = "desktop"]
    fn schtasks_drains_a_large_listing_before_waiting() {
        // Every task, verbose: far past a pipe buffer on any real Windows. Read-only.
        let out = schtasks("/Query /FO LIST /V").expect("schtasks query");
        assert!(out.len() > 4096, "{} bytes", out.len());
    }
}
