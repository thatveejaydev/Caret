# Perch

A floating terminal bubble for Windows. Click the bubble (bottom-right) to open a panel with terminal tabs. Fully native (Win32 + Direct2D, no webview): about 2 MB idle, about 8 MB with the panel open (plus the shells themselves).

## Use

| Action | How |
|---|---|
| Open / hide panel | Click the bubble, `Alt+``, tray icon, or the `–` button |
| New terminal (default shell) | `+` or `Ctrl+Shift+T` |
| Pick a shell / settings | `⌄` next to `+` |
| Close tab | `×`, middle-click, or `Ctrl+Shift+W` |
| Switch tabs | `Ctrl+Tab` / `Ctrl+Shift+Tab` |
| Copy / paste | Select + `Ctrl+C` (or right-click), `Ctrl+V` (or right-click with no selection); double-click selects a word |
| Scroll back | Mouse wheel, `Shift+PgUp` / `Shift+PgDn` |
| Open a link | `Ctrl`+click a URL |
| Move the bubble | Drag it |
| Bubble menu | Right-click the bubble |
| Control from scripts | `perch.exe --toggle`, `--hide`, `--new`, `--settings` |

Shells are detected automatically: PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2 (UCRT64/MINGW64/MSYS) and WSL distros.

## Settings

`%APPDATA%\dev.perch.terminal\settings.json` (also editable from the Settings tab). Notable keys:

- `graceSeconds` (default 60): how long the hidden panel window is kept before it is destroyed (reopening is instant either way).
- `scrollback` (default 3000): lines kept per terminal. A full 3000-line buffer at ~100 columns costs about 9 MB.
- `msys2Roots`: extra MSYS2 install folders, e.g. `["D:\\tools\\msys64"]`.
- `customProfiles`: extra shells, e.g.
  ```json
  [{ "name": "Python", "command": "C:\\Python312\\python.exe", "args": [], "env": {}, "cwd": null }]
  ```

Profile changes are picked up after restarting Perch (tray → Quit).

## Build

Requirements: Rust (MSVC toolchain), VS Build Tools with C++, Node 20+ (only for the Tauri CLI that makes the installer).

```powershell
npm install
npx tauri build          # installer: src-tauri\target\release\bundle\nsis\Perch_0.2.0_x64-setup.exe
cd src-tauri; cargo run  # development
```

Self-test (PTY round trip per shell + panel open/destroy cycles, log in the settings folder as `selftest.log`):

```powershell
$env:PERCH_SELFTEST=10; .\src-tauri\target\release\perch.exe
```

## How it stays light

- Tauri is only the shell (tray, global hotkey, single instance, autostart, installer); it never creates a webview.
- The bubble and the panel are native Win32 windows. The panel is drawn with Direct2D in software mode (no GPU driver loaded) and DirectWrite.
- Rust owns the shells (ConPTY) and keeps a screen model per session (`vt100`); the panel renders straight from it, so terminals keep running while the panel is hidden or destroyed.
- Repaints happen only when output arrives (coalesced); nothing runs at idle. The cursor blink timer runs only while the panel has focus.
- `PERCH_D2D_HW=1` switches to GPU rendering (faster for huge output, but loads the graphics driver: more memory).
