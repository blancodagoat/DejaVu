//! `dejavu-probe game`: a stand-in for a real game, for measurements that need one on a
//! PC without games.
//!
//! A borderless, topmost window over the whole primary monitor, drawn at the monitor's
//! own resolution with a pixel shader whose picture moves every frame (scrolling bands,
//! a moving spot and fine per-pixel noise, so the encoder sees real motion, not one
//! repeated picture), plus a loop of shader work per pixel so the GPU is the bottleneck,
//! as in a demanding game. It presents without waiting for vertical blank (an uncapped
//! game) unless `--cap <fps>` is given.
//!
//! `game [--secs N] [--iters N] [--cap FPS] [--report FILE]`
//! - `--secs`: how long it runs (default 60, at most 3600); closing the window ends it too.
//! - `--iters`: shader loop count per pixel (default `GAME_ITERS`).
//! - `--cap`: sleep between frames so it presents at most `FPS` frames a second.
//! - `--report`: at the end, writes `frames <n> secs <s> fps <f>` (one line) to FILE.
//!
//! Prints `hwnd <n>` once the window is up, then `fps <f>` about once a second. No sound.

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetSystemMetrics,
    MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOWNOACTIVATE, SetProcessDPIAware, ShowWindow, TranslateMessage, WM_DESTROY, WM_QUIT,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Interface, PCSTR, s, w};

use dejavu_win::dll;

/// Shader loop count per pixel. At 1920x1080 on an RTX 5070 Ti this keeps the 3D engine
/// busy at a frame rate in the range a demanding game reaches (about 100-200 fps); the
/// `fps` lines show what a run actually drew.
const GAME_ITERS: u32 = 24;

struct Args {
    secs: u64,
    iters: u32,
    cap: Option<u32>,
    report: Option<std::path::PathBuf>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        secs: 60,
        iters: GAME_ITERS,
        cap: None,
        report: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        let num = |v: &String| {
            v.parse::<u64>()
                .map_err(|_| format!("{flag}: not a number: {v}"))
        };
        match flag.as_str() {
            "--secs" => a.secs = num(value()?)?.clamp(1, 3600),
            "--iters" => a.iters = num(value()?)?.clamp(1, 1 << 20) as u32,
            "--cap" => a.cap = Some(num(value()?)?.clamp(1, 1000) as u32),
            "--report" => a.report = Some(value()?.into()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

pub fn run(args: &[String]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("game: {e}\nusage: game [--secs N] [--iters N] [--cap FPS] [--report FILE]");
            return ExitCode::from(2);
        }
    };
    match game(&a) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("game: {e}");
            ExitCode::FAILURE
        }
    }
}

unsafe extern "system" fn game_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn shader(iters: u32) -> String {
    format!(
        r#"
cbuffer Frame : register(b0) {{ float t; float w; float h; float pad; }};
float4 vs(uint id : SV_VertexID) : SV_Position {{
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}}
float hash(float2 p) {{ return frac(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453); }}
float4 ps(float4 pos : SV_Position) : SV_Target {{
    float2 uv = pos.xy / float2(w, h);
    // The busy work: the GPU-bound part of the frame.
    float v = uv.x * 3.1 + uv.y * 1.7 + t;
    [loop] for (int i = 0; i < {iters}; i++) {{ v = sin(v * 1.7 + cos(v + i)); }}
    // The picture: bands that scroll, a spot that circles, noise that changes each frame.
    float bands = 0.5 + 0.5 * sin((uv.x + uv.y) * 40.0 - t * 6.0);
    float2 c = float2(0.5 + 0.3 * cos(t * 1.3), 0.5 + 0.3 * sin(t * 1.9));
    float spot = saturate(1.0 - length((uv - c) * float2(w / h, 1)) * 6.0);
    float n = hash(pos.xy + frac(t) * 1000.0) * 0.08;
    float3 col = float3(0.15 + 0.6 * bands, 0.25 + 0.3 * uv.y, 0.45 + 0.4 * uv.x) * 0.8
        + spot + n + v * 0.02;
    return float4(saturate(col), 1);
}}
"#
    )
}

fn game(a: &Args) -> windows::core::Result<()> {
    // The monitor's real pixels, not a DPI-scaled size.
    unsafe {
        let _ = SetProcessDPIAware();
    }
    let src = shader(a.iters);
    let compile = |entry: PCSTR, target: PCSTR| -> windows::core::Result<ID3DBlob> {
        let mut blob = None;
        unsafe {
            D3DCompile(
                src.as_ptr().cast(),
                src.len(),
                PCSTR::null(),
                None,
                None,
                entry,
                target,
                0,
                0,
                &mut blob,
                None,
            )?
        };
        blob.ok_or_else(windows::core::Error::empty)
    };
    let bytes = |b: &ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
    };

    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(game_proc),
        hInstance: instance.into(),
        lpszClassName: w!("DejaVuProbe.Game"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    // Topmost so it covers the monitor whoever has the foreground; a tool window so it
    // stays off the taskbar. Shown without activation: the test runs unattended.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("DejaVuProbe.Game"),
            w!("dejavu-probe game"),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };

    let (device, context) = dll::d3d11_create_device(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?;
    let factory: IDXGIFactory2 =
        unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()? };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width as u32,
        Height: height as u32,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        ..Default::default()
    };
    let chain = unsafe { factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)? };
    let back: ID3D11Texture2D = unsafe { chain.GetBuffer(0)? };
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&back, None, Some(&mut rtv))? };
    let vs_blob = compile(s!("vs"), s!("vs_5_0"))?;
    let ps_blob = compile(s!("ps"), s!("ps_5_0"))?;
    let (mut vs, mut ps) = (None, None);
    unsafe {
        device.CreateVertexShader(bytes(&vs_blob), None, Some(&mut vs))?;
        device.CreatePixelShader(bytes(&ps_blob), None, Some(&mut ps))?;
    }
    let cb_desc = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut cb: Option<ID3D11Buffer> = None;
    unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cb))? };
    let cb = cb.ok_or_else(windows::core::Error::empty)?;
    let viewport = D3D11_VIEWPORT {
        Width: width as f32,
        Height: height as f32,
        MaxDepth: 1.0,
        ..Default::default()
    };

    unsafe { _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    println!("hwnd {}", hwnd.0 as isize);
    let _ = std::io::stdout().flush();

    let start = Instant::now();
    let limit = Duration::from_secs(a.secs);
    let frame_budget = a.cap.map(|f| Duration::from_secs_f64(1.0 / f as f64));
    let (mut frames, mut last_frames, mut reported) = (0u64, 0u64, start);
    let mut next_frame = start;
    let mut msg = MSG::default();
    'run: while start.elapsed() < limit {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                break 'run;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let t = start.elapsed().as_secs_f32();
        let consts = [t, width as f32, height as f32, 0.0f32];
        unsafe {
            context.UpdateSubresource(&cb, 0, None, consts.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[rtv.clone()]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vs.as_ref(), None);
            context.PSSetShader(ps.as_ref(), None);
            context.PSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            context.Draw(3, 0);
            let _ = chain.Present(0, DXGI_PRESENT(0));
        }
        frames += 1;
        if let Some(budget) = frame_budget {
            next_frame += budget;
            let now = Instant::now();
            if next_frame > now {
                std::thread::sleep(next_frame - now);
            } else {
                next_frame = now;
            }
        }
        let now = Instant::now();
        let since = now.duration_since(reported);
        if since >= Duration::from_secs(1) {
            let fps = (frames - last_frames) as f64 / since.as_secs_f64();
            (last_frames, reported) = (frames, now);
            // The test may have stopped reading; a closed pipe is not an error here.
            let mut out = std::io::stdout();
            let _ = writeln!(out, "fps {fps:.1}").and_then(|()| out.flush());
        }
    }
    let secs = start.elapsed().as_secs_f64();
    if let Some(path) = &a.report {
        let line = format!(
            "frames {frames} secs {secs:.2} fps {:.1}\n",
            frames as f64 / secs
        );
        std::fs::write(path, line).map_err(|e| {
            windows::core::Error::new(windows::core::HRESULT(0x8000_4005u32 as i32), e.to_string())
        })?;
    }
    Ok(())
}
