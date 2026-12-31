# VVC v3

Keeps Voicemeeter gain in step with the Windows master volume. A tray app in one standalone `.exe`: no .NET, no PowerShell, no installer.

## Use

1. Quit any running VVC (tray icon, **Exit**).
2. Put `VVC.exe` wherever you want it to live, then run it.
3. Right-click the tray icon to bind strips and buses. Double-click restarts the audio engine.

"Automatically Start With Windows" points at the exe you ran, so run it again after moving it.
Settings and logs stay in `%LOCALAPPDATA%\VVC`, shared with v2.

The crackle fix changes `audiodg.exe`, which needs VVC to run as administrator.

## Build

    cargo test
    cargo build --release    # target\release\VVC.exe

Set `VVC_DATA_DIR` to run a test copy with its own settings beside the installed one.

## Differences from v2

- Volume changes arrive as Windows events; `PollingRateMs` is no longer used.
- Devices are counted natively, once, after a burst of device events settles (1 s).
- Strip and bus names are read when the menu opens, not every 5 seconds.

## Install and uninstall

    sh package.sh            # dist\VVC.exe and dist\VVC-Setup.exe

Run `VVC-Setup.exe`. It removes VVC 2 if present, installs to `%LOCALAPPDATA%\Programs\VVC`,
adds Start menu and desktop shortcuts, and starts VVC. Uninstall from **Settings, Apps**.
Settings and logs are kept either way.
