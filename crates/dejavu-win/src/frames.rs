//! Decoded video frames, tightly packed I420, for the shrink encoder and the quality
//! gate.
//!
//! A `FrameSource` reads the first video stream of a file through a source reader.
//! It tries the GPU first: a `GpuDevice` of its own (never the recorder's), hardware
//! transforms and the reader's video processor, which also scales to `scale_to`. If
//! the hardware reader can't be opened, set up or decode the first frame, the file is
//! reopened in software and `hardware()` is false.
//!
//! The source runs on the caller's thread, which must be in the MTA; it starts no
//! threads of its own.

use std::path::Path;

use dejavu_core::log;
use windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VT_UI8;
use windows::core::{HSTRING, Interface};

use crate::engine::device::GpuDevice;
use crate::mf::{EOS, ensure_started, hr_text, read_sample};
use crate::thumbs::{aperture, plane_rows, seek};

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const TYPE_CHANGED: u32 = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;
const SECOND: i64 = 10_000_000;

/// What the caller wants out of a `FrameSource`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameSpec {
    /// Scale every frame to this size (both even) on the reader's video processor.
    pub scale_to: Option<(u32, u32)>,
    /// Drop frames by pts down to at most this rate; `None` passes the recording's
    /// variable frame rate through untouched.
    pub max_fps: Option<u32>,
}

/// One decoded frame, tightly packed I420: `y` is `width * height` bytes, `u` and `v`
/// are `ceil(width / 2) * ceil(height / 2)` each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
    /// Counts the frames the source emitted, from 0.
    pub index: u32,
}

/// The decoded frame layout, from the reader's current type.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// Shown size (the minimum display aperture when it starts at 0,0).
    width: u32,
    height: u32,
    /// Coded rows of the Y plane (1088 for a 1080p H.264 stream, say).
    coded_height: u32,
    /// Bytes per row for buffers without `IMF2DBuffer2`.
    default_stride: u32,
}

/// The `max_fps` decimation: a frame is kept when `pts >= due(k)`, where
/// `due(k) = first + k * 10^7 / fps` counts from the first frame. After a kept frame
/// `k` moves past its pts, so a gap in a variable-rate recording never releases a
/// burst of frames.
#[derive(Debug, Clone, Copy)]
struct Pace {
    fps: Option<u32>,
    first: Option<i64>,
    k: i64,
}

impl Pace {
    fn new(fps: Option<u32>) -> Pace {
        Pace {
            fps: fps.filter(|&f| f > 0),
            first: None,
            k: 0,
        }
    }

    fn due(&self, first: i64, fps: u32) -> i64 {
        first + self.k * SECOND / fps as i64
    }

    /// True when the frame at `pts` is kept; a kept frame is marked.
    fn keep(&mut self, pts: i64) -> bool {
        let Some(fps) = self.fps else { return true };
        let first = *self.first.get_or_insert(pts);
        if pts < self.due(first, fps) {
            return false;
        }
        self.mark(pts);
        true
    }

    /// Forgets the frames kept so far (keeping the origin), so the next `mark` sets
    /// the due time from its own pts. A seek back needs it: `mark` only moves forward.
    fn rewind(&mut self) {
        self.k = 0;
    }

    /// Moves the next due time past `pts`, as if the frame at `pts` was kept.
    fn mark(&mut self, pts: i64) {
        let Some(fps) = self.fps else { return };
        let first = *self.first.get_or_insert(pts);
        self.k = self.k.max((pts - first).max(0) * fps as i64 / SECOND);
        while self.due(first, fps) <= pts {
            self.k += 1;
        }
    }
}

/// The Y, U and V planes of one I420 frame.
type Planes = (Vec<u8>, Vec<u8>, Vec<u8>);

/// Packs a locked NV12 frame into I420. `pitch` is the bytes per row of both planes,
/// `coded_rows` the Y plane's rows (where the chroma plane starts), and `w`x`h` the
/// part to keep.
fn nv12_to_i420(
    src: &[u8],
    pitch: usize,
    coded_rows: usize,
    w: usize,
    h: usize,
) -> Result<Planes, String> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let uv_at = pitch * coded_rows;
    let fits = w > 0
        && h > 0
        && pitch >= cw * 2
        && coded_rows >= h
        && uv_at + pitch * (ch - 1) + cw * 2 <= src.len();
    if !fits {
        return Err(format!(
            "short frame: {} bytes for {w}x{h} (coded {coded_rows}) at pitch {pitch}",
            src.len()
        ));
    }
    let mut y = Vec::with_capacity(w * h);
    for row in src.chunks(pitch).take(h) {
        y.extend_from_slice(&row[..w]);
    }
    let (mut u, mut v) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
    for row in 0..ch {
        let at = uv_at + row * pitch;
        for pair in src[at..at + cw * 2].as_chunks::<2>().0 {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }
    Ok((y, u, v))
}

/// Reads decoded frames of a file's first video stream as I420.
pub struct FrameSource {
    reader: IMFSourceReader,
    // Declared after the reader, so it is dropped after it.
    _device: Option<GpuDevice>,
    hardware: bool,
    spec: FrameSpec,
    layout: Layout,
    duration: i64,
    pace: Pace,
    /// The index the next emitted frame gets.
    index: u32,
    /// The pts of every frame emitted so far, by index, for `seek_frame`.
    emitted: Vec<i64>,
    /// The first frame, decoded by `open` to prove the hardware path.
    pending: Option<Frame>,
    /// After a seek: frames before this pts are decoded and dropped.
    skip_before: Option<i64>,
    ended: bool,
}

impl FrameSource {
    /// Opens `path`, on the GPU when it can, else in software.
    pub fn open(path: &Path, spec: FrameSpec) -> Result<FrameSource, String> {
        if let Some((w, h)) = spec.scale_to
            && (w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0)
        {
            return Err(format!("scale_to {w}x{h} must be even and non-zero"));
        }
        ensure_started().map_err(hr_text)?;
        match Self::open_with(path, spec, true) {
            Ok(s) => Ok(s),
            Err(e) => {
                log::write(&format!(
                    "frame source: hardware decode unavailable ({e}); using software"
                ));
                Self::open_with(path, spec, false)
            }
        }
    }

    /// `open` without the GPU, so a test can drive the fallback path.
    #[doc(hidden)]
    pub fn open_software(path: &Path, spec: FrameSpec) -> Result<FrameSource, String> {
        ensure_started().map_err(hr_text)?;
        Self::open_with(path, spec, false)
    }

    fn open_with(path: &Path, spec: FrameSpec, hardware: bool) -> Result<FrameSource, String> {
        let device = if hardware {
            let d = GpuDevice::create_for_decode()?;
            // An adapter without a video device (WARP) decodes on the CPU anyway, and
            // its textures would make `hardware()` claim a GPU decode.
            if d.device.cast::<ID3D11VideoDevice>().is_err() {
                return Err("the decode adapter has no video device".into());
            }
            // In the shrink worker: the game and the recorder come first on the GPU.
            crate::io_priority::hint_gpu(&d.device);
            Some(d)
        } else {
            None
        };
        let reader = Self::reader(path, spec, device.as_ref()).map_err(hr_text)?;
        let layout = layout(&reader, spec)?;
        let duration = duration_100ns(&reader);
        let mut src = FrameSource {
            reader,
            _device: device,
            hardware,
            spec,
            layout,
            duration,
            pace: Pace::new(spec.max_fps),
            index: 0,
            emitted: Vec::new(),
            pending: None,
            skip_before: None,
            ended: false,
        };
        // Decoding the first frame is what proves the path: a decoder can accept the
        // type and still fail every sample.
        src.pending = src.read_frame()?;
        Ok(src)
    }

    fn reader(
        path: &Path,
        spec: FrameSpec,
        device: Option<&GpuDevice>,
    ) -> windows::core::Result<IMFSourceReader> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs: IMFAttributes = attrs.ok_or_else(|| {
                windows::core::Error::new(windows::Win32::Foundation::E_POINTER, "no attributes")
            })?;
            if let Some(d) = device {
                attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &d.manager)?;
                attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            }
            // The video processor: format conversion to NV12 and the `scale_to` resize.
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attrs)?;
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(FIRST_VIDEO, true)?;
            let nv12 = MFCreateMediaType()?;
            nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            if let Some((w, h)) = spec.scale_to {
                nv12.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
            }
            reader.SetCurrentMediaType(FIRST_VIDEO, None, &nv12)?;
            Ok(reader)
        }
    }

    /// The size of every frame this source emits.
    pub fn size(&self) -> (u32, u32) {
        (self.layout.width, self.layout.height)
    }

    /// The file's duration (`MF_PD_DURATION`), 0 when the source reports none.
    pub fn duration_100ns(&self) -> i64 {
        self.duration
    }

    /// True when frames come off the GPU decoder.
    pub fn hardware(&self) -> bool {
        self.hardware
    }

    /// The next frame, or `None` at the end of the stream.
    #[allow(
        clippy::should_implement_trait,
        reason = "fallible; the plan names it next"
    )]
    pub fn next(&mut self) -> Result<Option<Frame>, String> {
        if let Some(f) = self.pending.take() {
            return Ok(Some(f));
        }
        self.read_frame()
    }

    /// Positions the source so `next` returns the frame with `index`. A frame already
    /// emitted is reached by a seek to the key frame at or before it and decoding
    /// forward; a later one by decoding forward from here. A frame past the end is an
    /// error.
    pub fn seek_frame(&mut self, index: u32) -> Result<(), String> {
        self.pending = None;
        if let Some(&pts) = self.emitted.get(index as usize) {
            seek(&self.reader, pts).map_err(hr_text)?;
            self.ended = false;
            self.pace.rewind();
            self.skip_before = Some(pts);
            self.index = index;
            return Ok(());
        }
        // Decoded up to the frame itself, which waits in `pending`: that proves it exists.
        loop {
            match self.read_frame()? {
                Some(f) if f.index == index => {
                    self.pending = Some(f);
                    return Ok(());
                }
                Some(_) => {}
                None => {
                    return Err(format!(
                        "frame {index} is past the end ({} frames)",
                        self.index
                    ));
                }
            }
        }
    }

    /// Reads until a frame is kept or the stream ends.
    fn read_frame(&mut self) -> Result<Option<Frame>, String> {
        loop {
            if self.ended {
                return Ok(None);
            }
            let r = read_sample(&self.reader, FIRST_VIDEO).map_err(hr_text)?;
            if r.flags & TYPE_CHANGED != 0 {
                self.layout = layout(&self.reader, self.spec)?;
            }
            if r.flags & EOS != 0 {
                self.ended = true;
            }
            // A stream tick or a gap carries no sample.
            let Some(sample) = r.sample else { continue };
            let pts = r.time;
            match self.skip_before {
                Some(t) if pts < t => continue,
                Some(_) => {
                    self.skip_before = None;
                    self.pace.mark(pts);
                }
                None if !self.pace.keep(pts) => continue,
                None => {}
            }
            if self.index == 0 && self.emitted.is_empty() && self.hardware {
                // A reader given a device manager can still decode in software; then
                // its samples are in system memory, not on the GPU.
                self.hardware = unsafe { sample.GetBufferByIndex(0) }
                    .is_ok_and(|b| b.cast::<IMFDXGIBuffer>().is_ok());
            }
            let (y, u, v) = to_i420(&sample, &self.layout)?;
            let frame = Frame {
                y,
                u,
                v,
                width: self.layout.width,
                height: self.layout.height,
                pts_100ns: pts,
                index: self.index,
            };
            if self.index as usize == self.emitted.len() {
                self.emitted.push(pts);
            }
            self.index += 1;
            return Ok(Some(frame));
        }
    }
}

fn duration_100ns(reader: &IMFSourceReader) -> i64 {
    let Ok(d) = (unsafe { reader.GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION) }) else {
        return 0;
    };
    let v = unsafe { &*d.Anonymous.Anonymous };
    if v.vt != VT_UI8 {
        return 0;
    }
    i64::try_from(unsafe { v.Anonymous.uhVal }).unwrap_or(i64::MAX)
}

fn layout(reader: &IMFSourceReader, spec: FrameSpec) -> Result<Layout, String> {
    let l = unsafe {
        let t = reader.GetCurrentMediaType(FIRST_VIDEO).map_err(hr_text)?;
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE).map_err(hr_text)?;
        let (w, h) = ((size >> 32) as u32, size as u32);
        let mut area = MFVideoArea::default();
        let blob = std::slice::from_raw_parts_mut(
            (&mut area as *mut MFVideoArea).cast::<u8>(),
            size_of::<MFVideoArea>(),
        );
        let shown = match t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, blob, None) {
            Ok(()) => aperture(&area, (w, h)),
            Err(_) => (w, h),
        };
        let stride = t
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| (s as i32).unsigned_abs())
            .unwrap_or(w);
        Layout {
            width: shown.0,
            height: shown.1,
            coded_height: h,
            default_stride: stride.max(w),
        }
    };
    if l.width == 0 || l.height == 0 {
        return Err(format!("frame size {}x{}", l.width, l.height));
    }
    if let Some(want) = spec.scale_to
        && (l.width, l.height) != want
    {
        return Err(format!(
            "scaled to {}x{}, not {}x{}",
            l.width, l.height, want.0, want.1
        ));
    }
    Ok(l)
}

/// One decoded NV12 sample as I420 of the layout's shown size.
fn to_i420(sample: &IMFSample, layout: &Layout) -> Result<Planes, String> {
    let (w, h) = (layout.width as usize, layout.height as usize);
    let coded = layout.coded_height as usize;
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer().map_err(hr_text)?;
        if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
            let (mut start, mut len) = (std::ptr::null_mut(), 0u32);
            b2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )
            .map_err(hr_text)?;
            let offset = (scan0 as usize).wrapping_sub(start as usize);
            let r = if pitch <= 0 || scan0.is_null() || offset > len as usize {
                Err(format!("unsupported pitch {pitch}"))
            } else {
                let bytes = std::slice::from_raw_parts(scan0, len as usize - offset);
                let p = pitch as usize;
                nv12_to_i420(bytes, p, plane_rows(bytes.len(), p, coded), w, h)
            };
            let _ = b2.Unlock2D();
            r
        } else {
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer
                .Lock(&mut data, None, Some(&mut len))
                .map_err(hr_text)?;
            let r = if data.is_null() {
                Err("empty buffer".to_string())
            } else {
                let bytes = std::slice::from_raw_parts(data, len as usize);
                let p = layout.default_stride as usize;
                nv12_to_i420(bytes, p, plane_rows(bytes.len(), p, coded), w, h)
            };
            let _ = buffer.Unlock();
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An NV12 frame `w`x`h` in a `pitch` x `rows` surface: Y is `row * 10 + col`, U the
    /// row and V 200 + the column, padding 0xEE.
    fn nv12(w: usize, h: usize, pitch: usize, rows: usize) -> Vec<u8> {
        let mut f = vec![0xEE; pitch * rows + pitch * rows.div_ceil(2)];
        for r in 0..h {
            for c in 0..w {
                f[r * pitch + c] = (r * 10 + c) as u8;
            }
        }
        for r in 0..h.div_ceil(2) {
            for c in 0..w.div_ceil(2) {
                f[pitch * rows + r * pitch + c * 2] = r as u8;
                f[pitch * rows + r * pitch + c * 2 + 1] = (200 + c) as u8;
            }
        }
        f
    }

    #[test]
    fn i420_drops_pitch_and_padding_rows() {
        let src = nv12(6, 4, 8, 6);
        let (y, u, v) = nv12_to_i420(&src, 8, 6, 6, 4).unwrap();
        assert_eq!(y.len(), 24);
        assert_eq!(&y[..6], &[0, 1, 2, 3, 4, 5]);
        assert_eq!(&y[18..], &[30, 31, 32, 33, 34, 35]);
        assert_eq!(u, vec![0, 0, 0, 1, 1, 1]);
        assert_eq!(v, vec![200, 201, 202, 200, 201, 202]);
    }

    #[test]
    fn i420_rounds_odd_chroma_up() {
        let src = nv12(5, 3, 6, 3);
        let (y, u, v) = nv12_to_i420(&src, 6, 3, 5, 3).unwrap();
        assert_eq!((y.len(), u.len(), v.len()), (15, 6, 6));
    }

    #[test]
    fn i420_refuses_a_short_buffer() {
        let src = nv12(6, 4, 8, 4);
        // The last chroma row ends at 32 + 8 + 6 bytes.
        assert!(nv12_to_i420(&src[..46], 8, 4, 6, 4).is_ok());
        assert!(nv12_to_i420(&src[..45], 8, 4, 6, 4).is_err());
        assert!(nv12_to_i420(&src, 8, 3, 6, 4).is_err());
        assert!(nv12_to_i420(&src, 4, 4, 6, 4).is_err());
        assert!(nv12_to_i420(&[], 8, 4, 0, 0).is_err());
    }

    fn kept(pace: &mut Pace, pts: impl IntoIterator<Item = i64>) -> Vec<i64> {
        pts.into_iter().filter(|&t| pace.keep(t)).collect()
    }

    #[test]
    fn pace_passes_everything_without_a_cap() {
        let pts: Vec<i64> = [0, 5, 7, 100_000, 100_001].into();
        assert_eq!(kept(&mut Pace::new(None), pts.clone()), pts);
        assert_eq!(kept(&mut Pace::new(Some(0)), pts.clone()), pts);
    }

    #[test]
    fn pace_halves_60_to_30() {
        let ft = 166_667;
        let out = kept(&mut Pace::new(Some(30)), (0..120).map(|i| 1_000 + i * ft));
        assert_eq!(out.len(), 60);
        assert_eq!(out[0], 1_000);
        assert!(out.windows(2).all(|w| w[1] - w[0] >= SECOND / 30));
    }

    #[test]
    fn pace_keeps_a_slow_source_whole() {
        let out = kept(&mut Pace::new(Some(30)), (0..20).map(|i| i * 500_000));
        assert_eq!(out.len(), 20);
    }

    #[test]
    fn pace_releases_no_burst_after_a_gap() {
        let ft = 166_667;
        // 1 s at 60 fps, a 5 s gap, 1 s more.
        let pts = (0..60)
            .map(|i| i * ft)
            .chain((0..60).map(|i| 6 * SECOND + i * ft));
        let out = kept(&mut Pace::new(Some(30)), pts);
        assert!((59..=61).contains(&out.len()), "{}", out.len());
        assert!(out.windows(2).all(|w| w[1] - w[0] >= SECOND / 30));
    }

    #[test]
    fn pace_mark_resumes_where_a_seek_lands() {
        let ft = 166_667;
        let all: Vec<i64> = (0..120).map(|i| i * ft).collect();
        let full = kept(&mut Pace::new(Some(30)), all.iter().copied());
        // Resume at kept frame 20 as `seek_frame` does: mark it, then keep the rest.
        let mut p = Pace::new(Some(30));
        p.keep(0);
        p.mark(full[20]);
        let rest = kept(&mut p, all.iter().copied().filter(|&t| t > full[20]));
        assert_eq!(rest, full[21..]);
    }

    #[test]
    fn pace_rewind_resumes_after_reading_to_the_end() {
        let ft = 166_667;
        let all: Vec<i64> = (0..120).map(|i| i * ft).collect();
        let mut p = Pace::new(Some(30));
        let full = kept(&mut p, all.iter().copied());
        // Seek back to kept frame 20 after the whole clip was read, as `seek_frame` does.
        p.rewind();
        p.mark(full[20]);
        let rest = kept(&mut p, all.iter().copied().filter(|&t| t > full[20]));
        assert_eq!(rest, full[21..]);
    }
}
