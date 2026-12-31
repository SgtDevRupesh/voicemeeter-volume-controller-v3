//! VVC: keeps Voicemeeter gain in step with the Windows master volume, from the tray.
#![windows_subsystem = "windows"]

mod logic;
mod setup;
mod win;

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

use logic::Settings;
use win::{wide, Audio, Voicemeeter};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP;
const TIMER_DEVICES: usize = 1;
const TIMER_RESUME: usize = 2;
const TIMER_RESUME_TWEAK: usize = 3;
const DEVICE_SETTLE_MS: u32 = 1000;

// Menu command ids. Toggles are 1..=11 in the order of `toggle_field`.
const START_WITH_WINDOWS: usize = 5;
const REMEMBER_VOLUME: usize = 9;
const CRACKLE_FIX: usize = 11;
const SHOW_VOICEMEETER: usize = 20;
const RESTART_VOICEMEETER: usize = 21;
const RESTART_ENGINE: usize = 22;
const OPEN_APP_FOLDER: usize = 23;
const OPEN_LOGS_FOLDER: usize = 24;
const EXIT: usize = 25;
const STRIP: usize = 100;
const BUS: usize = 200;

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn data_dir() -> &'static Path {
    DATA_DIR.get_or_init(|| {
        std::env::var_os("VVC_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("VVC"))
    })
}

fn stamp(t: SYSTEMTIME, date_sep: &str, time_sep: &str) -> String {
    format!(
        "{:04}-{:02}-{:02}{date_sep}{:02}{time_sep}{:02}{time_sep}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

fn append(file: &str, message: &str) {
    let dir = data_dir().join("logs");
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join(file)) {
        let now = unsafe { GetLocalTime() };
        let _ = writeln!(f, "[{}] {message}\r", stamp(now, " ", ":"));
    }
}

fn log(message: &str) {
    append("vvc.log", message);
}

/// Renames the previous run's log after its last write time, as v2 did.
fn rotate_log() {
    let dir = data_dir().join("logs");
    let current = dir.join("vvc.log");
    let Ok(meta) = fs::metadata(&current) else { return };
    let ticks = meta.last_write_time();
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let _ = FileTimeToSystemTime(&file_time, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut local);
    }
    let name = stamp(local, "_", "-");
    let mut target = dir.join(format!("vvc-{name}.log"));
    if target.exists() {
        target = dir.join(format!("vvc-{name}-{}.log", std::process::id()));
    }
    let _ = fs::rename(current, target);
}

fn load_settings() -> Settings {
    let path = data_dir().join("settings.json");
    let Ok(text) = fs::read_to_string(&path) else { return Settings::default() };
    logic::parse_settings(&text).unwrap_or_else(|| {
        let _ = fs::copy(&path, path.with_extension("json.bad"));
        log("settings.json is unreadable; kept a copy as settings.json.bad and using defaults.");
        Settings::default()
    })
}

struct App {
    hwnd: HWND,
    icon: HICON,
    settings: Settings,
    audio: Audio,
    voicemeeter: Voicemeeter,
    last_seen: Option<(i32, bool)>,
    last_volume: Option<i32>,
    last_volume_time: Instant,
    audio_devices: Option<usize>,
    any_devices: Option<usize>,
}

impl App {
    fn save(&self) {
        let path = data_dir().join("settings.json");
        let temp = path.with_extension("json.tmp");
        let written = serde_json::to_string_pretty(&self.settings)
            .map_err(std::io::Error::from)
            .and_then(|json| fs::write(&temp, json))
            .and_then(|()| fs::rename(&temp, &path));
        if let Err(e) = written {
            log(&format!("Could not save settings: {e}"));
        }
    }

    fn add_tray_icon(&self) {
        let mut data = self.tray_data();
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = self.icon;
        for (to, from) in data.szTip.iter_mut().zip(wide("VVC - Voicemeeter Volume Controller V3")) {
            *to = from;
        }
        // Fails when the taskbar is not up yet; TaskbarCreated adds it again.
        let _ = unsafe { Shell_NotifyIconW(NIM_ADD, &data) };
    }

    fn tray_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.hwnd, uID: 1, ..Default::default() }
    }

    fn restart_engine(&mut self, reason: &str) {
        let ok = self.voicemeeter.run("Command.Restart = 1;", &log);
        let outcome = if ok { "command accepted" } else { "failed" };
        log(&format!("Audio engine restart {outcome}. Reason: {reason}"));
    }

    fn targets(&self) -> impl Iterator<Item = (&'static str, u8)> + '_ {
        let strips = self.settings.bound_strips.iter().map(|&i| ("Strip", i));
        strips.chain(self.settings.bound_buses.iter().map(|&i| ("Bus", i)))
    }

    /// Runs on every Windows volume or mute change.
    fn sync_volume(&mut self) {
        let Some((volume, mute)) = self.audio.read() else { return };
        if self.last_seen == Some((volume, mute)) {
            return;
        }
        let old_mute = self.last_seen.replace((volume, mute)).map(|(_, m)| m);
        log(&format!("Audio changed: volume={volume}% mute={mute}"));

        let quiet = self.last_volume_time.elapsed().as_millis();
        if let Some(previous) = logic::spike_revert(volume, self.last_volume, quiet, &self.settings) {
            self.audio.set_volume(previous);
            log(&format!("Driver anomaly detected: volume jumped to 100 from {previous}. Reverting."));
            return;
        }
        self.last_volume = Some(volume);
        self.last_volume_time = Instant::now();

        if self.settings.remember_volume {
            self.settings.initial_volume = Some(volume);
            self.save();
        }

        let gain = logic::gain_db(volume, &self.settings);
        let mut script = String::new();
        let sync_mute = self.settings.sync_mute && old_mute.is_some_and(|m| m != mute);
        for (kind, i) in self.targets() {
            script += &format!("{kind}[{i}].Gain={gain:.1};");
            if sync_mute {
                script += &format!("{kind}[{i}].Mute={};", mute as u8);
            }
        }
        if !script.is_empty() {
            let ok = self.voicemeeter.run(&script, &log);
            log(&format!("{script} -> {}", if ok { "OK" } else { "FAILED" }));
        }
    }

    fn check_devices(&mut self, may_restart: bool) {
        let blacklist = &self.settings.device_blacklist;
        let audio = win::count_audio_endpoints();
        let any = win::count_devices(|name| logic::counts_as_device(name, blacklist));
        let mut restart = false;
        for (label, now, last, enabled) in [
            ("Audio device", audio, &mut self.audio_devices, self.settings.restart_audio_engine_on_device_change),
            ("Any-device", any, &mut self.any_devices, self.settings.restart_audio_engine_on_any_device_change),
        ] {
            let Some(now) = now else { continue };
            let before = *last;
            let changed = logic::count_changed(last, now);
            match before {
                None => log(&format!("{label} count: {now}.")),
                Some(old) if old != now => log(&format!("{label} count changed ({old} => {now}).")),
                _ => {}
            }
            restart |= changed && enabled;
        }
        if restart && may_restart {
            self.restart_engine("Device Change");
        }
    }

    fn apply_crackle_fix(&self) {
        match win::tune_audiodg(self.settings.audiodg_priority, Some(self.settings.audiodg_affinity)) {
            Ok(()) => log("Applied audiodg tweak."),
            Err(e) => log(&format!("audiodg tweak failed (needs administrator): {e}")),
        }
    }

    fn set_autostart(&mut self, enabled: bool) -> bool {
        match win::set_autostart(enabled) {
            Ok(()) => {
                log(if enabled { "Enabled startup entry." } else { "Disabled startup entry." });
                true
            }
            Err(e) => {
                log(&format!("Startup entry change failed: {e}"));
                false
            }
        }
    }

    fn toggle_field(&mut self, id: usize) -> Option<&mut bool> {
        let s = &mut self.settings;
        Some(match id {
            1 => &mut s.restart_audio_engine_on_device_change,
            2 => &mut s.restart_audio_engine_on_any_device_change,
            3 => &mut s.restart_audio_engine_on_resume,
            4 => &mut s.restart_audio_engine_on_app_launch,
            START_WITH_WINDOWS => &mut s.start_with_windows,
            6 => &mut s.limit_db_gain_to_0,
            7 => &mut s.linear_volume_scale,
            8 => &mut s.sync_mute,
            REMEMBER_VOLUME => &mut s.remember_volume,
            10 => &mut s.apply_volume_fix,
            CRACKLE_FIX => &mut s.apply_crackle_fix,
            _ => return None,
        })
    }

    fn build_menu(&mut self) -> windows::core::Result<HMENU> {
        let mut names = Vec::new();
        for kind in ["Strip", "Bus"] {
            for i in 0..8 {
                names.push(format!("{kind}[{i}].Label"));
                names.push(format!("{kind}[{i}].device.name"));
            }
        }
        // Read only when the menu opens, so nothing polls in the background.
        let values = self.voicemeeter.strings(&names, &log);

        let item = |menu: HMENU, id: usize, text: &str, checked: bool| unsafe {
            let flags = if checked { MF_STRING | MF_CHECKED } else { MF_STRING };
            AppendMenuW(menu, flags, id, PCWSTR(wide(text).as_ptr()))
        };
        let header = |menu: HMENU, text: &str| unsafe { AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide(text).as_ptr())) };
        let separator = |menu: HMENU| unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, None) };
        let submenu = |menu: HMENU, child: HMENU, text: &str| unsafe { AppendMenuW(menu, MF_POPUP, child.0 as usize, PCWSTR(wide(text).as_ptr())) };
        let toggle = |app: &mut App, menu: HMENU, id: usize, text: &str| {
            let checked = app.toggle_field(id).is_some_and(|v| *v);
            item(menu, id, text, checked)
        };

        unsafe {
            let menu = CreatePopupMenu()?;
            header(menu, "VVC")?;

            let bindings = CreatePopupMenu()?;
            for (kind, title, fallback, base, offset) in [(0, "INPUTS", "Input Strip", STRIP, 0), (1, "OUTPUTS", "Output Bus", BUS, 16)] {
                if kind == 1 {
                    separator(bindings)?;
                }
                header(bindings, title)?;
                let bound = if kind == 0 { &self.settings.bound_strips } else { &self.settings.bound_buses };
                for i in 0..8 {
                    let at = offset + i * 2;
                    let label = logic::binding_label(&format!("{fallback} {i}"), &values[at], &values[at + 1]);
                    item(bindings, base + i, &label, bound.contains(&(i as u8)))?;
                }
            }
            submenu(menu, bindings, "Bind Windows Volume To...")?;

            let restarts = CreatePopupMenu()?;
            for (id, text) in [(1, "Audio Devices Change"), (2, "Any Device Change"), (3, "Resume From Standby"), (4, "App Launch")] {
                toggle(self, restarts, id, text)?;
            }
            submenu(menu, restarts, "Restart Audio Engine On...")?;

            let settings = CreatePopupMenu()?;
            header(settings, "SETTINGS")?;
            toggle(self, settings, START_WITH_WINDOWS, "Automatically Start With Windows")?;
            toggle(self, settings, 6, "Limit Max Gain To 0dB")?;
            toggle(self, settings, 7, "Use Linear Volume Scaling")?;
            toggle(self, settings, 8, "Sync Mute")?;
            separator(settings)?;
            header(settings, "PATCHES AND WORKAROUNDS")?;
            toggle(self, settings, REMEMBER_VOLUME, "Restore Volume At Launch")?;
            toggle(self, settings, 10, "Prevent 100% Volume Spikes")?;
            toggle(self, settings, CRACKLE_FIX, "Apply Crackle Fix (USB Interfaces)")?;
            submenu(menu, settings, "Settings")?;
            separator(menu)?;

            let voicemeeter = CreatePopupMenu()?;
            item(voicemeeter, SHOW_VOICEMEETER, "Show Voicemeeter", false)?;
            item(voicemeeter, RESTART_VOICEMEETER, "Restart Voicemeeter", false)?;
            item(voicemeeter, RESTART_ENGINE, "Restart Audio Engine", false)?;
            submenu(menu, voicemeeter, "VOICEMEETER")?;

            let support = CreatePopupMenu()?;
            item(support, OPEN_APP_FOLDER, "Open Application Folder", false)?;
            item(support, OPEN_LOGS_FOLDER, "Open Logs Folder", false)?;
            submenu(menu, support, "SUPPORT")?;
            separator(menu)?;
            item(menu, EXIT, "Exit", false)?;
            Ok(menu)
        }
    }

    fn command(&mut self, id: usize) {
        if let Some(field) = self.toggle_field(id) {
            *field = !*field;
            let on = *field;
            match id {
                START_WITH_WINDOWS => {
                    self.set_autostart(on);
                }
                REMEMBER_VOLUME if on => {
                    if let Some((volume, _)) = self.audio.read() {
                        self.settings.initial_volume = Some(volume);
                    }
                }
                CRACKLE_FIX if on => self.apply_crackle_fix(),
                CRACKLE_FIX => {
                    if let Err(e) = win::tune_audiodg(32, None) {
                        log(&format!("audiodg reset failed (needs administrator): {e}"));
                    }
                }
                _ => {}
            }
            self.save();
            return;
        }
        match id {
            SHOW_VOICEMEETER => show_voicemeeter(),
            RESTART_VOICEMEETER => match win::kill_voicemeeter() {
                Some(path) => launch(&path),
                None => show_voicemeeter(),
            },
            RESTART_ENGINE => self.restart_engine("User Input"),
            OPEN_APP_FOLDER => {
                if let Some(dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
                    explore(dir);
                }
            }
            OPEN_LOGS_FOLDER => explore(&data_dir().join("logs")),
            _ => {
                let (bound, base) = if id >= BUS { (&mut self.settings.bound_buses, BUS) } else { (&mut self.settings.bound_strips, STRIP) };
                if let Some(i) = id.checked_sub(base).filter(|&i| i < 8) {
                    if !bound.remove(&(i as u8)) {
                        bound.insert(i as u8);
                    }
                    self.save();
                }
            }
        }
    }
}

fn launch(program: &Path) {
    if let Err(e) = Command::new(program).spawn() {
        log(&format!("Could not start {}: {e}", program.display()));
    }
}

fn explore(dir: &Path) {
    let _ = Command::new("explorer.exe").arg(dir).spawn();
}

fn show_voicemeeter() {
    let folder = PathBuf::from(std::env::var_os("ProgramFiles(x86)").unwrap_or_default()).join(r"VB\Voicemeeter");
    let found = ["voicemeeter8.exe", "voicemeeterpro.exe", "voicemeeter.exe"].map(|exe| folder.join(exe)).into_iter().find(|p| p.is_file());
    match found {
        Some(path) => launch(&path),
        None => log("Voicemeeter executable not found."),
    }
}

/// Runs `f` on the app unless it is already busy or gone.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The menu runs its own message loop, so the app must not be borrowed while it is open.
fn show_menu(hwnd: HWND) {
    let Some(Ok(menu)) = with_app(App::build_menu) else { return };
    let id = unsafe {
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        let _ = SetForegroundWindow(hwnd); // lets a click elsewhere close the menu
        let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None).0 as usize;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)); // documented tray-menu quirk
        let _ = DestroyMenu(menu);
        id
    };
    match id {
        0 => {}
        EXIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        id => {
            with_app(|app| app.command(id));
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_TRAY => match lparam.0 as u32 {
            WM_RBUTTONUP => show_menu(hwnd),
            WM_LBUTTONDBLCLK => {
                with_app(|app| app.restart_engine("User Input"));
            }
            _ => {}
        },
        win::WM_VOLUME => {
            with_app(App::sync_volume);
        }
        win::WM_DEFAULT_DEVICE => {
            with_app(|app| {
                app.audio.rebind();
                app.sync_volume();
            });
        }
        WM_DEVICECHANGE => {
            // DBT_DEVNODES_CHANGED / ARRIVAL / REMOVECOMPLETE. Windows sends bursts of these;
            // restarting the timer counts once after they stop.
            if matches!(wparam.0, 0x0007 | 0x8000 | 0x8004) {
                unsafe { SetTimer(Some(hwnd), TIMER_DEVICES, DEVICE_SETTLE_MS, None) };
            }
        }
        WM_POWERBROADCAST => {
            if wparam.0 as u32 == PBT_APMRESUMEAUTOMATIC {
                with_app(|app| {
                    log("System resume detected.");
                    if app.settings.restart_audio_engine_on_resume {
                        unsafe { SetTimer(Some(hwnd), TIMER_RESUME, 1000, None) };
                    }
                });
            }
        }
        WM_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), wparam.0) };
            with_app(|app| match wparam.0 {
                TIMER_DEVICES => {
                    app.audio.rebind(); // also recovers after the audio service restarts
                    app.sync_volume();
                    app.check_devices(true);
                }
                TIMER_RESUME => {
                    app.restart_engine("Resume From Standby");
                    if app.settings.apply_crackle_fix {
                        unsafe { SetTimer(Some(hwnd), TIMER_RESUME_TWEAK, 3000, None) };
                    }
                }
                TIMER_RESUME_TWEAK => app.apply_crackle_fix(),
                _ => {}
            });
        }
        WM_DESTROY => {
            if let Some(app) = APP.with(|cell| cell.borrow_mut().take()) {
                let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &app.tray_data()) };
                log("VVC exiting.");
            }
            unsafe { PostQuitMessage(0) };
        }
        _ if Some(&message) == TASKBAR_CREATED.get() => {
            with_app(|app| app.add_tray_icon());
        }
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    LRESULT(0)
}

fn run() -> windows::core::Result<()> {
    unsafe {
        // A test copy (VVC_DATA_DIR set) may run beside the installed one.
        let test = std::env::var_os("VVC_DATA_DIR").is_some();
        let mutex = if test { w!("Global\\VVC.Tray.Test") } else { w!("Global\\VVC.Tray") };
        CreateMutexW(None, true, mutex)?; // held until the process exits
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }

        rotate_log();
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;

        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: w!("VVC.Window"), ..Default::default() };
        RegisterClassW(&class);
        TASKBAR_CREATED.get_or_init(|| RegisterWindowMessageW(w!("TaskbarCreated")));
        // Hidden but top-level: message-only windows receive no device or power broadcasts.
        let hwnd = CreateWindowExW(
            Default::default(), class.lpszClassName, w!("VVC"), WS_OVERLAPPED,
            0, 0, 0, 0, None, None, Some(instance), None,
        )?;

        let (width, height) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        let icon = LoadImageW(Some(instance), PCWSTR(1 as _), IMAGE_ICON, width, height, LR_DEFAULTCOLOR)?;

        let mut app = App {
            hwnd,
            icon: HICON(icon.0),
            settings: load_settings(),
            audio: Audio::new(hwnd)?,
            voicemeeter: Voicemeeter::default(),
            last_seen: None,
            last_volume: None,
            last_volume_time: Instant::now(),
            audio_devices: None,
            any_devices: None,
        };
        let _ = fs::create_dir_all(data_dir());
        app.add_tray_icon();
        log("VVC started.");

        if app.settings.start_with_windows && !app.set_autostart(true) {
            app.settings.start_with_windows = false;
            app.save();
        }
        if app.settings.apply_crackle_fix {
            app.apply_crackle_fix();
        }
        if app.settings.remember_volume {
            if let Some(volume) = app.settings.initial_volume {
                app.audio.set_volume(volume);
                log(&format!("Set initial volume to {volume}%."));
            }
        }
        app.sync_volume();
        app.check_devices(false);
        if app.settings.restart_audio_engine_on_app_launch {
            app.restart_engine("App Launch");
        }
        APP.with(|cell| *cell.borrow_mut() = Some(app));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn fatal(message: &str) {
    append("fatal-startup.log", message);
    let text = wide(&format!("VVC failed.\n\n{message}\n\nSee: {}", data_dir().join("logs").display()));
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("VVC Error"), MB_OK | MB_ICONERROR) };
}

fn mode() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let name = exe.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    if std::env::args().any(|a| a == "/uninstall") {
        setup::run_uninstall()
    } else if name.contains("setup") {
        setup::run_install()
    } else {
        Ok(run()?)
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| fatal(&info.to_string())));
    if let Err(e) = mode() {
        fatal(&e.to_string());
    }
}
