//! The APO as a hand-built COM object, so it can be **aggregated**: the audio
//! engine creates system-effect APOs with an outer (controlling) `IUnknown`.
//!
//! Layout: one vtable pointer per interface, then the object's data. The
//! interface pointers handed out are the addresses of those fields; each method
//! finds the object by subtracting its field's offset. `inner` is the
//! non-delegating `IUnknown` (owns the reference count); the other interfaces'
//! `IUnknown` methods delegate to `outer` — the aggregating object, or `inner`
//! itself when created standalone.

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_FLAG_DEFAULT, APO_REG_PROPERTIES,
    APOERR_ALREADY_UNLOCKED, APOERR_FORMAT_NOT_SUPPORTED, APOERR_INVALID_CONNECTION_FORMAT, BUFFER_SILENT,
    BUFFER_VALID, IAudioMediaType, IAudioProcessingObject, IAudioProcessingObject_Vtbl,
    IAudioProcessingObjectConfiguration, IAudioProcessingObjectConfiguration_Vtbl, IAudioProcessingObjectRT,
    IAudioProcessingObjectRT_Vtbl, IAudioSystemEffects, IAudioSystemEffects_Vtbl,
};
use windows::Win32::System::Com::CoTaskMemAlloc;
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};
use wutils_core::clsid;
use wutils_dsp::{Chain, ChainParams, LIMITER_LATENCY_FRAMES};

use crate::{ModuleRef, config, guard_hr, media};

const FRIENDLY_NAME: &str = "Wutils voice enhancer";
const COPYRIGHT: &str = "Wutils";

struct State {
    /// Set between `LockForProcess` and `UnlockForProcess`.
    locked: bool,
    channels: usize,
    rate: f32,
    /// One per channel (built off the real-time thread).
    chains: Vec<Chain>,
    /// `config::snapshot` generation the chains were last updated from.
    seen: u32,
    enabled: bool,
}

#[repr(C)]
pub struct Apo {
    inner: *const IUnknown_Vtbl,
    apo: *const IAudioProcessingObject_Vtbl,
    rt: *const IAudioProcessingObjectRT_Vtbl,
    cfg: *const IAudioProcessingObjectConfiguration_Vtbl,
    sfx: *const IAudioSystemEffects_Vtbl,
    refs: AtomicU32,
    /// The controlling `IUnknown`: the aggregating object, or `inner`.
    outer: *mut c_void,
    state: Mutex<State>,
    _module: ModuleRef,
}

const INNER: usize = offset_of!(Apo, inner);
const APO: usize = offset_of!(Apo, apo);
const RT: usize = offset_of!(Apo, rt);
const CFG: usize = offset_of!(Apo, cfg);
const SFX: usize = offset_of!(Apo, sfx);

impl Apo {
    /// Creates an instance (aggregated when `outer` isn't null) and queries it
    /// for `iid` — with an outer object, that's always `IUnknown`.
    pub unsafe fn create(outer: *mut c_void, iid: *const GUID, object: *mut *mut c_void) -> HRESULT {
        config::start_watcher();
        let raw = Box::into_raw(Box::new(Apo {
            inner: &INNER_VTBL,
            apo: &APO_VTBL,
            rt: &RT_VTBL,
            cfg: &CFG_VTBL,
            sfx: &SFX_VTBL,
            refs: AtomicU32::new(1),
            outer: std::ptr::null_mut(),
            state: Mutex::new(State {
                locked: false,
                channels: 0,
                rate: 48_000.0,
                chains: Vec::new(),
                seen: u32::MAX,
                enabled: false,
            }),
            _module: ModuleRef::new(),
        }));
        unsafe {
            let inner = (raw as *mut u8).add(INNER) as *mut c_void;
            (*raw).outer = if outer.is_null() { inner } else { outer };
            config::log(if outer.is_null() { "instance created" } else { "instance created (aggregated)" });
            let hr = inner_query(inner, iid, object);
            inner_release(inner);
            hr
        }
    }

    fn state(&self) -> Option<MutexGuard<'_, State>> {
        self.state.lock().ok()
    }
}

/// The object behind an interface pointer whose vtable field is at `offset`.
unsafe fn this<'a>(ptr: *mut c_void, offset: usize) -> &'a Apo {
    unsafe { &*((ptr as *mut u8).sub(offset) as *const Apo) }
}

fn field(apo: &Apo, offset: usize) -> *mut c_void {
    (apo as *const Apo as *mut u8).wrapping_add(offset) as *mut c_void
}

/// Calls `IUnknown` methods on the controlling object.
unsafe fn outer_vtbl(apo: &Apo) -> &IUnknown_Vtbl {
    unsafe { &**(apo.outer as *const *const IUnknown_Vtbl) }
}

// --- Non-delegating IUnknown ---

unsafe extern "system" fn inner_query(ptr: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = std::ptr::null_mut();
        let apo = this(ptr, INNER);
        let iid = *iid;
        let offset = if iid == IUnknown::IID {
            // Our own identity: reference the inner object directly.
            apo.refs.fetch_add(1, Ordering::Relaxed);
            *out = field(apo, INNER);
            return S_OK;
        } else if iid == IAudioProcessingObject::IID {
            APO
        } else if iid == IAudioProcessingObjectRT::IID {
            RT
        } else if iid == IAudioProcessingObjectConfiguration::IID {
            CFG
        } else if iid == IAudioSystemEffects::IID {
            SFX
        } else {
            return E_NOINTERFACE;
        };
        *out = field(apo, offset);
        // References to the outer-facing interfaces count on the controlling object.
        (outer_vtbl(apo).AddRef)(apo.outer);
        S_OK
    }
}

unsafe extern "system" fn inner_add_ref(ptr: *mut c_void) -> u32 {
    unsafe { this(ptr, INNER).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn inner_release(ptr: *mut c_void) -> u32 {
    unsafe {
        let apo = this(ptr, INNER);
        let left = apo.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(apo as *const Apo as *mut Apo));
        }
        left
    }
}

// --- Delegating IUnknown (every other interface) ---

unsafe extern "system" fn outer_query<const OFFSET: usize>(
    ptr: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        let apo = this(ptr, OFFSET);
        (outer_vtbl(apo).QueryInterface)(apo.outer, iid, out)
    }
}

unsafe extern "system" fn outer_add_ref<const OFFSET: usize>(ptr: *mut c_void) -> u32 {
    unsafe {
        let apo = this(ptr, OFFSET);
        (outer_vtbl(apo).AddRef)(apo.outer)
    }
}

unsafe extern "system" fn outer_release<const OFFSET: usize>(ptr: *mut c_void) -> u32 {
    unsafe {
        let apo = this(ptr, OFFSET);
        (outer_vtbl(apo).Release)(apo.outer)
    }
}

const fn delegating<const OFFSET: usize>() -> IUnknown_Vtbl {
    IUnknown_Vtbl {
        QueryInterface: outer_query::<OFFSET>,
        AddRef: outer_add_ref::<OFFSET>,
        Release: outer_release::<OFFSET>,
    }
}

static INNER_VTBL: IUnknown_Vtbl =
    IUnknown_Vtbl { QueryInterface: inner_query, AddRef: inner_add_ref, Release: inner_release };

static APO_VTBL: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: delegating::<APO>(),
    Reset: reset,
    GetLatency: get_latency,
    GetRegistrationProperties: get_registration_properties,
    Initialize: initialize,
    IsInputFormatSupported: is_input_format_supported,
    IsOutputFormatSupported: is_output_format_supported,
    GetInputChannelCount: get_input_channel_count,
};

static RT_VTBL: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: delegating::<RT>(),
    APOProcess: apo_process,
    CalcInputFrames: calc_frames,
    CalcOutputFrames: calc_frames,
};

static CFG_VTBL: IAudioProcessingObjectConfiguration_Vtbl = IAudioProcessingObjectConfiguration_Vtbl {
    base__: delegating::<CFG>(),
    LockForProcess: lock_for_process,
    UnlockForProcess: unlock_for_process,
};

static SFX_VTBL: IAudioSystemEffects_Vtbl = IAudioSystemEffects_Vtbl { base__: delegating::<SFX>() };

// --- IAudioProcessingObject ---

unsafe extern "system" fn reset(ptr: *mut c_void) -> HRESULT {
    guard_hr(|| {
        let apo = unsafe { this(ptr, APO) };
        let Some(mut s) = apo.state() else { return E_FAIL };
        let params = config::snapshot().map(|(_, _, p)| p).unwrap_or_default();
        let (channels, rate) = (s.channels, s.rate);
        s.chains = (0..channels).map(|_| Chain::new(&params, rate)).collect();
        s.seen = u32::MAX;
        S_OK
    })
}

unsafe extern "system" fn get_latency(ptr: *mut c_void, out: *mut i64) -> HRESULT {
    guard_hr(|| {
        if out.is_null() {
            return E_POINTER;
        }
        let apo = unsafe { this(ptr, APO) };
        let rate = apo.state().map_or(48_000.0, |s| s.rate);
        // 100-ns units.
        unsafe { *out = (f64::from(LIMITER_LATENCY_FRAMES) * 10_000_000.0 / f64::from(rate)) as i64 };
        S_OK
    })
}

fn wide_into(dst: &mut [u16], s: &str) {
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().chain(std::iter::once(0))) {
        *d = c;
    }
    if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

unsafe extern "system" fn get_registration_properties(_ptr: *mut c_void, out: *mut *mut APO_REG_PROPERTIES) -> HRESULT {
    guard_hr(|| {
        if out.is_null() {
            return E_POINTER;
        }
        let p = unsafe { CoTaskMemAlloc(std::mem::size_of::<APO_REG_PROPERTIES>()) } as *mut APO_REG_PROPERTIES;
        if p.is_null() {
            return E_OUTOFMEMORY;
        }
        let mut props = APO_REG_PROPERTIES {
            clsid: clsid::VOICE_APO,
            Flags: APO_FLAG_DEFAULT,
            u32MajorVersion: 1,
            u32MinorVersion: 0,
            u32MinInputConnections: 1,
            u32MaxInputConnections: 1,
            u32MinOutputConnections: 1,
            u32MaxOutputConnections: 1,
            u32MaxInstances: u32::MAX,
            u32NumAPOInterfaces: 1,
            iidAPOInterfaceList: [IAudioProcessingObject::IID],
            ..Default::default()
        };
        wide_into(&mut props.szFriendlyName, FRIENDLY_NAME);
        wide_into(&mut props.szCopyrightInfo, COPYRIGHT);
        unsafe {
            p.write(props);
            *out = p;
        }
        S_OK
    })
}

unsafe extern "system" fn initialize(_ptr: *mut c_void, size: u32, _data: *const u8) -> HRESULT {
    // `APOInitSystemEffects*`: nothing in it we need.
    config::log(&format!("initialize ({size} bytes)"));
    S_OK
}

/// `S_OK` + `requested` if it's float in the opposite side's shape; otherwise
/// `S_FALSE` + the float format we can do (the opposite side's rate and
/// channels — the effect changes neither). The engine then converts around
/// us. Refusing outright instead makes it build that client's path *without*
/// the effect (e.g. for a mono client of a stereo mic).
unsafe fn format_supported(
    what: &str,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    let (opposite, requested) =
        unsafe { (IAudioMediaType::from_raw_borrowed(&opposite), IAudioMediaType::from_raw_borrowed(&requested)) };
    let Some(requested) = requested else { return E_POINTER };
    let hr = (|| {
        let Some(f) = media::uncompressed(requested) else { return APOERR_FORMAT_NOT_SUPPORTED };
        let shape = match opposite.and_then(media::uncompressed) {
            Some(o) if o.dwSamplesPerFrame != f.dwSamplesPerFrame || o.fFramesPerSecond != f.fFramesPerSecond => o,
            _ => f,
        };
        if !media::usable_shape(&shape) {
            return APOERR_FORMAT_NOT_SUPPORTED;
        }
        if shape.dwSamplesPerFrame != f.dwSamplesPerFrame || shape.fFramesPerSecond != f.fFramesPerSecond {
            unsafe { *out = media::float_like(&shape).into_raw() };
            return S_FALSE;
        }
        if media::is_float(&f) {
            unsafe { *out = requested.clone().into_raw() };
            S_OK
        } else {
            unsafe { *out = media::float_like(&f).into_raw() };
            S_FALSE
        }
    })();
    if config::logging() {
        config::log(&format!(
            "{what}: requested {} opposite {} -> 0x{:08x}",
            media::describe(Some(requested)),
            media::describe(opposite),
            hr.0
        ));
    }
    hr
}

unsafe extern "system" fn is_input_format_supported(
    _ptr: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    guard_hr(|| unsafe { format_supported("input format", opposite, requested, out) })
}

unsafe extern "system" fn is_output_format_supported(
    _ptr: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    guard_hr(|| unsafe { format_supported("output format", opposite, requested, out) })
}

unsafe extern "system" fn get_input_channel_count(ptr: *mut c_void, out: *mut u32) -> HRESULT {
    guard_hr(|| {
        if out.is_null() {
            return E_POINTER;
        }
        let apo = unsafe { this(ptr, APO) };
        let Some(s) = apo.state() else { return E_FAIL };
        unsafe { *out = s.channels as u32 };
        S_OK
    })
}

// --- IAudioProcessingObjectConfiguration ---

unsafe extern "system" fn lock_for_process(
    ptr: *mut c_void,
    num_in: u32,
    inputs: *const *const APO_CONNECTION_DESCRIPTOR,
    num_out: u32,
    outputs: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    guard_hr(|| {
        if num_in != 1 || num_out != 1 || inputs.is_null() || outputs.is_null() {
            return E_INVALIDARG;
        }
        let (input, output) = unsafe {
            let (i, o) = (*inputs, *outputs);
            if i.is_null() || o.is_null() {
                return E_POINTER;
            }
            (&*i, &*o)
        };
        let (Some(in_type), Some(out_type)) = (input.pFormat.as_ref(), output.pFormat.as_ref()) else {
            return E_POINTER;
        };
        let (Some(f), Some(o)) = (media::uncompressed(in_type), media::uncompressed(out_type)) else {
            return APOERR_INVALID_CONNECTION_FORMAT;
        };
        if !media::is_float(&f)
            || !media::is_float(&o)
            || o.dwSamplesPerFrame != f.dwSamplesPerFrame
            || o.fFramesPerSecond != f.fFramesPerSecond
        {
            config::log(&format!(
                "lock refused: in {} out {}",
                media::describe(Some(in_type)),
                media::describe(Some(out_type))
            ));
            return APOERR_INVALID_CONNECTION_FORMAT;
        }

        config::refresh_now();
        let (seen, enabled, params) = config::snapshot().unwrap_or((u32::MAX, false, ChainParams::default()));
        let apo = unsafe { this(ptr, CFG) };
        let Some(mut s) = apo.state() else { return E_FAIL };
        s.channels = f.dwSamplesPerFrame as usize;
        s.rate = f.fFramesPerSecond;
        s.chains = (0..s.channels).map(|_| Chain::new(&params, f.fFramesPerSecond)).collect();
        s.seen = seen;
        s.enabled = enabled;
        s.locked = true;
        config::log(&format!(
            "locked: {} ch, {} Hz, enhancer {}",
            f.dwSamplesPerFrame,
            f.fFramesPerSecond,
            if enabled { "on" } else { "off" }
        ));
        S_OK
    })
}

unsafe extern "system" fn unlock_for_process(ptr: *mut c_void) -> HRESULT {
    guard_hr(|| {
        let apo = unsafe { this(ptr, CFG) };
        let Some(mut s) = apo.state() else { return E_FAIL };
        if !s.locked {
            return APOERR_ALREADY_UNLOCKED;
        }
        s.locked = false;
        config::log("unlocked");
        S_OK
    })
}

// --- IAudioProcessingObjectRT ---

unsafe extern "system" fn calc_frames(_ptr: *mut c_void, frames: u32) -> u32 {
    frames
}

unsafe extern "system" fn apo_process(
    ptr: *mut c_void,
    num_in: u32,
    inputs: *const *const APO_CONNECTION_PROPERTY,
    num_out: u32,
    outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        process(this(ptr, RT), num_in, inputs, num_out, outputs)
    }));
}

/// The real-time path: copy input to output (unless in place), then run each
/// channel's chain over the interleaved frames.
unsafe fn process(
    apo: &Apo,
    num_in: u32,
    inputs: *const *const APO_CONNECTION_PROPERTY,
    num_out: u32,
    outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    if num_in != 1 || num_out != 1 || inputs.is_null() || outputs.is_null() {
        return;
    }
    let (input, output) = unsafe {
        let (i, o) = (*inputs, *outputs);
        if i.is_null() || o.is_null() {
            return;
        }
        (&*i, &mut *o)
    };
    // Never wait on the real-time thread; the lock is only ever contended by
    // configuration calls, which the engine doesn't overlap with this.
    let Ok(mut s) = apo.state.try_lock() else {
        return;
    };
    let frames = input.u32ValidFrameCount;
    output.u32ValidFrameCount = frames;
    if input.u32BufferFlags == BUFFER_SILENT {
        output.u32BufferFlags = BUFFER_SILENT;
        if config::STATS_ON.load(Ordering::Relaxed) {
            config::STATS[2].fetch_add(1, Ordering::Relaxed);
        }
        return;
    }
    output.u32BufferFlags = BUFFER_VALID;

    let channels = s.channels;
    let samples = frames as usize * channels;
    let src = input.pBuffer as *const f32;
    let dst = output.pBuffer as *mut f32;
    if !s.locked || channels == 0 || src.is_null() || dst.is_null() || s.chains.len() != channels {
        return;
    }
    if !std::ptr::eq(src, dst) {
        unsafe { std::ptr::copy(src, dst, samples) };
    }

    // New parameters from the app?
    if let Some((generation, enabled, params)) = config::snapshot_if_changed(s.seen) {
        s.seen = generation;
        s.enabled = enabled;
        for chain in s.chains.iter_mut() {
            chain.set_params(&params);
        }
    }
    let stats = config::STATS_ON.load(Ordering::Relaxed);
    if !s.enabled {
        if stats {
            config::STATS[1].fetch_add(1, Ordering::Relaxed);
        }
        return;
    }

    let buf = unsafe { std::slice::from_raw_parts_mut(dst, samples) };
    let peak = |b: &[f32]| b.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    let peak_in = if stats { peak(buf) } else { 0.0 };
    let chains = &mut s.chains;
    for frame in buf.chunks_exact_mut(channels) {
        for (x, chain) in frame.iter_mut().zip(chains.iter_mut()) {
            *x = chain.process_sample(*x);
        }
    }
    if stats {
        let peak_out = peak(buf);
        config::STATS[0].fetch_add(1, Ordering::Relaxed);
        for (slot, value) in [(3, peak_in), (4, peak_out)] {
            let _ = config::STATS[slot].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                (value > f32::from_bits(old)).then_some(value.to_bits())
            });
        }
    }
}
