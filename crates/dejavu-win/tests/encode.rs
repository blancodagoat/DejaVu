//! GPU sink writer. Run with
//! `cargo test -p dejavu-win --test encode -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use dejavu_core::capture_math::{
    AV1_SELF_TEST_TIMEOUT, Codec, KEYFRAME_SECONDS, RateControl, SelfTestAnswer, bitrate_for,
    frame_ticks, pick_codec, rate_control_line,
};
use dejavu_core::log;
use dejavu_core::mp4::{Detail, MediaInfo, read_info_path};
use dejavu_win::buffer::ENGINE_OP_TIMEOUT;
use dejavu_win::com::ComGuard;
use dejavu_win::engine::device::GpuDevice;
use dejavu_win::engine::sink::{self, Sink, Step};
use dejavu_win::engine::{self, Av1Fail, av1_available, av1_rejected};
use dejavu_win::mf::probe_video;
use dejavu_win::remux::concat;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MFCreateSourceReaderFromURL, MFNominalRange_16_235, MFVideoTransferMatrix_BT709,
};
use windows::core::HSTRING;

/// One log file for the whole test binary: the logger is process-global.
fn log_file() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let p = dejavu_core::testdir::remove_at_exit(
            std::env::temp_dir().join(format!("dejavu-encode-log-{}.txt", std::process::id())),
        );
        let _ = std::fs::remove_file(&p);
        log::init(p.clone());
        p
    })
}

fn log_count(needle: &str) -> usize {
    std::fs::read_to_string(log_file())
        .unwrap_or_default()
        .matches(needle)
        .count()
}

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-encode", test)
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
    let out = dir("gray").until_exit().join("a.mp4");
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
    let out = dir("odd").until_exit().join("a.mp4");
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
    let out = dir("pool").until_exit().join("a.mp4");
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
    // 1080p: NVIDIA's AV1 MFT writes smaller sizes that Media Foundation cannot read back
    // (`Av1Gate::try_claim_self_test`); the recorder routes those to H.264.
    let tex = texture(&gpu, 1920, 1080, 0x80);
    let mut sink = Sink::new(&gpu, 1920, 1080, 60, 70, Codec::Av1).unwrap();
    let out = dir("av1").until_exit().join("a.mp4");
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
    sink.create_writer(&dir("rate").until_exit().join("a.mp4"))
        .unwrap();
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

/// Stage 3 Task 2: the rate control is what the encoder reports after `BeginWriting`,
/// not what it accepted. The spike found CBR under a claimed quality mode.
#[test]
#[ignore = "desktop"]
fn rate_control_is_read_back() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    log_file();
    let codec = pick_codec(av1_available(), av1_rejected());
    let mut sink = Sink::new(&gpu, 640, 360, 60, 85, codec).unwrap();
    let before = log_count("rate control: ");
    sink.create_writer(&dir("readback").until_exit().join("a.mp4"))
        .unwrap();
    let rc = sink.rate_control();
    let line = rate_control_line(sink.codec(), rc, bitrate_for(85), 85);
    println!("{line}");
    Sink::finalize(sink.take_writer().unwrap());
    // The log is shared by every test in this process: count from this test's start.
    assert_eq!(log_count("rate control: "), before + 1, "one line per sink");
    assert!(log_count(&line) >= 1, "the line is the one logged");
    // A second writer on the same sink (a segment rotation) logs nothing.
    sink.create_writer(&dir("readback").until_exit().join("b.mp4"))
        .unwrap();
    Sink::finalize(sink.take_writer().unwrap());
    assert_eq!(log_count("rate control: "), before + 1);
    if rc == RateControl::Quality {
        println!("this PC's encoder really runs quality mode");
        assert!(sink.quality_mode_active());
    } else {
        assert_eq!(rc, RateControl::Cbr, "{line}");
        assert!(!sink.quality_mode_active());
    }
}

/// The video stream's colour tags as the MF source reader reports them.
fn mf_colour(path: &Path) -> (u32, u32) {
    dejavu_win::mf::ensure_started().unwrap();
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None).unwrap();
        let t = reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            .unwrap();
        (
            t.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0),
            t.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0),
        )
    }
}

/// `color_space`, `color_range` and `color_primaries` of the first video stream, or
/// `None` without ffprobe.
fn ffprobe_colour(path: &Path) -> Option<(String, String, String)> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams"])
        .args(["-of", "default=nw=1", "-i"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Some((
        get("color_space"),
        get("color_range"),
        get("color_primaries"),
    ))
}

fn assert_tagged(path: &Path, what: &str) {
    let (matrix, range) = mf_colour(path);
    assert_eq!(
        matrix, MFVideoTransferMatrix_BT709.0 as u32,
        "{what}: MF matrix"
    );
    assert_eq!(range, MFNominalRange_16_235.0 as u32, "{what}: MF range");
    match ffprobe_colour(path) {
        Some((space, range, primaries)) => {
            println!("{what}: {space} {range} {primaries}");
            assert_eq!(space, "bt709", "{what}: color_space");
            assert_eq!(range, "tv", "{what}: color_range");
            assert_eq!(primaries, "bt709", "{what}: color_primaries");
        }
        None => println!("SKIP: ffprobe absent (MF read-back still checked)"),
    }
}

#[test]
#[ignore = "desktop"]
fn colour_tags_reach_the_file() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    sink::reset_colour_tags();
    for codec in key_codecs() {
        let tex = texture(&gpu, 640, 360, 0x80);
        let mut sink = Sink::new(&gpu, 640, 360, 60, 85, codec).unwrap();
        let out = dir(&format!("colour-{codec:?}"))
            .until_exit()
            .join("seg.mp4");
        encode(&mut sink, &tex, 60, frame_ticks(60), &out);
        assert_eq!(sink.codec(), codec, "the encoder fell back");
        assert!(sink.colour_tagged(), "{codec:?}: written untagged");
        assert_tagged(&out, &format!("{codec:?} segment"));
    }
}

#[test]
#[ignore = "desktop"]
fn concat_keeps_colour_tags() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    sink::reset_colour_tags();
    for codec in key_codecs() {
        let d = dir(&format!("concat-colour-{codec:?}"));
        let tex = texture(&gpu, 640, 360, 0x80);
        let mut sink = Sink::new(&gpu, 640, 360, 60, 85, codec).unwrap();
        let segs = [d.join("a.mp4"), d.join("b.mp4")];
        for s in &segs {
            encode(&mut sink, &tex, 60, frame_ticks(60), s);
            sink.reset_segment();
            assert!(sink.colour_tagged());
        }
        let clip = d.join("clip.mp4");
        concat(&segs, &clip).unwrap();
        assert_tagged(&clip, &format!("{codec:?} clip"));
    }
}

/// Turns the injected failure off and the tags back on, also when a case panics.
struct HookReset;

impl Drop for HookReset {
    fn drop(&mut self) {
        sink::fail_tagged_at(None);
        sink::reset_colour_tags();
    }
}

#[test]
#[ignore = "desktop"]
fn tag_refusal_never_poisons_av1() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let Some(gpu) = gpu() else { return };
    log_file();
    // 1080p for AV1 that reads back everywhere (see `av1_when_available`).
    let tex = texture(&gpu, 1920, 1080, 0x80);
    for step in [Step::AddStream, Step::SetInputMediaType, Step::BeginWriting] {
        let _reset = HookReset;
        sink::reset_colour_tags();
        sink::fail_tagged_at(Some(step));
        let before = log_count("encoder refused colour tags");
        let mut sink = Sink::new(&gpu, 1920, 1080, 60, 70, Codec::Av1).unwrap();
        let out = dir(&format!("refuse-{step:?}"))
            .until_exit()
            .join("seg.mp4");
        let frames = encode(&mut sink, &tex, 60, frame_ticks(60), &out);
        assert_eq!(sink.codec(), Codec::Av1, "{step:?}: fell back to H.264");
        assert!(!av1_rejected(), "{step:?}: AV1 poisoned");
        assert!(!sink.colour_tagged(), "{step:?}: still tagged");
        assert!(!sink::colour_tags_on(), "{step:?}: tags not turned off");
        assert!(frames > 0);
        assert!(probe_video(&out, 30).unwrap().frames > 0, "{step:?}");
        // A second writer skips the tags without another attempt or log line.
        let out2 = out.with_file_name("seg2.mp4");
        sink.reset_segment();
        encode(&mut sink, &tex, 30, frame_ticks(60), &out2);
        assert!(!sink.colour_tagged());
        assert_eq!(
            log_count("encoder refused colour tags"),
            before + 1,
            "{step:?}: logged once"
        );
    }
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

/// Key positions, in frames, of a segment at full rate: one key a second, no strays.
/// The sink forces a key on the frame due at each second, and the encoder applies it
/// to the next frame it takes in; while it lags, up to `POOL_MAX` queued frames come
/// first, so a key may land that many frames early (never late), and the GOP restarts
/// from it. Back to back, NVENC H.264 gave [0, 57, 117, 177, 237, 297]; paced in real
/// time on an idle PC, [0, 60, 120, 180, 240].
fn check_full_rate_keys(label: &str, at: &[i64], fps: i64, frames: i64) {
    let early = sink::POOL_MAX as i64;
    assert_eq!(at.first(), Some(&0), "{label}: keys {at:?}");
    for pair in at.windows(2) {
        let gap = pair[1] - pair[0];
        // A gap longer than a second is a missed key; one shorter than a second less
        // the early landing is a stray, a whole extra I-frame.
        assert!(
            (fps - early..=fps).contains(&gap),
            "{label}: gap of {gap} frames in {at:?}"
        );
    }
    // Never late, and none missing at the end.
    for (i, &k) in at.iter().enumerate() {
        assert!(
            k <= i as i64 * fps,
            "{label}: key {i} at frame {k} in {at:?}"
        );
    }
    let last = *at.last().unwrap();
    assert!(
        frames - last <= fps,
        "{label}: no key after frame {last} of {frames}"
    );
}

#[test]
#[ignore = "desktop"]
fn keyframes_every_second() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    let (w, h, fps) = (640u32, 360u32, 60u32);
    let ft = frame_ticks(fps);
    for codec in key_codecs() {
        // Paced in real time, as WGC delivers frames; then back to back, so the encoder
        // lags whatever else loads the PC and the early landing is always exercised.
        for paced in [true, false] {
            let label = format!("{codec:?} {}", if paced { "paced" } else { "back to back" });
            let tex = texture(&gpu, w, h, 0);
            let mut sink = Sink::new(&gpu, w, h, fps, 70, codec).unwrap();
            let out = dir(&format!("keys-{codec:?}-{paced}"))
                .until_exit()
                .join("seg.mp4");
            sink.create_writer(&out).unwrap();
            assert_eq!(sink.codec(), codec, "the encoder fell back");
            // 5 s of sample time at full rate, every frame different.
            let frames = 5 * fps as i64;
            for i in 0..frames {
                let fill = vec![(16 + (i * 7) % 220) as u8; (w * h * 4) as usize];
                upload(&gpu, &tex, &fill, w * 4);
                if paced {
                    pace(ft);
                }
                sink.write_frame(&tex, i * ft).unwrap();
            }
            let written = sink.frames_in_segment() as i64;
            Sink::finalize(sink.take_writer().unwrap());
            let info = clip_info(&out);
            let gap = max_gap(&info.keyframes_100ns, info.duration_100ns);
            // Key positions from the samples' own times, not from wall time.
            let at: Vec<i64> = info
                .keyframes_100ns
                .iter()
                .map(|k| (k + ft / 2) / ft)
                .collect();
            println!(
                "{label}: keys at frames {at:?}, max gap {} ms, {written} of {frames} frames written",
                gap / 10_000
            );
            // A dropped frame (the pool ran dry) would shift the GOP off the frame times.
            if written < frames {
                println!("SKIP: {label}: the pool dropped frames, key positions not checked");
                continue;
            }
            assert!(
                gap <= KEYFRAME_SECONDS * SECOND + ft,
                "{label} key gap {gap}: frames {at:?}"
            );
            check_full_rate_keys(&label, &at, fps as i64, frames);
        }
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
        let out = dir(&format!("static-{codec:?}"))
            .until_exit()
            .join("seg.mp4");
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
            let out = dir(&format!("cost-{codec:?}-{keys}"))
                .until_exit()
                .join("seg.mp4");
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

/// Clears the AV1 verdict, the forced failure and the colour-tag refusal, also when a
/// test fails: all three are process-global, and `cargo test --test-threads=1` runs these
/// in one process.
struct Av1Reset;

impl Drop for Av1Reset {
    fn drop(&mut self) {
        engine::force_av1_failure(None);
        engine::stall_av1_self_test(None);
        engine::reset_av1_gate();
        sink::reset_colour_tags();
    }
}

/// Self-test temp files this process left behind.
fn self_test_leftovers() -> usize {
    let prefix = format!("dejavu_av1test_{}_", std::process::id());
    std::fs::read_dir(std::env::temp_dir())
        .map(|d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                .count()
        })
        .unwrap_or(0)
}

/// 1.5's startup self-test (#9, #10) on this PC's real AV1 path, at 2560x1440: it
/// passes, keeps AV1 on and leaves no temp file. Correctness only: it waits up to the
/// engine op, so a GPU busy with other tests cannot fail it. The time is reported;
/// `av1_self_test_answers_within_its_timeout` (run alone) holds the timing bar.
#[test]
#[ignore = "desktop"]
fn av1_self_test_passes_quickly() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    // 1.5's measured size; the encoder input is the capture size, not the encode size.
    let (w, h) = (2560, 1440);
    let passes = log_count("AV1 self-test passed in ");
    let started = std::time::Instant::now();
    let answer = engine::self_test_av1(w, h, 60, 70, ENGINE_OP_TIMEOUT, || {});
    let took = started.elapsed();
    println!(
        "AV1 self-test at {w}x{h}: {answer:?} in {} ms (the {} ms bar is checked alone)",
        took.as_millis(),
        AV1_SELF_TEST_TIMEOUT.as_millis()
    );
    assert_eq!(answer, SelfTestAnswer::Passed, "see the log");
    assert!(!av1_rejected());
    assert_eq!(log_count("AV1 self-test passed in "), passes + 1);
    assert_eq!(self_test_leftovers(), 0, "the test file is deleted");
}

/// The timing bar: on an otherwise idle GPU the real self-test answers inside its real
/// timeout (1.5 measured 260-400 ms on an RTX 4070 SUPER at 2560x1440). nextest runs it
/// alone (.config/nextest.toml).
#[test]
#[ignore = "desktop"]
fn av1_self_test_answers_within_its_timeout() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    let started = std::time::Instant::now();
    let answer = engine::self_test_av1(2560, 1440, 60, 70, AV1_SELF_TEST_TIMEOUT, || {});
    let took = started.elapsed();
    println!("AV1 self-test alone: {answer:?} in {} ms", took.as_millis());
    assert_eq!(answer, SelfTestAnswer::Passed, "see the log");
    assert!(took < AV1_SELF_TEST_TIMEOUT);
}

/// A self-test with no answer in time (forced: it stalls past its timeout) is
/// inconclusive: AV1 stays on, the gate is untouched and the call returns at the
/// timeout. The abandoned test later logs its answer, deletes its file and still changes
/// nothing. The header failure after such a start still falls back to H.264: buffer
/// `a_timed_out_self_test_keeps_av1_then_a_header_failure_falls_back`.
#[test]
#[ignore = "desktop"]
fn a_timed_out_self_test_keeps_av1() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    let timeout = std::time::Duration::from_millis(200);
    engine::stall_av1_self_test(Some(timeout * 2));
    let late_line = "AV1 self-test answered late, after ";
    let no_answer_line = "AV1 self-test inconclusive: no answer within 200 ms";
    let (late, inconclusive) = (log_count(late_line), log_count(no_answer_line));
    let started = std::time::Instant::now();
    // 1080p: an AV1 size that reads back on every encoder seen (see `av1_when_available`).
    let answer = engine::self_test_av1(1920, 1080, 60, 70, timeout, || {});
    let took = started.elapsed();
    println!("stalled self-test: {answer:?} in {} ms", took.as_millis());
    assert_eq!(answer, SelfTestAnswer::NoAnswer);
    assert!(!answer.rules_av1_out());
    assert!(!av1_rejected(), "no answer keeps AV1");
    assert!(
        took < timeout * 2,
        "the wait ends at the timeout, took {took:?}"
    );
    assert_eq!(log_count(no_answer_line), inconclusive + 1);
    assert_eq!(pick_codec(av1_available(), av1_rejected()), Codec::Av1);
    // The abandoned test finishes on its own thread and still changes nothing.
    let end = std::time::Instant::now() + ENGINE_OP_TIMEOUT;
    while log_count(late_line) == late && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(log_count(late_line), late + 1, "the late answer is logged");
    assert!(!av1_rejected(), "a late answer changes nothing");
    assert_eq!(
        self_test_leftovers(),
        0,
        "the abandoned test deletes its file"
    );
}

/// A self-test that fails after its timeout (forced: it stalls past the timeout, then
/// hits the header error) is not thrown away. A late tagged failure drops the colour
/// tags, as the capture path does; a late untagged one rules AV1 out and calls back
/// once, so the owner rebuilds the AV1 engine it started meanwhile. On a PC whose
/// writer takes the tags both branches run, in that order.
#[test]
#[ignore = "desktop"]
fn a_late_self_test_failure_still_rules_av1_out() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    sink::reset_colour_tags();
    let timeout = std::time::Duration::from_millis(200);
    engine::stall_av1_self_test(Some(timeout * 2));
    engine::force_av1_failure(Some(Av1Fail::SelfTest));
    let tagged_line = "AV1 self-test failed late with colour tags";
    let mut tagged_rounds = 0;
    for round in 0..2 {
        let before = log_count(tagged_line);
        let (tx, rx) = std::sync::mpsc::channel();
        let answer = engine::self_test_av1(640, 360, 60, 70, timeout, move || {
            let _ = tx.send(());
        });
        assert_eq!(answer, SelfTestAnswer::NoAnswer, "round {round}");
        assert!(
            !av1_rejected(),
            "round {round}: nothing is known at the timeout"
        );
        let end = std::time::Instant::now() + ENGINE_OP_TIMEOUT;
        let mut called = false;
        while std::time::Instant::now() < end {
            if rx.try_recv().is_ok() {
                called = true;
                break;
            }
            if log_count(tagged_line) > before {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if called {
            assert!(av1_rejected(), "the late untagged failure ruled AV1 out");
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "one callback"
            );
            break;
        }
        assert_eq!(
            log_count(tagged_line),
            before + 1,
            "round {round}: a late answer arrived"
        );
        assert!(
            !sink::colour_tags_on(),
            "the late tagged failure drops the tags"
        );
        assert!(!av1_rejected(), "a tagged failure alone keeps AV1");
        tagged_rounds += 1;
    }
    println!("late self-test failure: {tagged_rounds} tagged round(s) first");
    assert!(av1_rejected(), "an untagged late failure followed");
    // The abandoned test's own thread deletes the file just after it answers.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        self_test_leftovers(),
        0,
        "the abandoned test deletes its file"
    );
}

/// The forced self-test failure (three frames, then MF_E_SINK_HEADERS_NOT_FOUND) rules
/// AV1 out for the session, and the next sink comes back on H.264.
#[test]
#[ignore = "desktop"]
fn a_failed_av1_self_test_means_h264() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let Some(gpu) = gpu() else { return };
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    engine::force_av1_failure(Some(Av1Fail::SelfTest));
    assert_eq!(
        engine::self_test_av1(640, 360, 60, 70, ENGINE_OP_TIMEOUT, || {}),
        SelfTestAnswer::Failed
    );
    assert!(av1_rejected());
    assert!(log_count("AV1 self-test failed: ") >= 1);
    assert!(
        log_count("C00D4A45") >= 1,
        "the header error is named in the log"
    );
    assert_eq!(pick_codec(av1_available(), av1_rejected()), Codec::H264);
    // A sink made for AV1 before the verdict switches at its first writer.
    let tex = texture(&gpu, 640, 360, 0x80);
    let mut sink = Sink::new(&gpu, 640, 360, 60, 70, Codec::Av1).unwrap();
    let out = dir("selftest-fail").until_exit().join("a.mp4");
    encode(&mut sink, &tex, 30, frame_ticks(60), &out);
    assert_eq!(sink.codec(), Codec::H264);
    assert!(probe_video(&out, 10).unwrap().frames > 0);
}

/// A self-test that dies only while its writer carries the colour tags drops the tags
/// and passes untagged, as the capture path does: AV1 stays on. The retry has a timeout
/// of its own; this waits up to the engine op per attempt, so load cannot fail it.
#[test]
#[ignore = "desktop"]
fn a_tagged_self_test_failure_retries_untagged() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    log_file();
    let _reset = Av1Reset;
    engine::reset_av1_gate();
    sink::reset_colour_tags();
    engine::force_av1_failure(Some(Av1Fail::SelfTestTagged));
    // The log is shared by every test in this process: count from here.
    let (retries, passes) = (
        log_count("AV1 self-test failed with colour tags ("),
        log_count("AV1 self-test passed in "),
    );
    let started = std::time::Instant::now();
    let answer = engine::self_test_av1(2560, 1440, 60, 70, ENGINE_OP_TIMEOUT, || {});
    let took = started.elapsed();
    println!(
        "tagged-failure self-test: {answer:?} in {} ms",
        took.as_millis()
    );
    let tagged_first = log_count("AV1 self-test failed with colour tags (") == retries + 1;
    if !tagged_first {
        // This encoder takes no tags at all, so the hook never fired.
        println!("SKIP: the first self-test writer was not colour-tagged");
        return;
    }
    assert_eq!(
        answer,
        SelfTestAnswer::Passed,
        "the untagged retry passes: see the log"
    );
    assert!(!av1_rejected());
    assert!(!sink::colour_tags_on(), "the tags are off for the process");
    assert_eq!(log_count("AV1 self-test passed in "), passes + 1);
}

/// NVENC AV1 at `w`x`h`: a key frame then P frames, each a temporal unit; the sequence
/// header (in the key frame and from `sequence_header()`) says exactly `w`x`h`, which
/// NVIDIA's AV1 MFT does not below 1920x1088. `None`: no NVENC AV1 here (SKIP printed).
fn nvenc_av1_at(w: u32, h: u32) -> Option<()> {
    use dejavu_core::av1_obu::{find_sequence_header, obus};
    use dejavu_win::nvenc::{Av1Encoder, Av1Settings};
    let _com = ComGuard::mta();
    let gpu = gpu()?;
    let settings = Av1Settings {
        width: w,
        height: h,
        fps: 60,
        bitrate: bitrate_for(85),
    };
    let mut enc = match Av1Encoder::open(&gpu.device, settings) {
        Ok(e) => e,
        Err(e) => {
            println!("SKIP: no NVENC AV1 ({e})");
            return None;
        }
    };
    let (seq, _) = find_sequence_header(enc.sequence_header()).expect("sequence header");
    assert_eq!((seq.max_width, seq.max_height), (w, h), "session header");
    // BT.709 primaries, transfer and matrix, video range: the MFT path's tags.
    assert_eq!(
        seq.colour_description,
        Some((1, 1, 1)),
        "colour description"
    );
    assert!(!seq.full_range, "video range");
    assert!(!seq.high_bitdepth, "8-bit");
    for i in 0..10u32 {
        let src = texture(&gpu, w, h, (i * 20) as u8);
        unsafe { gpu.context.CopyResource(enc.input(), &src) };
        let p = enc
            .encode(i == 0 || i == 5, i as i64 * frame_ticks(60))
            .unwrap();
        assert!(!p.data.is_empty(), "frame {i} empty");
        assert!(obus(&p.data).is_ok(), "frame {i} is not OBUs");
        assert_eq!(p.key, i == 0 || i == 5, "frame {i} key");
        if p.key {
            let (s, _) = find_sequence_header(&p.data).expect("key frame has a header");
            assert_eq!((s.max_width, s.max_height), (w, h), "frame {i} header");
        }
    }
    Some(())
}

#[test]
#[ignore = "desktop"]
fn nvenc_av1_small_frames_have_an_exact_header() {
    nvenc_av1_at(640, 360);
}

#[test]
#[ignore = "desktop"]
fn nvenc_av1_1080p_has_an_exact_header() {
    nvenc_av1_at(1920, 1080);
}

/// The bug's case through the whole sink: an AV1 segment below 1920x1088 (and one at an
/// odd size) reads back through Media Foundation. On NVIDIA this is NVENC; the MFT wrote
/// these sizes unreadably on driver 621.47.
#[test]
#[ignore = "desktop"]
fn small_av1_segments_read_back() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    if !av1_available() {
        println!("SKIP: no AV1 encoder");
        return;
    }
    if sink::simulate_no_nvenc() {
        // On NVIDIA the MFT path is the bug this test guards against.
        println!("SKIP: NVENC turned off by the test hook");
        return;
    }
    for (w, h) in [(640u32, 360u32), (641, 361), (1280, 720), (2560, 1440)] {
        let tex = texture(&gpu, w, h, 0x80);
        let mut sink = Sink::new(&gpu, w, h, 60, 85, Codec::Av1).unwrap();
        let nvenc = sink.uses_nvenc();
        // Where NVENC loads, the sink must use it: a quiet fall-back to the MFT would
        // pass this test on a driver that fixed its padding and fail users on this one.
        if dejavu_win::nvenc::api().is_ok() && !sink::simulate_no_nvenc() {
            assert!(nvenc, "{w}x{h}: NVENC loads but the sink is on the MFT");
        }
        let out = dir(&format!("small-av1-{w}")).until_exit().join("seg.mp4");
        let frames = encode(&mut sink, &tex, 120, frame_ticks(60), &out);
        assert_eq!(sink.codec(), Codec::Av1, "{w}x{h} fell back");
        let p = probe_video(&out, 120).unwrap_or_else(|e| panic!("{w}x{h} nvenc {nvenc}: {e}"));
        println!(
            "{w}x{h}: nvenc {nvenc}, {frames} written, {} read, luma {}",
            p.frames, p.luma
        );
        assert!(p.frames >= 100, "{w}x{h}: {} frames read", p.frames);
        assert!(
            (100.0..=160.0).contains(&p.luma),
            "{w}x{h}: luma {}",
            p.luma
        );
        // The segment's `av1C` is what the rest of the app reads (depth, joins, trim):
        // 8-bit 4:2:0 with the stream's own sequence header.
        // Through the save's concat: the core reader refuses fragmented segments.
        let clip = out.with_file_name("clip.mp4");
        concat(std::slice::from_ref(&out), &clip).unwrap();
        let tracks = dejavu_core::mp4::read_tracks_path(&clip).unwrap();
        let av1c = tracks
            .iter()
            .find_map(|t| t.av1c.clone())
            .unwrap_or_else(|| panic!("{w}x{h}: no av1C"));
        assert_eq!(av1c[0], 0x81, "{w}x{h}: av1C marker/version");
        assert_eq!(av1c[2] & 0x40, 0, "{w}x{h}: av1C high_bitdepth");
        let (seq, _) = dejavu_core::av1_obu::find_sequence_header(&av1c[4..])
            .unwrap_or_else(|| panic!("{w}x{h}: av1C has no sequence header: {av1c:02x?}"));
        assert_eq!(
            (seq.max_width, seq.max_height),
            (w & !1, h & !1),
            "{w}x{h}: av1C size"
        );
    }
}

/// NVENC converts the B8G8R8A8 frame to YUV itself. Its luma must be BT.709 video range,
/// what the tags say: BT.601 would put red at 81 (not 63) and green at 145 (not 173),
/// full range white at 255. Measured 2026-12-07 (RTX 5070 Ti): NVENC 63/173/32/235/16
/// exactly; the MFT H.264 path 61.6/169.1/31.3/229.7, printed beside it for reference.
#[test]
#[ignore = "desktop"]
fn nvenc_colours_are_bt709_video_range() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    if !av1_available() || dejavu_win::nvenc::api().is_err() || sink::simulate_no_nvenc() {
        println!("SKIP: no NVENC AV1");
        return;
    }
    let (w, h) = (640u32, 360u32);
    // B, G, R, A.
    for (name, bgra, bt709) in [
        ("red", [0u8, 0, 255, 255], 63.0),
        ("green", [0, 255, 0, 255], 173.0),
        ("blue", [255, 0, 0, 255], 32.0),
        ("white", [255, 255, 255, 255], 235.0),
        ("black", [0, 0, 0, 255], 16.0),
    ] {
        let tex = texture(&gpu, w, h, 0);
        let fill: Vec<u8> = bgra
            .iter()
            .copied()
            .cycle()
            .take((w * h * 4) as usize)
            .collect();
        upload(&gpu, &tex, &fill, w * 4);
        let mut luma = Vec::new();
        for codec in [Codec::Av1, Codec::H264] {
            let mut sink = Sink::new(&gpu, w, h, 60, 85, codec).unwrap();
            assert_eq!(sink.uses_nvenc(), codec == Codec::Av1);
            let out = dir(&format!("colour-{name}-{codec:?}"))
                .until_exit()
                .join("seg.mp4");
            encode(&mut sink, &tex, 30, frame_ticks(60), &out);
            luma.push(probe_video(&out, 30).unwrap().luma);
        }
        println!(
            "{name}: NVENC luma {:.1}, MFT H.264 luma {:.1}",
            luma[0], luma[1]
        );
        assert!(
            (luma[0] - bt709).abs() <= 3.0,
            "{name}: NVENC luma {:.1}, BT.709 video range is {bt709}",
            luma[0]
        );
        assert!(
            (luma[0] - luma[1]).abs() <= 8.0,
            "{name}: NVENC luma {:.1}, the MFT's {:.1}",
            luma[0],
            luma[1]
        );
    }
}

/// NVENC still opens after one of NVIDIA's encoder MFTs ran in the process (an H.264
/// sink, the AV1 → H.264 fallback, a self-test): without `Api::reassert` every later
/// session failed with NV_ENC_ERR_INVALID_VERSION and AV1 went back to the MFT.
#[test]
#[ignore = "desktop"]
fn nvenc_opens_after_an_mft_session() {
    let _com = ComGuard::mta();
    let Some(gpu) = gpu() else { return };
    if !av1_available() || dejavu_win::nvenc::api().is_err() || sink::simulate_no_nvenc() {
        println!("SKIP: no NVENC AV1");
        return;
    }
    let tex = texture(&gpu, 640, 360, 0x80);
    for i in 0..3 {
        for codec in [Codec::Av1, Codec::H264] {
            let mut sink = Sink::new(&gpu, 640, 360, 60, 85, codec).unwrap();
            assert_eq!(
                sink.uses_nvenc(),
                codec == Codec::Av1,
                "round {i} {codec:?}"
            );
            let out = dir(&format!("reopen-{i}-{codec:?}"))
                .until_exit()
                .join("seg.mp4");
            encode(&mut sink, &tex, 30, frame_ticks(60), &out);
        }
    }
}
