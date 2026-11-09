//! Opens the prefilled GitHub issue for a failure balloon (`IssueReport.Open`).
//!
//! Offered only from failure balloons, never on a timer and never on first run. The app
//! builds the URL and hands it to the browser; the user reviews and submits it there,
//! or closes the tab.

use dejavu_core::{issue, log};
use dejavu_win::com::spawn_mta;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{OSVERSIONINFOEXW, OSVERSIONINFOW};
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use windows::Win32::UI::Shell::{
    FOLDERID_Profile, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Builds the report off the UI thread (the log read and the AV1 probe), then opens it
/// from the shell thread. Reporting must never hurt the app: every failure is dropped.
pub fn open(context: &str) {
    let context = context.to_owned();
    spawn_mta("DejaVu issue report", move || {
        let environment = issue::environment(
            env!("CARGO_PKG_VERSION"),
            windows_version(),
            dejavu_win::engine::av1_available(),
            dejavu_win::engine::av1_rejected(),
        );
        let url = issue::build_url(
            &context,
            &environment,
            &log::tail(issue::MAX_LOG),
            &profile_dir(),
            &user_name(),
        );
        crate::ui::post(move || {
            let r = unsafe {
                ShellExecuteW(
                    None,
                    PCWSTR::null(),
                    &HSTRING::from(url),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if r.0 as isize <= 32 {
                log::write("issue report could not open the browser");
            }
        });
    });
}

/// `Environment.OSVersion.Version`: the real version (no manifest shim), with the
/// service pack as the revision.
fn windows_version() -> [u32; 4] {
    let mut v = OSVERSIONINFOEXW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOEXW>() as u32,
        ..Default::default()
    };
    // RtlGetVersion fills the EX layout when its size says so.
    if unsafe { RtlGetVersion(&mut v as *mut OSVERSIONINFOEXW as *mut OSVERSIONINFOW) }.is_err() {
        return [0; 4];
    }
    let revision = (u32::from(v.wServicePackMajor) << 16) | u32::from(v.wServicePackMinor);
    [
        v.dwMajorVersion,
        v.dwMinorVersion,
        v.dwBuildNumber,
        revision,
    ]
}

/// `Environment.GetFolderPath(UserProfile)`, or empty.
fn profile_dir() -> String {
    unsafe { SHGetKnownFolderPath(&FOLDERID_Profile, KF_FLAG_DEFAULT, None) }
        .map(|p| unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        })
        .unwrap_or_default()
}

/// `Environment.UserName`, or empty.
fn user_name() -> String {
    let mut buf = [0u16; 257];
    let mut len = buf.len() as u32;
    match unsafe { GetUserNameW(Some(PWSTR(buf.as_mut_ptr())), &mut len) } {
        // `len` counts the terminating NUL.
        Ok(()) => String::from_utf16_lossy(&buf[..(len as usize).saturating_sub(1).min(buf.len())]),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_values_are_sane() {
        let [major, _, build, _] = windows_version();
        assert!(major >= 10, "{major}");
        assert!(build >= 19041, "{build}");
        let user = user_name();
        assert!(!user.is_empty());
        assert!(!user.contains('\0'));
        let profile = profile_dir();
        assert!(std::path::Path::new(&profile).is_dir(), "{profile}");
    }
}
