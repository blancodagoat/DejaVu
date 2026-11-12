//! The poster and the hover strip of a saved clip, made once at save time (or by the
//! library's backfill) so the window never decodes video to draw the grid.
//!
//! Both are JPEGs in `paths::thumbs_dir()`: `<thumb_id>.strip.jpg` holds `TILES` tiles
//! of `TILE` side by side, taken at the centers of equal slices of the clip, and
//! `<thumb_id>.jpg` is a `POSTER` frame a third of the way in. Each is written as
//! `*.part` and renamed; the strip goes first and the poster last, so a poster on disk
//! means both files are complete.
//!
//! Frames come from a source reader with a hardware decoder (a `GpuDevice` manager,
//! NV12 out). A file the hardware path can't open or decode is retried in software.
//! The calling thread must be in COM (callers are MTA workers) and runs at background
//! priority for the whole call, so a game keeps the CPU and the disk.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dejavu_core::image_math::{POSTER, TILE, TILES, nv12_to_rgba_fit, poster_time, tile_times};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::core::{GUID, HSTRING, Interface};

use crate::engine::device::GpuDevice;
use crate::imaging::{Rgba, encode_jpeg};
use crate::mf::{EOS, ensure_started, hr_text, read_sample};
use crate::paths;

/// The video well color (`#0c0b0a`) that fills the letterbox.
const WELL: [u8; 3] = [0x0c, 0x0b, 0x0a];
/// JPEG `ImageQuality` for both files.
const QUALITY: f32 = 0.82;
const TIMED_OUT: &str = "thumbnails timed out";

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const MEDIA_SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
const TYPE_CHANGED: u32 = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;

/// Where one clip's thumbnails live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbPaths {
    pub poster: PathBuf,
    pub strip: PathBuf,
}

impl ThumbPaths {
    /// `<thumb_id>.jpg` and `<thumb_id>.strip.jpg` in `dir`.
    pub fn in_dir(dir: &Path, thumb_id: &str) -> ThumbPaths {
        ThumbPaths {
            poster: dir.join(format!("{thumb_id}.jpg")),
            strip: dir.join(format!("{thumb_id}.strip.jpg")),
        }
    }

    /// The same, in `paths::thumbs_dir()`.
    pub fn for_id(thumb_id: &str) -> ThumbPaths {
        Self::in_dir(&paths::thumbs_dir(), thumb_id)
    }
}

/// Writes the strip and then the poster of `clip`. Past `deadline` (callers use 20 s)
/// it gives `Err("thumbnails timed out")` and writes nothing; the deadline is checked
/// between reads, so one stuck `ReadSample` can run over it. Any other failure (not a
/// video, no decoder) is an `Err` with no files left behind either.
pub fn generate(clip: &Path, out: &ThumbPaths, deadline: Duration) -> Result<(), String> {
    let _background = Background::begin();
    let due = Instant::now().checked_add(deadline);
    let images = match decode(clip, true, due) {
        Ok(i) => i,
        Err(Fail::TimedOut) => return Err(TIMED_OUT.into()),
        Err(Fail::Other(hw)) => decode(clip, false, due).map_err(|e| match e {
            Fail::TimedOut => TIMED_OUT.to_string(),
            Fail::Other(sw) => format!("thumbnails of {}: {sw} (hardware: {hw})", clip.display()),
        })?,
    };
    check(due).map_err(|_| TIMED_OUT.to_string())?;
    let strip = encode_jpeg(&images.strip, QUALITY)?;
    let poster = encode_jpeg(&images.poster, QUALITY)?;
    write(out, &strip, &poster).map_err(|e| format!("thumbnails of {}: {e}", clip.display()))
}

/// Strip first, poster last, each through a part file. An old poster goes first, so a
/// poster never sits next to a strip it wasn't made with; a failed poster takes the
/// new strip with it.
fn write(out: &ThumbPaths, strip: &[u8], poster: &[u8]) -> io::Result<()> {
    if let Some(dir) = out.poster.parent() {
        fs::create_dir_all(dir)?;
    }
    if let Some(dir) = out.strip.parent() {
        fs::create_dir_all(dir)?;
    }
    remove_if_present(&out.poster)?;
    write_part(&out.strip, strip)?;
    if let Err(e) = write_part(&out.poster, poster) {
        let _ = fs::remove_file(&out.strip);
        return Err(e);
    }
    Ok(())
}

fn remove_if_present(p: &Path) -> io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `<p>.part`, then a rename over `p`. A failure removes the part file.
fn write_part(p: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut part = p.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let r = fs::write(&part, bytes).and_then(|_| fs::rename(&part, p));
    if r.is_err() {
        let _ = fs::remove_file(&part);
    }
    r
}

/// `THREAD_MODE_BACKGROUND_BEGIN` for the guard's life (CPU and I/O priority).
struct Background(bool);

impl Background {
    fn begin() -> Background {
        Background(
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }.is_ok(),
        )
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        if self.0 {
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
        }
    }
}

enum Fail {
    TimedOut,
    Other(String),
}

impl From<windows::core::Error> for Fail {
    fn from(e: windows::core::Error) -> Fail {
        Fail::Other(hr_text(e))
    }
}

fn check(due: Option<Instant>) -> Result<(), Fail> {
    match due {
        Some(d) if Instant::now() >= d => Err(Fail::TimedOut),
        _ => Ok(()),
    }
}

struct Images {
    strip: Rgba,
    poster: Rgba,
}

/// What to make from the frame at a time.
#[derive(Clone, Copy)]
enum Target {
    Tile(u32),
    Poster,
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

fn decode(clip: &Path, hardware: bool, due: Option<Instant>) -> Result<Images, Fail> {
    ensure_started()?;
    // Declared before the reader, so it outlives it.
    let device = if hardware {
        Some(GpuDevice::create().map_err(Fail::Other)?)
    } else {
        None
    };
    let reader = unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 3)?;
        let attrs = attrs.ok_or_else(|| Fail::Other("no attributes".into()))?;
        match &device {
            Some(d) => {
                attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &d.manager)?;
                attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            }
            // Software: let the reader convert a decoder's other formats to NV12.
            None => attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?,
        }
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(clip), &attrs)?;
        reader.SetStreamSelection(ALL_STREAMS, false)?;
        reader.SetStreamSelection(FIRST_VIDEO, true)?;
        let nv12 = MFCreateMediaType()?;
        nv12.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(FIRST_VIDEO, None, &nv12)?;
        reader
    };
    check(due)?;
    let duration = duration_100ns(&reader)?;
    let mut layout = layout(&reader)?;

    let mut targets: Vec<(i64, Target)> = tile_times(duration, TILES)
        .into_iter()
        .zip(0..)
        .map(|(t, i)| (t, Target::Tile(i)))
        .collect();
    targets.push((poster_time(duration), Target::Poster));
    targets.sort_by_key(|&(t, _)| t);

    let mut strip = Rgba {
        width: TILES * TILE.0,
        height: TILE.1,
        pixels: vec![0; (TILES * TILE.0 * TILE.1 * 4) as usize],
    };
    let mut poster = None;
    // The newest decoded frame, kept for a target past the last frame (end of stream).
    let mut last: Option<(IMFSample, Layout)> = None;
    for (t, target) in targets {
        check(due)?;
        seek(&reader, t)?;
        let frame = loop {
            check(due)?;
            let r = read_sample(&reader, FIRST_VIDEO)?;
            if r.flags & TYPE_CHANGED != 0 {
                layout = self::layout(&reader)?;
            }
            if let Some(s) = r.sample {
                let at = r.time >= t;
                last = Some((s, layout));
                if at {
                    break last.clone();
                }
            }
            if r.flags & EOS != 0 {
                break last.clone();
            }
        };
        let (sample, frame_layout) = frame.ok_or_else(|| Fail::Other("no video frames".into()))?;
        match target {
            Target::Tile(i) => {
                let tile = to_rgba(&sample, &frame_layout, TILE)?;
                paste(&mut strip, &tile, i * TILE.0);
            }
            Target::Poster => {
                poster = Some(Rgba {
                    width: POSTER.0,
                    height: POSTER.1,
                    pixels: to_rgba(&sample, &frame_layout, POSTER)?,
                })
            }
        }
    }
    drop(last);
    drop(reader);
    drop(device);
    Ok(Images {
        strip,
        poster: poster.ok_or_else(|| Fail::Other("no poster frame".into()))?,
    })
}

/// Copies a `TILE` RGBA image into `strip` at column `x`.
fn paste(strip: &mut Rgba, tile: &[u8], x: u32) {
    let row = (TILE.0 * 4) as usize;
    let stride = (strip.width * 4) as usize;
    for (y, src) in tile.chunks_exact(row).enumerate() {
        let at = y * stride + x as usize * 4;
        strip.pixels[at..at + row].copy_from_slice(src);
    }
}

pub(crate) fn seek(reader: &IMFSourceReader, t: i64) -> windows::core::Result<()> {
    let mut at = PROPVARIANT::default();
    // VT_I8 owns nothing, so the PROPVARIANT needs no clear.
    unsafe {
        let v = &mut *at.Anonymous.Anonymous;
        v.vt = VT_I8;
        v.Anonymous.hVal = t;
        reader.SetCurrentPosition(&GUID::zeroed(), &at)
    }
}

fn duration_100ns(reader: &IMFSourceReader) -> Result<i64, Fail> {
    let d = unsafe { reader.GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION)? };
    let v = unsafe { &*d.Anonymous.Anonymous };
    if v.vt != VT_UI8 {
        return Err(Fail::Other("no duration".into()));
    }
    Ok(i64::try_from(unsafe { v.Anonymous.uhVal }).unwrap_or(i64::MAX))
}

fn layout(reader: &IMFSourceReader) -> Result<Layout, Fail> {
    unsafe {
        let t = reader.GetCurrentMediaType(FIRST_VIDEO)?;
        let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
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
        if shown.0 == 0 || shown.1 == 0 {
            return Err(Fail::Other(format!("frame size {w}x{h}")));
        }
        Ok(Layout {
            width: shown.0,
            height: shown.1,
            coded_height: h,
            default_stride: stride.max(w),
        })
    }
}

/// The shown size: the aperture when it starts at the origin and fits the frame,
/// else the whole frame.
pub(crate) fn aperture(area: &MFVideoArea, frame: (u32, u32)) -> (u32, u32) {
    let SIZE { cx, cy } = area.Area;
    let origin = area.OffsetX.value == 0
        && area.OffsetY.value == 0
        && area.OffsetX.fract == 0
        && area.OffsetY.fract == 0;
    if origin && cx > 0 && cy > 0 && cx as u32 <= frame.0 && cy as u32 <= frame.1 {
        (cx as u32, cy as u32)
    } else {
        frame
    }
}

/// One decoded NV12 sample scaled into a `dst` RGBA image.
fn to_rgba(sample: &IMFSample, layout: &Layout, dst: (u32, u32)) -> Result<Vec<u8>, Fail> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scan0, mut pitch) = (std::ptr::null_mut(), 0i32);
            let (mut start, mut len) = (std::ptr::null_mut(), 0u32);
            b2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )?;
            let offset = (scan0 as usize).wrapping_sub(start as usize);
            let r = if pitch <= 0 || scan0.is_null() || offset > len as usize {
                Err(Fail::Other(format!("unsupported pitch {pitch}")))
            } else {
                let bytes = std::slice::from_raw_parts(scan0, len as usize - offset);
                scale(bytes, layout, pitch as u32, dst)
            };
            let _ = b2.Unlock2D();
            r
        } else {
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let r = if data.is_null() {
                Err(Fail::Other("empty buffer".into()))
            } else {
                let bytes = std::slice::from_raw_parts(data, len as usize);
                scale(bytes, layout, layout.default_stride, dst)
            };
            let _ = buffer.Unlock();
            r
        }
    }
}

/// The Y plane's rows in a locked NV12 buffer: `len / pitch * 2 / 3` when the buffer
/// is exactly whole NV12 rows (a decoder surface can be taller than the type's frame
/// size, 1088 or more for 1080), else the type's coded height.
pub(crate) fn plane_rows(len: usize, pitch: usize, coded: usize) -> usize {
    let rows = len / pitch.max(1);
    if pitch > 0 && len.is_multiple_of(pitch) && rows.is_multiple_of(3) && rows / 3 * 2 >= coded {
        rows / 3 * 2
    } else {
        coded
    }
}

/// `nv12_to_rgba_fit` over a locked frame whose chroma plane starts after the Y
/// plane's `plane_rows`: that is packed down to the shown height first.
fn scale(bytes: &[u8], layout: &Layout, pitch: u32, dst: (u32, u32)) -> Result<Vec<u8>, Fail> {
    let p = pitch as usize;
    let h = layout.height as usize;
    let coded = plane_rows(bytes.len(), p, layout.coded_height as usize);
    let uv_rows = h.div_ceil(2);
    let uv_at = p * coded;
    if p == 0 || uv_at + p * uv_rows > bytes.len() || coded < h {
        return Err(Fail::Other(format!(
            "short frame: {} bytes for {}x{} (coded {coded}) at pitch {p}",
            bytes.len(),
            layout.width,
            h
        )));
    }
    let packed;
    let src = if coded == h {
        &bytes[..p * (h + uv_rows)]
    } else {
        let mut v = Vec::with_capacity(p * (h + uv_rows));
        v.extend_from_slice(&bytes[..p * h]);
        v.extend_from_slice(&bytes[uv_at..uv_at + p * uv_rows]);
        packed = v;
        &packed[..]
    };
    Ok(nv12_to_rgba_fit(
        src,
        layout.width,
        layout.height,
        pitch,
        dst,
        WELL,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_named_after_the_id() {
        let p = ThumbPaths::in_dir(Path::new(r"C:\t"), "0123456789abcdef");
        assert_eq!(p.poster, PathBuf::from(r"C:\t\0123456789abcdef.jpg"));
        assert_eq!(p.strip, PathBuf::from(r"C:\t\0123456789abcdef.strip.jpg"));
        // `for_id` is not checked against `thumbs_dir()` here: the paths tests set
        // DEJAVU_DATA_DIR on other test threads.
    }

    #[test]
    fn aperture_crops_only_from_the_origin() {
        let mut a = MFVideoArea {
            Area: SIZE { cx: 1920, cy: 1080 },
            ..Default::default()
        };
        assert_eq!(aperture(&a, (1920, 1088)), (1920, 1080));
        a.OffsetY.value = 4;
        assert_eq!(aperture(&a, (1920, 1088)), (1920, 1088));
        a.OffsetY.value = 0;
        a.Area.cy = 2000;
        assert_eq!(aperture(&a, (1920, 1088)), (1920, 1088));
        a.Area.cy = 0;
        assert_eq!(aperture(&a, (1920, 1088)), (1920, 1088));
    }

    fn layout(w: u32, h: u32, coded: u32) -> Layout {
        Layout {
            width: w,
            height: h,
            coded_height: coded,
            default_stride: w,
        }
    }

    #[test]
    fn scale_skips_coded_padding_rows() {
        // 4x2 shown in a 4x4 coded frame at pitch 8: Y rows 2-3 and the padding
        // columns are garbage (luma 16), chroma starts after 4 rows.
        let (pitch, coded) = (8usize, 4usize);
        let mut f = vec![16u8; pitch * coded + pitch * 2];
        for r in 0..2 {
            f[r * pitch..r * pitch + 4].fill(235);
        }
        f[pitch * coded..].fill(128);
        let img = scale(&f, &layout(4, 2, 4), 8, (4, 2)).ok().unwrap();
        assert!(img.chunks(4).all(|p| p[..3].iter().all(|&c| c >= 250)));
    }

    #[test]
    fn scale_finds_chroma_in_a_surface_taller_than_the_type() {
        // The type says 4x2 (coded 2), the surface has 4 Y rows: chroma is at row 4.
        let pitch = 4usize;
        let mut f = vec![16u8; pitch * 6];
        f[..8].fill(235);
        f[16..].fill(128);
        let img = scale(&f, &layout(4, 2, 2), 4, (4, 2)).ok().unwrap();
        assert!(img.chunks(4).all(|p| p[..3].iter().all(|&c| c >= 250)));
        assert_eq!(plane_rows(24, 4, 2), 4);
        assert_eq!(plane_rows(25, 4, 2), 2, "not whole rows");
        assert_eq!(plane_rows(20, 4, 2), 2, "not whole NV12");
        assert_eq!(plane_rows(12, 4, 4), 4, "never under the coded height");
        assert_eq!(plane_rows(12, 0, 4), 4);
        assert!(scale(&f, &layout(4, 2, 2), 0, (4, 2)).is_err());
    }

    #[test]
    fn scale_rejects_a_short_frame() {
        let f = vec![128u8; 20];
        assert!(scale(&f, &layout(4, 4, 4), 4, (4, 4)).is_err());
        assert!(scale(&f, &layout(4, 4, 2), 4, (4, 4)).is_err());
        assert!(scale(&[128u8; 24], &layout(4, 4, 4), 4, (4, 4)).is_ok());
    }

    #[test]
    fn write_puts_the_strip_first_and_cleans_up() {
        let dir = dejavu_core::testdir::TestDir::adopt(
            std::env::temp_dir().join(format!("dejavu-thumbs-{}", std::process::id())),
        );
        let out = ThumbPaths::in_dir(&dir.join("thumbs"), "abc");
        write(&out, b"strip", b"poster").unwrap();
        assert_eq!(fs::read(&out.strip).unwrap(), b"strip");
        assert_eq!(fs::read(&out.poster).unwrap(), b"poster");
        // Rewrite over the old files.
        write(&out, b"strip2", b"poster2").unwrap();
        assert_eq!(fs::read(&out.poster).unwrap(), b"poster2");
        // A poster that can't be written (a directory where its part file goes) takes
        // the new strip with it.
        let blocker = dir.join("thumbs").join("abc.jpg.part");
        fs::create_dir(&blocker).unwrap();
        assert!(write(&out, b"strip3", b"poster3").is_err());
        assert!(!out.strip.exists() && !out.poster.exists());
        let names: Vec<_> = fs::read_dir(dir.join("thumbs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["abc.jpg.part".to_string()],
            "only the blocker remains"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
