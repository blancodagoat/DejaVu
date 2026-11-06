//! WIC imaging: PNG and JPEG encode, and decode of any WIC format to RGBA.
//!
//! WIC is reached through `CoCreateInstance` only, so `windowscodecs.dll` is loaded by
//! COM from System32 and never through the exe's import table. The calling thread must
//! have COM initialized (either apartment; callers are MTA workers).

use std::path::Path;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppRGBA,
    IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IStream, STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::System::Variant::{VARIANT, VT_R4};
use windows::core::{GUID, PWSTR, w};

/// The largest image `decode` accepts, per side and in pixels. Strips (3840x180),
/// posters and icons are far below; a hostile file never gets a giant allocation.
const MAX_SIDE: u32 = 16_384;
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// An image as RGBA8, straight (not premultiplied) alpha, rows top to bottom, no padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Rgba {
    /// The buffer length the dimensions call for, if it fits in memory.
    fn expected_len(&self) -> Option<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)
    }

    /// `Err` unless the buffer matches non-zero dimensions.
    fn check(&self, what: &str) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "{what}: empty image {}x{}",
                self.width, self.height
            ));
        }
        if self.expected_len() != Some(self.pixels.len()) {
            return Err(format!(
                "{what}: {} bytes for {}x{} RGBA",
                self.pixels.len(),
                self.width,
                self.height
            ));
        }
        Ok(())
    }
}

/// Encodes `img` as a PNG file image, in memory.
pub fn encode_png(img: &Rgba) -> Result<Vec<u8>, String> {
    img.check("png")?;
    let stride = img.width.checked_mul(4).ok_or("png: row too wide")?;
    // WIC's PNG encoder takes 32bpp BGRA on every Windows version; swap R and B.
    let mut bgra = img.pixels.clone();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    encode(
        &GUID_ContainerFormatPng,
        GUID_WICPixelFormat32bppBGRA,
        (img.width, img.height, stride),
        &bgra,
        None,
    )
    .map_err(|e| format!("png: {e}"))
}

/// Encodes `img` as a JPEG file image, in memory. `quality` is WIC's `ImageQuality`,
/// 0.0 to 1.0 (clamped). JPEG has no alpha: the color channels are kept as they are.
pub fn encode_jpeg(img: &Rgba, quality: f32) -> Result<Vec<u8>, String> {
    img.check("jpeg")?;
    let stride = img.width.checked_mul(3).ok_or("jpeg: row too wide")?;
    let quality = if quality.is_finite() {
        quality.clamp(0.0, 1.0)
    } else {
        0.82
    };
    // 24bpp BGR is the JPEG encoder's native color input.
    let mut bgr = Vec::with_capacity(img.pixels.len() / 4 * 3);
    for p in img.pixels.as_chunks::<4>().0 {
        bgr.extend_from_slice(&[p[2], p[1], p[0]]);
    }
    encode(
        &GUID_ContainerFormatJpeg,
        GUID_WICPixelFormat24bppBGR,
        (img.width, img.height, stride),
        &bgr,
        Some(quality),
    )
    .map_err(|e| format!("jpeg: {e}"))
}

/// Decodes the first frame of any image WIC reads (PNG, JPEG, BMP, ICO, ...) to RGBA.
pub fn decode(bytes: &[u8]) -> Result<Rgba, String> {
    if bytes.is_empty() {
        return Err("decode: no bytes".into());
    }
    decode_wic(bytes).map_err(|e| format!("decode: {e}"))
}

/// Reads and decodes an image file. The file is read whole first, with Rust's default
/// sharing, so the decoder never holds it open against a writer or a rename.
pub fn decode_file(p: &Path) -> Result<Rgba, String> {
    let bytes = std::fs::read(p).map_err(|e| format!("decode {}: {e}", p.display()))?;
    decode(&bytes).map_err(|e| format!("{e} ({})", p.display()))
}

fn decode_wic(bytes: &[u8]) -> windows::core::Result<Rgba> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        // The stream reads `bytes` in place. Every object made from it is a local here,
        // released before this function returns, while `bytes` is still borrowed.
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(bytes)?;
        let decoder = factory.CreateDecoderFromStream(
            &stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppRGBA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let (mut w, mut h) = (0u32, 0u32);
        converter.GetSize(&mut w, &mut h)?;
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w as u64 * h as u64 > MAX_PIXELS {
            return Err(windows::core::Error::new(
                E_FAIL,
                format!("image size {w}x{h} out of range"),
            ));
        }
        let mut pixels = vec![0u8; w as usize * h as usize * 4];
        converter.CopyPixels(std::ptr::null(), w * 4, &mut pixels)?;
        Ok(Rgba {
            width: w,
            height: h,
            pixels,
        })
    }
}

/// One frame of `container` from `pixels` in `pixel_format`; `size` is
/// `(width, height, stride)`. `quality` sets `ImageQuality` (JPEG only).
fn encode(
    container: &GUID,
    pixel_format: GUID,
    (width, height, stride): (u32, u32, u32),
    pixels: &[u8],
    quality: Option<f32>,
) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        // Freed with the stream (fDeleteOnRelease).
        let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(container, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut options: Option<IPropertyBag2> = None;
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        if let (Some(q), Some(bag)) = (quality, options.as_ref()) {
            write_quality(bag, q)?;
        }
        frame.Initialize(options.as_ref())?;
        frame.SetSize(width, height)?;
        let mut format: GUID = pixel_format;
        frame.SetPixelFormat(&mut format)?;
        if format != pixel_format {
            return Err(windows::core::Error::new(
                E_FAIL,
                "the encoder refused the pixel format",
            ));
        }
        frame.WritePixels(height, stride, pixels)?;
        frame.Commit()?;
        encoder.Commit()?;
        read_all(&stream)
    }
}

/// Sets the encoder option `ImageQuality` (VT_R4); called before the frame's Initialize.
unsafe fn write_quality(bag: &IPropertyBag2, quality: f32) -> windows::core::Result<()> {
    let name = w!("ImageQuality");
    let prop = PROPBAG2 {
        // The bag only reads the name.
        pstrName: PWSTR(name.as_ptr().cast_mut()),
        ..Default::default()
    };
    let mut value = VARIANT::default();
    // A VT_R4 holds no resource, so the VARIANT needs no VariantClear.
    unsafe {
        let v = &mut *value.Anonymous.Anonymous;
        v.vt = VT_R4;
        v.Anonymous.fltVal = quality;
        bag.Write(1, &prop, &value)
    }
}

/// The whole stream, from the start.
unsafe fn read_all(stream: &IStream) -> windows::core::Result<Vec<u8>> {
    let mut end = 0u64;
    unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut end))? };
    unsafe { stream.Seek(0, STREAM_SEEK_SET, None)? };
    let len = usize::try_from(end)
        .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    let mut out = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let mut read = 0u32;
        let want = u32::try_from(len - done).unwrap_or(u32::MAX);
        unsafe {
            stream
                .Read(out[done..].as_mut_ptr().cast(), want, Some(&mut read))
                .ok()?
        };
        if read == 0 {
            out.truncate(done);
            break;
        }
        done += read as usize;
    }
    Ok(out)
}
