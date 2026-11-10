//! Remux planning (port of `Mp4Concat.cs` `WriteAll` planning and the
//! `MuxParallel` merge order).

use std::ops::Range;

/// What a source reader holds, as `WriteAll` probes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub has_video: bool,
    /// `MF_MT_SUBTYPE` GUID.
    pub subtype: u128,
    /// `MF_MT_FRAME_SIZE` (width << 32 | height).
    pub frame_size: u64,
    pub has_audio: bool,
    /// The video is HDR (10-bit or PQ/HLG). HDR and SDR never share a clip.
    pub hdr: bool,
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

/// The selected segments as contiguous runs of one video format (subtype and frame
/// size), oldest first; each run becomes its own pass-through clip, so a format change
/// mid-buffer (a zero-frame fallback to the main display, a resolution change, a window
/// resize) never drops the footage before it. A segment without video has no format:
/// it joins the run it sits in, or the first run when it leads.
pub fn split_runs(r: &[StreamInfo]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut format: Option<(u128, u64, bool)> = None;
    for (i, m) in r.iter().enumerate() {
        let this = m.has_video.then_some((m.subtype, m.frame_size, m.hdr));
        match runs.last_mut() {
            Some(run) if this.is_none() || format.is_none() || this == format => run.end = i + 1,
            _ => runs.push(i..i + 1),
        }
        if this.is_some() {
            format = this;
        }
    }
    runs
}

/// Why a save holds more than one clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunSplit {
    /// At least one seam changed the frame size.
    Size,
    /// No size change, but a seam switched between HDR and SDR.
    Hdr,
    /// Only the codec changed.
    Format,
}

/// `None` for one run or none.
pub fn split_reason(r: &[StreamInfo], runs: &[Range<usize>]) -> Option<RunSplit> {
    if runs.len() < 2 {
        return None;
    }
    let size = |run: &Range<usize>| {
        r[run.clone()]
            .iter()
            .find(|m| m.has_video)
            .map(|m| m.frame_size)
    };
    let sizes: Vec<_> = runs.iter().map(size).collect();
    if sizes.windows(2).any(|w| w[0] != w[1]) {
        Some(RunSplit::Size)
    } else {
        let hdrs: Vec<_> = runs
            .iter()
            .map(|run| r[run.clone()].iter().find(|m| m.has_video).map(|m| m.hdr))
            .collect();
        if hdrs.windows(2).any(|w| w[0] != w[1]) {
            Some(RunSplit::Hdr)
        } else {
            Some(RunSplit::Format)
        }
    }
}

/// The balloon text of a save that split into `total` clips, `written` of them saved.
pub fn runs_text(written: usize, total: usize, split: Option<RunSplit>) -> String {
    let why = match split {
        Some(RunSplit::Size) | None => "the capture size changed",
        Some(RunSplit::Hdr) => "the recording switched between HDR and SDR",
        Some(RunSplit::Format) => "the capture format changed",
    };
    if written >= total {
        format!("Saved {total} clips: {why}.")
    } else {
        format!(
            "Saved {written} of {total} clips: {why}. {} could not be written.",
            total - written
        )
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
            hdr: false,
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
            hdr: false,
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
            hdr: false,
        };
        let p = plan_concat(&[a, a]);
        assert_eq!(p.newest, None);
        assert_eq!(p.include, vec![true, true]);
        assert_eq!(p.audio_from, None);
    }

    const HEVC: u128 = 0x4356_4548_0000_0010_8000_00AA_0038_9B71;

    fn audio_only() -> StreamInfo {
        StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            has_audio: true,
            hdr: false,
        }
    }

    #[test]
    fn runs_split_on_every_format_change() {
        // A-B-A: a fallback to the main display and back is three clips, not one.
        let r = [
            v(A, false),
            v(A, true),
            v(B, true),
            v(A, false),
            v(A, false),
        ];
        assert_eq!(split_runs(&r), vec![0..2, 2..3, 3..5]);
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Size));
    }

    #[test]
    fn runs_of_one_format_are_one_run() {
        assert_eq!(split_runs(&[]), Vec::<std::ops::Range<usize>>::new());
        assert_eq!(split_reason(&[], &[]), None);
        assert_eq!(split_runs(&[v(B, true)]), vec![0..1]);
        let r = [v(B, true), v(B, false), v(B, true)];
        assert_eq!(split_runs(&r), vec![0..3]);
        assert_eq!(split_reason(&r, &split_runs(&r)), None);
    }

    #[test]
    fn runs_split_on_a_codec_change_of_the_same_size() {
        let mut hevc = v(A, false);
        hevc.subtype = HEVC;
        let r = [v(A, false), hevc];
        assert_eq!(split_runs(&r), vec![0..1, 1..2]);
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Format));
        // Any boundary that changed the size makes it a size change.
        let r = [v(A, false), hevc, v(B, false)];
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Size));
    }

    #[test]
    fn hdr_change_splits_runs() {
        let mut hdr = v(A, false);
        hdr.hdr = true;
        let r = [v(A, false), hdr];
        assert_eq!(split_runs(&r), vec![0..1, 1..2]);
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Hdr));
        assert_eq!(
            runs_text(2, 2, Some(RunSplit::Hdr)),
            "Saved 2 clips: the recording switched between HDR and SDR."
        );
        // A size change at another seam wins.
        let r = [v(A, false), hdr, v(B, false)];
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Size));
    }

    #[test]
    fn segments_without_video_stay_with_their_neighbours() {
        // No video means no format: it never starts a run of its own.
        let r = [audio_only(), v(A, false), audio_only(), v(B, false)];
        assert_eq!(split_runs(&r), vec![0..3, 3..4]);
        assert_eq!(split_runs(&[audio_only(), audio_only()]), vec![0..2]);
        // Each run plans as one clip that drops nothing.
        for run in split_runs(&r) {
            let p = plan_concat(&r[run]);
            assert_eq!(p.dropped, 0);
        }
    }

    #[test]
    fn run_texts_say_how_many_and_why() {
        assert_eq!(
            runs_text(2, 2, Some(RunSplit::Size)),
            "Saved 2 clips: the capture size changed."
        );
        assert_eq!(
            runs_text(3, 3, Some(RunSplit::Format)),
            "Saved 3 clips: the capture format changed."
        );
        assert_eq!(
            runs_text(1, 2, Some(RunSplit::Size)),
            "Saved 1 of 2 clips: the capture size changed. 1 could not be written."
        );
        assert_eq!(
            runs_text(2, 3, Some(RunSplit::Size)),
            "Saved 2 of 3 clips: the capture size changed. 1 could not be written."
        );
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
