//! The jobs service against a fake machine: no worker process, no encode, no disk
//! beyond temp `prefs.json` and `shrink.json`. Ticks are driven by hand.

use std::sync::atomic::AtomicU32;

use dejavu_core::idle::{RESUME_HOLD_S, START_HOLD_S};
use dejavu_core::job_proto::{Phase, VerdictWire};

use super::*;

const MIN: i64 = 60_000;
/// "Now" for every test: 2026-11-06 12:00:00 UTC.
const NOW_MS: i64 = 1_793_966_400_000;
const GIB: u64 = 1 << 30;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

#[derive(Default)]
struct FakeWorker {
    suspended: AtomicBool,
    killed: AtomicBool,
    suspends: AtomicU32,
}

impl Running for FakeWorker {
    fn suspend(&self) -> Result<(), String> {
        self.suspended.store(true, Ordering::SeqCst);
        self.suspends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn resume(&self) -> Result<(), String> {
        self.suspended.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
    }
    fn pid(&self) -> u32 {
        4242
    }
}

#[derive(Clone)]
struct FakeFile {
    size: u64,
    mtime_ms: i64,
    attrs: u32,
    codec: [u8; 4],
    marker: Option<String>,
}

#[derive(Default)]
struct State {
    files: HashMap<PathBuf, FakeFile>,
    media_calls: HashMap<PathBuf, u32>,
    free: u64,
    sample: Sample,
    forced: bool,
    spawned: Vec<Request>,
    priorities: Vec<Priority>,
    workers: Vec<Arc<FakeWorker>>,
    /// Clips `export_plan` refuses as too long.
    too_long: HashSet<PathBuf>,
    exported: Vec<(PathBuf, PathBuf)>,
    swap_results: Vec<Result<(), String>>,
    swaps: Vec<PathBuf>,
    removed: Vec<PathBuf>,
    replaced: Vec<PathBuf>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State>>);

impl Fake {
    fn s(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.0)
    }

    fn add(&self, p: &Path, size: u64, mtime_ms: i64) {
        self.add_ex(p, size, mtime_ms, 0, *b"avc1", None);
    }

    fn add_ex(
        &self,
        p: &Path,
        size: u64,
        mtime_ms: i64,
        attrs: u32,
        codec: [u8; 4],
        marker: Option<&str>,
    ) {
        self.s().files.insert(
            p.to_owned(),
            FakeFile {
                size,
                mtime_ms,
                attrs,
                codec,
                marker: marker.map(str::to_owned),
            },
        );
    }

    fn spawned(&self) -> Vec<PathBuf> {
        self.s()
            .spawned
            .iter()
            .map(|r| match r {
                Request::Shrink { src, .. } => src.clone(),
                _ => PathBuf::new(),
            })
            .collect()
    }

    fn worker(&self, i: usize) -> Arc<FakeWorker> {
        self.s().workers[i].clone()
    }
}

impl Env for Fake {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(NOW_MS as u64)
    }
    fn attributes(&self, p: &Path) -> Option<u32> {
        self.s().files.get(p).map(|f| f.attrs)
    }
    fn stamp(&self, p: &Path) -> Option<(u64, i64)> {
        self.s().files.get(p).map(|f| (f.size, f.mtime_ms))
    }
    fn media(&self, p: &Path) -> Result<MediaInfo, Mp4Error> {
        let mut s = self.s();
        *s.media_calls.entry(p.to_owned()).or_default() += 1;
        let f = s.files.get(p).cloned().ok_or(Mp4Error::NotMp4)?;
        Ok(MediaInfo {
            duration_100ns: 600_000_000,
            width: 1920,
            height: 1080,
            fps_milli: 60_000,
            codec: f.codec,
            has_audio: true,
            keyframes_100ns: Vec::new(),
            frames: 3600,
            bit_depth: 8,
            audio_tracks: 1,
        })
    }
    fn marker(&self, p: &Path) -> Option<String> {
        self.s().files.get(p).and_then(|f| f.marker.clone())
    }
    fn caps(&mut self) -> Caps {
        Caps {
            hw_av1_decode: true,
            av1_decode_any: true,
        }
    }
    fn free_space(&self, _dir: &Path) -> Option<u64> {
        Some(self.s().free)
    }
    fn reserve(&self, _dir: &Path) -> u64 {
        GIB
    }
    fn idle_forced(&self) -> bool {
        self.s().forced
    }
    fn sample(&mut self) -> Sample {
        self.s().sample.clone()
    }
    fn set_known_games(&mut self, _games: HashSet<String>) {}
    fn set_worker_pid(&mut self, _pid: Option<u32>) {}
    fn spawn(
        &mut self,
        req: &Request,
        priority: Priority,
        _on_event: Box<dyn Fn(Event) + Send>,
    ) -> Result<Arc<dyn Running>, String> {
        let w = Arc::new(FakeWorker::default());
        let mut s = self.s();
        s.spawned.push(req.clone());
        s.priorities.push(priority);
        s.workers.push(w.clone());
        Ok(w)
    }
    fn export_plan(&self, src: &Path) -> Result<(Rung, Budget), ExportRefusal> {
        let s = self.s();
        if s.too_long.contains(src) {
            return Err(ExportRefusal::TooLong { max_secs: 236 });
        }
        if !s.files.contains_key(src) {
            return Err(ExportRefusal::Unreadable("gone".into()));
        }
        Ok((
            dejavu_core::size_policy::RUNGS[0],
            Budget {
                video_kbps: 2000,
                audio_bytes: 0,
                overhead_bytes: 0,
            },
        ))
    }
    fn export_part(&self, src: &Path) -> PathBuf {
        let s = self.s();
        let out = dejavu_core::naming::discord_clip_path(src, &|p| s.files.contains_key(p));
        export::part_path(&out)
    }
    fn place(&self, src: &Path, part: &Path) -> Result<PathBuf, String> {
        let mut s = self.s();
        let out = dejavu_core::naming::discord_clip_path(src, &|p| s.files.contains_key(p));
        let f = s.files.remove(part).ok_or("no part")?;
        s.files.insert(out.clone(), f);
        Ok(out)
    }
    fn exported(&self, src: &Path, out: &Path) {
        self.s().exported.push((src.to_owned(), out.to_owned()));
    }
    fn swap(&mut self, clip: &Path, part: &Path, _store: &SharedStore) -> Result<(), String> {
        let mut s = self.s();
        s.swaps.push(clip.to_owned());
        let r = if s.swap_results.is_empty() {
            Ok(())
        } else {
            s.swap_results.remove(0)
        };
        if r.is_ok() {
            let part_size = s.files.get(part).map_or(0, |f| f.size);
            if let Some(f) = s.files.get_mut(clip) {
                f.size = part_size;
            }
            s.files.remove(part);
        }
        r
    }
    fn recover(&mut self, _root: &Path, _store: &SharedStore) {}
    fn remove(&self, p: &Path) {
        let mut s = self.s();
        s.removed.push(p.to_owned());
        s.files.remove(p);
    }
    fn replaced(&self, clip: &Path) {
        self.s().replaced.push(clip.to_owned());
    }
}

struct Rig {
    fake: Fake,
    core: Core,
    rx: Receiver<Msg>,
    dir: PathBuf,
}

fn temp(test: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dejavu-jobs-{}-{test}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// `shrinkSince` an hour before `NOW_MS`.
fn since() -> NaiveDateTime {
    local_of_ms(NOW_MS - 60 * MIN)
}

fn write_prefs(dir: &Path, on: bool) -> PathBuf {
    let p = dir.join("prefs.json");
    let mut prefs = Prefs::default();
    prefs.shrink_clips = on;
    prefs.shrink_since = Some(since());
    prefs::save(&p, &prefs).unwrap();
    p
}

fn rig_with(test: &str, on: bool) -> Rig {
    let dir = temp(test);
    let prefs_path = write_prefs(&dir, on);
    let fake = Fake::default();
    fake.s().free = 100 * GIB;
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared {
        enabled: AtomicBool::new(on),
        down: AtomicBool::new(false),
        current: Mutex::new(None),
        export: Mutex::new(None),
        states: Mutex::new(HashMap::new()),
        stats: Mutex::new((0, 0)),
        listener: Mutex::new(None),
        cloud_skipped: AtomicBool::new(false),
        hw_av1: AtomicU8::new(HW_UNKNOWN),
    });
    let (prefs, trusted) = prefs::load(&prefs_path);
    let root = dir.clone();
    let mut core = Core::new(
        Box::new(fake.clone()),
        shared,
        tx,
        (prefs, trusted, prefs_path),
        dir.join("shrink.json"),
        Arc::new(move || root.clone()),
    );
    core.startup();
    Rig {
        fake,
        core,
        rx,
        dir,
    }
}

fn rig(test: &str) -> Rig {
    rig_with(test, true)
}

impl Rig {
    /// A save-named clip `game_2026-11-06_HHMMSS.mp4` saved `mins_ago` minutes ago.
    fn clip(&self, name: &str, mins_ago: i64) -> PathBuf {
        let p = self.dir.join(name);
        self.fake.add(&p, 100_000_000, NOW_MS - mins_ago * MIN);
        p
    }

    fn offer(&mut self, clips: &[&Path]) {
        let list = clips
            .iter()
            .map(|p| {
                let (s, m) = self.fake.stamp(p).unwrap();
                (p.to_path_buf(), s, m)
            })
            .collect();
        self.core.handle(Msg::Offer(list));
    }

    fn ticks(&mut self, n: u32) {
        for _ in 0..n {
            self.core.tick();
        }
    }

    fn event(&mut self, ev: Event) {
        let generation = self.core.generation;
        self.core.handle(Msg::Worker { generation, ev });
    }

    /// The running worker leaves a verified part 40 % smaller and reports `Shrunk`.
    fn shrunk(&mut self) {
        let src = self.core.run.as_ref().unwrap().job.path.clone();
        let part = shrink_part_path(&src);
        self.fake.add(&part, 60_000_000, NOW_MS);
        self.event(Event::Shrunk {
            verdict: VerdictWire {
                vmaf_min: 96.5,
                ..VerdictWire::default()
            },
            crf: 32,
        });
    }

    fn entry(&self, p: &Path) -> Option<Entry> {
        let key = clip_key(p.file_name().unwrap().to_str().unwrap());
        lock(&self.core.store).data.clips.get(&key).cloned()
    }

    fn queued(&self) -> Vec<PathBuf> {
        let mut q = self.core.queue.clone();
        q.sort_by_key(|q| (q.rank, Reverse(q.mtime_ms)));
        q.into_iter().map(|q| q.path).collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        while self.rx.try_recv().is_ok() {}
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn queue_order_and_skips() {
    let mut r = rig("order");
    r.fake.s().forced = true;
    let old = r.clip("game_2026-11-06_100000.mp4", 120);
    let mid = r.clip("game_2026-11-06_110000.mp4", 45);
    let new = r.clip("game_2026-11-06_113000.mp4", 30);
    let discord = r.clip("game_2026-11-06_113100_discord.mp4", 29);
    let marked = r.dir.join("game_2026-11-06_113200.mp4");
    r.fake.add_ex(
        &marked,
        1000,
        NOW_MS - 28 * MIN,
        0,
        *b"av01",
        Some(r#"{"v":1,"from":"h264","srcBytes":2000,"crf":32}"#),
    );
    r.offer(&[&old, &mid, &new, &discord, &marked]);
    // `old` predates shrinkSince: never queued, recorded as such.
    assert_eq!(r.queued(), vec![new.clone(), mid.clone()]);
    assert!(matches!(
        r.entry(&old).unwrap().outcome,
        Outcome::Skipped { ref reason } if reason == skip_text(&Skip::BeforeBackfill)
    ));
    assert!(r.entry(&discord).is_some());
    assert!(matches!(
        r.entry(&marked).unwrap().outcome,
        Outcome::Skipped { ref reason } if reason == skip_text(&Skip::AlreadyShrunk)
    ));
    // The skips that need no contents never opened the file.
    assert_eq!(r.fake.s().media_calls.get(&old), None);
    assert_eq!(r.fake.s().media_calls.get(&discord), None);

    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![new.clone()]);
    r.shrunk();
    assert_eq!(r.fake.s().replaced, vec![new.clone()]);
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![new.clone(), mid.clone()]);
    r.shrunk();
    r.ticks(5);
    assert_eq!(r.fake.spawned().len(), 2, "nothing else ever starts");
    // A second offer of the same files decides nothing again.
    let calls = r.fake.s().media_calls.values().sum::<u32>();
    r.offer(&[&old, &mid, &new, &discord, &marked]);
    assert_eq!(r.fake.s().media_calls.values().sum::<u32>(), calls);
    assert!(r.queued().is_empty());
}

#[test]
fn cloud_file_never_opened() {
    let mut r = rig("cloud");
    r.fake.s().forced = true;
    let p = r.dir.join("game_2026-11-06_110000.mp4");
    r.fake.add_ex(
        &p,
        100_000_000,
        NOW_MS - 45 * MIN,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        *b"avc1",
        None,
    );
    assert!(!r.core.shared.cloud_skipped.load(Ordering::SeqCst));
    r.offer(&[&p]);
    r.ticks(3);
    assert_eq!(r.fake.s().media_calls.get(&p), None);
    assert!(r.fake.spawned().is_empty());
    assert!(r.queued().is_empty());
    // Settings says so, and the probe ran.
    assert!(r.core.shared.cloud_skipped.load(Ordering::SeqCst));
    assert_eq!(r.core.shared.hw_av1.load(Ordering::SeqCst), HW_YES);
}

#[test]
fn waits_for_idle_then_runs() {
    let mut r = rig("idle");
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(START_HOLD_S - 1);
    assert!(r.fake.spawned().is_empty(), "started before the hold");
    assert_eq!(
        r.core
            .shared
            .states
            .lock()
            .unwrap()
            .get(&clip_key("game_2026-11-06_110000.mp4")),
        Some(&JobState::Waiting(WAIT_IDLE))
    );
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![p.clone()]);
    let w = r.fake.worker(0);

    r.fake.s().sample.fullscreen = true;
    r.ticks(1);
    assert!(w.suspended.load(Ordering::SeqCst), "fullscreen: same tick");
    r.fake.s().sample.fullscreen = false;
    r.ticks(RESUME_HOLD_S);
    assert!(!w.suspended.load(Ordering::SeqCst), "resumed");
    r.fake.s().sample.game_foreground = true;
    r.ticks(1);
    assert!(w.suspended.load(Ordering::SeqCst), "game: same tick");
    assert!(!w.killed.load(Ordering::SeqCst));
}

#[test]
fn long_pause_never_kills() {
    let mut r = rig("long-pause");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(1);
    let w = r.fake.worker(0);
    r.fake.s().forced = false;
    r.fake.s().sample.game_foreground = true;
    r.ticks(2 * 3600);
    assert!(w.suspended.load(Ordering::SeqCst));
    assert_eq!(w.suspends.load(Ordering::SeqCst), 1);
    assert!(!w.killed.load(Ordering::SeqCst));
    assert_eq!(r.fake.spawned().len(), 1);
    r.fake.s().sample.game_foreground = false;
    r.ticks(START_HOLD_S);
    assert!(!w.suspended.load(Ordering::SeqCst));
    assert!(!w.killed.load(Ordering::SeqCst));
    assert_eq!(r.fake.spawned().len(), 1);
}

#[test]
fn interrupted_job_goes_to_the_back() {
    let mut r = rig("interrupted");
    r.fake.s().forced = true;
    let a = r.clip("game_2026-11-06_113000.mp4", 30);
    let b = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&a, &b]);
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![a.clone()]);
    r.event(Event::Failed {
        reason: "worker exited (code 3)".into(),
    });
    assert_eq!(r.entry(&a).unwrap().attempts, 1);
    assert_eq!(r.queued(), vec![b.clone(), a.clone()]);
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![a.clone(), b.clone()]);
    r.shrunk();
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![a.clone(), b.clone(), a.clone()]);
    r.event(Event::Failed {
        reason: "decode error".into(),
    });
    let e = r.entry(&a).unwrap();
    assert_eq!(e.attempts, SHRINK_MAX_ATTEMPTS);
    assert!(r.queued().is_empty());
    // Offered again (a new start), it is `GaveUp` and never runs.
    r.core.seen.clear();
    r.offer(&[&a]);
    r.ticks(3);
    assert_eq!(r.fake.spawned().len(), 3);
    let (s, m) = r.fake.stamp(&a).unwrap();
    let c = Candidate {
        file_name: "game_2026-11-06_113000.mp4".into(),
        age_secs: 1800,
        duration_100ns: 600_000_000,
        codec: SourceCodec::H264,
        bit_depth: 8,
        fragmented: false,
        marked: false,
        derived: false,
        attempts: lock(&r.core.store)
            .data
            .get_current(&clip_key("game_2026-11-06_113000.mp4"), s, m)
            .unwrap()
            .attempts,
        cloud_only: false,
        before_backfill: false,
    };
    assert_eq!(
        decide(&c, &r.fake.clone().caps()),
        Decision::Skip(Skip::GaveUp)
    );
}

#[test]
fn low_disk_waits() {
    let mut r = rig("low-disk");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    // 100 MB clip: needs about 85 MB plus the 1 GiB reserve.
    r.fake.s().free = GIB + 10_000_000;
    r.ticks(3);
    assert!(r.fake.spawned().is_empty());
    assert_eq!(
        r.core
            .shared
            .states
            .lock()
            .unwrap()
            .get(&clip_key("game_2026-11-06_110000.mp4")),
        Some(&JobState::Waiting(WAIT_DISK))
    );
    r.fake.s().free = 100 * GIB;
    r.ticks(1);
    assert_eq!(r.fake.spawned().len(), 1);
    match &r.fake.s().spawned[0] {
        Request::Shrink { min_free_bytes, .. } => assert_eq!(*min_free_bytes, GIB),
        other => panic!("{other:?}"),
    }
    // The worker stops itself for low disk space: not an attempt.
    r.event(Event::Failed {
        reason: "low disk space".into(),
    });
    assert!(r.entry(&p).is_none());
    assert_eq!(r.core.queue[0].attempts, 0);
    r.ticks(1);
    assert_eq!(r.fake.spawned().len(), 2);
}

#[test]
fn open_clip_not_swapped() {
    let mut r = rig("open-clip");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.core.handle(Msg::OpenClip(Some(p.clone())));
    r.ticks(1);
    r.shrunk();
    let part = shrink_part_path(&p);
    assert!(r.fake.s().swaps.is_empty());
    assert!(r.fake.s().files.contains_key(&part), "the part is kept");
    r.ticks(SWAP_RETRY_TICKS as u32 + 1);
    assert!(r.fake.s().swaps.is_empty());
    assert!(r.fake.s().replaced.is_empty());
    r.core.handle(Msg::OpenClip(None));
    assert_eq!(r.fake.s().swaps, vec![p.clone()]);
    assert_eq!(r.fake.s().replaced, vec![p.clone()]);
    assert!(matches!(
        r.entry(&p).unwrap().outcome,
        Outcome::Shrunk {
            from_bytes: 100_000_000,
            to_bytes: 60_000_000,
            crf: 32,
            ..
        }
    ));
    assert_eq!(r.core.shared.stats.lock().unwrap().0, 1);
}

#[test]
fn in_use_retry() {
    let mut r = rig("in-use");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.fake.s().swap_results = vec![Err(IN_USE.into())];
    r.ticks(1);
    r.shrunk();
    assert_eq!(r.fake.s().swaps.len(), 1);
    assert!(r.fake.s().replaced.is_empty());
    r.ticks(SWAP_RETRY_TICKS as u32 - 1);
    assert_eq!(r.fake.s().swaps.len(), 1, "retried too soon");
    r.ticks(1);
    assert_eq!(r.fake.s().swaps.len(), 2);
    assert_eq!(r.fake.s().replaced, vec![p.clone()]);
}

#[test]
fn forget_kills_running() {
    let mut r = rig("forget");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    let q = r.clip("game_2026-11-06_100500.mp4", 50);
    r.offer(&[&p, &q]);
    r.ticks(1);
    let w = r.fake.worker(0);
    let (tx, rx) = mpsc::channel();
    r.core.handle(Msg::Forget(p.clone(), tx));
    assert!(rx.try_recv().is_ok());
    assert!(w.killed.load(Ordering::SeqCst));
    assert!(r.core.run.is_none());
    assert!(r.fake.s().removed.contains(&shrink_part_path(&p)));
    assert_eq!(r.queued(), vec![q.clone()]);
    assert!(r.entry(&p).is_none(), "not an attempt");
    r.ticks(1);
    assert_eq!(r.fake.spawned(), vec![p.clone(), q.clone()]);
}

#[test]
fn disabled_never_spawns() {
    let mut r = rig_with("disabled", false);
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(START_HOLD_S + 10);
    assert!(r.fake.spawned().is_empty());
    // Turned on: it runs; turned off: the worker dies and its part goes.
    r.core.handle(Msg::Enabled(true));
    r.ticks(1);
    assert_eq!(r.fake.spawned().len(), 1);
    r.core.handle(Msg::Enabled(false));
    assert!(r.fake.worker(0).killed.load(Ordering::SeqCst));
    assert!(r.fake.s().removed.contains(&shrink_part_path(&p)));
    r.ticks(10);
    assert_eq!(r.fake.spawned().len(), 1);
    let (prefs, _) = prefs::load(&r.dir.join("prefs.json"));
    assert!(!prefs.shrink_clips);
    assert_eq!(prefs.shrink_since, Some(since()), "shrinkSince never moves");
}

#[test]
fn first_start_writes_shrink_since_once() {
    let dir = temp("since");
    let prefs_path = dir.join("prefs.json");
    let j = JobService::start_with(
        Box::new(Fake::default()),
        prefs_path.clone(),
        dir.join("shrink.json"),
        Arc::new(PathBuf::new),
    );
    let end = Instant::now() + Duration::from_secs(5);
    while !prefs_path.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    j.shutdown();
    let (p, trusted) = prefs::load(&prefs_path);
    assert!(trusted);
    assert!(p.shrink_clips);
    assert_eq!(p.shrink_since, Some(local_of_ms(NOW_MS)));
    let _ = fs::remove_dir_all(&dir);
}

/// The service on its own thread with a fake machine whose gate always runs.
fn service(test: &str) -> (JobService, Fake, PathBuf, PathBuf) {
    let dir = temp(test);
    let prefs_path = write_prefs(&dir, true);
    let fake = Fake::default();
    {
        let mut s = fake.s();
        s.free = 100 * GIB;
        s.forced = true;
    }
    let p = dir.join("game_2026-11-06_110000.mp4");
    fake.add(&p, 100_000_000, NOW_MS - 45 * MIN);
    let root = dir.clone();
    let j = JobService::start_with(
        Box::new(fake.clone()),
        prefs_path,
        dir.join("shrink.json"),
        Arc::new(move || root.clone()),
    );
    j.offer(vec![(p.clone(), 100_000_000, NOW_MS - 45 * MIN)]);
    let end = Instant::now() + Duration::from_secs(5);
    while fake.s().workers.is_empty() {
        assert!(Instant::now() < end, "no worker within 5 s");
        std::thread::sleep(Duration::from_millis(10));
    }
    // `current` is set right after the spawn returns.
    while lock(&j.shared.current).is_none() {
        assert!(Instant::now() < end, "no current worker");
        std::thread::sleep(Duration::from_millis(5));
    }
    (j, fake, p, dir)
}

#[test]
fn forget_through_the_service() {
    let (j, fake, p, dir) = service("forget-svc");
    let at = Instant::now();
    j.forget(&p);
    assert!(
        at.elapsed() <= Duration::from_millis(250),
        "{:?}",
        at.elapsed()
    );
    assert!(fake.worker(0).killed.load(Ordering::SeqCst));
    j.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shutdown_is_fast() {
    let (j, fake, _p, dir) = service("shutdown");
    let at = Instant::now();
    j.shutdown();
    assert!(
        at.elapsed() < Duration::from_millis(100),
        "{:?}",
        at.elapsed()
    );
    assert!(fake.worker(0).killed.load(Ordering::SeqCst));
    // No new worker after the exit began.
    let q = dir.join("game_2026-11-06_100000.mp4");
    fake.add(&q, 100_000_000, NOW_MS - 50 * MIN);
    j.offer(vec![(q, 100_000_000, NOW_MS - 50 * MIN)]);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.s().workers.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn progress_sets_the_state() {
    let mut r = rig("progress");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(1);
    r.event(Event::Progress {
        phase: Phase::Encode,
        done: 50,
        total: 100,
    });
    let key = clip_key("game_2026-11-06_110000.mp4");
    assert_eq!(
        r.core.shared.states.lock().unwrap().get(&key),
        Some(&JobState::Running { pct: 42 })
    );
    r.event(Event::Rejected {
        reason: "quality 93.10 below 95".into(),
        crf_tried: vec![32, 26],
    });
    assert_eq!(r.core.shared.states.lock().unwrap().get(&key), None);
    assert!(matches!(
        r.entry(&p).unwrap().outcome,
        Outcome::Rejected { .. }
    ));
    assert!(r.fake.s().removed.contains(&shrink_part_path(&p)));
}

#[test]
fn service_reports_through_its_methods() {
    let (j, fake, p, dir) = service("methods");
    let events: Arc<Mutex<Vec<JobEvent>>> = Arc::default();
    let sink = events.clone();
    j.set_listener(Some(Arc::new(move |e| lock(&sink).push(e))));
    let key = clip_key("game_2026-11-06_110000.mp4");
    assert_eq!(j.state_of(&key), Some(JobState::Running { pct: 0 }));
    assert!(j.enabled());
    assert_eq!(j.stats(), (0, 0));
    j.set_open_clip(None);
    j.set_enabled(false);
    assert!(!j.enabled());
    let end = Instant::now() + Duration::from_secs(5);
    while !fake.worker(0).killed.load(Ordering::SeqCst) {
        assert!(Instant::now() < end, "switch off did not kill the worker");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(j.state_of(&key), Some(JobState::Queued));
    j.shutdown();
    j.set_listener(None);
    let seen = lock(&events).clone();
    assert!(
        seen.iter().any(
            |e| matches!(e, JobEvent::Shrink { key: k, state: Some(JobState::Queued) } if *k == key)
        ),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            JobEvent::Overall {
                active: false,
                queued: 1,
                state: None
            }
        )),
        "{seen:?}"
    );
    let _ = (p, dir.clone());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn replaced_event_names_the_clip() {
    let mut r = rig("replaced-event");
    let events: Arc<Mutex<Vec<JobEvent>>> = Arc::default();
    let sink = events.clone();
    *lock(&r.core.shared.listener) = Some(Arc::new(move |e| lock(&sink).push(e)));
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(1);
    r.shrunk();
    let seen = lock(&events).clone();
    assert!(
        seen.iter().any(|e| matches!(
            e,
            JobEvent::Replaced { path, from: 100_000_000, to: 60_000_000 } if *path == p
        )),
        "{seen:?}"
    );
}

#[test]
fn exit_kill_is_not_an_attempt() {
    let mut r = rig("exit-kill");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.offer(&[&p]);
    r.ticks(1);
    // `shutdown` sets `down`; the killed worker's reader then reports end of stream.
    r.core.shared.down.store(true, Ordering::SeqCst);
    r.event(Event::Failed {
        reason: "worker exited (code 1)".into(),
    });
    assert!(r.entry(&p).is_none(), "the exit counted as an attempt");
    r.ticks(3);
    assert_eq!(r.fake.spawned().len(), 1);
}

fn listen(r: &Rig) -> Arc<Mutex<Vec<JobEvent>>> {
    let events: Arc<Mutex<Vec<JobEvent>>> = Arc::default();
    let sink = events.clone();
    *lock(&r.core.shared.listener) = Some(Arc::new(move |e| lock(&sink).push(e)));
    events
}

fn export_events(events: &Arc<Mutex<Vec<JobEvent>>>) -> Vec<ExportEvent> {
    lock(events)
        .iter()
        .filter_map(|e| match e {
            JobEvent::Export(x) => Some(x.clone()),
            _ => None,
        })
        .collect()
}

/// The export worker leaves a part that fits and reports `Exported`.
fn exported(r: &mut Rig, part: &Path) {
    r.fake.add(part, 9_000_000, NOW_MS);
    r.event(Event::Exported {
        out: part.to_owned(),
        bytes: 9_000_000,
        width: 1920,
        height: 1080,
        fps: 60,
        vmaf_mean: Some(82.0),
        attempts: 1,
    });
}

fn export_part_of(r: &Rig, i: usize) -> PathBuf {
    match &r.fake.s().spawned[i] {
        Request::Export { part, .. } => part.clone(),
        other => panic!("not an export: {other:?}"),
    }
}

#[test]
fn export_preempts_shrink() {
    let mut r = rig("export-preempts");
    let events = listen(&r);
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    let q = r.clip("game_2026-11-06_113000.mp4", 30);
    r.offer(&[&p]);
    r.ticks(1);
    assert!(r.core.run.is_some());
    r.core.handle(Msg::Export(q.clone()));
    let shrink = r.fake.worker(0);
    assert!(shrink.suspended.load(Ordering::SeqCst), "shrink kept running");
    let key = clip_key("game_2026-11-06_110000.mp4");
    assert_eq!(
        r.core.shared.states.lock().unwrap().get(&key),
        Some(&JobState::Paused {
            pct: 0,
            reason: PAUSE_EXPORT
        })
    );
    // The idle gate says run, but the export holds the shrink.
    r.ticks(3);
    assert!(shrink.suspended.load(Ordering::SeqCst));
    assert_eq!(r.fake.s().spawned.len(), 2);
    r.event(Event::Progress {
        phase: Phase::Encode,
        done: 370,
        total: 1000,
    });
    let part = export_part_of(&r, 1);
    assert_eq!(
        part.file_name().unwrap().to_str().unwrap(),
        "game_2026-11-06_113000_discord.mp4.part.mp4"
    );
    exported(&mut r, &part);
    assert!(!shrink.suspended.load(Ordering::SeqCst), "shrink not resumed");
    assert_eq!(
        r.core.shared.states.lock().unwrap().get(&key),
        Some(&JobState::Running { pct: 0 })
    );
    let out = r.dir.join("game_2026-11-06_113000_discord.mp4");
    assert_eq!(r.fake.s().exported, [(q.clone(), out.clone())]);
    let seen = export_events(&events);
    assert_eq!(
        seen,
        [
            ExportEvent::Started { src: q.clone() },
            ExportEvent::Progress {
                src: q.clone(),
                pct: 37
            },
            ExportEvent::Done {
                src: q,
                out,
                bytes: 9_000_000,
                rough: false
            },
        ]
    );
    assert!(r.core.export.is_none());
}

#[test]
fn second_export_refused() {
    let mut r = rig("export-second");
    let events = listen(&r);
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    let q = r.clip("game_2026-11-06_113000.mp4", 30);
    r.core.handle(Msg::Export(p.clone()));
    r.core.handle(Msg::Export(q.clone()));
    assert_eq!(r.fake.s().spawned.len(), 1);
    let seen = export_events(&events);
    assert!(
        seen.contains(&ExportEvent::Failed {
            src: q,
            message: EXPORT_BUSY.into()
        }),
        "{seen:?}"
    );
    // The first goes on; once it ends, another may start.
    let part = export_part_of(&r, 0);
    exported(&mut r, &part);
    r.core.handle(Msg::Export(p));
    assert_eq!(r.fake.s().spawned.len(), 2);
}

#[test]
fn export_spawns_below_normal() {
    let mut r = rig("export-prio");
    r.fake.s().forced = true;
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    let q = r.clip("game_2026-11-06_113000.mp4", 30);
    r.offer(&[&p]);
    r.ticks(1);
    r.core.handle(Msg::Export(q));
    assert_eq!(
        r.fake.s().priorities,
        [Priority::Idle, Priority::BelowNormal]
    );
}

#[test]
fn export_refusals_and_cancel() {
    let mut r = rig("export-refuse");
    let events = listen(&r);
    let long = r.clip("game_2026-11-06_100000.mp4", 120);
    r.fake.s().too_long.insert(long.clone());
    r.core.handle(Msg::Export(long.clone()));
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.fake.s().free = GIB;
    r.core.handle(Msg::Export(p.clone()));
    assert!(r.fake.s().spawned.is_empty());
    r.fake.s().free = 100 * GIB;
    r.core.handle(Msg::Export(p.clone()));
    let part = export_part_of(&r, 0);
    r.core.handle(Msg::CancelExport);
    assert!(r.fake.worker(0).killed.load(Ordering::SeqCst));
    assert!(r.fake.s().removed.contains(&part));
    // A failure the worker reports after the cancel is not shown twice.
    r.event(Event::Failed {
        reason: "worker exited (code 1)".into(),
    });
    let seen = export_events(&events);
    assert_eq!(
        seen,
        [
            ExportEvent::Refused {
                src: long,
                max_secs: 236
            },
            ExportEvent::Failed {
                src: p.clone(),
                message: EXPORT_NO_ROOM.into()
            },
            ExportEvent::Started { src: p.clone() },
            ExportEvent::Failed {
                src: p,
                message: EXPORT_CANCELLED.into()
            },
        ]
    );
}

#[test]
fn export_failure_deletes_the_part() {
    let mut r = rig("export-fail");
    let events = listen(&r);
    let p = r.clip("game_2026-11-06_110000.mp4", 45);
    r.core.handle(Msg::Export(p.clone()));
    let part = export_part_of(&r, 0);
    r.event(Event::Failed {
        reason: export::TOO_BIG.into(),
    });
    assert!(r.fake.s().removed.contains(&part));
    assert!(r.fake.s().exported.is_empty());
    assert_eq!(
        export_events(&events).last(),
        Some(&ExportEvent::Failed {
            src: p,
            message: export::TOO_BIG.into()
        })
    );
}

#[test]
fn shutdown_kills_the_export() {
    let (j, fake, p, dir) = service("export-shutdown");
    let wait_for = |n: usize| {
        let end = Instant::now() + Duration::from_secs(5);
        while fake.s().workers.len() < n || lock(&j.shared.export).is_none() {
            assert!(Instant::now() < end, "no export worker");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    j.export(p.clone());
    wait_for(2);
    j.cancel_export();
    let end = Instant::now() + Duration::from_secs(5);
    while !fake.worker(1).killed.load(Ordering::SeqCst) || lock(&j.shared.export).is_some() {
        assert!(Instant::now() < end, "cancel did not kill the export");
        std::thread::sleep(Duration::from_millis(5));
    }
    j.export(p);
    wait_for(3);
    let at = Instant::now();
    j.shutdown();
    assert!(at.elapsed() < Duration::from_millis(100));
    assert!(fake.worker(2).killed.load(Ordering::SeqCst));
    let _ = fs::remove_dir_all(&dir);
}
