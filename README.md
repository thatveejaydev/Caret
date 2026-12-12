# Perch

A floating terminal bubble for Windows. Click the bubble (bottom-right) to open a panel with terminal tabs; hide it and, after a grace period, the webview is destroyed so the app idles at a few MB.

## Use

| Action | How |
|---|---|
| Open / hide panel | Click the bubble, `Alt+``, tray icon, or the `–` button |
| New terminal (default shell) | `+` or `Ctrl+Shift+T` |
| Pick a shell / settings | `⌄` next to `+` |
| Close tab | `×`, middle-click, or `Ctrl+Shift+W` |
| Switch tabs | `Ctrl+Tab` / `Ctrl+Shift+Tab` |
| Copy / paste | Select + `Ctrl+C` (or right-click), `Ctrl+V` (or right-click with no selection) |
| Move the bubble | Drag it |
| Bubble menu | Right-click the bubble |
| Control from scripts | `perch.exe --toggle`, `--hide`, `--new`, `--settings` |

Shells are detected automatically: PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2 (UCRT64/MINGW64/MSYS) and WSL distros.

## Settings

`%APPDATA%\dev.perch.terminal\settings.json` (also editable from the Settings tab). Notable keys:

- `graceSeconds` (default 120): how long the hidden panel stays in memory before its webview is destroyed.
- `keepPanelWhileSessions`: never destroy the panel while terminals run (fallback if screen restore misbehaves).
- `msys2Roots`: extra MSYS2 install folders, e.g. `["D:\\tools\\msys64"]`.
- `customProfiles`: extra shells, e.g.
  ```json
  [{ "name": "Python", "command": "C:\\Python312\\python.exe", "args": [], "env": {}, "cwd": null }]
  ```

Profile changes are picked up after restarting Perch (tray → Quit).

## Build

Requirements: Rust (MSVC toolchain), Node 20+, VS Build Tools with C++.

```powershell
npm install
npx tauri build          # installer: src-tauri\target\release\bundle\nsis\Perch_0.1.0_x64-setup.exe
npx tauri dev            # development
```

Self-test (PTY round trip + panel create/destroy cycles, log in the settings folder as `selftest.log`):

```powershell
$env:PERCH_SELFTEST=10; .\src-tauri\target\release\perch.exe
```

## How it stays light

- The bubble is a native Win32 layered window, no webview.
- The panel webview is created on open and destroyed after `graceSeconds` hidden; all WebView2 processes exit.
- Rust owns the shells (ConPTY) and keeps a screen model per session (`vt100`), so terminals keep running and their screen (including full-screen apps like vim/less) is restored when the panel reopens.
- No polling at idle.
