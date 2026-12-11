//! Formats: what the APO accepts (32-bit float, any rate and channel count)
//! and the float format it suggests when the engine offers something else.

use windows::Win32::Media::Audio::Apo::{
    AUDIOMEDIATYPE_EQUAL_FORMAT_DATA, AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES, AUDIOMEDIATYPE_EQUAL_FORMAT_USER_DATA,
    IAudioMediaType, IAudioMediaType_Impl, UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0};
use windows::core::{BOOL, GUID, Ref, Result, implement};

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (ksmedia.h).
pub const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const MAX_CHANNELS: u32 = 16;
/// `WAVE_FORMAT_EXTENSIBLE`.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

pub fn uncompressed(media: &IAudioMediaType) -> Option<UNCOMPRESSEDAUDIOFORMAT> {
    let mut f = UNCOMPRESSEDAUDIOFORMAT::default();
    unsafe { media.GetUncompressedAudioFormat(&mut f) }.ok()?;
    Some(f)
}

/// A rate and channel count we can run at.
pub fn usable_shape(f: &UNCOMPRESSEDAUDIOFORMAT) -> bool {
    (1..=MAX_CHANNELS).contains(&f.dwSamplesPerFrame) && f.fFramesPerSecond.is_finite() && f.fFramesPerSecond >= 8000.0
}

/// 32-bit float PCM in a usable shape — the only thing we process.
pub fn is_float(f: &UNCOMPRESSEDAUDIOFORMAT) -> bool {
    f.guidFormatType == FLOAT && f.dwBytesPerSampleContainer == 4 && f.dwValidBitsPerSample == 32 && usable_shape(f)
}

/// `float32 2ch 48000Hz` etc., for the debug log.
pub fn describe(media: Option<&IAudioMediaType>) -> String {
    let Some(media) = media else { return "none".into() };
    let Some(f) = uncompressed(media) else { return "compressed?".into() };
    let kind = if f.guidFormatType == FLOAT { "float" } else { "pcm" };
    format!("{kind}{} {}ch {}Hz", f.dwValidBitsPerSample, f.dwSamplesPerFrame, f.fFramesPerSecond)
}

/// The float version of `like` (same rate, channels and channel mask).
pub fn float_like(like: &UNCOMPRESSEDAUDIOFORMAT) -> IAudioMediaType {
    let channels = like.dwSamplesPerFrame as u16;
    let rate = like.fFramesPerSecond as u32;
    let block = channels * 4;
    let wfx = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: like.dwChannelMask,
        SubFormat: FLOAT,
    };
    let format = UNCOMPRESSEDAUDIOFORMAT {
        guidFormatType: FLOAT,
        dwSamplesPerFrame: like.dwSamplesPerFrame,
        dwBytesPerSampleContainer: 4,
        dwValidBitsPerSample: 32,
        fFramesPerSecond: like.fFramesPerSecond,
        dwChannelMask: like.dwChannelMask,
    };
    FloatType { wfx: Box::new(wfx), format }.into()
}

#[implement(IAudioMediaType)]
struct FloatType {
    /// Boxed: `GetAudioFormat` hands out a pointer into it.
    wfx: Box<WAVEFORMATEXTENSIBLE>,
    format: UNCOMPRESSEDAUDIOFORMAT,
}

impl IAudioMediaType_Impl for FloatType_Impl {
    fn IsCompressedFormat(&self) -> Result<BOOL> {
        Ok(false.into())
    }

    fn IsEqual(&self, other: Ref<IAudioMediaType>) -> Result<u32> {
        let same = other.as_ref().and_then(uncompressed).is_some_and(|o| {
            o.guidFormatType == self.format.guidFormatType
                && o.dwSamplesPerFrame == self.format.dwSamplesPerFrame
                && o.dwBytesPerSampleContainer == self.format.dwBytesPerSampleContainer
                && o.dwValidBitsPerSample == self.format.dwValidBitsPerSample
                && o.fFramesPerSecond == self.format.fFramesPerSecond
        });
        Ok(if same {
            AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES | AUDIOMEDIATYPE_EQUAL_FORMAT_DATA | AUDIOMEDIATYPE_EQUAL_FORMAT_USER_DATA
        } else {
            0
        })
    }

    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        &*self.wfx as *const WAVEFORMATEXTENSIBLE as *mut WAVEFORMATEX
    }

    fn GetUncompressedAudioFormat(&self, out: *mut UNCOMPRESSEDAUDIOFORMAT) -> Result<()> {
        if out.is_null() {
            return Err(windows::Win32::Foundation::E_POINTER.into());
        }
        unsafe { *out = self.format };
        Ok(())
    }
}
