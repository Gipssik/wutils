use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{E_NOINTERFACE, S_OK};
use windows::Win32::Media::Audio::Apo::{
    APO_CONNECTION_BUFFER_TYPE_EXTERNAL, APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY,
    APOERR_FORMAT_NOT_SUPPORTED, BUFFER_SILENT, BUFFER_VALID, IAudioMediaType, IAudioMediaType_Impl,
    IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT, UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::WAVEFORMATEX;
use windows::Win32::System::Com::IClassFactory;
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, Ref, Result, implement};
use wutils_core::clsid;
use wutils_dsp::wire;

use super::*;

const PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

#[implement(IAudioMediaType)]
struct FakeType {
    format: UNCOMPRESSEDAUDIOFORMAT,
}

impl IAudioMediaType_Impl for FakeType_Impl {
    fn IsCompressedFormat(&self) -> Result<BOOL> {
        Ok(false.into())
    }
    fn IsEqual(&self, _other: Ref<IAudioMediaType>) -> Result<u32> {
        Ok(0)
    }
    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        std::ptr::null_mut()
    }
    fn GetUncompressedAudioFormat(&self, out: *mut UNCOMPRESSEDAUDIOFORMAT) -> Result<()> {
        unsafe { *out = self.format };
        Ok(())
    }
}

fn media_type(subtype: GUID, bits: u32, channels: u32, rate: f32) -> IAudioMediaType {
    FakeType {
        format: UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: subtype,
            dwSamplesPerFrame: channels,
            dwBytesPerSampleContainer: bits / 8,
            dwValidBitsPerSample: bits,
            fFramesPerSecond: rate,
            dwChannelMask: 3,
        },
    }
    .into()
}

fn float(channels: u32) -> IAudioMediaType {
    media_type(media::FLOAT, 32, channels, 48_000.0)
}

fn factory() -> IClassFactory {
    let mut factory: Option<IClassFactory> = None;
    let hr = DllGetClassObject(&clsid::VOICE_APO, &IClassFactory::IID, &mut factory as *mut _ as *mut *mut c_void);
    assert_eq!(hr, S_OK);
    factory.unwrap()
}

fn lock(apo: &IAudioProcessingObject, channels: u32) {
    let config: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
    let desc = |t: IAudioMediaType| APO_CONNECTION_DESCRIPTOR {
        Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
        pBuffer: 0,
        u32MaxFrameCount: 480,
        pFormat: std::mem::ManuallyDrop::new(Some(t)),
        u32Signature: 0,
    };
    let mut i = desc(float(channels));
    let mut o = desc(float(channels));
    let (pi, po) = (&i as *const _, &o as *const _);
    unsafe { config.LockForProcess(&[pi], &[po]).unwrap() };
    unsafe {
        std::mem::ManuallyDrop::drop(&mut i.pFormat);
        std::mem::ManuallyDrop::drop(&mut o.pFormat);
    }
}

/// Runs one buffer through the APO, in place.
fn run(apo: &IAudioProcessingObject, buf: &mut [f32], channels: usize, flags: windows::Win32::Media::Audio::Apo::APO_BUFFER_FLAGS) -> APO_CONNECTION_PROPERTY {
    let rt: IAudioProcessingObjectRT = apo.cast().unwrap();
    let input = APO_CONNECTION_PROPERTY {
        pBuffer: buf.as_mut_ptr() as usize,
        u32ValidFrameCount: (buf.len() / channels) as u32,
        u32BufferFlags: flags,
        u32Signature: 0,
    };
    let mut output = input;
    let pin = &input as *const APO_CONNECTION_PROPERTY;
    let mut pout = &mut output as *mut APO_CONNECTION_PROPERTY;
    unsafe { rt.APOProcess(1, &pin, 1, &mut pout) };
    output
}

fn sine(frames: usize, channels: usize, freq: f32, amp: f32) -> Vec<f32> {
    (0..frames * channels)
        .map(|i| amp * (2.0 * std::f32::consts::PI * freq * (i / channels) as f32 / 48_000.0).sin())
        .collect()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
}

// One test for the processing path, since the config seqlock is process-global.
#[test]
fn processes_through_com() {
    let apo: IAudioProcessingObject = unsafe { factory().CreateInstance(None).unwrap() };

    // Float is accepted as is; integer PCM gets a float suggestion (S_FALSE);
    // a different shape than the other side is refused.
    let pcm = media_type(PCM, 16, 2, 48_000.0);
    let raw = apo.vtable();
    unsafe {
        assert!(apo.IsInputFormatSupported(None, &float(2)).is_ok());
        let mut suggested: *mut c_void = std::ptr::null_mut();
        let hr = (raw.IsInputFormatSupported)(apo.as_raw(), std::ptr::null_mut(), pcm.as_raw(), &mut suggested);
        assert_eq!(hr, HRESULT(1));
        let suggested = IAudioMediaType::from_raw(suggested);
        let f = media::uncompressed(&suggested).unwrap();
        assert!(media::is_float(&f) && f.dwSamplesPerFrame == 2 && f.fFramesPerSecond == 48_000.0);
        // Another channel count than the other side: suggest the other side's.
        let mono = float(1);
        let mut suggested: *mut c_void = std::ptr::null_mut();
        let hr = (raw.IsOutputFormatSupported)(apo.as_raw(), float(2).as_raw(), mono.as_raw(), &mut suggested);
        assert_eq!(hr, HRESULT(1));
        let suggested = IAudioMediaType::from_raw(suggested);
        assert_eq!(media::uncompressed(&suggested).unwrap().dwSamplesPerFrame, 2);
        // Nothing usable at all: refused.
        let odd = media_type(media::FLOAT, 32, 2, 100.0);
        assert_eq!(apo.IsInputFormatSupported(None, &odd).unwrap_err().code(), APOERR_FORMAT_NOT_SUPPORTED);
        let props = apo.GetRegistrationProperties().unwrap();
        assert_eq!((*props).clsid, clsid::VOICE_APO);
        windows::Win32::System::Com::CoTaskMemFree(Some(props as *const c_void));
    }

    lock(&apo, 2);
    assert_eq!(unsafe { apo.GetInputChannelCount().unwrap() }, 2);

    // Disabled: untouched.
    config::publish(&wire::to_words(false, &wutils_dsp::preset_radio()));
    let original = sine(4800, 2, 50.0, 0.3);
    let mut buf = original.clone();
    let out = run(&apo, &mut buf, 2, BUFFER_VALID);
    assert_eq!(out.u32ValidFrameCount, 4800);
    assert_eq!(buf, original);

    // Enabled: the high-pass removes the 50 Hz hum on both channels.
    config::publish(&wire::to_words(true, &wutils_dsp::preset_radio()));
    let mut buf = sine(48_000, 2, 50.0, 0.3);
    for chunk in buf.chunks_mut(960) {
        run(&apo, chunk, 2, BUFFER_VALID);
    }
    let tail = &buf[48_000..];
    let left: Vec<f32> = tail.iter().step_by(2).copied().collect();
    let right: Vec<f32> = tail.iter().skip(1).step_by(2).copied().collect();
    assert!(rms(&left) < 0.3 * 0.707 * 0.2, "left {}", rms(&left));
    assert!(rms(&right) < 0.3 * 0.707 * 0.2, "right {}", rms(&right));

    // Silence passes as silence.
    let mut zeros = vec![0.0f32; 960];
    assert_eq!(run(&apo, &mut zeros, 2, BUFFER_SILENT).u32BufferFlags, BUFFER_SILENT);

    let config: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
    unsafe {
        config.UnlockForProcess().unwrap();
        assert!(config.UnlockForProcess().is_err());
    }
}

// --- Aggregation, the way the audio engine creates APOs ---

#[repr(C)]
struct Outer {
    vtbl: *const IUnknown_Vtbl,
    refs: AtomicU32,
    /// The aggregated object's non-delegating IUnknown.
    inner: *mut c_void,
}

unsafe extern "system" fn outer_qi(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        let outer = &*(this as *const Outer);
        if *iid == IUnknown::IID {
            outer.refs.fetch_add(1, Ordering::SeqCst);
            *out = this;
            return S_OK;
        }
        if outer.inner.is_null() {
            return E_NOINTERFACE;
        }
        let inner_vtbl = &**(outer.inner as *const *const IUnknown_Vtbl);
        (inner_vtbl.QueryInterface)(outer.inner, iid, out)
    }
}

unsafe extern "system" fn outer_add_ref(this: *mut c_void) -> u32 {
    unsafe { (*(this as *const Outer)).refs.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
    unsafe { (*(this as *const Outer)).refs.fetch_sub(1, Ordering::SeqCst) - 1 }
}

static OUTER_VTBL: IUnknown_Vtbl =
    IUnknown_Vtbl { QueryInterface: outer_qi, AddRef: outer_add_ref, Release: outer_release };

#[test]
fn can_be_aggregated() {
    let mut outer = Outer { vtbl: &OUTER_VTBL, refs: AtomicU32::new(1), inner: std::ptr::null_mut() };
    let outer_ptr = &mut outer as *mut Outer as *mut c_void;
    let factory = factory();
    let vtbl = factory.vtable();

    // Aggregated creation must ask for IUnknown.
    let mut inner: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { (vtbl.CreateInstance)(factory.as_raw(), outer_ptr, &IAudioProcessingObject::IID, &mut inner) };
    assert!(hr.is_err());
    let hr = unsafe { (vtbl.CreateInstance)(factory.as_raw(), outer_ptr, &IUnknown::IID, &mut inner) };
    assert_eq!(hr, S_OK);
    assert!(!inner.is_null());
    outer.inner = inner;

    // Through the outer object: interfaces come from the inner one, and their
    // references count on the outer one.
    let outer_unknown = unsafe { IUnknown::from_raw_borrowed(&outer_ptr).unwrap() };
    let apo: IAudioProcessingObject = outer_unknown.cast().unwrap();
    assert_eq!(outer.refs.load(Ordering::SeqCst), 2);
    let config: IAudioProcessingObjectConfiguration = apo.cast().unwrap();
    assert_eq!(outer.refs.load(Ordering::SeqCst), 3);
    unsafe {
        let props = apo.GetRegistrationProperties().unwrap();
        assert_eq!((*props).clsid, clsid::VOICE_APO);
        windows::Win32::System::Com::CoTaskMemFree(Some(props as *const c_void));
    }
    drop(config);
    drop(apo);
    assert_eq!(outer.refs.load(Ordering::SeqCst), 1);

    // The outer object asks the inner one for IUnknown and finally releases it.
    unsafe {
        let inner_vtbl = &**(inner as *const *const IUnknown_Vtbl);
        let mut again: *mut c_void = std::ptr::null_mut();
        assert_eq!((inner_vtbl.QueryInterface)(inner, &IUnknown::IID, &mut again), S_OK);
        assert_eq!(again, inner);
        assert_eq!((inner_vtbl.Release)(inner), 1);
        assert_eq!((inner_vtbl.Release)(inner), 0);
    }
}
