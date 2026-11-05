//! Audible save feedback (port of SaveChime.cs). Balloons are suppressed exactly when
//! this app matters (Focus Assist's "when I'm playing a game" default), so the chime is
//! the only confirmation a fullscreen player gets.

use std::sync::OnceLock;

use dejavu_core::chime::{FAILURE, SUCCESS, wav};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

// Static: SND_ASYNC plays straight from this memory after PlaySoundW returns.
static SAVED: OnceLock<Vec<u8>> = OnceLock::new();
static FAILED: OnceLock<Vec<u8>> = OnceLock::new();

/// Two ascending notes: a clip was saved.
pub fn success() {
    play(SAVED.get_or_init(|| wav(&SUCCESS)));
}

/// One low buzz: the save failed.
pub fn failure() {
    play(FAILED.get_or_init(|| wav(&FAILURE)));
}

fn play(sound: &'static [u8]) {
    // No audio device just means no chime; the clip itself is unaffected.
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(sound.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}
