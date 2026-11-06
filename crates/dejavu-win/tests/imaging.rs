//! WIC imaging. Run with
//! `cargo test -p dejavu-win --test imaging --locked -- --ignored --test-threads=1`.

use dejavu_win::com::ComGuard;
use dejavu_win::imaging::{Rgba, decode, decode_file, encode_jpeg, encode_png};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

/// Test-local decoder: PNG bytes back to straight RGBA8 through WIC.
fn wic_decode(bytes: &[u8]) -> Rgba {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        let stream = factory.CreateStream().unwrap();
        stream.InitializeFromMemory(bytes).unwrap();
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .unwrap();
        let frame = decoder.GetFrame(0).unwrap();
        let converter = factory.CreateFormatConverter().unwrap();
        converter
            .Initialize(
                &frame,
                &GUID_WICPixelFormat32bppRGBA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .unwrap();
        let (mut w, mut h) = (0, 0);
        converter.GetSize(&mut w, &mut h).unwrap();
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        converter
            .CopyPixels(std::ptr::null(), w * 4, &mut pixels)
            .unwrap();
        Rgba {
            width: w,
            height: h,
            pixels,
        }
    }
}

#[test]
#[ignore = "media"]
fn png_round_trip() {
    let _g = ComGuard::mta();
    // 3x2, every channel distinct, one half-transparent pixel (straight alpha survives).
    #[rustfmt::skip]
    let pixels = vec![
        0x12, 0x10, 0x0e, 0xff,  0xe0, 0x91, 0x3f, 0xff,  0x01, 0x02, 0x03, 0xff,
        0xf2, 0xec, 0xe2, 0xff,  0xe0, 0x56, 0x3f, 0x80,  0x00, 0xff, 0x7f, 0x00,
    ];
    let img = Rgba {
        width: 3,
        height: 2,
        pixels,
    };
    let png = encode_png(&img).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "a PNG signature");
    let back = wic_decode(&png);
    assert_eq!((back.width, back.height), (3, 2));
    // A fully transparent pixel may come back with any color; compare it by alpha only.
    assert_eq!(back.pixels[..20], img.pixels[..20]);
    assert_eq!(back.pixels[23], 0);
}

#[test]
#[ignore = "media"]
fn png_rejects_a_bad_buffer() {
    let _g = ComGuard::mta();
    let short = Rgba {
        width: 2,
        height: 2,
        pixels: vec![0; 15],
    };
    assert!(encode_png(&short).is_err());
    let empty = Rgba {
        width: 0,
        height: 0,
        pixels: Vec::new(),
    };
    assert!(encode_png(&empty).is_err());
}

#[test]
#[ignore = "media"]
fn jpeg_round_trip() {
    let _g = ComGuard::mta();
    // 64x32: the left half accent, the right half text color (both opaque).
    let (w, h) = (64u32, 32u32);
    let left = [0xe0u8, 0x91, 0x3f, 0xff];
    let right = [0xf2u8, 0xec, 0xe2, 0xff];
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _y in 0..h {
        for x in 0..w {
            pixels.extend_from_slice(if x < w / 2 { &left } else { &right });
        }
    }
    let img = Rgba {
        width: w,
        height: h,
        pixels,
    };
    let jpg = encode_jpeg(&img, 0.95).unwrap();
    assert_eq!(&jpg[..3], b"\xff\xd8\xff", "a JPEG signature");
    let back = decode(&jpg).unwrap();
    assert_eq!((back.width, back.height), (w, h));
    for (i, (a, b)) in img.pixels.iter().zip(&back.pixels).enumerate() {
        let d = (*a as i32 - *b as i32).abs();
        assert!(d <= 8, "byte {i}: {a} vs {b}");
    }
    // The library decodes PNG too, alpha intact.
    let png = encode_png(&img).unwrap();
    assert_eq!(decode(&png).unwrap(), img);
}

#[test]
#[ignore = "media"]
fn decode_garbage_is_err() {
    let _g = ComGuard::mta();
    assert!(decode(b"").is_err());
    assert!(decode(b"this is not an image at all").is_err());
    assert!(decode(b"\xff\xd8\xff\xe0 truncated").is_err());
    let dir = std::env::temp_dir().join(format!("dejavu-imaging-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("not-an-image.jpg");
    std::fs::write(&txt, "hello").unwrap();
    assert!(decode_file(&txt).is_err());
    assert!(decode_file(&dir.join("missing.jpg")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
