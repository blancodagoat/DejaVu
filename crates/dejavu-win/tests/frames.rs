//! The decoded frame source and the AV1 decode probe. Run with
//! `cargo test -p dejavu-win --test frames --locked -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::{Codec, frame_ticks};
use dejavu_win::com::ComGuard;
use dejavu_win::dll::{d3d11_create_device_on, warp_adapter};
use dejavu_win::engine::av1_available;
use dejavu_win::engine::device::GpuDevice;
use dejavu_win::engine::sink::Sink;
use dejavu_win::frames::{Frame, FrameSource, FrameSpec};
use dejavu_win::mf::{
    av1_decode_any, d3d11_decode_profile_on, hardware_av1_decode, has_decoder,
    has_hardware_encoder_on, probe_video, simulate_no_hw_av1,
};
use dejavu_win::remux::concat;
use dejavu_win::testutil::{
    FixtureExtras, FixtureSpec, rerun_without_hw_av1, write_fixture, write_fixture_ex,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_UNSUPPORTED, IDXGIAdapter, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::{MFVideoFormat_AV1, MFVideoFormat_H264};
use windows::core::Interface;

fn dir(test: &str) -> dejavu_core::testdir::TestDir {
    dejavu_core::testdir::TestDir::new("dejavu-frames", test)
}

fn spec(width: u32, height: u32, frames: u32, fps: u32, luma: u8) -> FixtureSpec {
    FixtureSpec {
        width,
        height,
        frames,
        fps,
        luma,
        fragmented: false,
        audio: false,
    }
}

fn all_frames(src: &mut FrameSource) -> Vec<Frame> {
    let mut v = Vec::new();
    while let Some(f) = src.next().unwrap() {
        v.push(f);
    }
    v
}

/// The fixture's frame index from the strip's 16 blocks of 64x32 along the top.
fn strip_index(f: &Frame) -> u32 {
    let w = f.width as usize;
    (0..16)
        .filter(|bit| f.y[16 * w + bit * 64 + 32] > 128)
        .fold(0, |n, bit| n | (1 << bit))
}

fn mean(p: &[u8]) -> f64 {
    p.iter().map(|&v| v as u64).sum::<u64>() as f64 / p.len().max(1) as f64
}

/// Tightly packed I420 of the frame's own size.
fn assert_packed(f: &Frame) {
    let (w, h) = (f.width as usize, f.height as usize);
    assert_eq!(f.y.len(), w * h);
    assert_eq!(f.u.len(), w.div_ceil(2) * h.div_ceil(2));
    assert_eq!(f.v.len(), f.u.len());
}

#[test]
#[ignore = "media"]
fn decodes_every_frame_in_order() {
    let _com = ComGuard::mta();
    let clip = dir("order").until_exit().join("strip.mp4");
    let extras = FixtureExtras {
        index_strip: true,
        ..Default::default()
    };
    write_fixture_ex(&clip, &spec(1280, 720, 90, 30, 100), &extras).unwrap();
    let mut src = FrameSource::open(&clip, FrameSpec::default()).unwrap();
    println!("hardware {}", src.hardware());
    assert_eq!(src.size(), (1280, 720));
    assert!(
        (src.duration_100ns() - 90 * frame_ticks(30)).abs() <= frame_ticks(30),
        "duration {}",
        src.duration_100ns()
    );
    let frames = all_frames(&mut src);
    assert_eq!(frames.len(), 90);
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.index, i as u32);
        assert_eq!((f.width, f.height), (1280, 720));
        assert_packed(f);
        assert_eq!(
            strip_index(f),
            i as u32,
            "frame {i} shows the wrong picture"
        );
    }
    assert!(frames.windows(2).all(|w| w[1].pts_100ns > w[0].pts_100ns));

    // Back to a frame already passed, then forward past the current one.
    src.seek_frame(40).unwrap();
    let f = src.next().unwrap().unwrap();
    assert_eq!(
        (f.index, strip_index(&f), f.pts_100ns),
        (40, 40, frames[40].pts_100ns)
    );
    src.seek_frame(70).unwrap();
    let f = src.next().unwrap().unwrap();
    assert_eq!((f.index, strip_index(&f)), (70, 70));
    src.seek_frame(0).unwrap();
    assert_eq!(all_frames(&mut src).len(), 90);
    assert!(src.seek_frame(90).is_err());

    // A fresh source seeks forward to a frame it has not reached yet.
    let mut src = FrameSource::open(&clip, FrameSpec::default()).unwrap();
    src.seek_frame(50).unwrap();
    let f = src.next().unwrap().unwrap();
    assert_eq!((f.index, strip_index(&f)), (50, 50));
    assert_eq!(all_frames(&mut src).len(), 39);
}

#[test]
#[ignore = "media"]
fn seeks_back_on_a_decimated_source() {
    let _com = ComGuard::mta();
    let clip = dir("seekpace").until_exit().join("strip60.mp4");
    let extras = FixtureExtras {
        index_strip: true,
        ..Default::default()
    };
    write_fixture_ex(&clip, &spec(1280, 720, 120, 60, 100), &extras).unwrap();
    let mut src = FrameSource::open(
        &clip,
        FrameSpec {
            scale_to: None,
            max_fps: Some(30),
        },
    )
    .unwrap();
    let full = all_frames(&mut src);
    assert!((59..=61).contains(&full.len()), "{} frames", full.len());
    // Read to the end, then back to a frame already emitted: the rest must follow the
    // same decimated sequence, not stall until the pace's end-of-clip due time.
    let key = |f: &Frame| (f.index, strip_index(f), f.pts_100ns);
    for at in [10u32, 0, 30] {
        src.seek_frame(at).unwrap();
        let rest = all_frames(&mut src);
        assert_eq!(
            rest.iter().map(key).collect::<Vec<_>>(),
            full[at as usize..].iter().map(key).collect::<Vec<_>>(),
            "after a seek back to {at}"
        );
    }
}

#[test]
#[ignore = "media"]
fn scales_and_decimates() {
    let _com = ComGuard::mta();
    let clip = dir("scale").until_exit().join("flat.mp4");
    write_fixture(&clip, &spec(1920, 1080, 120, 60, 120)).unwrap();
    let mut src = FrameSource::open(
        &clip,
        FrameSpec {
            scale_to: Some((1280, 720)),
            max_fps: Some(30),
        },
    )
    .unwrap();
    println!("hardware {}", src.hardware());
    assert_eq!(src.size(), (1280, 720));
    let frames = all_frames(&mut src);
    println!("{} frames of 120", frames.len());
    assert!((59..=61).contains(&frames.len()), "{} frames", frames.len());
    for (i, f) in frames.iter().enumerate() {
        assert_eq!(f.index, i as u32);
        assert_eq!((f.width, f.height), (1280, 720));
        assert_packed(f);
        let luma = mean(&f.y);
        assert!((luma - 120.0).abs() <= 2.0, "frame {i} luma {luma}");
    }
    // Kept frames are at least a 30 fps period apart (less a tick of rounding).
    assert!(
        frames
            .windows(2)
            .all(|w| w[1].pts_100ns - w[0].pts_100ns >= 10_000_000 / 30 - 1)
    );
    // An odd size is refused, not rounded.
    assert!(
        FrameSource::open(
            &clip,
            FrameSpec {
                scale_to: Some((1281, 720)),
                max_fps: None,
            },
        )
        .is_err()
    );
}

#[test]
#[ignore = "media"]
fn software_fallback_decodes_and_scales() {
    let _com = ComGuard::mta();
    let clip = dir("software").until_exit().join("strip.mp4");
    let extras = FixtureExtras {
        index_strip: true,
        ..Default::default()
    };
    write_fixture_ex(&clip, &spec(1920, 1080, 60, 60, 100), &extras).unwrap();
    let mut src = FrameSource::open_software(&clip, FrameSpec::default()).unwrap();
    assert!(!src.hardware());
    assert_eq!(src.size(), (1920, 1080));
    let frames = all_frames(&mut src);
    assert_eq!(frames.len(), 60);
    for (i, f) in frames.iter().enumerate() {
        assert_packed(f);
        assert_eq!(strip_index(f), i as u32);
    }
    let mut src = FrameSource::open_software(
        &clip,
        FrameSpec {
            scale_to: Some((1280, 720)),
            max_fps: Some(30),
        },
    )
    .unwrap();
    let frames = all_frames(&mut src);
    assert!((29..=31).contains(&frames.len()), "{} frames", frames.len());
    assert!(frames.iter().all(|f| (f.width, f.height) == (1280, 720)));
}

#[test]
#[ignore = "media"]
fn aperture_is_respected() {
    let _com = ComGuard::mta();
    let clip = dir("aperture").until_exit().join("1080.mp4");
    write_fixture(&clip, &spec(1920, 1080, 10, 30, 90)).unwrap();
    let mut src = FrameSource::open(&clip, FrameSpec::default()).unwrap();
    println!("hardware {}", src.hardware());
    assert_eq!(src.size(), (1920, 1080));
    let frames = all_frames(&mut src);
    assert_eq!(frames.len(), 10);
    for f in &frames {
        assert_eq!((f.width, f.height), (1920, 1080));
        assert_packed(f);
        // The bottom rows are picture, not the decode surface's padding.
        let last_row = &f.y[1079 * 1920..];
        assert!((mean(last_row) - 90.0).abs() <= 3.0, "{}", mean(last_row));
    }
}

#[test]
#[ignore = "media"]
fn hardware_av1_probe() {
    let _com = ComGuard::mta();
    let (hw, any) = (hardware_av1_decode(), av1_decode_any());
    println!("AV1 hardware decode: {hw}, AV1 decode any: {any}");
    assert!(!hw || any, "hardware AV1 decode without an AV1 decoder");
    // A GPU that encodes AV1 in hardware (this PC's RTX 4070 SUPER) also decodes it.
    if av1_available() {
        assert!(hw && any, "AV1 encoder present but no hardware AV1 decode");
    } else {
        println!("no hardware AV1 encoder here; printed only");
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

/// The AV1 clip's size: 1080p reads back on every AV1 encoder seen so far. NVIDIA's AV1
/// MFT (driver 621.47, RTX 5070 Ti) writes anything smaller as overrides of a 1920x1088
/// sequence that Media Foundation refuses (`Av1Gate::try_claim_self_test`), and the
/// recorder routes such sizes to H.264.
const AV1_CLIP: (u32, u32) = (1920, 1080);

/// An engine-made AV1 segment, remuxed into a clip as a save does.
fn av1_clip(dir: &Path) -> PathBuf {
    let gpu = GpuDevice::create().unwrap();
    let (w, h) = AV1_CLIP;
    let tex = texture(&gpu, w, h, 0x80);
    let mut sink = Sink::new(&gpu, w, h, 60, 70, Codec::Av1).unwrap();
    let seg = dir.join("seg.mp4");
    sink.create_writer(&seg).unwrap();
    for i in 0..60 {
        sink.write_frame(&tex, i * frame_ticks(60)).unwrap();
    }
    Sink::finalize(sink.take_writer().unwrap());
    assert_eq!(sink.codec(), Codec::Av1);
    let clip = dir.join("clip.mp4");
    concat(&[seg], &clip).unwrap();
    clip
}

#[test]
#[ignore = "media"]
fn av1_source() {
    let _com = ComGuard::mta();
    if !av1_available() {
        println!("SKIP: no hardware AV1 encoder and decoder");
        return;
    }
    let clip = av1_clip(&dir("av1").until_exit());
    let mut src = FrameSource::open(&clip, FrameSpec::default()).unwrap();
    assert!(src.hardware(), "AV1 clip did not decode on the GPU");
    assert_eq!(src.size(), AV1_CLIP);
    let frames = all_frames(&mut src);
    let expected = probe_video(&clip, 1000).unwrap().frames as usize;
    println!("{} frames (probe {expected})", frames.len());
    assert!(!frames.is_empty());
    assert_eq!(frames.len(), expected);
    for f in &frames {
        assert_packed(f);
        // BGRA 0x80 gray is video-range luma near 126.
        let luma = mean(&f.y);
        assert!((luma - 126.0).abs() <= 6.0, "luma {luma}");
    }
}

fn adapter_of(gpu: &GpuDevice) -> IDXGIAdapter {
    let dxgi: IDXGIDevice = gpu.device.cast().unwrap();
    unsafe { dxgi.GetAdapter() }.unwrap()
}

/// What a PC without video hardware really reports, with no hook: the WARP software
/// adapter has no D3D11 AV1 (or H.264) decoder profile and no hardware encoder MFT,
/// while this PC's GPU has both. The `DEJAVU_TEST_NO_HW_AV1` hook relies on this.
#[test]
#[ignore = "media"]
fn warp_adapter_has_no_av1_hardware() {
    let _com = ComGuard::mta();
    let warp_adapter = warp_adapter().unwrap();
    // WARP has no video device at all: it refuses a device with video support.
    let video = d3d11_create_device_on(
        Some(&warp_adapter),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    );
    println!(
        "WARP with video support: {:?}",
        video.as_ref().err().map(|e| e.code())
    );
    assert_eq!(video.err().map(|e| e.code()), Some(DXGI_ERROR_UNSUPPORTED));
    let warp = GpuDevice::create_warp().expect("a WARP device");
    assert!(
        warp.device.cast::<ID3D11VideoDevice>().is_err(),
        "WARP has a video device"
    );
    let desc = unsafe { warp_adapter.GetDesc() }.unwrap();
    let name = String::from_utf16_lossy(&desc.Description);
    println!("WARP adapter: {}", name.trim_end_matches('\0'));
    let av1 = D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0;
    let h264 = D3D11_DECODER_PROFILE_H264_VLD_NOFGT;
    assert!(
        !d3d11_decode_profile_on(&warp.device, &av1),
        "WARP lists AV1 decode"
    );
    assert!(
        !d3d11_decode_profile_on(&warp.device, &h264),
        "WARP lists H.264 decode"
    );
    assert!(
        !has_hardware_encoder_on(&MFVideoFormat_AV1, &warp_adapter),
        "an AV1 hardware encoder on WARP"
    );
    assert!(
        !has_hardware_encoder_on(&MFVideoFormat_H264, &warp_adapter),
        "an H.264 hardware encoder on WARP"
    );
    // The same checks on the real GPU: the adapter filter is not what says no.
    let gpu = GpuDevice::create().unwrap();
    let gpu_adapter = adapter_of(&gpu);
    let gpu_h264 = has_hardware_encoder_on(&MFVideoFormat_H264, &gpu_adapter);
    let gpu_av1 = has_hardware_encoder_on(&MFVideoFormat_AV1, &gpu_adapter);
    let gpu_av1_decode = d3d11_decode_profile_on(&gpu.device, &av1);
    println!(
        "GPU: H.264 encoder {gpu_h264}, AV1 encoder {gpu_av1}, AV1 decode profile {gpu_av1_decode}"
    );
    assert!(gpu_h264, "no H.264 hardware encoder on the default adapter");
    assert!(
        d3d11_decode_profile_on(&gpu.device, &h264),
        "no H.264 decode on the GPU"
    );
    if av1_available() {
        assert!(
            gpu_av1 && gpu_av1_decode,
            "this PC's AV1 not found by adapter"
        );
    }
}

/// A PC without hardware AV1 decode, simulated with the hook in a child process: the
/// probe says no hardware AV1 (WARP has no AV1 profile) while an AV1 decoder MFT is
/// still registered, `av1_available` is false, and an AV1 clip still decodes, in
/// software. The clip is made here, on the real GPU, before the child starts.
#[test]
#[ignore = "media"]
fn no_hw_av1_probe_and_decode() {
    let _com = ComGuard::mta();
    if !simulate_no_hw_av1() {
        if !cfg!(any(debug_assertions, feature = "test-hooks")) {
            println!("SKIP: a release build without --features test-hooks has no hook");
            return;
        }
        assert!(
            av1_available(),
            "the AV1 source clip needs a hardware AV1 encoder"
        );
        let clip = av1_clip(&dir("no-hw-av1").until_exit());
        let h264 = dir("no-hw-av1-h264").until_exit().join("h264.mp4");
        write_fixture(&h264, &spec(640, 360, 30, 30, 120)).unwrap();
        let (a, b) = (clip.to_string_lossy(), h264.to_string_lossy());
        rerun_without_hw_av1(
            "no_hw_av1_probe_and_decode",
            &[("DEJAVU_TEST_AV1_CLIP", &a), ("DEJAVU_TEST_H264_CLIP", &b)],
        );
        return;
    }
    let (hw, any) = (hardware_av1_decode(), av1_decode_any());
    println!("AV1 hardware decode: {hw}, AV1 decode any: {any}");
    assert!(!hw, "the hook left hardware AV1 decode on");
    assert_eq!(
        any,
        has_decoder(&MFVideoFormat_AV1),
        "the hook changed the MFT list"
    );
    assert!(any, "this PC has an AV1 decoder MFT");
    assert!(!av1_available(), "the hook left the AV1 encoder on");

    let clip = PathBuf::from(std::env::var_os("DEJAVU_TEST_AV1_CLIP").unwrap());
    let mut src = FrameSource::open(&clip, FrameSpec::default()).unwrap();
    println!("AV1 clip: hardware {}", src.hardware());
    assert!(
        !src.hardware(),
        "the AV1 clip decoded on the GPU under the hook"
    );
    assert_eq!(src.size(), AV1_CLIP);
    let frames = all_frames(&mut src);
    let expected = probe_video(&clip, 1000).unwrap().frames as usize;
    println!("{} AV1 frames in software (probe {expected})", frames.len());
    assert_eq!(frames.len(), expected);
    for f in &frames {
        assert_packed(f);
        let luma = mean(&f.y);
        assert!((luma - 126.0).abs() <= 6.0, "luma {luma}");
    }

    let h264 = PathBuf::from(std::env::var_os("DEJAVU_TEST_H264_CLIP").unwrap());
    let mut src = FrameSource::open(&h264, FrameSpec::default()).unwrap();
    println!("H.264 clip: hardware {}", src.hardware());
    assert!(!src.hardware(), "WARP gave a GPU decode");
    assert_eq!(all_frames(&mut src).len(), 30);
    println!("ran: probe and decode under the no-AV1 hook");
}
