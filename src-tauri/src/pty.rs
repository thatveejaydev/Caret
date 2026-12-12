//! Terminal sessions. Rust owns every PTY and a vt100 screen model per session; the
//! native panel renders straight from that model. The reader thread keeps draining the
//! PTY whether or not the panel exists, and answers terminal queries itself.

use crate::profiles::Profile;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

/// vt100 callbacks: collects replies to terminal queries, window titles, and counts
/// rows that fall off the top of the scrollback (keeps selections anchored).
#[derive(Default)]
pub struct Cb {
    replies: Vec<u8>,
    pub title: Option<String>,
    pub dropped: u64,
}

impl vt100::Callbacks for Cb {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        let t = String::from_utf8_lossy(title).trim().to_string();
        // ConPTY reports the shell's executable path as the title; keep the profile name.
        if !t.is_empty() && !t.to_ascii_lowercase().ends_with(".exe") {
            self.title = Some(t);
        }
    }

    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        let p0 = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (c, i1) {
            // DSR: cursor position report / status
            ('n', None) if p0 == 6 => {
                let (r, c) = screen.cursor_position();
                self.replies.extend_from_slice(format!("\x1b[{};{}R", r + 1, c + 1).as_bytes());
            }
            ('n', None) if p0 == 5 => self.replies.extend_from_slice(b"\x1b[0n"),
            // DA1 / DA2
            ('c', None) if p0 == 0 => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            ('c', Some(b'>')) if p0 == 0 => self.replies.extend_from_slice(b"\x1b[>0;10;1c"),
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        // Default foreground/background colour queries (used by vim, fzf, etc.).
        if params.len() >= 2 && params[1] == b"?" {
            let rgb = match params[0] {
                b"10" => "e6e6/eded/f3f3",
                b"11" => "0d0d/1111/1717",
                _ => return,
            };
            let code = String::from_utf8_lossy(params[0]);
            self.replies.extend_from_slice(format!("\x1b]{code};rgb:{rgb}\x1b\\").as_bytes());
        }
    }

    fn on_scroll(&mut self, _: vt100::capture::RowContents<'_>, alternate: bool) {
        if !alternate {
            self.dropped += 1;
        }
    }
}

pub struct Term {
    pub parser: vt100::Parser<Cb>,
    pub alive: bool,
}

pub struct Session {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub profile_id: String,
    pub icon: Option<String>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pub term: Mutex<Term>,
}

#[derive(Default)]
pub struct Sessions {
    map: Mutex<BTreeMap<u32, Arc<Session>>>,
    next: AtomicU32,
}

impl Sessions {
    pub fn create(&self, profile: &Profile, rows: u16, cols: u16, scrollback: usize) -> Result<Arc<Session>, String> {
        let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size).map_err(|e| e.to_string())?;

        let mut cmd = CommandBuilder::new(&profile.command);
        cmd.args(&profile.args);
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
        cmd.cwd(profile.cwd.clone().unwrap_or(home));
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "caret");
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
            name: profile.name.clone(),
            kind: profile.kind.clone(),
            profile_id: profile.id.clone(),
            icon: profile.icon.clone(),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(killer),
            term: Mutex::new(Term {
                parser: vt100::Parser::new_with_callbacks(nz(size.rows), nz(size.cols), scrollback, Cb::default()),
                alive: true,
            }),
        });
        self.map.lock().insert(id, session.clone());

        // Reader: always drains the PTY, updates the model, pokes the panel.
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

        // Waiter: reports exit.
        let s = session.clone();
        std::thread::Builder::new()
            .name(format!("pty-wait-{id}"))
            .spawn(move || {
                let code = child.wait().map(|st| st.exit_code()).unwrap_or(1);
                std::thread::sleep(std::time::Duration::from_millis(150)); // let the reader flush
                s.feed(format!("\r\n\x1b[2m[process exited with code {code}]\x1b[0m\r\n").as_bytes());
                s.term.lock().alive = false;
                crate::panel::notify();
            })
            .map_err(|e| e.to_string())?;

        Ok(session)
    }

    pub fn close(&self, id: u32) {
        let Some(s) = self.map.lock().remove(&id) else { return };
        // Closing the pseudoconsole sends CTRL_CLOSE to every console process attached
        // to it. Done off-thread: ClosePseudoConsole can block until output drains.
        std::thread::spawn(move || {
            drop(s.writer.lock().take());
            drop(s.master.lock().take());
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if s.term.lock().alive {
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
}

impl Session {
    fn feed(&self, data: &[u8]) {
        let replies = {
            let mut t = self.term.lock();
            t.parser.process(data);
            std::mem::take(&mut t.parser.callbacks_mut().replies)
        };
        if !replies.is_empty() {
            let _ = self.write(&replies);
        }
        crate::panel::notify();
    }

    pub fn alive(&self) -> bool {
        self.term.lock().alive
    }

    pub fn title(&self) -> String {
        self.term.lock().parser.callbacks().title.clone().unwrap_or_else(|| self.name.clone())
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
            let mut t = self.term.lock();
            let (r, c) = t.parser.screen().size();
            if r.get() == rows && c.get() == cols {
                return;
            }
            t.parser.set_size(nz(rows), nz(cols));
        }
        if let Some(m) = self.master.lock().as_ref() {
            let _ = m.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        }
    }

    /// Plain text of the visible screen (used by the self-test).
    pub fn screen_text(&self) -> String {
        self.term.lock().parser.screen().contents()
    }
}
