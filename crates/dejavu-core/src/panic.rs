//! The one panic wrapper every spawned thread, callback and worker runs under.

use std::any::Any;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

thread_local! {
    static CONTAINED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f`, catching any panic: logs `{what} panicked: {payload}` and returns `None`.
/// While `f` runs, `is_contained()` is true on this thread.
pub fn contained<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    let outer = CONTAINED.with(|c| c.replace(true));
    let result = catch_unwind(AssertUnwindSafe(f));
    CONTAINED.with(|c| c.set(outer));
    match result {
        Ok(r) => Some(r),
        Err(payload) => {
            crate::log::write(&format!("{what} panicked: {}", payload_text(&*payload)));
            None
        }
    }
}

/// True while this thread is inside `contained`.
pub fn is_contained() -> bool {
    CONTAINED.with(Cell::get)
}

/// The text of a panic payload (`&str` or `String`), for logs and error dialogs.
pub fn payload_text(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(non-string panic payload)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contained_swallows_panic() {
        assert_eq!(contained("t", || 5), Some(5));
        assert_eq!(contained("t", || -> i32 { panic!("x") }), None);
        assert!(!is_contained());
        assert!(contained("t", is_contained).unwrap());
        assert!(!is_contained());
    }
}
