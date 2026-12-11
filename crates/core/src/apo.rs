//! Where the mic enhancer's audio processing object and the app meet.
//!
//! The APO runs inside `audiodg.exe` (LocalService, session 0), so it can't
//! see the user's profile or the app's memory. The app writes the chain's
//! parameters to a small file under `%ProgramData%\Wutils` (any user may
//! create files there, and LocalService may read them); the APO polls it.

use std::path::PathBuf;

/// `%ProgramData%\Wutils`.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("Wutils")
}

/// The chain parameters (`wutils_dsp::wire` format).
pub fn config_path() -> PathBuf {
    data_dir().join("apo.cfg")
}

/// While this file exists the APO appends diagnostics to [`log_path`].
pub fn debug_marker() -> PathBuf {
    data_dir().join("apo.debug")
}

pub fn log_path() -> PathBuf {
    data_dir().join("apo.log")
}

/// Name of the DLL, both next to the app and in its installed location.
pub const DLL_NAME: &str = "wutils_apo.dll";
