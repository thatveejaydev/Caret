# Caret

A floating terminal bubble for Windows. Click the bubble (bottom-right) to open a panel with terminal tabs. Fully native (Win32 + Direct2D, no webview): about 2 MB idle, about 8 MB with the panel open (plus the shells themselves).

## Use

| Action | How |
|---|---|
| Open / hide panel | Click the bubble, `Alt+``, tray icon, or the `–` button |
| New terminal (default shell) | `+` or `Ctrl+Shift+T` |
| Pick a shell / settings | `⌄` next to `+` |
| Close tab / pane | `×`, middle-click, or `Ctrl+Shift+W` (closes the focused pane first) |
| Command palette | `Ctrl+Shift+P` |
| Split pane | `Alt+Shift+=` (right), `Alt+Shift+-` (down), `Alt+Shift+D` (auto); drag the divider to resize |
| Move between panes | `Alt`+arrow keys, or click a pane |
| Jump between prompts | `Ctrl+↑` / `Ctrl+↓` (red gutter marks are failed commands) |
| Paste a file path | Drop files onto the terminal |
| Switch tabs | `Ctrl+Tab` / `Ctrl+Shift+Tab` |
| Copy / paste | Select + `Ctrl+C` (or right-click), `Ctrl+V` (or right-click with no selection); double-click selects a word |
| Scroll back | Mouse wheel, `Shift+PgUp` / `Shift+PgDn` |
| Open a link | `Ctrl`+click a URL |
| Move the bubble | Drag it |
| Bubble menu | Right-click the bubble |
| Control from scripts | `caret.exe --toggle`, `--hide`, `--new`, `--settings`, `--updates` |

Shells are detected automatically: PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2 (UCRT64/MINGW64/MSYS) and WSL distros.

## Settings

`%APPDATA%\dev.caret.terminal\settings.json` (also editable from the Settings tab). Notable keys:

- `graceSeconds` (default 60): how long the hidden panel window is kept before it is destroyed (reopening is instant either way).
- `scrollback` (default 3000): lines kept per terminal. A full 3000-line buffer at ~100 columns costs about 9 MB.
- `autoCheckUpdates` (default true): check for a new version shortly after startup and then daily.
- `msys2Roots`: extra MSYS2 install folders, e.g. `["D:\\tools\\msys64"]`.
- `customProfiles`: extra shells, e.g.
  ```json
  [{ "name": "Python", "command": "C:\\Python312\\python.exe", "args": [], "env": {}, "cwd": null }]
  ```

Profile changes are picked up after restarting Caret (tray → Quit).

## Build

Requirements: Rust (MSVC toolchain), VS Build Tools with C++, Node 20+ (only for the Tauri CLI that makes the installer).

```powershell
npm install
$env:TAURI_SIGNING_PRIVATE_KEY = "$HOME\.tauri\caret.key"; $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""
npx tauri build          # installer + .sig: src-tauri\target\release\bundle\nsis\Caret_0.0.3_x64-setup.exe
npm run dev             # development: runs as "Caret Dev" beside an installed Caret
```

`npm run dev` merges `src-tauri/tauri.dev.conf.json` (own identifier, so its own single-instance lock and settings in `%APPDATA%\dev.caret.terminal.dev`). Plain `cargo run` uses the release identifier and just hands off to an installed Caret if one is running. Debug builds never auto-check for updates or run the installer unless `CARET_UPDATE_URL` is set.

`tauri build` signs the installer for the updater, so it needs the private key (`~\.tauri\caret.key`). Back that file up: without it, installed copies can never be updated again.

## Releases and updates

Caret updates itself from GitHub Releases (`thatveejaydev/caret`): Settings → Updates, the tray's "Check for updates…", or the bubble menu. The installer and `latest.json` are signed; the public key is in `tauri.conf.json`.

To publish a version:

1. Bump `version` in `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml` and `package.json`.
2. Add a `## vX.Y.Z` section to `CHANGELOG.md`; it becomes the release notes shown in the app.
3. Commit, then `git tag vX.Y.Z; git push --follow-tags`. The `Release` workflow builds, signs and publishes the release with `latest.json`.

One-time setup: add the contents of `~\.tauri\caret.key` as the repository secret `TAURI_SIGNING_PRIVATE_KEY`.

To try an update before publishing, point a build at a local `latest.json` with `CARET_UPDATE_URL=http://localhost:8000/latest.json`.

Self-test (PTY round trip per shell + panel open/destroy cycles, log in the settings folder as `selftest.log`):

```powershell
$env:CARET_SELFTEST=10; .\src-tauri\target\release\caret.exe
```

## How it stays light

- Tauri is only the shell (tray, global hotkey, single instance, autostart, installer); it never creates a webview.
- The bubble and the panel are native Win32 windows. The panel is drawn with Direct2D in software mode (no GPU driver loaded) and DirectWrite.
- Rust owns the shells (ConPTY) and keeps a screen model per session (`vt100`); the panel renders straight from it, so terminals keep running while the panel is hidden or destroyed.
- Repaints happen only when output arrives (coalesced); nothing runs at idle. The cursor blink timer runs only while the panel has focus.
- `CARET_D2D_HW=1` switches to GPU rendering (faster for huge output, but loads the graphics driver: more memory).
