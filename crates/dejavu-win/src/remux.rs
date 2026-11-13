//! Pass-through remuxing (port of `Mp4Concat.cs`): compressed H.264/AAC samples are
//! copied between containers with retimed timestamps: fast, lossless, no transforms.
//! `concat` appends files end to end; `mux_parallel` joins a video file and an audio
//! file onto one timeline.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use dejavu_core::mp4::{Forward, FragmentFrame, FragmentKeys, FrameMap, fragment_keys_path};
use dejavu_core::mp4_tracks::{self, TrackPatch};
use dejavu_core::remux_plan::{
    AudioEnds, ConcatPlan, Retimer, RunSplit, StreamInfo, filler_times, fills, mux_pick,
    plan_concat, route_audio_shift_100ns, runs_text, split_reason, split_runs,
};
use dejavu_core::tracks::{Sidecar, Track, TrackSet, parse_sidecar};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, HSTRING, Result};

use crate::mf::{
    EOS, audio_streams_in_trak_order, ensure_started, hr_text, read_sample, sink_writer_attrs,
};

const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
#[cfg(test)]
const FIRST_AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

/// Where track `t` of one input sits in the concat's layout, by title as the core plans
/// it (titles are unique in a layout): a segment that read `Spotify` as a Device (its
/// sidecar lost) and another that read it as an App fill one stream.
fn layout_place(layout: &TrackSet, t: &Track) -> Option<usize> {
    layout.iter().position(|x| x.title == t.title)
}

/// MF URLs are wide strings; a path never goes through ANSI.
fn open(path: &Path) -> Result<IMFSourceReader> {
    unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }
}

/// A sink writer for file-to-file remuxing. Throttling MUST be disabled: it paces
/// WriteSample for live pipelines, and on 60-second inputs it blocks the call for
/// minutes. Killed mid-crawl, the output is a full-size file with no index that
/// nothing can play. Caught live in a memory dump.
fn file_writer(output: &Path) -> Result<IMFSinkWriter> {
    let attrs = sink_writer_attrs(false, None, false);
    unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(output), None, &attrs) }
}

/// Native media types of a reader's streams, in index order, until the first failure.
fn native_types(reader: &IMFSourceReader) -> impl Iterator<Item = (u32, IMFMediaType)> + '_ {
    (0u32..).map_while(move |i| {
        unsafe { reader.GetNativeMediaType(i, 0) }
            .ok()
            .map(|t| (i, t))
    })
}

/// One output clip; `concat` drops older segments of a different video format (1.4's
/// rule). Saves and recovery use [`concat_runs`], which keeps them.
pub fn concat(inputs: &[PathBuf], output: &Path) -> std::result::Result<(), String> {
    ensure_started().map_err(hr_text)?;
    let opened = open_all(inputs);
    if opened.is_empty() {
        return Err(NONE_READABLE.to_string());
    }
    let scans = opened
        .iter()
        .map(|(p, r)| scan(r, Some(p)))
        .collect::<Result<Vec<_>>>()
        .map_err(hr_text)?;
    let readers: Vec<IMFSourceReader> = opened.iter().map(|(_, r)| r.clone()).collect();
    let keys: Vec<Option<FragmentKeys>> = opened.iter().map(|(p, _)| true_keys(p)).collect();
    write_clip(&readers, &scans, &keys, output)
}

/// The real sync samples of a fragmented input (every engine segment), so a save
/// never copies Media Foundation's false clean point; `None` for a file that is not
/// fragmented or does not parse, which keeps Media Foundation's flags.
fn true_keys(path: &Path) -> Option<FragmentKeys> {
    fragment_keys_path(path).ok()
}

const NONE_READABLE: &str = "None of the buffered segments are readable.";

/// Every readable input with its reader. They are all opened before any sink writer
/// exists, and unreadable ones (still locked by a dying recorder, truncated by a crash)
/// are skipped rather than fatal. A writer is only created once there is something to
/// write, so no failed attempt ever leaves a half-open output file behind.
fn open_all(inputs: &[PathBuf]) -> Vec<(&PathBuf, IMFSourceReader)> {
    inputs
        .iter()
        .filter_map(|p| open(p).ok().map(|r| (p, r)))
        .collect()
}

/// `<output>.part.mp4`: where a file is written before its rename.
pub(crate) fn part_path(output: &Path) -> PathBuf {
    let mut temp = OsString::from(output.as_os_str());
    temp.push(dejavu_core::naming::PART_SUFFIX);
    PathBuf::from(temp)
}

/// Names the audio tracks of the part file `part` (`titles` in `trak` order), puts them
/// in one group with only the first enabled, and tags HDR video with the HDR10 colour
/// box. Only ever called on a part file before its rename (Task 7's rule). Nothing to
/// do for a video-only SDR file.
#[doc(hidden)]
pub fn name_part(part: &Path, titles: &[String], hdr: bool) -> std::result::Result<(), String> {
    if titles.is_empty() && !hdr {
        return Ok(());
    }
    mp4_tracks::patch_file(
        part,
        &TrackPatch {
            names: titles.iter().cloned().map(Some).collect(),
            group_audio: !titles.is_empty(),
            colr: hdr.then_some(mp4_tracks::HDR10),
        },
    )
}

fn titles_of<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> Vec<String> {
    tracks.into_iter().map(|t| t.title.clone()).collect()
}

/// Writes one clip from `readers` through a part file, renamed into place only when
/// whole. On failure neither the part file nor the clip is left behind. A clip whose
/// tracks could not be named is still renamed: unnamed tracks lose labels, never the
/// clip.
fn write_clip(
    readers: &[IMFSourceReader],
    scans: &[Scan],
    keys: &[Option<FragmentKeys>],
    output: &Path,
) -> std::result::Result<(), String> {
    // Write aside, move once: the save root can be a OneDrive-synced folder, and the
    // sync engine grabs a growing MP4 that has no moov box yet, uploading garbage
    // and sometimes holding the handle mid-write.
    let temp = part_path(output);
    let result = write_all(readers, scans, keys, &temp).and_then(|(layout, hdr)| {
        if let Err(e) = name_part(&temp, &titles_of(layout.iter()), hdr) {
            dejavu_core::log::write(&format!("save: could not name audio tracks: {e}"));
        }
        std::fs::rename(&temp, output).map_err(|e| e.to_string())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
        // A partial MP4 is unplayable.
        let _ = std::fs::remove_file(output);
    }
    result
}

/// One clip of a save: a contiguous run of one video format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunClip {
    pub path: PathBuf,
    /// The segments it holds, oldest first.
    pub segments: Vec<PathBuf>,
    /// `None` once the clip is written.
    pub error: Option<String>,
}

/// What a save wrote: one clip per format run, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub runs: Vec<RunClip>,
    /// Why there is more than one run.
    pub split: Option<RunSplit>,
}

impl Saved {
    /// The clips that were written, oldest first.
    pub fn clips(&self) -> Vec<&Path> {
        self.runs
            .iter()
            .filter(|r| r.error.is_none())
            .map(|r| r.path.as_path())
            .collect()
    }

    /// The newest written clip: the one a balloon click selects.
    pub fn newest(&self) -> Option<&Path> {
        self.clips().pop()
    }

    /// The first failed run's error.
    pub fn first_error(&self) -> Option<&str> {
        self.runs.iter().find_map(|r| r.error.as_deref())
    }

    /// The balloon text of a save that split ("Saved 2 clips: the capture size
    /// changed."); for one clip, its file name.
    pub fn text(&self) -> String {
        match (self.runs.len(), self.newest()) {
            (1, Some(p)) => p
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default(),
            _ => runs_text(self.clips().len(), self.runs.len(), self.split),
        }
    }
}

/// Writes the inputs as one pass-through clip per contiguous run of one video format
/// (the owner's rule: a format change mid-buffer never drops the footage before it).
/// `names(n)` gives the `n` output paths, oldest first. A run that fails is reported in
/// its [`RunClip`] and the others are still written. `Err` only when nothing could be
/// read or probed.
pub fn concat_runs(
    inputs: &[PathBuf],
    names: &dyn Fn(usize) -> Vec<PathBuf>,
) -> std::result::Result<Saved, String> {
    ensure_started().map_err(hr_text)?;
    let opened = open_all(inputs);
    if opened.is_empty() {
        return Err(NONE_READABLE.to_string());
    }
    let scans = opened
        .iter()
        .map(|(p, r)| scan(r, Some(p)))
        .collect::<Result<Vec<_>>>()
        .map_err(hr_text)?;
    let meta: Vec<StreamInfo> = scans.iter().map(|s| s.info.clone()).collect();
    let runs = split_runs(&meta);
    let split = split_reason(&meta, &runs);
    let paths = names(runs.len());
    if paths.len() != runs.len() {
        return Err(format!(
            "{} clip names for {} runs",
            paths.len(),
            runs.len()
        ));
    }
    if runs.len() > 1 {
        dejavu_core::log::write(&format!(
            "save: the video format changed mid-buffer; writing {} clips",
            runs.len()
        ));
    }
    let mut out = Vec::with_capacity(runs.len());
    for (run, path) in runs.into_iter().zip(paths) {
        let readers: Vec<IMFSourceReader> =
            opened[run.clone()].iter().map(|(_, r)| r.clone()).collect();
        let keys: Vec<Option<FragmentKeys>> = opened[run.clone()]
            .iter()
            .map(|(p, _)| true_keys(p))
            .collect();
        let error = write_clip(&readers, &scans[run.clone()], &keys, &path).err();
        if let Some(e) = &error {
            dejavu_core::log::write(&format!("save: could not write {}: {e}", path.display()));
        }
        out.push(RunClip {
            path,
            segments: opened[run].iter().map(|(p, _)| (*p).clone()).collect(),
            error,
        });
    }
    Ok(Saved { runs: out, split })
}

/// One reader's pre-scan: its [`StreamInfo`] and its audio tracks in `trak` order
/// (`tracks[k]` is the `k`-th audio `trak`, which the reader lists `k`-th from the end).
#[derive(Debug, Clone)]
struct Scan {
    info: StreamInfo,
    tracks: Vec<Track>,
    /// `audio_shift_of` the file.
    shift: i64,
}

/// Pre-scans one reader: the last video stream wins, and the audio streams get their
/// track titles (see [`reader_tracks`]). `path` is the file behind the reader, used for
/// the HDR flag from the sample entry and the track names; `None` or any read error
/// means SDR (every stage 1 to 3 file is 8-bit).
fn scan(reader: &IMFSourceReader, path: Option<&Path>) -> Result<Scan> {
    let mut info = StreamInfo {
        has_video: false,
        subtype: 0,
        frame_size: 0,
        audio: TrackSet::default(),
        duration_100ns: duration(reader).unwrap_or(0),
        hdr: path
            .and_then(|p| dejavu_core::mp4::video_format_path(p).ok())
            .is_some_and(|f| f.as_ref().is_some_and(dejavu_core::mp4::is_hdr)),
    };
    let mut audio = 0;
    for (_, t) in native_types(reader) {
        let major = unsafe { t.GetMajorType()? };
        if major == MFMediaType_Video {
            info.has_video = true;
            info.subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE)? }.to_u128();
            info.frame_size = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE)? };
        } else if major == MFMediaType_Audio {
            audio += 1;
        }
    }
    let tracks = reader_tracks(audio, path);
    for t in &tracks {
        info.audio.insert(t.clone());
    }
    let shift = match (audio, path) {
        (0, _) | (_, None) => 0,
        (_, Some(p)) => audio_shift_of(p),
    };
    Ok(Scan {
        info,
        tracks,
        shift,
    })
}

/// The sidecar next to `media`, when it parses.
fn read_sidecar_full(media: &Path) -> Option<Sidecar> {
    let text = std::fs::read_to_string(dejavu_core::naming::tracks_sidecar(media)).ok()?;
    parse_sidecar(&text)
}

/// The track titles of the sidecar next to `media`, when it parses.
fn read_sidecar(media: &Path) -> Option<TrackSet> {
    read_sidecar_full(media).map(|s| s.tracks)
}

/// The move (100 ns) every audio sample of `media` takes when it is written into a clip,
/// from the route in the sidecar next to it (spike S2): 0 without a sidecar, without a
/// route line, or on the endpoint and sum routes. The join keeps an `aud_` sidecar
/// that moves its audio as `seg_<ts>.tracks` (a file cannot hold the negative times
/// the move gives the first frames), so the move is applied once, at the save.
#[doc(hidden)]
pub fn audio_shift_of(media: &Path) -> i64 {
    read_sidecar_full(media)
        .map(|s| route_audio_shift_100ns(s.route, s.lag_us))
        .unwrap_or(0)
}

/// The titles of a file's `count` audio streams, in `trak` order: (1) the `hdlr` names
/// when every audio track is named (our clips and patched `seg_` files); (2) the
/// sidecar (`aud_` files, and a `seg_` whose patch failed); (3) one stream is the `Mix`
/// (1.4 and stage 1 to 3). Anything else keeps every stream, the first as `Mix` and the
/// rest as `Output N`, never guessing a role.
fn reader_tracks(count: usize, path: Option<&Path>) -> Vec<Track> {
    if count == 0 {
        return Vec::new();
    }
    let names = path
        .and_then(|p| mp4_tracks::read_track_names(p).ok())
        .filter(|n| n.len() == count);
    if let Some(n) = &names
        && n.iter().all(Option::is_some)
    {
        return mp4_tracks::audio_tracks(n);
    }
    if let Some(set) = path.and_then(read_sidecar)
        && set.len() == count
    {
        return set.iter().cloned().collect();
    }
    if count == 1 {
        return vec![Track::mix()];
    }
    let file = path
        .and_then(|p| p.file_name())
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    dejavu_core::log::write(&format!(
        "remux: track roles lost for {file}; keeping every stream unlabelled"
    ));
    mp4_tracks::audio_tracks(&names.unwrap_or_else(|| vec![None; count]))
}

/// The reader's native stream index of its `k`-th audio `trak`.
fn trak_stream(reader: &IMFSourceReader, k: usize) -> Result<u32> {
    audio_streams_in_trak_order(reader)?
        .get(k)
        .copied()
        .ok_or_else(|| windows::core::Error::from(MF_E_INVALIDSTREAMNUMBER))
}

/// Writes the clip and returns its audio layout (output audio stream `k` is layout
/// track `k`) and whether its video is HDR. The writer is dropped before this returns,
/// so the part file is closed for the patch, the rename or the delete.
fn write_all(
    readers: &[IMFSourceReader],
    scans: &[Scan],
    keys: &[Option<FragmentKeys>],
    output: &Path,
) -> std::result::Result<(TrackSet, bool), String> {
    // Every input is pre-scanned before the writer's streams are declared. Declaring
    // from the first input broke two real-world ways: audio appearing in a later segment
    // (autostart before the endpoint wakes → AddStream after BeginWriting throws and
    // the save fails), and a resolution change mid-buffer (auto mode crossing
    // mixed-resolution monitors → the clip decodes as garbage past the seam). Video is
    // declared from the NEWEST segment's type; older segments with a different video
    // format are dropped, so recent footage wins. A run from `concat_runs` holds one
    // format, so nothing drops there. Audio is one stream per track of the union of the
    // inputs' tracks, each declared from the first input that holds it.
    let meta: Vec<StreamInfo> = scans.iter().map(|s| s.info.clone()).collect();
    let plan = plan_concat(&meta);
    if plan.dropped > 0 {
        dejavu_core::log::write(&format!(
            "save: dropped {} older segment(s) with a different video format",
            plan.dropped
        ));
    }

    let writer = file_writer(output).map_err(hr_text)?;
    let video_out = match plan.newest {
        Some(r) => declare_stream(&writer, &readers[r], MFMediaType_Video).map_err(hr_text)?,
        None => None,
    };
    let mut audio_out = Vec::with_capacity(plan.declare_from.len());
    for (track, from) in &plan.declare_from {
        let k = scans[*from]
            .tracks
            .iter()
            .position(|t| t == track)
            .ok_or_else(|| format!("no {} stream to declare", track.title))?;
        let declared = trak_stream(&readers[*from], k)
            .and_then(|i| unsafe { readers[*from].GetNativeMediaType(i, 0) })
            .and_then(|t| add_stream(&writer, &t))
            .map_err(hr_text)?;
        audio_out.push(declared);
    }
    if video_out.is_none() && audio_out.is_empty() {
        return Err("None of the buffered segments hold usable streams.".to_string());
    }
    let fills = fills(&meta, &plan.include, &plan.layout);
    let silence = if fills.iter().any(|f| !f.is_empty()) {
        match crate::mf::silent_aac_payload() {
            Ok(p) => Some(p),
            Err(e) => {
                // The gap is left to the player, as stage 1 did.
                dejavu_core::log::write(&format!("save: no silent AAC frame for the gaps: {e}"));
                None
            }
        }
    } else {
        None
    };
    let out = Outputs {
        video: video_out,
        audio: &audio_out,
        silence: silence.as_deref(),
    };
    let written = copy_all(readers, scans, keys, &plan, &fills, &writer, &out).map_err(hr_text)?;
    drop(writer);
    if video_out.is_some() {
        check_written("save", output, written);
    }
    let hdr = plan.newest.is_some_and(|n| meta[n].hdr);
    Ok((plan.layout, hdr))
}

/// The writer's streams: video, one audio stream per layout track, and the silent AAC
/// frame that fills a track an input lacks.
struct Outputs<'a> {
    video: Option<u32>,
    audio: &'a [u32],
    silence: Option<&'a [u8]>,
}

/// One silent AAC sample at `time` for `duration` (100 ns).
fn silent_sample(payload: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let len = u32::try_from(payload.len()).map_err(|_| windows::core::Error::from(E_FAIL))?;
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        let mut dest = std::ptr::null_mut();
        buffer.Lock(&mut dest, None, None)?;
        // The buffer was created with room for `len` bytes.
        std::ptr::copy_nonoverlapping(payload.as_ptr(), dest, payload.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        Ok(sample)
    }
}

fn copy_all(
    readers: &[IMFSourceReader],
    scans: &[Scan],
    keys: &[Option<FragmentKeys>],
    plan: &ConcatPlan,
    fills: &[Vec<Track>],
    writer: &IMFSinkWriter,
    out: &Outputs,
) -> Result<u64> {
    unsafe { writer.BeginWriting()? };
    let mut counts = Counts::new();
    let mut retimer = Retimer::default();
    // Where each audio output stream's recorded sound ends so far.
    let mut ends = AudioEnds::default();
    for (i, reader) in readers.iter().enumerate() {
        if !plan.include[i] {
            continue;
        }
        let keys = &keys[i];
        let shift = scans[i].shift;
        unsafe { reader.SetStreamSelection(ALL_STREAMS, true)? };

        let mut stream_map = HashMap::new();
        for (index, t) in native_types(reader) {
            if unsafe { t.GetMajorType()? } == MFMediaType_Video
                && let Some(o) = out.video
            {
                stream_map.insert(index, o);
            }
        }
        // The k-th audio trak is the k-th track of this input; its output stream is
        // that track's place in the layout.
        for (k, index) in audio_streams_in_trak_order(reader)?.into_iter().enumerate() {
            let place = scans[i]
                .tracks
                .get(k)
                .and_then(|t| layout_place(&plan.layout, t));
            if let Some(o) = place.and_then(|p| out.audio.get(p)) {
                stream_map.insert(index, *o);
            }
        }
        if stream_map.is_empty() {
            continue;
        }

        // Silence for the layout tracks this input lacks, over its whole duration,
        // written in time order between its own samples.
        let mut gaps: Vec<(i64, i64, u32)> = Vec::new();
        if out.silence.is_some() {
            for t in &fills[i] {
                if let Some(o) = layout_place(&plan.layout, t).and_then(|p| out.audio.get(p)) {
                    gaps.extend(
                        filler_times(scans[i].info.duration_100ns)
                            .into_iter()
                            .map(|(time, d)| (time, d, *o)),
                    );
                }
            }
            gaps.sort_by_key(|g| g.0);
        }
        let mut next_gap = 0;
        // A filler counts as zero length toward the file end: its last frame may run
        // past the input's own end, and the next input must not move by it.
        // The fillers move with the segment's audio, as its own tracks do.
        let write_gaps = |upto: i64,
                          next: &mut usize,
                          retimer: &mut Retimer,
                          ends: &mut AudioEnds,
                          counts: &mut Counts|
         -> Result<()> {
            let Some(payload) = out.silence else {
                return Ok(());
            };
            while let Some(&(time, d, o)) = gaps.get(*next)
                && time <= upto
            {
                *next += 1;
                let at = retimer.sample_moved(time, 0, shift);
                if !ends.keeps(o, at, d, shift, true) {
                    continue;
                }
                let s = silent_sample(payload, counts.audio(o).time(at), d)?;
                unsafe { writer.WriteSample(o, &s)? };
            }
            Ok(())
        };

        // A fragmented input's video takes its times and keys from its trun boxes,
        // sample by sample: the reader's own times can step back, and the sink writer
        // drops what does not move forward.
        let hook = copy_hook();
        let mut map = keys
            .as_ref()
            .filter(|_| !hook.unguarded)
            .map(|k| FrameMap::new(&k.frames));
        // Forward only guards video in presentation order (no composition offsets).
        let guard_video = !hook.unguarded && keys.as_ref().is_some_and(|k| in_order(&k.frames));
        let mut fault = Mistime::new(hook, keys.as_ref());
        copy_file(reader, &stream_map, |o, sample| unsafe {
            let read_time = sample.GetSampleTime()?;
            // Duration is optional on compressed samples; absent counts as zero.
            let read_duration = sample.GetSampleDuration().unwrap_or(0);
            if Some(o) == out.video {
                let read_time = fault.apply(sample, read_time)?;
                let said = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let size = sample.GetTotalLength().unwrap_or(0);
                let next = map.as_mut().and_then(|m| m.next(read_time, size, said));
                let (time, duration, key) = match next {
                    Some(f) => {
                        sample.SetSampleDuration(f.duration_100ns)?;
                        (f.pts_100ns, f.duration_100ns, f.key)
                    }
                    None => (
                        read_time,
                        read_duration,
                        keys.as_ref().map_or(said, |k| k.is_key(read_time, said)),
                    ),
                };
                write_gaps(time, &mut next_gap, &mut retimer, &mut ends, &mut counts)?;
                sample.SetUINT32(&MFSampleExtension_CleanPoint, key as u32)?;
                let at = retimer.sample(time, duration);
                let at = if guard_video {
                    counts.video.time(at)
                } else {
                    counts.video.pass(at)
                };
                sample.SetSampleTime(at)?;
                return write_copied(writer, o, sample);
            }
            write_gaps(
                read_time,
                &mut next_gap,
                &mut retimer,
                &mut ends,
                &mut counts,
            )?;
            // Audio moves by the segment's route (spike S2); in a moved segment what
            // would land before the clip, or over the previous segment's sound, is
            // left out.
            let at = retimer.sample_moved(read_time, read_duration, shift);
            if !ends.keeps(o, at, read_duration, shift, false) {
                return Ok(());
            }
            let at = if hook.unguarded {
                counts.audio(o).pass(at)
            } else {
                counts.audio(o).time(at)
            };
            sample.SetSampleTime(at)?;
            write_copied(writer, o, sample)
        })?;
        write_gaps(
            i64::MAX,
            &mut next_gap,
            &mut retimer,
            &mut ends,
            &mut counts,
        )?;
        retimer.end_file();
        if let Some(why) = map.as_ref().and_then(FrameMap::mismatch) {
            dejavu_core::log::write(&format!(
                "save: segment {} of {}: {why}",
                i + 1,
                readers.len()
            ));
        }
    }
    unsafe { writer.Finalize()? };
    counts.log("save");
    Ok(counts.video.written)
}

/// Whether `frames` (decode order) are in presentation order: no composition offsets
/// reorder them, so the sink writer's forward-only rule holds for every one.
fn in_order(frames: &[FragmentFrame]) -> bool {
    frames.windows(2).all(|w| w[1].pts_100ns > w[0].pts_100ns)
}

/// Test hooks for the video copy of a save and of the vid_/aud_ join, on the calling
/// thread only (both copy on the thread that asks). Debug and `test-hooks` builds only;
/// a release build ignores [`set_copy_hook`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyHook {
    /// A fragmented input's video samples come back from the reader mis-timed the way
    /// the frame-loss investigation saw: every sample of a fragment whose first key is
    /// not its first sample is timed as if the fragment started at that key, so the
    /// fragment runs ahead by the samples before its key and the next one steps back.
    pub mistime: bool,
    /// The copy trusts the reader's times as it did before the fix: no `FrameMap`, and
    /// `Forward` only counts, so a test shows what the sink writer drops without them.
    pub unguarded: bool,
}

thread_local! {
    static COPY_HOOK: std::cell::Cell<CopyHook> = const {
        std::cell::Cell::new(CopyHook {
            mistime: false,
            unguarded: false,
        })
    };
}

/// Sets the [`CopyHook`] of this thread's copies until the next call.
#[doc(hidden)]
pub fn set_copy_hook(hook: CopyHook) {
    if cfg!(any(debug_assertions, feature = "test-hooks")) {
        COPY_HOOK.with(|h| h.set(hook));
    }
}

fn copy_hook() -> CopyHook {
    if cfg!(any(debug_assertions, feature = "test-hooks")) {
        COPY_HOOK.with(|h| h.get())
    } else {
        CopyHook::default()
    }
}

/// What [`CopyHook::mistime`] adds to the reader time of each video sample (decode
/// order) of a file with these `trun` samples: in a fragment whose first key is not
/// its first sample, every sample moves by the time from the fragment's first sample
/// to that key.
fn mistime_steps(frames: &[FragmentFrame]) -> Vec<i64> {
    let mut steps = vec![0; frames.len()];
    let mut start = 0;
    while start < frames.len() {
        let fragment = frames[start].fragment;
        let end = frames[start..]
            .iter()
            .position(|f| f.fragment != fragment)
            .map_or(frames.len(), |n| start + n);
        if let Some(k) = frames[start..end].iter().position(|f| f.key)
            && k > 0
        {
            let step = frames[start + k].pts_100ns - frames[start].pts_100ns;
            steps[start..end].fill(step);
        }
        start = end;
    }
    steps
}

/// Applies [`CopyHook::mistime`] to one file's video samples, in read order.
struct Mistime {
    steps: Vec<i64>,
    read: usize,
}

impl Mistime {
    fn new(hook: CopyHook, keys: Option<&FragmentKeys>) -> Mistime {
        let steps = match keys {
            Some(k) if hook.mistime => mistime_steps(&k.frames),
            _ => Vec::new(),
        };
        Mistime { steps, read: 0 }
    }

    /// The reader time of the next video sample, `time` as read, set on `sample`.
    fn apply(&mut self, sample: &IMFSample, time: i64) -> Result<i64> {
        let step = self.steps.get(self.read).copied().unwrap_or(0);
        self.read += 1;
        if step == 0 {
            return Ok(time);
        }
        unsafe { sample.SetSampleTime(time + step)? };
        Ok(time + step)
    }
}

/// The step a sample time that would not move forward is moved past the previous one
/// by: 1 ms. The sink writer's clips measured a video timescale of 48 000 here, so a
/// step of one 100 ns tick could round onto the previous sample and still be dropped;
/// 1 ms is a tick at any timescale from 1 000 up, and under a frame at 240 fps.
const FORWARD_STEP_100NS: i64 = 10_000;

/// The forward guard of every output stream of one copy.
struct Counts {
    video: Forward,
    audio: HashMap<u32, Forward>,
}

impl Counts {
    fn new() -> Counts {
        Counts {
            video: Forward::new(FORWARD_STEP_100NS),
            audio: HashMap::new(),
        }
    }

    fn audio(&mut self, stream: u32) -> &mut Forward {
        self.audio
            .entry(stream)
            .or_insert_with(|| Forward::new(FORWARD_STEP_100NS))
    }

    /// Logs the samples that had to move forward, if any.
    fn log(&self, what: &str) {
        let audio: u64 = self.audio.values().map(|f| f.nudged).sum();
        if self.video.nudged > 0 || audio > 0 {
            dejavu_core::log::write(&format!(
                "{what}: {} video and {audio} audio sample time(s) did not move forward \
                 (moved one tick past the previous, video only in presentation order)",
                self.video.nudged
            ));
        }
    }
}

/// Logs when the finished file `part` holds fewer (or more) video samples than were
/// written to it: the sink writer drops samples without an error.
fn check_written(what: &str, part: &Path, written: u64) {
    let held = dejavu_core::mp4::read_tracks_path(part).map(|t| {
        t.iter()
            .find(|t| &t.handler == b"vide")
            .map_or(0, |v| v.samples.len() as u64)
    });
    match held {
        Ok(n) if n == written => {}
        Ok(n) => dejavu_core::log::write(&format!(
            "{what}: wrote {written} video samples but {} holds {n}",
            file_name(part)
        )),
        Err(e) => dejavu_core::log::write(&format!(
            "{what}: could not count the video samples of {}: {e}",
            file_name(part)
        )),
    }
}

/// Writes a sample read from an input, after its time was set for the output. The
/// reader of a file Media Foundation stamped Windows 10 (what DejaVu.exe writes; see
/// `reader_mistime_fixture` in tests/remux.rs) also hands over each sample's decode
/// time (`MFSampleExtension_DecodeTimestamp`) when the track has a composition offset,
/// as a `seg_` file whose video starts after its audio does. The sink writer orders by
/// that time: left as read, the second segment of a save restarts near 0 and the
/// writer silently drops every one of its video samples. Without it the writer derives
/// decode times from the sample times, as for every input that carries none.
unsafe fn write_copied(writer: &IMFSinkWriter, stream: u32, sample: &IMFSample) -> Result<()> {
    unsafe {
        sample.DeleteItem(&MFSampleExtension_DecodeTimestamp)?;
        writer.WriteSample(stream, sample)
    }
}

/// Reads every selected stream of one input to its end, handing each sample of a
/// mapped stream to `write` with its output stream index.
fn copy_file(
    reader: &IMFSourceReader,
    stream_map: &HashMap<u32, u32>,
    mut write: impl FnMut(u32, &IMFSample) -> Result<()>,
) -> Result<()> {
    let mut ended = 0;
    while ended < stream_map.len() {
        let r = read_sample(reader, ANY_STREAM)?;
        if r.flags & EOS != 0 {
            ended += 1;
        }
        let Some(sample) = r.sample else { continue };
        if let Some(&out) = stream_map.get(&r.index) {
            write(out, &sample)?;
        }
    }
    Ok(())
}

/// Adds a writer stream from the reader's first native type of the wanted major
/// type; `None` when the reader has none.
fn declare_stream(
    writer: &IMFSinkWriter,
    reader: &IMFSourceReader,
    wanted: GUID,
) -> Result<Option<u32>> {
    for (_, t) in native_types(reader) {
        if unsafe { t.GetMajorType()? } == wanted {
            return add_stream(writer, &t).map(Some);
        }
    }
    Ok(None)
}

/// Pass-through: the output type is the input type.
fn add_stream(writer: &IMFSinkWriter, t: &IMFMediaType) -> Result<u32> {
    unsafe {
        let index = writer.AddStream(t)?;
        writer.SetInputMediaType(index, t, None)?;
        Ok(index)
    }
}

/// Joins a video-only file and an audio file onto one timeline, timestamps untouched,
/// through a part file renamed into place once written and named. Every audio stream is
/// kept (see [`mux_parallel_part`]). On failure neither the part file nor `output` is
/// left behind.
pub fn mux_parallel(video: &Path, audio: &Path, output: &Path) -> std::result::Result<(), String> {
    let part = part_path(output);
    let _ = std::fs::remove_file(&part);
    let result = mux_parallel_part(video, audio, &part).and_then(|tracks| {
        if let Err(e) = name_part(&part, &titles_of(&tracks), false) {
            dejavu_core::log::write(&format!("save: could not name audio tracks: {e}"));
        }
        std::fs::rename(&part, output).map_err(|e| e.to_string())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// Writes `video`'s video and every audio stream of `audio` to `part`, which must be a
/// part file: output audio stream `k` is `audio`'s `k`-th audio `trak` (the reader lists
/// them in reverse), so the returned titles (the `aud_` sidecar's, or `Mix` for one
/// stream, see [`reader_tracks`]) name the output in `trak` order. Samples are fed in
/// timestamp order so the sink writer interleaves as it goes instead of buffering a
/// whole stream. The writer is closed before this returns; the caller names and
/// renames the part file.
#[doc(hidden)]
pub fn mux_parallel_part(
    video: &Path,
    audio: &Path,
    part: &Path,
) -> std::result::Result<Vec<Track>, String> {
    let audio_path = audio;
    let video_path = video;
    // The vid_ file is fragmented: its video takes its times and keys from its trun
    // boxes, as a save's copy does (see `copy_all`).
    let keys = true_keys(video_path);
    let mut written = 0u64;
    let mut run = || -> Result<Vec<Track>> {
        ensure_started()?;
        let video = open(video_path)?;
        let hook = copy_hook();
        let mut map = keys
            .as_ref()
            .filter(|_| !hook.unguarded)
            .map(|k| FrameMap::new(&k.frames));
        let guard_video = !hook.unguarded && keys.as_ref().is_some_and(|k| in_order(&k.frames));
        let mut fault = Mistime::new(hook, keys.as_ref());
        let mut counts = Counts::new();
        // The next video sample with its true time, duration and key.
        let mut next_video = |map: &mut Option<FrameMap>| -> Result<Option<(IMFSample, i64)>> {
            let Some((s, time)) = read(&video, FIRST_VIDEO)? else {
                return Ok(None);
            };
            let time = fault.apply(&s, time)?;
            let said = unsafe { s.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let size = unsafe { s.GetTotalLength() }.unwrap_or(0);
            match map.as_mut().and_then(|m| m.next(time, size, said)) {
                Some(f) => unsafe {
                    s.SetSampleTime(f.pts_100ns)?;
                    s.SetSampleDuration(f.duration_100ns)?;
                    s.SetUINT32(&MFSampleExtension_CleanPoint, f.key as u32)?;
                    Ok(Some((s, f.pts_100ns)))
                },
                None => {
                    if let Some(k) = &keys {
                        unsafe {
                            s.SetUINT32(&MFSampleExtension_CleanPoint, k.is_key(time, said) as u32)?
                        };
                    }
                    Ok(Some((s, time)))
                }
            }
        };
        let audio = open(audio_path)?;
        let streams = audio_streams_in_trak_order(&audio)?;
        if streams.is_empty() {
            return Err(windows::core::Error::from(MF_E_INVALIDSTREAMNUMBER));
        }
        let tracks = reader_tracks(streams.len(), Some(audio_path));
        let writer = file_writer(part)?;
        unsafe {
            let video_out = add_stream(&writer, &video.GetNativeMediaType(FIRST_VIDEO, 0)?)?;
            audio.SetStreamSelection(ALL_STREAMS, false)?;
            let mut outs = vec![video_out];
            for &s in &streams {
                audio.SetStreamSelection(s, true)?;
                outs.push(add_stream(&writer, &audio.GetNativeMediaType(s, 0)?)?);
            }
            writer.BeginWriting()?;

            // Slot 0 is the video; slot k + 1 the k-th audio trak.
            let mut next = vec![next_video(&mut map)?];
            for &s in &streams {
                next.push(read(&audio, s)?);
            }
            loop {
                let times: Vec<Option<i64>> =
                    next.iter().map(|n| n.as_ref().map(|s| s.1)).collect();
                let Some(i) = mux_pick(&times) else { break };
                if let Some((s, time)) = next[i].take() {
                    let at = match i {
                        0 if guard_video => counts.video.time(time),
                        0 => counts.video.pass(time),
                        _ if hook.unguarded => counts.audio(outs[i]).pass(time),
                        _ => counts.audio(outs[i]).time(time),
                    };
                    if at != time {
                        s.SetSampleTime(at)?;
                    }
                    write_copied(&writer, outs[i], &s)?;
                }
                next[i] = if i == 0 {
                    next_video(&mut map)?
                } else {
                    read(&audio, streams[i - 1])?
                };
            }
            writer.Finalize()?;
        }
        if let Some(why) = map.as_ref().and_then(FrameMap::mismatch) {
            dejavu_core::log::write(&format!("join: {}: {why}", file_name(video_path)));
        }
        counts.log("join");
        written = counts.video.written;
        Ok(tracks)
    };
    let tracks = run().map_err(hr_text)?;
    check_written("join", part, written);
    Ok(tracks)
}

/// What a trim wrote. Times are in the source's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trimmed {
    pub path: PathBuf,
    /// The pts of the key the new file starts at: the snapped key the UI showed, give or
    /// take the half frame of clock skew between the MP4 index and Media Foundation.
    pub start_100ns: i64,
    /// The end of the last video frame written (a few frames past the out point when
    /// B-frames needed them).
    pub end_100ns: i64,
}

/// Writes `start_key_100ns..out_100ns` of `src` to the new file `dst` without
/// re-encoding: the output starts at the key the reader reaches at `start_key_100ns`
/// (within half a frame) and ends within one frame of `out_100ns`. `src` is only ever
/// opened for reading, through Media Foundation; `dst` must not exist, and on failure
/// neither `dst` nor its part file is left behind.
pub fn trim(
    src: &Path,
    start_key_100ns: i64,
    out_100ns: i64,
    dst: &Path,
) -> std::result::Result<Trimmed, String> {
    let clock = std::time::Instant::now();
    let result = trim_checked(src, start_key_100ns, out_100ns, dst);
    match &result {
        Ok(t) => dejavu_core::log::write(&format!(
            "trim: {} {}..{} -> {} ({} ms)",
            file_name(src),
            seconds(t.start_100ns),
            seconds(out_100ns),
            file_name(dst),
            clock.elapsed().as_millis()
        )),
        Err(e) => dejavu_core::log::write(&format!("trim failed: {e}")),
    }
    result
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn seconds(t: i64) -> String {
    format!("{:.3}s", t as f64 / 10_000_000.0)
}

fn trim_checked(
    src: &Path,
    start_key: i64,
    out: i64,
    dst: &Path,
) -> std::result::Result<Trimmed, String> {
    use dejavu_core::naming::{enough_space, path_too_long};
    use dejavu_core::trim_plan::{MIN_TRIM_100NS, estimate_bytes};

    if out.saturating_sub(start_key) < MIN_TRIM_100NS {
        return Err("A trim must be at least 1 second long.".into());
    }
    if dst.exists() {
        return Err(format!("{} already exists.", file_name(dst)));
    }
    if path_too_long(dst) {
        return Err(crate::buffer::PATH_TOO_LONG.into());
    }
    // A shrunk clip (our own moov-first AV1 with a `dejv` marker) is cut from its
    // sample tables, keeping every audio track; anything else goes through MF.
    let marker = dejavu_core::mp4::read_marker_path(src);
    let (reader, length) = match marker {
        Some(_) => {
            let info = dejavu_core::mp4::read_info_path(src, dejavu_core::mp4::Detail::Summary)
                .map_err(|e| format!("Can't read {}: {e}", file_name(src)))?;
            (None, info.duration_100ns)
        }
        None => {
            ensure_started().map_err(hr_text)?;
            let reader = open(src).map_err(hr_text)?;
            let length = duration(&reader).unwrap_or(0);
            (Some(reader), length)
        }
    };

    let file_bytes = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let need = estimate_bytes(file_bytes, length, start_key, out);
    let dir = dst.parent().unwrap_or(Path::new("."));
    if let Some((root, available)) = crate::buffer::free_space(dir)
        && !enough_space(available, need)
    {
        return Err(format!(
            "Not enough free space on {root} for the trimmed clip."
        ));
    }

    let mut part = OsString::from(dst.as_os_str());
    part.push(dejavu_core::naming::PART_SUFFIX);
    let part = PathBuf::from(part);
    let written = match (&reader, &marker) {
        (Some(reader), _) => {
            write_trim(reader, start_key, out, &part).inspect(|_| name_trim(src, reader, &part))
        }
        (None, Some(m)) => write_marked_trim(src, start_key, out, &part, m),
        (None, None) => Err("The clip could not be opened.".into()),
    };
    let result = written.and_then(|(start, end)| {
        // The writer is closed; the name was free at the start and is checked again so
        // a file that appeared meanwhile is never replaced.
        if dst.exists() {
            return Err(format!("{} already exists.", file_name(dst)));
        }
        std::fs::rename(&part, dst).map_err(|e| e.to_string())?;
        Ok(Trimmed {
            path: dst.to_path_buf(),
            start_100ns: start,
            end_100ns: end,
        })
    });
    if result.is_err() {
        // Only the part file is ours: `dst` is never touched on failure.
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// The source's duration in 100 ns, from the media source.
fn duration(reader: &IMFSourceReader) -> Option<i64> {
    let v = unsafe {
        reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
    }
    .ok()?;
    u64::try_from(&v).ok().and_then(|d| i64::try_from(d).ok())
}

/// One frame of the video type, from its frame rate; 1/60 s when it has none.
fn frame_duration(t: &IMFMediaType) -> i64 {
    let packed = unsafe { t.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0);
    let (num, den) = ((packed >> 32) as i64, (packed & 0xffff_ffff) as i64);
    if num > 0 && den > 0 {
        10_000_000 * den / num
    } else {
        166_667
    }
}

/// Patches the MF trim's part file with the source's audio titles (in `trak` order,
/// track 1 enabled, the rest flags 2 in one group, as a save writes them) and the
/// source's video `colr` when it has one. A trim whose tracks could not be named is
/// still kept: unnamed tracks lose labels, never the clip.
fn name_trim(src: &Path, reader: &IMFSourceReader, part: &Path) {
    let count = audio_streams_in_trak_order(reader).map_or(0, |a| a.len());
    let titles = titles_of(reader_tracks(count, Some(src)).iter());
    let colr = dejavu_core::mp4::read_tracks_path(src).ok().and_then(|t| {
        t.iter()
            .find(|t| &t.handler == b"vide")
            .and_then(|v| v.colour)
    });
    if titles.is_empty() && colr.is_none() {
        return;
    }
    let patch = TrackPatch {
        names: titles.iter().cloned().map(Some).collect(),
        group_audio: !titles.is_empty(),
        colr,
    };
    if let Err(e) = mp4_tracks::patch_file(part, &patch) {
        dejavu_core::log::write(&format!("trim: could not name audio tracks: {e}"));
    }
}

/// One audio stream of an MF trim: its reader and writer indices, the gate that holds
/// it until the video start is known, and the samples the gate may still write.
struct TrimAudio {
    input: u32,
    output: u32,
    gate: dejavu_core::trim_plan::AudioGate,
    pending: HashMap<u64, IMFSample>,
    ended: bool,
}

/// Copies the trim into `part` and returns the actual start and the video end, both in
/// source time. Every audio stream is kept, declared in `trak` order, each behind its
/// own gate. The writer is dropped before this returns, so the part file is closed for
/// the patch, the rename or the delete.
fn write_trim(
    reader: &IMFSourceReader,
    start_key: i64,
    out: i64,
    part: &Path,
) -> std::result::Result<(i64, i64), String> {
    use dejavu_core::trim_plan::{AudioGate, VideoCutter};

    let mut video = None;
    for (i, t) in native_types(reader) {
        let major = unsafe { t.GetMajorType() }.map_err(hr_text)?;
        if major == MFMediaType_Video && video.is_none() {
            video = Some((i, t));
        }
    }
    let Some((video_in, video_type)) = video else {
        return Err("The clip has no video to trim.".into());
    };
    let audio_types = audio_streams_in_trak_order(reader)
        .and_then(|a| {
            a.into_iter()
                .map(|i| unsafe { reader.GetNativeMediaType(i, 0) }.map(|t| (i, t)))
                .collect::<Result<Vec<_>>>()
        })
        .map_err(hr_text)?;

    let run = || -> std::result::Result<(i64, i64), String> {
        let writer = file_writer(part).map_err(hr_text)?;
        let video_out = add_stream(&writer, &video_type).map_err(hr_text)?;
        // Output audio stream k is the source's k-th audio trak.
        let mut audio = Vec::with_capacity(audio_types.len());
        for (input, t) in &audio_types {
            audio.push(TrimAudio {
                input: *input,
                output: add_stream(&writer, t).map_err(hr_text)?,
                gate: AudioGate::new(out),
                pending: HashMap::new(),
                ended: false,
            });
        }
        unsafe {
            reader
                .SetStreamSelection(ALL_STREAMS, false)
                .and_then(|()| reader.SetStreamSelection(video_in, true))
                .map_err(hr_text)?;
            for a in &audio {
                reader.SetStreamSelection(a.input, true).map_err(hr_text)?;
            }
            let position =
                windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(start_key);
            reader
                .SetCurrentPosition(&GUID::zeroed(), &position)
                .map_err(hr_text)?;
            writer.BeginWriting().map_err(hr_text)?;
        }

        let mut cutter = VideoCutter::new(start_key, out, frame_duration(&video_type));
        // Video samples the cutter may still write, by id.
        let mut pending_video: HashMap<u64, (IMFSample, i64)> = HashMap::new();
        let mut next_id = 0u64;
        let mut video_ended = false;
        let mut written_video = 0u64;
        let mut end = i64::MIN;
        let counts = std::cell::RefCell::new(Counts::new());

        let write_video = |id: u64,
                           start: i64,
                           pending: &mut HashMap<u64, (IMFSample, i64)>,
                           end: &mut i64|
         -> Result<()> {
            if let Some((s, pts)) = pending.remove(&id) {
                unsafe {
                    let duration = s.GetSampleDuration().unwrap_or(0);
                    *end = (*end).max(pts + duration);
                    // Only a key within the half-frame tolerance lies before the start.
                    // The source's own order stands; a time that does not move
                    // forward is counted for the log.
                    let at = counts.borrow_mut().video.pass((pts - start).max(0));
                    s.SetSampleTime(at)?;
                    write_copied(&writer, video_out, &s)?;
                }
            }
            Ok(())
        };
        let write_audio = |a: &mut TrimAudio, id: u64, time: i64| -> Result<()> {
            if let Some(s) = a.pending.remove(&id) {
                unsafe {
                    let at = counts.borrow_mut().audio(a.output).time(time);
                    s.SetSampleTime(at)?;
                    write_copied(&writer, a.output, &s)?;
                }
            }
            Ok(())
        };

        loop {
            let audio_done = audio.iter().all(|a| a.ended || a.gate.done());
            if (cutter.done() || video_ended) && audio_done {
                break;
            }
            let r = read_sample(reader, ANY_STREAM).map_err(hr_text)?;
            let is_video = r.index == video_in;
            let slot = audio.iter().position(|a| a.input == r.index);
            if r.flags & EOS != 0 {
                if is_video {
                    video_ended = true;
                } else if let Some(k) = slot {
                    audio[k].ended = true;
                } else {
                    // An end of stream for no stream of ours says nothing about ours:
                    // the loop ends once video and every audio track are done.
                    continue;
                }
            }
            let Some(sample) = r.sample else { continue };
            let pts = unsafe { sample.GetSampleTime() }.unwrap_or(r.time);
            let id = next_id;
            next_id += 1;
            if is_video {
                let key =
                    unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
                let had_start = cutter.start().is_some();
                pending_video.insert(id, (sample, pts));
                let emit = cutter.push(id, pts, key);
                if let Some(start) = cutter.start() {
                    for v in emit {
                        write_video(v, start, &mut pending_video, &mut end).map_err(hr_text)?;
                        written_video += 1;
                    }
                    if !had_start {
                        for a in audio.iter_mut() {
                            for (id, time) in a.gate.release(start) {
                                write_audio(a, id, time).map_err(hr_text)?;
                            }
                            a.pending.clear();
                        }
                    }
                }
                let held = cutter.held();
                pending_video.retain(|k, _| held.contains(k));
            } else if let Some(k) = slot {
                let a = &mut audio[k];
                a.pending.insert(id, sample);
                for (id, time) in a.gate.push(id, pts, cutter.start()) {
                    write_audio(a, id, time).map_err(hr_text)?;
                }
                if cutter.start().is_some() {
                    a.pending.clear();
                } else {
                    // Each gate drops its oldest first and ids only grow, so what it
                    // holds is every id of its stream from its oldest on (at most
                    // `AUDIO_HOLD_100NS` of audio per stream).
                    match a.gate.held().next() {
                        Some(oldest) => a.pending.retain(|k, _| *k >= oldest),
                        None => a.pending.clear(),
                    }
                }
            }
        }
        let Some(start) = cutter.start() else {
            return Err("The clip has no keyframe at or after the trim start.".into());
        };
        for v in cutter.finish() {
            write_video(v, start, &mut pending_video, &mut end).map_err(hr_text)?;
            written_video += 1;
        }
        if written_video == 0 {
            return Err("The clip has no video between the trim points.".into());
        }
        unsafe { writer.Finalize() }.map_err(hr_text)?;
        drop(writer);
        counts.borrow().log("trim");
        check_written("trim", part, written_video);
        Ok((start, end))
    };
    run()
}

/// `pts - dts` of a track without `ctts`, in its timescale: empty edits before the
/// first media edit delay it, that edit's `media_time` moves it earlier.
fn edit_shift(t: &dejavu_core::mp4::TrackTable, movie_ts: u32) -> i64 {
    let mut empty = 0u64;
    for e in &t.edits {
        if e.media_time >= 0 {
            let delay = if movie_ts > 0 {
                (empty as u128 * t.timescale as u128 / movie_ts as u128) as i64
            } else {
                0
            };
            return delay - e.media_time;
        }
        empty += e.segment_duration;
    }
    0
}

fn ticks_to_100ns(ticks: i64, timescale: u32) -> i64 {
    (ticks as i128 * 10_000_000 / timescale.max(1) as i128) as i64
}

fn round_to_ticks(t_100ns: i64, timescale: u32) -> i64 {
    let v = t_100ns as i128 * timescale as i128;
    ((v + v.signum() * 5_000_000) / 10_000_000) as i64
}

/// The trim of a shrunk clip: the source is our own moov-first AV1 (closed GOPs, no
/// `ctts`), so samples are copied straight from its sample tables into a Stage 3
/// `Mp4Writer`. Every audio track is kept in source order with its config, handler
/// name and `tkhd` flags, and the file gets a derived `dejv` marker so it is never
/// shrunk again. Cut with the same `VideoCutter` and `keep_audio` as the MF trim.
fn write_marked_trim(
    src: &Path,
    start_key: i64,
    out: i64,
    part: &Path,
    marker: &str,
) -> std::result::Result<(i64, i64), String> {
    use std::io::{Read, Seek, SeekFrom};

    use dejavu_core::mp4::{self, Detail, TrackTable};
    use dejavu_core::mp4_write::{AudioTrack, MdatMode, Mp4Writer, VideoTrack};
    use dejavu_core::size_policy::derived_marker_json;
    use dejavu_core::trim_plan::{VideoCutter, keep_audio};

    use crate::transcode::{channels, esds_bitrates, measured_bitrate, movie_timescale};

    let read_err = |e: mp4::Mp4Error| format!("Can't read {}: {e}", file_name(src));
    let info = mp4::read_info_path(src, Detail::Summary).map_err(read_err)?;
    let tracks = mp4::read_tracks_path(src).map_err(read_err)?;
    let mut file = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let movie_ts = movie_timescale(&mut file)?;
    let video = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .ok_or("The clip has no video to trim.")?;
    let av1c = video
        .av1c
        .clone()
        .ok_or("The shrunk clip has no AV1 configuration.")?;
    let audio: Vec<&TrackTable> = tracks.iter().filter(|t| &t.handler == b"soun").collect();

    // Video: decode order is presentation order (no ctts).
    let v_shift = edit_shift(video, movie_ts);
    let v_pts = |dts: i64| ticks_to_100ns(dts + v_shift, video.timescale);
    let frame = video.samples.first().map_or(166_667, |s| {
        ticks_to_100ns(s.duration as i64, video.timescale)
    });
    let mut cutter = VideoCutter::new(start_key, out, frame);
    let mut keep: Vec<usize> = Vec::new();
    for (i, s) in video.samples.iter().enumerate() {
        keep.extend(
            cutter
                .push(i as u64, v_pts(s.dts), s.key)
                .into_iter()
                .map(|id| id as usize),
        );
        if cutter.done() {
            break;
        }
    }
    keep.extend(cutter.finish().into_iter().map(|id| id as usize));
    let start = cutter
        .start()
        .ok_or("The clip has no keyframe at or after the trim start.")?;
    let (Some(&first), Some(&last)) = (keep.first(), keep.last()) else {
        return Err("The clip has no video between the trim points.".into());
    };
    let first_dts = video.samples[first].dts;
    let last_s = video.samples[last];
    let end = v_pts(last_s.dts) + ticks_to_100ns(last_s.duration as i64, video.timescale);

    let mut w = Mp4Writer::create(part, MdatMode::Temp).map_err(|e| format!("create part: {e}"))?;
    let vid = w.add_video(VideoTrack {
        width: info.width,
        height: info.height,
        timescale: video.timescale,
        av1c,
        colour: video.colour,
        edits: Vec::new(),
    });
    // (out time in 100 ns, track id, source sample, out dts)
    let mut items: Vec<(i64, u32, mp4::SampleRef, i64)> = keep
        .iter()
        .map(|&i| {
            let s = video.samples[i];
            let dts = s.dts - first_dts;
            (ticks_to_100ns(dts, video.timescale), vid, s, dts)
        })
        .collect();
    for t in &audio {
        let asc = t
            .asc
            .clone()
            .ok_or("audio track without an AudioSpecificConfig")?;
        let (max_bitrate, avg_bitrate) = esds_bitrates(&t.sample_entry)
            .filter(|&(_, avg)| avg > 0)
            .unwrap_or_else(|| {
                let b = measured_bitrate(t);
                (b, b)
            });
        let id = w.add_audio(AudioTrack {
            timescale: t.timescale,
            channels: channels(&t.sample_entry),
            asc,
            avg_bitrate,
            max_bitrate,
            handler: t.name.clone(),
            edits: Vec::new(),
            tkhd: Some((t.tkhd_flags, t.alternate_group)),
        });
        let shift = edit_shift(t, movie_ts);
        for s in &t.samples {
            let pts = ticks_to_100ns(s.dts + shift, t.timescale);
            if keep_audio(pts, start, out) {
                items.push((
                    pts - start,
                    id,
                    *s,
                    round_to_ticks(pts - start, t.timescale),
                ));
            }
        }
    }
    // Interleaved by time; each track's own order is kept (the sort is stable).
    items.sort_by_key(|i| i.0);
    let mut buf = Vec::new();
    for (_, id, s, dts) in items {
        buf.resize(s.size as usize, 0);
        file.seek(SeekFrom::Start(s.offset))
            .and_then(|_| file.read_exact(&mut buf))
            .map_err(|e| format!("read {}: {e}", file_name(src)))?;
        w.write(id, dts, s.duration, s.key, &buf)
            .map_err(|e| format!("write: {e}"))?;
    }
    w.set_marker(&derived_marker_json(marker));
    w.finish().map_err(|e| format!("finish: {e}"))?;
    Ok((start, end))
}

/// The next sample of `stream` and its time; `None` at end of stream.
fn read(reader: &IMFSourceReader, stream: u32) -> Result<Option<(IMFSample, i64)>> {
    loop {
        let r = read_sample(reader, stream)?;
        if let Some(s) = r.sample {
            let time = unsafe { s.GetSampleTime()? };
            return Ok(Some((s, time)));
        }
        if r.flags & EOS != 0 {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mf::tests::fake;
    use windows::Win32::Foundation::E_FAIL;

    const READER_ERROR: u32 = MF_SOURCE_READERF_ERROR.0 as u32;

    #[test]
    fn layout_place_matches_by_title_not_kind() {
        let mut layout = TrackSet::default();
        layout.insert(Track::mix());
        layout.insert(Track::app("spotify", "Spotify"));
        layout.insert(Track::mic());
        // A segment whose sidecar was lost reads the app back as a Device.
        assert_eq!(layout_place(&layout, &Track::device("Spotify")), Some(1));
        assert_eq!(
            layout_place(&layout, &Track::app("spotify", "Spotify")),
            Some(1)
        );
        assert_eq!(layout_place(&layout, &Track::mic()), Some(2));
        assert_eq!(layout_place(&layout, &Track::device("Headset")), None);
        // Whole-value matching is what lost that audio.
        assert_eq!(layout.index_of(&Track::device("Spotify")), None);
    }

    #[test]
    fn copy_file_stops_on_reader_error() {
        // Two mapped streams, error with no sample and no EOS: the concat loop used to
        // read again forever.
        let (reader, calls) = fake(READER_ERROR);
        let map = HashMap::from([(0, 0), (1, 1)]);
        let mut written = 0;
        let r = copy_file(&reader, &map, |_, _| {
            written += 1;
            Ok(())
        });
        assert_eq!(r.err().map(|e| e.code()), Some(E_FAIL));
        assert_eq!((calls(), written), (1, 0));
    }

    #[test]
    fn mistime_moves_each_fragment_whose_key_is_inside_it() {
        // Fragment 0 opens on its key, fragment 1 has its key at its third sample,
        // fragment 2 has no key.
        let frames: Vec<FragmentFrame> = (0..10u32)
            .map(|i| FragmentFrame {
                pts_100ns: i as i64 * 100,
                duration_100ns: 100,
                key: i == 0 || i == 6,
                size: 1,
                fragment: match i {
                    0..4 => 0,
                    4..8 => 1,
                    _ => 2,
                },
            })
            .collect();
        assert_eq!(
            mistime_steps(&frames),
            vec![0, 0, 0, 0, 200, 200, 200, 200, 0, 0]
        );
        assert!(mistime_steps(&[]).is_empty());
        // Off unless the hook asks.
        let keys = FragmentKeys {
            frames,
            ..FragmentKeys::default()
        };
        assert!(
            Mistime::new(CopyHook::default(), Some(&keys))
                .steps
                .is_empty()
        );
        let on = CopyHook {
            mistime: true,
            ..CopyHook::default()
        };
        assert_eq!(Mistime::new(on, Some(&keys)).steps[4], 200);
        assert!(Mistime::new(on, None).steps.is_empty());
    }

    #[test]
    fn copy_hook_is_per_thread() {
        let on = CopyHook {
            mistime: true,
            unguarded: true,
        };
        set_copy_hook(on);
        assert_eq!(copy_hook(), on);
        assert_eq!(
            std::thread::spawn(copy_hook).join().unwrap(),
            CopyHook::default()
        );
        set_copy_hook(CopyHook::default());
        assert_eq!(copy_hook(), CopyHook::default());
    }

    #[test]
    fn copy_file_counts_eos_per_stream() {
        let (reader, calls) = fake(EOS);
        let map = HashMap::from([(0, 0), (1, 1)]);
        assert!(copy_file(&reader, &map, |_, _| Ok(())).is_ok());
        assert_eq!(calls(), 2);
    }

    #[test]
    fn mux_read_stops_on_reader_error() {
        let (reader, calls) = fake(READER_ERROR);
        let r = read(&reader, FIRST_AUDIO);
        assert_eq!(r.err().map(|e| e.code()), Some(E_FAIL));
        assert_eq!(calls(), 1);
    }

    #[test]
    fn mux_read_none_at_eos() {
        let (reader, calls) = fake(EOS);
        assert!(read(&reader, FIRST_VIDEO).unwrap().is_none());
        assert_eq!(calls(), 1);
    }
}
