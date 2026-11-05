//! Elevation.cs: Windows does not deliver a non-elevated app's registered hotkeys while
//! an elevated window has focus (games with anti-cheat, admin terminals, Task Manager).
//! The bypass is to run elevated ourselves, opted into by the user from the tray menu.

use std::sync::OnceLock;

use dejavu_win::paths;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Security::{
    AllocateAndInitializeSid, CheckTokenMembership, FreeSid, PSID, SECURITY_NT_AUTHORITY,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

// winnt.h: S-1-5-32 is the BUILTIN domain, 544 its Administrators alias.
const SECURITY_BUILTIN_DOMAIN_RID: u32 = 32;
const DOMAIN_ALIAS_RID_ADMINS: u32 = 544;

/// Whether this process runs as a member of BUILTIN\Administrators (S-1-5-32-544), as
/// .NET's `IsInRole(Administrator)` reads it. A UAC-filtered admin token carries the
/// group deny-only, so it reads as not elevated. Read once.
pub fn is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(read_membership)
}

fn read_membership() -> bool {
    unsafe {
        let mut sid = PSID::default();
        if AllocateAndInitializeSid(
            &SECURITY_NT_AUTHORITY,
            2,
            SECURITY_BUILTIN_DOMAIN_RID,
            DOMAIN_ALIAS_RID_ADMINS,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut sid,
        )
        .is_err()
        {
            return false;
        }
        let mut member = BOOL(0);
        // No token: the calling thread's (impersonation or primary) token.
        let ok = CheckTokenMembership(None, sid, &mut member).is_ok();
        FreeSid(sid);
        ok && member.as_bool()
    }
}

/// Relaunches this exe through UAC. False when the prompt is declined or anything
/// fails. On true the caller must exit promptly (`ui::exit`) so the new instance can
/// take the mutex.
pub fn try_restart_elevated() -> bool {
    // The new instance waits for this pid before taking the single-instance mutex:
    // shutdown finalizes the in-flight segment, which takes seconds, and losing that
    // race made "Restart as administrator" quietly leave nothing running.
    let params = HSTRING::from(takeover_params(std::process::id()));
    let file = HSTRING::from(paths::exe_path().as_os_str());
    // Process.Start with UseShellExecute: no error UI, no async DDE, process handle
    // returned (and closed here).
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        // ERROR_CANCELLED (the prompt declined) is an error like any other.
        if ShellExecuteExW(&mut info).is_err() {
            return false;
        }
        if !info.hProcess.is_invalid() {
            let _ = CloseHandle(info.hProcess);
        }
    }
    true
}

/// The relaunch's arguments, read back by `shell::takeover_pid`.
fn takeover_params(pid: u32) -> String {
    format!("--takeover {pid}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_params_round_trip_through_the_parser() {
        let params = takeover_params(4242);
        assert_eq!(params, "--takeover 4242");
        let args: Vec<String> = params.split(' ').map(str::to_string).collect();
        assert_eq!(dejavu_core::shell::takeover_pid(&args), Some(4242));
    }

    #[test]
    fn is_elevated_is_stable_and_matches_the_token() {
        // Whatever this test process runs as, the cached answer and a fresh read agree.
        assert_eq!(is_elevated(), read_membership());
        assert_eq!(is_elevated(), is_elevated());
    }
}
