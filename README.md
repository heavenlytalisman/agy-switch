# agy-switch

<p align="center">
  <img src="assets/icon.png" width="96" alt="agy-switch" />
</p>

<p align="center">
  <strong>Windows profile launcher for Google Antigravity</strong><br />
  Built with Rust & <code>eframe</code> · Native GUI with per-profile login switching
</p>

<p align="center">
  <a href="https://github.com/heavenlytalisman/agy-switch/releases/latest"><img alt="Download Latest" src="https://img.shields.io/github/v/release/heavenlytalisman/agy-switch?label=Download&color=171513" /></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-171513.svg" /></a>
  <img alt="Platform" src="https://img.shields.io/badge/Platform-Windows%20x64-171513.svg" />
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2021-171513.svg" />
</p>

---

## Overview

agy-switch is a lightweight native Windows GUI for discovering, organizing, and switching between multiple Antigravity profiles. It does not modify Antigravity itself — it launches your installed `Antigravity.exe` with `--user-data-dir` and snapshots/restores the shared Windows Credential Manager login around each session.

## What agy-switch adds

Antigravity stores its login in a single shared Windows Credential Manager entry (`gemini:antigravity-unified`), so running multiple profiles without coordination causes accounts to overwrite each other. agy-switch solves this with:

- **Profile discovery**: lists `Antigravity` and `Antigravity<N>` profiles under `%APPDATA%` along with each profile's Google account and saved login status (ignoring unrelated directories like `Antigravity IDE`)
- **Per-profile login switching**: restores a profile's saved credential snapshot before launch and saves the live credential back when Antigravity exits
- **One-click profile switching**: click **Switch** on another profile while Antigravity is running to gracefully close the active session, auto-save its login, and launch the target profile
- **Single-instance guard**: prevents running duplicate `agy-switch` windows (focusing the existing window instead) and prevents concurrent Antigravity instances from overwriting each other's login
- **Graceful close**: **Close all** sends `WM_CLOSE` to visible Antigravity windows for an orderly exit instead of force-killing
- **Crash & restart resilience**: tracks the active profile on disk so its login is still snapshotted on the next launcher startup if the launcher was closed while Antigravity was running
- **Manage mode**: create new profiles (`Antigravity<N+1>`), assign custom display labels without moving data directories, and delete profiles with inline confirmation
- **GUI-only release build**: single native binary with no console window and a per-user Inno Setup installer

## About

agy-switch is an independent community project — not affiliated with or endorsed by Google. It wraps the installed Antigravity desktop app with multi-profile launching and credential switching; all app functionality is provided by Antigravity itself.

## Install

### One-line installer (PowerShell)

```powershell
irm https://raw.githubusercontent.com/heavenlytalisman/agy-switch/main/install.ps1 | iex
```

Downloads the latest `agy-switch-Setup.exe` from [GitHub Releases](https://github.com/heavenlytalisman/agy-switch/releases/latest) and installs per-user to `%LOCALAPPDATA%\Programs\agy-switch` without requiring administrator privileges.

### Manual installer

Download **[`agy-switch-Setup.exe`](https://github.com/heavenlytalisman/agy-switch/releases/latest)** and run it (optional desktop shortcut and clean uninstaller).

### Build from source

```powershell
cargo build --release
```

The binary is written to `target\release\agy-switch.exe`.

### Build the installer

Requires [Inno Setup](https://jrsoftware.org/isinfo.php) (`ISCC.exe`):

```powershell
cargo build --release
ISCC.exe installer\agy-switch.iss
```

The installer is written to `dist\agy-switch-Setup.exe`.

## Requirements

- Windows (x64)
- Antigravity installed at `%LOCALAPPDATA%\Programs\Antigravity\Antigravity.exe`
- Rust toolchain (only to build from source)
- Inno Setup (only to build the installer)

## How it works

1. Scans `%APPDATA%` for `Antigravity` and `Antigravity<N>` folders, reading `app_storage.json` for each account and `%LOCALAPPDATA%\AntigravityLauncher\labels.txt` for custom labels
2. On **Open**, checks that no `Antigravity.exe` process is running, restores the profile's saved Windows Credential Manager entry (`antigravity-launcher:<profile>`) into `gemini:antigravity`, and spawns `Antigravity.exe --user-data-dir=<profile_dir>`
3. Polls once per second while Antigravity is running and records the active profile in `active.txt`
4. When Antigravity closes (or on the next launcher launch if the launcher exited first), snapshots the live `gemini:antigravity` credential back to `antigravity-launcher:<profile>`
5. **Close all** enumerates visible `Antigravity.exe` windows and posts `WM_CLOSE` so Antigravity exits cleanly

## Data & security

- Profile data stays in `%APPDATA%\Antigravity*` — untouched unless you explicitly delete a profile
- Launcher state (custom labels and active session marker) is stored in `%LOCALAPPDATA%\AntigravityLauncher\`
- Per-profile credential snapshots are stored in Windows Credential Manager (`antigravity-launcher:<profile>`, encrypted by Windows DPAPI) — raw tokens are not written to plaintext files on disk, and legacy `.cred` files are migrated and deleted automatically
- The launcher makes no network requests and never intercepts or proxies Antigravity traffic

## Platform support

| Platform | Status |
|---|---|
| Windows (x64) | Supported (Inno Setup installer, standalone `.exe`) |
| Linux / macOS | Not supported (uses Win32 APIs and Windows Credential Manager) |

## Development

```powershell
cargo run
cargo test
```

Live integration tests that touch `%APPDATA%`, Windows Credential Manager, or a running Antigravity window are marked `#[ignore]` and can be run explicitly with `cargo test -- --ignored`.

## License

MIT — Google Antigravity is the property of its respective owners.
