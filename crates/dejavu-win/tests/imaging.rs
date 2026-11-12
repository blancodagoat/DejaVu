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

/// What a JPEG round trip must keep, measured on 2026-11-07 (WIC encoder, quality 0.95,
/// 4:2:0 chroma). Two-color image: PSNR 39.4 dB, mean error 0.73 per channel, at most 1
/// away from the color edge, and 22 on the one column each side of it (chroma is stored
/// at half resolution and blended back, so a hard color edge always smears by a pixel).
/// Gradient: PSNR 47.3 dB. The bars leave room for another WIC version and still reject
/// a wrong channel order, a wrong size, a blank picture or a lost block.
const MIN_PSNR_DB: f64 = 35.0;
const MAX_MEAN_ERROR: f64 = 2.0;
/// Per channel, for a pixel with no color edge within `EDGE_RADIUS`.
const MAX_FLAT_ERROR: i32 = 8;
/// Per channel, anywhere (the pixels next to an edge included).
const MAX_EDGE_ERROR: i32 = 48;
/// Chroma upsampling reaches one pixel; two leaves a margin.
const EDGE_RADIUS: i64 = 2;
/// Neighbors that differ by more than this in a channel make an edge.
const EDGE_STEP: i32 = 24;

/// `Ok` with the measurements when `back` is `orig` after a lossy round trip that kept
/// the picture, `Err` saying what broke otherwise. JPEG is opaque: alpha must be 255.
fn picture_kept(orig: &Rgba, back: &Rgba) -> Result<String, String> {
    if (back.width, back.height) != (orig.width, orig.height) {
        return Err(format!(
            "size {}x{}, want {}x{}",
            back.width, back.height, orig.width, orig.height
        ));
    }
    if back.pixels.len() != orig.pixels.len() {
        return Err(format!(
            "{} bytes, want {}",
            back.pixels.len(),
            orig.pixels.len()
        ));
    }
    let (w, h) = (orig.width as i64, orig.height as i64);
    let px = |img: &Rgba, x: i64, y: i64| {
        let i = ((y * w + x) * 4) as usize;
        [
            img.pixels[i],
            img.pixels[i + 1],
            img.pixels[i + 2],
            img.pixels[i + 3],
        ]
    };
    let near_edge = |x: i64, y: i64| {
        let p = px(orig, x, y);
        for ny in (y - EDGE_RADIUS).max(0)..=(y + EDGE_RADIUS).min(h - 1) {
            for nx in (x - EDGE_RADIUS).max(0)..=(x + EDGE_RADIUS).min(w - 1) {
                let q = px(orig, nx, ny);
                if (0..3).any(|c| (p[c] as i32 - q[c] as i32).abs() > EDGE_STEP) {
                    return true;
                }
            }
        }
        false
    };
    let (mut sq, mut abs, mut worst_flat, mut worst_edge) = (0f64, 0f64, 0i32, 0i32);
    // The first offending pixel per bar, so the message points at it.
    let (mut flat_at, mut edge_at, mut alpha_at) = (None, None, None);
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (px(orig, x, y), px(back, x, y));
            if b[3] != 255 && alpha_at.is_none() {
                alpha_at = Some(format!("({x},{y}) alpha {}", b[3]));
            }
            let edge = near_edge(x, y);
            for c in 0..3 {
                let d = (a[c] as i32 - b[c] as i32).abs();
                sq += (d * d) as f64;
                abs += d as f64;
                let (worst, cap, at) = if edge {
                    (&mut worst_edge, MAX_EDGE_ERROR, &mut edge_at)
                } else {
                    (&mut worst_flat, MAX_FLAT_ERROR, &mut flat_at)
                };
                *worst = (*worst).max(d);
                if d > cap && at.is_none() {
                    *at = Some(format!("({x},{y}) channel {c}: {} vs {}", a[c], b[c]));
                }
            }
        }
    }
    let n = (w * h * 3) as f64;
    let mse = sq / n;
    let psnr = if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    };
    let mean = abs / n;
    let stats = format!(
        "PSNR {psnr:.2} dB, mean {mean:.3}, worst {worst_flat} away from edges, \
         {worst_edge} at edges"
    );
    let mut broken = Vec::new();
    if psnr < MIN_PSNR_DB {
        broken.push(format!("PSNR under {MIN_PSNR_DB} dB"));
    }
    if mean > MAX_MEAN_ERROR {
        broken.push(format!("mean error over {MAX_MEAN_ERROR}"));
    }
    if let Some(at) = flat_at {
        broken.push(format!("over {MAX_FLAT_ERROR} away from edges at {at}"));
    }
    if let Some(at) = edge_at {
        broken.push(format!("over {MAX_EDGE_ERROR} at an edge at {at}"));
    }
    if let Some(at) = alpha_at {
        broken.push(format!("not opaque at {at}"));
    }
    if broken.is_empty() {
        Ok(stats)
    } else {
        Err(format!("{stats}: {}", broken.join("; ")))
    }
}

/// `picture_kept` must fail on `back`, with every one of `bars` in its message.
fn must_reject(name: &str, what: &str, orig: &Rgba, back: &Rgba, bars: &[&str]) {
    match picture_kept(orig, back) {
        Ok(stats) => panic!("{name}, {what}: passed ({stats})"),
        Err(e) => {
            println!("{name}, {what}: {e}");
            for bar in bars {
                assert!(e.contains(bar), "{name}, {what}: no '{bar}' in: {e}");
            }
        }
    }
}

/// 64x32: the left half accent, the right half text color (both opaque).
fn two_color() -> Rgba {
    let (w, h) = (64u32, 32u32);
    let left = [0xe0u8, 0x91, 0x3f, 0xff];
    let right = [0xf2u8, 0xec, 0xe2, 0xff];
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _y in 0..h {
        for x in 0..w {
            pixels.extend_from_slice(if x < w / 2 { &left } else { &right });
        }
    }
    Rgba {
        width: w,
        height: h,
        pixels,
    }
}

/// 64x32 smooth ramps, a different one per channel (opaque).
fn gradient() -> Rgba {
    let (w, h) = (64u32, 32u32);
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            pixels.extend_from_slice(&[(x * 4) as u8, (y * 8) as u8, ((x + y) * 2) as u8, 0xff]);
        }
    }
    Rgba {
        width: w,
        height: h,
        pixels,
    }
}

#[test]
#[ignore = "media"]
fn jpeg_round_trip() {
    let _g = ComGuard::mta();
    for (name, img) in [("two-color", two_color()), ("gradient", gradient())] {
        let jpg = encode_jpeg(&img, 0.95).unwrap();
        assert_eq!(&jpg[..3], b"\xff\xd8\xff", "{name}: a JPEG signature");
        let back = decode(&jpg).unwrap();
        match picture_kept(&img, &back) {
            Ok(stats) => println!("{name}: {stats}"),
            Err(e) => panic!("{name}: {e}"),
        }
    }
    // The library decodes PNG too, alpha intact.
    let img = two_color();
    let png = encode_png(&img).unwrap();
    assert_eq!(decode(&png).unwrap(), img);
}

/// The check above must still fail on the regressions it is there to catch.
#[test]
#[ignore = "media"]
fn jpeg_check_rejects_a_broken_picture() {
    let _g = ComGuard::mta();
    for (name, img) in [("two-color", two_color()), ("gradient", gradient())] {
        let back = decode(&encode_jpeg(&img, 0.95).unwrap()).unwrap();
        assert!(
            picture_kept(&img, &back).is_ok(),
            "{name}: the real round trip passes"
        );

        let away = "away from edges at";

        // A wrong channel order (BGR read as RGB).
        let mut swapped = back.clone();
        for p in swapped.pixels.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        must_reject(name, "R and B swapped", &img, &swapped, &["PSNR", away]);

        // A wrong size, with the same bytes or a row short.
        let turned = Rgba {
            width: back.height,
            height: back.width,
            pixels: back.pixels.clone(),
        };
        must_reject(name, "width and height swapped", &img, &turned, &["size"]);
        let short = Rgba {
            width: back.width,
            height: back.height - 1,
            pixels: back.pixels[..back.pixels.len() - back.width as usize * 4].to_vec(),
        };
        must_reject(name, "a row short", &img, &short, &["size"]);

        // A blank picture: black, grey, white.
        for fill in [0u8, 0x80, 0xff] {
            let mut blank = back.clone();
            for p in blank.pixels.as_chunks_mut::<4>().0 {
                *p = [fill, fill, fill, 0xff];
            }
            must_reject(
                name,
                &format!("blank {fill}"),
                &img,
                &blank,
                &["PSNR", away],
            );
        }

        // One 8x8 block lost (mid-grey), the rest intact: a local corruption.
        let mut block = back.clone();
        for y in 8..16usize {
            for x in 8..16usize {
                let i = (y * back.width as usize + x) * 4;
                block.pixels[i..i + 3].copy_from_slice(&[0x80, 0x80, 0x80]);
            }
        }
        must_reject(name, "a lost block", &img, &block, &[away]);

        // A color cast of 6 on every channel: under every per-pixel cap, so only the
        // image-wide bars can catch it.
        let mut cast = img.clone();
        for p in cast.pixels.as_chunks_mut::<4>().0 {
            for v in &mut p[..3] {
                *v = if *v >= 6 { *v - 6 } else { *v + 6 };
            }
        }
        must_reject(
            name,
            "a color cast of 6",
            &img,
            &cast,
            &["PSNR", "mean error"],
        );

        // JPEG is opaque: an alpha that is not 255 is a decode bug.
        let mut clear = back.clone();
        clear.pixels[3] = 0;
        must_reject(name, "alpha 0", &img, &clear, &["not opaque"]);
    }

    // A color edge smeared over five columns (both colors averaged): past the edge cap.
    let img = two_color();
    let mut smear = decode(&encode_jpeg(&img, 0.95).unwrap()).unwrap();
    for y in 0..img.height as usize {
        for x in 30..35usize {
            let i = (y * img.width as usize + x) * 4;
            smear.pixels[i..i + 3].copy_from_slice(&[0xe9, 0xbe, 0x90]);
        }
    }
    must_reject(
        "two-color",
        "a smeared edge",
        &img,
        &smear,
        &["at an edge at"],
    );
}

#[test]
#[ignore = "media"]
fn decode_garbage_is_err() {
    let _g = ComGuard::mta();
    assert!(decode(b"").is_err());
    assert!(decode(b"this is not an image at all").is_err());
    assert!(decode(b"\xff\xd8\xff\xe0 truncated").is_err());
    let dir = dejavu_core::testdir::TestDir::at(
        std::env::temp_dir().join(format!("dejavu-imaging-{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("not-an-image.jpg");
    std::fs::write(&txt, "hello").unwrap();
    assert!(decode_file(&txt).is_err());
    assert!(decode_file(&dir.join("missing.jpg")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
