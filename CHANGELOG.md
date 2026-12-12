# Changelog

Each `## vX.Y.Z` section becomes the release notes shown in Caret's update screen.

## Unreleased

- Split panes: split right/down/auto (Alt+Shift+= / - / D), move with Alt+arrows, drag dividers to resize; layouts are saved with your tabs.
- Command palette (Ctrl+Shift+P) for every action, shell, tab, theme and toggle.
- Notifications when a long command finishes while you're away (configurable threshold), plus the bubble dot.
- Prompt marks: jump between commands with Ctrl+Up/Down; failed commands get a red gutter mark, and hovering one shows how long it took.
- The bubble hides while a fullscreen app is in front.
- Tab menu: close other tabs, close tabs to the right, copy folder path.
- Drop files onto the terminal to paste their paths, quoted for the shell.
- Theme and default-shell pickers follow the app theme; cut-off tab titles show a tooltip.

## v0.0.2

- Tabs: right-click menu (rename, duplicate, color, reopen, close), drag to reorder, double-click to rename, real shell icons, and activity/bell dots on background tabs.
- Find in scrollback (Ctrl+Shift+F), zoom (Ctrl+=/-/0, Ctrl+scroll), clear scrollback (Ctrl+Shift+K), reopen closed tab (Ctrl+Shift+Z) and Ctrl+1-9 / Ctrl+PgUp/PgDn tab switching.
- Tabs come back after a restart, and new or duplicated tabs open in the current folder.
- Asks before closing a tab that is still running something and before pasting multiple lines; Ctrl+click opens file paths.
- Text fields support selecting with the mouse and Ctrl+A/C/X/V.
- Settings apply immediately, with themes, opacity, edge snapping, per-monitor panel size and an editor for custom shells.
- Fixed a white flash when opening the panel.

## v0.0.1

- First release: a floating terminal bubble with a tabbed native panel (Win32 + Direct2D, about 8 MB with a shell open).
- Shells detected automatically: PowerShell 7, Windows PowerShell, cmd, Git Bash, MSYS2 and WSL.
- In-app updates: check for updates, read the release notes and update from Settings, the tray or the bubble menu.
