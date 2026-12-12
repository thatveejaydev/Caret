//! Terminal sessions. Rust owns every PTY and a vt100 screen model per session; the
//! native panel renders straight from that model. The reader thread keeps draining the
//! PTY whether or not the panel exists, and answers terminal queries itself.

use crate::profiles::Profile;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Default foreground/background reported to OSC 10/11 queries (follows the theme).
static REPORT_FG: AtomicU32 = AtomicU32::new(0xe6edf3);
static REPORT_BG: AtomicU32 = AtomicU32::new(0x0d1117);

pub fn set_report_colors(fg: u32, bg: u32) {
    REPORT_FG.store(fg, Ordering::Relaxed);
    REPORT_BG.store(bg, Ordering::Relaxed);
}

fn x11_rgb(c: u32) -> String {
    let (r, g, b) = ((c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff);
    format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}")
}
use std::sync::Arc;
use std::time::Instant;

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
    /// Current folder as reported by the shell (OSC 9;9 or OSC 7).
    pub cwd: Option<String>,
    /// A bell rang since the panel last looked.
    pub bell: bool,
    /// Shell integration state: None = the shell never reported a prompt; Some(true) = at
    /// its prompt; Some(false) = a command line was entered and is still running.
    pub at_prompt: Option<bool>,
    /// Absolute lines of prompts (oldest first) with the exit code and run time (ms) of the
    /// command run there.
    pub marks: Vec<(u64, Option<i32>, Option<u64>)>,
    /// A command finished since the reader last looked.
    pub finished: Option<Finished>,
    /// Where typed input started on the current prompt (screen row, col).
    input_at: Option<(u16, u16)>,
    cmd_start: Option<Instant>,
    cmd_text: String,
    /// Last command line entered at a prompt (kept after it finishes).
    pub last_cmd: String,
    /// Exit code from OSC 133;D, waiting for the prompt report that follows it.
    pending_exit: Option<i32>,
    /// cmd prints its prompt before every line of an echoing batch file: only trust a
    /// prompt report if the cursor is still on that line when the output pauses.
    defer_prompt: bool,
    pending_prompt: Option<u64>,
}

/// A command that ran to completion (the prompt came back).
#[derive(Clone, Debug)]
pub struct Finished {
    pub millis: u64,
    pub cmd: String,
    pub exit: Option<i32>,
}

const MAX_MARKS: usize = 1000;

impl Cb {
    /// The shell is back at its prompt; `abs` is the prompt's absolute line (None on the
    /// alternate screen).
    fn prompt_seen(&mut self, abs: Option<u64>) {
        let exit = self.pending_exit.take();
        if let Some(start) = self.cmd_start.take() {
            let millis = start.elapsed().as_millis() as u64;
            if let Some(m) = self.marks.last_mut() {
                m.1 = exit;
                m.2 = Some(millis);
            }
            self.finished = Some(Finished {
                millis,
                cmd: std::mem::take(&mut self.cmd_text),
                exit,
            });
        }
        if let Some(abs) = abs {
            match self.marks.last() {
                Some(m) if m.0 >= abs => {
                    // Same line again (or the screen was cleared): replace.
                    self.marks.retain(|m| m.0 < abs);
                    self.marks.push((abs, None, None));
                }
                _ => self.marks.push((abs, None, None)),
            }
            if self.marks.len() > MAX_MARKS {
                self.marks.drain(..self.marks.len() - MAX_MARKS);
            }
        }
        self.at_prompt = Some(true);
        self.input_at = None;
    }
}

fn cursor_abs(dropped: u64, screen: &vt100::Screen) -> Option<u64> {
    (!screen.alternate_screen()).then(|| dropped + screen.scrollback_len() as u64 + screen.cursor_position().0 as u64)
}

/// Folder from an OSC 9;9 / OSC 7 report, as a Windows path.
pub fn parse_cwd_osc(params: &[&[u8]]) -> Option<String> {
    let s = |i: usize| params.get(i).map(|p| String::from_utf8_lossy(p).into_owned());
    let raw = match s(0)?.as_str() {
        "9" if s(1).as_deref() == Some("9") => params[2..].iter().map(|p| String::from_utf8_lossy(p)).collect::<Vec<_>>().join(";"),
        "7" => {
            // file://host/path, percent-encoded.
            let url = s(1)?;
            let rest = url.strip_prefix("file://")?;
            let path = &rest[rest.find('/')?..];
            percent_decode(path)
        }
        _ => return None,
    };
    let p = raw.trim().trim_matches('"').to_string();
    windows_path(&p)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// "C:\x", "/c/x" (MSYS), "/C:/x" (OSC 7) -> "C:\x". Other Unix paths are not usable.
pub fn windows_path(p: &str) -> Option<String> {
    let b = p.as_bytes();
    let drive = |c: u8| c.is_ascii_alphabetic();
    let out = if b.len() >= 2 && drive(b[0]) && b[1] == b':' {
        p.to_string()
    } else if b.len() >= 3 && b[0] == b'/' && drive(b[1]) && b[2] == b':' {
        p[1..].to_string()
    } else if b.len() >= 2 && b[0] == b'/' && drive(b[1]) && (b.len() == 2 || b[2] == b'/') {
        format!("{}:{}", (b[1] as char).to_ascii_uppercase(), if b.len() > 2 { &p[2..] } else { "/" })
    } else {
        return None;
    };
    let mut out = out.replace('/', "\\");
    if out.len() == 2 {
        out.push('\\');
    }
    Some(out)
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

    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn visual_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn unhandled_osc(&mut self, screen: &mut vt100::Screen, params: &[&[u8]]) {
        if let Some(cwd) = parse_cwd_osc(params) {
            self.cwd = Some(cwd);
            let abs = cursor_abs(self.dropped, screen);
            if self.defer_prompt {
                self.pending_prompt = Some(abs.unwrap_or(0));
            } else {
                self.prompt_seen(abs);
            }
            return;
        }
        // OSC 133;D;<exit> - command finished (sent by Caret's prompt hooks).
        if params.len() >= 2 && params[0] == b"133" && params[1] == b"D" {
            self.pending_exit = params.get(2).and_then(|p| std::str::from_utf8(p).ok()).and_then(|s| s.trim().parse().ok());
            return;
        }

        // Default foreground/background colour queries (used by vim, fzf, etc.).
        if params.len() >= 2 && params[1] == b"?" {
            let rgb = match params[0] {
                b"10" => x11_rgb(REPORT_FG.load(Ordering::Relaxed)),
                b"11" => x11_rgb(REPORT_BG.load(Ordering::Relaxed)),
                _ => return,
            };
            let code = String::from_utf8_lossy(params[0]);
            self.replies.extend_from_slice(format!("\x1b]{code};{rgb}\x1b\\").as_bytes());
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
    /// Shell process id (for busy detection).
    pub pid: Option<u32>,
    /// Bytes received so far (activity indicator).
    pub output: AtomicU64,
    pub created: Instant,
    /// A thread is waiting for output to pause to confirm a cmd prompt.
    confirming: AtomicBool,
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
    /// Start a shell. `cwd` overrides the profile's folder (Windows path; WSL gets `--cd`).
    /// `integration` adds a prompt hook so the shell reports its folder.
    pub fn create(
        &self,
        profile: &Profile,
        rows: u16,
        cols: u16,
        scrollback: usize,
        cwd: Option<&str>,
        integration: bool,
    ) -> Result<Arc<Session>, String> {
        let size = PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 };
        let pair = native_pty_system().openpty(size).map_err(|e| e.to_string())?;

        let mut args = profile.args.clone();
        let mut env = profile.env.clone();
        let cwd = cwd.filter(|c| std::path::Path::new(c).is_dir()).map(str::to_string);
        if profile.kind == "wsl" {
            if let Some(c) = &cwd {
                if let Some(i) = args.iter().position(|a| a == "--cd") {
                    if i + 1 < args.len() {
                        args[i + 1] = c.clone();
                    }
                }
            }
        }
        if integration {
            add_shell_integration(&profile.kind, &mut args, &mut env);
        }
        let mut cmd = CommandBuilder::new(&profile.command);
        cmd.args(&args);
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
        let start = if profile.kind == "wsl" { None } else { cwd.clone() };
        cmd.cwd(start.or_else(|| profile.cwd.clone()).unwrap_or(home));
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "caret");
        for (k, v) in &env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(|e| format!("failed to start {}: {e}", profile.name))?;
        drop(pair.slave); // so the reader sees EOF when the shell exits
        let killer = child.clone_killer();
        let pid = child.process_id();
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;

        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let session = Arc::new(Session {
            id,
            name: profile.name.clone(),
            kind: profile.kind.clone(),
            profile_id: profile.id.clone(),
            icon: profile.icon.clone(),
            pid,
            output: AtomicU64::new(0),
            created: Instant::now(),
            confirming: AtomicBool::new(false),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(killer),
            term: Mutex::new(Term {
                parser: vt100::Parser::new_with_callbacks(
                    nz(size.rows),
                    nz(size.cols),
                    scrollback,
                    Cb { defer_prompt: integration && profile.kind == "cmd", ..Cb::default() },
                ),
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
                        Ok(n) => {
                            if s.feed(&buf[..n]) && !s.confirming.swap(true, Ordering::SeqCst) {
                                let s = s.clone();
                                std::thread::spawn(move || s.confirm_prompt());
                            }
                        }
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

fn t_pending(s: &Session) -> bool {
    s.term.lock().parser.callbacks().pending_prompt.is_some()
}

impl Session {
    /// Process output. True if a cmd prompt report waits for confirmation.
    fn feed(&self, data: &[u8]) -> bool {
        self.output.fetch_add(data.len() as u64, Ordering::Relaxed);
        let (replies, bell, finished, pending) = {
            let mut t = self.term.lock();
            t.parser.process(data);
            let cb = t.parser.callbacks_mut();
            (std::mem::take(&mut cb.replies), cb.bell, cb.finished.take(), cb.pending_prompt.is_some())
        };
        if !replies.is_empty() {
            let _ = self.write_raw(&replies);
        }
        if let Some(f) = finished {
            crate::panel::command_finished(self.id, f);
        }
        crate::panel::notify_output(self.created.elapsed().as_millis() > 4000, bell);
        pending
    }

    /// cmd: accept a prompt report once output pauses with the cursor still on the prompt
    /// line. An echoing batch file prints the prompt followed by the command and moves on.
    fn confirm_prompt(&self) {
        let mut finished = None;
        loop {
            let before = self.output.load(Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(150));
            let mut t = self.term.lock();
            let Some(_) = t.parser.callbacks().pending_prompt else {
                drop(t);
                self.confirming.store(false, Ordering::SeqCst);
                // A report may have arrived while this thread was finishing.
                if t_pending(self) && !self.confirming.swap(true, Ordering::SeqCst) {
                    continue;
                }
                break;
            };
            if self.output.load(Ordering::Relaxed) != before {
                continue; // still printing
            }
            // ConPTY can deliver the report before the text printed ahead of it, so judge by
            // the screen: the cursor waits at the end of a prompt-looking line.
            let scr = t.parser.screen();
            let (row, col) = scr.cursor_position();
            let before_cursor = scr.contents_between(row, 0, row, col);
            let after_cursor = scr.contents_between(row, col, row, scr.size().1.get());
            let cwd = t.parser.callbacks().cwd.clone();
            let looks = col > 0
                && after_cursor.trim().is_empty()
                && (before_cursor.trim_end().ends_with('>') || cwd.is_some_and(|c| before_cursor.contains(c.trim_end_matches('\\'))));
            let now = cursor_abs(t.parser.callbacks().dropped, scr);
            let cb = t.parser.callbacks_mut();
            cb.pending_prompt = None;
            if looks {
                cb.prompt_seen(now);
                finished = finished.or(cb.finished.take());
            }
        }
        if let Some(f) = finished {
            crate::panel::command_finished(self.id, f);
        }
        crate::panel::notify();
    }

    pub fn alive(&self) -> bool {
        self.term.lock().alive
    }

    pub fn title(&self) -> String {
        self.term.lock().parser.callbacks().title.clone().unwrap_or_else(|| self.name.clone())
    }

    /// Keyboard/paste input: also tracks the command line being entered at a prompt.
    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        {
            let mut t = self.term.lock();
            let cb = t.parser.callbacks();
            if cb.at_prompt == Some(true) {
                let enter = data.contains(&b'\r');
                let input_at = cb.input_at;
                let dropped = cb.dropped;
                let scr = t.parser.screen();
                let cur = scr.cursor_position();
                let start = input_at.unwrap_or(cur);
                let main = !scr.alternate_screen();
                let line = dropped + scr.scrollback_len() as u64 + start.0 as u64;
                let text = if enter && main && (start.0, start.1) <= cur {
                    scr.contents_between(start.0, start.1, cur.0, cur.1)
                } else {
                    String::new()
                };
                let cb = t.parser.callbacks_mut();
                // An empty Enter is not a command (and would repeat the last exit code).
                let typed = input_at.is_some() || data.iter().any(|&b| b != b'\r' && b != b'\n');
                if enter && !typed {
                    cb.at_prompt = Some(false);
                    cb.input_at = None;
                } else if enter {
                    cb.at_prompt = Some(false);
                    cb.cmd_start = Some(Instant::now());
                    cb.cmd_text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !cb.cmd_text.is_empty() {
                        cb.last_cmd = cb.cmd_text.clone();
                    }
                    cb.input_at = None;
                    // Point the prompt's mark at the line the command was typed on.
                    if main {
                        if let Some(m) = cb.marks.last_mut() {
                            if line >= m.0 && line - m.0 < 8 {
                                m.0 = line;
                            }
                        }
                    }
                } else if cb.input_at.is_none() {
                    cb.input_at = Some(start);
                }
            }
        }
        self.write_raw(data)
    }

    fn write_raw(&self, data: &[u8]) -> Result<(), String> {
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

    pub fn cwd(&self) -> Option<String> {
        self.term.lock().parser.callbacks().cwd.clone()
    }

    /// Take (and clear) the "bell rang" flag.
    pub fn take_bell(&self) -> bool {
        std::mem::take(&mut self.term.lock().parser.callbacks_mut().bell)
    }

    /// Drop the scrollback history (the visible screen stays).
    pub fn clear_scrollback(&self) {
        let mut t = self.term.lock();
        // Keep absolute line numbers of what stays on screen (selection, prompt marks).
        let gone = t.parser.screen().scrollback_len() as u64;
        t.parser.process(b"\x1b[3J");
        let cb = t.parser.callbacks_mut();
        cb.dropped += gone;
        let first = cb.dropped;
        cb.marks.retain(|m| m.0 >= first);
        drop(t);
        crate::panel::notify();
    }

    /// Is the shell running a program (a child process other than console plumbing)?
    pub fn busy(&self) -> bool {
        let Some(pid) = self.pid else { return false };
        if !self.alive() {
            return false;
        }
        // A command line was entered and the prompt hasn't come back (covers MSYS bash, whose
        // children don't show up as Windows child processes).
        if self.term.lock().parser.callbacks().at_prompt == Some(false) {
            return true;
        }
        busy_tree(pid)
    }

    /// Plain text of the visible screen (used by the self-test).
    pub fn screen_text(&self) -> String {
        self.term.lock().parser.screen().contents()
    }
}


/// Prompt hooks that report the current folder with OSC 9;9 (as Windows Terminal does).
fn add_shell_integration(kind: &str, args: &mut Vec<String>, env: &mut BTreeMap<String, String>) {
    match kind {
        "cmd" => {
            let base = env.get("PROMPT").cloned().or_else(|| std::env::var("PROMPT").ok()).unwrap_or_else(|| "$P$G".into());
            if !base.contains("]9;9;") {
                env.insert("PROMPT".into(), format!("$E]9;9;$P$E\\{base}"));
            }
        }
        "powershell" | "pwsh" => {
            let has_cmd = args.iter().any(|a| {
                let a = a.to_ascii_lowercase();
                a == "-command" || a == "-c" || a == "-file" || a == "-f" || a == "-encodedcommand"
            });
            if !has_cmd {
                args.push("-NoExit".into());
                args.push("-Command".into());
                args.push(
                    r#"$global:__caret_prompt=$function:prompt; function global:prompt { $s=$?; $c=$global:LASTEXITCODE; $x=if($s){0}elseif($c){$c}else{1}; $e=[char]27; [Console]::Write("$e]133;D;$x$e\$e]9;9;`"$((Get-Location).ProviderPath)`"$e\"); & $global:__caret_prompt }"#
                        .into(),
                );
            }
        }
        "git" | "msys2" => {
            // $PWD is an MSYS path (/c/...); Caret converts it (no cygpath fork per prompt).
            let hook = r#"printf '\033]133;D;%s\033\\\033]9;9;%s\033\\' "$?" "$PWD""#;
            let cur = env.get("PROMPT_COMMAND").cloned().unwrap_or_default();
            let v = if cur.is_empty() { hook.to_string() } else { format!("{hook}; {cur}") };
            env.insert("PROMPT_COMMAND".into(), v);
        }
        _ => {}
    }
}

/// True if `pid` has a descendant that is a real program. Console hosts, WSL plumbing and
/// processes with the shell's own name (Git's bash.exe launcher) are looked through.
fn busy_tree(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let mut procs: Vec<(u32, u32, String)> = vec![];
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                procs.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_ascii_lowercase()));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    let shell = procs.iter().find(|p| p.0 == pid).map(|p| p.2.clone()).unwrap_or_default();
    let transparent = |name: &str| {
        name == shell || matches!(name, "conhost.exe" | "openconsole.exe" | "wsl.exe" | "wslhost.exe" | "wslrelay.exe" | "cygpath.exe")
    };
    let mut stack = vec![pid];
    let mut seen = 0;
    while let Some(p) = stack.pop() {
        seen += 1;
        if seen > 256 {
            break;
        }
        for c in procs.iter().filter(|c| c.1 == p && c.0 != p) {
            if transparent(&c.2) {
                stack.push(c.0);
            } else {
                return true;
            }
        }
    }
    false
}


