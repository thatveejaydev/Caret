//! Settings persistence (settings.json).

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct CustomProfile {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Profile id used by the "+" button and new-terminal shortcuts.
    pub default_profile: Option<String>,
    pub font_family: String,
    pub font_size: u16,
    /// Global hotkey that toggles the panel, e.g. "Alt+`". Empty disables it.
    pub hotkey: String,
    /// Seconds the hidden panel window is kept before it is destroyed to free memory.
    pub grace_seconds: u64,
    /// Scrollback lines kept per terminal.
    pub scrollback: usize,
    /// Bubble diameter in logical pixels.
    pub bubble_size: u32,
    /// Panel size in logical pixels.
    pub panel_width: u32,
    pub panel_height: u32,
    /// Bubble position in physical screen pixels (top-left). None = bottom-right.
    pub bubble_pos: Option<(i32, i32)>,
    pub bubble_visible: bool,
    /// Check GitHub Releases for a new version at startup and daily.
    pub auto_check_updates: bool,
    /// Extra MSYS2 install roots to probe (e.g. "D:\\tools\\msys64").
    pub msys2_roots: Vec<String>,
    pub custom_profiles: Vec<CustomProfile>,
    /// Copy terminal text to the clipboard as soon as it is selected.
    pub copy_on_select: bool,
    /// Ask before pasting text that contains line breaks.
    pub warn_multiline_paste: bool,
    /// Reopen the previous session's tabs when Caret starts.
    pub restore_tabs: bool,
    /// New tabs start in the active tab's folder (when its shell reports one).
    pub new_tab_inherit_cwd: bool,
    /// Ask before closing a tab whose shell is still running a program.
    pub confirm_close_busy: bool,
    /// Add a prompt hook to PowerShell, cmd and bash so Caret knows their current folder.
    pub shell_integration: bool,
    /// Colour theme: dark | light | midnight | warm.
    pub theme: String,
    /// Panel opacity in percent (30-100).
    pub opacity: u8,
    /// Snap the panel to screen edges while it is dragged.
    pub snap_edges: bool,
    /// Panel size per monitor (logical pixels), keyed by monitor device name.
    pub panel_sizes: std::collections::BTreeMap<String, (u32, u32)>,
    /// Windows notification when a long command finishes out of sight.
    pub notify_on_finish: bool,
    /// Minimum run time (seconds) for that notification.
    pub notify_after_seconds: u64,
    /// Hide the bubble while a fullscreen app is in front.
    pub hide_bubble_fullscreen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_profile: None,
            font_family: "Cascadia Mono, Cascadia Code, Consolas, monospace".into(),
            font_size: 13,
            hotkey: "Alt+`".into(),
            grace_seconds: 60,
            scrollback: 3000,
            bubble_size: 52,
            panel_width: 760,
            panel_height: 480,
            bubble_pos: None,
            bubble_visible: true,
            auto_check_updates: true,
            msys2_roots: vec![],
            custom_profiles: vec![],
            copy_on_select: false,
            warn_multiline_paste: true,
            restore_tabs: true,
            new_tab_inherit_cwd: true,
            confirm_close_busy: true,
            shell_integration: true,
            theme: "dark".into(),
            opacity: 100,
            snap_edges: true,
            panel_sizes: Default::default(),
            notify_on_finish: true,
            notify_after_seconds: 10,
            hide_bubble_fullscreen: true,
        }
    }
}

pub struct Store {
    dir: PathBuf,
    pub settings: Mutex<Settings>,
}

impl Store {
    pub fn load(app: &AppHandle) -> Self {
        let dir = app
            .path()
            .app_config_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("caret"));
        let _ = std::fs::create_dir_all(&dir);
        let settings_path = dir.join("settings.json");
        let settings = match std::fs::read_to_string(&settings_path) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                eprintln!("settings.json is invalid ({e}); using defaults");
                Settings::default()
            }),
            Err(_) => {
                let s = Settings::default();
                let _ = std::fs::write(&settings_path, serde_json::to_string_pretty(&s).unwrap());
                s
            }
        };
        Self { dir, settings: Mutex::new(settings) }
    }

    pub fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    pub fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    pub fn save(&self, s: Settings) -> Result<(), String> {
        let json = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
        *self.settings.lock() = s;
        write_atomic(&self.settings_path(), json.as_bytes())
    }

    pub fn update(&self, f: impl FnOnce(&mut Settings)) {
        let mut s = self.get();
        f(&mut s);
        let _ = self.save(s);
    }
}

pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}
