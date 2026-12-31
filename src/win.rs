//! Everything that talks to Windows or Voicemeeter.
use std::ffi::{c_char, c_void, CString, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::core::{s, Result, GUID, PCWSTR, PWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::Endpoints::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows_core::implement;

pub const WM_VOLUME: u32 = WM_APP + 1;
pub const WM_DEFAULT_DEVICE: u32 = WM_APP + 2;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// ---- Windows master volume ----

/// Receives Core Audio callbacks on system threads and forwards them to the UI thread.
#[implement(IAudioEndpointVolumeCallback, IMMNotificationClient)]
struct Listener(isize);

impl Listener {
    fn post(&self, message: u32) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.0 as _)), message, WPARAM(0), LPARAM(0));
        }
    }
}

impl IAudioEndpointVolumeCallback_Impl for Listener_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        self.post(WM_VOLUME);
        Ok(())
    }
}

impl IMMNotificationClient_Impl for Listener_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        if flow == eRender && role == eMultimedia {
            self.post(WM_DEFAULT_DEVICE);
        }
        Ok(())
    }
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

pub struct Audio {
    enumerator: IMMDeviceEnumerator,
    endpoint: Option<IAudioEndpointVolume>,
    volume_callback: IAudioEndpointVolumeCallback,
    device_callback: IMMNotificationClient,
}

impl Audio {
    /// COM must already be initialised on this thread.
    pub fn new(hwnd: HWND) -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let volume_callback: IAudioEndpointVolumeCallback = Listener(hwnd.0 as isize).into();
            let device_callback: IMMNotificationClient = Listener(hwnd.0 as isize).into();
            enumerator.RegisterEndpointNotificationCallback(&device_callback)?;
            let mut audio = Self { enumerator, endpoint: None, volume_callback, device_callback };
            audio.rebind();
            Ok(audio)
        }
    }

    /// Follow the current default output device (there may be none).
    pub fn rebind(&mut self) {
        unsafe {
            if let Some(old) = self.endpoint.take() {
                let _ = old.UnregisterControlChangeNotify(&self.volume_callback);
            }
            self.endpoint = self
                .enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .and_then(|device| device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None))
                .and_then(|endpoint| endpoint.RegisterControlChangeNotify(&self.volume_callback).map(|()| endpoint))
                .ok();
        }
    }

    /// (volume percent, muted)
    pub fn read(&self) -> Option<(i32, bool)> {
        let endpoint = self.endpoint.as_ref()?;
        unsafe {
            let scalar = endpoint.GetMasterVolumeLevelScalar().ok()?;
            let mute = endpoint.GetMute().ok()?;
            Some(((scalar.clamp(0.0, 1.0) * 100.0).round() as i32, mute.as_bool()))
        }
    }

    pub fn set_volume(&self, percent: i32) {
        if let Some(endpoint) = &self.endpoint {
            unsafe {
                let _ = endpoint.SetMasterVolumeLevelScalar((percent as f32 / 100.0).clamp(0.0, 1.0), std::ptr::null());
            }
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        unsafe {
            let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.device_callback);
            if let Some(endpoint) = &self.endpoint {
                let _ = endpoint.UnregisterControlChangeNotify(&self.volume_callback);
            }
        }
    }
}

// ---- Voicemeeter Remote API ----

type NoArgs = unsafe extern "system" fn() -> i32;
type SetParameters = unsafe extern "system" fn(*const c_char) -> i32;
type GetStringW = unsafe extern "system" fn(*const c_char, *mut u16) -> i32;

#[derive(Clone, Copy)]
struct Api {
    login: NoArgs,
    logout: NoArgs,
    dirty: NoArgs,
    set: SetParameters,
    get_string: GetStringW,
}

#[derive(Default)]
pub struct Voicemeeter {
    api: Option<Api>,
    loaded: bool,
    logged_in: bool,
}

fn load_api() -> std::result::Result<(Api, PathBuf), String> {
    let installed = ["ProgramFiles(x86)", "ProgramFiles"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join(r"VB\Voicemeeter\VoicemeeterRemote64.dll"));
    let beside_exe = std::env::current_exe().ok().map(|exe| exe.with_file_name("VoicemeeterRemote64.dll"));
    let path = std::env::var_os("VOICEMEETER_REMOTE_DLL")
        .map(PathBuf::from)
        .into_iter()
        .chain(installed)
        .chain(beside_exe)
        .find(|p| p.is_file())
        .ok_or("VoicemeeterRemote64.dll not found. Set VOICEMEETER_REMOTE_DLL or install Voicemeeter.")?;

    let file = wide(&path.to_string_lossy());
    let library = unsafe { LoadLibraryW(PCWSTR(file.as_ptr())) }.map_err(|e| format!("Failed to load {}: {e}", path.display()))?;
    macro_rules! export {
        ($name:literal, $ty:ty) => {{
            let address = unsafe { GetProcAddress(library, s!($name)) }.ok_or(concat!("Voicemeeter export missing: ", $name))?;
            // The signature is the one documented in VoicemeeterRemote.h.
            unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(address) }
        }};
    }
    let api = Api {
        login: export!("VBVMR_Login", NoArgs),
        logout: export!("VBVMR_Logout", NoArgs),
        dirty: export!("VBVMR_IsParametersDirty", NoArgs),
        set: export!("VBVMR_SetParameters", SetParameters),
        get_string: export!("VBVMR_GetParameterStringW", GetStringW),
    };
    Ok((api, path))
}

impl Voicemeeter {
    /// Loads the DLL once and keeps one login for the life of the app.
    fn session(&mut self, log: &dyn Fn(&str)) -> Option<Api> {
        if !self.loaded {
            self.loaded = true;
            match load_api() {
                Ok((api, path)) => {
                    log(&format!("Loaded Voicemeeter remote DLL from: {}", path.display()));
                    self.api = Some(api);
                }
                Err(message) => log(&message),
            }
        }
        let api = self.api?;
        if !self.logged_in {
            let code = unsafe { (api.login)() };
            if code < 0 {
                log(&format!("Voicemeeter login failed with code {code}."));
                return None;
            }
            self.logged_in = true;
            log(&format!("Voicemeeter session opened (login code {code})."));
        }
        Some(api)
    }

    pub fn run(&mut self, script: &str, log: &dyn Fn(&str)) -> bool {
        let (Some(api), Ok(c_script)) = (self.session(log), CString::new(script)) else { return false };
        let code = unsafe { (api.set)(c_script.as_ptr()) };
        if code < 0 {
            log(&format!("Voicemeeter command failed with code {code}. Script: {script}"));
        }
        code >= 0
    }

    /// One string per parameter; empty when it cannot be read.
    pub fn strings(&mut self, names: &[String], log: &dyn Fn(&str)) -> Vec<String> {
        let api = self.session(log);
        if let Some(api) = api {
            unsafe { (api.dirty)() }; // refreshes the DLL's parameter cache
        }
        names
            .iter()
            .map(|name| {
                let mut buffer = [0u16; 512];
                match (api, CString::new(name.as_str())) {
                    (Some(api), Ok(name)) if unsafe { (api.get_string)(name.as_ptr(), buffer.as_mut_ptr()) } >= 0 => from_wide(&buffer),
                    _ => String::new(),
                }
            })
            .collect()
    }
}

impl Drop for Voicemeeter {
    fn drop(&mut self) {
        if let (Some(api), true) = (self.api, self.logged_in) {
            unsafe { (api.logout)() };
        }
    }
}

// ---- Device counting (replaces v2's PowerShell Get-PnpDevice calls) ----

const AUDIO_ENDPOINT_CLASS: GUID = GUID::from_u128(0xc166523c_fe0c_4a94_a586_f1a80cfbbf3e);

/// Calls `visit` for every present device, optionally limited to one setup class.
fn for_each_device(class: Option<&GUID>, mut visit: impl FnMut(HDEVINFO, &SP_DEVINFO_DATA)) -> Option<()> {
    let flags = if class.is_some() { DIGCF_PRESENT } else { DIGCF_PRESENT | DIGCF_ALLCLASSES };
    unsafe {
        let set = SetupDiGetClassDevsW(class.map(|c| c as *const GUID), PCWSTR::null(), None, flags).ok()?;
        let mut info = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        let mut index = 0;
        while SetupDiEnumDeviceInfo(set, index, &mut info).is_ok() {
            visit(set, &info);
            index += 1;
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    Some(())
}

pub fn count_audio_endpoints() -> Option<usize> {
    let mut count = 0;
    for_each_device(Some(&AUDIO_ENDPOINT_CLASS), |_, _| count += 1)?;
    Some(count)
}

pub fn count_devices(keep: impl Fn(&str) -> bool) -> Option<usize> {
    let mut count = 0;
    for_each_device(None, |set, info| {
        let property = |which| {
            let mut bytes = [0u8; 1024];
            unsafe { SetupDiGetDeviceRegistryPropertyW(set, info, which, None, Some(&mut bytes), None) }.ok()?;
            let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|&b| u16::from_le_bytes(b)).collect();
            Some(from_wide(&units))
        };
        let name = property(SPDRP_FRIENDLYNAME).or_else(|| property(SPDRP_DEVICEDESC));
        count += name.is_some_and(|n| keep(&n)) as usize;
    })?;
    Some(count)
}

// ---- Processes ----

/// (pid, lower-case exe name)
fn processes() -> Vec<(u32, String)> {
    let mut found = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return found };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            found.push((entry.th32ProcessID, from_wide(&entry.szExeFile).to_lowercase()));
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

/// Kills every voicemeeter* process and returns the path of the first one, for relaunch.
pub fn kill_voicemeeter() -> Option<PathBuf> {
    let mut relaunch = None;
    for (pid, _) in processes().into_iter().filter(|(_, name)| name.starts_with("voicemeeter")) {
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { continue };
            let mut buffer = [0u16; 1024];
            let mut length = buffer.len() as u32;
            if relaunch.is_none() && QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut length).is_ok() {
                relaunch = Some(PathBuf::from(OsString::from_wide(&buffer[..length as usize])));
            }
            let _ = TerminateProcess(process, 1);
            let _ = CloseHandle(process);
        }
    }
    relaunch
}

/// Closes every other VVC so its files can be replaced.
pub fn close_other_copies() {
    let others = processes().into_iter().filter(|(pid, name)| name == "vvc.exe" && *pid != std::process::id());
    for (pid, _) in others {
        unsafe {
            let Ok(process) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) else { continue };
            let _ = TerminateProcess(process, 0);
            WaitForSingleObject(process, 5000);
            let _ = CloseHandle(process);
        }
    }
}

/// Sets audiodg.exe's priority and affinity; `affinity: None` restores all cores.
pub fn tune_audiodg(priority: u32, affinity: Option<usize>) -> Result<()> {
    let Some((pid, _)) = processes().into_iter().find(|(_, name)| name == "audiodg.exe") else { return Ok(()) };
    unsafe {
        let process = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let result = SetPriorityClass(process, PROCESS_CREATION_FLAGS(priority)).and_then(|()| {
            let mask = match affinity {
                Some(mask) => mask,
                None => {
                    let (mut own, mut system) = (0, 0);
                    GetProcessAffinityMask(process, &mut own, &mut system)?;
                    system
                }
            };
            SetProcessAffinityMask(process, mask)
        });
        let _ = CloseHandle(process);
        result
    }
}

// ---- Registry (HKCU) ----

pub fn reg_set(key: &str, name: &str, value: &str) -> Result<()> {
    let (key, name, value) = (wide(key), wide(name), wide(value));
    let data = value.as_ptr() as *const c_void;
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), REG_SZ.0, Some(data), (value.len() * 2) as u32).ok() }
}

#[cfg(test)]
pub fn reg_get(key: &str, name: &str) -> Option<String> {
    let (key, name) = (wide(key), wide(name));
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let data = Some(buffer.as_mut_ptr() as *mut c_void);
    unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, data, Some(&mut size)) }
        .ok()
        .ok()?;
    Some(from_wide(&buffer))
}

/// Missing is fine.
pub fn reg_delete_value(key: &str, name: &str) -> Result<()> {
    let (key, name) = (wide(key), wide(name));
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr())) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        status => status.ok(),
    }
}

pub fn reg_delete_tree(key: &str) {
    let key = wide(key);
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr())) };
}

// ---- Start with Windows ----

/// Writes or removes HKCU\...\Run\VVC for this exe.
pub fn set_autostart(enabled: bool) -> Result<()> {
    let key = r"Software\Microsoft\Windows\CurrentVersion\Run";
    if enabled {
        reg_set(key, "VVC", &format!("\"{}\"", std::env::current_exe()?.display()))
    } else {
        reg_delete_value(key, "VVC")
    }
}
