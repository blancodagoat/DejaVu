//! Poster and hover-strip generation. Run with
//! `cargo test -p dejavu-win --test thumbs --locked -- --ignored --test-threads=1`.
//!
//! The fixtures are video-only; nothing here makes sound.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dejavu_core::image_math::{POSTER, TILE, TILES};
use dejavu_win::com::ComGuard;
use dejavu_win::imaging::{Rgba, decode_file};
use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};
use dejavu_win::thumbs::{ThumbPaths, generate};

const DEADLINE: Duration = Duration::from_secs(20);

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-thumbs-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A video-only H.264 fixture with a luma ramp and a key every second.
fn fixture(p: &Path, width: u32, height: u32, secs: u32) {
    let spec = FixtureSpec {
        width,
        height,
        frames: secs * 30,
        fps: 30,
        luma: 120,
        fragmented: false,
        audio: false,
    };
    let extras = FixtureExtras {
        gop: Some(30),
        luma_ramp: true,
        ..FixtureExtras::default()
    };
    write_fixture_ex(p, &spec, &extras).unwrap();
}

/// Mean of R, G and B over the `x0..x1` columns of `img`.
fn mean(img: &Rgba, x0: u32, x1: u32) -> f64 {
    let (mut sum, mut n) = (0u64, 0u64);
    for y in 0..img.height {
        for x in x0..x1 {
            let p = ((y * img.width + x) * 4) as usize;
            sum += img.pixels[p..p + 3].iter().map(|&c| c as u64).sum::<u64>();
            n += 3;
        }
    }
    sum as f64 / n as f64
}

/// Every file name left in `d`.
fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

#[test]
#[ignore = "media"]
fn strip_follows_the_clip() {
    let _g = ComGuard::mta();
    let d = dir("strip");
    let clip = d.join("clip.mp4");
    fixture(&clip, 1280, 720, 10);
    let out = ThumbPaths::in_dir(&d.join("thumbs"), "00000000000000aa");
    let t = Instant::now();
    generate(&clip, &out, DEADLINE).unwrap();
    println!("10 s 720p clip: thumbnails in {:?}", t.elapsed());

    let strip = decode_file(&out.strip).unwrap();
    assert_eq!((strip.width, strip.height), (TILES * TILE.0, TILE.1));
    assert_eq!((strip.width, strip.height), (3840, 180));
    let tiles: Vec<f64> = (0..TILES)
        .map(|i| mean(&strip, i * TILE.0, (i + 1) * TILE.0))
        .collect();
    println!("tile means {tiles:.1?}");
    assert!(
        tiles.windows(2).all(|p| p[0] < p[1]),
        "tile luma rises left to right: {tiles:?}"
    );

    let poster = decode_file(&out.poster).unwrap();
    assert_eq!((poster.width, poster.height), POSTER);
    let pm = mean(&poster, 0, poster.width);
    println!("poster mean {pm:.1}");
    assert!(
        tiles[3] < pm && pm < tiles[4],
        "poster {pm} between {tiles:?}[3..5]"
    );
    assert_eq!(
        names(&d.join("thumbs")),
        vec!["00000000000000aa.jpg", "00000000000000aa.strip.jpg"],
        "no part files"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn unreadable_clip_errs_and_writes_nothing() {
    let _g = ComGuard::mta();
    let d = dir("unreadable");
    let clip = d.join("notes.mp4");
    std::fs::write(&clip, "this is not a video\r\n").unwrap();
    let out = ThumbPaths::in_dir(&d.join("thumbs"), "00000000000000bb");
    let e = generate(&clip, &out, DEADLINE).unwrap_err();
    println!("{e}");
    assert!(!out.poster.exists() && !out.strip.exists());
    let thumbs = d.join("thumbs");
    assert!(
        !thumbs.exists() || names(&thumbs).is_empty(),
        "nothing written"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn deadline() {
    let _g = ComGuard::mta();
    let d = dir("deadline");
    let clip = d.join("clip.mp4");
    fixture(&clip, 1280, 720, 10);
    let out = ThumbPaths::in_dir(&d.join("thumbs"), "00000000000000cc");
    let e = generate(&clip, &out, Duration::from_millis(1)).unwrap_err();
    assert_eq!(e, "thumbnails timed out");
    let thumbs = d.join("thumbs");
    assert!(
        !thumbs.exists() || names(&thumbs).is_empty(),
        "nothing written"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "media"]
fn timing() {
    let _g = ComGuard::mta();
    let d = dir("timing");
    let clip = d.join("clip.mp4");
    fixture(&clip, 2560, 1440, 60);
    let out = ThumbPaths::in_dir(&d.join("thumbs"), "00000000000000dd");
    let t = Instant::now();
    generate(&clip, &out, DEADLINE).unwrap();
    let took = t.elapsed();
    println!("60 s 1440p H.264 clip: thumbnails in {took:?}");
    assert!(took < Duration::from_secs(5), "took {took:?}");
    assert!(out.poster.exists() && out.strip.exists());
    let _ = std::fs::remove_dir_all(&d);
}
