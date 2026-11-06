//! Test helper for the gated integration tests: `dejavu-probe <command>`.

use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dejavu_core::config::Config;
use dejavu_core::log;
use dejavu_win::audio::{AudioLoopback, dump_audio_sessions};
use dejavu_win::buffer::ReplayBuffer;
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, Target};
use dejavu_win::{dll, mf, native, paths, testutil};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
};

fn main() -> ExitCode {
    dll::pin_system_dlls();
    let _com = ComGuard::mta();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("pin") => report(pin()),
        Some("probe") => probe(),
        Some("probefile") if args.len() > 2 => probe_file(Path::new(&args[2])),
        Some("soakrecord") => soak_record(),
        Some("spin3d") => report(spin3d()),
        Some("partloop") if args.len() > 3 => part_loop(Path::new(&args[2]), &args[3..]),
        Some("audiopid") if args.len() > 2 => match args[2].parse() {
            Ok(pid) => audio_pid(pid),
            Err(_) => {
                eprintln!("audiopid needs a numeric pid");
                ExitCode::from(2)
            }
        },
        other => {
            eprintln!("unknown command: {other:?}");
            ExitCode::from(2)
        }
    }
}

/// Pin, start MF, create a hardware device (0x820) on the pinned System32 d3d11.
fn pin() -> windows::core::Result<()> {
    mf::ensure_started()?;
    dll::d3d11_create_device(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)?;
    Ok(())
}

fn report(r: windows::core::Result<()>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("0x{:08X} {}", e.code().0 as u32, e.message());
            ExitCode::FAILURE
        }
    }
}

/// Engine on the primary monitor at 30 fps, quality 60, into a temp file for 2.5 s:
/// exit 0 when frames arrived.
fn probe() -> ExitCode {
    let path = std::env::temp_dir().join(format!("dejavu-probe-{}.mp4", std::process::id()));
    let target = Target::Monitor(native::primary_monitor());
    let frames = CaptureEngine::new(target, 30, 60, false, Arc::new(|e| eprintln!("{e}")))
        .and_then(|engine| {
            engine.start(&path)?;
            std::thread::sleep(Duration::from_millis(2500));
            Ok(engine.frames_in_segment())
        });
    let _ = std::fs::remove_file(&path);
    match frames {
        Ok(n) if n > 0 => ExitCode::SUCCESS,
        Ok(_) => {
            eprintln!("no frames");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// Prints `frames luma duration` (duration in 100 ns ticks) for a file.
fn probe_file(path: &Path) -> ExitCode {
    match mf::probe_video(path, u32::MAX) {
        Ok(p) => {
            println!("{} {:.1} {}", p.frames, p.luma, p.duration_100ns);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// Buffers 4 s segments into `paths::buffer_dir()` (the soak test points it elsewhere
/// with `DEJAVU_BUFFER_DIR`) until killed: the crash half of the soak test.
/// As 1.4's soak config: clips and the log go under `%TEMP%\DejaVu.Soak`, never the
/// user's folders; `DEJAVU_SOAK_ROOT` moves them, so concurrent soak cycles each get
/// their own log. Capture is pinned to `testutil::test_display`, the display the
/// soak test's Activity window moves on.
fn soak_record() -> ExitCode {
    let root = std::env::var_os("DEJAVU_SOAK_ROOT")
        .filter(|v| !v.is_empty())
        .map_or_else(|| std::env::temp_dir().join("DejaVu.Soak"), Into::into);
    let _ = std::fs::create_dir_all(&root);
    log::init(root.join("log.txt"));
    let mut config = Config::defaults(root.clone());
    if let Some(device) = testutil::test_display() {
        println!("      soakrecord: capturing {device}");
        config.capture_target = device;
    }
    let buffer = ReplayBuffer::new(
        Arc::new(RwLock::new(config)),
        paths::buffer_dir(),
        4,
        Arc::new(|m: String| log::write(&m)),
    );
    buffer.start();
    println!("      soakrecord: buffering until killed");
    loop {
        std::thread::park();
    }
}

/// Stitches `inputs` into `<clips>/partloop_<stamp>_emergency.mp4` over and over until
/// killed: the killed-mid-save half of the recovery test.
fn part_loop(clips: &Path, inputs: &[String]) -> ExitCode {
    let inputs: Vec<std::path::PathBuf> = inputs.iter().map(Into::into).collect();
    loop {
        let out = dejavu_core::naming::emergency_clip_path(
            clips,
            "partloop",
            chrono::Local::now().naive_local(),
            &|p| p.exists(),
        );
        if let Err(e) = dejavu_win::remux::concat(&inputs, &out) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
}

/// Field diagnosis: the session table, then 4 s via each audio path with its level:
/// include-tree of the pid, exclude-tree of the pid, and the plain default endpoint.
fn audio_pid(pid: u32) -> ExitCode {
    let level = |pid: u32, include: bool| -> f64 {
        let path = std::env::temp_dir().join("dejavu_audiopid.mp4");
        match AudioLoopback::try_start(&path, pid, include, true, false) {
            Some(capture) => {
                std::thread::sleep(Duration::from_secs(4));
                drop(capture);
            }
            None => return -1.0,
        }
        let level = mf::measure_audio_level(&path).unwrap_or(-1.0);
        let _ = std::fs::remove_file(&path);
        level
    };
    println!("{}", dump_audio_sessions());
    println!("include pid {pid}: {:.4}", level(pid, true));
    println!("exclude pid {pid}: {:.4}", level(pid, false));
    println!("endpoint (default device): {:.4}", level(0, false));
    ExitCode::SUCCESS
}

unsafe extern "system" fn spin_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, PostQuitMessage, WM_DESTROY};
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return windows::Win32::Foundation::LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// A 320x240 window, shown without activation, that draws a full-window pixel-shader
/// quad and presents with sync interval 0, so its own 3D engine use is well above the
/// idle gate's `GAME_GPU`: the "windowed game" of the idle test. Prints `hwnd <n>`,
/// then runs until the window is closed (at most 60 s). No sound.
fn spin3d() -> windows::core::Result<()> {
    use std::io::Write;
    use std::time::Instant;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
    use windows::Win32::Graphics::Direct3D11::{D3D11_VIEWPORT, ID3D11Texture2D};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        AdjustWindowRect, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DispatchMessageW,
        MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow,
        TranslateMessage, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::{Interface, PCSTR, s, w};

    const SHADER: &str = r#"
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    float v = pos.x * 0.01 + pos.y * 0.013;
    [loop] for (int i = 0; i < 48; i++) { v = sin(v * 1.7 + cos(v + i)); }
    return float4(v * 0.5 + 0.5, 0.2, 0.4, 1);
}
"#;
    let compile = |entry: PCSTR, target: PCSTR| -> windows::core::Result<ID3DBlob> {
        let mut blob = None;
        unsafe {
            D3DCompile(
                SHADER.as_ptr().cast(),
                SHADER.len(),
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
        lpfnWndProc: Some(spin_proc),
        hInstance: instance.into(),
        lpszClassName: w!("DejaVuProbe.Spin3d"),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 320,
        bottom: 240,
    };
    unsafe { AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, false)? };
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("DejaVuProbe.Spin3d"),
            w!("spin3d"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            r.right - r.left,
            r.bottom - r.top,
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
        Width: 320,
        Height: 240,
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
    let viewport = D3D11_VIEWPORT {
        Width: 320.0,
        Height: 240.0,
        MaxDepth: 1.0,
        ..Default::default()
    };

    unsafe { _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    println!("hwnd {}", hwnd.0 as isize);
    let _ = std::io::stdout().flush();
    let start = Instant::now();
    let mut msg = MSG::default();
    while start.elapsed() < Duration::from_secs(60) {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return Ok(());
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe {
            context.OMSetRenderTargets(Some(&[rtv.clone()]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vs.as_ref(), None);
            context.PSSetShader(ps.as_ref(), None);
            context.Draw(3, 0);
            let _ = chain.Present(0, DXGI_PRESENT(0));
        }
    }
    Ok(())
}
