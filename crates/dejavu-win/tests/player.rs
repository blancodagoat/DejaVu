//! The clip player on a real D3D11 device and IMFMediaEngine. Run with
//! `cargo test -p dejavu-win --test player --locked -- --ignored --test-threads=1`.
//!
//! Only `media_selected_track_is_heard` makes sound (fixture tones at `TONE_PEAK`, run
//! under the GPU lock); every other player is muted (volume 0).
//! The parent is an off-screen tool window shown without activation, so no test takes
//! the foreground; each test destroys its windows before it returns.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use dejavu_win::com::ComGuard;
use dejavu_win::imaging::Rgba;
use dejavu_win::player::{
    AudioSelection, Player, PlayerEvent, PlayerOptions, create_surface, destroy_surface,
    place_surface,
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

/// A 3 s clip with `extras`' audio tracks, patched like a saved clip (track 1 flags 3,
/// the rest flags 2 in one group). Tones are `fixture_track_hz(n)`; the Mix copy
/// repeats track 1's.
fn tracks_clip(d: &Path, name: &str, extras: FixtureExtras) -> PathBuf {
    let _g = ComGuard::mta();
    let p = d.join(name);
    let spec = FixtureSpec {
        width: W,
        height: H,
        frames: 180,
        fps: 60,
        luma: 120,
        fragmented: false,
        audio: true,
    };
    let extras = FixtureExtras {
        gop: Some(60),
        index_strip: true,
        ..extras
    };
    write_fixture_ex(&p, &spec, &extras).unwrap();
    p
}

fn three_tracks() -> FixtureExtras {
    FixtureExtras {
        track_titles: vec!["Mix".into(), "Game".into(), "Microphone".into()],
        ..FixtureExtras::default()
    }
}

/// The engine's audio selection, polled until `want` holds or 3 s pass. `None` when
/// the engine cannot report a selection.
fn selection_until(p: &Player, want: impl Fn(&AudioSelection) -> bool) -> Option<AudioSelection> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last = None;
    while Instant::now() < deadline {
        pump();
        last = p.audio_selection();
        match &last {
            Some(s) if want(s) => return last,
            None => return None,
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    last
}

#[test]
#[ignore = "desktop"]
fn media_plays_only_track_one() {
    let d = dir("track-one");
    let three = tracks_clip(&d, "three.mp4", three_tracks());
    let copy = tracks_clip(
        &d,
        "copy.mp4",
        FixtureExtras {
            audio_tracks: 3,
            mix_copy_last: true,
            ..FixtureExtras::default()
        },
    );
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    for (clip, n) in [(&three, 3usize), (&copy, 4)] {
        p.open(clip);
        loaded(&rx);
        let mut want = vec![false; n];
        want[0] = true;
        let Some(sel) = selection_until(&p, |s| s.selected == want) else {
            println!("SKIP: the engine does not report its audio selection");
            return;
        };
        println!(
            "{}: engine default {:?}, now {:?}",
            clip.file_name().unwrap().to_string_lossy(),
            sel.default,
            sel.selected
        );
        assert_eq!(sel.default.len(), n, "one entry per audio trak");
        // Left alone, the engine plays the last trak (stage 4 spike A); the mapping
        // that names engine streams by trak must agree with that.
        let mut last = vec![false; n];
        last[n - 1] = true;
        assert_eq!(sel.default, last, "the engine's default, trak order");
        // Only the Mix plays: never the last trak (MF's default), never the copy.
        assert_eq!(sel.selected, want, "selected audio, trak order");
    }
    p.close();
    drop(p);
    drop(stage);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
#[ignore = "desktop"]
fn media_selects_a_not_enabled_track() {
    let d = dir("not-enabled");
    let three = tracks_clip(&d, "three.mp4", three_tracks());
    let flags: Vec<u32> = dejavu_core::mp4::read_tracks_path(&three)
        .unwrap()
        .iter()
        .filter(|t| &t.handler == b"soun")
        .map(|t| t.tkhd_flags)
        .collect();
    assert_eq!(flags, [3, 2, 2], "the Game trak is not enabled");
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    open_ready(&p, &rx, &three);
    p.select_audio_track(1);
    let Some(sel) = selection_until(&p, |s| s.selected == [false, true, false]) else {
        println!("SKIP: the engine does not report its audio selection");
        return;
    };
    assert_eq!(sel.selected, [false, true, false], "the Game trak alone");
    // Past the last track nothing changes.
    p.select_audio_track(3);
    let sel = selection_until(&p, |_| true).unwrap();
    assert_eq!(sel.selected, [false, true, false]);

    // It plays (muted) on the Game trak: the clock moves past half a second.
    p.play();
    let moved = wait_for(&rx, Duration::from_secs(3), |e| match e {
        PlayerEvent::Time {
            position_100ns,
            playing: true,
        } if *position_100ns >= t100(0.5) => Some(*position_100ns),
        PlayerEvent::Error(m) => panic!("error while playing: {m}"),
        _ => None,
    });
    p.pause();
    assert!(moved.is_some(), "playback did not advance half a second");

    // Asked before the metadata arrived, the choice applies when it does.
    p.open(&three);
    p.select_audio_track(2);
    loaded(&rx);
    let sel = selection_until(&p, |s| s.selected == [false, false, true]).unwrap();
    assert_eq!(sel.selected, [false, false, true], "the early choice holds");
    p.close();
    drop(p);
    drop(stage);
    let _ = std::fs::remove_dir_all(&d);
}

/// When the engine cannot say which streams are audio, a clip that may hold another
/// track than the Mix stays muted whatever `set_muted` says (the engine's default would
/// play the last trak); a one-track clip follows `set_muted`. Volume 0 throughout.
#[test]
#[ignore = "desktop"]
fn media_mutes_when_the_mix_cannot_be_chosen() {
    let d = dir("kinds-unknown");
    let three = tracks_clip(&d, "three.mp4", three_tracks());
    let one = tracks_clip(&d, "one.mp4", FixtureExtras::default());
    let stage = Stage::new();
    let (p, rx) = spawn(&stage, (W, H));
    p.fail_audio_kinds();
    open_ready(&p, &rx, &three);
    assert_eq!(p.engine_muted(), Some(true));
    p.set_muted(false);
    assert_eq!(p.engine_muted(), Some(true), "set_muted(false) unmuted it");
    assert_eq!(p.audio_selection(), None, "no audio streams are known");

    open_ready(&p, &rx, &one);
    assert_eq!(
        p.engine_muted(),
        Some(false),
        "a one-track clip follows set_muted"
    );
    p.set_muted(true);
    assert_eq!(p.engine_muted(), Some(true));
    p.close();
    drop(p);
    drop(stage);
    let _ = std::fs::remove_dir_all(&d);
}

/// Holds `player::audible` false (the gate off) until dropped, also on a panic.
struct Ungated;

impl Ungated {
    fn new() -> Ungated {
        dejavu_win::player::force_audible_for_test(Some(false));
        Ungated
    }
}

impl Drop for Ungated {
    fn drop(&mut self) {
        dejavu_win::player::force_audible_for_test(None);
    }
}

/// Task 17': muted play is not audible; unmute is at once (before the engine renders);
/// pause keeps it for `PLAYER_AUDIO_TAIL`, then not. The fixture has no audio track, so
/// nothing is heard.
#[test]
#[ignore = "desktop"]
fn media_audible_flag_follows_commands() {
    use dejavu_win::player::{PLAYER_AUDIO_TAIL, audible};

    let stage = Stage::new();
    let (tx, rx) = channel();
    let p = Player::spawn(
        stage.surface,
        (W, H),
        PlayerOptions {
            muted: true,
            volume: 1.0,
        },
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    open_ready(&p, &rx, fixture());
    assert!(!audible(), "a clip that is open and paused");
    p.play();
    collect(&rx, Duration::from_millis(300));
    assert!(!audible(), "a muted play");
    p.set_muted(false);
    assert!(audible(), "unmute gives true at once");
    collect(&rx, Duration::from_millis(300));
    assert!(audible(), "playing unmuted");
    p.set_volume(0.0);
    collect(&rx, PLAYER_AUDIO_TAIL + Duration::from_millis(300));
    assert!(!audible(), "volume 0");
    p.set_volume(1.0);
    assert!(audible(), "volume up gives true at once");
    collect(&rx, Duration::from_millis(200));
    p.pause();
    collect(&rx, Duration::from_millis(100));
    assert!(audible(), "the tail after a pause");
    collect(&rx, PLAYER_AUDIO_TAIL + Duration::from_millis(300));
    assert!(!audible(), "off after the tail");
    p.play();
    collect(&rx, Duration::from_millis(200));
    assert!(audible());
    p.close();
    collect(&rx, PLAYER_AUDIO_TAIL + Duration::from_millis(300));
    assert!(!audible(), "off after close");
    drop(p);
    drop(stage);
}

/// Include-captures this process while the player plays `clip` unmuted at full volume
/// (on audio track `track` when given) and returns the level of fixture tones 0..4.
fn heard_while_playing(clip: &Path, track: Option<usize>) -> Option<[f64; 4]> {
    use dejavu_win::audio::AudioLoopback;
    use dejavu_win::mf::measure_tone_level_track;
    use dejavu_win::testutil::fixture_track_hz;

    let stage = Stage::new();
    let (tx, rx) = channel();
    let p = Player::spawn(
        stage.surface,
        (W, H),
        PlayerOptions {
            muted: false,
            volume: 1.0,
        },
        Box::new(move |e| {
            let _ = tx.send(e);
        }),
    )
    .unwrap();
    open_ready(&p, &rx, clip);
    if let Some(k) = track {
        p.select_audio_track(k);
        selection_until(&p, |s| s.selected.get(k) == Some(&true))?;
    }
    let cap = clip.with_extension("heard.mp4");
    let _ = std::fs::remove_file(&cap);
    // This test records the player on purpose: the gate that keeps it out of every
    // clip (Task 17') is held off, and given back when the capture ends.
    let _ungated = Ungated::new();
    let capture = AudioLoopback::try_start(&cap, std::process::id(), true, true, false)?;
    std::thread::sleep(Duration::from_millis(300));
    p.play();
    collect(&rx, Duration::from_millis(2000));
    p.pause();
    std::thread::sleep(Duration::from_millis(200));
    drop(capture);
    p.close();
    drop(p);
    drop(stage);
    let mut levels = [0.0; 4];
    for (n, l) in levels.iter_mut().enumerate() {
        *l = measure_tone_level_track(&cap, fixture_track_hz(n as u32), 0).unwrap_or(0.0);
    }
    Some(levels)
}

/// The loudest fixture tone, when it is clearly louder than every other.
fn loudest(levels: &[f64; 4]) -> Option<usize> {
    let (i, v) = levels
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let clear = levels
        .iter()
        .enumerate()
        .all(|(j, l)| j == i || *l * 5.0 < *v);
    (*v >= 0.0004 && clear).then_some(i)
}

/// Audible at `TONE_PEAK` (run it under the GPU lock): the clip opens on the Mix, and a
/// flags-2 trak picked with `select_audio_track` plays its own tone.
#[test]
#[ignore = "desktop"]
fn media_selected_track_is_heard() {
    use dejavu_win::testutil::TONE_PEAK;

    let _g = ComGuard::mta();
    let d = dir("heard");
    let clip = tracks_clip(
        &d,
        "four.mp4",
        FixtureExtras {
            track_titles: vec![
                "Mix".into(),
                "Game".into(),
                "Microphone".into(),
                "Chat".into(),
            ],
            tone_peak: Some(TONE_PEAK),
            ..FixtureExtras::default()
        },
    );
    let Some(opened) = heard_while_playing(&clip, None) else {
        println!("SKIP: no include loopback capture of this process");
        return;
    };
    println!("opened: levels {opened:?}");
    let Some(game) = heard_while_playing(&clip, Some(1)) else {
        println!("SKIP: no include loopback capture of this process");
        return;
    };
    println!("Game selected: levels {game:?}");
    assert_eq!(loudest(&opened), Some(0), "a clip opens on the Mix");
    assert_eq!(loudest(&game), Some(1), "the flags-2 Game trak plays");
    let _ = std::fs::remove_dir_all(&d);
}
