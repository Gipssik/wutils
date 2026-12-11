//! The mic enhancer's level meter and "listen to myself".
//!
//! The processing itself happens in Windows' audio engine (the APO in
//! `wutils_apo.dll`). Here we only record the microphone the way any app does:
//! normally (after the effect: the "Out" meter and what "listen to myself"
//! plays) and, when the mic supports it, in RAW mode, which bypasses stream
//! effects (the "In" meter).
//!
//! An open capture stream lights Windows' "microphone in use" indicator, so the
//! app runs this only while something shows or plays it — the Microphone page
//! is on screen, or listening is on.
//!
//! One worker thread owns every COM object; `apply` hands it the mic to record
//! (`None` stops). A lost device is retried every couple of seconds. Streams
//! use `AUTOCONVERTPCM` at 48 kHz mono float; the speakers run on another
//! clock, so the listen output keeps a small cushion (`TARGET_MS`) and drops or
//! pads audio when drift pushes it outside `LOW_MS`..`MAX_MS`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDCLNT_STREAMOPTIONS_RAW,
    AudioCategory_Other, AudioClientProperties, IAudioCaptureClient, IAudioClient, IAudioClient2, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, STGM_READ};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BOOL;
use windows::core::{GUID, HSTRING, Interface, Result};

use crate::audiodev::{self, Flow};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Off,
    Running,
    /// The microphone isn't connected (or couldn't be opened).
    NoSource,
}

const RATE: u32 = 48_000;
/// `WAVE_FORMAT_IEEE_FLOAT` (mmreg.h).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const FRAMES_PER_MS: u32 = RATE / 1000;
/// Listen cushion: the queue is topped up to this after an underrun…
const TARGET_MS: u32 = 20;
/// …padded with silence when it drops below this…
const LOW_MS: u32 = 4;
/// …and trimmed back to `TARGET_MS` when drift lets it grow past this.
const MAX_MS: u32 = 45;
/// 100-ns units.
const RENDER_BUFFER_HNS: i64 = 1_000_000;
const CAPTURE_BUFFER_HNS: i64 = 200_000;
const RETRY: Duration = Duration::from_secs(2);
/// `PKEY_AudioDevice_RawProcessingSupported`.
const PKEY_RAW_SUPPORTED: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0x8943b373_388c_4395_b557_bc6dbaffafdb), pid: 2 };

static STATUS: Mutex<Status> = Mutex::new(Status::Off);
/// Bumped on every status change, so the UI can poll cheaply.
static STATUS_GEN: AtomicU32 = AtomicU32::new(0);
/// Peak levels (f32 bits, linear) since the UI last read them.
static PEAK_IN: AtomicU32 = AtomicU32::new(0);
static PEAK_OUT: AtomicU32 = AtomicU32::new(0);
/// Whether the running session has a RAW (unprocessed) stream for "In".
static RAW: AtomicBool = AtomicBool::new(false);
static MONITOR: AtomicBool = AtomicBool::new(false);
/// The mic last handed to the worker.
static CURRENT: Mutex<Option<String>> = Mutex::new(None);

fn worker() -> &'static Sender<Option<String>> {
    static WORKER: OnceLock<Sender<Option<String>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || run_worker(rx));
        tx
    })
}

/// Starts recording `source` (a device id), or stops with `None`. Idempotent
/// and cheap: the UI calls it every meter tick.
pub fn apply(source: Option<String>) {
    let mut current = CURRENT.lock().unwrap();
    if *current == source {
        return;
    }
    *current = source.clone();
    drop(current);
    let _ = worker().send(source);
}

pub fn status() -> Status {
    STATUS.lock().unwrap().clone()
}

pub fn status_generation() -> u32 {
    STATUS_GEN.load(Ordering::Relaxed)
}

fn set_status(status: Status) {
    let mut s = STATUS.lock().unwrap();
    if *s != status {
        *s = status;
        STATUS_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

/// "Listen to myself": also play the processed mic on the default speakers.
pub fn set_monitor(on: bool) {
    MONITOR.store(on, Ordering::Relaxed);
}

pub fn monitor() -> bool {
    MONITOR.load(Ordering::Relaxed)
}

/// Whether the "In" meter shows the unprocessed mic (the mic supports RAW).
pub fn has_raw() -> bool {
    RAW.load(Ordering::Relaxed)
}

/// Input and output peaks (linear, 0..1+) since the last call.
pub fn take_peaks() -> (f32, f32) {
    let read = |a: &AtomicU32| f32::from_bits(a.swap(0, Ordering::Relaxed));
    (read(&PEAK_IN), read(&PEAK_OUT))
}

fn record_peak(slot: &AtomicU32, buf: &[f32]) {
    let peak = buf.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
    let _ = slot.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        (peak > f32::from_bits(old)).then_some(peak.to_bits())
    });
}

// --- Worker ---

enum Exit {
    /// Another mic (or `None`: stop).
    NewConfig(Option<String>),
    /// Couldn't open / lost a device; retry later.
    Failed(Status),
    /// The app is going away.
    Closed,
}

fn run_worker(rx: Receiver<Option<String>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut current: Option<String> = None;
    loop {
        let Some(source) = current.clone() else {
            set_status(Status::Off);
            RAW.store(false, Ordering::Relaxed);
            match rx.recv() {
                Ok(c) => current = c,
                Err(_) => return,
            }
            continue;
        };
        match run_session(&source, &rx) {
            Exit::NewConfig(c) => current = c,
            Exit::Closed => return,
            Exit::Failed(status) => {
                set_status(status);
                match rx.recv_timeout(RETRY) {
                    Ok(c) => current = c,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        }
    }
}

fn run_session(source_id: &str, rx: &Receiver<Option<String>>) -> Exit {
    let Ok(enumerator) = (unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return Exit::Failed(Status::NoSource);
    };
    let Ok(processed) = Capturer::open(&enumerator, source_id, false) else {
        return Exit::Failed(Status::NoSource);
    };
    let raw = raw_supported(&enumerator, source_id).then(|| Capturer::open(&enumerator, source_id, true).ok()).flatten();
    RAW.store(raw.is_some(), Ordering::Relaxed);
    set_status(Status::Running);

    let mut monitor: Option<Renderer> = None;
    let mut monitor_retry_at = std::time::Instant::now();
    let mut buf: Vec<f32> = Vec::with_capacity(RATE as usize / 10);
    let mut raw_buf: Vec<f32> = Vec::with_capacity(RATE as usize / 10);

    loop {
        unsafe {
            // Timeout so a new request is seen even if the mic stops delivering.
            let _ = WaitForSingleObject(processed.event, 100);
        }

        match rx.try_recv() {
            Ok(Some(next)) if next == source_id => {}
            Ok(other) => return Exit::NewConfig(other),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Exit::Closed,
        }

        // Listen output follows the switch; it's best effort.
        if MONITOR.load(Ordering::Relaxed) {
            if monitor.is_none() && std::time::Instant::now() >= monitor_retry_at {
                monitor =
                    audiodev::default_device(Flow::Output).and_then(|d| Renderer::open(&enumerator, &d.id).ok());
                if monitor.is_none() {
                    monitor_retry_at = std::time::Instant::now() + RETRY;
                }
            }
        } else {
            monitor = None;
        }

        if let Some(raw) = &raw {
            raw_buf.clear();
            if raw.read(&mut raw_buf).is_ok() && !raw_buf.is_empty() {
                record_peak(&PEAK_IN, &raw_buf);
            }
        }
        buf.clear();
        if processed.read(&mut buf).is_err() {
            return Exit::Failed(Status::NoSource);
        }
        if buf.is_empty() {
            continue;
        }
        record_peak(&PEAK_OUT, &buf);
        if raw.is_none() {
            record_peak(&PEAK_IN, &buf);
        }
        if let Some(m) = monitor.as_mut()
            && m.write(&buf).is_err()
        {
            monitor = None;
        }
    }
}

/// Whether the mic's driver offers RAW mode (no effects) to apps.
fn raw_supported(enumerator: &IMMDeviceEnumerator, id: &str) -> bool {
    unsafe {
        let Ok(device): Result<IMMDevice> = enumerator.GetDevice(&HSTRING::from(id)) else { return false };
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else { return false };
        let Ok(mut value) = store.GetValue(&PKEY_RAW_SUPPORTED) else { return false };
        let inner = &value.Anonymous.Anonymous;
        let yes = inner.vt == VT_BOOL && inner.Anonymous.boolVal.as_bool();
        let _ = PropVariantClear(&mut value);
        yes
    }
}

fn mono_float_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: 1,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4,
        nBlockAlign: 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn activate(enumerator: &IMMDeviceEnumerator, id: &str) -> Result<IAudioClient> {
    unsafe { enumerator.GetDevice(&HSTRING::from(id))?.Activate::<IAudioClient>(CLSCTX_ALL, None) }
}

struct Capturer {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
}

impl Capturer {
    /// `raw`: bypass the mic's effects (ours included).
    fn open(enumerator: &IMMDeviceEnumerator, id: &str, raw: bool) -> Result<Self> {
        unsafe {
            let client = activate(enumerator, id)?;
            if raw {
                let props = AudioClientProperties {
                    cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Other,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                };
                client.cast::<IAudioClient2>()?.SetClientProperties(&props)?;
            }
            let format = mono_float_format();
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                CAPTURE_BUFFER_HNS,
                0,
                &format,
                None,
            )?;
            let event = CreateEventW(None, false, false, None)?;
            let this = Self { capture: client.GetService()?, client, event };
            this.client.SetEventHandle(event)?;
            this.client.Start()?;
            Ok(this)
        }
    }

    /// Appends every frame captured so far to `out`.
    fn read(&self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + frames as usize, 0.0);
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(data as *const f32, frames as usize));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Capturer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

struct Renderer {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl Renderer {
    fn open(enumerator: &IMMDeviceEnumerator, id: &str) -> Result<Self> {
        unsafe {
            let client = activate(enumerator, id)?;
            let format = mono_float_format();
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                RENDER_BUFFER_HNS,
                0,
                &format,
                None,
            )?;
            let this = Self { render: client.GetService()?, buffer_frames: client.GetBufferSize()?, client };
            this.silence(TARGET_MS * FRAMES_PER_MS)?;
            this.client.Start()?;
            Ok(this)
        }
    }

    fn silence(&self, frames: u32) -> Result<()> {
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            self.render.GetBuffer(frames)?;
            self.render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
        }
    }

    /// Queues `data`, keeping the queue between `LOW_MS` and `MAX_MS`.
    fn write(&mut self, mut data: &[f32]) -> Result<()> {
        unsafe {
            let padding = self.client.GetCurrentPadding()?;
            let n = data.len() as u32;
            if padding < LOW_MS * FRAMES_PER_MS {
                // Ran (nearly) dry: rebuild the cushion so the next packet isn't late too.
                let fill = (TARGET_MS * FRAMES_PER_MS).saturating_sub(padding + n);
                self.silence(fill.min(self.buffer_frames - padding))?;
            } else if padding + n > MAX_MS * FRAMES_PER_MS {
                // The sink plays slower than the mic records: drop the excess.
                let drop = (padding + n - TARGET_MS * FRAMES_PER_MS).min(n) as usize;
                data = &data[drop..];
            }
            let padding = self.client.GetCurrentPadding()?;
            let frames = (data.len() as u32).min(self.buffer_frames.saturating_sub(padding));
            if frames == 0 {
                return Ok(());
            }
            let out = self.render.GetBuffer(frames)? as *mut f32;
            std::ptr::copy_nonoverlapping(data.as_ptr(), out, frames as usize);
            self.render.ReleaseBuffer(frames, 0)
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
