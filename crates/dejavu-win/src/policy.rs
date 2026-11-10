//! The capture-policy thread (stage 4, profiles lane).
//!
//! One `DejaVu policy` thread per buffer. Every [`POLICY_POLL`], or at once on
//! [`wake`], it reads the foreground process and keeps the buffer's game pid. It owns
//! no COM objects and takes no buffer lock: process queries only, and restarts go
//! through `ReplayBuffer::policy_restart`.

use std::sync::{Condvar, Mutex, PoisonError, Weak};
use std::time::Duration;

use dejavu_core::profiles::pick_game_pid;

use crate::buffer::{Inner, ReplayBuffer};
use crate::com::{lock, spawn_mta};
use crate::native;

/// How often the policy looks at the foreground when nothing wakes it.
pub const POLICY_POLL: Duration = Duration::from_secs(2);

/// The wake-up flag. Shared with the buffer through an `Arc`, so the thread waits
/// without keeping the buffer alive.
#[derive(Default)]
pub(crate) struct Wake {
    woken: Mutex<bool>,
    cv: Condvar,
}

impl Wake {
    fn notify(&self) {
        *lock(&self.woken) = true;
        self.cv.notify_all();
    }

    /// Waits up to `d` or until notified, and clears the flag.
    fn wait(&self, d: Duration) {
        let mut woken = lock(&self.woken);
        if !*woken {
            woken = self
                .cv
                .wait_timeout(woken, d)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *woken = false;
    }
}

/// Starts the policy thread. It ends once the buffer is dropped or shut down.
pub(crate) fn spawn(inner: Weak<Inner>) {
    spawn_mta("DejaVu policy", move || {
        loop {
            let Some(strong) = inner.upgrade() else {
                return;
            };
            let wake = strong.policy_wake.clone();
            let buffer = ReplayBuffer::from_inner(strong);
            if buffer.closed() {
                return;
            }
            // Per poll: one panic costs one poll, not the thread.
            dejavu_core::panic::contained("policy", || poll(&buffer));
            drop(buffer);
            wake.wait(POLICY_POLL);
        }
    });
}

/// Polls now instead of at the next tick.
pub(crate) fn wake(inner: &Inner) {
    inner.policy_wake.notify();
}

fn poll(buffer: &ReplayBuffer) {
    let own = std::process::id();
    let fg = buffer.foreground_pid();
    // The snapshot only when a name can matter.
    let name = if fg != 0 && fg != own {
        native::process_name(fg)
    } else {
        None
    };
    let excluded = buffer.game_excluded(&buffer.config());
    let pid = pick_game_pid(fg, own, name.as_deref(), &excluded);
    // Sticky: DejaVu, the shell or an excluded app taking focus keeps the last game.
    if pid != 0 {
        buffer.set_game_pid(pid);
    }
}
