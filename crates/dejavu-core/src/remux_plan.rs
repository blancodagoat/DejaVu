//! Remux planning (port of `Mp4Concat.cs` `WriteAll` planning and the
//! `MuxParallel` merge order).

use std::ops::Range;

use crate::tracks::{MAX_AUDIO_TRACKS, Track, TrackKind, TrackSet};

/// What a source reader holds, as `WriteAll` probes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub has_video: bool,
    /// `MF_MT_SUBTYPE` GUID.
    pub subtype: u128,
    /// `MF_MT_FRAME_SIZE` (width << 32 | height).
    pub frame_size: u64,
    /// The audio tracks in `trak` order; empty when the file has no audio.
    pub audio: TrackSet,
    /// The video is HDR (10-bit or PQ/HLG). HDR and SDR never share a clip.
    pub hdr: bool,
    /// The source's duration (100 ns), the length of any filler it needs.
    pub duration_100ns: i64,
}

impl StreamInfo {
    pub fn has_audio(&self) -> bool {
        !self.audio.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcatPlan {
    /// The last reader with video; its format wins.
    pub newest: Option<usize>,
    pub include: Vec<bool>,
    /// Older segments dropped for a different video format.
    pub dropped: usize,
    /// The union of the included readers' audio tracks.
    pub layout: TrackSet,
    /// The first included reader holding each layout track.
    pub declare_from: Vec<(Track, usize)>,
    /// Titles the six-track cap left out of the layout (App tracks, whose audio is
    /// also in track 1); for one log line.
    pub dropped_tracks: Vec<String>,
}

/// The union of the layouts, cut to `MAX_AUDIO_TRACKS`. Each layout comes with the
/// number of segments that have it. Mix, Game, Mic, Discord and the Mix copy are always
/// kept (Discord's audio is not in track 1), then devices in union order, then App
/// tracks by how many segments hold them (most first, ties by title). The dropped
/// titles come back in union order.
pub fn capped_union(layouts: &[(TrackSet, usize)]) -> (TrackSet, Vec<String>) {
    let mut all = TrackSet::default();
    for (l, _) in layouts {
        all = all.union(l);
    }
    let held = |t: &Track| -> usize {
        layouts
            .iter()
            .filter(|(l, _)| l.iter().any(|x| x.title == t.title))
            .map(|(_, n)| *n)
            .sum()
    };
    let fixed = |t: &Track| !matches!(t.kind, TrackKind::App | TrackKind::Device);
    let mut room = MAX_AUDIO_TRACKS.saturating_sub(all.iter().filter(|t| fixed(t)).count());
    let mut keep: Vec<&Track> = Vec::new();
    for t in all.iter().filter(|t| t.kind == TrackKind::Device) {
        if room > 0 {
            keep.push(t);
            room -= 1;
        }
    }
    let mut apps: Vec<&Track> = all.iter().filter(|t| t.kind == TrackKind::App).collect();
    apps.sort_by(|a, b| held(b).cmp(&held(a)).then(a.title.cmp(&b.title)));
    keep.extend(apps.into_iter().take(room));
    let mut out = TrackSet::default();
    let mut dropped = Vec::new();
    for t in all.iter() {
        if fixed(t) || keep.contains(&t) {
            out.insert(t.clone());
        } else {
            dropped.push(t.title.clone());
        }
    }
    (out, dropped)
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
    let layouts: Vec<(TrackSet, usize)> = r
        .iter()
        .zip(&include)
        .filter(|(_, i)| **i)
        .map(|(m, _)| (m.audio.clone(), 1))
        .collect();
    let (layout, dropped_tracks) = capped_union(&layouts);
    let declare_from: Vec<(Track, usize)> = layout
        .iter()
        .map(|t| {
            let from = (0..r.len())
                .find(|&i| include[i] && has_title(&r[i].audio, t))
                .unwrap_or(0);
            (t.clone(), from)
        })
        .collect();
    ConcatPlan {
        newest,
        include,
        dropped,
        layout,
        declare_from,
        dropped_tracks,
    }
}

/// Whether the set holds a track with this title. Titles are unique in a set, and a
/// reader whose layout came from file names holds an App as a Device, so kind and key
/// do not take part.
fn has_title(set: &TrackSet, t: &Track) -> bool {
    set.iter().any(|x| x.title == t.title)
}

/// Per reader, the layout tracks it lacks (empty for excluded readers).
pub fn fills(r: &[StreamInfo], include: &[bool], layout: &TrackSet) -> Vec<Vec<Track>> {
    r.iter()
        .zip(include)
        .map(|(m, &inc)| {
            if !inc {
                return Vec::new();
            }
            layout
                .iter()
                .filter(|t| !has_title(&m.audio, t))
                .cloned()
                .collect()
        })
        .collect()
}

/// Samples per AAC frame.
pub const AAC_FRAME_SAMPLES: i64 = 1024;

/// AAC frames covering `[0, duration)` at 48 kHz as `(time, duration)` in 100 ns;
/// each time is rounded from the exact value, never accumulated.
pub fn filler_times(duration_100ns: i64) -> Vec<(i64, i64)> {
    if duration_100ns <= 0 {
        return Vec::new();
    }
    let at = |k: i64| (k as i128 * AAC_FRAME_SAMPLES as i128 * 10_000_000 / 48_000) as i64;
    let frame_100ns = AAC_FRAME_SAMPLES as i128 * 10_000_000;
    let count = (duration_100ns as i128 * 48_000 + frame_100ns - 1) / frame_100ns;
    (0..count as i64)
        .map(|k| (at(k), at(k + 1) - at(k)))
        .collect()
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

/// The stream whose next sample is earliest; ties go to the lowest index (video is 0).
pub fn mux_pick(next: &[Option<i64>]) -> Option<usize> {
    let mut best: Option<(usize, i64)> = None;
    for (i, t) in next.iter().enumerate() {
        if let Some(t) = *t
            && best.is_none_or(|(_, b)| t < b)
        {
            best = Some((i, t));
        }
    }
    best.map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264: u128 = 0x3436_3248_0000_0010_8000_00AA_0038_9B71;
    const A: u64 = (1920 << 32) | 1080;
    const B: u64 = (2560 << 32) | 1440;

    fn set(tracks: &[Track]) -> TrackSet {
        let mut s = TrackSet::default();
        for t in tracks {
            s.insert(t.clone());
        }
        s
    }

    fn v(frame_size: u64, has_audio: bool) -> StreamInfo {
        StreamInfo {
            has_video: true,
            subtype: H264,
            frame_size,
            audio: if has_audio {
                set(&[Track::mix()])
            } else {
                TrackSet::default()
            },
            hdr: false,
            duration_100ns: 20_000_000,
        }
    }

    /// The reader that declares the `Mix` stream (stage 1's single audio source).
    fn mix_from(p: &ConcatPlan) -> Option<usize> {
        p.declare_from
            .iter()
            .find(|(t, _)| *t == Track::mix())
            .map(|(_, i)| *i)
    }

    fn with(tracks: &[Track]) -> StreamInfo {
        let mut i = v(A, false);
        i.audio = set(tracks);
        i
    }

    #[test]
    fn plan_drops_older_format() {
        let p = plan_concat(&[v(A, false), v(B, false), v(B, true)]);
        assert_eq!(p.newest, Some(2));
        assert_eq!(p.include, vec![false, true, true]);
        assert_eq!(p.dropped, 1);
        assert_eq!(mix_from(&p), Some(2));
    }

    #[test]
    fn plan_keeps_audio_only_and_handles_empty() {
        let audio_only = StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            audio: set(&[Track::mix()]),
            hdr: false,
            duration_100ns: 0,
        };
        let p = plan_concat(&[audio_only, v(B, false)]);
        assert_eq!(p.newest, Some(1));
        assert_eq!(p.include, vec![true, true]);
        assert_eq!(p.dropped, 0);
        assert_eq!(mix_from(&p), Some(0));

        let p = plan_concat(&[]);
        assert_eq!(p.newest, None);
        assert!(p.include.is_empty());
        assert_eq!(mix_from(&p), None);
    }

    #[test]
    fn plan_without_video_includes_all() {
        let a = StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            audio: TrackSet::default(),
            hdr: false,
            duration_100ns: 0,
        };
        let p = plan_concat(&[a.clone(), a]);
        assert_eq!(p.newest, None);
        assert_eq!(p.include, vec![true, true]);
        assert_eq!(mix_from(&p), None);
    }

    const HEVC: u128 = 0x4356_4548_0000_0010_8000_00AA_0038_9B71;

    fn audio_only() -> StreamInfo {
        StreamInfo {
            has_video: false,
            subtype: 0,
            frame_size: 0,
            audio: set(&[Track::mix()]),
            hdr: false,
            duration_100ns: 0,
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
        let r = [v(A, false), hevc.clone()];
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
        let r = [v(A, false), hdr.clone()];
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
    fn layout_is_the_union_with_first_holders() {
        let (g, m, d) = (Track::game(), Track::mic(), Track::discord());
        let r = [
            with(&[Track::mix()]),
            with(&[Track::mix(), g.clone(), m.clone()]),
            with(&[Track::mix(), d.clone()]),
        ];
        let p = plan_concat(&r);
        let titles: Vec<_> = p.layout.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Mix", "Game", "Microphone", "Discord"]);
        let from = |t: &Track| p.declare_from.iter().find(|(x, _)| x == t).unwrap().1;
        assert_eq!(from(&g), 1);
        assert_eq!(from(&d), 2);
        assert_eq!(mix_from(&p), Some(0));
        let f = fills(&r, &p.include, &p.layout);
        assert_eq!(f[0], vec![g.clone(), m.clone(), d.clone()]);
        assert_eq!(f[1], vec![d]);
        assert_eq!(f[2], vec![g, m]);
    }

    #[test]
    fn device_tracks_fill_by_title() {
        let (chat, wave) = (Track::device("Chat"), Track::device("Wave"));
        let r = [
            with(&[Track::mix(), chat.clone()]),
            with(&[Track::mix(), wave.clone()]),
        ];
        let p = plan_concat(&r);
        let titles: Vec<_> = p.layout.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Mix", "Chat", "Wave"]);
        let f = fills(&r, &p.include, &p.layout);
        assert_eq!(f[0], vec![wave]);
        assert_eq!(f[1], vec![chat]);
    }

    #[test]
    fn silent_segment_gets_the_whole_layout() {
        let r = [with(&[Track::mix(), Track::game()]), with(&[])];
        let p = plan_concat(&r);
        let f = fills(&r, &p.include, &p.layout);
        assert_eq!(f[1], vec![Track::mix(), Track::game()]);
        assert!(f[0].is_empty());

        let r = [with(&[]), with(&[])];
        let p = plan_concat(&r);
        assert!(p.layout.is_empty());
        assert!(p.declare_from.is_empty());
        assert_eq!(mix_from(&p), None);
        assert!(fills(&r, &p.include, &p.layout).iter().all(Vec::is_empty));
    }

    #[test]
    fn excluded_readers_need_no_fill() {
        let mut newest = with(&[Track::mix(), Track::game()]);
        newest.frame_size = B;
        let r = [v(A, true), newest];
        let p = plan_concat(&r);
        assert_eq!(p.include, vec![false, true]);
        let f = fills(&r, &p.include, &p.layout);
        assert!(f[0].is_empty());
        assert!(f[1].is_empty());
        assert_eq!(p.layout, r[1].audio);
    }

    #[test]
    fn filler_covers_the_duration_without_drift() {
        let f = filler_times(10_000_000);
        assert_eq!(f.len(), 47);
        assert_eq!(f[0].0, 0);
        assert_eq!(f[1].0, 213_333);
        assert_eq!(f[3].0, 640_000);
        assert!(f.last().unwrap().0 < 10_000_000);
        assert!(f.windows(2).all(|w| w[0].0 + w[0].1 == w[1].0));
        assert!(filler_times(0).is_empty());
        assert!(filler_times(-5).is_empty());
        assert_eq!(filler_times(1).len(), 1);
    }

    #[test]
    fn mux_pick_takes_the_earliest_lowest_index() {
        assert_eq!(mux_pick(&[Some(5), Some(3), None]), Some(1));
        assert_eq!(mux_pick(&[Some(3), Some(3)]), Some(0));
        assert_eq!(mux_pick(&[None, None]), None);
        assert_eq!(mux_pick(&[]), None);
    }

    fn titles_of(s: &TrackSet) -> Vec<&str> {
        s.iter().map(|t| t.title.as_str()).collect()
    }

    #[test]
    fn union_caps_at_six_never_drops_mix_or_discord() {
        // Eight distinct tracks over three layouts.
        let l1 = set(&[
            Track::mix(),
            Track::discord(),
            Track::mic(),
            Track::app("a", "AppA"),
            Track::app("b", "AppB"),
        ]);
        let l2 = set(&[
            Track::mix(),
            Track::discord(),
            Track::mic(),
            Track::app("a", "AppA"),
            Track::app("c", "AppC"),
        ]);
        let l3 = set(&[
            Track::mix(),
            Track::discord(),
            Track::mic(),
            Track::app("d", "AppD"),
            Track::app("e", "AppE"),
        ]);
        let (u, dropped) = capped_union(&[(l1, 2), (l2, 3), (l3, 1)]);
        assert_eq!(u.len(), 6);
        assert_eq!(
            titles_of(&u),
            ["Mix", "AppA", "AppB", "AppC", "Microphone", "Discord"]
        );
        // Held: A 5, B 2, C 3, D 1, E 1; D and E go, in union order.
        assert_eq!(dropped, ["AppD", "AppE"]);
        // Few tracks: nothing is cut.
        let (u, dropped) = capped_union(&[(set(&[Track::mix(), Track::app("a", "A")]), 1)]);
        assert_eq!(u.len(), 2);
        assert!(dropped.is_empty());
        let (u, _) = capped_union(&[]);
        assert!(u.is_empty());
    }

    #[test]
    fn capped_union_keeps_the_copy_and_prefers_devices_to_apps() {
        let l1 = set(&[
            Track::mix(),
            Track::game(),
            Track::mic(),
            Track::discord(),
            Track::mix_copy(),
            Track::device("Spk"),
            Track::app("a", "A"),
        ]);
        let (u, dropped) = capped_union(&[(l1, 1)]);
        assert_eq!(
            titles_of(&u),
            ["Mix", "Game", "Microphone", "Discord", "Spk", "Mix (copy)"]
        );
        assert_eq!(dropped, ["A"]);
    }

    #[test]
    fn plan_concat_caps_and_matches_titles_across_kinds() {
        let mut a = v(A, false);
        a.audio = set(&[Track::mix(), Track::app("sp", "Spotify")]);
        let mut b = v(A, false);
        // The same stream read back from file names is a device.
        b.audio = set(&[Track::mix(), Track::device("Spotify")]);
        let r = [a, b];
        let p = plan_concat(&r);
        assert_eq!(titles_of(&p.layout), ["Mix", "Spotify"]);
        assert_eq!(p.layout.iter().nth(1).unwrap().kind, TrackKind::App);
        assert!(p.dropped_tracks.is_empty());
        let f = fills(&r, &p.include, &p.layout);
        assert!(f.iter().all(Vec::is_empty));
    }
}
