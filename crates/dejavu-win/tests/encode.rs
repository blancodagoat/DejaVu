//! GPU sink writer. Run with
//! `cargo test -p dejavu-win --test encode -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::{Codec, KEYFRAME_SECONDS, frame_ticks, pick_codec};
use dejavu_core::mp4::{Detail, MediaInfo, read_info_path};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::device::GpuDevice;
use dejavu_win::engine::sink::Sink;
use dejavu_win::engine::{av1_available, av1_rejected};
use dejavu_win::mf::probe_video;
use dejavu_win::remux::concat;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-encode-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn gpu() -> Option<GpuDevice> {
    match GpuDevice::create() {
        Ok(g) => Some(g),
        Err(e) => {
            println!("SKIP: no GPU device ({e})");
            None
        }
    }
}

/// A BGRA texture with every byte set to `fill`.
fn texture(gpu: &GpuDevice, w: u32, h: u32, fill: u8) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.unwrap();
    let tex = tex.unwrap();
    let pixels = vec![fill; (w * h * 4) as usize];
    unsafe {
        gpu.context
            .UpdateSubresource(&tex, 0, None, pixels.as_ptr().cast(), w * 4, 0)
    };
    tex
}

/// Writes `n` frames at 60 fps timestamps, finalizes, and returns the frames written.
fn encode(sink: &mut Sink, tex: &ID3D11Texture2D, n: i64, step: i64, out: &Path) -> u32 {
    sink.create_writer(out).unwrap();
    for i in 0..n {
        sink.write_frame(tex, i * step).unwrap();
    }
    let frames = sink.frames_in_segment();
    Sink::finalize(sink.take_writer().unwrap());
    frames
}

#[test]
#[ignore = "desktop"]
fn encodes_solid_gray_texture() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let tex = texture(&gpu, 640, 360, 0x80);
    let mut sink = Sink::new(&gpu, 640, 360, 60, 70, Codec::H264).unwrap();
    let out = dir("gray").join("a.mp4");
    let frames = encode(&mut sink, &tex, 90, 166_666, &out);
    assert!(frames >= 60, "frames_in_segment {frames}");
    let p = probe_video(&out, 30).unwrap();
    assert!(p.frames > 0);
    assert!(
        (100.0..=160.0).contains(&p.luma),
        "luma {} (black?)",
        p.luma
    );
}

#[test]
#[ignore = "desktop"]
fn odd_size_scales() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let tex = texture(&gpu, 641, 361, 0x80);
    let mut sink = Sink::new(&gpu, 641, 361, 60, 70, Codec::H264).unwrap();
    let out = dir("odd").join("a.mp4");
    encode(&mut sink, &tex, 30, frame_ticks(60), &out);
    assert!(probe_video(&out, 30).unwrap().frames > 0);
}

#[test]
#[ignore = "desktop"]
fn pool_exhaustion_is_silent() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let tex = texture(&gpu, 3840, 2160, 0x80);
    let mut sink = Sink::new(&gpu, 3840, 2160, 60, 70, Codec::H264).unwrap();
    let out = dir("pool").join("a.mp4");
    let frames = encode(&mut sink, &tex, 300, frame_ticks(60), &out);
    let drops = 300 - frames;
    if drops == 0 {
        println!("SKIP: encoder kept up");
    } else {
        println!("dropped {drops}");
    }
}

#[test]
#[ignore = "desktop"]
fn av1_when_available() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let Some(gpu) = gpu() else { return };
    let tex = texture(&gpu, 640, 360, 0x80);
    let mut sink = Sink::new(&gpu, 640, 360, 60, 70, Codec::Av1).unwrap();
    let out = dir("av1").join("a.mp4");
    encode(&mut sink, &tex, 60, frame_ticks(60), &out);
    assert_eq!(sink.codec(), Codec::Av1);
    assert!(probe_video(&out, 30).unwrap().frames > 0);
}

#[test]
#[ignore = "desktop"]
fn prints_rate_control() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let codec = pick_codec(av1_available(), av1_rejected());
    let mut sink = Sink::new(&gpu, 640, 360, 60, 70, codec).unwrap();
    sink.create_writer(&dir("rate").join("a.mp4")).unwrap();
    println!("codec {:?}", sink.codec());
    println!(
        "{}",
        if sink.quality_mode_active() {
            "constant-quality"
        } else {
            "BITRATE FALLBACK"
        }
    );
    Sink::finalize(sink.take_writer().unwrap());
}

const SECOND: i64 = 10_000_000;

/// Writes `data` (BGRA, `pitch` bytes per row, at least the texture's size) into `tex`.
fn upload(gpu: &GpuDevice, tex: &ID3D11Texture2D, data: &[u8], pitch: u32) {
    unsafe {
        gpu.context
            .UpdateSubresource(tex, 0, None, data.as_ptr().cast(), pitch, 0)
    };
}

/// The segment remuxed into a clip (segments are fragmented, which the core reader
/// refuses), read with keyframes.
fn clip_info(seg: &Path) -> MediaInfo {
    let clip = seg.with_file_name("clip.mp4");
    concat(&[seg.to_path_buf()], &clip).unwrap();
    read_info_path(&clip, Detail::Keyframes).unwrap()
}

fn max_gap(keys: &[i64], end: i64) -> i64 {
    keys.windows(2)
        .map(|w| w[1] - w[0])
        .chain(keys.last().map(|&k| end - k))
        .max()
        .unwrap_or(end)
}

/// The codecs to cover: H.264 always, AV1 when the machine has it.
fn key_codecs() -> Vec<Codec> {
    let mut v = vec![Codec::H264];
    if av1_available() {
        v.push(Codec::Av1);
    } else {
        println!("SKIP: AV1 (no hardware AV1 encoder and decoder); H.264 only");
    }
    v
}

/// Sleeps `ticks` of 100 ns. The keyframe tests pace frames in real time, as WGC
/// delivers them: hardware encoders work asynchronously, and a forced key set while
/// back-to-back frames are still queued lands on an earlier frame.
fn pace(ticks: i64) {
    std::thread::sleep(std::time::Duration::from_nanos(ticks as u64 * 100));
}

/// Packet times of a segment's video track, in 100 ns, decode order (ffprobe).
fn packet_times(seg: &Path) -> Option<Vec<i64>> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["packet=pts_time", "-of", "csv=p=0", "-i"])
        .arg(seg)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| {
            l.trim()
                .parse::<f64>()
                .ok()
                .map(|s| (s * 1e7).round() as i64)
        })
        .collect()
}

#[test]
#[ignore = "desktop"]
fn keyframes_every_second() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let (w, h, fps) = (640u32, 360u32, 60u32);
    let ft = frame_ticks(fps);
    for codec in key_codecs() {
        let tex = texture(&gpu, w, h, 0);
        let mut sink = Sink::new(&gpu, w, h, fps, 70, codec).unwrap();
        let out = dir(&format!("keys-{codec:?}")).join("seg.mp4");
        sink.create_writer(&out).unwrap();
        assert_eq!(sink.codec(), codec, "the encoder fell back");
        // 5 s of sample time at full rate, every frame different.
        let frames = 5 * fps as i64;
        for i in 0..frames {
            let fill = vec![(16 + (i * 7) % 220) as u8; (w * h * 4) as usize];
            upload(&gpu, &tex, &fill, w * 4);
            pace(ft);
            sink.write_frame(&tex, i * ft).unwrap();
        }
        Sink::finalize(sink.take_writer().unwrap());
        let info = clip_info(&out);
        let gap = max_gap(&info.keyframes_100ns, info.duration_100ns);
        let at: Vec<i64> = info
            .keyframes_100ns
            .iter()
            .map(|k| (k + ft / 2) / ft)
            .collect();
        println!(
            "{codec:?}: keys at frames {at:?}, max gap {} ms",
            gap / 10_000
        );
        assert!(
            gap <= KEYFRAME_SECONDS * SECOND + ft,
            "{codec:?} key gap {gap}: frames {at:?}"
        );
        // One key a second and no strays: each stray is a whole extra I-frame.
        let want: Vec<i64> = (0..5).map(|s| s * fps as i64).collect();
        assert_eq!(at, want, "{codec:?} keys");
    }
}

#[test]
#[ignore = "desktop"]
fn keyframes_every_second_on_a_static_screen() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let (w, h, fps) = (640u32, 360u32, 60u32);
    let ft = frame_ticks(fps);
    // What WGC delivers on a mostly static screen: 5 frames in the first second, then
    // three times a 3 s gap followed by a short burst at full rate.
    let mut times: Vec<i64> = (0..5).map(|i| i * SECOND / 5).collect();
    for g in 1..=3 {
        let start = 8 * SECOND / 10 + g * 3 * SECOND + (g - 1) * 5 * ft;
        times.extend((0..5).map(|i| start + i * ft));
    }
    for codec in key_codecs() {
        let tex = texture(&gpu, w, h, 0);
        let mut sink = Sink::new(&gpu, w, h, fps, 70, codec).unwrap();
        let out = dir(&format!("static-{codec:?}")).join("seg.mp4");
        sink.create_writer(&out).unwrap();
        assert_eq!(sink.codec(), codec, "the encoder fell back");
        let mut prev = 0;
        for (i, &t) in times.iter().enumerate() {
            let fill = vec![(40 + i * 9) as u8; (w * h * 4) as usize];
            upload(&gpu, &tex, &fill, w * 4);
            // Real time between frames, a long gap shortened to 300 ms: the encoder is
            // idle either way.
            pace((t - prev).min(3_000_000));
            prev = t;
            sink.write_frame(&tex, t).unwrap();
        }
        assert_eq!(sink.frames_in_segment() as usize, times.len());
        Sink::finalize(sink.take_writer().unwrap());

        // Every frame keeps its time: hardware encoders rebuild output timestamps from
        // sample durations, and a fixed one-frame duration collapsed each gap.
        match packet_times(&out) {
            Some(pts) => {
                assert_eq!(pts.len(), times.len(), "{codec:?}: {pts:?}");
                // Within the MP4 timescale's rounding.
                for (got, want) in pts.iter().zip(&times) {
                    assert!(
                        (got - want).abs() <= 1_000,
                        "{codec:?}: {pts:?} vs {times:?}"
                    );
                }
            }
            None => println!("SKIP: frame times (no ffprobe on PATH)"),
        }

        let info = clip_info(&out);
        println!("{codec:?}: keys {:?}", info.keyframes_100ns);
        // The clip lasts as long as the capture: last frame plus one frame.
        let end = times.last().unwrap() + ft;
        assert!(
            (info.duration_100ns - end).abs() <= ft,
            "{codec:?}: duration {} vs {end}",
            info.duration_100ns
        );
        for pair in times.windows(2) {
            if pair[1] - pair[0] >= KEYFRAME_SECONDS * SECOND {
                let t = pair[1];
                assert!(
                    info.keyframes_100ns.iter().any(|&k| (k - t).abs() <= ft),
                    "{codec:?}: the frame at {t} after a long gap is not a key: {:?}",
                    info.keyframes_100ns
                );
            }
        }
        assert!(
            info.keyframes_100ns.len() <= 4,
            "{codec:?}: stray keys {:?}",
            info.keyframes_100ns
        );
    }
}

/// Plan Task 5 step 4: what 1 s keys cost against the encoder's default at quality 85,
/// on 20 s of 1280x720 60 fps scrolling texture. Prints the sizes and key gaps; the
/// stage review records them. Run alone (`--exact`), it is GPU-heavy.
#[test]
#[ignore = "desktop"]
fn keyframe_interval_cost() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let (w, h, fps) = (1280u32, 720u32, 60u32);
    let ft = frame_ticks(fps);
    let frames = 20 * fps as i64;
    let shift = 2u32;
    // A smooth gradient with fine noise, scrolled `shift` px a frame: moving detail
    // the encoder must work for, so keyframes cost what they cost in a game.
    let bw = w + shift * frames as u32;
    let mut seed = 0x2545_f491u32;
    let mut big = vec![0u8; (bw * h * 4) as usize];
    for y in 0..h {
        for x in 0..bw {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let n = seed & 31;
            let i = ((y * bw + x) * 4) as usize;
            big[i] = ((x / 3 + n) % 256) as u8;
            big[i + 1] = ((y / 2 + n) % 256) as u8;
            big[i + 2] = (((x + y) / 5 + n) % 256) as u8;
            big[i + 3] = 255;
        }
    }
    for codec in key_codecs() {
        let mut sizes = Vec::new();
        for keys in [false, true] {
            let tex = texture(&gpu, w, h, 0);
            let mut sink = Sink::new(&gpu, w, h, fps, 85, codec).unwrap();
            sink.set_key_control(keys);
            let out = dir(&format!("cost-{codec:?}-{keys}")).join("seg.mp4");
            sink.create_writer(&out).unwrap();
            for i in 0..frames {
                let off = (i as u32 * shift * 4) as usize;
                upload(&gpu, &tex, &big[off..], bw * 4);
                sink.write_frame(&tex, i * ft).unwrap();
                // Real time, so the bounded pool does not drop frames.
                std::thread::sleep(std::time::Duration::from_nanos(ft as u64 * 100));
            }
            let written = sink.frames_in_segment();
            Sink::finalize(sink.take_writer().unwrap());
            let info = clip_info(&out);
            let bytes = std::fs::metadata(out.with_file_name("clip.mp4"))
                .unwrap()
                .len();
            println!(
                "{codec:?} {}: {bytes} bytes, {written} frames, {} keys, max gap {} ms",
                if keys { "1 s keys" } else { "encoder default" },
                info.keyframes_100ns.len(),
                max_gap(&info.keyframes_100ns, info.duration_100ns) / 10_000
            );
            sizes.push(bytes as f64);
        }
        println!(
            "{codec:?}: 1 s keys cost {:+.1} %",
            (sizes[1] / sizes[0] - 1.0) * 100.0
        );
    }
}
