//! The exe is its own installer: named *setup*.exe it installs, with /uninstall it removes.
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::win::{self, wide};
use windows::core::{w, Interface, GUID, PCWSTR};
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Where things go. A struct so the test can point all of it at a sandbox.
pub struct Places {
    pub app_dir: PathBuf,
    pub v2_dir: PathBuf,
    pub programs: PathBuf,
    pub desktop: PathBuf,
    /// Registry root under HKCU, normally "Software".
    pub registry: String,
}

impl Places {
    fn real() -> windows::core::Result<Self> {
        let folder = |id: &GUID| unsafe {
            let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
            let path = PathBuf::from(String::from_utf16_lossy(raw.as_wide()));
            CoTaskMemFree(Some(raw.0 as _));
            Ok::<_, windows::core::Error>(path)
        };
        Ok(Self {
            app_dir: folder(&FOLDERID_LocalAppData)?.join(r"Programs\VVC"),
            v2_dir: folder(&FOLDERID_RoamingAppData)?.join("VVC"),
            programs: folder(&FOLDERID_Programs)?,
            desktop: folder(&FOLDERID_Desktop)?,
            registry: "Software".into(),
        })
    }

    fn exe(&self) -> PathBuf {
        self.app_dir.join("VVC.exe")
    }

    fn shortcuts(&self) -> [PathBuf; 2] {
        [self.programs.join("VVC.lnk"), self.desktop.join("VVC.lnk")]
    }

    fn key(&self, tail: &str) -> String {
        format!(r"{}\Microsoft\Windows\CurrentVersion\{tail}", self.registry)
    }
}

/// Removes v2 if it is there. Settings in %LOCALAPPDATA%\VVC belong to both and are kept.
fn remove_v2(places: &Places) -> std::io::Result<()> {
    if !places.v2_dir.join("VVC.dll").is_file() {
        return Ok(()); // not a v2 install, so never delete the folder
    }
    fs::remove_dir_all(&places.v2_dir)?;
    let menu = places.programs.join("VVC");
    if menu.is_dir() {
        fs::remove_dir_all(menu)?;
    }
    Ok(())
}

fn shortcut(at: &Path, target: &Path) -> windows::core::Result<()> {
    let wide_path = |p: &Path| wide(&p.to_string_lossy());
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(wide_path(target).as_ptr()))?;
        link.cast::<IPersistFile>()?.Save(PCWSTR(wide_path(at).as_ptr()), true)
    }
}

/// COM must already be initialised on this thread.
pub fn install(places: &Places, source_exe: &Path) -> Result<(), Box<dyn std::error::Error>> {
    remove_v2(places)?;
    let exe = places.exe();
    for dir in [&places.app_dir, &places.programs, &places.desktop] {
        fs::create_dir_all(dir)?;
    }
    fs::copy(source_exe, &exe)?;
    for link in places.shortcuts() {
        shortcut(&link, &exe)?;
    }
    // The app writes its own startup entry on launch, if that setting is on.
    win::reg_delete_value(&places.key("Run"), "VVC")?;

    let entry = places.key(r"Uninstall\VVC");
    win::reg_delete_tree(&entry); // v2 used the same key
    let quoted = format!("\"{}\"", exe.display());
    for (name, value) in [
        ("DisplayName", "VVC".to_string()),
        ("DisplayVersion", env!("CARGO_PKG_VERSION").to_string()),
        ("Publisher", "VVC".to_string()),
        ("InstallLocation", places.app_dir.display().to_string()),
        ("DisplayIcon", format!("{},0", exe.display())),
        ("UninstallString", format!("{quoted} /uninstall")),
    ] {
        win::reg_set(&entry, name, &value)?;
    }
    Ok(())
}

/// Returns the files that could not be deleted because they are running.
pub fn uninstall(places: &Places) -> Vec<PathBuf> {
    for link in places.shortcuts() {
        let _ = fs::remove_file(link);
    }
    let _ = win::reg_delete_value(&places.key("Run"), "VVC");
    win::reg_delete_tree(&places.key(r"Uninstall\VVC"));
    let exe = places.exe();
    let locked = fs::remove_file(&exe).is_err() && exe.exists();
    let _ = fs::remove_dir(&places.app_dir); // only if empty
    if locked {
        vec![exe]
    } else {
        Vec::new()
    }
}

fn ask(text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("VVC Setup"), flags) }
}

pub fn run_install() -> Result<(), Box<dyn std::error::Error>> {
    let question = "Install VVC 3?\n\nA running VVC will be closed and VVC 2 removed. Your settings and bindings are kept.";
    if ask(question, MB_OKCANCEL | MB_ICONQUESTION) != IDOK {
        return Ok(());
    }
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let places = Places::real()?;
    win::close_other_copies();
    install(&places, &std::env::current_exe()?)?;
    Command::new(places.exe()).spawn()?;
    ask("VVC 3 is installed and running in the tray.", MB_OK | MB_ICONINFORMATION);
    Ok(())
}

pub fn run_uninstall() -> Result<(), Box<dyn std::error::Error>> {
    if ask("Uninstall VVC?\n\nYour settings and bindings are kept.", MB_OKCANCEL | MB_ICONQUESTION) != IDOK {
        return Ok(());
    }
    let places = Places::real()?;
    win::close_other_copies();
    let locked = uninstall(&places);
    ask("VVC has been uninstalled.", MB_OK | MB_ICONINFORMATION);
    if let Some(exe) = locked.first() {
        delete_later(exe, &places.app_dir)?;
    }
    Ok(())
}

/// A running exe cannot delete itself: cmd does it a couple of seconds after we exit.
fn delete_later(file: &Path, dir: &Path) -> std::io::Result<()> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("cmd.exe")
        .raw_arg(format!("/c ping -n 3 127.0.0.1 >nul & del \"{}\" & rmdir \"{}\"", file.display(), dir.display()))
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win;
    use std::fs;

    #[test]
    fn delayed_delete_removes_file_and_folder() {
        let dir = std::env::temp_dir().join(format!("vvc delete test {}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("VVC.exe"), "x").unwrap();
        delete_later(&dir.join("VVC.exe"), &dir).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(5));
        assert!(!dir.exists(), "paths with spaces must work");
    }

    #[test]
    fn replaces_v2_then_uninstalls_cleanly() {
        unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).unwrap() };
        let root = std::env::temp_dir().join(format!("vvc-setup-test-{}", std::process::id()));
        let p = Places {
            app_dir: root.join("app"),
            v2_dir: root.join("v2"),
            programs: root.join("programs"),
            desktop: root.join("desktop"),
            registry: format!(r"Software\VVC-Test-{}", std::process::id()),
        };
        for dir in [&p.v2_dir.join("cs"), &p.programs.join("VVC"), &p.desktop] {
            fs::create_dir_all(dir).unwrap();
        }
        for file in [p.v2_dir.join("VVC.dll"), p.v2_dir.join("VVC.exe"), p.programs.join(r"VVC\VVC.lnk")] {
            fs::write(file, "v2").unwrap();
        }
        let run = format!(r"{}\Microsoft\Windows\CurrentVersion\Run", p.registry);
        let entry = format!(r"{}\Microsoft\Windows\CurrentVersion\Uninstall\VVC", p.registry);
        win::reg_set(&run, "VVC", "v2").unwrap();
        let source = root.join("VVC-Setup.exe");
        fs::write(&source, "v3").unwrap();

        install(&p, &source).unwrap();
        assert_eq!(fs::read_to_string(p.app_dir.join("VVC.exe")).unwrap(), "v3");
        assert!(!p.v2_dir.exists() && !p.programs.join("VVC").exists(), "v2 is gone");
        assert!(win::reg_get(&run, "VVC").is_none(), "v2 startup entry is gone");
        assert!(p.programs.join("VVC.lnk").is_file() && p.desktop.join("VVC.lnk").is_file());
        assert_eq!(win::reg_get(&entry, "DisplayVersion").as_deref(), Some("3.0.0"));
        assert!(win::reg_get(&entry, "UninstallString").unwrap().ends_with("VVC.exe\" /uninstall"));

        win::reg_set(&run, "VVC", "v3").unwrap();
        assert!(uninstall(&p).is_empty());
        assert!(!p.app_dir.exists() && !p.desktop.join("VVC.lnk").exists() && !p.programs.join("VVC.lnk").exists());
        assert!(win::reg_get(&entry, "DisplayVersion").is_none() && win::reg_get(&run, "VVC").is_none());

        // A folder that is not a v2 install is never deleted.
        fs::create_dir_all(&p.v2_dir).unwrap();
        fs::write(p.v2_dir.join("notes.txt"), "mine").unwrap();
        install(&p, &source).unwrap();
        assert!(p.v2_dir.join("notes.txt").is_file());

        uninstall(&p);
        win::reg_delete_tree(&p.registry);
        fs::remove_dir_all(root).unwrap();
    }
}
