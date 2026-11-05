//! The save chime's audio (port of SaveChime.cs `Build`). Balloons are suppressed
//! exactly when this app matters (Focus Assist's "when I'm playing a game" default), so
//! the chime is the only confirmation a fullscreen player gets. Synthesized, so there is
//! no sound asset to ship or lose.

/// Two ascending notes for a saved clip, as `(hz, ms)`.
pub const SUCCESS: [(u32, u32); 2] = [(660, 90), (990, 140)];
/// One low buzz for a failure.
pub const FAILURE: [(u32, u32); 1] = [(220, 200)];

const RATE: u32 = 44100;

/// A 44.1 kHz mono 16-bit PCM WAV file of `notes`, played back to back.
pub fn wav(notes: &[(u32, u32)]) -> Vec<u8> {
    let mut pcm: Vec<i16> = Vec::new();
    for &(hz, ms) in notes {
        let count = RATE * ms / 1000;
        for i in 0..count {
            // Linear fade over each note keeps the seams and the tail click-free.
            let fade = 1.0 - i as f64 / count as f64;
            let phase = 2.0 * std::f64::consts::PI * hz as f64 * i as f64 / RATE as f64;
            // `as` truncates toward zero, like C#'s (short) cast.
            pcm.push((phase.sin() * 9000.0 * fade) as i16);
        }
    }

    let bytes = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + bytes as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + bytes).to_le_bytes());
    w.extend_from_slice(b"WAVE");
    w.extend_from_slice(b"fmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes()); // bytes/sec
    w.extend_from_slice(&2u16.to_le_bytes()); // block align
    w.extend_from_slice(&16u16.to_le_bytes()); // bits
    w.extend_from_slice(b"data");
    w.extend_from_slice(&bytes.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32le(b: &[u8]) -> u32 {
        u32::from_le_bytes(b.try_into().unwrap())
    }
    fn u16le(b: &[u8]) -> u16 {
        u16::from_le_bytes(b.try_into().unwrap())
    }
    fn i16le(b: &[u8]) -> i16 {
        i16::from_le_bytes(b.try_into().unwrap())
    }
    /// Sample `i` of the data chunk.
    fn i16le_at(w: &[u8], i: usize) -> i16 {
        i16le(&w[44 + i * 2..46 + i * 2])
    }
    fn samples(w: &[u8]) -> impl Iterator<Item = i16> + '_ {
        w[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
    }

    #[test]
    fn success_layout() {
        let w = wav(&SUCCESS);
        assert_eq!(w.len(), 44 + 20286);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32le(&w[4..8]), 36 + 20286);
        assert_eq!(&w[8..16], b"WAVEfmt ");
        assert_eq!(u32le(&w[16..20]), 16);
        assert_eq!(u16le(&w[20..22]), 1);
        assert_eq!(u16le(&w[22..24]), 1);
        assert_eq!(u32le(&w[24..28]), 44100);
        assert_eq!(u32le(&w[28..32]), 88200);
        assert_eq!(u16le(&w[32..34]), 2);
        assert_eq!(u16le(&w[34..36]), 16);
        assert_eq!(&w[36..40], b"data");
        assert_eq!(u32le(&w[40..44]), 20286);
    }

    #[test]
    fn failure_layout() {
        assert_eq!(wav(&FAILURE).len(), 44 + 17640);
    }

    #[test]
    fn samples_are_faded_and_bounded() {
        let w = wav(&SUCCESS);
        assert_eq!(i16le(&w[44..46]), 0);
        assert!(samples(&w).all(|s| s.abs() <= 9000));
        // The end of note 1 is faded out.
        assert!(i16le_at(&w, 3968).abs() < 50);
        // Note 2 starts fresh at phase 0.
        assert_eq!(i16le_at(&w, 3969), 0);
        // Something is actually audible.
        assert!(samples(&w).any(|s| s.abs() > 8000));
    }

    #[test]
    fn sample_matches_the_csharp_formula() {
        let w = wav(&SUCCESS);
        let i = 100usize;
        let expect = ((2.0 * std::f64::consts::PI * 660.0 * i as f64 / 44100.0).sin()
            * 9000.0
            * (1.0 - i as f64 / 3969.0)) as i16;
        assert_eq!(i16le_at(&w, i), expect);
    }
}
