//! System-audio capture that can leave one app out of the mix, or keep only one in.
//! Port of `AudioLoopback.cs`.
//!
//! With a pid it activates Windows' process-loopback virtual device (Win10 2004+):
//! exclude mode drops that app's tree (Discord and its voice children, typically),
//! include mode captures nothing but it (the captured game, keeping virtual-mixer mic
//! re-renders out). With pid 0 it captures the default render endpoint whole. PCM is
//! encoded to AAC on the fly through a Media Foundation sink writer, one file per
//! buffer segment; silence is synthesized whenever the system renders nothing,
//! because loopback delivers no packets then and the AAC timeline must stay
//! continuous. The default microphone, when opted in, is mixed into that same stream.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dejavu_core::audio_math::{
    self as am, AUDCLNT_BUFFERFLAGS_SILENT, BITS_PER_SAMPLE, BLOCK_ALIGN, BYTES_PER_SEC, CHANNELS,
    MicRing, PaceAction, RATE,
};
use dejavu_core::log;
use windows::Win32::Foundation::{E_POINTER, ERROR_TIMEOUT, HMODULE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, EDataFlow,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFSinkWriter, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateSinkWriterFromURL,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::LibraryLoader::GetProcAddress;
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{
    Error, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Ref, Result, implement, s, w,
};

use crate::com::{self, MtaSend, spawn_mta};
use crate::mf::{self, hr_text};

/// Activation wait for the process-loopback virtual device.
const ACTIVATION_WAIT: Duration = Duration::from_secs(5);
/// How long `Drop` waits for the pump before abandoning the segment.
const PUMP_JOIN: Duration = Duration::from_secs(2);
/// Shared-mode buffer: 200 ms in 100 ns units.
const BUFFER_100NS: i64 = 2_000_000;

/// The code carried by the activation-timeout error, so its text is reported alone.
const TIMEOUT_HR: HRESULT = ERROR_TIMEOUT.to_hresult();

/// An error's text for the log: the bare message for our own timeout (as 1.4's
/// `TimeoutException`), `0xHHHHHHHH message` for everything else.
fn error_text(e: Error) -> String {
    if e.code() == TIMEOUT_HR {
        e.message()
    } else {
        hr_text(e)
    }
}

/// A live capture writing one AAC file. Dropping it stops the capture and finalizes
/// the file (1.4's `Dispose`).
pub struct AudioLoopback {
    route: String,
    client: Option<MtaSend<IAudioClient>>,
    mic_client: Option<MtaSend<IAudioClient>>,
    state: Arc<Mutex<MtaSend<Pump>>>,
    stopping: Arc<AtomicBool>,
    pump: Option<JoinHandle<()>>,
    finalized: bool,
}

impl AudioLoopback {
    /// `None` when audio capture is unavailable; the caller records silent video. The
    /// reason is logged as `audio unavailable: {msg}`. With `include_only` the pid's
    /// tree is the whole mix instead of the one part left out ("captured app audio
    /// only"). `system` off with `mic` on records the microphone alone. Never panics.
    pub fn try_start(
        path: &Path,
        pid: u32,
        include_only: bool,
        system: bool,
        mic: bool,
    ) -> Option<AudioLoopback> {
        match dejavu_core::panic::contained("audio start", || {
            Self::start(path, pid, include_only, system, mic)
        }) {
            Some(Ok(a)) => Some(a),
            Some(Err(e)) => {
                // The reason must reach the log: a silent audio failure in the field is
                // undiagnosable from "my clips have no sound".
                log::write(&format!("audio unavailable: {}", error_text(e)));
                None
            }
            None => None,
        }
    }

    /// How this capture is actually wired, for the log: audio bug reports are
    /// unreadable without knowing which path a session used.
    pub fn route(&self) -> &str {
        &self.route
    }

    fn start(
        path: &Path,
        pid: u32,
        include_only: bool,
        system: bool,
        mic: bool,
    ) -> Result<AudioLoopback> {
        mf::ensure_started()?;

        // Device first, writer last: activation is the step that fails on machines with
        // no working endpoint, and creating the sink writer before it leaked one writer
        // plus one locked zero-byte aud_*.mp4 per segment, forever, on those boxes.
        let mut route;
        let mut client = None;
        let mut capture = None;
        if system {
            // Per-app routing (SteelSeries Sonar/GG, Windows' per-app output devices)
            // moves the app's session to its own endpoint, where the process-loopback
            // virtual device hears NOTHING. The endpoint hosting the app's session is the
            // truth: on routed setups its mix IS the app, and only when the app shares
            // the default device is the include-tree VAD both correct and necessary.
            let session = if pid > 0 && include_only {
                find_session_device(pid)?
            } else {
                None
            };
            let chosen = am::choose_route(pid, include_only, true, session.as_ref().map(|s| s.1));
            let c = match chosen.path {
                Some(am::Path::RoutedDevice) => match &session {
                    Some((device, _)) => activate_device(device)?,
                    None => return Err(E_POINTER.into()),
                },
                Some(am::Path::ProcessLoopback { pid, include }) => {
                    activate_process_loopback(pid, include)?
                }
                Some(am::Path::DefaultEndpoint) | None => activate_default(eRender)?,
            };
            drop(session);
            capture = Some(initialize_capture(&c, chosen.flags)?);
            client = Some(c);
            route = chosen.label;
        } else {
            route = am::choose_route(pid, include_only, false, None).label;
        }

        let mut mic_client = None;
        let mut mic_capture = None;
        let mut ring = None;
        if mic {
            let opened = activate_default(eCapture).and_then(|c| {
                let cap = initialize_capture(&c, am::mic_flags())?;
                Ok((c, cap))
            });
            match opened {
                Ok((c, cap)) => {
                    mic_client = Some(c);
                    mic_capture = Some(cap);
                    ring = Some(MicRing::new());
                    if system {
                        route.push_str(" + microphone");
                    }
                }
                // The mic is the extra: a missing one, or Windows' privacy switch denying
                // desktop apps, must not cost the clip its game audio.
                Err(e) if system => {
                    log::write(&format!("microphone unavailable: {}", error_text(e)));
                }
                Err(e) => return Err(e),
            }
        }

        // Same throttling opt-out as every other writer in the app: the resync path
        // can burst a second of silence at a time.
        let attrs = mf::sink_writer_attrs(false, None, false);
        let writer: IMFSinkWriter =
            unsafe { MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)? };
        let ch = CHANNELS as u32;
        let bits = BITS_PER_SAMPLE as u32;
        let aac = mf::create_audio_type(&MFAudioFormat_AAC, RATE, ch, bits, 24000, 0)?;
        let pcm = mf::create_audio_type(
            &MFAudioFormat_PCM,
            RATE,
            ch,
            bits,
            BYTES_PER_SEC,
            BLOCK_ALIGN as u32,
        )?;
        let stream = unsafe { writer.AddStream(&aac)? };
        unsafe {
            writer.SetInputMediaType(stream, &pcm, None)?;
            writer.BeginWriting()?;
        }

        if let Some(c) = &client {
            unsafe { c.Start()? };
        }
        if let Some(c) = &mic_client {
            unsafe { c.Start()? };
        }

        let state = Arc::new(Mutex::new(MtaSend(Pump {
            writer,
            stream,
            capture,
            mic_capture,
            ring,
            mix: Vec::new(),
            mic_in: Vec::new(),
            written: 0,
            base: 0,
            synth: 0,
            device_error_logged: false,
            mic_error_logged: false,
            clock: Instant::now(),
        })));
        let stopping = Arc::new(AtomicBool::new(false));
        let pump = {
            let state = Arc::clone(&state);
            let stopping = Arc::clone(&stopping);
            spawn_mta("DejaVu audio pump", move || run_pump(&state, &stopping))
        };

        Ok(AudioLoopback {
            route,
            client: client.map(MtaSend),
            mic_client: mic_client.map(MtaSend),
            state,
            stopping,
            pump: Some(pump),
            finalized: false,
        })
    }
}

impl Drop for AudioLoopback {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        self.stopping.store(true, Ordering::SeqCst);

        let pump = self.pump.take();
        let deadline = Instant::now() + PUMP_JOIN;
        let stopped = match &pump {
            Some(h) => {
                while !h.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                h.is_finished()
            }
            None => true,
        };
        if !stopped {
            // The pump is wedged inside a call to a dead device; finalizing or releasing
            // the writer under it is an access violation waiting to happen. A bounded,
            // logged leak beats a crash.
            log::write("audio pump did not stop; abandoning this audio segment");
            std::mem::forget(pump);
            std::mem::forget(Arc::clone(&self.state));
            std::mem::forget(self.client.take());
            std::mem::forget(self.mic_client.take());
            return;
        }
        if let Some(h) = pump {
            let _ = h.join();
        }

        let mut guard = com::lock(&self.state);
        let p = &mut guard.0;
        // Without system audio every frame is synthesized by design; nothing to report.
        if let Some(percent) = am::silence_report(p.synth, p.written, p.capture.is_some()) {
            log::write(&format!(
                "audio was {percent}% synthesized silence this segment"
            ));
        }

        let finish = (|| -> Result<()> {
            if let Some(c) = &self.client {
                let _ = unsafe { c.0.Stop() };
            }
            if let Some(c) = &self.mic_client {
                let _ = unsafe { c.0.Stop() };
            }
            p.drain(true)?;
            p.drain(false)?;
            unsafe { p.writer.Finalize() }
        })();
        // A torn-down device mid-capture: the file holds whatever was written.
        let _ = finish;
        // The pump state (writer, capture services) and the clients release as the
        // fields drop.
    }
}

/// Everything the pump thread touches. Pump thread only while it runs; `Drop` takes
/// it back after the join.
struct Pump {
    writer: IMFSinkWriter,
    stream: u32,
    capture: Option<IAudioCaptureClient>,
    mic_capture: Option<IAudioCaptureClient>,
    /// Interleaved mic samples not yet mixed; `Some` exactly when the mic opened.
    ring: Option<MicRing>,
    mix: Vec<i16>,
    mic_in: Vec<i16>,
    written: i64,
    base: i64,
    synth: i64,
    device_error_logged: bool,
    mic_error_logged: bool,
    clock: Instant,
}

fn run_pump(state: &Mutex<MtaSend<Pump>>, stopping: &AtomicBool) {
    while !stopping.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));
        let mut guard = com::lock(state);
        if let Err(e) = guard.0.tick() {
            // Disk full, an MFT dying after device loss: the video pump survives its
            // failures, and this thread must not take the process with it either.
            log::write(&format!("audio pump stopped: {}", hr_text(e)));
            return;
        }
    }
}

impl Pump {
    fn tick(&mut self) -> Result<()> {
        // Mic first, so the frames written next have its newest samples to mix.
        self.drain(true)?;
        self.drain(false)?;

        // Loopback goes quiet when nothing renders; keep the timeline continuous.
        match am::pace(self.clock.elapsed().as_secs_f64(), self.written, self.base) {
            PaceAction::Resync(deficit) => {
                // The thread itself was suspended (sleep/resume, hibernate): filling the
                // whole gap wrote hours of silence at 100x real time and shoved every
                // later segment's timeline forward. Resync instead.
                log::write(&format!(
                    "audio resync after a {} s gap",
                    deficit / RATE as i64
                ));
                self.clock = Instant::now();
                self.base = self.written;
            }
            PaceAction::Write(n) => {
                self.synth += n;
                self.write_frames(None, n)?;
            }
            PaceAction::None => {}
        }
        Ok(())
    }

    /// Reads every pending packet from one source. Device failures are logged once
    /// and end the drain; only a writer failure is returned.
    fn drain(&mut self, mic: bool) -> Result<()> {
        let source = if mic {
            self.mic_capture.clone()
        } else {
            self.capture.clone()
        };
        let Some(source) = source else {
            return Ok(());
        };
        loop {
            let packet = match unsafe { source.GetNextPacketSize() } {
                Ok(p) => p,
                Err(e) => {
                    self.device_error("GetNextPacketSize", e.code(), mic);
                    return Ok(());
                }
            };
            if packet == 0 {
                return Ok(());
            }

            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if let Err(e) =
                unsafe { source.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
            {
                self.device_error("GetBuffer", e.code(), mic);
                return Ok(());
            }

            if frames == 0 {
                // A phantom packet (driver reports a size it cannot hand over) would
                // otherwise spin this loop at 100% CPU.
                let _ = unsafe { source.ReleaseBuffer(0) };
                return Ok(());
            }

            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT != 0 || data.is_null();
            let bytes = (!silent).then(|| unsafe {
                std::slice::from_raw_parts(
                    data as *const u8,
                    frames as usize * BLOCK_ALIGN as usize,
                )
            });
            let written = if mic {
                self.queue_mic(bytes, frames as usize);
                Ok(())
            } else {
                self.write_frames(bytes, frames as i64)
            };
            let _ = unsafe { source.ReleaseBuffer(frames) };
            written?;
        }
    }

    /// Once per instance and source: a dead device (unplugged, default switched,
    /// driver restart) fails every call until the next segment builds a fresh capture.
    fn device_error(&mut self, call: &str, hr: HRESULT, mic: bool) {
        let logged = if mic {
            &mut self.mic_error_logged
        } else {
            &mut self.device_error_logged
        };
        if !*logged {
            *logged = true;
            log::write(&am::device_error_message(mic, call, hr.0));
        }
    }

    fn queue_mic(&mut self, bytes: Option<&[u8]>, frames: usize) {
        let Some(ring) = self.ring.as_mut() else {
            return;
        };
        match bytes {
            None => ring.queue(None, frames),
            Some(b) => {
                self.mic_in.clear();
                self.mic_in
                    .extend(b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)));
                ring.queue(Some(&self.mic_in), frames);
            }
        }
    }

    /// Writes `frames` frames of system audio (`None` = silence), with the mic mixed
    /// in when it is open.
    fn write_frames(&mut self, bytes: Option<&[u8]>, frames: i64) -> Result<()> {
        if frames <= 0 {
            return Ok(());
        }
        let Some(ring) = self.ring.as_mut() else {
            return self.emit(bytes, frames);
        };

        let samples = frames as usize * CHANNELS as usize;
        self.mix.clear();
        match bytes {
            None => self.mix.resize(samples, 0),
            Some(b) => self.mix.extend(
                b[..samples * 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes(*c)),
            ),
        }
        ring.mix_into(&mut self.mix);

        let mix = std::mem::take(&mut self.mix);
        // SAFETY: an i16 slice viewed as its little-endian bytes (x64 only).
        let raw = unsafe { std::slice::from_raw_parts(mix.as_ptr() as *const u8, mix.len() * 2) };
        let r = self.emit(Some(raw), frames);
        self.mix = mix;
        r
    }

    fn emit(&mut self, data: Option<&[u8]>, frames: i64) -> Result<()> {
        mf::write_pcm(
            &self.writer,
            self.stream,
            data,
            (frames * BLOCK_ALIGN as i64) as u32,
            am::ts_100ns(self.written),
            am::ts_100ns(frames),
        )?;
        self.written += frames;
        Ok(())
    }
}

// ---- activation ----

/// `IAudioClient::Initialize` for our fixed PCM format, then its capture service.
fn initialize_capture(client: &IAudioClient, flags: u32) -> Result<IAudioCaptureClient> {
    #[repr(C, align(8))]
    struct Format([u8; 18]);
    let format = Format(am::waveformatex());
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_100NS,
            0,
            format.0.as_ptr() as *const WAVEFORMATEX,
            None,
        )?;
        client.GetService()
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn activate_default(flow: EDataFlow) -> Result<IAudioClient> {
    let device = unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole)? };
    activate_device(&device)
}

fn activate_device(device: &IMMDevice) -> Result<IAudioClient> {
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivateHandler {
    done: mpsc::Sender<()>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivateHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> Result<()> {
        // A system thread: join the MTA as every COM callback here does. Sending on
        // the channel is all it does; the waiter reads the result.
        let _com = com::ComGuard::mta();
        let _ = self.done.send(());
        Ok(())
    }
}

impl IAgileObject_Impl for ActivateHandler_Impl {}

type ActivateAsync = unsafe extern "system" fn(
    path: PCWSTR,
    riid: *const GUID,
    params: *const PROPVARIANT,
    handler: *mut c_void,
    operation: *mut *mut c_void,
) -> HRESULT;

/// `ActivateAudioInterfaceAsync`, resolved from the System32 mmdevapi at run time so
/// no import resolves through the exe folder before `pin_system_dlls` runs.
fn activate_async() -> Result<ActivateAsync> {
    static MODULE: OnceLock<std::result::Result<isize, HRESULT>> = OnceLock::new();
    let module = MODULE.get_or_init(|| {
        crate::dll::load_system("mmdevapi.dll")
            .map(|h| h.0 as isize)
            .map_err(|e| e.code())
    });
    let module = HMODULE(module.map_err(Error::from)? as *mut c_void);
    let f = unsafe { GetProcAddress(module, s!("ActivateAudioInterfaceAsync")) }
        .ok_or_else(Error::from_thread)?;
    // SAFETY: the documented signature of ActivateAudioInterfaceAsync.
    Ok(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, ActivateAsync>(f) })
}

fn activate_process_loopback(pid: u32, include: bool) -> Result<IAudioClient> {
    let activate = activate_async()?;

    // AUDIOCLIENT_ACTIVATION_PARAMS and the PROPVARIANT pointing at it live on the
    // heap so a timed-out activation can leak them. The PROPVARIANT does not own the
    // blob and must never reach PropVariantClear, which the windows crate's
    // `Drop for PROPVARIANT` calls: that frees `params` under the Box that owns it
    // (measured: heap corruption on the next free). Hence `ManuallyDrop`.
    let params: Box<[u8; 12]> = Box::new(am::activation_params(pid, include));
    let mut variant: Box<ManuallyDrop<PROPVARIANT>> =
        Box::new(ManuallyDrop::new(PROPVARIANT::default()));
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: params.len() as u32,
            pBlobData: params.as_ptr() as *mut u8,
        };
    }

    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivateHandler { done: tx }.into();
    let mut raw = std::ptr::null_mut();
    unsafe {
        activate(
            w!("VAD\\Process_Loopback"),
            &IAudioClient::IID,
            &**variant,
            handler.as_raw(),
            &mut raw,
        )
        .ok()?;
    }
    if raw.is_null() {
        return Err(E_POINTER.into());
    }
    let operation = unsafe { IActivateAudioInterfaceAsyncOperation::from_raw(raw) };

    if rx.recv_timeout(ACTIVATION_WAIT).is_err() {
        // The service may still be reading the params blob: leak its bytes deliberately
        // rather than free memory under a live async operation.
        Box::leak(params);
        Box::leak(variant);
        std::mem::forget(handler);
        return Err(Error::new(
            TIMEOUT_HR,
            "Audio interface activation timed out.",
        ));
    }

    let mut hr = HRESULT(0);
    let mut activated: Option<IUnknown> = None;
    unsafe { operation.GetActivateResult(&mut hr, &mut activated)? };
    hr.ok()?;
    activated.ok_or_else(|| Error::from(E_POINTER))?.cast()
}

fn device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        if id.is_null() {
            return None;
        }
        let s = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const c_void));
        s
    }
}

/// Every session owner pid on `device`. An activation or enumerator failure is an
/// empty list; a failed count is an error (as 1.4's `Mf.Check`).
fn session_pids(device: &IMMDevice) -> Result<Vec<u32>> {
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
    else {
        return Ok(Vec::new());
    };
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
        return Ok(Vec::new());
    };
    let count = unsafe { sessions.GetCount()? };
    let mut pids = Vec::new();
    for i in 0..count {
        let Ok(session) = (unsafe { sessions.GetSession(i) }) else {
            continue;
        };
        if let Ok(details) = session.cast::<IAudioSessionControl2>()
            && let Ok(owner) = unsafe { details.GetProcessId() }
        {
            pids.push(owner);
        }
    }
    Ok(pids)
}

/// The active render device hosting an audio session owned by `pid` (in any session
/// state), and whether it is the default device; `None` when no live session exists
/// or enumeration fails. Virtual mixers assign apps their own endpoints; the session
/// table is the only place that routing is visible. Only a failure to create the
/// device enumerator is an error, as in 1.4.
fn find_session_device(pid: u32) -> Result<Option<(IMMDevice, bool)>> {
    let enumerator = enumerator()?;
    let search = || -> Result<Option<(IMMDevice, bool)>> {
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d));
        let Ok(devices) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
        else {
            return Ok(None);
        };
        let count = unsafe { devices.GetCount()? };
        for i in 0..count {
            let Ok(device) = (unsafe { devices.Item(i) }) else {
                continue;
            };
            if session_pids(&device)?.contains(&pid) {
                let is_default = device_id(&device) == default_id;
                return Ok(Some((device, is_default)));
            }
        }
        Ok(None)
    };
    // Enumeration is best-effort; the caller falls back to process loopback.
    Ok(search().unwrap_or(None))
}

/// Diagnostic: every active render device and the pids with sessions on it, one
/// `dump_line` per device, joined with `\r\n`. This table is the ground truth
/// per-app routing hides in. A failure is reported as the text of the error.
pub fn dump_audio_sessions() -> String {
    let run = || -> Result<String> {
        let enumerator = enumerator()?;
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| device_id(&d));
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { devices.GetCount()? };
        let mut lines = Vec::new();
        for i in 0..count {
            let Ok(device) = (unsafe { devices.Item(i) }) else {
                continue;
            };
            let id = device_id(&device);
            let pids: Vec<(u32, Option<String>)> = session_pids(&device)?
                .into_iter()
                .map(|pid| (pid, crate::native::process_name(pid)))
                .collect();
            lines.push(am::dump_line(id.as_deref(), id == default_id, &pids));
        }
        Ok(lines.join("\r\n"))
    };
    run().unwrap_or_else(|e| format!("audio session dump failed: {}", hr_text(e)))
}
