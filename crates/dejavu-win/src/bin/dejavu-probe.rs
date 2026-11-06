//! Test helper for the gated integration tests: `dejavu-probe <command>`.

use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dejavu_core::config::Config;
use dejavu_core::job_proto::Event;
use dejavu_core::log;
use dejavu_win::audio::{AudioLoopback, dump_audio_sessions};
use dejavu_win::buffer::ReplayBuffer;
use dejavu_win::com::ComGuard;
use dejavu_win::engine::{CaptureEngine, Target};
use dejavu_win::{dll, mf, native, paths, testutil, worker};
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
        Some("vmaf") => vmaf_cmd(&args[2..]),
        Some("shrinkstat") if args.len() > 2 => stat_cmd(StatKind::Shrink, &args[2..]),
        Some("exportstat") if args.len() > 2 => stat_cmd(StatKind::Export, &args[2..]),
        Some("sinkrec") if args.len() > 7 => sink_record(&args[2..8]),
        Some("worker") => std::process::exit({
            if std::env::var_os(FOREGROUND_ENV).is_some() {
                worker::set_background_mode(false);
            }
            worker::serve(std::io::BufReader::new(std::io::stdin()), std::io::stdout())
        }),
        Some("parent") if args.len() > 4 => parent(&args[2], &args[3], &args[4]),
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

/// `parent <exe> <src> <part>`: spawns a shrink worker (`<exe> worker`), prints its
/// pid, then exits without dropping the handle, so only kill-on-close can end it.
fn parent(exe: &str, src: &str, part: &str) -> ExitCode {
    let req = dejavu_core::job_proto::Request::Shrink {
        src: src.into(),
        part: part.into(),
        threads: 2,
        min_free_bytes: 0,
    };
    match worker::WorkerHandle::spawn(
        Path::new(exe),
        &["worker"],
        worker::Priority::Idle,
        &req,
        Box::new(|_| {}),
    ) {
        Ok(w) => {
            use std::io::Write;
            println!("worker pid {}", w.pid());
            let _ = std::io::stdout().flush();
            std::process::exit(0)
        }
        Err(e) => {
            eprintln!("parent: {e}");
            ExitCode::FAILURE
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

/// `vmaf <ref.y4m | ref.yuv WxH> <dist.y4m | dist.yuv> [--first N] [--count M]`: the VMAF port
/// on 8-bit 4:2:0 inputs (Y4M, or raw I420 with the size given once for both). Prints one line
/// per frame (`frame <n> vmaf <v> adm2 <v> motion2 <v> vif <v0> <v1> <v2> <v3>`), then
/// `mean <v>`, `frames <n>` and `ms_per_frame <v>`. A dev tool for the gated `vmaf` test; the
/// app never runs it.
fn vmaf_cmd(args: &[String]) -> ExitCode {
    match vmaf_run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vmaf: {e}");
            ExitCode::from(2)
        }
    }
}

fn vmaf_run(args: &[String]) -> Result<(), String> {
    use dejavu_core::vmaf::{Scorer, mean};
    let (mut first, mut count) = (0u64, u64::MAX);
    let mut pos = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut num = |name: &str| -> Result<u64, String> {
            it.next()
                .and_then(|v| v.parse().ok())
                .ok_or(format!("{name} needs a number"))
        };
        match a.as_str() {
            "--first" => first = num("--first")?,
            "--count" => count = num("--count")?,
            _ => pos.push(a.as_str()),
        }
    }
    let size = |s: &str| -> Option<(u32, u32)> {
        let (w, h) = s.split_once(['x', 'X'])?;
        Some((w.parse().ok()?, h.parse().ok()?))
    };
    let (ref_path, raw_size, dist_path) = match pos.as_slice() {
        [r, d] => (*r, None, *d),
        [r, s, d] => (*r, Some(size(s).ok_or(format!("bad size {s}"))?), *d),
        _ => return Err("usage: vmaf <ref.y4m | ref.yuv WxH> <dist> [--first N --count M]".into()),
    };
    let mut r = Frames::open(Path::new(ref_path), raw_size)?;
    let mut d = Frames::open(Path::new(dist_path), raw_size)?;
    if (r.w, r.h) != (d.w, d.h) {
        return Err(format!("sizes differ: {}x{} vs {}x{}", r.w, r.h, d.w, d.h));
    }
    let (w, h) = (r.w, r.h);
    let (mut ry, mut dy) = (Vec::new(), Vec::new());
    for _ in 0..first {
        if !r.next(&mut ry)? || !d.next(&mut dy)? {
            return Err("fewer frames than --first".into());
        }
    }
    fn luma(data: &[u8], w: u32, h: u32) -> dejavu_core::vmaf::Plane<'_> {
        dejavu_core::vmaf::Plane {
            data,
            width: w,
            height: h,
            stride: w,
        }
    }
    let mut scorer = Scorer::new(w, h);
    let mut scores = Vec::new();
    let print = |n: u64, s: &dejavu_core::vmaf::Scored| {
        let f = &s.features;
        println!(
            "frame {n} vmaf {:.6} adm2 {:.6} motion2 {:.6} vif {:.6} {:.6} {:.6} {:.6}",
            s.vmaf, f.adm2, f.motion2, f.vif[0], f.vif[1], f.vif[2], f.vif[3]
        );
    };
    let start = std::time::Instant::now();
    let mut n = 0u64;
    while n < count && r.next(&mut ry)? && d.next(&mut dy)? {
        if let Some(s) = scorer.push_scored(&luma(&ry, w, h), &luma(&dy, w, h)) {
            print(first + n - 1, &s);
            scores.push(s.vmaf);
        }
        n += 1;
    }
    if let Some(s) = scorer.finish_scored() {
        print(first + n - 1, &s);
        scores.push(s.vmaf);
    }
    let ms = start.elapsed().as_secs_f64() * 1e3 / n.max(1) as f64;
    println!("mean {:.6}", mean(&scores));
    println!("frames {n}");
    println!("ms_per_frame {ms:.1}");
    Ok(())
}

/// 8-bit 4:2:0 frames from a Y4M file or a raw I420 file; only luma is kept.
struct Frames {
    file: std::io::BufReader<std::fs::File>,
    w: u32,
    h: u32,
    y4m: bool,
    chroma: usize,
}

impl Frames {
    fn open(path: &Path, raw_size: Option<(u32, u32)>) -> Result<Frames, String> {
        use std::io::BufRead;
        let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut file = std::io::BufReader::with_capacity(1 << 22, f);
        let is_y4m = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("y4m"));
        let (w, h) = if is_y4m {
            let mut line = String::new();
            file.read_line(&mut line).map_err(|e| e.to_string())?;
            let mut parts = line.trim_end().split(' ');
            if parts.next() != Some("YUV4MPEG2") {
                return Err(format!("{}: not a Y4M file", path.display()));
            }
            let (mut w, mut h) = (0, 0);
            for p in parts {
                match p.split_at_checked(1) {
                    Some(("W", v)) => w = v.parse().unwrap_or(0),
                    Some(("H", v)) => h = v.parse().unwrap_or(0),
                    Some(("C", v)) if !v.starts_with("420") || v.starts_with("420p") => {
                        return Err(format!(
                            "{}: colour space C{v} is not 8-bit 4:2:0",
                            path.display()
                        ));
                    }
                    _ => {}
                }
            }
            (w, h)
        } else {
            raw_size.ok_or(format!("{}: a raw file needs WxH", path.display()))?
        };
        if w == 0 || h == 0 {
            return Err(format!("{}: no frame size", path.display()));
        }
        let chroma = 2 * (w.div_ceil(2) as usize) * (h.div_ceil(2) as usize);
        Ok(Frames {
            file,
            w,
            h,
            y4m: is_y4m,
            chroma,
        })
    }

    /// Reads the next frame's luma into `y`. `false` at the end of the file.
    fn next(&mut self, y: &mut Vec<u8>) -> Result<bool, String> {
        use std::io::{BufRead, Read};
        if self.y4m {
            let mut line = Vec::new();
            let n = self
                .file
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(false);
            }
            if !line.starts_with(b"FRAME") {
                return Err("bad Y4M frame header".into());
            }
        }
        y.resize((self.w * self.h) as usize, 0);
        match self.file.read_exact(y) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(e) => return Err(e.to_string()),
        }
        std::io::copy(
            &mut (&mut self.file).take(self.chroma as u64),
            &mut std::io::sink(),
        )
        .map_err(|e| e.to_string())?;
        Ok(true)
    }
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

// ---------------------------------------------------------------------------------------
// Stage 3 measurements: shrinkstat, exportstat, sinkrec
// ---------------------------------------------------------------------------------------

/// Set by `shrinkstat --foreground` for its `worker` children: no background mode.
const FOREGROUND_ENV: &str = "DEJAVU_PROBE_FOREGROUND_WORKER";

/// `shrinkstat` copies each passing output into this folder (for a cross-check with
/// libvmaf) before deleting it.
const KEEP_ENV: &str = "DEJAVU_PROBE_KEEP";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatKind {
    Shrink,
    Export,
}

/// One measured shrink: a CSV row of `shrinkstat`.
#[derive(Debug, Clone, PartialEq)]
struct ShrinkRow {
    name: String,
    codec: String,
    width: u32,
    height: u32,
    fps: f64,
    seconds: f64,
    mbps: f64,
    /// The CRF that passed; `None` when the clip was rejected or the job failed.
    crf: Option<u8>,
    /// Encodes that ran, both ladder rungs counted.
    passes: u32,
    out_bytes: Option<u64>,
    smaller_pct: Option<f64>,
    vmaf_min: Option<f64>,
    vmaf_mean: Option<f64>,
    encode_s: f64,
    verify_s: f64,
    /// Empty after a pass, else `rejected: <reason>` or `failed: <reason>`.
    note: String,
}

const SHRINK_HEADER: &str = "name,codec,resolution,fps,seconds,source_mbps,crf,out_bytes,\
pct_smaller,vmaf_min_window,vmaf_mean,encode_s,verify_s,passes,note";

/// One measured export: a CSV row of `exportstat`.
#[derive(Debug, Clone, PartialEq)]
struct ExportRow {
    name: String,
    seconds: f64,
    mbps: f64,
    out_bytes: Option<u64>,
    /// `WxH@fps`, empty when the export failed.
    rung: String,
    attempts: u32,
    vmaf_mean: Option<f64>,
    export_s: f64,
    note: String,
}

const EXPORT_HEADER: &str =
    "name,seconds,source_mbps,out_bytes,fits,rung,attempts,vmaf_mean,export_s,note";

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A CSV line's fields; `"..."` fields may hold commas and doubled quotes.
fn split_csv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut chars) = (false, line.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|v| v.to_string()).unwrap_or_default()
}

fn opt_f(v: Option<f64>, digits: usize) -> String {
    v.map(|v| format!("{v:.digits$}")).unwrap_or_default()
}

impl ShrinkRow {
    fn to_csv(&self) -> String {
        let crf = match (self.crf, self.note.starts_with("failed")) {
            (Some(c), _) => c.to_string(),
            (None, true) => "failed".into(),
            (None, false) => "rejected".into(),
        };
        format!(
            "{},{},{}x{},{:.2},{:.2},{:.2},{crf},{},{},{},{},{:.1},{:.1},{},{}",
            quote(&self.name),
            self.codec,
            self.width,
            self.height,
            self.fps,
            self.seconds,
            self.mbps,
            opt(self.out_bytes),
            opt_f(self.smaller_pct, 1),
            opt_f(self.vmaf_min, 2),
            opt_f(self.vmaf_mean, 2),
            self.encode_s,
            self.verify_s,
            self.passes,
            quote(&self.note),
        )
    }

    fn from_csv(line: &str) -> Option<ShrinkRow> {
        let f = split_csv(line);
        if f.len() != 15 || f[0] == "name" {
            return None;
        }
        let (w, h) = f[2].split_once('x')?;
        let num = |s: &str| s.parse::<f64>().ok();
        Some(ShrinkRow {
            name: f[0].clone(),
            codec: f[1].clone(),
            width: w.parse().ok()?,
            height: h.parse().ok()?,
            fps: num(&f[3])?,
            seconds: num(&f[4])?,
            mbps: num(&f[5])?,
            crf: f[6].parse().ok(),
            out_bytes: f[7].parse().ok(),
            smaller_pct: num(&f[8]),
            vmaf_min: num(&f[9]),
            vmaf_mean: num(&f[10]),
            encode_s: num(&f[11])?,
            verify_s: num(&f[12])?,
            passes: f[13].parse().ok()?,
            note: f[14].clone(),
        })
    }

    fn failed(&self) -> bool {
        self.note.starts_with("failed")
    }

    fn rejected(&self) -> bool {
        self.crf.is_none() && !self.failed()
    }
}

impl ExportRow {
    fn fits(&self) -> bool {
        self.out_bytes
            .is_some_and(|b| b <= dejavu_core::size_policy::DISCORD_LIMIT_BYTES)
    }

    fn to_csv(&self) -> String {
        format!(
            "{},{:.2},{:.2},{},{},{},{},{},{:.1},{}",
            quote(&self.name),
            self.seconds,
            self.mbps,
            opt(self.out_bytes),
            if self.fits() { "yes" } else { "no" },
            self.rung,
            self.attempts,
            opt_f(self.vmaf_mean, 2),
            self.export_s,
            quote(&self.note),
        )
    }

    fn from_csv(line: &str) -> Option<ExportRow> {
        let f = split_csv(line);
        if f.len() != 10 || f[0] == "name" {
            return None;
        }
        Some(ExportRow {
            name: f[0].clone(),
            seconds: f[1].parse().ok()?,
            mbps: f[2].parse().ok()?,
            out_bytes: f[3].parse().ok(),
            rung: f[5].clone(),
            attempts: f[6].parse().ok()?,
            vmaf_mean: f[7].parse().ok(),
            export_s: f[8].parse().ok()?,
            note: f[9].clone(),
        })
    }
}

/// The quality bucket a source's bitrate falls in.
fn mbps_bucket(mbps: f64) -> &'static str {
    match mbps {
        m if m < 10.0 => "under 10 Mbps",
        m if m < 25.0 => "10-25 Mbps",
        m if m < 50.0 => "25-50 Mbps",
        _ => "50+ Mbps",
    }
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// The summary of one (source codec, Mbps bucket) group.
#[derive(Debug, Clone, PartialEq)]
struct ShrinkGroup {
    codec: String,
    bucket: &'static str,
    clips: usize,
    mbps_median: f64,
    /// Over the clips that passed.
    smaller_median: Option<f64>,
    smaller_range: Option<(f64, f64)>,
    vmaf_min_median: Option<f64>,
    /// Share of the clips that ran (not failed) that needed the second encode at CRF 26.
    needed_second: f64,
    /// Share of the clips that ran that were rejected outright.
    rejected: f64,
    failed: usize,
    /// Encode plus verify seconds per clip second, every pass counted.
    times_real: f64,
}

fn summarize_shrinks(rows: &[ShrinkRow]) -> Vec<ShrinkGroup> {
    let mut keys: Vec<(String, &'static str)> = rows
        .iter()
        .map(|r| (r.codec.clone(), mbps_bucket(r.mbps)))
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|(codec, bucket)| {
            let g: Vec<&ShrinkRow> = rows
                .iter()
                .filter(|r| r.codec == codec && mbps_bucket(r.mbps) == bucket)
                .collect();
            let ran: Vec<&&ShrinkRow> = g.iter().filter(|r| !r.failed()).collect();
            let share = |n: usize| {
                if ran.is_empty() {
                    0.0
                } else {
                    n as f64 / ran.len() as f64
                }
            };
            let smaller: Vec<f64> = g.iter().filter_map(|r| r.smaller_pct).collect();
            let range = smaller
                .iter()
                .fold(None, |acc: Option<(f64, f64)>, &v| match acc {
                    None => Some((v, v)),
                    Some((lo, hi)) => Some((lo.min(v), hi.max(v))),
                });
            let secs: f64 = ran.iter().map(|r| r.seconds).sum();
            let work: f64 = ran.iter().map(|r| r.encode_s + r.verify_s).sum();
            ShrinkGroup {
                bucket,
                clips: g.len(),
                mbps_median: median(g.iter().map(|r| r.mbps).collect()).unwrap_or(0.0),
                smaller_median: median(smaller),
                smaller_range: range,
                vmaf_min_median: median(g.iter().filter_map(|r| r.vmaf_min).collect()),
                needed_second: share(ran.iter().filter(|r| r.passes >= 2).count()),
                rejected: share(ran.iter().filter(|r| r.rejected()).count()),
                failed: g.len() - ran.len(),
                times_real: if secs > 0.0 { work / secs } else { 0.0 },
                codec,
            }
        })
        .collect()
}

fn shrink_summary_lines(rows: &[ShrinkRow]) -> Vec<String> {
    let mut out = vec![
        "# summary: codec | bucket | clips | median Mbps | % smaller median | range | \
VMAF min window median | needed CRF 26 | rejected | failed | encode+verify x real time"
            .to_owned(),
    ];
    for g in summarize_shrinks(rows) {
        out.push(format!(
            "# {} | {} | {} | {:.1} | {} | {} | {} | {:.0}% | {:.0}% | {} | {:.2}",
            g.codec,
            g.bucket,
            g.clips,
            g.mbps_median,
            opt_f(g.smaller_median, 1),
            g.smaller_range
                .map(|(lo, hi)| format!("{lo:.1}-{hi:.1}"))
                .unwrap_or_default(),
            opt_f(g.vmaf_min_median, 2),
            g.needed_second * 100.0,
            g.rejected * 100.0,
            g.failed,
            g.times_real,
        ));
    }
    out
}

fn export_summary_lines(rows: &[ExportRow]) -> Vec<String> {
    let done: Vec<&ExportRow> = rows.iter().filter(|r| r.out_bytes.is_some()).collect();
    let max = done.iter().filter_map(|r| r.out_bytes).max();
    vec![format!(
        "# summary: {} exports, {} made, {} fit under {} bytes, largest {}, attempts {}, \
VMAF mean median {}, export s per clip s {:.2}",
        rows.len(),
        done.len(),
        done.iter().filter(|r| r.fits()).count(),
        dejavu_core::size_policy::DISCORD_LIMIT_BYTES,
        opt(max),
        done.iter()
            .map(|r| r.attempts.to_string())
            .collect::<Vec<_>>()
            .join("/"),
        opt_f(median(done.iter().filter_map(|r| r.vmaf_mean).collect()), 2),
        {
            let secs: f64 = done.iter().map(|r| r.seconds).sum();
            let work: f64 = done.iter().map(|r| r.export_s).sum();
            if secs > 0.0 { work / secs } else { 0.0 }
        }
    )]
}

/// What a source clip is, for both rows.
struct Source {
    name: String,
    codec: String,
    width: u32,
    height: u32,
    fps: f64,
    seconds: f64,
    bytes: u64,
}

impl Source {
    fn mbps(&self) -> f64 {
        if self.seconds > 0.0 {
            self.bytes as f64 * 8.0 / self.seconds / 1e6
        } else {
            0.0
        }
    }
}

/// A shrink's row from its events, each stamped with the seconds since the spawn.
/// Encode time runs from the start (or a rejected pass) to the first verify progress;
/// verify time from there to the pass's end.
fn shrink_row(src: &Source, events: &[(f64, Event)]) -> ShrinkRow {
    use dejavu_core::job_proto::Phase;
    use dejavu_core::size_policy::SHRINK_CRF_LADDER;
    let (mut encode, mut verify) = (0.0, 0.0);
    let (mut verifying, mut since) = (false, 0.0);
    let mut row = ShrinkRow {
        name: src.name.clone(),
        codec: src.codec.clone(),
        width: src.width,
        height: src.height,
        fps: src.fps,
        seconds: src.seconds,
        mbps: src.mbps(),
        crf: None,
        passes: 0,
        out_bytes: None,
        smaller_pct: None,
        vmaf_min: None,
        vmaf_mean: None,
        encode_s: 0.0,
        verify_s: 0.0,
        note: "failed: no final event".into(),
    };
    let close = |verifying: bool, since: f64, t: f64, e: &mut f64, v: &mut f64| {
        if verifying {
            *v += t - since;
        } else {
            *e += t - since;
        }
    };
    for (t, ev) in events {
        let t = *t;
        match ev {
            Event::Started { .. } => since = t,
            Event::Progress {
                phase: Phase::Verify,
                ..
            } if !verifying => {
                close(false, since, t, &mut encode, &mut verify);
                (verifying, since) = (true, t);
            }
            Event::Progress {
                phase: Phase::Encode,
                ..
            } if verifying => {
                close(true, since, t, &mut encode, &mut verify);
                (verifying, since) = (false, t);
            }
            Event::Log { msg } if verifying && msg.contains(": rejected: ") => {
                close(true, since, t, &mut encode, &mut verify);
                (verifying, since) = (false, t);
            }
            ev if ev.is_final() => {
                close(verifying, since, t, &mut encode, &mut verify);
                match ev {
                    Event::Shrunk { verdict, crf } => {
                        row.crf = Some(*crf);
                        row.passes = SHRINK_CRF_LADDER
                            .iter()
                            .position(|c| c == crf)
                            .map_or(1, |i| i as u32 + 1);
                        row.out_bytes = Some(verdict.out_bytes);
                        row.smaller_pct = (src.bytes > 0)
                            .then(|| 100.0 * (1.0 - verdict.out_bytes as f64 / src.bytes as f64));
                        row.vmaf_min = Some(verdict.vmaf_min);
                        row.vmaf_mean = Some(verdict.vmaf_mean);
                        row.note = String::new();
                    }
                    Event::Rejected { reason, crf_tried } => {
                        row.passes = crf_tried.len() as u32;
                        row.note = format!("rejected: {reason}");
                    }
                    Event::Failed { reason } => row.note = format!("failed: {reason}"),
                    _ => row.note = "failed: not a shrink event".into(),
                }
                break;
            }
            _ => {}
        }
    }
    row.encode_s = encode;
    row.verify_s = verify;
    row
}

fn export_row(src: &Source, events: &[(f64, Event)]) -> ExportRow {
    let start = events
        .iter()
        .find(|(_, e)| matches!(e, Event::Started { .. }))
        .map_or(0.0, |(t, _)| *t);
    let mut row = ExportRow {
        name: src.name.clone(),
        seconds: src.seconds,
        mbps: src.mbps(),
        out_bytes: None,
        rung: String::new(),
        attempts: 0,
        vmaf_mean: None,
        export_s: 0.0,
        note: "failed: no final event".into(),
    };
    if let Some((t, ev)) = events.iter().find(|(_, e)| e.is_final()) {
        row.export_s = t - start;
        match ev {
            Event::Exported {
                out,
                bytes,
                width,
                height,
                fps,
                vmaf_mean,
                attempts,
            } => {
                // The bytes on disk are what Discord sees.
                row.out_bytes = Some(std::fs::metadata(out).map_or(*bytes, |m| m.len()));
                row.rung = format!("{width}x{height}@{fps}");
                row.attempts = *attempts;
                row.vmaf_mean = *vmaf_mean;
                row.note = String::new();
            }
            Event::Failed { reason } => row.note = format!("failed: {reason}"),
            _ => row.note = "failed: not an export event".into(),
        }
    }
    row
}

/// Runs one worker job from this exe (`dejavu-probe worker`, the real `worker::serve`)
/// and returns its events stamped with seconds since the spawn, up to the final one.
fn run_job(req: &dejavu_core::job_proto::Request, priority: worker::Priority) -> Vec<(f64, Event)> {
    let t0 = std::time::Instant::now();
    let exe = std::env::current_exe().unwrap_or_else(|_| "dejavu-probe.exe".into());
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = match worker::WorkerHandle::spawn(
        &exe,
        &["worker"],
        priority,
        req,
        Box::new(move |e| {
            let _ = tx.send((t0.elapsed().as_secs_f64(), e));
        }),
    ) {
        Ok(h) => h,
        Err(reason) => return vec![(0.0, Event::Failed { reason })],
    };
    let mut events = Vec::new();
    while let Ok((t, e)) = rx.recv() {
        let done = e.is_final();
        if let Event::Log { msg } = &e {
            eprintln!("  worker: {msg}");
        }
        events.push((t, e));
        if done {
            break;
        }
    }
    let _ = handle.wait(Duration::from_secs(5));
    handle.kill();
    events
}

/// The `.mp4` files directly in `dir`, sorted by name.
fn clips_in(dir: &Path) -> Result<Vec<std::path::PathBuf>, String> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4"))
                && !p
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".part.mp4")
        })
        .collect();
    v.sort();
    Ok(v)
}

fn source_of(name: &str, copy: &Path) -> Result<Source, String> {
    use dejavu_core::mp4::{Detail, read_info_path};
    use dejavu_core::size_policy::SourceCodec;
    let info = read_info_path(copy, Detail::Summary).map_err(|e| e.to_string())?;
    let codec = match SourceCodec::from_fourcc(info.codec) {
        SourceCodec::H264 => "h264".to_owned(),
        SourceCodec::Av1 => "av1".to_owned(),
        SourceCodec::Other => String::from_utf8_lossy(&info.codec).into_owned(),
    };
    Ok(Source {
        name: name.to_owned(),
        codec,
        width: info.width,
        height: info.height,
        fps: f64::from(info.fps_milli) / 1000.0,
        seconds: info.duration_100ns as f64 / 1e7,
        bytes: std::fs::metadata(copy).map_err(|e| e.to_string())?.len(),
    })
}

/// `shrinkstat <dir>` / `exportstat <dir>`: copies each clip of `<dir>` to a temp folder
/// (never touching `<dir>`), runs the real worker job on the copy and prints one CSV row
/// per clip, then `# ` summary lines. `shrinkstat --summary <out.csv>...` (and the same
/// for `exportstat`) re-summarizes saved outputs, so runs made one clip at a time add up.
/// `shrinkstat --foreground <dir>` runs the workers without background mode (idle priority
/// still), to measure what that mode costs.
fn stat_cmd(kind: StatKind, args: &[String]) -> ExitCode {
    use std::io::Write;
    if args[0] == "--summary" {
        let mut text = String::new();
        for f in &args[1..] {
            match std::fs::read_to_string(f) {
                Ok(t) => text.push_str(&t),
                Err(e) => {
                    eprintln!("{f}: {e}");
                    return ExitCode::from(2);
                }
            }
        }
        let lines = text.lines().filter(|l| !l.starts_with('#'));
        match kind {
            StatKind::Shrink => {
                let rows: Vec<_> = lines.filter_map(ShrinkRow::from_csv).collect();
                shrink_summary_lines(&rows)
                    .iter()
                    .for_each(|l| println!("{l}"));
            }
            StatKind::Export => {
                let rows: Vec<_> = lines.filter_map(ExportRow::from_csv).collect();
                export_summary_lines(&rows)
                    .iter()
                    .for_each(|l| println!("{l}"));
            }
        }
        return ExitCode::SUCCESS;
    }
    let (foreground, args) = match args {
        [flag, rest @ ..] if flag == "--foreground" && !rest.is_empty() => (true, rest),
        _ => (false, args),
    };
    if foreground {
        // SAFETY: set before any worker or other thread of this process starts.
        unsafe { std::env::set_var(FOREGROUND_ENV, "1") };
    }
    let clips = match clips_in(Path::new(&args[0])) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let tmp = std::env::temp_dir().join(format!("dejavu-stat-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&tmp) {
        eprintln!("{}: {e}", tmp.display());
        return ExitCode::FAILURE;
    }
    let threads = dejavu_core::size_policy::encode_threads(
        std::thread::available_parallelism().map_or(4, |n| n.get() as u32),
    );
    println!(
        "{}",
        match kind {
            StatKind::Shrink => SHRINK_HEADER,
            StatKind::Export => EXPORT_HEADER,
        }
    );
    let (mut shrinks, mut exports) = (Vec::new(), Vec::new());
    for clip in clips {
        let name = clip
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let copy = tmp.join(&name);
        eprintln!("{name}: copying");
        if let Err(e) = std::fs::copy(&clip, &copy) {
            eprintln!("{name}: copy failed: {e}");
            continue;
        }
        match source_of(&name, &copy) {
            Err(e) => eprintln!("{name}: not a readable MP4: {e}"),
            Ok(src) => match kind {
                StatKind::Shrink => {
                    let part = tmp.join(format!("{name}.part.mp4"));
                    let req = dejavu_core::job_proto::Request::Shrink {
                        src: copy.clone(),
                        part: part.clone(),
                        threads,
                        min_free_bytes: 0,
                    };
                    let row = shrink_row(&src, &run_job(&req, worker::Priority::Idle));
                    println!("{}", row.to_csv());
                    if let Some(keep) = std::env::var_os(KEEP_ENV) {
                        let _ = std::fs::copy(
                            &part,
                            Path::new(&keep).join(format!("{name}.shrunk.mp4")),
                        );
                    }
                    let _ = std::fs::remove_file(&part);
                    shrinks.push(row);
                }
                StatKind::Export => {
                    let (out, part) = dejavu_win::export::paths_for(&copy);
                    let req = dejavu_core::job_proto::Request::Export {
                        src: copy.clone(),
                        part: part.clone(),
                        threads,
                    };
                    let events = run_job(&req, worker::Priority::BelowNormal);
                    let row = export_row(&src, &events);
                    println!("{}", row.to_csv());
                    for (_, e) in &events {
                        if let Event::Exported { out, .. } = e {
                            let _ = std::fs::remove_file(out);
                        }
                    }
                    let _ = std::fs::remove_file(&part);
                    let _ = std::fs::remove_file(&out);
                    exports.push(row);
                }
            },
        }
        let _ = std::io::stdout().flush();
        let _ = std::fs::remove_file(&copy);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let summary = match kind {
        StatKind::Shrink => shrink_summary_lines(&shrinks),
        StatKind::Export => export_summary_lines(&exports),
    };
    summary.iter().for_each(|l| println!("{l}"));
    ExitCode::SUCCESS
}

/// `sinkrec <w> <h> <fps> <quality 1-100> <h264|av1> <out.mp4>`: raw BGRA frames from
/// stdin through the real recording `Sink` (as the engine writes a segment, every frame
/// landing), then remuxed to `<out.mp4>` as a save does. A measurement tool.
fn sink_record(a: &[String]) -> ExitCode {
    match sink_record_run(a) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sinkrec: {e}");
            ExitCode::FAILURE
        }
    }
}

fn sink_record_run(a: &[String]) -> Result<(), String> {
    use dejavu_core::capture_math::{Codec, frame_ticks};
    use dejavu_win::engine::device::GpuDevice;
    use dejavu_win::engine::sink::Sink;
    use std::io::Read;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let num = |s: &str| s.parse::<u32>().map_err(|_| format!("bad number {s}"));
    let (w, h, fps, q) = (num(&a[0])?, num(&a[1])?, num(&a[2])?, num(&a[3])?);
    let codec = match a[4].as_str() {
        "av1" => Codec::Av1,
        "h264" => Codec::H264,
        c => return Err(format!("codec {c}: h264 or av1")),
    };
    let out = Path::new(&a[5]);
    let seg = out.with_extension("seg.mp4");
    let gpu = GpuDevice::create()?;
    let mut sink = Sink::new(&gpu, w, h, fps, q, codec)?;
    sink.create_writer(&seg)?;
    eprintln!(
        "codec={:?} quality_mode={}",
        sink.codec(),
        sink.quality_mode_active()
    );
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
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: a plain texture description on this device; `tex` receives the result.
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .map_err(|e| e.to_string())?;
    let tex = tex.ok_or("no texture")?;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut stdin = std::io::stdin().lock();
    let tick = frame_ticks(fps);
    let (mut now, mut read) = (0i64, 0u64);
    while stdin.read_exact(&mut buf).is_ok() {
        read += 1;
        // SAFETY: `buf` holds one full `w * h` BGRA frame with a `w * 4` row pitch.
        unsafe {
            gpu.context
                .UpdateSubresource(&tex, 0, None, buf.as_ptr().cast(), w * 4, 0);
        }
        // The sink drops a frame when its sample pool is full (the capture loop accepts
        // that); here every frame must land, so retry on the next tick.
        loop {
            let before = sink.frames_in_segment();
            sink.write_frame(&tex, now)
                .map_err(|(stage, e)| format!("{stage}: {e}"))?;
            now += tick;
            if sink.frames_in_segment() > before {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let written = sink.frames_in_segment();
    if let Some(wr) = sink.take_writer() {
        Sink::finalize(wr);
    }
    dejavu_win::remux::concat(std::slice::from_ref(&seg), out)?;
    let _ = std::fs::remove_file(&seg);
    let bytes = std::fs::metadata(out).map_err(|e| e.to_string())?.len();
    let secs = f64::from(written) / f64::from(fps);
    println!(
        "frames_in={read} written={written} bytes={bytes} mbps={:.2}",
        bytes as f64 * 8.0 / secs.max(1e-9) / 1e6
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dejavu_core::job_proto::{Phase, VerdictWire};

    fn src() -> Source {
        Source {
            name: "game, one_2026-11-06_120000.mp4".into(),
            codec: "av1".into(),
            width: 1920,
            height: 1080,
            fps: 60.0,
            seconds: 60.0,
            bytes: 300_000_000,
        }
    }

    fn progress(phase: Phase) -> Event {
        Event::Progress {
            phase,
            done: 1,
            total: 2,
        }
    }

    fn started() -> Event {
        Event::Started {
            pid: 1,
            svt: "v".into(),
        }
    }

    #[test]
    fn second_pass_counts_both_encodes_and_verifies() {
        let ev = vec![
            (1.0, started()),
            (2.0, progress(Phase::Encode)),
            (11.0, progress(Phase::Verify)),
            (
                15.0,
                Event::Log {
                    msg: "crf 32: rejected: quality 93.1 < 95".into(),
                },
            ),
            (16.0, progress(Phase::Encode)),
            (30.0, progress(Phase::Verify)),
            (
                35.0,
                Event::Shrunk {
                    verdict: VerdictWire {
                        out_bytes: 180_000_000,
                        vmaf_min: 95.5,
                        vmaf_mean: 97.0,
                        ..VerdictWire::default()
                    },
                    crf: 26,
                },
            ),
        ];
        let r = shrink_row(&src(), &ev);
        assert_eq!(r.crf, Some(26));
        assert_eq!(r.passes, 2);
        assert!((r.encode_s - (10.0 + 15.0)).abs() < 1e-9, "{}", r.encode_s);
        assert!((r.verify_s - (4.0 + 5.0)).abs() < 1e-9, "{}", r.verify_s);
        assert!((r.smaller_pct.unwrap() - 40.0).abs() < 1e-9);
        assert!((r.mbps - 40.0).abs() < 1e-9);
        assert_eq!(r.note, "");
        // The row survives its CSV, the comma in the name included.
        assert_eq!(
            ShrinkRow::from_csv(&r.to_csv()).map(|x| x.name),
            Some(r.name.clone())
        );
    }

    #[test]
    fn rejections_and_failures_are_told_apart() {
        let rejected = shrink_row(
            &src(),
            &[
                (0.0, started()),
                (
                    5.0,
                    Event::Rejected {
                        reason: "too big: saves under 15%".into(),
                        crf_tried: vec![32],
                    },
                ),
            ],
        );
        assert!(rejected.rejected() && !rejected.failed());
        assert_eq!((rejected.passes, rejected.encode_s), (1, 5.0));
        let failed = shrink_row(&src(), &[(0.0, Event::Failed { reason: "x".into() })]);
        assert!(failed.failed() && !failed.rejected());
        let back = ShrinkRow::from_csv(&rejected.to_csv()).unwrap();
        assert!(back.rejected(), "{back:?}");
        assert!(ShrinkRow::from_csv(SHRINK_HEADER).is_none());
    }

    #[test]
    fn summary_groups_by_codec_and_bucket() {
        let mk = |codec: &str, mbps: f64, pct: Option<f64>, passes: u32, note: &str| ShrinkRow {
            name: "c".into(),
            codec: codec.into(),
            width: 1920,
            height: 1080,
            fps: 60.0,
            seconds: 10.0,
            mbps,
            crf: pct.map(|_| if passes == 2 { 26 } else { 32 }),
            passes,
            out_bytes: pct.map(|_| 1),
            smaller_pct: pct,
            vmaf_min: pct.map(|_| 96.0),
            vmaf_mean: pct.map(|_| 97.0),
            encode_s: 6.0,
            verify_s: 4.0,
            note: note.into(),
        };
        let rows = vec![
            mk("av1", 30.0, Some(20.0), 1, ""),
            mk("av1", 40.0, Some(30.0), 2, ""),
            mk("av1", 45.0, None, 2, "rejected: quality"),
            mk("av1", 35.0, None, 0, "failed: x"),
            mk("h264", 60.0, Some(50.0), 1, ""),
        ];
        let g = summarize_shrinks(&rows);
        assert_eq!(g.len(), 2);
        let a = &g[0];
        assert_eq!(
            (a.codec.as_str(), a.bucket, a.clips, a.failed),
            ("av1", "25-50 Mbps", 4, 1)
        );
        assert_eq!(a.smaller_median, Some(25.0));
        assert_eq!(a.smaller_range, Some((20.0, 30.0)));
        assert!((a.needed_second - 2.0 / 3.0).abs() < 1e-9);
        assert!((a.rejected - 1.0 / 3.0).abs() < 1e-9);
        assert!((a.times_real - 1.0).abs() < 1e-9);
        assert_eq!((g[1].codec.as_str(), g[1].bucket), ("h264", "50+ Mbps"));
    }

    #[test]
    fn export_rows_report_fit() {
        let ev = vec![
            (1.0, started()),
            (
                9.0,
                Event::Exported {
                    out: "Z:\\missing.mp4".into(),
                    bytes: 9_600_000,
                    width: 1280,
                    height: 720,
                    fps: 60,
                    vmaf_mean: Some(88.0),
                    attempts: 1,
                },
            ),
        ];
        let r = export_row(&src(), &ev);
        assert!(r.fits());
        assert_eq!((r.rung.as_str(), r.export_s), ("1280x720@60", 8.0));
        assert_eq!(ExportRow::from_csv(&r.to_csv()), Some(r));
    }
}
