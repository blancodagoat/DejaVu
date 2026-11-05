//! The capture engine: frames go straight from the GPU into a Media Foundation sink
//! writer with hardware transforms. Port of `CaptureEngine.cs`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use dejavu_core::capture_math::{Codec, ErrorLatch, pick_codec, poisons_av1};
use dejavu_core::log;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::MFVideoFormat_AV1;

use crate::com::{MtaSend, lock, lock_for, spawn_mta};
use crate::mf::{self, hr_text};
use device::GpuDevice;
use sink::Sink;
use wgc::{Frame, Wgc};

pub mod device;
pub mod sink;
mod wgc;

// The probe proves the machine has an AV1 encoder and decoder, not that the
// fragmented-MP4 sink can write what that encoder produces. Some stacks accept the
// sink writer, then fail every sample (#7). One failure poisons AV1 for the process.
static AV1_REJECTED: AtomicBool = AtomicBool::new(false);

/// Probed once: a hardware AV1 encoder AND an AV1 decoder. Saves are decode-verified,
/// and Win10 has no in-box AV1 decoder even on GPUs that encode it.
pub fn av1_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        mf::ensure_started().is_ok()
            && mf::has_hardware_encoder(&MFVideoFormat_AV1)
            && mf::has_decoder(&MFVideoFormat_AV1)
    })
}

/// True once AV1 has failed in this process; never reset.
pub fn av1_rejected() -> bool {
    AV1_REJECTED.load(Ordering::SeqCst)
}

pub(crate) fn reject_av1() {
    AV1_REJECTED.store(true, Ordering::SeqCst);
}

/// How long a rotation waits for the writer lock before calling the engine dead.
/// Rotation blocks on the previous segment's finalize, normally ~250 ms.
const ROTATE_WAIT: Duration = Duration::from_secs(3);

/// What to capture: a monitor (`HMONITOR`) or a window (`HWND`), as `isize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Monitor(isize),
    Window(isize),
}

/// The state frame callbacks share with the engine's owner. Frame sources hold it
/// only weakly, so dropping the engine tears everything down.
struct Inner {
    sink: Mutex<MtaSend<Sink>>,
    // Outside the sink lock: the size check and `fail` trip it without the writer.
    latch: Mutex<ErrorLatch>,
    // Mirrors of the sink's counters, readable without waiting on a busy writer.
    frames: AtomicU32,
    av1: AtomicBool,
    width: u32,
    height: u32,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
}

impl Inner {
    fn sync(&self, sink: &Sink) {
        self.frames
            .store(sink.frames_in_segment(), Ordering::SeqCst);
        self.av1.store(sink.codec() == Codec::Av1, Ordering::SeqCst);
    }

    fn codec(&self) -> Codec {
        if self.av1.load(Ordering::SeqCst) {
            Codec::Av1
        } else {
            Codec::H264
        }
    }

    fn on_frame(&self, frame: Result<Frame, String>) {
        let frame = match frame {
            Ok(f) => f,
            Err(e) => return self.fail("surface-access", e),
        };
        // A resized window (or changed display mode) delivers frames at a new size;
        // CopyResource silently no-ops on mismatched textures and the clip freezes
        // while looking healthy. Surface it through the error path: the restart
        // rebuilds the engine at the new size.
        if (frame.width, frame.height) != (self.width as i32, self.height as i32) {
            let first = lock(&self.latch).trip();
            if first {
                (self.on_error)(format!(
                    "capture size changed to {}x{}",
                    frame.width, frame.height
                ));
            }
            return;
        }
        self.write(&frame.texture, frame.time);
    }

    /// The write path every frame source shares. `fail` runs after the guard is gone.
    fn write(&self, texture: &ID3D11Texture2D, now: i64) {
        let result = {
            let mut g = lock(&self.sink);
            let r = g.0.write_frame(texture, now);
            self.sync(&g.0);
            r
        };
        if let Err((stage, msg)) = result {
            self.fail(stage, msg);
        }
    }

    fn fail(&self, stage: &str, msg: String) {
        // An AV1 stream that dies before its first sample lands is not a glitch: the
        // sink cannot write this encoder's headers, and every rebuilt engine fails
        // identically (#7). Poison AV1 so the restart comes back on H264. Mid-stream
        // failures are device losses, not codec mismatches; those are left alone.
        let frames = self.frames.load(Ordering::SeqCst);
        if poisons_av1(self.codec(), frames, av1_rejected()) {
            reject_av1();
            log::write("AV1 failed before its first sample; H264 for the rest of this session");
        }
        let first = lock(&self.latch).trip();
        if first {
            log::write(&format!("engine error detail ({stage}): {msg}"));
            (self.on_error)(format!("{stage}: {msg}"));
        }
    }
}

/// Windows.Graphics.Capture frames straight into the sink writer. The writer rotates
/// between segment files without stopping capture, so a seam costs one frame at most.
pub struct CaptureEngine {
    // Option so `drop` can stop frame delivery before anything else.
    wgc: Option<MtaSend<Wgc>>,
    inner: Arc<Inner>,
    _gpu: MtaSend<GpuDevice>,
}

impl CaptureEngine {
    /// `duplicate` asks for the Desktop Duplication source on a monitor target; it is
    /// not wired yet, so every target captures through WGC.
    pub fn new(
        target: Target,
        fps: u32,
        quality: u32,
        duplicate: bool,
        on_error: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<CaptureEngine, String> {
        let _ = duplicate;
        let gpu = GpuDevice::create()?;
        let codec = pick_codec(av1_available(), av1_rejected());
        let item = wgc::create_item(&target).map_err(hr_text)?;
        let size = item.Size().map_err(hr_text)?;
        if size.Width < 2 || size.Height < 2 {
            return Err("The capture target has no visible size (minimized window?).".into());
        }
        let (width, height) = (size.Width as u32, size.Height as u32);
        let sink = Sink::new(&gpu, width, height, fps, quality, codec)?;
        let inner = Arc::new(Inner {
            sink: Mutex::new(MtaSend(sink)),
            latch: Mutex::new(ErrorLatch::default()),
            frames: AtomicU32::new(0),
            av1: AtomicBool::new(codec == Codec::Av1),
            width,
            height,
            on_error,
        });
        // Weak: pool -> handler -> state would otherwise be a cycle, Drop would never
        // run, and every restart would leak a live capture session.
        let weak = Arc::downgrade(&inner);
        let wgc = Wgc::new(&gpu.winrt, &item, size, move |frame| {
            if let Some(inner) = weak.upgrade() {
                inner.on_frame(frame);
            }
        })
        .map_err(hr_text)?;
        Ok(CaptureEngine {
            wgc: Some(MtaSend(wgc)),
            inner,
            _gpu: MtaSend(gpu),
        })
    }

    /// Opens the first segment and starts frame delivery.
    pub fn start(&self, path: &Path) -> Result<(), String> {
        {
            let mut g = lock(&self.inner.sink);
            g.0.create_writer(path)?;
            g.0.reset_segment();
            self.inner.sync(&g.0);
            lock(&self.inner.latch).reset();
        }
        if let Some(w) = &self.wgc {
            w.0.start().map_err(hr_text)?;
        }
        Ok(())
    }

    /// Swaps to the next segment file without stopping capture: the new writer is
    /// live before the old one finalizes on a worker thread. `on_finalized` gets the
    /// old segment's frame count, even when its Finalize fails.
    pub fn rotate(
        &self,
        next: &Path,
        on_finalized: Box<dyn FnOnce(u32) + Send>,
    ) -> Result<(), String> {
        // Bounded, unlike the other holders of this lock: a WriteSample that never
        // returns keeps it forever, and rotation runs while the buffer's own lock is
        // held, so an unbounded wait froze the whole buffer, save and exit included
        // (#5). Failing hands the engine to the caller's restart machinery.
        let Some(mut g) = lock_for(&self.inner.sink, ROTATE_WAIT) else {
            return Err("the encoder stopped responding".into());
        };
        let sink = &mut g.0;
        let frames = sink.frames_in_segment();
        let old = sink.take_writer();
        if let Err(e) = sink.create_writer(next) {
            sink.restore_writer(old);
            self.inner.sync(sink);
            return Err(e);
        }
        sink.reset_segment();
        self.inner.sync(sink);
        // One report per segment, not per engine: without the reset, an engine that
        // errored once cycles on mute until something else kills it.
        lock(&self.inner.latch).reset();
        drop(g);

        if let Some(old) = old {
            let inner = self.inner.clone();
            let old = MtaSend(old);
            spawn_mta("DejaVu finalize", move || {
                let old = old;
                {
                    // Under the lock: Finalize while another thread is inside
                    // WriteSample deadlocks in Media Foundation. Frames arriving during
                    // the ~200 ms of finalization briefly wait; no seconds are lost.
                    let _g = lock(&inner.sink);
                    Sink::finalize(old.0);
                }
                on_finalized(frames);
            });
        }
        Ok(())
    }

    /// Finalizes the current segment. Blocking; frames keep arriving until drop and
    /// are discarded with no writer.
    pub fn stop(&self) {
        let mut g = lock(&self.inner.sink);
        if let Some(w) = g.0.take_writer() {
            Sink::finalize(w);
        }
    }

    /// Frames written to the current segment file so far.
    pub fn frames_in_segment(&self) -> u32 {
        self.inner.frames.load(Ordering::SeqCst)
    }

    pub fn codec(&self) -> Codec {
        self.inner.codec()
    }

    /// True when frames come from Desktop Duplication rather than WGC.
    pub fn using_duplication(&self) -> bool {
        false
    }

    #[doc(hidden)]
    pub fn inner_weak(&self) -> Weak<impl Send + Sync + use<>> {
        Arc::downgrade(&self.inner)
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        // Frame delivery first: finalizing a writer that another thread is still
        // writing into deadlocks in Media Foundation.
        drop(self.wgc.take());
        self.stop();
        // The sample allocator is uninitialized and released when the last `Inner`
        // reference goes (`Sink::drop`), after any in-flight frame callback.
    }
}
