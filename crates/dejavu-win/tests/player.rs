//! The clip player on a real D3D11 device and IMFMediaEngine. Run with
//! `cargo test -p dejavu-win --test player --locked -- --ignored --test-threads=1`.
//!
//! Nothing here makes sound: every player is muted (volume 0); only the shrunk AV1
//! fixture carries audio, and it is never played unmuted.
//! The parent is an off-screen tool window shown without activation, so no test takes
//! the foreground; each test destroys its windows before it returns.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use dejavu_win::com::ComGuard;
use dejavu_win::imaging::Rgba;
use dejavu_win::player::{
    Player, PlayerEvent, PlayerOptions, create_surface, destroy_surface, place_surface,
};
use dejavu_win::testutil::{FixtureExtras, FixtureSpec, write_fixture_ex};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HTTRANSPARENT, MSG,
    PM_REMOVE, PeekMessageW, RegisterClassExW, SW_SHOWNOACTIVATE, SendMessageW, ShowWindow,
    TranslateMessage, WM_NCHITTEST, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

const FPS: f64 = 60.0;
const FRAMES: u32 = 600;
const W: u32 = 1280;
const H: u32 = 720;
const SEC: i64 = 10_000_000;
/// The background the player clears to (`#12100e`).
const BG: [u8; 3] = [0x12, 0x10, 0x0e];

fn dir(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-player-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 1280x720, 60 fps, 10 s, a key every second, the frame index in the top-left strip,
/// no audio. Written once per test process.
fn fixture() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let _g = ComGuard::mta();
        let p = dir("fixture").join("clip.mp4");
        let spec = FixtureSpec {
            width: W,
            height: H,
            frames: FRAMES,
            fps: 60,
            luma: 120,
            fragmented: false,
            audio: false,
        };
        let extras = FixtureExtras {
            gop: Some(60),
            index_strip: true,
            ..FixtureExtras::default()
        };
        write_fixture_ex(&p, &spec, &extras).unwrap();
        p
    })
}

extern "system" fn parent_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

/// The off-screen parent and its video surface; both are destroyed on drop.
struct Stage {
    parent: HWND,
    surface: isize,
}

impl Stage {
    fn new() -> Stage {
        unsafe {
            let inst = GetModuleHandleW(None).unwrap();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(parent_proc),
                hInstance: inst.into(),
                lpszClassName: w!("DejaVu.PlayerTestParent"),
                ..Default::default()
            };
            // A second registration fails with "class already exists"; that is fine.
            RegisterClassExW(&wc);
            let parent = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("DejaVu.PlayerTestParent"),
                w!("DejaVu player test"),
                WS_POPUP,
                -32000,
                -32000,
                W as i32,
                H as i32,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .unwrap();
            let _ = ShowWindow(parent, SW_SHOWNOACTIVATE);
            let surface = create_surface(parent.0 as isize, (0, 0, W, H)).unwrap();
            place_surface(surface, (0, 0, W, H), true);
            Stage { parent, surface }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        destroy_surface(self.surface);
        unsafe {
            let _ = DestroyWindow(self.parent);
        }
    }
}

fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Pumps the test thread's messages until `pick` accepts an event, or `timeout`.
fn wait_for<T>(
    rx: &Receiver<PlayerEvent>,
    timeout: Duration,
    mut pick: impl FnMut(&PlayerEvent) -> Option<T>,
) -> Option<T> {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        pump();
        while let Ok(e) = rx.try_recv() {
            if let Some(t) = pick(&e) {
                return Some(t);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

/// Every event that arrives within `d`, pumping messages meanwhile.
fn collect(rx: &Receiver<PlayerEvent>, d: Duration) -> Vec<PlayerEvent> {
    let mut v = Vec::new();
    wait_for(rx, d, |e| {
        v.push(e.clone());
        None::<()>
    });
    v
}

fn spawn(stage: &Stage, size: (u32, u32)) -> (Player, Receiver<PlayerEvent>) {
    let (tx, rx) = channel();
    let opts = PlayerOptions {
        muted: true,
        volume: 0.0,
    };
    let p = Player::spawn(
        stage.surface,
        size,
        opts,
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    (p, rx)
}

fn loaded(rx: &Receiver<PlayerEvent>) -> (i64, u32, u32) {
    wait_for(rx, Duration::from_secs(3), |e| match e {
        PlayerEvent::Loaded {
            duration_100ns,
            width,
            height,
        } => Some((*duration_100ns, *width, *height)),
        PlayerEvent::Error(m) => panic!("error while loading: {m}"),
        _ => None,
    })
    .expect("no Loaded within 3 s")
}

fn seeked(rx: &Receiver<PlayerEvent>) -> i64 {
    wait_for(rx, Duration::from_secs(3), |e| match e {
        PlayerEvent::Seeked { position_100ns } => Some(*position_100ns),
        PlayerEvent::Error(m) => panic!("error while seeking: {m}"),
        _ => None,
    })
    .expect("no Seeked within 3 s")
}

/// Opens the fixture and waits for its metadata and a settled first frame.
fn open_ready(p: &Player, rx: &Receiver<PlayerEvent>, clip: &Path) {
    p.open(clip);
    loaded(rx);
    p.seek(0);
    seeked(rx);
}

/// Mean of R, G and B at `(x, y)`.
fn level(img: &Rgba, x: u32, y: u32) -> u32 {
    let o = ((y * img.width + x) * 4) as usize;
    img.pixels[o..o + 3].iter().map(|&c| c as u32).sum::<u32>() / 3
}

fn rgb(img: &Rgba, x: u32, y: u32) -> [u8; 3] {
    let o = ((y * img.width + x) * 4) as usize;
    [img.pixels[o], img.pixels[o + 1], img.pixels[o + 2]]
}

/// The frame index from the fixture's strip; `scale` maps fixture pixels to `img`,
/// `top` is where the video starts (letterboxing).
fn strip_index(img: &Rgba, scale: f64, top: u32) -> u32 {
    (0..16)
        .filter(|bit| {
            let x = ((bit * 64 + 32) as f64 * scale) as u32;
            let y = top + (16.0 * scale) as u32;
            level(img, x, y) > 128
        })
        .fold(0, |n, bit| n | (1 << bit))
}

fn shown_frame(p: &Player) -> u32 {
    let img = p.read_back().expect("no frame to read back");
    assert_eq!((img.width, img.height), (W, H));
    strip_index(&img, 1.0, 0)
}

fn t100(secs: f64) -> i64 {
    (secs * SEC as f64).round() as i64
}

#[test]
#[ignore = "desktop"]
fn opens_and_reports_metadata() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    let t = Instant::now();
    p.open(fixture());
    let (duration, w, h) = loaded(&rx);
    println!("Loaded after {:?}: {duration} x {w}x{h}", t.elapsed());
    assert!(
        (duration - 10 * SEC).abs() <= t100(1.0 / FPS),
        "duration {duration}"
    );
    assert_eq!((w, h), (W, H));
}

#[test]
#[ignore = "desktop"]
fn accurate_seek_is_frame_exact() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    let f = |n: f64| n / FPS;
    let targets = [
        0.0,
        f(1.0),
        f(2.0),
        2.0,
        f(61.0),
        f(10.25),
        f(10.5),
        f(10.9),
        f(333.25),
        f(333.5),
        f(333.9),
        // Just before a key (keys every 60 frames).
        f(59.0),
        f(119.0),
        f(299.0),
        f(299.9),
        f(479.5),
        5.0,
        7.77,
        f(598.0),
        // The last frame.
        f(599.0),
    ];
    let mut wrong = Vec::new();
    for &t in &targets {
        let want = (t * FPS + 1e-6).floor() as u32;
        let start = Instant::now();
        p.seek(t100(t));
        seeked(&rx);
        let got = shown_frame(&p);
        println!(
            "seek {t:.4}: frame {got} (want {want}) in {:?}",
            start.elapsed()
        );
        if got != want {
            wrong.push((t, want, got));
        }
    }
    assert!(wrong.is_empty(), "wrong frames (t, want, got): {wrong:?}");
}

#[test]
#[ignore = "desktop"]
fn step_forward_and_back() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    p.seek(t100(300.5 / FPS));
    seeked(&rx);
    assert_eq!(shown_frame(&p), 300);
    p.step(1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 301);
    p.step(-1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 300);
    p.step(-1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 299);
    // Two steps forward, then a click back into the frame the last step left.
    p.step(1);
    seeked(&rx);
    p.step(1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 301);
    p.seek(t100(300.2 / FPS));
    seeked(&rx);
    assert_eq!(shown_frame(&p), 300);
    // Steps from a position off the frame's middle, across a key (frame 300) and past
    // the clip's start.
    for (n, want) in [
        (-1, 299),
        (1, 300),
        (1, 301),
        (-2, 299),
        (-400, 0),
        (-1, 0),
        (1, 1),
    ] {
        p.step(n);
        seeked(&rx);
        assert_eq!(shown_frame(&p), want, "step({n})");
    }
    // Clicks less than a frame away, into the next or the previous frame (the engine
    // skips those unless they hop).
    for (from, to) in [
        (300.2, 299.5),
        (300.2, 301.1),
        (300.9, 301.5),
        (300.1, 299.95),
    ] {
        p.seek(t100(from / FPS));
        seeked(&rx);
        p.seek(t100(to / FPS));
        seeked(&rx);
        assert_eq!(shown_frame(&p), to as u32, "{from} -> {to}");
    }
    // A click a fraction into the previous frame (it hops), then Shift+Left twice before
    // it lands: the steps count from the click, not from the hop two frames past it.
    p.seek(t100(300.2 / FPS));
    seeked(&rx);
    p.seek(t100(299.5 / FPS));
    p.step(-1);
    p.step(-1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 297, "click then two quick steps back");
    // The clip's end.
    p.seek(t100(598.5 / FPS));
    seeked(&rx);
    for (n, want) in [(1, 599), (1, 599), (-1, 598)] {
        p.step(n);
        seeked(&rx);
        assert_eq!(shown_frame(&p), want, "step({n}) at the end");
    }
}

#[test]
#[ignore = "desktop"]
fn drag_coalesces() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    p.seek(SEC);
    seeked(&rx);

    let mut last = 0.0;
    let mut seekeds = 0;
    for i in 0..30 {
        last = 3.0 + i as f64 * 0.2 + 0.3 / FPS;
        p.seek(t100(last));
        seekeds += collect(&rx, Duration::from_millis(16))
            .iter()
            .filter(|e| matches!(e, PlayerEvent::Seeked { .. }))
            .count();
    }
    // A seek that finishes inside the 16 ms gap reports Seeked mid-drag; only the
    // last target matters.
    let sent = Instant::now();
    let near = |pos: i64| (pos - t100(last)).abs() <= t100(1.0 / FPS);
    let pos = wait_for(&rx, Duration::from_millis(500), |e| match e {
        PlayerEvent::Seeked { position_100ns } if near(*position_100ns) => Some(*position_100ns),
        _ => None,
    })
    .expect("the drag did not settle on the last target within 500 ms");
    println!(
        "drag settled {:?} after the last seek; {seekeds} Seeked during the drag",
        sent.elapsed()
    );
    let want = (last * FPS + 1e-6).floor() as u32;
    assert_eq!(shown_frame(&p), want);
    assert!(near(pos), "position {pos}");
}

#[test]
#[ignore = "desktop"]
fn plays_while_ticked_and_pauses() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    p.play();
    let events = collect(&rx, Duration::from_secs(1));
    let times: Vec<(i64, bool)> = events
        .iter()
        .filter_map(|e| match e {
            PlayerEvent::Time {
                position_100ns,
                playing,
            } => Some((*position_100ns, *playing)),
            _ => None,
        })
        .collect();
    println!("{} Time events in 1 s of play", times.len());
    assert!(times.len() <= 32, "{} Time events in 1 s", times.len());
    let &(pos, playing) = times.last().expect("no Time event while playing");
    assert!(playing);
    assert!(
        (t100(0.8)..=t100(1.3)).contains(&pos),
        "position after 1 s of play: {pos}"
    );

    p.pause();
    let paused_at = wait_for(&rx, Duration::from_secs(1), |e| match e {
        PlayerEvent::Time {
            position_100ns,
            playing: false,
        } => Some(*position_100ns),
        _ => None,
    })
    .expect("no Time event after pause");
    let after = collect(&rx, Duration::from_millis(500));
    for e in &after {
        if let PlayerEvent::Time { position_100ns, .. } = e {
            assert_eq!(*position_100ns, paused_at, "moved while paused: {after:?}");
        }
    }
    let frame = shown_frame(&p);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(shown_frame(&p), frame, "the picture moved while paused");
}

#[test]
#[ignore = "desktop"]
fn resize_keeps_presenting() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    p.seek(t100(200.5 / FPS));
    seeked(&rx);

    // Same aspect: the picture fills the buffer.
    place_surface(stage.surface, (0, 0, 640, 360), true);
    p.resize(640, 360);
    pump();
    let img = p.read_back().expect("no frame after resize");
    assert_eq!((img.width, img.height), (640, 360));
    assert_eq!(strip_index(&img, 0.5, 0), 200);
    assert_ne!(rgb(&img, 320, 359), BG, "letterboxed at the same aspect");
    assert_ne!(rgb(&img, 320, 0), BG, "letterboxed at the same aspect");

    // 4:3: bars above and below.
    place_surface(stage.surface, (0, 0, 640, 480), true);
    p.resize(640, 480);
    pump();
    let img = p.read_back().expect("no frame after resize");
    assert_eq!((img.width, img.height), (640, 480));
    assert_eq!(rgb(&img, 320, 10), BG);
    assert_eq!(rgb(&img, 320, 470), BG);
    assert_ne!(rgb(&img, 320, 240), BG);
    // fit_rect: 640x360 centered, so the video starts at y = 60.
    assert_eq!(strip_index(&img, 0.5, 60), 200);
}

#[test]
#[ignore = "desktop"]
fn drop_joins_within_two_seconds() {
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, fixture());
    p.play();
    collect(&rx, Duration::from_millis(300));
    let t = Instant::now();
    drop(p);
    let took = t.elapsed();
    println!("drop took {took:?}");
    // The 2 s timeout is the leak path; a clean join is far quicker.
    assert!(took < Duration::from_millis(1500), "drop took {took:?}");
}

#[test]
#[ignore = "desktop"]
fn close_releases_the_file() {
    use std::os::windows::fs::OpenOptionsExt;

    let d = dir("close");
    let clip = d.join("close.mp4");
    std::fs::copy(fixture(), &clip).unwrap();
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, &clip);
    p.play();
    collect(&rx, Duration::from_millis(300));
    p.close();
    wait_for(&rx, Duration::from_secs(3), |e| {
        matches!(e, PlayerEvent::Closed).then_some(())
    })
    .expect("no Closed within 3 s");

    let exclusive = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&clip);
    assert!(exclusive.is_ok(), "still open elsewhere: {exclusive:?}");
    drop(exclusive);
    let renamed = d.join("renamed.mp4");
    std::fs::rename(&clip, &renamed).unwrap();

    // The player still works after a close.
    open_ready(&p, &rx, fixture());
    drop(p);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn unsupported_file_reports_error() {
    let d = dir("bad");
    let bad = d.join("notes.mp4");
    std::fs::write(&bad, "this is a text file, not a video\r\n".repeat(64)).unwrap();
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    p.open(&bad);
    let msg = wait_for(&rx, Duration::from_secs(8), |e| match e {
        PlayerEvent::Error(m) => Some(m.clone()),
        PlayerEvent::Loaded { .. } => panic!("a text file loaded"),
        _ => None,
    })
    .expect("no Error within 8 s");
    println!("error: {msg}");
    assert!(msg.starts_with("This clip can't be played"), "{msg}");

    // No hang: the same player opens a real clip next.
    p.open(fixture());
    loaded(&rx);
    drop(p);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn surface_is_transparent_to_clicks() {
    let stage = Stage::new();
    let hit = unsafe {
        SendMessageW(
            HWND(stage.surface as *mut _),
            WM_NCHITTEST,
            None,
            Some(LPARAM(0)),
        )
    };
    assert_eq!(hit.0, HTTRANSPARENT as isize);
}

/// Stage 3 manual check, the app's own player: the real shrink (SVT-AV1, the first CRF of
/// the ladder) of a 2-track H.264 clip opens in IMFMediaEngine, shows its first frame,
/// lands frame-exact on seeks and steps, and plays. SKIP where no AV1 decoder exists.
#[test]
#[ignore = "desktop"]
fn shrunk_av1_two_track_clip_plays_and_seeks() {
    use dejavu_core::size_policy::{SHRINK_CRF_LADDER, encode_threads};
    use dejavu_win::testutil::FixtureCodec;
    use dejavu_win::transcode::{Control, shrink_encode};
    use windows::Win32::Media::MediaFoundation::MFVideoFormat_AV1;

    let _g = ComGuard::mta();
    if !dejavu_win::mf::has_decoder(&MFVideoFormat_AV1) {
        println!("SKIP: no AV1 decoder");
        return;
    }
    const N: u32 = 180;
    let d = dir("shrunk-av1");
    let src = d.join("src.mp4");
    let spec = FixtureSpec {
        width: W,
        height: H,
        frames: N,
        fps: 60,
        luma: 120,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        gop: Some(60),
        index_strip: true,
        codec: FixtureCodec::H264,
        audio_tracks: 2,
        ..FixtureExtras::default()
    };
    write_fixture_ex(&src, &spec, &extras).unwrap();
    let clip = d.join("game_2026-11-07_120000.mp4");
    let threads =
        encode_threads(std::thread::available_parallelism().map_or(4, |n| n.get() as u32));
    let t = Instant::now();
    let stats = shrink_encode(
        &src,
        &clip,
        SHRINK_CRF_LADDER[0],
        threads,
        u64::MAX,
        &Control::default(),
        &mut |_, _| {},
    )
    .unwrap();
    println!(
        "shrunk {N} frames to {} bytes in {:?}",
        stats.bytes,
        t.elapsed()
    );
    let tracks = dejavu_core::mp4::read_tracks_path(&clip).unwrap();
    let audio = tracks.iter().filter(|t| &t.handler == b"soun").count();
    let av1 = tracks
        .iter()
        .filter(|t| &t.handler == b"vide" && t.av1c.is_some())
        .count();
    assert_eq!(
        (av1, audio),
        (1, 2),
        "the shrunk clip's AV1 and audio tracks"
    );

    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    p.open(&clip);
    let (duration, w, h) = loaded(&rx);
    println!("Loaded: {duration} x {w}x{h}");
    assert_eq!((w, h), (W, H));
    assert!(
        (duration - t100(N as f64 / FPS)).abs() <= t100(2.0 / FPS),
        "duration {duration}"
    );
    p.seek(0);
    seeked(&rx);
    let first = p.read_back().expect("no first frame");
    assert_eq!(strip_index(&first, 1.0, 0), 0, "the first frame");
    // The picture is the fixture's, not the cleared background.
    assert_ne!(rgb(&first, W / 2, H / 2), BG, "the first frame is drawn");

    let f = |n: f64| n / FPS;
    let targets = [
        f(1.0),
        f(59.0),
        1.0,
        f(61.5),
        f(97.25),
        f(119.0),
        f(150.5),
        f((N - 1) as f64),
        f(30.0),
    ];
    let mut wrong = Vec::new();
    for &t in &targets {
        let want = (t * FPS + 1e-6).floor() as u32;
        p.seek(t100(t));
        seeked(&rx);
        let got = shown_frame(&p);
        println!("seek {t:.4}: frame {got} (want {want})");
        if got != want {
            wrong.push((t, want, got));
        }
    }
    assert!(wrong.is_empty(), "wrong frames (t, want, got): {wrong:?}");
    p.step(1);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 31, "step forward");
    p.step(-2);
    seeked(&rx);
    assert_eq!(shown_frame(&p), 29, "step back");

    // Plays (muted) through the 2-track clip: the clock moves past half a second.
    p.play();
    let moved = wait_for(&rx, Duration::from_secs(3), |e| match e {
        PlayerEvent::Time {
            position_100ns,
            playing: true,
        } if *position_100ns >= t100(29.0 / FPS + 0.5) => Some(*position_100ns),
        PlayerEvent::Error(m) => panic!("error while playing: {m}"),
        _ => None,
    });
    p.pause();
    assert!(moved.is_some(), "playback did not advance half a second");
    p.close();
    wait_for(&rx, Duration::from_secs(3), |e| {
        matches!(e, PlayerEvent::Closed).then_some(())
    })
    .expect("no Closed within 3 s");
    drop(p);
    drop(stage);
    let _ = std::fs::remove_dir_all(&d);
}
