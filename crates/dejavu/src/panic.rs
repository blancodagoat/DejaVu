//! The process panic hook (1.4's AppDomain/ThreadException logging half of `Report`).
//!
//! It only logs. Showing UI or exiting here is unsafe: a modal loop inside the hook could
//! re-enter a WndProc mid-panic, and a second panic aborts. The dialog half of `Report`
//! lives in the WndProc wrapper (`ui`), after the unwind has been caught.

use std::backtrace::Backtrace;
use std::time::Duration;

/// How long the hook waits for the log gate. A panic raised while this thread holds the
/// gate would deadlock on it; the line is dropped instead.
const LOG_WAIT: Duration = Duration::from_millis(500);

pub fn install() {
    std::panic::set_hook(Box::new(|info| {
        // `contained` logs its own `{what} panicked: …` line.
        if dejavu_core::panic::is_contained() {
            return;
        }
        let backtrace = Backtrace::force_capture();
        dejavu_core::log::try_write(&format!("unhandled: {info}\n{backtrace}"), LOG_WAIT);
    }));
}
