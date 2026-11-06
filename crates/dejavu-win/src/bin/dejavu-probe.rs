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
        Some("partloop") if args.len() > 3 => part_loop(Path::new(&args[2]), &args[3..]),
        Some("vmaf") => vmaf_cmd(&args[2..]),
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
