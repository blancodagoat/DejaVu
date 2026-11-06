//! WIC imaging: PNG encode here; JPEG and decoding arrive with game icons and
//! thumbnails (stage 2 Task 9).
//!
//! WIC is reached through `CoCreateInstance` only, so `windowscodecs.dll` is loaded by
//! COM from System32 and never through the exe's import table. The calling thread must
//! have COM initialized (either apartment).

use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IStream, STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::core::GUID;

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
}

/// Encodes `img` as a PNG file image, in memory.
pub fn encode_png(img: &Rgba) -> Result<Vec<u8>, String> {
    if img.width == 0 || img.height == 0 {
        return Err(format!("png: empty image {}x{}", img.width, img.height));
    }
    if img.expected_len() != Some(img.pixels.len()) {
        return Err(format!(
            "png: {} bytes for {}x{} RGBA",
            img.pixels.len(),
            img.width,
            img.height
        ));
    }
    let stride = img.width.checked_mul(4).ok_or("png: row too wide")?;
    // WIC's PNG encoder takes 32bpp BGRA on every Windows version; swap R and B.
    let mut bgra = img.pixels.clone();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    encode(img.width, img.height, stride, &bgra).map_err(|e| format!("png: {e}"))
}

fn encode(width: u32, height: u32, stride: u32, bgra: &[u8]) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        // Freed with the stream (fDeleteOnRelease).
        let stream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame =
            frame.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        let mut format: GUID = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat32bppBGRA {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "the PNG encoder refused 32bpp BGRA",
            ));
        }
        frame.WritePixels(height, stride, bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
        read_all(&stream)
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
