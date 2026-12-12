//! In-app updates via tauri-plugin-updater: signed NSIS installers + latest.json on GitHub Releases.
//! Network code only runs during a check or download; nothing stays resident.

use parking_lot::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

pub const REPO: &str = "thatveejaydev/caret";

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading(u64, Option<u64>),
    Installing,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct Info {
    pub version: String,
    pub date: Option<String>,
    pub notes: String,
}

struct State {
    status: Status,
    info: Option<Info>,
    update: Option<Update>,
    /// Set when a background check finds an update; consumed by the panel's next show.
    announce: bool,
}

static STATE: Mutex<State> = Mutex::new(State { status: Status::Idle, info: None, update: None, announce: false });

pub fn current_version(app: &AppHandle) -> String {
    app.package_info().version.to_string()
}

pub fn snapshot() -> (Status, Option<Info>) {
    let s = STATE.lock();
    (s.status.clone(), s.info.clone())
}

pub fn take_announce() -> Option<String> {
    let mut s = STATE.lock();
    if !s.announce {
        return None;
    }
    s.announce = false;
    s.info.as_ref().map(|i| i.version.clone())
}

pub fn release_page(version: Option<&str>) -> String {
    match version {
        Some(v) => format!("https://github.com/{REPO}/releases/tag/v{v}"),
        None => format!("https://github.com/{REPO}/releases"),
    }
}

fn set_status(st: Status) {
    STATE.lock().status = st;
    crate::panel::notify();
}

/// Check in the background. `manual` checks report errors; automatic ones stay silent.
pub fn check(app: &AppHandle, manual: bool) {
    {
        let mut s = STATE.lock();
        if matches!(s.status, Status::Checking | Status::Downloading(..) | Status::Installing)
            || (!manual && s.status == Status::Available)
        {
            return;
        }
        s.status = Status::Checking;
    }
    crate::panel::notify();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = match updater(&app) {
            Ok(u) => u.check().await,
            Err(e) => Err(e),
        };
        let found = {
            let mut s = STATE.lock();
            match result {
                Ok(Some(u)) => {
                    s.info = Some(Info {
                        version: u.version.clone(),
                        date: u.date.map(|d| d.date().to_string()),
                        notes: plain_notes(u.body.as_deref().unwrap_or("")),
                    });
                    s.update = Some(u);
                    s.status = Status::Available;
                    if !manual {
                        s.announce = true;
                    }
                    s.info.as_ref().map(|i| i.version.clone())
                }
                Ok(None) => {
                    s.info = None;
                    s.update = None;
                    s.status = Status::UpToDate;
                    None
                }
                Err(e) => {
                    s.status = if manual { Status::Error(short_error(&e.to_string())) } else { Status::Idle };
                    s.info.as_ref().map(|i| i.version.clone())
                }
            }
        };
        crate::bubble::set_badge(found.is_some());
        crate::set_update_available(&app, found.as_deref());
        crate::panel::notify();
    });
}

/// Download, verify and run the installer. On success the process exits and the installer
/// restarts Caret, so this only returns on failure.
pub fn install(_app: &AppHandle) {
    let update = {
        let mut s = STATE.lock();
        if matches!(s.status, Status::Downloading(..) | Status::Installing) {
            return;
        }
        let Some(u) = s.update.clone() else { return };
        // A dev build would run the real installer and overwrite the installed Caret.
        if dev_locked() {
            s.status = Status::Error("Installing is disabled in dev builds (set CARET_UPDATE_URL to test).".into());
            drop(s);
            crate::panel::notify();
            return;
        }
        s.status = Status::Downloading(0, None);
        u
    };
    crate::panel::notify();
    tauri::async_runtime::spawn(async move {
        let mut got = 0u64;
        let r = update
            .download_and_install(
                |chunk, total| {
                    got += chunk as u64;
                    set_status(Status::Downloading(got, total));
                },
                || set_status(Status::Installing),
            )
            .await;
        if let Err(e) = r {
            set_status(Status::Error(short_error(&e.to_string())));
        }
    });
}

fn updater(app: &AppHandle) -> tauri_plugin_updater::Result<tauri_plugin_updater::Updater> {
    let a = app.clone();
    let mut b = app
        .updater_builder()
        .timeout(Duration::from_secs(30))
        // The installer replaces caret.exe: end the shells first so nothing holds it open.
        .on_before_exit(move || a.state::<crate::pty::Sessions>().close_all());
    // CARET_UPDATE_URL points at a different latest.json (testing a release before publishing).
    if let Some(url) = std::env::var("CARET_UPDATE_URL").ok().and_then(|u| u.parse().ok()) {
        b = b.endpoints(vec![url])?;
    }
    b.build()
}

/// Background checks: shortly after startup, then daily.
pub fn start_auto(app: &AppHandle) {
    if dev_locked() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        loop {
            if app.state::<crate::config::Store>().get().auto_check_updates {
                check(&app, false);
            }
            std::thread::sleep(Duration::from_secs(24 * 3600));
        }
    });
}

/// Debug builds never auto-check or install from the real release feed.
fn dev_locked() -> bool {
    cfg!(debug_assertions) && std::env::var_os("CARET_UPDATE_URL").is_none()
}

fn short_error(e: &str) -> String {
    let e = e.lines().next().unwrap_or(e);
    if e.chars().count() > 120 {
        format!("{}…", e.chars().take(119).collect::<String>())
    } else {
        e.to_string()
    }
}

/// Release notes are markdown; render them as tidy plain text.
fn plain_notes(md: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in md.lines() {
        let t = line.trim_end();
        let indent = t.len() - t.trim_start().len();
        let mut s = t.trim_start().to_string();
        if s.is_empty() {
            if !out.is_empty() {
                blank = true;
            }
            continue;
        }
        if s.starts_with('#') {
            s = s.trim_start_matches('#').trim().to_string();
        } else if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")).or_else(|| s.strip_prefix("+ ")) {
            s = format!("{}• {rest}", "  ".repeat(indent / 2));
        }
        // [text](url) -> text
        while let (Some(a), Some(b)) = (s.find("]("), s.find('[')) {
            let Some(c) = s[a..].find(')').map(|c| a + c) else { break };
            if b > a {
                break;
            }
            s = format!("{}{}{}", &s[..b], &s[b + 1..a], &s[c + 1..]);
        }
        s = s.replace("**", "").replace("__", "").replace('`', "");
        if blank {
            out.push('\n');
            blank = false;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&s);
    }
    if out.is_empty() {
        "No release notes.".into()
    } else {
        out
    }
}
