//! Puts the mic enhancer's APO (`wutils_apo.dll`) into Windows' audio engine,
//! and takes it out again. This is the one part of Wutils that needs
//! administrator rights — the audio engine only loads effects registered under
//! HKLM and attached to an endpoint's `FxProperties` — so it runs in a separate
//! elevated copy of `wutils.exe` (`--apo-install` / `--apo-uninstall`, see
//! [`run_from_args`]) that the app starts through a UAC prompt ([`run_elevated`]).
//!
//! Installing:
//! 1. stops the audio service (and the services that depend on it), so
//!    `audiodg.exe` lets go of any older copy of the DLL;
//! 2. copies the DLL to `Program Files\Wutils` under a content-hashed name —
//!    a copy that's still mapped somewhere never shadows the new one;
//! 3. registers the COM class and the APO;
//! 4. attaches it to exactly one microphone as its stream effect (SFX),
//!    backing up the values it replaces under `HKLM\SOFTWARE\Wutils\ApoBackup`
//!    and putting any other microphone it was on back the way it was;
//! 5. starts the audio services again.
//!
//! Reads ([`status`]) need no elevation.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};
use wutils_core::apo as paths;
use wutils_core::clsid;

pub const INSTALL_ARG: &str = "--apo-install";
pub const UNINSTALL_ARG: &str = "--apo-uninstall";

const CAPTURE: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture";
const APO_KEY: &str = r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects";
const CLSID_KEY: &str = r"SOFTWARE\Classes\CLSID";
const BACKUP_KEY: &str = r"SOFTWARE\Wutils\ApoBackup";
/// Names of the backed-up values that didn't exist before (REG_MULTI_SZ).
const ABSENT: &str = "Absent";

/// `PKEY_FX_Association` (KSNODETYPE_ANY = GUID_NULL).
const FX_ASSOCIATION: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0";
/// `PKEY_FX_StreamEffectClsid`: the SFX.
const FX_STREAM: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5";
/// `PKEY_CompositeFX_StreamEffectClsid`: a list of SFX, used instead of the
/// single one when present.
const FX_COMPOSITE_STREAM: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13";
/// `PKEY_SFX_ProcessingModes_Supported_For_Streaming`.
const SFX_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5";
/// `AUDIO_SIGNALPROCESSINGMODE_DEFAULT`.
const MODE_DEFAULT: &str = "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}";
/// `PKEY_AudioEndpoint_Disable_SysFx` ("Audio enhancements: Off").
const DISABLE_SYSFX: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";
/// The values we may change on an endpoint (and so back up).
const TRACKED: [&str; 4] = [FX_ASSOCIATION, FX_STREAM, FX_COMPOSITE_STREAM, SFX_MODES];
/// `IID_IAudioProcessingObject`.
const APO_INTERFACE: &str = "{FD7F2B29-24D0-4B5C-B177-592C39F9CA10}";
const FRIENDLY_NAME: &str = "Wutils voice enhancer";

// --- Status (no elevation) ---

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// The endpoint GUID (`{…}`) the APO is attached to.
    pub endpoint: Option<String>,
    /// The registered DLL is the one shipped next to this app.
    pub current: bool,
}

/// `{0.0.1.00000000}.{guid}` → `{guid}`.
pub fn endpoint_guid(device_id: &str) -> Option<&str> {
    let i = device_id.rfind(".{")?;
    Some(&device_id[i + 1..])
}

pub fn status() -> Status {
    let endpoint = attached_endpoints().into_iter().next();
    let registered = Key::open(HKEY_LOCAL_MACHINE, &inproc_key(), KEY_READ).and_then(|k| k.get_string(None));
    let current = match (registered, bundled_name()) {
        (Some(path), Some(name)) => path.to_ascii_lowercase().ends_with(&name.to_ascii_lowercase()) && Path::new(&path).exists(),
        _ => false,
    };
    Status { endpoint, current }
}

/// Whether "Audio enhancements" is off for this mic (the engine then skips
/// every effect, ours included).
pub fn effects_disabled(endpoint: &str) -> bool {
    Key::open(HKEY_LOCAL_MACHINE, &format!(r"{CAPTURE}\{endpoint}\Properties"), KEY_READ)
        .and_then(|k| k.get_dword(DISABLE_SYSFX))
        .is_some_and(|v| v != 0)
}

/// Endpoints whose FX list names our CLSID.
fn attached_endpoints() -> Vec<String> {
    let ours = clsid::braced(&clsid::VOICE_APO).to_ascii_lowercase();
    let Some(capture) = Key::open(HKEY_LOCAL_MACHINE, CAPTURE, KEY_READ) else { return Vec::new() };
    capture
        .subkeys()
        .into_iter()
        .filter(|endpoint| {
            let Some(fx) = Key::open(HKEY_LOCAL_MACHINE, &format!(r"{CAPTURE}\{endpoint}\FxProperties"), KEY_READ)
            else {
                return false;
            };
            let single = fx.get_string(Some(FX_STREAM)).is_some_and(|v| v.to_ascii_lowercase() == ours);
            let composite = fx
                .get_multi(FX_COMPOSITE_STREAM)
                .is_some_and(|list| list.iter().any(|v| v.to_ascii_lowercase() == ours));
            single || composite
        })
        .collect()
}

fn inproc_key() -> String {
    format!(r"{CLSID_KEY}\{}\InprocServer32", clsid::braced(&clsid::VOICE_APO))
}

/// `wutils_apo.<hash>.dll` for the DLL next to the app (cached by size+mtime).
fn bundled_name() -> Option<String> {
    static CACHE: Mutex<Option<((u64, std::time::SystemTime), String)>> = Mutex::new(None);
    let path = crate::features::exe_dir().join(paths::DLL_NAME);
    let meta = std::fs::metadata(&path).ok()?;
    let key = (meta.len(), meta.modified().ok()?);
    let mut cache = CACHE.lock().unwrap();
    if let Some((k, name)) = cache.as_ref()
        && *k == key
    {
        return Some(name.clone());
    }
    let bytes = std::fs::read(&path).ok()?;
    let hash = Sha256::digest(&bytes);
    let hex: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let name = format!("wutils_apo.{hex}.dll");
    *cache = Some((key, name.clone()));
    Some(name)
}

// --- Running the elevated part ---

fn result_path() -> PathBuf {
    paths::data_dir().join("setup-result.txt")
}

/// Starts the elevated copy (UAC prompt) and waits for it. Blocks: call it off
/// the UI thread. `Err` carries a message for the user.
pub fn run_elevated(args: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(result_path());
    let file = HSTRING::from(exe.as_os_str());
    let params = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                "Cancelled.".into()
            } else {
                format!("Couldn't start the installer: {}", e.message())
            });
        }
        if info.hProcess.is_invalid() {
            return Err("Couldn't start the installer.".into());
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        if code == 0 {
            return Ok(());
        }
    }
    let message = std::fs::read_to_string(result_path()).unwrap_or_default();
    Err(if message.trim().is_empty() { "Installation failed.".into() } else { message.trim().to_string() })
}

/// Handles `--apo-install <device id> [user sid]` / `--apo-uninstall` (the
/// elevated copy). `None` for a normal launch; otherwise the exit code.
pub fn run_from_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some(INSTALL_ARG) => {
            let device = args.get(2)?;
            install(device, args.get(3).map(String::as_str))
        }
        Some(UNINSTALL_ARG) => uninstall(),
        _ => return None,
    };
    let _ = std::fs::create_dir_all(paths::data_dir());
    match result {
        Ok(()) => {
            let _ = std::fs::write(result_path(), "ok");
            Some(0)
        }
        Err(message) => {
            let _ = std::fs::write(result_path(), &message);
            Some(1)
        }
    }
}

fn install(device_id: &str, user_sid: Option<&str>) -> Result<(), String> {
    let endpoint = endpoint_guid(device_id).ok_or("Unknown microphone.")?.to_string();
    let fx_path = format!(r"{CAPTURE}\{endpoint}\FxProperties");
    // Administrators may set values on an endpoint's FxProperties, but not
    // create the key: an endpoint without one can't take effects this way.
    if Key::open(HKEY_LOCAL_MACHINE, &fx_path, KEY_READ).is_none() {
        return Err("Windows doesn't allow audio effects on this microphone.".into());
    }
    let source = crate::features::exe_dir().join(paths::DLL_NAME);
    let name = bundled_name().ok_or_else(|| format!("{} is missing next to wutils.exe.", paths::DLL_NAME))?;

    prepare_data_dir(user_sid);
    let audio = AudioService::stop()?;
    let result = (|| {
        let dll = copy_dll(&source, &name)?;
        register(&dll).map_err(|e| format!("Couldn't register the effect: {e}"))?;
        for other in backups().into_iter().filter(|e| !e.eq_ignore_ascii_case(&endpoint)) {
            restore(&other);
        }
        detach_everywhere_except(&endpoint);
        attach(&endpoint).map_err(|e| format!("Couldn't attach the effect to the microphone: {e}"))
    })();
    let started = audio.start();
    result?;
    started
}

fn uninstall() -> Result<(), String> {
    let audio = AudioService::stop()?;
    for endpoint in backups() {
        restore(&endpoint);
    }
    detach_everywhere_except("");
    let braced = clsid::braced(&clsid::VOICE_APO);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(format!(r"{APO_KEY}\{braced}")));
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(format!(r"{CLSID_KEY}\{braced}")));
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(BACKUP_KEY));
    }
    remove_old_dlls(None);
    audio.start()
}

/// `%ProgramData%\Wutils`, writable by the user (the app writes the config
/// unelevated) and by LocalService (the audio engine appends its debug log).
fn prepare_data_dir(user_sid: Option<&str>) {
    let dir = paths::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut grants = vec!["*S-1-5-19:(OI)(CI)M".to_string()];
    if let Some(sid) = user_sid.filter(|s| s.starts_with("S-1-") && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
        grants.push(format!("*{sid}:(OI)(CI)M"));
    }
    let mut cmd = std::process::Command::new("icacls.exe");
    cmd.arg(&dir);
    for g in &grants {
        cmd.arg("/grant").arg(g);
    }
    // CREATE_NO_WINDOW: no console flashing up.
    let _ = std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000).status();
}

fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("Wutils")
}

fn copy_dll(source: &Path, name: &str) -> Result<PathBuf, String> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    let dest = dir.join(name);
    if !dest.exists() {
        std::fs::copy(source, &dest).map_err(|e| format!("Couldn't copy the effect DLL: {e}"))?;
    }
    remove_old_dlls(Some(name));
    Ok(dest)
}

/// Deletes installed DLLs other than `keep` (those still mapped stay until
/// the next install).
fn remove_old_dlls(keep: Option<&str>) {
    let dir = install_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("wutils_apo.") && name.ends_with(".dll") && Some(name.as_str()) != keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    if keep.is_none() {
        let _ = std::fs::remove_dir(&dir);
    }
}

fn register(dll: &Path) -> windows::core::Result<()> {
    let braced = clsid::braced(&clsid::VOICE_APO);
    let class = Key::create(&format!(r"{CLSID_KEY}\{braced}"))?;
    class.set_string(None, FRIENDLY_NAME)?;
    let inproc = Key::create(&inproc_key())?;
    inproc.set_string(None, &dll.to_string_lossy())?;
    inproc.set_string(Some("ThreadingModel"), "Both")?;

    let apo = Key::create(&format!(r"{APO_KEY}\{braced}"))?;
    apo.set_string(Some("FriendlyName"), FRIENDLY_NAME)?;
    apo.set_string(Some("Copyright"), "Wutils")?;
    for (name, value) in [
        ("MajorVersion", 1),
        ("MinorVersion", 0),
        ("Flags", 14), // APO_FLAG_DEFAULT
        ("MinInputConnections", 1),
        ("MaxInputConnections", 1),
        ("MinOutputConnections", 1),
        ("MaxOutputConnections", 1),
        ("MaxInstances", u32::MAX),
        ("NumAPOInterfaces", 1),
    ] {
        apo.set_dword(name, value)?;
    }
    apo.set_string(Some("APOInterface0"), APO_INTERFACE)
}

fn backups() -> Vec<String> {
    Key::open(HKEY_LOCAL_MACHINE, BACKUP_KEY, KEY_READ).map(|k| k.subkeys()).unwrap_or_default()
}

/// Makes our APO the mic's stream effect, backing up what it replaces (once:
/// a re-install keeps the original backup).
fn attach(endpoint: &str) -> windows::core::Result<()> {
    let fx = Key::open(HKEY_LOCAL_MACHINE, &format!(r"{CAPTURE}\{endpoint}\FxProperties"), KEY_READ | KEY_SET_VALUE)
        .ok_or_else(|| windows::core::Error::from(ERROR_FILE_NOT_FOUND.to_hresult()))?;
    let backup_path = format!(r"{BACKUP_KEY}\{endpoint}");
    if Key::open(HKEY_LOCAL_MACHINE, &backup_path, KEY_READ).is_none() {
        let backup = Key::create(&backup_path)?;
        let mut absent = Vec::new();
        for name in TRACKED {
            match fx.get_raw(name) {
                Some((kind, data)) => backup.set_raw(name, kind, &data)?,
                None => absent.push(name.to_string()),
            }
        }
        backup.set_multi(ABSENT, &absent)?;
    }

    let ours = clsid::braced(&clsid::VOICE_APO);
    if let Some(list) = fx.get_multi(FX_COMPOSITE_STREAM) {
        // The endpoint uses the composite list: put ours first, keep the rest.
        let mut next = vec![ours.clone()];
        next.extend(list.into_iter().filter(|v| !v.eq_ignore_ascii_case(&ours)));
        fx.set_multi(FX_COMPOSITE_STREAM, &next)?;
    } else {
        fx.set_string(Some(FX_STREAM), &ours)?;
    }
    if fx.get_raw(FX_ASSOCIATION).is_none() {
        fx.set_string(Some(FX_ASSOCIATION), "{00000000-0000-0000-0000-000000000000}")?;
    }
    let modes = fx.get_multi(SFX_MODES).unwrap_or_default();
    if !modes.iter().any(|m| m.eq_ignore_ascii_case(MODE_DEFAULT)) {
        let mut next = modes;
        next.push(MODE_DEFAULT.to_string());
        fx.set_multi(SFX_MODES, &next)?;
    }
    Ok(())
}

/// Puts an endpoint's tracked values back as they were and drops the backup.
fn restore(endpoint: &str) {
    let backup_path = format!(r"{BACKUP_KEY}\{endpoint}");
    let Some(backup) = Key::open(HKEY_LOCAL_MACHINE, &backup_path, KEY_READ) else { return };
    if let Some(fx) =
        Key::open(HKEY_LOCAL_MACHINE, &format!(r"{CAPTURE}\{endpoint}\FxProperties"), KEY_READ | KEY_SET_VALUE)
    {
        let absent = backup.get_multi(ABSENT).unwrap_or_default();
        for name in TRACKED {
            if let Some((kind, data)) = backup.get_raw(name) {
                let _ = fx.set_raw(name, kind, &data);
            } else if absent.iter().any(|a| a == name) {
                fx.delete(name);
            }
        }
    }
    drop(backup);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(backup_path));
    }
}

/// Safety net for endpoints that name our CLSID without a backup (e.g. the
/// backup key was removed by hand): take ours out of their lists.
fn detach_everywhere_except(keep: &str) {
    let ours = clsid::braced(&clsid::VOICE_APO);
    for endpoint in attached_endpoints().into_iter().filter(|e| !e.eq_ignore_ascii_case(keep)) {
        let Some(fx) =
            Key::open(HKEY_LOCAL_MACHINE, &format!(r"{CAPTURE}\{endpoint}\FxProperties"), KEY_READ | KEY_SET_VALUE)
        else {
            continue;
        };
        if fx.get_string(Some(FX_STREAM)).is_some_and(|v| v.eq_ignore_ascii_case(&ours)) {
            fx.delete(FX_STREAM);
        }
        if let Some(list) = fx.get_multi(FX_COMPOSITE_STREAM) {
            let rest: Vec<String> = list.iter().filter(|v| !v.eq_ignore_ascii_case(&ours)).cloned().collect();
            if rest.len() != list.len() {
                let _ = fx.set_multi(FX_COMPOSITE_STREAM, &rest);
            }
        }
    }
}

// --- Audio service ---

/// Stopped audio services, to be started again with [`AudioService::start`].
struct AudioService {
    /// Services that depended on Audiosrv and were running.
    dependents: Vec<String>,
}

const STOP_TIMEOUT: Duration = Duration::from_secs(20);

impl AudioService {
    fn stop() -> Result<Self, String> {
        let scm = Scm::open()?;
        let audio = scm.service("Audiosrv").ok_or("Can't control the Windows Audio service.")?;
        let dependents = audio.running_dependents();
        for name in &dependents {
            if let Some(s) = scm.service(name) {
                s.stop();
            }
        }
        if !audio.stop() {
            // Put back what we stopped before giving up.
            for name in &dependents {
                if let Some(s) = scm.service(name) {
                    s.start();
                }
            }
            return Err("Couldn't stop the Windows Audio service.".into());
        }
        // audiodg.exe exits with the service; give it a moment to unmap DLLs.
        std::thread::sleep(Duration::from_millis(500));
        Ok(Self { dependents })
    }

    fn start(self) -> Result<(), String> {
        let scm = Scm::open()?;
        let ok = scm.service("Audiosrv").is_some_and(|s| s.start());
        for name in &self.dependents {
            if let Some(s) = scm.service(name) {
                s.start();
            }
        }
        if ok { Ok(()) } else { Err("Couldn't restart the Windows Audio service. Restart Windows.".into()) }
    }
}

struct Scm(SC_HANDLE);

impl Scm {
    fn open() -> Result<Self, String> {
        unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
            .map(Scm)
            .map_err(|e| format!("Can't open the service manager: {}", e.message()))
    }

    fn service(&self, name: &str) -> Option<Service> {
        let access = SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS;
        unsafe { OpenServiceW(self.0, &HSTRING::from(name), access) }.ok().map(Service)
    }
}

impl Drop for Scm {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

struct Service(SC_HANDLE);

impl Service {
    fn state(&self) -> Option<SERVICE_STATUS_CURRENT_STATE> {
        let mut status = SERVICE_STATUS::default();
        unsafe { QueryServiceStatus(self.0, &mut status) }.ok()?;
        Some(status.dwCurrentState)
    }

    fn wait_for(&self, state: SERVICE_STATUS_CURRENT_STATE) -> bool {
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if self.state() == Some(state) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    fn stop(&self) -> bool {
        if self.state() == Some(SERVICE_STOPPED) {
            return true;
        }
        let mut status = SERVICE_STATUS::default();
        let _ = unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) };
        self.wait_for(SERVICE_STOPPED)
    }

    fn start(&self) -> bool {
        if self.state() == Some(SERVICE_RUNNING) {
            return true;
        }
        let _ = unsafe { StartServiceW(self.0, None) };
        self.wait_for(SERVICE_RUNNING)
    }

    fn running_dependents(&self) -> Vec<String> {
        let mut needed = 0u32;
        let mut count = 0u32;
        unsafe {
            let _ = EnumDependentServicesW(self.0, SERVICE_ACTIVE, None, 0, &mut needed, &mut count);
            if needed == 0 {
                return Vec::new();
            }
            // u64 storage keeps the structs aligned.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let entries = buf.as_mut_ptr() as *mut ENUM_SERVICE_STATUSW;
            if EnumDependentServicesW(self.0, SERVICE_ACTIVE, Some(entries), needed, &mut needed, &mut count).is_err()
            {
                return Vec::new();
            }
            (0..count as usize).filter_map(|i| (*entries.add(i)).lpServiceName.to_string().ok()).collect()
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

// --- HKLM registry ---

struct Key(HKEY);

fn ok(err: WIN32_ERROR) -> windows::core::Result<()> {
    err.ok()
}

impl Key {
    fn open(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> Option<Key> {
        let mut key = HKEY::default();
        ok(unsafe { RegOpenKeyExW(root, &HSTRING::from(path), None, access, &mut key) }).ok()?;
        Some(Key(key))
    }

    fn create(path: &str) -> windows::core::Result<Key> {
        let mut key = HKEY::default();
        ok(unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(path),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
        })?;
        Ok(Key(key))
    }

    fn subkeys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for index in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let res = unsafe { RegEnumKeyExW(self.0, index, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) };
            if res.is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..len as usize]));
        }
        out
    }

    fn get_raw(&self, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
        let name = HSTRING::from(name);
        let mut kind = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        unsafe {
            ok(RegQueryValueExW(self.0, &name, None, Some(&mut kind), None, Some(&mut size))).ok()?;
            let mut data = vec![0u8; size as usize];
            ok(RegQueryValueExW(self.0, &name, None, Some(&mut kind), Some(data.as_mut_ptr()), Some(&mut size))).ok()?;
            data.truncate(size as usize);
            Some((kind, data))
        }
    }

    fn get_string(&self, name: Option<&str>) -> Option<String> {
        let (kind, data) = self.get_raw(name.unwrap_or(""))?;
        (kind == REG_SZ || kind == REG_EXPAND_SZ).then(|| wutils_core::from_wide(&utf16(&data)))
    }

    fn get_dword(&self, name: &str) -> Option<u32> {
        let (kind, data) = self.get_raw(name)?;
        (kind == REG_DWORD && data.len() >= 4).then(|| u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
    }

    fn get_multi(&self, name: &str) -> Option<Vec<String>> {
        let (kind, data) = self.get_raw(name)?;
        if kind != REG_MULTI_SZ {
            return None;
        }
        let text = String::from_utf16_lossy(&utf16(&data));
        Some(text.split('\0').filter(|s| !s.is_empty()).map(str::to_string).collect())
    }

    fn set_raw(&self, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> windows::core::Result<()> {
        ok(unsafe { RegSetValueExW(self.0, &HSTRING::from(name), None, kind, Some(data)) })
    }

    fn set_string(&self, name: Option<&str>, value: &str) -> windows::core::Result<()> {
        let bytes: Vec<u8> = wutils_core::wide(value).iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set_raw(name.unwrap_or(""), REG_SZ, &bytes)
    }

    fn set_dword(&self, name: &str, value: u32) -> windows::core::Result<()> {
        self.set_raw(name, REG_DWORD, &value.to_le_bytes())
    }

    fn set_multi(&self, name: &str, values: &[String]) -> windows::core::Result<()> {
        let mut units: Vec<u16> = Vec::new();
        for v in values {
            units.extend(v.encode_utf16());
            units.push(0);
        }
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set_raw(name, REG_MULTI_SZ, &bytes)
    }

    fn delete(&self, name: &str) {
        unsafe {
            let _ = RegDeleteValueW(self.0, &HSTRING::from(name));
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn utf16(bytes: &[u8]) -> Vec<u16> {
    bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_ids() {
        assert_eq!(
            endpoint_guid("{0.0.1.00000000}.{d232f4c9-f27f-4302-b584-ea21dfb4045f}"),
            Some("{d232f4c9-f27f-4302-b584-ea21dfb4045f}")
        );
        assert_eq!(endpoint_guid("nonsense"), None);
    }

    #[test]
    fn reads_without_elevation() {
        // Must not need admin or panic on a machine without the APO.
        let _ = status();
    }
}
