//! Pass-through remuxing (port of `Mp4Concat.cs`): compressed H.264/AAC samples are
//! copied between containers with retimed timestamps — fast, lossless, no transforms.
//! `concat` appends files end to end; `mux_parallel` joins a video file and an audio
//! file onto one timeline.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use dejavu_core::remux_plan::{
    ConcatPlan, Retimer, RunSplit, StreamInfo, mux_take_video, plan_concat, runs_text,
    split_reason, split_runs,
};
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
    let readers: Vec<IMFSourceReader> = open_all(inputs).into_iter().map(|(_, r)| r).collect();
    if readers.is_empty() {
        return Err(NONE_READABLE.to_string());
    }
    write_clip(&readers, output)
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
fn write_clip(readers: &[IMFSourceReader], output: &Path) -> std::result::Result<(), String> {
    // Write aside, move once: the save root can be a OneDrive-synced folder, and the
    // sync engine grabs a growing MP4 that has no moov box yet — uploading garbage
    // and sometimes holding the handle mid-write.
    let mut temp = OsString::from(output.as_os_str());
    temp.push(dejavu_core::naming::PART_SUFFIX);
    let temp = PathBuf::from(temp);
    let result = write_all(readers, &temp)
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
        .map(|(_, r)| scan(r))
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
        let error = write_clip(&readers, &path).err();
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

/// Pre-scans one reader: the last video stream wins, any audio stream counts.
fn scan(reader: &IMFSourceReader) -> Result<StreamInfo> {
    let mut info = StreamInfo {
        has_video: false,
        subtype: 0,
        frame_size: 0,
        has_audio: false,
    };
    for (_, t) in native_types(reader) {
        let major = unsafe { t.GetMajorType()? };
        if major == MFMediaType_Video {
            info.has_video = true;
            info.subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE)? }.to_u128();
            info.frame_size = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE)? };
        } else if major == MFMediaType_Audio {
            info.has_audio = true;
        }
    }
    Ok(info)
}

/// The writer is dropped before this returns, so the part file is closed for the
/// rename or the delete.
fn write_all(readers: &[IMFSourceReader], output: &Path) -> std::result::Result<(), String> {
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
        .map(scan)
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
    copy_all(readers, &plan, &writer, video_out, audio_out).map_err(hr_text)
}

fn copy_all(
    readers: &[IMFSourceReader],
    plan: &ConcatPlan,
    writer: &IMFSinkWriter,
    video_out: Option<u32>,
    audio_out: Option<u32>,
) -> Result<()> {
    unsafe { writer.BeginWriting()? };
    let mut retimer = Retimer::default();
    for (reader, _) in readers.iter().zip(&plan.include).filter(|(_, inc)| **inc) {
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
