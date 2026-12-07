//! Remux planning (port of `Mp4Concat.cs` `WriteAll` planning and the
//! `MuxParallel` merge order).

use std::ops::Range;

use crate::tracks::{MAX_AUDIO_TRACKS, RouteKind, Track, TrackKind, TrackSet};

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
    let video = |run: &Range<usize>| {
        r[run.clone()]
            .iter()
            .find(|m| m.has_video)
            .map(|m| (m.frame_size, m.hdr))
    };
    let firsts: Vec<_> = runs.iter().map(video).collect();
    // Per seam: an HDR switch is that, even when the size reads differently too (the
    // HDR10 encoder's stream says its own size: NVIDIA's AV1 MFT says 1920x1088 where
    // NVENC's SDR stream says 1920x1080). A size change at a seam that kept HDR or SDR
    // outranks everything.
    let seam = |a: Option<(u64, bool)>, b: Option<(u64, bool)>| match (a, b) {
        (Some((_, ha)), Some((_, hb))) if ha != hb => RunSplit::Hdr,
        (a, b) if a.map(|v| v.0) != b.map(|v| v.0) => RunSplit::Size,
        _ => RunSplit::Format,
    };
    let seams: Vec<_> = firsts.windows(2).map(|w| seam(w[0], w[1])).collect();
    [RunSplit::Size, RunSplit::Hdr]
        .into_iter()
        .find(|s| seams.contains(s))
        .or(Some(RunSplit::Format))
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

    /// [`Retimer::sample`] for a sample of a segment whose audio moved by `shift`
    /// (`route_audio_shift_100ns`): the file's end is still taken from its own time,
    /// so the next segment starts where it would have, and only the output moves.
    pub fn sample_moved(&mut self, time: i64, duration: i64, shift: i64) -> i64 {
        self.sample(time, duration) + shift
    }

    pub fn end_file(&mut self) {
        self.offset += self.file_end;
        self.file_end = 0;
    }
}

/// How far a process-loopback track 1 runs behind the endpoint route, in microseconds:
/// the middle of the measured 21.6 to 33.7 ms (spike S1 second pass; the same value as
/// `SUM_PROVISIONAL_LAG_FRAMES` in the capture). Spike S2 measured the exclude route
/// 24.1 to 34.3 ms behind the endpoint route inside one clip.
pub const PROCESS_LOOPBACK_LAG_US: u32 = 27_650;

/// A measured lag past this (60 ms) is not trusted, and the known lag is used instead.
pub const MAX_TRUSTED_LAG_US: u32 = 60_000;

/// The move (100 ns, added to every audio sample time) a segment's audio takes when it
/// is written into a clip, so a clip that changes route does not step (spike S2, owner
/// Q9). The route comes from the segment's sidecar, which the join keeps next to its
/// `seg_` file (a file cannot hold the negative times the move gives its first frames). A process-loopback track 1 (exclude, app-only) runs behind the
/// endpoint route, and the segment's other tracks are placed against track 1, so all
/// of its audio moves earlier by the lag: the measured one (`lag_us`, from the sidecar)
/// when it is within `MAX_TRUSTED_LAG_US`, else `PROCESS_LOOPBACK_LAG_US`. The endpoint
/// and sum routes, and a segment with no route (an old sidecar, no sidecar, 1.x), do
/// not move.
pub fn route_audio_shift_100ns(route: Option<RouteKind>, lag_us: Option<u32>) -> i64 {
    if !route.is_some_and(RouteKind::is_process_loopback) {
        return 0;
    }
    let lag = lag_us
        .filter(|l| *l <= MAX_TRUSTED_LAG_US)
        .unwrap_or(PROCESS_LOOPBACK_LAG_US);
    -(i64::from(lag) * 10)
}

/// Whether an audio sample retimed to `out_time` (`duration` long) is written to a
/// clip whose output stream so far ends at `stream_end`. A segment whose audio moved
/// earlier (`route_audio_shift_100ns`) has its first frames before its own start. After
/// a segment that moved by the same amount they fill its tail exactly. After one that
/// did not move (the endpoint route) the frames that lie over its last ones hold the
/// same sound twice: a frame more than half over is left out, one less than half over
/// is kept. Nothing goes before the clip's start, which a file cannot hold.
pub fn clip_keeps(out_time: i64, duration: i64, stream_end: i64) -> bool {
    out_time >= 0 && out_time + duration.max(0) / 2 >= stream_end
}

/// Where each audio output stream's recorded sound ends so far in a clip, and which
/// audio samples the save writes. Only a segment whose audio moves (a non-zero
/// `route_audio_shift_100ns`) has samples left out, by [`clip_keeps`]; a segment that
/// does not move writes every sample, as 1.4 and 1.5 do. Only recorded samples set a
/// stream's end: a silence filler's last frame may run past its segment's end, and the
/// next segment's sound is never left out because of silence.
#[derive(Debug, Default)]
pub struct AudioEnds {
    ends: std::collections::HashMap<u32, i64>,
}

impl AudioEnds {
    /// Whether the sample at `out_time` (`duration` long) on output `stream`, from a
    /// segment moved by `shift`, is written. `filler` marks a silence filler.
    pub fn keeps(
        &mut self,
        stream: u32,
        out_time: i64,
        duration: i64,
        shift: i64,
        filler: bool,
    ) -> bool {
        let end = self.ends.get(&stream).copied().unwrap_or(0);
        if shift != 0 && !clip_keeps(out_time, duration, end) {
            return false;
        }
        if !filler {
            self.ends
                .insert(stream, end.max(out_time + duration.max(0)));
        }
        true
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
        // An HDR switch whose stream also reads at another size is still an HDR switch.
        let mut hdr_b = v(B, false);
        hdr_b.hdr = true;
        let r = [v(A, false), hdr_b.clone()];
        assert_eq!(split_reason(&r, &split_runs(&r)), Some(RunSplit::Hdr));
        // A size change at a seam that kept HDR wins.
        let r = [v(A, false), hdr, hdr_b];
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

    #[test]
    fn route_shift_moves_only_process_loopback_segments() {
        // Old segments (no sidecar, no route line, 1.x) and the endpoint and sum
        // routes keep their times.
        assert_eq!(route_audio_shift_100ns(None, None), 0);
        assert_eq!(route_audio_shift_100ns(None, Some(30_000)), 0);
        assert_eq!(route_audio_shift_100ns(Some(RouteKind::Endpoint), None), 0);
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::Sum), Some(30_000)),
            0
        );
        // A process-loopback track 1 moves earlier by the known lag.
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::Exclude), None),
            -276_500
        );
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::AppOnly), None),
            -276_500
        );
        // A measured lag wins when it is believable, else the known one.
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::Exclude), Some(31_200)),
            -312_000
        );
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::Exclude), Some(0)),
            0
        );
        assert_eq!(
            route_audio_shift_100ns(Some(RouteKind::Exclude), Some(MAX_TRUSTED_LAG_US + 1)),
            -276_500
        );
    }

    #[test]
    fn route_shift_brings_the_measured_s2_steps_under_the_bar() {
        // Spike S2 (C.7): the exclude route measured 24.1 to 34.3 ms behind the
        // endpoint route, the sum 0.0 ms. After the move every step is within 15 ms
        // (the S2 bar) and within the owner's 20 ms.
        let bar_100ns = 150_000;
        for lag_ms in [21.6, 24.1, 27.65, 30.0, 34.3] {
            let late = (lag_ms * 10_000.0) as i64;
            let ex = late + route_audio_shift_100ns(Some(RouteKind::Exclude), None);
            let sum = route_audio_shift_100ns(Some(RouteKind::Sum), None);
            assert!(ex.abs() <= bar_100ns, "exclude {lag_ms} ms leaves {ex}");
            assert!((ex - sum).abs() <= bar_100ns);
        }
        // Without the move the worst measured step was over the bar.
        assert!(343_000 > bar_100ns);
    }

    #[test]
    fn moved_segments_join_without_a_hole_or_an_overlap() {
        // Two exclude segments of 1 s, each with AAC frames from 0; moved earlier
        // by the lag, the second segment's first frames fill the first one's tail,
        // and the clip keeps none before its start.
        let frame = 10_240_000 / 48; // 1024 frames at 48 kHz, in 100 ns
        let shift = route_audio_shift_100ns(Some(RouteKind::Exclude), None);
        let mut r = Retimer::default();
        let mut out: Vec<(i64, i64)> = Vec::new();
        for _ in 0..2 {
            // The video sets the segment's end.
            r.sample(0, 10_000_000);
            let mut t = 0;
            while t < 10_000_000 {
                let at = r.sample_moved(t, frame, shift);
                let end = out.last().map_or(0, |(a, d)| a + d);
                if clip_keeps(at, frame, end) {
                    out.push((at, frame));
                }
                t += frame;
            }
            r.end_file();
        }
        assert!(out.first().unwrap().0 >= 0);
        assert!(
            out.first().unwrap().0 < frame,
            "the clip's audio starts within one frame"
        );
        for w in out.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(b.0 >= a.0 + a.1 - 1, "overlap at {}", b.0);
        }
        // Inside the clip, the step between segments is where the frames are, not
        // a gap of the lag: the second segment's first frame starts before the
        // first segment's end.
        let second_start = out
            .iter()
            .find(|(t, _)| *t >= 10_000_000 + shift)
            .unwrap()
            .0;
        assert!(second_start < 10_000_000);
    }

    #[test]
    fn clip_keeps_nothing_before_its_start() {
        assert!(clip_keeps(0, 100, 0));
        assert!(clip_keeps(1, 100, 0));
        assert!(!clip_keeps(-1, 100, 0));
        // Over the previous segment's last frame: kept while less than half over.
        assert!(clip_keeps(950, 100, 1000));
        assert!(clip_keeps(951, 100, 1000));
        assert!(!clip_keeps(949, 100, 1000));
        assert!(clip_keeps(1000, 100, 1000));
    }

    #[test]
    fn a_filler_never_costs_the_next_segment_its_sound() {
        // Endpoint route, no move. Segment 1 has no app track, so its app output
        // gets fillers over a duration 5 ms past a frame boundary: the last filler
        // runs about 16 ms past the segment's end. Segment 2 has app sound from 0;
        // its first frame lands at the segment end, more than half inside that
        // filler, and is still written.
        let frame = 10_240_000 / 48;
        let duration = 20 * frame + 50_000;
        let mut r = Retimer::default();
        let mut ends = AudioEnds::default();
        r.sample(0, duration);
        let fillers = filler_times(duration);
        let last = *fillers.last().unwrap();
        assert!(
            last.0 + last.1 - duration > frame / 2,
            "the filler overruns"
        );
        for (t, d) in fillers {
            let at = r.sample_moved(t, 0, 0);
            assert!(ends.keeps(1, at, d, 0, true));
        }
        r.end_file();
        r.sample(0, duration);
        let mut kept = Vec::new();
        let mut t = 0;
        while t < duration {
            let at = r.sample_moved(t, frame, 0);
            if ends.keeps(1, at, frame, 0, false) {
                kept.push(at);
            }
            t += frame;
        }
        assert_eq!(
            kept.first(),
            Some(&duration),
            "the first real frame is kept"
        );
        assert_eq!(kept.len(), 21);

        // The same with segment 2 moved (exclude route): its first frame lands
        // before segment 1's end, inside the filler, and is kept because a filler
        // sets no end.
        let shift = route_audio_shift_100ns(Some(RouteKind::Exclude), None);
        let mut r = Retimer::default();
        let mut ends = AudioEnds::default();
        r.sample(0, duration);
        for (t, d) in filler_times(duration) {
            ends.keeps(1, r.sample_moved(t, 0, 0), d, 0, true);
        }
        r.end_file();
        r.sample(0, duration);
        let at = r.sample_moved(0, frame, shift);
        assert!(at < duration);
        assert!(ends.keeps(1, at, frame, shift, false));
    }

    #[test]
    fn a_segment_that_does_not_move_writes_every_sample() {
        // Shift 0 keeps 1.4 and 1.5 behaviour: nothing is filtered, even a frame
        // over the stream's end, and it still sets the end for a moved segment.
        let mut ends = AudioEnds::default();
        assert!(ends.keeps(1, 0, 100, 0, false));
        assert!(ends.keeps(1, 10, 100, 0, false));
        assert!(ends.keeps(1, -5, 100, 0, false));
        // A moved frame more than half over that end is left out, less than half kept.
        assert!(!ends.keeps(1, 50, 100, -10, false));
        assert!(ends.keeps(1, 60, 100, -10, false));
        // Ends are per stream.
        assert!(ends.keeps(2, 0, 100, -10, false));
        // A moved filler is checked like sound but sets no end.
        let mut ends = AudioEnds::default();
        assert!(ends.keeps(1, 0, 100, -10, true));
        assert!(ends.keeps(1, 0, 100, -10, false));
        assert!(!ends.keeps(1, -1, 100, -10, true));
    }

    #[test]
    fn an_endpoint_segment_then_a_moved_one_keeps_every_new_sound() {
        // Endpoint segment, 1 s of AAC frames from 0 (its last one runs past the
        // video), then an exclude segment moved earlier by 27.65 ms. What the moved
        // segment holds before the endpoint one's end is the same sound twice; at
        // most half a frame of it is kept, and no hole opens.
        let frame = 10_240_000 / 48;
        let shift = route_audio_shift_100ns(Some(RouteKind::Exclude), None);
        let mut r = Retimer::default();
        let mut out: Vec<(i64, i64)> = Vec::new();
        for s in [0, shift] {
            r.sample(0, 10_000_000);
            let mut t = 0;
            while t < 10_000_000 {
                let at = r.sample_moved(t, frame, s);
                let end = out.last().map_or(0, |(a, d)| a + d);
                if clip_keeps(at, frame, end) {
                    out.push((at, frame));
                }
                t += frame;
            }
            r.end_file();
        }
        for w in out.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(b.0 > a.0, "times go forward");
            assert!(b.0 <= a.0 + a.1, "no hole at {}", b.0);
            assert!(b.0 >= a.0 + a.1 - frame / 2, "at most half a frame over");
        }
    }
}
