//! Settings (settings.json) and UI state (ui-state.json) persistence.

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
    /// Seconds the hidden panel stays alive before its webview is destroyed.
    pub grace_seconds: u64,
    /// v1 fallback: never destroy the panel while terminal sessions exist.
    pub keep_panel_while_sessions: bool,
    /// Bubble diameter in logical pixels.
    pub bubble_size: u32,
    /// Panel size in logical pixels.
    pub panel_width: u32,
    pub panel_height: u32,
    /// Bubble position in physical screen pixels (top-left). None = bottom-right.
    pub bubble_pos: Option<(i32, i32)>,
    pub bubble_visible: bool,
    /// Extra MSYS2 install roots to probe (e.g. "D:\\tools\\msys64").
    pub msys2_roots: Vec<String>,
    pub custom_profiles: Vec<CustomProfile>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_profile: None,
            font_family: "Cascadia Mono, Cascadia Code, Consolas, monospace".into(),
            font_size: 13,
            hotkey: "Alt+`".into(),
            grace_seconds: 120,
            keep_panel_while_sessions: false,
            bubble_size: 52,
            panel_width: 760,
            panel_height: 480,
            bubble_pos: None,
            bubble_visible: true,
            msys2_roots: vec![],
            custom_profiles: vec![],
        }
    }
}

pub struct Store {
    dir: PathBuf,
    pub settings: Mutex<Settings>,
    pub ui_state: Mutex<String>,
}

impl Store {
    pub fn load(app: &AppHandle) -> Self {
        let dir = app
            .path()
            .app_config_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("perch"));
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
        let ui_state = std::fs::read_to_string(dir.join("ui-state.json")).unwrap_or_default();
        Self { dir, settings: Mutex::new(settings), ui_state: Mutex::new(ui_state) }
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

    pub fn set_ui_state(&self, json: String) -> Result<(), String> {
        write_atomic(&self.dir.join("ui-state.json"), json.as_bytes())?;
        *self.ui_state.lock() = json;
        Ok(())
    }
}

pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}
