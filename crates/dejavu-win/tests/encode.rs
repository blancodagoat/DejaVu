//! GPU sink writer. Run with
//! `cargo test -p dejavu-win --test encode -- --ignored --test-threads=1`.

use std::path::{Path, PathBuf};

use dejavu_core::capture_math::{Codec, frame_ticks, pick_codec};
use dejavu_win::com::ComGuard;
use dejavu_win::engine::device::GpuDevice;
use dejavu_win::engine::sink::Sink;
use dejavu_win::engine::{av1_available, av1_rejected};
use dejavu_win::mf::probe_video;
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
