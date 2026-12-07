//! Builds the failure report for a failure balloon's click (`IssueReport.Open`) and for
//! Settings > About's two report buttons.
//!
//! Offered only from failure balloons and Settings, never on a timer and never on first
//! run. The app builds a short scrubbed report; the shell thread copies it to the
//! clipboard and opens the DejaVu Discord (#support) or a pre-filled GitHub issue. The
//! user reads it and posts it, or doesn't: nothing is sent by the app.

use dejavu_core::{issue, log};
use dejavu_win::com::spawn_mta;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::{OSVERSIONINFOEXW, OSVERSIONINFOW};
use windows::Win32::System::WindowsProgramming::GetUserNameW;
use windows::Win32::UI::Shell::{FOLDERID_Profile, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::PWSTR;

/// Builds the report off the UI thread (the log read and the AV1 probe), then hands
/// it to the shell thread. Reporting must never hurt the app: every failure is dropped.
pub fn open(context: &str) {
    let context = context.to_owned();
    spawn_mta("DejaVu issue report", move || {
        let report = issue::build_report(
            &context,
            &environment(),
            &log::tail(issue::MAX_LOG),
            &profile_dir(),
            &user_name(),
        );
        crate::ui::post(move || crate::ui::report_ready(&report));
    });
}

/// Settings > About > Report on GitHub: the same report for the clipboard, and a new-issue
/// URL with the bug template filled in. The user posts it from the browser (a GitHub
/// account is needed; Discord is the other button).
pub fn open_github() {
    spawn_mta("DejaVu GitHub report", move || {
        let (environment, profile, user) = (environment(), profile_dir(), user_name());
        let tail = log::tail(issue::MAX_LOG);
        let url = issue::github_issue_url(&environment, &tail, &profile, &user);
        let report =
            issue::build_report("Report from Settings", &environment, &tail, &profile, &user);
        crate::ui::post(move || crate::ui::github_report_ready(&url, &report));
    });
}

/// The report's environment line (the AV1 probe may take a moment: never on the UI thread).
fn environment() -> String {
    issue::environment(
        env!("CARGO_PKG_VERSION"),
        windows_version(),
        dejavu_win::engine::av1_available(),
        dejavu_win::engine::av1_rejected(),
    )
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
