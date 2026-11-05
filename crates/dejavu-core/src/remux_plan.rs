//! Remux planning (port of `Mp4Concat.cs` `WriteAll` planning and the
//! `MuxParallel` merge order).

/// What a source reader holds, as `WriteAll` probes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub has_video: bool,
    /// `MF_MT_SUBTYPE` GUID.
    pub subtype: u128,
    /// `MF_MT_FRAME_SIZE` (width << 32 | height).
    pub frame_size: u64,
    pub has_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcatPlan {
    /// The last reader with video; its format wins.
    pub newest: Option<usize>,
    pub include: Vec<bool>,
    /// Older segments dropped for a different video format.
    pub dropped: usize,
    /// The first included reader with audio declares the audio stream.
    pub audio_from: Option<usize>,
}

pub fn plan_concat(r: &[StreamInfo]) -> ConcatPlan {
    let newest = r.iter().rposition(|m| m.has_video);
    let include: Vec<bool> = r
        .iter()
        .map(|m| {
            !m.has_video
                || newest
                    .is_none_or(|n| m.subtype == r[n].subtype && m.frame_size == r[n].frame_size)
        })
        .collect();
    let dropped = include.iter().filter(|&&i| !i).count();
    let audio_from = (0..r.len()).find(|&i| include[i] && r[i].has_audio);
    ConcatPlan {
        newest,
        include,
        dropped,
        audio_from,
    }
}

/// Shifts each file's samples past the end of the previous files.
#[derive(Debug, Default)]
pub struct Retimer {
    offset: i64,
    file_end: i64,
}

impl Retimer {
    /// Returns the output time; `duration` is 0 when the sample has none.
    pub fn sample(&mut self, time: i64, duration: i64) -> i64 {
        self.file_end = self.file_end.max(time + duration);
        time + self.offset
    }

    pub fn end_file(&mut self) {
        self.offset += self.file_end;
        self.file_end = 0;
    }
}

/// `MuxParallel` interleave: `None` when both streams ended; ties go to video.
pub fn mux_take_video(video: Option<i64>, audio: Option<i64>) -> Option<bool> {
    match (video, audio) {
        (None, None) => None,
        (Some(v), Some(a)) => Some(v <= a),
        (v, _) => Some(v.is_some()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264: u128 = 0x3436_3248_0000_0010_8000_00AA_0038_9B71;
    const A: u64 = (1920 << 32) | 1080;
    const B: u64 = (2560 << 32) | 1440;

    fn v(frame_size: u64, has_audio: bool) -> StreamInfo {
        StreamInfo {
            has_video: true,
            subtype: H264,
            frame_size,
            has_audio,
        }
    }

    #[test]
    fn plan_drops_older_format() {
        let p = plan_concat(&[v(A, false), v(B, false), v(B, true)]);
        assert_eq!(p.newest, Some(2));
        assert_eq!(p.include, vec![false, true, true]);
        assert_eq!(p.dropped, 1);
        assert_eq!(p.audio_from, Some(2));
    }

    #[test]
    fn plan_keeps_audio_only_and_handles_empty() {
        let audio_only = StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            has_audio: true,
        };
        let p = plan_concat(&[audio_only, v(B, false)]);
        assert_eq!(p.newest, Some(1));
        assert_eq!(p.include, vec![true, true]);
        assert_eq!(p.dropped, 0);
        assert_eq!(p.audio_from, Some(0));

        let p = plan_concat(&[]);
        assert_eq!(p.newest, None);
        assert!(p.include.is_empty());
        assert_eq!(p.audio_from, None);
    }

    #[test]
    fn plan_without_video_includes_all() {
        let a = StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            has_audio: false,
        };
        let p = plan_concat(&[a, a]);
        assert_eq!(p.newest, None);
        assert_eq!(p.include, vec![true, true]);
        assert_eq!(p.audio_from, None);
    }

    #[test]
    fn retimer_offsets_by_file_end() {
        let mut r = Retimer::default();
        assert_eq!(r.sample(0, 10), 0);
        assert_eq!(r.sample(10, 10), 10);
        r.end_file();
        assert_eq!(r.sample(0, 10), 20);
        // Out-of-order samples: the file end is the max, not the last.
        assert_eq!(r.sample(30, 5), 50);
        assert_eq!(r.sample(15, 0), 35);
        r.end_file();
        assert_eq!(r.sample(0, 0), 55);
    }

    #[test]
    fn mux_order_ties_to_video() {
        assert_eq!(mux_take_video(Some(5), Some(5)), Some(true));
        assert_eq!(mux_take_video(Some(4), Some(5)), Some(true));
        assert_eq!(mux_take_video(Some(6), Some(5)), Some(false));
        assert_eq!(mux_take_video(Some(6), None), Some(true));
        assert_eq!(mux_take_video(None, Some(1)), Some(false));
        assert_eq!(mux_take_video(None, None), None);
    }
}
