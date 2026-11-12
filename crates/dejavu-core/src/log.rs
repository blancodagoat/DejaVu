//! A small rolling text log (port of AppLog.cs). Balloons vanish and games hide them,
//! and a field failure with no trace cannot be debugged. Kept under ~256 KB by halving.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, TryLockError};
use std::time::Duration;

const MAX_BYTES: usize = 256 * 1024;

/// The log path, and the gate every log file operation takes.
static PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Sets (or replaces) the log file path. Writes before the first `init` are dropped.
pub fn init(path: PathBuf) {
    *PATH.lock().unwrap_or_else(PoisonError::into_inner) = Some(path);
}

/// Appends a stamped line to the log. Never fails, never panics.
pub fn write(msg: &str) {
    let gate = PATH.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(path) = gate.as_deref() {
        append(path, msg);
    }
}

/// `write` that gives up after `wait` instead of blocking on the log gate. The panic
/// hook uses it: a panic raised while this thread holds the gate would otherwise
/// deadlock on it. Returns false when the gate stayed busy and the line was dropped.
pub fn try_write(msg: &str, wait: Duration) -> bool {
    let start = std::time::Instant::now();
    loop {
        let gate = match PATH.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                if start.elapsed() >= wait {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        if let Some(path) = gate.as_deref() {
            append(path, msg);
        }
        return true;
    }
}

/// `write` against an explicit path.
pub fn write_to(path: &Path, msg: &str) {
    let _gate = PATH.lock().unwrap_or_else(PoisonError::into_inner);
    append(path, msg);
}

/// The last chunk of the log, cut at a line break, for issue reports.
pub fn tail(max_units: usize) -> String {
    let gate = PATH.lock().unwrap_or_else(PoisonError::into_inner);
    match gate.as_deref() {
        Some(path) => tail_locked(path, max_units),
        None => "(no log)".to_string(),
    }
}

/// `tail` of an explicit path.
pub fn tail_of(path: &Path, max_units: usize) -> String {
    let _gate = PATH.lock().unwrap_or_else(PoisonError::into_inner);
    tail_locked(path, max_units)
}

fn tail_locked(path: &Path, max_units: usize) -> String {
    let Ok(bytes) = fs::read(path) else {
        return "(no log)".to_string();
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut text: &str = &text;
    if crate::text::utf16_len(text) > max_units {
        text = crate::text::tail_utf16(text, max_units);
        if let Some(i) = text.find('\n') {
            text = &text[i + 1..];
        }
    }
    text.trim().to_string()
}

fn append(path: &Path, msg: &str) {
    // Logging must never hurt the app.
    let _ = try_append(path, msg);
}

fn try_append(path: &Path, msg: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let stamp = chrono::Local::now()
        .naive_local()
        .format("%Y-%m-%d %H:%M:%S%.3f");
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(format!("{stamp}  {msg}\r\n").as_bytes())?;

    if fs::metadata(path)?.len() > MAX_BYTES as u64 {
        let bytes = fs::read(path)?;
        let mid = bytes.len() / 2;
        // Cut at a line break so the kept half starts on a whole line (deviation 3).
        let start = match bytes[mid..].iter().position(|&b| b == b'\n') {
            Some(i) => mid + i + 1,
            None => (mid..bytes.len())
                .find(|&i| bytes[i] & 0xC0 != 0x80)
                .unwrap_or(bytes.len()),
        };
        fs::write(path, &bytes[start..])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_dir(name: &str) -> crate::testdir::TestDir {
        crate::testdir::TestDir::adopt(
            std::env::temp_dir().join(format!("dejavu-core-log-{}-{name}", std::process::id())),
        )
    }

    fn is_stamp(s: &str) -> bool {
        // yyyy-MM-dd HH:mm:ss.fff
        let b = s.as_bytes();
        b.len() == 23
            && b.iter().enumerate().all(|(i, &c)| match i {
                4 | 7 => c == b'-',
                10 => c == b' ',
                13 | 16 => c == b':',
                19 => c == b'.',
                _ => c.is_ascii_digit(),
            })
    }

    #[test]
    fn line_format() {
        let guard = tmp_dir("format");
        let path = guard.join("log.txt");
        write_to(&path, "hello");
        let text = fs::read_to_string(&path).unwrap();
        assert!(is_stamp(&text[..23]), "{text:?}");
        assert_eq!(&text[23..], "  hello\r\n");
    }

    #[test]
    fn halves_past_256k() {
        let guard = tmp_dir("halves");
        let path = guard.join("log.txt");
        let msg = "é".repeat(100);
        for _ in 0..3000 {
            write_to(&path, &msg);
        }
        let bytes = fs::read(&path).unwrap();
        let line = 23 + 2 + msg.len() + 2;
        assert!(bytes.len() <= 262144 + line, "{}", bytes.len());
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.as_bytes()[0].is_ascii_digit());
        assert!(text.lines().all(|l| is_stamp(&l[..23])));
    }

    #[test]
    fn tail_missing_is_no_log() {
        let guard = tmp_dir("missing");
        let missing = guard.join("log.txt");
        assert_eq!(tail_of(&missing, 10), "(no log)");
    }

    #[test]
    fn tail_cuts_after_newline() {
        let dir = tmp_dir("tail");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.txt");
        fs::write(&path, "aaa\nbbb\nccc").unwrap();
        assert_eq!(tail_of(&path, 6), "ccc");
        fs::write(&path, "abcdef").unwrap();
        assert_eq!(tail_of(&path, 3), "def");
        fs::write(&path, "  x \n").unwrap();
        assert_eq!(tail_of(&path, 100), "x");
    }

    #[test]
    fn try_write_gives_up_while_gate_is_held() {
        let held = PATH.lock().unwrap_or_else(PoisonError::into_inner);
        let start = std::time::Instant::now();
        assert!(!try_write("x", Duration::from_millis(30)));
        assert!(start.elapsed() >= Duration::from_millis(30));
        drop(held);
        assert!(try_write("x", Duration::from_millis(30)));
    }

    #[test]
    fn write_never_panics_on_bad_dir() {
        let dir = tmp_dir("bad");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        fs::write(&file, "x").unwrap();
        write_to(&file.join("sub").join("log.txt"), "x");
    }
}
