//! Terminal sessions. Rust owns every PTY and keeps an authoritative screen model
//! (vt100) per session, so the panel webview can be destroyed and recreated at any
//! time: on attach, the frontend receives a snapshot of the current screen, then
//! live output. Output is flow-controlled with frontend acknowledgements.

use crate::profiles::Profile;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter};

/// Max bytes in flight to the webview before we wait for acks.
const WINDOW: usize = 256 * 1024;
/// If the webview falls this far behind, drop the backlog and resync with a snapshot.
const PENDING_MAX: usize = 2 * 1024 * 1024;
/// Scrollback rows kept in the Rust model (the webview keeps more while open).
const MODEL_SCROLLBACK: usize = 2000;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: u32,
    pub title: String,
    pub profile_id: String,
    pub kind: String,
    pub alive: bool,
}

struct Sink {
    ch: Channel<InvokeResponseBody>,
    pending: Vec<u8>,
    unacked: usize,
    needs_resync: bool,
}

struct State {
    parser: vt100::Parser,
    saved_main: Option<String>,
    sink: Option<Sink>,
    alive: bool,
}

pub struct Session {
    pub id: u32,
    title: String,
    profile_id: String,
    kind: String,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    state: Mutex<State>,
}

impl Session {
    fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id,
            title: self.title.clone(),
            profile_id: self.profile_id.clone(),
            kind: self.kind.clone(),
            alive: self.state.lock().alive,
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

/// Sequences that switch to the alternate screen (vim, less, htop...).
const ALT_ENTER: [&[u8]; 3] = [b"\x1b[?1049h", b"\x1b[?1047h", b"\x1b[?47h"];

fn find_alt_enter(data: &[u8]) -> Option<(usize, usize)> {
    ALT_ENTER
        .iter()
        .filter_map(|pat| data.windows(pat.len()).position(|w| w == *pat).map(|i| (i, pat.len())))
        .min()
}

/// Escape sequence bytes that reproduce the session's current screen in a fresh terminal.
/// `saved_main` is the main screen captured when a full-screen app switched to the
/// alternate screen, so the shell history is back when that app exits.
fn snapshot(parser: &vt100::Parser, saved_main: Option<&str>) -> Vec<u8> {
    let screen = parser.screen();
    let mut out = String::from("\x1bc"); // RIS: full reset of the receiving terminal
    if screen.alternate_screen() {
        if let Some(main) = saved_main {
            out.push_str(main);
        }
        out.push_str("\x1b[?1049h");
        out.push_str(&screen.state_formatted());
    } else {
        out.push_str(&main_state(screen));
    }
    out.into_bytes()
}

/// Scrollback history + exact redraw of the (main) screen, cursor and input modes.
fn main_state(screen: &vt100::Screen) -> String {
    let mut out = String::new();
    if screen.scrollback_len() > 0 {
        // Scrollback rows first, pushed fully into the receiving terminal's history...
        let mut full = String::new();
        let mut st = vt100::capture::BasicFormattedCaptureState::new();
        let _ = screen.write_contents_formatted_basic(
            &mut full,
            vt100::capture::BasicFormattedCaptureRange::Full(&mut st),
        );
        let visible = screen.contents_formatted_basic();
        if let Some(hist) = full.strip_suffix(visible.as_str()) {
            let hist = hist.strip_suffix('\n').unwrap_or(hist);
            out.push_str(&hist.replace('\n', "\r\n"));
            out.push_str("\x1b[0m");
            let rows = screen.size().0.get() as usize;
            out.push_str(&"\r\n".repeat(rows));
        }
    }
    // ...then an exact redraw of the visible screen, cursor and input modes.
    out.push_str(&screen.state_formatted());
    out
}

impl Sink {
    fn flush(&mut self, parser: &vt100::Parser, saved_main: Option<&str>) {
        if self.needs_resync {
            if self.unacked > 0 {
                return; // wait for the webview to drain before redrawing
            }
            self.needs_resync = false;
            self.pending.clear();
            let snap = snapshot(parser, saved_main);
            self.unacked += snap.len();
            let _ = self.ch.send(InvokeResponseBody::Raw(snap));
            return;
        }
        if self.pending.is_empty() || self.unacked >= WINDOW {
            return;
        }
        let data = std::mem::take(&mut self.pending);
        self.unacked += data.len();
        let _ = self.ch.send(InvokeResponseBody::Raw(data));
    }
}

#[derive(Default)]
pub struct Sessions {
    map: Mutex<BTreeMap<u32, Arc<Session>>>,
    next: AtomicU32,
}

impl Sessions {
    pub fn get(&self, id: u32) -> Result<Arc<Session>, String> {
        self.map.lock().get(&id).cloned().ok_or_else(|| format!("no session {id}"))
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        self.map.lock().values().map(|s| s.info()).collect()
    }

    pub fn count(&self) -> usize {
        self.map.lock().len()
    }

    pub fn create(&self, app: &AppHandle, profile: &Profile, rows: u16, cols: u16) -> Result<SessionInfo, String> {
        let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size).map_err(|e| e.to_string())?;

        let mut cmd = CommandBuilder::new(&profile.command);
        cmd.args(&profile.args);
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
        cmd.cwd(profile.cwd.clone().unwrap_or(home));
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "perch");
        for (k, v) in &profile.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(|e| format!("failed to start {}: {e}", profile.name))?;
        drop(pair.slave); // so the reader sees EOF when the shell exits
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let session = Arc::new(Session {
            id,
            title: profile.name.clone(),
            profile_id: profile.id.clone(),
            kind: profile.kind.clone(),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(killer),
            state: Mutex::new(State {
                parser: vt100::Parser::new(nz(size.rows), nz(size.cols), MODEL_SCROLLBACK),
                saved_main: None,
                sink: None,
                alive: true,
            }),
        });
        self.map.lock().insert(id, session.clone());

        // Reader thread: always drains the PTY (even with no panel), updates the model,
        // forwards to the webview when attached.
        let s = session.clone();
        std::thread::Builder::new()
            .name(format!("pty-read-{id}"))
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => s.feed(&buf[..n]),
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        // Waiter thread: reports exit.
        let s = session.clone();
        let app = app.clone();
        std::thread::Builder::new()
            .name(format!("pty-wait-{id}"))
            .spawn(move || {
                let code = child.wait().map(|st| st.exit_code()).unwrap_or(1);
                // Give the reader a moment to flush the last output.
                std::thread::sleep(std::time::Duration::from_millis(150));
                s.feed(format!("\r\n\x1b[2m[process exited with code {code}]\x1b[0m\r\n").as_bytes());
                s.state.lock().alive = false;
                let _ = app.emit("session-exit", serde_json::json!({ "id": s.id, "code": code }));
            })
            .map_err(|e| e.to_string())?;

        Ok(session.info())
    }

    pub fn close(&self, id: u32) {
        let Some(s) = self.map.lock().remove(&id) else { return };
        // Closing the pseudoconsole sends CTRL_CLOSE to every console process attached
        // to it (the whole console tree). GUI apps launched from the shell survive.
        // Do it off the caller's thread: ClosePseudoConsole can block until output drains,
        // which the reader thread keeps doing.
        std::thread::spawn(move || {
            s.state.lock().sink = None;
            drop(s.writer.lock().take());
            drop(s.master.lock().take());
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if s.state.lock().alive {
                let _ = s.killer.lock().kill(); // shell ignored the close event
            }
        });
    }

    pub fn close_all(&self) {
        let ids: Vec<u32> = self.map.lock().keys().copied().collect();
        for id in ids {
            self.close(id);
        }
    }

    /// Drop all webview channels (the panel webview is being destroyed).
    pub fn detach_all(&self) {
        for s in self.map.lock().values() {
            s.state.lock().sink = None;
        }
    }
}

impl Session {
    fn feed(&self, data: &[u8]) {
        let mut st = self.state.lock();
        // Capture the main screen right before a switch to the alternate screen.
        let mut rest = data;
        while let Some((at, len)) = find_alt_enter(rest) {
            st.parser.process(&rest[..at]);
            if !st.parser.screen().alternate_screen() {
                st.saved_main = Some(main_state(st.parser.screen()));
            }
            st.parser.process(&rest[at..at + len]);
            rest = &rest[at + len..];
        }
        st.parser.process(rest);
        // ConPTY asks for the cursor position (DSR, ESC[6n) at startup and blocks the
        // shell until it gets an answer. With a webview attached, xterm.js answers;
        // while detached, answer from the model so the shell never stalls.
        if st.sink.is_none() && contains(data, b"\x1b[6n") {
            let (row, col) = st.parser.screen().cursor_position();
            let reply = format!("\x1b[{};{}R", row + 1, col + 1);
            if let Some(w) = self.writer.lock().as_mut() {
                let _ = w.write_all(reply.as_bytes()).and_then(|_| w.flush());
            }
        }
        let State { parser, sink, saved_main, .. } = &mut *st;
        if let Some(sink) = sink {
            if !sink.needs_resync {
                sink.pending.extend_from_slice(data);
                if sink.pending.len() > PENDING_MAX {
                    sink.needs_resync = true;
                    sink.pending = Vec::new();
                }
            }
            sink.flush(parser, saved_main.as_deref());
        }
    }

    /// Attach a webview channel: resize to the webview's size, send a snapshot of the
    /// current screen, then live output. Done under one lock so no output is lost or
    /// duplicated between the snapshot and the stream.
    pub fn attach(&self, rows: u16, cols: u16, ch: Channel<InvokeResponseBody>) {
        self.resize(rows, cols);
        let mut st = self.state.lock();
        let snap = snapshot(&st.parser, st.saved_main.as_deref());
        let _ = ch.send(InvokeResponseBody::Raw(snap.clone()));
        st.sink = Some(Sink { ch, pending: Vec::new(), unacked: snap.len(), needs_resync: false });
    }

    pub fn ack(&self, bytes: usize) {
        let mut st = self.state.lock();
        let State { parser, sink, saved_main, .. } = &mut *st;
        if let Some(sink) = sink {
            sink.unacked = sink.unacked.saturating_sub(bytes);
            sink.flush(parser, saved_main.as_deref());
        }
    }

    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        let mut w = self.writer.lock();
        match w.as_mut() {
            Some(w) => w.write_all(data).and_then(|_| w.flush()).map_err(|e| e.to_string()),
            None => Err("session closed".into()),
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(10));
        {
            let mut st = self.state.lock();
            let (r, c) = st.parser.screen().size();
            if r.get() == rows && c.get() == cols {
                return;
            }
            st.parser.set_size(nz(rows), nz(cols));
        }
        if let Some(m) = self.master.lock().as_ref() {
            let _ = m.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        }
    }

    /// Plain text of the visible screen (used by the self-test).
    pub fn screen_text(&self) -> String {
        self.state.lock().parser.screen().contents()
    }
}
