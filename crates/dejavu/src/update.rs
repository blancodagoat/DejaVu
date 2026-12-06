//! The update check, the opt-in background notifier and the scoop self-update
//! (UpdateCheck.cs, UpdateNotifier.cs with ScoopInstall).
//!
//! User-initiated by default: the app never phones home on its own. With "Notify about
//! new versions" on, one request to the project's GitHub releases API shortly after launch and every
//! six hours after. A failed check, a 403 or 429 rate limit included, stays quiet and the next
//! one simply tries again.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::time::Duration;

use dejavu_core::{log, shell, version};
use dejavu_win::paths;
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WINHTTP_QUERY_STATUS_TEXT,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR, w};

/// A version and the release page it was found on.
pub type Found = version::Release;

const HOST: &str = version::RELEASES_API_HOST;
const PATH: &str = version::RELEASES_API_PATH;
/// HttpClient's 10 s, applied to each WinHTTP phase.
const HTTP_TIMEOUT_MS: i32 = 10_000;
/// Ten releases are at most a few hundred KB; anything near this is not the API answering.
const MAX_BODY: usize = 16 << 20;
const FIRST_CHECK: Duration = Duration::from_secs(2 * 60);
const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// The newest release above this build, with its page URL, or `None` when up to date.
/// Every failure (proxy, TLS inspection, rate limit, plain block) is an `Err` carrying
/// the reason, which beats a generic "try again later".
pub fn find_newer() -> Result<Option<Found>, String> {
    let json = get(HOST, PATH)?;
    version::parse_newest(&json, version::current(env!("CARGO_PKG_VERSION")))
}

/// A WinHTTP handle, closed on drop.
struct Handle(*mut c_void);

impl Handle {
    fn new(h: *mut c_void) -> Result<Handle, String> {
        if h.is_null() {
            Err(windows::core::Error::from_thread().message())
        } else {
            Ok(Handle(h))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn message(e: windows::core::Error) -> String {
    e.message()
}

/// An HTTPS GET with the system proxy (as 1.4's HttpClient used), the generic User-Agent
/// `DejaVu-update-check` and the headers GitHub's REST API asks for; it sends no token.
/// A non-2xx answer is an `Err` worded as `EnsureSuccessStatusCode`'s.
fn get(host: &str, path: &str) -> Result<String, String> {
    unsafe {
        let session = Handle::new(WinHttpOpen(
            &HSTRING::from(version::RELEASES_USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(
            session.0,
            HTTP_TIMEOUT_MS,
            HTTP_TIMEOUT_MS,
            HTTP_TIMEOUT_MS,
            HTTP_TIMEOUT_MS,
        )
        .map_err(message)?;
        let connect = Handle::new(WinHttpConnect(
            session.0,
            &HSTRING::from(host),
            INTERNET_DEFAULT_HTTPS_PORT,
            0,
        ))?;
        let request = Handle::new(WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let headers: Vec<u16> = version::RELEASES_API_HEADERS.encode_utf16().collect();
        WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0).map_err(message)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(message)?;

        let mut code = 0u32;
        let mut len = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut code as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
        .map_err(message)?;
        if !(200..300).contains(&code) {
            let mut text = [0u16; 256];
            let mut len = size_of_val(&text) as u32;
            let reason = match WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_TEXT,
                PCWSTR::null(),
                Some(text.as_mut_ptr() as *mut c_void),
                &mut len,
                std::ptr::null_mut(),
            ) {
                Ok(()) => String::from_utf16_lossy(&text[..(len as usize / 2).min(text.len())]),
                Err(_) => String::new(),
            };
            return Err(status_error(code, &reason));
        }

        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request.0, &mut available).map_err(message)?;
            if available == 0 {
                break;
            }
            if body.len() + available as usize > MAX_BODY {
                return Err("The response is too large.".into());
            }
            let start = body.len();
            body.resize(start + available as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                body[start..].as_mut_ptr() as *mut c_void,
                available,
                &mut read,
            )
            .map_err(message)?;
            body.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&body);
        Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
    }
}

/// `HttpResponseMessage.EnsureSuccessStatusCode`'s message. A blank reason phrase falls
/// back to the standard description, as `ReasonPhrase` does; with none, the code alone.
fn status_error(code: u32, reason: &str) -> String {
    let reason = match reason.trim() {
        "" => standard_reason(code),
        r => r,
    };
    if reason.is_empty() {
        format!("Response status code does not indicate success: {code}.")
    } else {
        format!("Response status code does not indicate success: {code} ({reason}).")
    }
}

/// The reason phrases the releases API can plausibly answer with.
fn standard_reason(code: u32) -> &'static str {
    match code {
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        410 => "Gone",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The opt-in background check. Each found version notifies once; failures are silent,
/// because a blocked proxy or an offline evening must not toast every cycle. Dropping
/// it stops the thread without waiting for a check in flight.
pub struct Notifier {
    _stop: Sender<()>,
}

type Check = Arc<dyn Fn() -> Result<Option<Found>, String> + Send + Sync>;
type Enabled = Arc<dyn Fn() -> bool + Send + Sync>;
type Announce = Arc<dyn Fn((u32, u32, u32), String) + Send + Sync>;

impl Notifier {
    /// Starts `DejaVu update notifier`: the first check after 2 minutes, then every
    /// 6 hours, each skipped while `enabled()` (read live) is false.
    pub fn start(enabled: Enabled, announce: Announce) -> Notifier {
        Notifier::start_with(
            FIRST_CHECK,
            INTERVAL,
            Arc::new(find_newer),
            enabled,
            announce,
        )
    }

    fn start_with(
        first: Duration,
        interval: Duration,
        check: Check,
        enabled: Enabled,
        announce: Announce,
    ) -> Notifier {
        let (stop, stopped) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("DejaVu update notifier".into())
            .spawn(move || {
                dejavu_core::panic::contained("DejaVu update notifier", || {
                    let mut announced: Option<(u32, u32, u32)> = None;
                    let mut wait = first;
                    loop {
                        match stopped.recv_timeout(wait) {
                            Err(RecvTimeoutError::Timeout) => {}
                            _ => return,
                        }
                        wait = interval;
                        dejavu_core::panic::contained("DejaVu update check", || {
                            if !enabled() {
                                return;
                            }
                            // Silent by design; the manual menu check is the loud path.
                            let Ok(Some((version, url))) = check() else {
                                return;
                            };
                            let running = matches!(stopped.try_recv(), Err(TryRecvError::Empty));
                            if running && announced != Some(version) {
                                announced = Some(version);
                                announce(version, url);
                            }
                        });
                    }
                });
            });
        if let Err(e) = spawned {
            log::write(&format!("update notifier failed to start: {e}"));
        }
        Notifier { _stop: stop }
    }
}

/// Runs the whole scoop update in a visible terminal and relaunches the app when done
/// (`ScoopInstall.RunUpdateAndRelaunch`). The caller must quit the app right after.
pub fn run_scoop_update_and_relaunch() -> Result<(), String> {
    let args = shell::scoop_relaunch_args(&paths::exe_path(), std::process::id());
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::null(),
            w!("powershell.exe"),
            &HSTRING::from(args),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // Above 32 is success; otherwise the thread's last error says why.
    if r.0 as isize > 32 {
        Ok(())
    } else {
        Err(windows::core::Error::from_thread().message())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn status_errors_read_like_http_client() {
        assert_eq!(
            status_error(403, "Forbidden"),
            "Response status code does not indicate success: 403 (Forbidden)."
        );
        assert_eq!(
            status_error(403, ""),
            "Response status code does not indicate success: 403 (Forbidden)."
        );
        assert_eq!(
            status_error(429, "rate limited"),
            "Response status code does not indicate success: 429 (rate limited)."
        );
        assert_eq!(
            status_error(599, " "),
            "Response status code does not indicate success: 599."
        );
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    type Log = Arc<Mutex<Vec<((u32, u32, u32), String)>>>;

    fn notifier(
        answers: Vec<Result<Option<Found>, String>>,
        enabled: Arc<AtomicBool>,
    ) -> (Notifier, Log, Arc<AtomicUsize>) {
        let answers = Arc::new(Mutex::new(answers));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen: Log = Arc::default();
        let (c, s) = (calls.clone(), seen.clone());
        let n = Notifier::start_with(
            Duration::from_millis(20),
            Duration::from_millis(20),
            Arc::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
                let mut a = answers.lock().unwrap();
                if a.is_empty() { Ok(None) } else { a.remove(0) }
            }),
            Arc::new(move || enabled.load(Ordering::SeqCst)),
            Arc::new(move |v, u| s.lock().unwrap().push((v, u))),
        );
        (n, seen, calls)
    }

    #[test]
    fn notifier_announces_each_version_once_and_errors_silently() {
        let found = |v: (u32, u32, u32)| Ok(Some((v, format!("u{}", v.2))));
        let (n, seen, calls) = notifier(
            vec![
                Err("offline".into()),
                found((2, 0, 0)),
                found((2, 0, 0)),
                Ok(None),
                found((2, 0, 1)),
            ],
            Arc::new(AtomicBool::new(true)),
        );
        wait_until("five checks", || calls.load(Ordering::SeqCst) >= 6);
        drop(n);
        assert_eq!(
            *seen.lock().unwrap(),
            [((2, 0, 0), "u0".to_string()), ((2, 0, 1), "u1".to_string())]
        );
    }

    #[test]
    fn notifier_skips_while_disabled_and_stops_on_drop() {
        let enabled = Arc::new(AtomicBool::new(false));
        let (n, seen, calls) = notifier(vec![Ok(Some(((9, 0, 0), "x".into())))], enabled.clone());
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a disabled tick never checks"
        );
        enabled.store(true, Ordering::SeqCst);
        wait_until("an announce", || !seen.lock().unwrap().is_empty());
        drop(n);
        std::thread::sleep(Duration::from_millis(60));
        let after = calls.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(calls.load(Ordering::SeqCst), after, "no checks after stop");
    }

    #[test]
    fn notifier_survives_a_panicking_check() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let n = Notifier::start_with(
            Duration::from_millis(10),
            Duration::from_millis(10),
            Arc::new(move || {
                if c.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("check blew up");
                }
                Ok(None)
            }),
            Arc::new(|| true),
            Arc::new(|_, _| {}),
        );
        wait_until("a second check", || calls.load(Ordering::SeqCst) >= 2);
        drop(n);
    }

    /// The request targets GitHub's API with the 10 releases 1.5 asks for, the headers it
    /// documents and a User-Agent that names nothing about the user or the machine.
    #[test]
    fn requests_the_github_releases_list() {
        assert_eq!(HOST, "api.github.com");
        assert_eq!(PATH, "/repos/blancodagoat/DejaVu/releases?per_page=10");
        let src = include_str!("update.rs");
        assert!(src.contains("&HSTRING::from(version::RELEASES_USER_AGENT),"));
        assert!(src.contains("Some(&headers), None, 0, 0, 0)"));
        assert!(
            !src.contains(concat!("Author", "ization:")),
            "the check sends no token"
        );
        assert_eq!(version::RELEASES_USER_AGENT, "DejaVu-update-check");
        let headers: Vec<&str> = version::RELEASES_API_HEADERS.split("\r\n").collect();
        assert_eq!(
            headers,
            [
                "Accept: application/vnd.github+json",
                "X-GitHub-Api-Version: 2022-11-28"
            ]
        );
    }

    /// GitHub's rate limits (403 and 429) are plain failures: the notifier stays quiet and
    /// asks again next cycle, the manual check reports them.
    #[test]
    fn rate_limits_are_ordinary_failures() {
        assert_eq!(
            status_error(403, "rate limit exceeded"),
            "Response status code does not indicate success: 403 (rate limit exceeded)."
        );
        let (n, seen, calls) = notifier(
            vec![
                Err(status_error(403, "")),
                Err(status_error(429, "")),
                Ok(Some(((9, 0, 0), "u".into()))),
            ],
            Arc::new(AtomicBool::new(true)),
        );
        wait_until("three checks", || calls.load(Ordering::SeqCst) >= 3);
        drop(n);
        assert_eq!(*seen.lock().unwrap(), [((9, 0, 0), "u".to_string())]);
    }

    /// The settings page and the failure balloon name the host the check really asks.
    #[test]
    fn the_ui_names_the_host_it_asks() {
        let settings = include_str!("../ui/settings.slint");
        let ui = include_str!("ui.rs");
        for text in [settings, ui] {
            assert!(!text.contains("git.blancodagoat.dev"));
            assert!(!text.contains("gitlab"));
        }
        assert!(settings.contains(
            "Checks github.com a few times a day, which means that server sees your IP. Off (the default), the app never phones home."
        ));
        assert!(settings.contains("Asks github.com once, now."));
        assert!(ui.contains("\"Couldn't reach {}: {e}\", version::RELEASES_HOST"));
    }

    /// Live, read-only: one GET of the public releases list, never a write.
    #[test]
    #[ignore = "network"]
    fn live_releases_parse() {
        match find_newer() {
            Ok(found) => println!("find_newer: {found:?}"),
            Err(e) => println!("SKIP: no network: {e}"),
        }
    }

    /// Live, read-only: a GET of a missing API path reads as HttpClient's status error.
    #[test]
    #[ignore = "network"]
    fn live_status_error() {
        match get(HOST, "/repos/blancodagoat/DejaVu/no-such-endpoint") {
            Err(e) if e.contains("does not indicate success") => {
                assert!(
                    e.starts_with("Response status code does not indicate success: 404"),
                    "{e}"
                );
                println!("{e}");
            }
            other => println!("SKIP: no network: {other:?}"),
        }
    }
}
