//! Saved scripts (scripts.json): collections of named commands.
//!
//! The file is the source of truth: it is re-read whenever it changes on disk, so hand
//! edits show up without restarting Caret.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Script {
    pub id: String,
    pub name: String,
    /// One or more lines; each line is sent to the shell in order.
    pub command: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Working folder (overrides the collection's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Shell profile id (overrides the collection's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Collection {
    pub id: String,
    pub name: String,
    /// Working folder for every script in it (None = wherever the shell starts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Shell profile id (None = the default shell).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    pub scripts: Vec<Script>,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Library {
    pub collections: Vec<Collection>,
}

impl Library {
    pub fn coll(&self, cid: &str) -> Option<&Collection> {
        self.collections.iter().find(|c| c.id == cid)
    }
    pub fn coll_mut(&mut self, cid: &str) -> Option<&mut Collection> {
        self.collections.iter_mut().find(|c| c.id == cid)
    }
    pub fn coll_index(&self, cid: &str) -> Option<usize> {
        self.collections.iter().position(|c| c.id == cid)
    }
    pub fn script(&self, cid: &str, sid: &str) -> Option<(&Collection, &Script)> {
        let c = self.coll(cid)?;
        Some((c, c.scripts.iter().find(|s| s.id == sid)?))
    }
    /// Give every collection and script an id (hand-written entries may lack one).
    fn fill_ids(&mut self) -> bool {
        let mut changed = false;
        for c in &mut self.collections {
            if c.id.is_empty() {
                c.id = new_id();
                changed = true;
            }
            for s in &mut c.scripts {
                if s.id.is_empty() {
                    s.id = new_id();
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Where and how a script runs, with the collection's defaults applied.
pub struct Resolved {
    pub name: String,
    pub collection: String,
    pub lines: Vec<String>,
    pub cwd: Option<String>,
    pub profile: Option<String>,
}

pub fn resolve(c: &Collection, s: &Script) -> Resolved {
    let pick = |a: &Option<String>, b: &Option<String>| {
        a.as_deref().or(b.as_deref()).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
    };
    Resolved {
        name: s.name.clone(),
        collection: c.name.clone(),
        lines: lines(&s.command),
        cwd: pick(&s.cwd, &c.cwd).map(|p| expand(&p)),
        profile: pick(&s.profile, &c.profile),
    }
}

/// Non-blank lines of a command, trailing whitespace removed.
pub fn lines(command: &str) -> Vec<String> {
    command.lines().map(|l| l.trim_end().to_string()).filter(|l| !l.trim().is_empty()).collect()
}

/// `~` at the start of a folder means the user's profile folder.
pub fn expand(p: &str) -> String {
    let p = p.trim();
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['\\', '/']) => {
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            format!("{home}{}", rest.replace('/', "\\"))
        }
        _ => p.to_string(),
    }
}

/// A folder shortened for display (the profile folder becomes `~`).
pub fn short(p: &str) -> String {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    if !home.is_empty() && p.len() >= home.len() && p[..home.len()].eq_ignore_ascii_case(&home) {
        let rest = &p[home.len()..];
        if rest.is_empty() || rest.starts_with('\\') {
            return format!("~{rest}");
        }
    }
    p.to_string()
}

pub fn new_id() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let t = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0) as u64;
    let n = N.fetch_add(1, Ordering::Relaxed) as u64;
    format!("{:x}", (t << 8) ^ (n & 0xff))
}

struct Cache {
    path: PathBuf,
    lib: Library,
    /// Modification time of the file when it was last read or written.
    stamp: Option<SystemTime>,
    error: Option<String>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The library, re-read if scripts.json changed since the last look.
pub fn get(dir: &Path) -> Library {
    let path = dir.join("scripts.json");
    let mut cache = CACHE.lock();
    let now = stamp(&path);
    if let Some(c) = cache.as_ref().filter(|c| c.path == path && c.stamp == now) {
        return c.lib.clone();
    }
    let (mut lib, error) = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Library>(&text) {
            Ok(l) => (l, None),
            Err(e) => {
                // Keep what we had rather than wiping the list over a typo.
                let prev = cache.as_ref().map(|c| c.lib.clone()).unwrap_or_default();
                (prev, Some(format!("scripts.json is invalid: {e}")))
            }
        },
        Err(_) => (Library::default(), None),
    };
    let mut stamp_now = now;
    if error.is_none() && lib.fill_ids() {
        if let Ok(json) = serde_json::to_string_pretty(&lib) {
            if crate::config::write_atomic(&path, json.as_bytes()).is_ok() {
                stamp_now = stamp(&path);
            }
        }
    }
    *cache = Some(Cache { path, lib: lib.clone(), stamp: stamp_now, error });
    lib
}

/// Problem reading scripts.json, if any (shown in the Scripts tab).
pub fn error() -> Option<String> {
    CACHE.lock().as_ref().and_then(|c| c.error.clone())
}

pub fn save(dir: &Path, lib: &Library) -> Result<(), String> {
    let path = dir.join("scripts.json");
    let json = serde_json::to_string_pretty(lib).map_err(|e| e.to_string())?;
    crate::config::write_atomic(&path, json.as_bytes())?;
    *CACHE.lock() = Some(Cache { stamp: stamp(&path), path, lib: lib.clone(), error: None });
    Ok(())
}

/// Read, change and save the library.
pub fn update<T>(dir: &Path, f: impl FnOnce(&mut Library) -> T) -> Result<T, String> {
    let mut lib = get(dir);
    if let Some(e) = error() {
        return Err(e);
    }
    let r = f(&mut lib);
    save(dir, &lib)?;
    Ok(r)
}
