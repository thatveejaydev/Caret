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
| Saved scripts | `Ctrl+Shift+R`, the `⌄` menu, or search them in the command palette |
| Control from scripts | `caret.exe --toggle`, `--hide`, `--new`, `--settings`, `--scripts`, `--updates`, `--run "Collection/Script"` |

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

## Scripts

Save the commands you keep retyping, grouped into collections (usually one per project). Open the Scripts tab with `Ctrl+Shift+R`.

- A **collection** has a name and, optionally, a folder and a shell. Its scripts run in that folder with that shell.
- A **script** has a name, a command, and an optional description. It can set its own folder and shell. A command can have several lines: with folder tracking on, each line is sent when the shell is back at its prompt; otherwise all lines are sent at once.
- **Click** (or `Enter`) runs a script in a new tab named after it. **Shift+click** (`Shift+Enter`) runs it in the active pane, changing to the script's folder first; if that pane is busy, the script runs in a new tab instead. **Ctrl+click** (`Ctrl+Enter`) types the command without running it.
- In the palette (`Ctrl+Shift+P`), type part of a script's name or description and run it with `Enter` (`Shift+Enter` for the active pane). Collections whose folder matches the current tab are listed first.
- The **▶ button left of the tabs** lists the scripts for the focused pane's folder: those whose folder (or their collection's) is that folder or contains it, closest first. It is dimmed when there are none, or when the shell doesn't report its folder (folder tracking; not WSL).
- Drag rows to reorder scripts (also into another collection) or collections.
- Keyboard in the Scripts tab: arrows to move, `←`/`→` to fold, `F2` to edit, `Del` to delete, `Alt+↑/↓` to reorder, `Ctrl+N` for a new script.
- **Save command as script…** in a tab's right-click menu or the palette starts a new script from the selected text, or from the last command typed in that tab.
- The bubble's right-click menu has a **Run script** submenu, and `caret.exe --run "Collection/Script"` (or just `--run "Script"`) runs one from outside Caret.

Scripts are stored in `%APPDATA%\dev.caret.terminal\scripts.json`. Changes to the file show up right away:

```json
{
  "collections": [
    {
      "name": "Caret",
      "cwd": "~\\Desktop\\Terminal",
      "profile": "pwsh",
      "scripts": [
        { "name": "dev", "command": "npm run dev", "description": "Run the app with the dev config" }
      ]
    }
  ]
}
```

## Build

Requirements: Rust (MSVC toolchain), VS Build Tools with C++, Node 20+ (only for the Tauri CLI that makes the installer).

```powershell
npm install
$env:TAURI_SIGNING_PRIVATE_KEY = "$HOME\.tauri\caret.key"; $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ""
npx tauri build          # installer + .sig: src-tauri\target\release\bundle\nsis\Caret_0.0.4_x64-setup.exe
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
