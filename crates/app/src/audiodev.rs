//! Audio endpoints: listing them and switching the system defaults.
//!
//! Switching uses `IPolicyConfig`, the undocumented interface the Sound control
//! panel itself uses (as does SoundSwitch): there is no public API to change
//! the default device. It has been stable since Windows 7; we only call
//! `SetDefaultEndpoint`, through its vtable slot, so the differences between
//! the interface's per-version declarations don't matter.
//!
//! Every function initializes COM on the calling thread if needed (STA; a
//! thread that's already MTA keeps working too).

use std::cell::Cell;
use std::ffi::c_void;

use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
    eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Speakers / headphones.
    Output,
    /// Microphones.
    Input,
}

impl Flow {
    fn data_flow(self) -> EDataFlow {
        match self {
            Flow::Output => eRender,
            Flow::Input => eCapture,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Endpoint id, e.g. `{0.0.1.00000000}.{guid}`. Stable across reboots.
    pub id: String,
    /// What Sound settings shows, e.g. `Microphone (USB Audio)`.
    pub name: String,
    /// The adapter it belongs to, e.g. `VB-Audio Virtual Cable`. A virtual
    /// cable's input and output endpoints share it.
    pub adapter: String,
}

impl Device {
    /// VB-Audio's virtual cables: not offered as the mic to enhance.
    pub fn is_virtual_cable(&self) -> bool {
        self.adapter.contains("VB-Audio") || self.name.starts_with("CABLE ")
    }
}

thread_local! {
    static COM_READY: Cell<bool> = const { Cell::new(false) };
}

fn ensure_com() {
    if !COM_READY.get() {
        // S_FALSE / RPC_E_CHANGED_MODE both mean COM is already usable here.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        COM_READY.set(true);
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    ensure_com();
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn string_prop(device: &IMMDevice, key: &PROPERTYKEY) -> String {
    unsafe {
        let Ok(store) = device.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(mut value) = store.GetValue(key) else { return String::new() };
        let inner = &value.Anonymous.Anonymous;
        let text = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        };
        let _ = PropVariantClear(&mut value);
        text
    }
}

fn device_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const c_void));
        text
    }
}

fn describe(device: &IMMDevice) -> Option<Device> {
    Some(Device {
        id: device_id(device)?,
        name: string_prop(device, &PKEY_Device_FriendlyName),
        adapter: string_prop(device, &PKEY_DeviceInterface_FriendlyName),
    })
}

/// Active (plugged-in, enabled) endpoints, in the system's order.
pub fn list(flow: Flow) -> Vec<Device> {
    let Ok(e) = enumerator() else { return Vec::new() };
    unsafe {
        let Ok(collection) = e.EnumAudioEndpoints(flow.data_flow(), DEVICE_STATE_ACTIVE) else { return Vec::new() };
        let count = collection.GetCount().unwrap_or(0);
        (0..count).filter_map(|i| collection.Item(i).ok()).filter_map(|d| describe(&d)).collect()
    }
}

/// The current default device (the "console" role) for `flow`.
pub fn default_device(flow: Flow) -> Option<Device> {
    let e = enumerator().ok()?;
    unsafe { describe(&e.GetDefaultAudioEndpoint(flow.data_flow(), eConsole).ok()?) }
}

/// Looks a device up by id, if it's present (it may be unplugged or disabled).
pub fn by_id(id: &str) -> Option<Device> {
    if id.is_empty() {
        return None;
    }
    let e = enumerator().ok()?;
    unsafe { describe(&e.GetDevice(&HSTRING::from(id)).ok()?) }
}

const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
/// `SetDefaultEndpoint`'s vtable slot: IUnknown's 3, then 10 methods before it.
const SET_DEFAULT_ENDPOINT_SLOT: usize = 13;

/// Makes `id` the default device for every role: the plain default
/// (console + multimedia) and the default communications device.
pub fn set_default(id: &str) -> Result<()> {
    ensure_com();
    type SetDefaultEndpoint = unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT;
    unsafe {
        let unknown: windows::core::IUnknown = CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL)?;
        let mut raw: *mut c_void = std::ptr::null_mut();
        unknown.query(&IID_POLICY_CONFIG, &mut raw).ok()?;
        // Owns the reference QueryInterface added; released on drop.
        let policy = windows::core::IUnknown::from_raw(raw);
        let vtable = *(raw as *const *const usize);
        let set: SetDefaultEndpoint = std::mem::transmute(*vtable.add(SET_DEFAULT_ENDPOINT_SLOT));
        let wide = HSTRING::from(id);
        for role in [eConsole, eMultimedia, eCommunications] {
            set(policy.as_raw(), PCWSTR(wide.as_ptr()), role).ok()?;
        }
    }
    Ok(())
}
