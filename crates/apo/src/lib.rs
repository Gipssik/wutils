#![allow(clippy::not_unsafe_ptr_arg_deref, clippy::missing_safety_doc)]
//! The mic enhancer as an audio processing object: a COM class the Windows
//! audio engine (`audiodg.exe`) loads as the microphone's stream effect (SFX),
//! so every app that records from that mic gets the processed voice.
//!
//! Rules of the house: this runs in the audio engine's process. Nothing may
//! panic across the COM boundary (every entry point is wrapped), and
//! `APOProcess` runs on a real-time thread — no allocation, I/O or waiting
//! there. Parameters come from `%ProgramData%\Wutils\apo.cfg`, which a watcher
//! thread polls and publishes through a seqlock of atomics; the process call
//! only reads those atomics.
//!
//! The audio engine creates APOs **aggregated** (it passes an outer
//! `IUnknown`), which `#[implement]` can't do, so the APO object itself
//! (`object.rs`) is a hand-built COM object with its own vtables.

mod config;
mod media;
mod object;

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER, S_FALSE, S_OK};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};
use wutils_core::clsid;

/// Live objects + server locks.
static REFS: AtomicIsize = AtomicIsize::new(0);

struct ModuleRef;

impl ModuleRef {
    fn new() -> Self {
        REFS.fetch_add(1, Ordering::SeqCst);
        ModuleRef
    }
}

impl Drop for ModuleRef {
    fn drop(&mut self) {
        REFS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `f`, turning a panic into `E_FAIL` instead of unwinding into the engine.
fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(E_FAIL.into()))
}

/// Like [`guard`], for raw COM entry points.
fn guard_hr(f: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(E_FAIL)
}

// --- Class factory / exports ---

#[implement(IClassFactory)]
struct Factory {
    _ref: ModuleRef,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, iid: *const GUID, object: *mut *mut c_void) -> Result<()> {
        guard(|| {
            if object.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *object = std::ptr::null_mut() };
            let outer = outer.as_ref().map_or(std::ptr::null_mut(), |o| o.as_raw());
            // COM rule: an aggregated object is only ever asked for its IUnknown.
            if !outer.is_null() && unsafe { *iid } != IUnknown::IID {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            unsafe { object::Apo::create(outer, iid, object).ok() }
        })
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            REFS.fetch_add(1, Ordering::SeqCst);
        } else {
            REFS.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllGetClassObject(clsid: *const GUID, iid: *const GUID, object: *mut *mut c_void) -> HRESULT {
    if clsid.is_null() || iid.is_null() || object.is_null() {
        return E_POINTER;
    }
    unsafe { *object = std::ptr::null_mut() };
    if unsafe { *clsid } != clsid::VOICE_APO {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    guard_hr(|| {
        let factory: IClassFactory = Factory { _ref: ModuleRef::new() }.into();
        unsafe { factory.query(iid, object) }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    // The config watcher thread runs code from this DLL once started.
    if REFS.load(Ordering::SeqCst) == 0 && !config::watcher_started() { S_OK } else { S_FALSE }
}

#[cfg(test)]
mod tests;
