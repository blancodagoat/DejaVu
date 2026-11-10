//! Pass-through remuxing (port of `Mp4Concat.cs`): compressed H.264/AAC samples are
//! copied between containers with retimed timestamps — fast, lossless, no transforms.
//! `concat` appends files end to end; `mux_parallel` joins a video file and an audio
//! file onto one timeline.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use dejavu_core::mp4::{FragmentKeys, fragment_keys_path};
use dejavu_core::remux_plan::{
    ConcatPlan, Retimer, RunSplit, StreamInfo, mux_take_video, plan_concat, runs_text,
    split_reason, split_runs,
};
use dejavu_core::tracks::{Track, TrackSet};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, HSTRING, Result};

use crate::mf::{EOS, ensure_started, hr_text, read_sample, sink_writer_attrs};

const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const FIRST_AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

/// MF URLs are wide strings; a path never goes through ANSI.
fn open(path: &Path) -> Result<IMFSourceReader> {
    unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path), None) }
}

/// A sink writer for file-to-file remuxing. Throttling MUST be disabled: it paces
/// WriteSample for live pipelines, and on 60-second inputs it blocks the call for
/// minutes — killed mid-crawl, the output is a full-size file with no index that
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
    let readers: Vec<IMFSourceReader> = opened.iter().map(|(_, r)| r.clone()).collect();
    let keys: Vec<Option<FragmentKeys>> = opened.iter().map(|(p, _)| true_keys(p)).collect();
    write_clip(&readers, &keys, output)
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

/// Writes one clip from `readers` through a part file, renamed into place only when
/// whole. On failure neither the part file nor the clip is left behind.
fn write_clip(
    readers: &[IMFSourceReader],
    keys: &[Option<FragmentKeys>],
    output: &Path,
) -> std::result::Result<(), String> {
    // Write aside, move once: the save root can be a OneDrive-synced folder, and the
    // sync engine grabs a growing MP4 that has no moov box yet — uploading garbage
    // and sometimes holding the handle mid-write.
    let mut temp = OsString::from(output.as_os_str());
    temp.push(dejavu_core::naming::PART_SUFFIX);
    let temp = PathBuf::from(temp);
    let result = write_all(readers, keys, &temp)
        .and_then(|()| std::fs::rename(&temp, output).map_err(|e| e.to_string()));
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
    let meta = opened
        .iter()
        .map(|(p, r)| scan(r, Some(p)))
        .collect::<Result<Vec<_>>>()
        .map_err(hr_text)?;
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
        let error = write_clip(&readers, &keys, &path).err();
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

/// Pre-scans one reader: the last video stream wins, any audio stream makes the one
/// `Mix` track (Task 11 reads names). `path` is the file behind the reader, used for
/// the HDR flag from the sample entry; `None` or any read error means SDR (every
/// stage 1 to 3 file is 8-bit).
fn scan(reader: &IMFSourceReader, path: Option<&Path>) -> Result<StreamInfo> {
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
    for (_, t) in native_types(reader) {
        let major = unsafe { t.GetMajorType()? };
        if major == MFMediaType_Video {
            info.has_video = true;
            info.subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE)? }.to_u128();
            info.frame_size = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE)? };
        } else if major == MFMediaType_Audio {
            info.audio.insert(Track::mix());
        }
    }
    Ok(info)
}

/// The writer is dropped before this returns, so the part file is closed for the
/// rename or the delete.
fn write_all(
    readers: &[IMFSourceReader],
    keys: &[Option<FragmentKeys>],
    output: &Path,
) -> std::result::Result<(), String> {
    // Pre-scan every input before declaring the writer's streams. Declaring from the
    // first input broke two real-world ways: audio appearing in a later segment
    // (autostart before the endpoint wakes → AddStream after BeginWriting throws and
    // the save fails), and a resolution change mid-buffer (auto mode crossing
    // mixed-resolution monitors → the clip decodes as garbage past the seam). Video is
    // declared from the NEWEST segment's type; older segments with a different video
    // format are dropped — recent footage wins. A run from `concat_runs` holds one
    // format, so nothing drops there.
    let meta = readers
        .iter()
        .map(|r| scan(r, None))
        .collect::<Result<Vec<_>>>()
        .map_err(hr_text)?;
    let plan = plan_concat(&meta);
    if plan.dropped > 0 {
        dejavu_core::log::write(&format!(
            "save: dropped {} older segment(s) with a different video format",
            plan.dropped
        ));
    }

    let writer = file_writer(output).map_err(hr_text)?;
    let declare = |r: Option<usize>, major| match r {
        Some(r) => declare_stream(&writer, &readers[r], major),
        None => Ok(None),
    };
    let video_out = declare(plan.newest, MFMediaType_Video).map_err(hr_text)?;
    let audio_out = declare(plan.audio_from, MFMediaType_Audio).map_err(hr_text)?;
    if video_out.is_none() && audio_out.is_none() {
        return Err("None of the buffered segments hold usable streams.".to_string());
    }
    copy_all(readers, keys, &plan, &writer, video_out, audio_out).map_err(hr_text)
}

fn copy_all(
    readers: &[IMFSourceReader],
    keys: &[Option<FragmentKeys>],
    plan: &ConcatPlan,
    writer: &IMFSinkWriter,
    video_out: Option<u32>,
    audio_out: Option<u32>,
) -> Result<()> {
    unsafe { writer.BeginWriting()? };
    let mut retimer = Retimer::default();
    let inputs = readers.iter().zip(keys).zip(&plan.include);
    for ((reader, keys), _) in inputs.filter(|(_, inc)| **inc) {
        unsafe { reader.SetStreamSelection(ALL_STREAMS, true)? };

        let mut stream_map = HashMap::new();
        for (i, t) in native_types(reader) {
            let major = unsafe { t.GetMajorType()? };
            let out = if major == MFMediaType_Video {
                video_out
            } else if major == MFMediaType_Audio {
                audio_out
            } else {
                None
            };
            if let Some(o) = out {
                stream_map.insert(i, o);
            }
        }
        if stream_map.is_empty() {
            continue;
        }

        copy_file(reader, &stream_map, |out, sample| unsafe {
            let time = sample.GetSampleTime()?;
            if Some(out) == video_out
                && let Some(k) = keys
            {
                let said = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                sample.SetUINT32(&MFSampleExtension_CleanPoint, k.is_key(time, said) as u32)?;
            }
            // Duration is optional on compressed samples; absent counts as zero.
            let duration = sample.GetSampleDuration().unwrap_or(0);
            sample.SetSampleTime(retimer.sample(time, duration))?;
            writer.WriteSample(out, sample)
        })?;
        retimer.end_file();
    }
    unsafe { writer.Finalize() }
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

/// Joins a video-only file and an audio-only file onto one timeline, timestamps
/// untouched. Samples are fed in timestamp order so the sink writer interleaves as it
/// goes instead of buffering a whole stream.
pub fn mux_parallel(video: &Path, audio: &Path, output: &Path) -> std::result::Result<(), String> {
    let run = || -> Result<()> {
        ensure_started()?;
        let video = open(video)?;
        let audio = open(audio)?;
        let writer = file_writer(output)?;
        unsafe {
            let video_out = add_stream(&writer, &video.GetNativeMediaType(FIRST_VIDEO, 0)?)?;
            let audio_out = add_stream(&writer, &audio.GetNativeMediaType(FIRST_AUDIO, 0)?)?;
            writer.BeginWriting()?;

            let mut next_video = read(&video, FIRST_VIDEO)?;
            let mut next_audio = read(&audio, FIRST_AUDIO)?;
            while let Some(take_video) = mux_take_video(
                next_video.as_ref().map(|s| s.1),
                next_audio.as_ref().map(|s| s.1),
            ) {
                if take_video {
                    if let Some((s, _)) = next_video.take() {
                        writer.WriteSample(video_out, &s)?;
                    }
                    next_video = read(&video, FIRST_VIDEO)?;
                } else {
                    if let Some((s, _)) = next_audio.take() {
                        writer.WriteSample(audio_out, &s)?;
                    }
                    next_audio = read(&audio, FIRST_AUDIO)?;
                }
            }
            writer.Finalize()
        }
    };
    run().map_err(hr_text)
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
        (Some(reader), _) => write_trim(reader, start_key, out, &part),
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

/// Copies the trim into `part` and returns the actual start and the video end, both in
/// source time. The writer is dropped before this returns, so the part file is closed
/// for the rename or the delete.
fn write_trim(
    reader: &IMFSourceReader,
    start_key: i64,
    out: i64,
    part: &Path,
) -> std::result::Result<(i64, i64), String> {
    use dejavu_core::trim_plan::{AudioGate, VideoCutter};

    let mut video = None;
    let mut audio = None;
    for (i, t) in native_types(reader) {
        let major = unsafe { t.GetMajorType() }.map_err(hr_text)?;
        if major == MFMediaType_Video && video.is_none() {
            video = Some((i, t));
        } else if major == MFMediaType_Audio && audio.is_none() {
            audio = Some((i, t));
        }
    }
    let Some((video_in, video_type)) = video else {
        return Err("The clip has no video to trim.".into());
    };

    let run = || -> std::result::Result<(i64, i64), String> {
        let writer = file_writer(part).map_err(hr_text)?;
        let video_out = add_stream(&writer, &video_type).map_err(hr_text)?;
        let audio_io = match &audio {
            Some((i, t)) => Some((*i, add_stream(&writer, t).map_err(hr_text)?)),
            None => None,
        };
        unsafe {
            reader
                .SetStreamSelection(ALL_STREAMS, false)
                .and_then(|()| reader.SetStreamSelection(video_in, true))
                .map_err(hr_text)?;
            if let Some((a, _)) = audio_io {
                reader.SetStreamSelection(a, true).map_err(hr_text)?;
            }
            let position =
                windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(start_key);
            reader
                .SetCurrentPosition(&GUID::zeroed(), &position)
                .map_err(hr_text)?;
            writer.BeginWriting().map_err(hr_text)?;
        }

        let mut cutter = VideoCutter::new(start_key, out, frame_duration(&video_type));
        let mut gate = AudioGate::new(out);
        // Samples the cutter or the gate may still write, by id.
        let mut pending_video: HashMap<u64, (IMFSample, i64)> = HashMap::new();
        let mut pending_audio: HashMap<u64, IMFSample> = HashMap::new();
        let mut next_id = 0u64;
        let (mut video_ended, mut audio_ended) = (false, audio_io.is_none());
        let mut written_video = 0u64;
        let mut end = i64::MIN;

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
                    s.SetSampleTime((pts - start).max(0))?;
                    writer.WriteSample(video_out, &s)?;
                }
            }
            Ok(())
        };
        let write_audio =
            |id: u64, time: i64, pending: &mut HashMap<u64, IMFSample>| -> Result<()> {
                if let (Some(s), Some((_, a_out))) = (pending.remove(&id), audio_io) {
                    unsafe {
                        s.SetSampleTime(time)?;
                        writer.WriteSample(a_out, &s)?;
                    }
                }
                Ok(())
            };

        while !(video_ended && audio_ended) {
            if (cutter.done() || video_ended) && (gate.done() || audio_ended) {
                break;
            }
            let r = read_sample(reader, ANY_STREAM).map_err(hr_text)?;
            let is_video = r.index == video_in;
            if r.flags & EOS != 0 {
                if is_video {
                    video_ended = true;
                } else {
                    audio_ended = true;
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
                        for (a, time) in gate.release(start) {
                            write_audio(a, time, &mut pending_audio).map_err(hr_text)?;
                        }
                        pending_audio.clear();
                    }
                }
                let held = cutter.held();
                pending_video.retain(|k, _| held.contains(k));
            } else if Some(r.index) == audio_io.map(|a| a.0) {
                pending_audio.insert(id, sample);
                for (a, time) in gate.push(id, pts, cutter.start()) {
                    write_audio(a, time, &mut pending_audio).map_err(hr_text)?;
                }
                if cutter.start().is_some() {
                    pending_audio.clear();
                } else if let Some(oldest) = gate.held().next() {
                    // The gate drops its oldest first and ids only grow, so what it
                    // holds is every audio id from its oldest on.
                    pending_audio.retain(|k, _| *k >= oldest);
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
