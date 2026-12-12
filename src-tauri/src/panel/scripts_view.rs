//! The Scripts tab: saved commands grouped in collections (stored by `crate::scripts`),
//! the script / collection editor, and running a script in a new tab or the active pane.

use super::*;
use crate::scripts::{self, Library};
use std::collections::VecDeque;
use std::path::Path;
use windows::Win32::Graphics::DirectWrite::IDWriteTextFormat;

const HEAD_H: f32 = 40.0;
const ROW_H: f32 = 46.0;
const LINE_H: f32 = 19.0;
const CTX_W: f32 = 240.0;
const CTX_ITEM: f32 = 30.0;
const DANGER: u32 = 0xf85149;

pub(super) const TIMER_PENDING: usize = 8;

// Context-menu items.
pub(super) const SC_RUN_TAB: u8 = 0;
pub(super) const SC_RUN_PANE: u8 = 1;
pub(super) const SC_INSERT: u8 = 2;
pub(super) const SC_EDIT: u8 = 3;
pub(super) const SC_DUP: u8 = 4;
pub(super) const SC_MOVE_TO: u8 = 5;
pub(super) const SC_COPY: u8 = 6;
pub(super) const SC_DELETE: u8 = 7;
pub(super) const SC_UP: u8 = 8;
pub(super) const SC_DOWN: u8 = 9;
pub(super) const SC_ADD_HERE: u8 = 10;

/// Editor field indices.
const F_NAME: usize = 0;
const F_CMD: usize = 1;
const F_DESC: usize = 2;
const F_DIR: usize = 3;
/// Collection editor: name, folder.
const FC_DIR: usize = 1;

/// A visible row of the list.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Row {
    Coll(usize),
    Script(usize, usize),
}

/// Right-click menu on a row.
#[derive(Clone, Copy, Debug)]
pub(super) struct SCtx {
    pub(super) row: Row,
    pub(super) x: f32,
    pub(super) y: f32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Target {
    NewTab,
    Pane,
    Insert,
}

pub(super) enum EditKind {
    /// Script id (None = new script).
    Script(Option<String>),
    /// Collection id (None = new collection).
    Collection(Option<String>),
}

pub(super) struct Editor {
    pub(super) kind: EditKind,
    pub(super) fields: Vec<Field>,
    pub(super) focus: Option<usize>,
    /// Script: collection it is saved to ("" = create one).
    pub(super) coll: String,
    /// Script: collection it was in when the editor opened.
    pub(super) orig_coll: String,
    pub(super) profile: Option<String>,
    pub(super) error: String,
    pub(super) scroll: f32,
    pub(super) content_h: f32,
}

impl Editor {
    fn multiline(&self, i: usize) -> bool {
        matches!(self.kind, EditKind::Script(_)) && i == F_CMD
    }
}

#[derive(Default)]
pub(super) struct ScriptsView {
    pub(super) edit: Option<Editor>,
    pub(super) scroll: f32,
    pub(super) content_h: f32,
    pub(super) sel: Option<Row>,
    /// Scroll the selection into view on the next paint.
    pub(super) reveal: bool,
    /// Script picked for "Move to…" (collection id, script id).
    pub(super) moving: Option<(String, String)>,
}

/// The folder-scripts dropdown at the left of the tab bar.
pub(super) struct FDrop {
    /// (collection id, script id), in display order.
    pub(super) items: Vec<(String, String)>,
    pub(super) sel: usize,
    /// First visible item (the list scrolls when it doesn't fit).
    pub(super) top: usize,
}

const FD_ROW: f32 = 42.0;
const FD_HEAD: f32 = 26.0;
const FD_W: f32 = 420.0;

/// `cwd` is `dir` or inside it.
fn under(cwd: &str, dir: &str) -> bool {
    let n = |p: &str| p.trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    let (c, d) = (n(cwd), n(dir));
    !d.is_empty() && (c == d || c.starts_with(&format!("{d}\\")))
}

/// A row being dragged to a new place.
#[derive(Clone, Copy, Debug)]
pub(super) struct SDrag {
    pub(super) row: Row,
    pub(super) start: (f32, f32),
    pub(super) moved: bool,
}

/// Where a dragged row would land.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Drop {
    /// Script into collection `0` at index `1`.
    Script(usize, usize),
    /// Collection to index `0` (before the collection now there; len = last).
    Coll(usize),
}

/// Command lines waiting for a shell to be ready (sent one per prompt).
pub(super) struct Pending {
    id: u32,
    lines: VecDeque<String>,
    since: Instant,
    out: u64,
    quiet: Instant,
    /// The shell reports its prompt (shell integration): wait for it.
    expect_prompt: bool,
}

fn dir() -> std::path::PathBuf {
    store().dir().clone()
}

fn lib() -> Library {
    scripts::get(&dir())
}

fn rows(lib: &Library) -> Vec<Row> {
    let mut v = vec![];
    for (ci, c) in lib.collections.iter().enumerate() {
        v.push(Row::Coll(ci));
        if !c.collapsed {
            v.extend((0..c.scripts.len()).map(|si| Row::Script(ci, si)));
        }
    }
    v
}

/// Where a row dragged to height `y` lands, with the y and x-range of the marker line.
fn drop_target(hits: &[(Hit, R)], drag: Row, y: f32) -> Option<(Drop, f32, R)> {
    let heads: Vec<(usize, R)> = hits.iter().filter_map(|(h, r)| if let Hit::ScHead(c) = h { Some((*c, *r)) } else { None }).collect();
    let rows: Vec<(usize, usize, R)> = hits.iter().filter_map(|(h, r)| if let Hit::ScRow(c, s) = h { Some((*c, *s, *r)) } else { None }).collect();
    // Bottom of each collection's card.
    let bottom = |c: usize| rows.iter().filter(|r| r.0 == c).map(|r| r.2.bottom()).fold(heads.iter().find(|h| h.0 == c).map(|h| h.1.bottom()).unwrap_or(0.0), f32::max);
    match drag {
        Row::Script(..) => {
            if let Some(&(c, s, r)) = rows.iter().find(|(_, _, r)| y >= r.y && y < r.bottom()) {
                let after = y > r.y + r.h / 2.0;
                return Some((Drop::Script(c, s + after as usize), if after { r.bottom() } else { r.y }, r));
            }
            if let Some(&(c, r)) = heads.iter().find(|(_, r)| y >= r.y && y < r.bottom()) {
                return Some((Drop::Script(c, 0), r.bottom(), r));
            }
            None
        }
        Row::Coll(ci) => {
            let &(c, r) = heads.iter().find(|(c, r)| y >= r.y - 6.0 && y < bottom(*c) + 6.0)?;
            if c == ci {
                return None;
            }
            if c < ci {
                Some((Drop::Coll(c), r.y - 6.0, r))
            } else {
                Some((Drop::Coll(c + 1), bottom(c) + 6.0, r))
            }
        }
    }
}

fn mono_fmt(size: f32) -> IDWriteTextFormat {
    gfx::format("Consolas", size, false, Align::Left)
}

/// Same folder, ignoring case and a trailing separator.
fn same_dir(a: &str, b: &str) -> bool {
    let n = |p: &str| p.trim_end_matches(['\\', '/']).replace('/', "\\").to_lowercase();
    n(a) == n(b)
}

/// Command that changes the shell's folder.
fn cd_line(kind: &str, dir: &str) -> String {
    match kind {
        "cmd" => format!("cd /d {}", quote_path(kind, dir)),
        _ => format!("cd {}", quote_path(kind, dir)),
    }
}

/// Separator used to put several lines on one command line (insert without running).
fn join_sep(kind: &str) -> &'static str {
    match kind {
        "cmd" => " & ",
        _ => "; ",
    }
}

/// Byte range of each line of `s` (without the newline).
fn line_ranges(s: &str) -> Vec<(usize, usize)> {
    let mut v = vec![];
    let mut start = 0;
    for (i, c) in s.char_indices() {
        if c == '\n' {
            v.push((start, i));
            start = i + 1;
        }
    }
    v.push((start, s.len()));
    v
}

impl Field {
    /// Insert text that may span lines (multi-line fields).
    fn insert_text(&mut self, s: &str) {
        self.delete_sel();
        let s = s.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        let s: String = s.chars().filter(|c| *c == '\n' || !c.is_control()).collect();
        self.value.insert_str(self.caret, &s);
        self.caret += s.len();
    }

    /// Multi-line navigation: Up/Down between lines, Home/End within a line.
    fn ml_key(&mut self, vk: VIRTUAL_KEY, m: Mods, fmt: &IDWriteTextFormat) -> bool {
        let ranges = line_ranges(&self.value);
        let li = ranges.iter().position(|&(a, b)| self.caret >= a && self.caret <= b).unwrap_or(0);
        let (ls, le) = ranges[li];
        let target = match vk {
            VK_HOME if !m.ctrl => ls,
            VK_END if !m.ctrl => le,
            VK_UP | VK_DOWN => {
                let to = if vk == VK_UP { li.checked_sub(1) } else { (li + 1 < ranges.len()).then_some(li + 1) };
                match to {
                    None => if vk == VK_UP { 0 } else { self.value.len() },
                    Some(t) => {
                        let x = gfx::caret_x(&self.value[ls..le], fmt, self.value[ls..self.caret].encode_utf16().count());
                        let (ts, te) = ranges[t];
                        let line = &self.value[ts..te];
                        let i16 = gfx::hit_index(line, fmt, x);
                        let mut n = 0;
                        let mut b = te;
                        for (i, c) in line.char_indices() {
                            if n >= i16 {
                                b = ts + i;
                                break;
                            }
                            n += c.len_utf16();
                        }
                        b
                    }
                }
            }
            _ => return false,
        };
        if m.shift {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = target;
        true
    }
}

impl Ui {
    pub(super) fn open_scripts(&mut self) {
        self.menu = None;
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Scripts(_))) {
            self.activate(i);
            return;
        }
        self.tabs.push(Tab::Scripts(ScriptsView::default()));
        self.activate(self.tabs.len() - 1);
    }

    fn view(&mut self) -> Option<&mut ScriptsView> {
        match self.tabs.get_mut(self.active) {
            Some(Tab::Scripts(v)) => Some(v),
            _ => None,
        }
    }

    fn editor(&mut self) -> Option<&mut Editor> {
        self.view().and_then(|v| v.edit.as_mut())
    }

    /// The Scripts tab's editor, wherever the tab is (a dropdown may be open over it).
    fn any_editor(&mut self) -> Option<&mut Editor> {
        self.tabs.iter_mut().find_map(|t| match t {
            Tab::Scripts(v) => v.edit.as_mut(),
            _ => None,
        })
    }

    /// Terminal tab that scripts run in: the active one, else the one used last.
    fn target_tab(&self) -> Option<usize> {
        if matches!(self.tabs.get(self.active), Some(Tab::Term(_))) {
            return Some(self.active);
        }
        self.last_term
            .and_then(|id| self.tab_of_session(id))
            .or_else(|| self.tabs.iter().rposition(|t| matches!(t, Tab::Term(_))))
    }

    fn target_cwd(&self) -> Option<String> {
        match self.target_tab().and_then(|i| self.tabs.get(i)) {
            Some(Tab::Term(t)) => t.s.cwd(),
            _ => None,
        }
    }

    fn session_by_id(&self, id: u32) -> Option<Arc<Session>> {
        self.tabs.iter().find_map(|t| match t {
            Tab::Term(t) => t.panes.iter().find(|p| p.s.id == id).map(|p| p.s.clone()),
            _ => None,
        })
    }

    /// Collection a new script goes to: the selected one, the one for the current folder, or the first.
    fn default_coll(&mut self, lib: &Library) -> String {
        let sel = self.view().and_then(|v| v.sel);
        if let Some(Row::Coll(ci) | Row::Script(ci, _)) = sel {
            if let Some(c) = lib.collections.get(ci) {
                return c.id.clone();
            }
        }
        let cwd = self.target_cwd();
        if let Some(cwd) = cwd {
            if let Some(c) = lib.collections.iter().find(|c| c.cwd.as_deref().is_some_and(|d| same_dir(&scripts::expand(d), &cwd))) {
                return c.id.clone();
            }
        }
        lib.collections.first().map(|c| c.id.clone()).unwrap_or_default()
    }

    // ---- running ---------------------------------------------------------------

    pub(super) fn run_script(&mut self, cid: &str, sid: &str, target: Target) {
        let lib = lib();
        let Some((c, s)) = lib.script(cid, sid) else {
            self.toast("That script no longer exists");
            return;
        };
        let r = scripts::resolve(c, s);
        if r.lines.is_empty() {
            self.toast(format!("\"{}\" has no command", r.name));
            return;
        }
        if let Some(d) = &r.cwd {
            if !Path::new(d).is_dir() {
                self.toast(format!("Folder not found: {d}"));
                return;
            }
        }
        let mut note = String::new();
        let mut profile = r.profile.clone();
        if let Some(p) = &profile {
            if !self.profiles().iter().any(|x| &x.id == p) {
                note = " (its shell wasn't found, so the default shell was used)".into();
                profile = None;
            }
        }
        let pane = match target {
            Target::NewTab => None,
            _ => self.target_tab().and_then(|i| match &self.tabs[i] {
                Tab::Term(t) if t.s.alive() => Some((i, t.s.clone())),
                _ => None,
            }),
        };
        match (target, pane) {
            (Target::Insert, Some((i, s))) => {
                self.activate(i);
                if let Some(t) = self.term() {
                    t.scroll = 0;
                }
                let _ = s.write(r.lines.join(join_sep(&s.kind)).as_bytes());
                return;
            }
            (Target::Pane, Some((i, s))) if !s.busy() => {
                let mut lines = r.lines.clone();
                if let Some(d) = &r.cwd {
                    if !s.cwd().is_some_and(|h| same_dir(&h, d)) {
                        lines.insert(0, cd_line(&s.kind, d));
                    }
                }
                self.activate(i);
                if let Some(t) = self.term() {
                    t.scroll = 0;
                }
                self.queue(s.id, lines, &s.kind);
                self.toast(format!("▶ Ran {} from {}", r.name, r.collection));
                return;
            }
            (Target::NewTab, _) => {}
            (Target::Insert, None) => {
                self.toast("Open a terminal first: Insert types the command into the active pane");
                return;
            }
            (_, Some(_)) => note = " (the active pane is busy, so it runs in a new tab)".into(),
            (_, None) => note = " (no terminal open, so it runs in a new tab)".into(),
        }
        let cwd = r.cwd.clone().or_else(|| if store().get().new_tab_inherit_cwd { self.target_cwd() } else { None });
        let Some(mut t) = self.spawn(profile.as_deref(), cwd) else { return };
        t.name = Some(r.name.clone());
        let (id, kind) = (t.s.id, t.s.kind.clone());
        self.insert_tab(self.tabs.len(), t);
        self.queue(id, r.lines, &kind);
        self.toast(format!("▶ Ran {} from {}{note}", r.name, r.collection));
    }

    fn queue(&mut self, id: u32, lines: Vec<String>, kind: &str) {
        let expect_prompt = store().get().shell_integration && matches!(kind, "powershell" | "pwsh" | "cmd" | "git" | "msys2");
        let now = Instant::now();
        self.pending.push(Pending { id, lines: lines.into(), since: now, out: u64::MAX, quiet: now, expect_prompt });
        self.pump_pending();
    }

    /// Send queued lines to shells that are ready: one line per prompt when the shell
    /// reports its prompt, otherwise everything once its startup output has settled.
    pub(super) fn pump_pending(&mut self) {
        let now = Instant::now();
        let mut keep = vec![];
        for mut p in std::mem::take(&mut self.pending) {
            let Some(s) = self.session_by_id(p.id).filter(|s| s.alive()) else { continue };
            let out = s.output.load(Ordering::Relaxed);
            if out != p.out {
                p.out = out;
                p.quiet = now;
            }
            let at = s.term.lock().parser.callbacks().at_prompt;
            let waited = now.duration_since(p.since).as_millis();
            let settled = out > 0 && now.duration_since(p.quiet).as_millis() > 400 && waited > 600;
            let ready = match at {
                Some(true) => true,
                Some(false) => false,
                None if p.expect_prompt => waited > 10_000,
                None => settled || waited > 8000,
            };
            if ready {
                if at.is_some() {
                    if let Some(l) = p.lines.pop_front() {
                        let _ = s.write(format!("{l}\r").as_bytes());
                    }
                } else {
                    let all: Vec<String> = p.lines.drain(..).collect();
                    let _ = s.write(format!("{}\r", all.join("\r")).as_bytes());
                }
            }
            if !p.lines.is_empty() {
                keep.push(p);
            }
        }
        let any = !keep.is_empty();
        self.pending = keep;
        self.acts.push(if any { Act::Timer(TIMER_PENDING, 100) } else { Act::KillTimer(TIMER_PENDING) });
    }

    // ---- editing -----------------------------------------------------------------

    pub(super) fn edit_script(&mut self, cid: Option<String>, sid: Option<String>) {
        let lib = lib();
        let existing = match (&cid, &sid) {
            (Some(c), Some(s)) => lib.script(c, s).map(|(_, s)| s.clone()),
            _ => None,
        };
        let coll = match cid {
            Some(c) if lib.coll(&c).is_some() => c,
            _ => self.default_coll(&lib),
        };
        let s = existing.clone().unwrap_or_default();
        let ed = Editor {
            kind: EditKind::Script(existing.map(|s| s.id)),
            fields: vec![
                Field::new("Name", s.name),
                Field::new("Command", s.command),
                Field::new("Description", s.description),
                Field::new("Folder", s.cwd.unwrap_or_default()),
            ],
            focus: Some(if sid.is_some() { F_CMD } else { F_NAME }),
            orig_coll: coll.clone(),
            coll,
            profile: s.profile,
            error: String::new(),
            scroll: 0.0,
            content_h: 0.0,
        };
        self.open_editor(ed);
    }

    pub(super) fn edit_collection(&mut self, cid: Option<String>) {
        let lib = lib();
        let existing = cid.as_deref().and_then(|c| lib.coll(c)).cloned();
        let (name, folder, profile) = match &existing {
            Some(c) => (c.name.clone(), c.cwd.clone().unwrap_or_default(), c.profile.clone()),
            None => {
                // Start from the current terminal's folder: usually the project being added.
                let cwd = self.target_cwd().unwrap_or_default();
                let name = Path::new(&cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                (name, if cwd.is_empty() { cwd } else { scripts::short(&cwd) }, None)
            }
        };
        let ed = Editor {
            kind: EditKind::Collection(existing.map(|c| c.id)),
            fields: vec![Field::new("Name", name), Field::new("Folder", folder)],
            focus: Some(F_NAME),
            coll: String::new(),
            orig_coll: String::new(),
            profile,
            error: String::new(),
            scroll: 0.0,
            content_h: 0.0,
        };
        self.open_editor(ed);
    }

    fn open_editor(&mut self, mut ed: Editor) {
        if let Some(i) = ed.focus {
            ed.fields[i].select_all();
            if ed.multiline(i) {
                ed.fields[i].anchor = None;
            }
        }
        self.open_scripts();
        self.sctx = None;
        if let Some(v) = self.view() {
            v.edit = Some(ed);
        }
        self.blink_on = true;
    }

    fn save_editor(&mut self) {
        let Some(ed) = self.editor() else { return };
        let v = |i: usize| ed.fields[i].value.trim().to_string();
        let folder_of = |i: usize| {
            let f = v(i);
            (!f.is_empty()).then_some(f)
        };
        let result: Result<(Option<Row>, Option<String>), String> = match &ed.kind {
            EditKind::Script(sid) => {
                let (name, command) = (v(F_NAME), ed.fields[F_CMD].value.trim_end().to_string());
                if name.is_empty() {
                    Err("Give the script a name.".into())
                } else if command.trim().is_empty() {
                    Err("Enter the command to run.".into())
                } else {
                    let cwd = folder_of(F_DIR);
                    let script = scripts::Script {
                        id: sid.clone().unwrap_or_else(scripts::new_id),
                        name,
                        command: command.trim_start_matches(['\r', '\n']).to_string(),
                        description: v(F_DESC),
                        cwd: cwd.clone(),
                        profile: ed.profile.clone(),
                    };
                    let (target, orig, editing) = (ed.coll.clone(), ed.orig_coll.clone(), sid.is_some());
                    scripts::update(&dir(), |lib| {
                        let target = if lib.coll(&target).is_some() {
                            target
                        } else {
                            let c = scripts::Collection { id: scripts::new_id(), name: "General".into(), ..Default::default() };
                            let id = c.id.clone();
                            lib.collections.push(c);
                            id
                        };
                        let mut placed = false;
                        if editing {
                            if let Some(c) = lib.coll_mut(&orig) {
                                if let Some(k) = c.scripts.iter().position(|s| s.id == script.id) {
                                    if orig == target {
                                        c.scripts[k] = script.clone();
                                        placed = true;
                                    } else {
                                        c.scripts.remove(k);
                                    }
                                }
                            }
                        }
                        if !placed {
                            if let Some(c) = lib.coll_mut(&target) {
                                c.scripts.push(script.clone());
                                c.collapsed = false;
                            }
                        }
                        let ci = lib.coll_index(&target).unwrap_or(0);
                        let si = lib.collections[ci].scripts.iter().position(|s| s.id == script.id).unwrap_or(0);
                        Some(Row::Script(ci, si))
                    })
                    .map(|row| (row, cwd))
                }
            }
            EditKind::Collection(cid) => {
                let name = v(F_NAME);
                if name.is_empty() {
                    Err("Give the collection a name.".into())
                } else {
                    let cwd = folder_of(FC_DIR);
                    let (cid, profile) = (cid.clone(), ed.profile.clone());
                    let cwd2 = cwd.clone();
                    scripts::update(&dir(), move |lib| {
                        let ci = match cid.as_deref().and_then(|c| lib.coll_index(c)) {
                            Some(ci) => ci,
                            None => {
                                lib.collections.push(scripts::Collection { id: scripts::new_id(), ..Default::default() });
                                lib.collections.len() - 1
                            }
                        };
                        let c = &mut lib.collections[ci];
                        c.name = name;
                        c.cwd = cwd2;
                        c.profile = profile;
                        Some(Row::Coll(ci))
                    })
                    .map(|row| (row, cwd))
                }
            }
        };
        match result {
            Err(e) => {
                if let Some(ed) = self.editor() {
                    ed.error = e;
                }
            }
            Ok((row, cwd)) => {
                if let Some(v) = self.view() {
                    v.edit = None;
                    v.sel = row;
                    v.reveal = true;
                }
                match cwd.map(|d| scripts::expand(&d)).filter(|d| !Path::new(d).is_dir()) {
                    Some(d) => self.toast(format!("Saved, but the folder doesn't exist: {d}")),
                    None => self.toast("Saved"),
                }
            }
        }
    }

    fn ask_delete(&mut self, row: Row) {
        let lib = lib();
        self.confirm = match row {
            Row::Script(ci, si) => {
                let Some(c) = lib.collections.get(ci) else { return };
                let Some(s) = c.scripts.get(si) else { return };
                Some(Confirm {
                    title: "Delete this script?".into(),
                    body: format!("\"{}\" will be removed from {}.", s.name, c.name),
                    yes: "Delete",
                    danger: true,
                    act: ConfirmAct::DeleteScript(c.id.clone(), s.id.clone()),
                })
            }
            Row::Coll(ci) => {
                let Some(c) = lib.collections.get(ci) else { return };
                let n = c.scripts.len();
                let what = match n {
                    0 => String::new(),
                    1 => " and its script".into(),
                    n => format!(" and its {n} scripts"),
                };
                Some(Confirm {
                    title: "Delete this collection?".into(),
                    body: format!("\"{}\"{what} will be removed.", c.name),
                    yes: "Delete",
                    danger: true,
                    act: ConfirmAct::DeleteCollection(c.id.clone()),
                })
            }
        };
    }

    /// Accepted delete confirmation.
    pub(super) fn delete_item(&mut self, cid: &str, sid: Option<&str>) {
        let r = scripts::update(&dir(), |lib| match sid {
            Some(sid) => {
                if let Some(c) = lib.coll_mut(cid) {
                    c.scripts.retain(|s| s.id != sid);
                }
            }
            None => lib.collections.retain(|c| c.id != cid),
        });
        if let Some(v) = self.tabs.iter_mut().find_map(|t| if let Tab::Scripts(v) = t { Some(v) } else { None }) {
            v.edit = None;
            v.sel = None;
        }
        self.toast(match r {
            Ok(()) => "Deleted".to_string(),
            Err(e) => e,
        });
    }

    fn report(&mut self, r: Result<(), String>) {
        if let Err(e) = r {
            self.toast(e);
        }
    }

    /// Move a row up or down among its siblings.
    fn move_row(&mut self, row: Row, d: i32) {
        let lib = lib();
        let new = match row {
            Row::Coll(ci) => {
                let to = ci as i64 + d as i64;
                if to < 0 || to as usize >= lib.collections.len() {
                    return;
                }
                let to = to as usize;
                let r = scripts::update(&dir(), |l| l.collections.swap(ci, to));
                self.report(r);
                Row::Coll(to)
            }
            Row::Script(ci, si) => {
                let n = lib.collections.get(ci).map(|c| c.scripts.len()).unwrap_or(0);
                let to = si as i64 + d as i64;
                if to < 0 || to as usize >= n {
                    return;
                }
                let to = to as usize;
                let r = scripts::update(&dir(), |l| l.collections[ci].scripts.swap(si, to));
                self.report(r);
                Row::Script(ci, to)
            }
        };
        if let Some(v) = self.view() {
            v.sel = Some(new);
            v.reveal = true;
        }
    }

    fn toggle_collapse(&mut self, ci: usize) {
        let r = scripts::update(&dir(), |l| {
            if let Some(c) = l.collections.get_mut(ci) {
                c.collapsed = !c.collapsed;
            }
        });
        self.report(r);
    }

    /// Move the script picked with "Move to…" into collection `to`.
    pub(super) fn move_script_to(&mut self, to: &str) {
        let Some((from, sid)) = self.tabs.iter_mut().find_map(|t| if let Tab::Scripts(v) = t { v.moving.take() } else { None }) else {
            return;
        };
        let r = scripts::update(&dir(), |l| {
            let Some(k) = l.coll(&from).and_then(|c| c.scripts.iter().position(|s| s.id == sid)) else { return None };
            let s = l.coll_mut(&from)?.scripts.remove(k);
            let c = l.coll_mut(to)?;
            c.scripts.push(s);
            c.collapsed = false;
            let ci = l.coll_index(to)?;
            Some(Row::Script(ci, l.collections[ci].scripts.len() - 1))
        });
        match r {
            Ok(row) => {
                if let Some(v) = self.view() {
                    v.sel = row;
                    v.reveal = true;
                }
            }
            Err(e) => self.toast(e),
        }
    }

    fn ids(lib: &Library, row: Row) -> Option<(String, Option<String>)> {
        match row {
            Row::Coll(ci) => Some((lib.collections.get(ci)?.id.clone(), None)),
            Row::Script(ci, si) => {
                let c = lib.collections.get(ci)?;
                Some((c.id.clone(), Some(c.scripts.get(si)?.id.clone())))
            }
        }
    }

    pub(super) fn open_scripts_json(&mut self) {
        let path = dir().join("scripts.json");
        if !path.exists() {
            let r = scripts::save(&dir(), &Library::default());
            self.report(r);
        }
        self.acts.push(Act::OpenUrl(path.to_string_lossy().into_owned()));
    }

    // ---- context menu --------------------------------------------------------------

    fn sctx_items(&self, row: Row) -> Vec<Option<(u8, &'static str, &'static str)>> {
        let many = lib().collections.len() > 1;
        match row {
            Row::Script(..) => {
                let mut v = vec![
                    Some((SC_RUN_TAB, "Run in new tab", "Enter")),
                    Some((SC_RUN_PANE, "Run in active pane", "Shift+Enter")),
                    Some((SC_INSERT, "Insert without running", "Ctrl+Enter")),
                    None,
                    Some((SC_EDIT, "Edit…", "F2")),
                    Some((SC_DUP, "Duplicate", "")),
                ];
                if many {
                    v.push(Some((SC_MOVE_TO, "Move to…", "")));
                }
                v.extend([
                    Some((SC_UP, "Move up", "Alt+Up")),
                    Some((SC_DOWN, "Move down", "Alt+Down")),
                    Some((SC_COPY, "Copy command", "")),
                    None,
                    Some((SC_DELETE, "Delete", "Del")),
                ]);
                v
            }
            Row::Coll(_) => vec![
                Some((SC_ADD_HERE, "New script here", "Ctrl+N")),
                Some((SC_EDIT, "Edit collection…", "F2")),
                Some((SC_UP, "Move up", "Alt+Up")),
                Some((SC_DOWN, "Move down", "Alt+Down")),
                None,
                Some((SC_DELETE, "Delete collection", "Del")),
            ],
        }
    }

    pub(super) fn open_sctx(&mut self, row: Row, x: f32, y: f32) {
        self.menu = None;
        self.ctx = None;
        if let Some(v) = self.view() {
            v.sel = Some(row);
        }
        self.sctx = Some(SCtx { row, x, y });
    }

    pub(super) fn sctx_run(&mut self, id: u8) {
        let Some(c) = self.sctx.take() else { return };
        let lib = lib();
        let Some((cid, sid)) = Self::ids(&lib, c.row) else { return };
        let anchor = self.hits.iter().find(|(h, _)| *h == Hit::ScCtxItem(id)).map(|(_, r)| *r).unwrap_or_default();
        match (id, sid) {
            (SC_RUN_TAB, Some(sid)) => self.run_script(&cid, &sid, Target::NewTab),
            (SC_RUN_PANE, Some(sid)) => self.run_script(&cid, &sid, Target::Pane),
            (SC_INSERT, Some(sid)) => self.run_script(&cid, &sid, Target::Insert),
            (SC_EDIT, Some(sid)) => self.edit_script(Some(cid), Some(sid)),
            (SC_EDIT, None) => self.edit_collection(Some(cid)),
            (SC_ADD_HERE, None) => self.edit_script(Some(cid), None),
            (SC_DUP, Some(sid)) => {
                let r = scripts::update(&dir(), |l| {
                    let ci = l.coll_index(&cid)?;
                    let k = l.collections[ci].scripts.iter().position(|s| s.id == sid)?;
                    let mut s = l.collections[ci].scripts[k].clone();
                    s.id = scripts::new_id();
                    s.name = format!("{} copy", s.name);
                    l.collections[ci].scripts.insert(k + 1, s);
                    Some(Row::Script(ci, k + 1))
                });
                match r {
                    Ok(row) => {
                        if let Some(v) = self.view() {
                            v.sel = row;
                        }
                    }
                    Err(e) => self.toast(e),
                }
            }
            (SC_MOVE_TO, Some(sid)) => {
                if let Some(v) = self.view() {
                    v.moving = Some((cid, sid));
                }
                self.open_pick(Pick::MoveTo, anchor, None);
            }
            (SC_COPY, Some(sid)) => {
                if let Some((_, s)) = lib.script(&cid, &sid) {
                    self.copy_text(Some(s.command.clone()));
                    self.toast("Command copied");
                }
            }
            (SC_UP, _) => self.move_row(c.row, -1),
            (SC_DOWN, _) => self.move_row(c.row, 1),
            (SC_DELETE, _) => self.ask_delete(c.row),
            _ => {}
        }
    }

    pub(super) fn paint_sctx(&mut self, cv: &Canvas) {
        let Some(c) = self.sctx else { return };
        let items = self.sctx_items(c.row);
        let (w, h) = self.size;
        let n_items = items.iter().filter(|i| i.is_some()).count() as f32;
        let n_sep = items.len() as f32 - n_items;
        let mh = 6.0 + n_items * CTX_ITEM + n_sep * 9.0 + 6.0;
        let x = cv.snap(c.x.min(w - CTX_W - 4.0).max(4.0));
        let y = cv.snap(c.y.min(h - mh - 4.0).max(4.0));
        let r = R::new(x, y, CTX_W, mh);
        for i in 0..6 {
            let s = 3.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 3.0, r.y + 8.0 - s + 3.0, r.w + 2.0 * s - 6.0, r.h + 2.0 * s - 6.0), 8.0 + s, C(0, 0.07));
        }
        cv.round(r, 8.0, C::rgb(th().surface));
        cv.stroke_round(r, 8.0, C::rgb(th().border), 1.0);
        let ui13 = gfx::ui(13.0);
        let hint_fmt = gfx::format("Segoe UI", 11.0, false, Align::Right);
        let mut hits = vec![(Hit::ScCtxBox, r)];
        let mut cy = r.y + 6.0;
        for it in items {
            let Some((id, label, hint)) = it else {
                cv.fill(R::new(r.x + 10.0, cy + 4.0, r.w - 20.0, 1.0), C::rgb(th().border));
                cy += 9.0;
                continue;
            };
            let ir = R::new(r.x + 6.0, cy, r.w - 12.0, CTX_ITEM);
            if self.hover == Hit::ScCtxItem(id) {
                cv.round(ir, 5.0, C::rgb(th().surface2));
            }
            let fg = if id == SC_DELETE { DANGER } else { th().text };
            cv.text(label, &ui13, R::new(ir.x + 10.0, ir.y, ir.w - 20.0, CTX_ITEM), C::rgb(fg));
            if !hint.is_empty() {
                cv.text(hint, &hint_fmt, R::new(ir.x, ir.y, ir.w - 10.0, CTX_ITEM), C::rgb(th().muted));
            }
            hits.push((Hit::ScCtxItem(id), ir));
            cy += CTX_ITEM;
        }
        self.hits.extend(hits);
    }

    // ---- palette / dropdowns --------------------------------------------------------

    /// "Run:" entries for the command palette; collections for the current folder first.
    pub(super) fn script_entries(&self) -> Vec<MenuEntry> {
        let lib = lib();
        let cwd = self.target_cwd();
        let here = |c: &scripts::Collection| match (&c.cwd, &cwd) {
            (Some(d), Some(w)) => same_dir(&scripts::expand(d), w),
            _ => false,
        };
        let mut colls: Vec<&scripts::Collection> = lib.collections.iter().collect();
        colls.sort_by_key(|c| !here(c));
        let mut v = vec![];
        for c in colls {
            for s in &c.scripts {
                v.push(MenuEntry {
                    label: format!("Run: {} › {}", c.name, s.name),
                    glyph: "▶",
                    hint: (!s.description.is_empty()).then(|| ellipsize(&s.description, 44)),
                    exe: None,
                    action: MenuAction::RunScript(c.id.clone(), s.id.clone()),
                });
            }
        }
        v
    }

    pub(super) fn script_pick_entries(&mut self, pick: Pick) -> Vec<MenuEntry> {
        let lib = lib();
        let check = |on: bool| if on { "✓" } else { "" };
        let e = |label: String, on: bool, action: MenuAction| MenuEntry { label, glyph: check(on), hint: None, exe: None, action };
        let mut v = vec![];
        match pick {
            Pick::EdColl => {
                let cur = self.any_editor().map(|e| e.coll.clone()).unwrap_or_default();
                for c in &lib.collections {
                    v.push(e(c.name.clone(), c.id == cur, MenuAction::EdColl(c.id.clone())));
                }
                if lib.collections.is_empty() {
                    v.push(e("General (new)".into(), true, MenuAction::EdColl(String::new())));
                }
            }
            Pick::EdShell => {
                let (cur, inherit) = match self.any_editor() {
                    Some(ed) => (ed.profile.clone(), matches!(ed.kind, EditKind::Script(_)).then(|| ed.coll.clone())),
                    None => (None, None),
                };
                v.push(e(self.inherited_shell(inherit.as_deref()), cur.is_none(), MenuAction::EdShell(None)));
                for p in self.profiles().clone() {
                    v.push(e(p.name.clone(), cur.as_deref() == Some(&p.id), MenuAction::EdShell(Some(p.id.clone()))));
                }
            }
            Pick::MoveTo => {
                let from = self.tabs.iter().find_map(|t| if let Tab::Scripts(v) = t { v.moving.clone() } else { None });
                for c in &lib.collections {
                    if from.as_ref().is_some_and(|(f, _)| *f == c.id) {
                        continue;
                    }
                    v.push(e(c.name.clone(), false, MenuAction::MoveScript(c.id.clone())));
                }
            }
            _ => {}
        }
        v
    }

    /// Label for "no shell chosen": the collection's shell (scripts) or the default shell.
    fn inherited_shell(&mut self, coll: Option<&str>) -> String {
        let profiles = self.profiles().clone();
        let name = |id: &str| profiles.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| id.to_string());
        if let Some(cid) = coll {
            if let Some(p) = lib().coll(cid).and_then(|c| c.profile.clone()) {
                return format!("Collection's ({})", name(&p));
            }
        }
        let s = store().get();
        let def = profiles::find(&s, None).map(|p| p.name).unwrap_or_else(|| "none found".into());
        if coll.is_some() {
            format!("Collection's (default: {def})")
        } else {
            format!("Default shell ({def})")
        }
    }

    // ---- text fields -----------------------------------------------------------------

    pub(super) fn field_ref(&self, t: FieldTarget) -> Option<&Field> {
        match t {
            FieldTarget::Settings(i) => match self.tabs.get(self.active) {
                Some(Tab::Settings(f)) => f.fields.get(i),
                _ => None,
            },
            FieldTarget::Editor(i) => match self.tabs.get(self.active) {
                Some(Tab::Scripts(v)) => v.edit.as_ref().and_then(|e| e.fields.get(i)),
                _ => None,
            },
            FieldTarget::Rename => self.rename.as_ref().map(|(_, f)| f),
            FieldTarget::Query => self.menu.as_ref().map(|m| &m.query),
            FieldTarget::Find => self.find.as_ref().map(|f| &f.field),
        }
    }

    /// UTF-16 position in a field under the mouse.
    pub(super) fn field_hit16(&self, t: FieldTarget, x: f32, y: f32) -> usize {
        let Some(f) = self.field_ref(t) else { return 0 };
        let ox = self.field_origin(t);
        let multi = matches!(t, FieldTarget::Editor(F_CMD))
            && matches!(self.tabs.get(self.active), Some(Tab::Scripts(v)) if v.edit.as_ref().is_some_and(|e| e.multiline(F_CMD)));
        if !multi {
            return gfx::hit_index(&f.value, &gfx::ui(13.0), x - ox);
        }
        let top = self.hits.iter().find(|(h, _)| *h == Hit::EdField(F_CMD)).map(|(_, r)| r.y + 6.0).unwrap_or(0.0);
        let ranges = line_ranges(&f.value);
        let li = (((y - top) / LINE_H).floor().max(0.0) as usize).min(ranges.len() - 1);
        let (a, b) = ranges[li];
        let before = f.value[..a].encode_utf16().count();
        before + gfx::hit_index(&f.value[a..b], &mono_fmt(13.0), x - ox)
    }

    // ---- input -----------------------------------------------------------------------

    /// Mouse down in the Scripts tab (focus editor fields).
    pub(super) fn scripts_mouse_down(&mut self, hit: Hit, x: f32, y: f32) {
        let Some(ed) = self.editor() else { return };
        match hit {
            Hit::EdField(i) => {
                if ed.focus != Some(i) {
                    if let Some(o) = ed.focus.and_then(|o| ed.fields.get_mut(o)) {
                        o.anchor = None;
                    }
                    ed.focus = Some(i);
                }
                self.field_click(FieldTarget::Editor(i), x, y);
            }
            _ => {
                if let Some(o) = ed.focus.take().and_then(|o| ed.fields.get_mut(o)) {
                    o.anchor = None;
                }
            }
        }
    }

    /// Clicks on Scripts tab controls. True if handled.
    pub(super) fn scripts_mouse_up(&mut self, button: u8, hit: Hit, x: f32, y: f32) -> bool {
        let m = Mods::now();
        let run_target = if m.shift { Target::Pane } else if m.ctrl { Target::Insert } else { Target::NewTab };
        let lib = lib();
        let sid = |ci: usize, si: usize| lib.collections.get(ci).and_then(|c| Some((c.id.clone(), c.scripts.get(si)?.id.clone())));
        match (button, hit) {
            (0, Hit::ScAddScript) => self.edit_script(None, None),
            (0, Hit::ScAddColl) => self.edit_collection(None),
            (0, Hit::ScOpenJson) => self.open_scripts_json(),
            (0, Hit::ScHead(ci)) => {
                if let Some(v) = self.view() {
                    v.sel = Some(Row::Coll(ci));
                }
                self.toggle_collapse(ci);
            }
            (0 | 2, Hit::ScMore(ci)) | (2, Hit::ScHead(ci)) => self.open_sctx(Row::Coll(ci), x, y),
            (0, Hit::ScRow(ci, si) | Hit::ScPlay(ci, si)) => {
                if let Some(v) = self.view() {
                    v.sel = Some(Row::Script(ci, si));
                }
                if let Some((c, s)) = sid(ci, si) {
                    self.run_script(&c, &s, run_target);
                }
            }
            (0, Hit::ScDots(ci, si)) | (2, Hit::ScRow(ci, si) | Hit::ScPlay(ci, si) | Hit::ScDots(ci, si)) => {
                self.open_sctx(Row::Script(ci, si), x, y)
            }
            (0, Hit::EdSave) => self.save_editor(),
            (0, Hit::EdCancel) => {
                if let Some(v) = self.view() {
                    v.edit = None;
                }
            }
            (0, Hit::EdDelete) => {
                let row = match self.editor().map(|e| (&e.kind, e.orig_coll.clone())) {
                    Some((EditKind::Script(Some(s)), c)) => {
                        let s = s.clone();
                        lib.coll_index(&c).and_then(|ci| Some(Row::Script(ci, lib.collections[ci].scripts.iter().position(|x| x.id == s)?)))
                    }
                    Some((EditKind::Collection(Some(c)), _)) => lib.coll_index(c).map(Row::Coll),
                    _ => None,
                };
                if let Some(row) = row {
                    self.ask_delete(row);
                }
            }
            (0, Hit::EdColl) | (0, Hit::EdShell) => {
                let pick = if hit == Hit::EdColl { Pick::EdColl } else { Pick::EdShell };
                let r = self.hits.iter().find(|(h, _)| *h == hit).map(|(_, r)| *r).unwrap_or_default();
                self.open_pick(pick, r, self.pick_at_down);
            }
            _ => return false,
        }
        true
    }

    pub(super) fn scripts_wheel(&mut self, notches: f32) {
        if let Some(v) = self.view() {
            match &mut v.edit {
                Some(e) => e.scroll -= notches * 48.0,
                None => v.scroll -= notches * 48.0,
            }
        }
    }

    pub(super) fn scripts_paste(&mut self, text: &str) {
        let Some(ed) = self.editor() else { return };
        let Some(i) = ed.focus else { return };
        if ed.multiline(i) {
            ed.fields[i].insert_text(text);
        } else {
            ed.fields[i].insert(text.lines().next().unwrap_or(""));
        }
    }

    pub(super) fn scripts_char(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        if let Some(ed) = self.editor() {
            if let Some(i) = ed.focus {
                ed.fields[i].insert(&c.to_string());
            }
        }
    }

    /// Keys in the Scripts tab. True if handled.
    pub(super) fn scripts_key(&mut self, vk: VIRTUAL_KEY, m: Mods) -> bool {
        if self.editor().is_some() {
            return self.editor_key(vk, m);
        }
        let lib = lib();
        let rows = rows(&lib);
        let letter = |c: u8| vk.0 == c as u16;
        let Some(v) = self.view() else { return false };
        let cur = v.sel.and_then(|s| rows.iter().position(|r| *r == s));
        let sel = cur.map(|i| rows[i]);
        let set = |ui: &mut Ui, r: Option<Row>| {
            if let Some(v) = ui.view() {
                v.sel = r;
                v.reveal = true;
            }
        };
        match vk {
            VK_UP | VK_DOWN if m.alt && !m.ctrl => {
                if let Some(r) = sel {
                    self.move_row(r, if vk == VK_UP { -1 } else { 1 });
                }
            }
            VK_DOWN | VK_UP | VK_HOME | VK_END | VK_NEXT | VK_PRIOR => {
                if rows.is_empty() {
                    return true;
                }
                let last = rows.len() - 1;
                let i = match (vk, cur) {
                    (VK_HOME, _) => 0,
                    (VK_END, _) => last,
                    (VK_DOWN, None) | (VK_NEXT, None) => 0,
                    (VK_UP, None) | (VK_PRIOR, None) => last,
                    (VK_DOWN, Some(i)) => (i + 1).min(last),
                    (VK_NEXT, Some(i)) => (i + 8).min(last),
                    (VK_PRIOR, Some(i)) => i.saturating_sub(8),
                    (_, Some(i)) => i.saturating_sub(1),
                    (_, None) => 0,
                };
                set(self, Some(rows[i]));
            }
            VK_RIGHT => match sel {
                Some(Row::Coll(ci)) if lib.collections[ci].collapsed => self.toggle_collapse(ci),
                Some(Row::Coll(ci)) if !lib.collections[ci].scripts.is_empty() => set(self, Some(Row::Script(ci, 0))),
                _ => {}
            },
            VK_LEFT => match sel {
                Some(Row::Coll(ci)) if !lib.collections[ci].collapsed => self.toggle_collapse(ci),
                Some(Row::Script(ci, _)) => set(self, Some(Row::Coll(ci))),
                _ => {}
            },
            VK_RETURN => match sel {
                Some(Row::Script(ci, si)) => {
                    let c = &lib.collections[ci];
                    let target = if m.shift { Target::Pane } else if m.ctrl { Target::Insert } else { Target::NewTab };
                    self.run_script(&c.id, &c.scripts[si].id, target);
                }
                Some(Row::Coll(ci)) => self.toggle_collapse(ci),
                None => return false,
            },
            VK_F2 => match sel.and_then(|r| Self::ids(&lib, r)) {
                Some((c, Some(s))) => self.edit_script(Some(c), Some(s)),
                Some((c, None)) => self.edit_collection(Some(c)),
                None => {}
            },
            VK_DELETE => {
                if let Some(r) = sel {
                    self.ask_delete(r);
                }
            }
            VK_APPS => {
                if let Some(r) = sel {
                    let hit = match r {
                        Row::Coll(ci) => Hit::ScHead(ci),
                        Row::Script(ci, si) => Hit::ScRow(ci, si),
                    };
                    let rect = self.hits.iter().find(|(h, _)| *h == hit).map(|(_, r)| *r).unwrap_or_default();
                    self.open_sctx(r, rect.x + 40.0, rect.bottom() - 6.0);
                }
            }
            _ if m.ctrl && !m.alt && !m.shift && letter(b'N') => {
                let cid = sel.and_then(|r| Self::ids(&lib, r)).map(|(c, _)| c);
                self.edit_script(cid, None);
            }
            _ => return false,
        }
        true
    }

    fn editor_key(&mut self, vk: VIRTUAL_KEY, m: Mods) -> bool {
        let letter = |c: u8| vk.0 == c as u16;
        let Some(ed) = self.editor() else { return false };
        let focus = ed.focus;
        let multi = focus.is_some_and(|i| ed.multiline(i));
        match vk {
            VK_ESCAPE => {
                if let Some(v) = self.view() {
                    v.edit = None;
                }
                return true;
            }
            VK_TAB => {
                let n = ed.fields.len();
                let next = match (focus, m.shift) {
                    (None, false) => 0,
                    (None, true) => n - 1,
                    (Some(i), false) => (i + 1) % n,
                    (Some(i), true) => (i + n - 1) % n,
                };
                if let Some(o) = focus.and_then(|o| ed.fields.get_mut(o)) {
                    o.anchor = None;
                }
                ed.focus = Some(next);
                if !ed.multiline(next) {
                    ed.fields[next].select_all();
                }
                return true;
            }
            VK_RETURN if m.ctrl || !multi => {
                self.save_editor();
                return true;
            }
            _ if m.ctrl && !m.alt && letter(b'S') => {
                self.save_editor();
                return true;
            }
            _ => {}
        }
        let Some(i) = focus else { return false };
        let f = &mut ed.fields[i];
        if multi {
            if vk == VK_RETURN {
                f.insert_text("\n");
                return true;
            }
            if f.ml_key(vk, m, &mono_fmt(13.0)) {
                return true;
            }
        }
        let mut copy = None;
        let handled = f.key(vk, m, &mut copy);
        self.copy_text(copy);
        handled
    }

    /// "Save command as script…": the selection in tab `i`, else the last command typed there.
    pub(super) fn save_command_as_script(&mut self, i: usize) {
        let Some(Tab::Term(t)) = self.tabs.get_mut(i) else { return };
        let sel = t.sel.filter(|s| !s.is_empty()).map(|sel| extract(&mut t.s.term.lock(), sel));
        let cmd = sel.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| t.s.term.lock().parser.callbacks().last_cmd.clone());
        let name: String = cmd.split_whitespace().take(3).collect::<Vec<_>>().join(" ").chars().take(40).collect();
        self.edit_script(None, None);
        if let Some(ed) = self.editor() {
            ed.fields[F_NAME] = Field::new("Name", name);
            ed.fields[F_NAME].select_all();
            ed.fields[F_CMD] = Field::new("Command", cmd);
            ed.focus = Some(F_NAME);
        }
    }

    /// `caret.exe --run "Collection/Script"` (or just "Script"); names ignore case.
    pub(super) fn run_named(&mut self, spec: &str) {
        let lib = lib();
        let (cn, sn) = match spec.split_once('/') {
            Some((c, s)) => (Some(c.trim().to_lowercase()), s.trim().to_lowercase()),
            None => (None, spec.trim().to_lowercase()),
        };
        let found = lib.collections.iter().filter(|c| cn.as_ref().is_none_or(|n| c.name.trim().to_lowercase() == *n)).find_map(|c| {
            c.scripts.iter().find(|s| s.name.trim().to_lowercase() == sn).map(|s| (c.id.clone(), s.id.clone()))
        });
        match found {
            Some((c, s)) => self.run_script(&c, &s, Target::NewTab),
            None => self.toast(format!("No saved script named \"{spec}\"")),
        }
    }

    pub(super) fn scripts_drag_start(&mut self, hit: Hit, x: f32, y: f32) {
        let row = match hit {
            Hit::ScRow(c, s) | Hit::ScPlay(c, s) => Row::Script(c, s),
            Hit::ScHead(c) => Row::Coll(c),
            _ => return,
        };
        if matches!(self.tabs.get(self.active), Some(Tab::Scripts(v)) if v.edit.is_none()) {
            self.sdrag = Some(SDrag { row, start: (x, y), moved: false });
            self.acts.push(Act::Capture(true));
        }
    }

    /// Mouse moved while a row may be dragged. True if it is being dragged.
    pub(super) fn scripts_drag_move(&mut self, x: f32, y: f32) -> bool {
        let Some(d) = &mut self.sdrag else { return false };
        if !d.moved && (x - d.start.0).abs().max((y - d.start.1).abs()) < 6.0 {
            return false;
        }
        d.moved = true;
        true
    }

    /// Mouse released: drop a dragged row. True if a drag happened (the click is used up).
    pub(super) fn scripts_drag_end(&mut self, y: f32) -> bool {
        let Some(d) = self.sdrag.take() else { return false };
        self.acts.push(Act::Capture(false));
        if !d.moved {
            return false;
        }
        let Some((drop, ..)) = drop_target(&self.hits, d.row, y) else { return true };
        let r = scripts::update(&dir(), |l| match (d.row, drop) {
            (Row::Script(ci, si), Drop::Script(cj, mut at)) => {
                if ci >= l.collections.len() || si >= l.collections[ci].scripts.len() || cj >= l.collections.len() {
                    return None;
                }
                let s = l.collections[ci].scripts.remove(si);
                if ci == cj && at > si {
                    at -= 1;
                }
                let at = at.min(l.collections[cj].scripts.len());
                l.collections[cj].scripts.insert(at, s);
                l.collections[cj].collapsed = false;
                Some(Row::Script(cj, at))
            }
            (Row::Coll(ci), Drop::Coll(mut at)) => {
                if ci >= l.collections.len() {
                    return None;
                }
                let c = l.collections.remove(ci);
                if at > ci {
                    at -= 1;
                }
                let at = at.min(l.collections.len());
                l.collections.insert(at, c);
                Some(Row::Coll(at))
            }
            _ => None,
        });
        match r {
            Ok(row) => {
                if let Some(v) = self.view() {
                    v.sel = row;
                }
            }
            Err(e) => self.toast(e),
        }
        true
    }

    // ---- folder-scripts dropdown -----------------------------------------------------------

    /// Scripts whose folder is the focused pane's folder or contains it, closest folder first.
    pub(super) fn folder_scripts(&self) -> Vec<(String, String)> {
        let Some(cwd) = self.active_cwd() else { return vec![] };
        let lib = lib();
        let mut v: Vec<(usize, usize, usize, String, String)> = vec![];
        for (ci, c) in lib.collections.iter().enumerate() {
            for (si, s) in c.scripts.iter().enumerate() {
                let dir = s.cwd.as_deref().or(c.cwd.as_deref()).map(str::trim).filter(|d| !d.is_empty());
                if let Some(dir) = dir.map(scripts::expand) {
                    if under(&cwd, &dir) {
                        v.push((dir.len(), ci, si, c.id.clone(), s.id.clone()));
                    }
                }
            }
        }
        v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        v.into_iter().map(|e| (e.3, e.4)).collect()
    }

    pub(super) fn toggle_fdrop(&mut self) {
        if self.fdrop.take().is_some() {
            return;
        }
        let items = self.folder_scripts();
        if items.is_empty() {
            return;
        }
        self.menu = None;
        self.ctx = None;
        self.sctx = None;
        self.fdrop = Some(FDrop { items, sel: 0, top: 0 });
    }

    fn fdrop_run(&mut self, i: usize, m: Mods) {
        let Some(d) = self.fdrop.take() else { return };
        let Some((c, s)) = d.items.get(i).cloned() else { return };
        let target = if m.shift { Target::Pane } else if m.ctrl { Target::Insert } else { Target::NewTab };
        self.run_script(&c, &s, target);
    }

    /// Keys while the dropdown is open. True if handled (other keys close it).
    pub(super) fn fdrop_key(&mut self, vk: VIRTUAL_KEY, m: Mods) -> bool {
        let Some(d) = &mut self.fdrop else { return false };
        let last = d.items.len().saturating_sub(1);
        match vk {
            VK_ESCAPE => self.fdrop = None,
            VK_DOWN => d.sel = (d.sel + 1).min(last),
            VK_UP => d.sel = d.sel.saturating_sub(1),
            VK_HOME => d.sel = 0,
            VK_END => d.sel = last,
            VK_NEXT => d.sel = (d.sel + 6).min(last),
            VK_PRIOR => d.sel = d.sel.saturating_sub(6),
            VK_RETURN => {
                let i = d.sel;
                self.fdrop_run(i, m);
            }
            _ => {
                self.fdrop = None;
                return false;
            }
        }
        true
    }

    pub(super) fn fdrop_wheel(&mut self, delta: i32) {
        if let Some(d) = &mut self.fdrop {
            let last = d.items.len().saturating_sub(1);
            d.sel = if delta > 0 { d.sel.saturating_sub(1) } else { (d.sel + 1).min(last) };
        }
    }

    pub(super) fn fdrop_click(&mut self, hit: Hit) {
        match hit {
            Hit::FdItem(i) => self.fdrop_run(i, Mods::now()),
            Hit::FdOpen => {
                self.fdrop = None;
                self.open_scripts();
            }
            _ => {}
        }
    }

    /// The button at the left of the tab bar; returns its width.
    pub(super) fn paint_fd_button(&mut self, cv: &Canvas, x: f32, y: f32) -> f32 {
        let on = !self.folder_scripts().is_empty();
        let open = self.fdrop.is_some();
        let w = 28.0;
        let r = R::new(cv.snap(x), y, w, 28.0);
        let hov = on && matches!(self.hover, Hit::FdBtn);
        if open || hov {
            cv.round(r, 6.0, C::rgb(th().surface2));
        }
        let fg = if on { C::rgb(th().accent) } else { C(th().muted, 0.45) };
        cv.play(r, 11.0, fg);
        if on {
            self.hits.push((Hit::FdBtn, r));
        } else {
            self.hits.push((Hit::FdOff, r));
            let why = match self.active_cwd() {
                Some(d) => format!("No saved scripts for {d}"),
                None => "Scripts for the current folder show here (needs folder tracking)".to_string(),
            };
            self.tip_zones.push((r, why));
        }
        // Divider between the button and the tabs.
        cv.fill(R::new(r.right() + 4.0, r.y + 5.0, 1.0, 18.0), C::rgb(th().border));
        w + 9.0
    }

    pub(super) fn paint_fdrop(&mut self, cv: &Canvas) {
        let Some(d) = &self.fdrop else { return };
        let lib = lib();
        let (w, h) = self.size;
        // Rows: (collection header?, item index).
        let mut rows: Vec<(Option<usize>, Option<usize>)> = vec![];
        let mut last_coll = None;
        for (i, (c, _)) in d.items.iter().enumerate() {
            let ci = lib.coll_index(c);
            if ci != last_coll {
                rows.push((ci, None));
                last_coll = ci;
            }
            rows.push((None, Some(i)));
        }
        let row_h = |r: &(Option<usize>, Option<usize>)| if r.1.is_some() { FD_ROW } else { FD_HEAD };
        let foot = 9.0 + 28.0;
        let limit = h - 40.0 - 12.0 - 12.0 - foot;
        // Keep the selection visible: drop rows from the top until it fits.
        let sel_row = rows.iter().position(|r| r.1 == Some(d.sel)).unwrap_or(0);
        let mut first = rows.iter().position(|r| r.1 == Some(d.top)).map(|p| p.saturating_sub(1)).unwrap_or(0).min(sel_row);
        while first < sel_row && rows[first..=sel_row].iter().map(row_h).sum::<f32>() > limit {
            first += 1;
        }
        let mut shown = vec![];
        let mut used = 0.0;
        for r in &rows[first..] {
            if used + row_h(r) > limit && !shown.is_empty() {
                break;
            }
            used += row_h(r);
            shown.push(*r);
        }
        let new_top = shown.iter().find_map(|r| r.1).unwrap_or(0);
        let mw = FD_W.min(w - 12.0);
        let r = R::new(7.0, 40.0, mw, 6.0 + used + foot + 6.0);
        for i in 0..8 {
            let s = 4.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 4.0, r.y + 12.0 - s + 4.0, r.w + 2.0 * s - 8.0, r.h + 2.0 * s - 8.0), 10.0 + s, C(0, 0.07));
        }
        cv.round(r, 10.0, C::rgb(th().surface));
        cv.stroke_round(r, 10.0, C::rgb(th().border), 1.0);
        let ui12 = gfx::ui(12.0);
        let bold13 = gfx::format("Segoe UI", 13.0, true, Align::Left);
        let bold12 = gfx::format("Segoe UI", 12.0, true, Align::Left);
        let mono = gfx::format("Consolas", 11.5, false, Align::Right);
        let mut hits = vec![(Hit::FdBox, r)];
        let mut y = r.y + 6.0;
        let sel = d.sel;
        for row in shown {
            match row {
                (ci, None) => {
                    let Some(c) = ci.and_then(|ci| lib.collections.get(ci)) else {
                        y += FD_HEAD;
                        continue;
                    };
                    let nw = gfx::measure(&c.name, &bold12).ceil().min(r.w * 0.5);
                    cv.text(&c.name, &bold12, R::new(r.x + 16.0, y + 4.0, nw, 20.0), C::rgb(th().text));
                    if let Some(dir) = &c.cwd {
                        let t = scripts::short(&scripts::expand(dir));
                        let f = mono_fmt(11.0);
                        let cw = (gfx::measure(&t, &f).ceil() + 12.0).min(r.right() - 16.0 - (r.x + 16.0 + nw + 8.0));
                        if cw > 30.0 {
                            let cr = R::new(r.x + 16.0 + nw + 8.0, y + 6.0, cw, 17.0);
                            cv.round(cr, 4.0, C::rgb(th().bg));
                            cv.stroke_round(cr, 4.0, C::rgb(th().border), 1.0);
                            cv.text(&t, &f, R::new(cr.x + 6.0, cr.y, cr.w - 12.0, cr.h), C::rgb(th().muted));
                        }
                    }
                    y += FD_HEAD;
                }
                (_, Some(i)) => {
                    let Some((_, s)) = d.items.get(i).and_then(|(c, s)| lib.script(c, s)) else {
                        y += FD_ROW;
                        continue;
                    };
                    let ir = R::new(r.x + 6.0, y, r.w - 12.0, FD_ROW);
                    let on = i == sel || self.hover == Hit::FdItem(i);
                    if on {
                        cv.round(ir, 6.0, C::rgb(th().surface2));
                    }
                    let play = R::new(ir.x + 8.0, ir.y + 10.0, 22.0, 22.0);
                    if on {
                        cv.round(play, 5.0, C::rgb(th().accent));
                    }
                    let pc = C::rgb(if on { th().bg } else { th().accent });
                    cv.play(play, 9.5, pc);
                    let first_line = s.command.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                    let cmd = if scripts::lines(&s.command).len() > 1 { format!("{first_line} …") } else { first_line.to_string() };
                    let cmd_w = (ir.w * 0.34).min(150.0);
                    cv.text(&cmd, &mono, R::new(ir.right() - 10.0 - cmd_w, ir.y, cmd_w, FD_ROW), C::rgb(th().muted));
                    let tx = play.right() + 10.0;
                    let tw = (ir.right() - 10.0 - cmd_w - 12.0 - tx).max(0.0);
                    if s.description.is_empty() {
                        cv.text(&s.name, &bold13, R::new(tx, ir.y, tw, FD_ROW), C::rgb(th().text));
                    } else {
                        cv.text(&s.name, &bold13, R::new(tx, ir.y + 3.0, tw, 20.0), C::rgb(th().text));
                        cv.text(&s.description, &ui12, R::new(tx, ir.y + 21.0, tw, 17.0), C::rgb(th().muted));
                    }
                    hits.push((Hit::FdItem(i), ir));
                    y += FD_ROW;
                }
            }
        }
        cv.fill(R::new(r.x + 12.0, y + 4.0, r.w - 24.0, 1.0), C::rgb(th().border));
        y += 9.0;
        cv.text("Enter: new tab · Shift: this pane · Ctrl: type only", &gfx::ui(11.5), R::new(r.x + 16.0, y, r.w - 130.0, 28.0), C::rgb(th().muted));
        let label = "Open Scripts";
        let lf = gfx::format("Segoe UI", 12.0, false, Align::Right);
        let lw = gfx::measure(label, &lf).ceil();
        let lr = R::new(r.right() - 16.0 - lw - 8.0, y + 3.0, lw + 8.0, 22.0);
        if self.hover == Hit::FdOpen {
            cv.round(lr, 4.0, C::rgb(th().surface2));
        }
        cv.text(label, &lf, R::new(lr.x, lr.y, lr.w - 4.0, lr.h), C::rgb(th().accent));
        hits.push((Hit::FdOpen, lr));
        if let Some(d) = &mut self.fdrop {
            d.top = new_top;
        }
        self.hits.extend(hits);
    }

    // ---- painting ------------------------------------------------------------------------

    pub(super) fn paint_scripts(&mut self, cv: &Canvas) {
        let has_editor = matches!(self.tabs.get(self.active), Some(Tab::Scripts(v)) if v.edit.is_some());
        if has_editor {
            self.paint_editor(cv);
        } else {
            self.paint_list(cv);
        }
    }

    fn paint_list(&mut self, cv: &Canvas) {
        let (w, h) = self.size;
        let pane = R::new(1.0, 1.0 + BAR_H, w - 2.0, h - 2.0 - BAR_H);
        let lib = lib();
        let error = scripts::error();
        let profiles = self.profiles().clone();
        let hover = self.hover;
        let ctx_row = self.sctx.map(|c| c.row);
        let Some(v) = self.view() else { return };
        let max_scroll = (v.content_h - pane.h).max(0.0);
        v.scroll = v.scroll.clamp(0.0, max_scroll);
        let x = pane.x + 20.0;
        let cw = (pane.w - 40.0).min(760.0);
        let mut y = cv.snap(pane.y + 16.0 - v.scroll);
        let top = y;
        let ui13 = gfx::ui(13.0);
        let ui12 = gfx::ui(12.0);
        let bold13 = gfx::format("Segoe UI", 13.0, true, Align::Left);
        let mut hits: Vec<(Hit, R)> = vec![];
        cv.clip(pane);

        // Header: title, hint, buttons.
        cv.text("Scripts", &gfx::format("Segoe UI", 16.0, true, Align::Left), R::new(x, y, cw, 22.0), C::rgb(th().text));
        let bw = |l: &str| gfx::measure(l, &ui13).ceil() + 28.0;
        let b1 = button(cv, x + cw - bw("New script"), y + 4.0, "New script", 0, hover == Hit::ScAddScript);
        let b2 = button(cv, b1.x - 8.0 - bw("New collection"), y + 4.0, "New collection", 1, hover == Hit::ScAddColl);
        hits.push((Hit::ScAddScript, b1));
        hits.push((Hit::ScAddColl, b2));
        let hint = "Click to run in a new tab · Shift+click runs in the active pane · right-click for more";
        cv.text(hint, &ui12, R::new(x, y + 24.0, (b2.x - 12.0 - x).max(0.0), 18.0), C::rgb(th().muted));
        y += 46.0;
        if let Some(e) = &error {
            if let Some((l, hh)) = gfx::wrapped_layout(e, 12.0, cw) {
                cv.text_layout(&l, x, y, C::rgb(DANGER));
                y += hh + 8.0;
            }
        }
        y += 4.0;

        if lib.collections.is_empty() {
            let r = R::new(x, y, cw, 120.0);
            cv.round(r, 8.0, C::rgb(th().surface));
            cv.stroke_round(r, 8.0, C::rgb(th().border), 1.0);
            let c = gfx::format("Segoe UI", 14.0, true, Align::Center);
            cv.text("No scripts yet", &c, R::new(r.x, r.y + 30.0, r.w, 22.0), C::rgb(th().text));
            let c = gfx::format("Segoe UI", 12.5, false, Align::Center);
            cv.text(
                "Save the commands you keep retyping, grouped by project. Each collection can have its own folder and shell.",
                &c,
                R::new(r.x + 20.0, r.y + 56.0, r.w - 40.0, 20.0),
                C::rgb(th().muted),
            );
            y += 120.0 + 16.0;
        }

        let shell_name = |id: &str| profiles.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| format!("{id} (missing)"));
        let mono11 = mono_fmt(11.5);
        let chip = |cv: &Canvas, x: f32, y: f32, text: &str, mono: bool, max_w: f32| -> f32 {
            if max_w < 40.0 {
                return 0.0;
            }
            let f = if mono { mono11.clone() } else { gfx::ui(11.5) };
            let w = (gfx::measure(text, &f).ceil() + 14.0).min(max_w);
            let r = R::new(x, y, w, 20.0);
            cv.round(r, 4.0, C::rgb(th().bg));
            cv.stroke_round(r, 4.0, C::rgb(th().border), 1.0);
            cv.text(text, &f, R::new(r.x + 7.0, r.y, r.w - 14.0, r.h), C::rgb(th().muted));
            w
        };
        let dots = |cv: &Canvas, r: R, on: bool| {
            if on {
                cv.round(r, 5.0, C::rgb(th().border));
            }
            for k in 0..3 {
                cv.round(R::new(r.x + r.w / 2.0 - 7.0 + k as f32 * 6.0, r.y + r.h / 2.0 - 1.5, 3.0, 3.0), 1.5, C::rgb(th().muted));
            }
        };
        let sel = v.sel;
        let mut sel_rect = None;
        for (ci, c) in lib.collections.iter().enumerate() {
            let n = if c.collapsed { 0 } else { c.scripts.len() };
            let card = R::new(x, y, cw, HEAD_H + n as f32 * ROW_H);
            cv.round(card, 8.0, C::rgb(th().surface));
            // Header.
            let head = R::new(card.x, card.y, card.w, HEAD_H);
            let head_on = hover == Hit::ScHead(ci) || hover == Hit::ScMore(ci) || sel == Some(Row::Coll(ci)) || ctx_row == Some(Row::Coll(ci));
            if head_on {
                cv.round(head.inset(1.0, 1.0), 7.0, C::rgb(th().surface2));
            }
            let (ax, ay) = (head.x + 14.0, head.y + HEAD_H / 2.0);
            if c.collapsed {
                cv.line(ax + 1.0, ay - 4.0, ax + 5.0, ay, C::rgb(th().muted), 1.4, true);
                cv.line(ax + 5.0, ay, ax + 1.0, ay + 4.0, C::rgb(th().muted), 1.4, true);
            } else {
                cv.line(ax - 1.0, ay - 2.0, ax + 3.0, ay + 2.0, C::rgb(th().muted), 1.4, true);
                cv.line(ax + 3.0, ay + 2.0, ax + 7.0, ay - 2.0, C::rgb(th().muted), 1.4, true);
            }
            let count = match c.scripts.len() {
                1 => "1 script".to_string(),
                k => format!("{k} scripts"),
            };
            let more = R::new(head.right() - 8.0 - 26.0, head.y + 7.0, 26.0, 26.0);
            let count_w = gfx::measure(&count, &ui12).ceil();
            let count_x = more.x - 8.0 - count_w;
            cv.text(&count, &ui12, R::new(count_x, head.y, count_w + 2.0, HEAD_H), C::rgb(th().muted));
            let name_x = head.x + 30.0;
            let name_w = gfx::measure(&c.name, &bold13).ceil().min((count_x - name_x - 20.0).max(0.0) * 0.5).max(40.0);
            cv.text(&c.name, &bold13, R::new(name_x, head.y, name_w, HEAD_H), C::rgb(th().text));
            let mut cx = name_x + name_w + 10.0;
            let limit = count_x - 12.0;
            match &c.cwd {
                Some(d) => cx += chip(cv, cx, head.y + 10.0, &scripts::short(&scripts::expand(d)), true, (limit - cx).min(300.0)) + 6.0,
                None => cx += chip(cv, cx, head.y + 10.0, "runs in the current folder", false, (limit - cx).min(220.0)) + 6.0,
            }
            if let Some(p) = &c.profile {
                chip(cv, cx, head.y + 10.0, &shell_name(p), false, (limit - cx).min(160.0));
            }
            dots(cv, more, hover == Hit::ScMore(ci));
            hits.push((Hit::ScHead(ci), head));
            hits.push((Hit::ScMore(ci), more));
            if sel == Some(Row::Coll(ci)) {
                sel_rect = Some(head);
            }
            // Scripts.
            let mut ry = card.y + HEAD_H;
            for (si, s) in c.scripts.iter().enumerate().take(n) {
                let row = R::new(card.x, ry, card.w, ROW_H);
                cv.fill(R::new(card.x, ry, card.w, 1.0), C::rgb(th().border));
                let me = Row::Script(ci, si);
                let hot = matches!(hover, Hit::ScRow(a, b) | Hit::ScPlay(a, b) | Hit::ScDots(a, b) if a == ci && b == si);
                let on = hot || sel == Some(me) || ctx_row == Some(me);
                if on {
                    let last = si + 1 == n;
                    let fill = R::new(row.x + 1.0, row.y + 1.0, row.w - 2.0, row.h - if last { 2.0 } else { 1.0 });
                    if last {
                        cv.round(fill, 7.0, C::rgb(th().surface2));
                        cv.fill(R::new(fill.x, fill.y, fill.w, 8.0), C::rgb(th().surface2));
                    } else {
                        cv.fill(fill, C::rgb(th().surface2));
                    }
                }
                let play = R::new(row.x + 30.0, row.y + 11.0, 24.0, 24.0);
                let play_hot = hover == Hit::ScPlay(ci, si) || hot;
                if play_hot {
                    cv.round(play, 6.0, C::rgb(th().accent));
                }
                let pc = C::rgb(if play_hot { th().bg } else { th().accent });
                cv.play(play, 10.0, pc);
                let dots_r = R::new(row.right() - 8.0 - 26.0, row.y + 10.0, 26.0, 26.0);
                let cmd_w = (card.w * 0.36).min(300.0);
                let cmd_x = dots_r.x - 8.0 - cmd_w;
                let first = s.command.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                let more_lines = scripts::lines(&s.command).len() > 1;
                let cmd = if more_lines { format!("{first} …") } else { first.to_string() };
                let mono_r = gfx::format("Consolas", 12.0, false, Align::Right);
                cv.text(&cmd, &mono_r, R::new(cmd_x, row.y, cmd_w, ROW_H), C::rgb(th().muted));
                let tx = play.right() + 12.0;
                let tw = (cmd_x - 16.0 - tx).max(0.0);
                if s.description.is_empty() {
                    cv.text(&s.name, &bold13, R::new(tx, row.y, tw, ROW_H), C::rgb(th().text));
                } else {
                    cv.text(&s.name, &bold13, R::new(tx, row.y + 5.0, tw, 20.0), C::rgb(th().text));
                    cv.text(&s.description, &ui12, R::new(tx, row.y + 23.0, tw, 18.0), C::rgb(th().muted));
                }
                if on {
                    dots(cv, dots_r, hover == Hit::ScDots(ci, si));
                }
                if gfx::measure(&cmd, &mono_r) > cmd_w {
                    self.tip_zones.push((R::new(cmd_x, row.y, cmd_w, ROW_H), s.command.trim().to_string()));
                }
                hits.push((Hit::ScRow(ci, si), row));
                hits.push((Hit::ScPlay(ci, si), play));
                hits.push((Hit::ScDots(ci, si), dots_r));
                if sel == Some(me) {
                    sel_rect = Some(row);
                }
                ry += ROW_H;
            }
            cv.stroke_round(card, 8.0, C::rgb(th().border), 1.0);
            y = card.bottom() + 12.0;
        }

        y += 4.0;
        let open = button(cv, x, y, "Open scripts.json", 1, hover == Hit::ScOpenJson);
        hits.push((Hit::ScOpenJson, open));
        cv.text(
            "Changes made in the file show up here right away.",
            &ui12,
            R::new(open.right() + 10.0, y, (x + cw - open.right() - 10.0).max(0.0), 30.0),
            C::rgb(th().muted),
        );
        y += 30.0 + 16.0;
        cv.unclip();

        let Some(v) = self.view() else { return };
        v.content_h = y - top;
        if std::mem::take(&mut v.reveal) {
            if let Some(r) = sel_rect {
                if r.y < pane.y + 8.0 {
                    v.scroll -= pane.y + 8.0 - r.y;
                    self.acts.push(Act::Redraw);
                } else if r.bottom() > pane.bottom() - 8.0 {
                    v.scroll += r.bottom() - (pane.bottom() - 8.0);
                    self.acts.push(Act::Redraw);
                }
            }
        }
        if let Some(d) = self.sdrag.filter(|d| d.moved) {
            if let Some((_, ly, r)) = drop_target(&hits, d.row, self.mouse.1) {
                cv.clip(pane);
                cv.round(R::new(r.x + 6.0, cv.snap(ly) - 1.0, r.w - 12.0, 2.0), 1.0, C::rgb(th().accent));
                cv.round(R::new(r.x + 2.0, cv.snap(ly) - 3.0, 6.0, 6.0), 3.0, C::rgb(th().accent));
                cv.unclip();
            }
            // Scroll while dragging near the edges.
            if self.mouse.1 < pane.y + 24.0 || self.mouse.1 > pane.bottom() - 24.0 {
                let step = if self.mouse.1 < pane.y + 24.0 { -12.0 } else { 12.0 };
                if let Some(v) = self.view() {
                    v.scroll += step;
                }
                self.acts.push(Act::Redraw);
            }
        }
        // Rows outside the visible area are not clickable.
        hits.retain(|(_, r)| r.bottom() > pane.y && r.y < pane.bottom());
        for (_, r) in hits.iter_mut() {
            let y0 = r.y.max(pane.y);
            r.h = r.bottom().min(pane.bottom()) - y0;
            r.y = y0;
        }
        self.hits.extend(hits);
    }

    fn paint_editor(&mut self, cv: &Canvas) {
        let (w, h) = self.size;
        let pane = R::new(1.0, 1.0 + BAR_H, w - 2.0, h - 2.0 - BAR_H);
        let blink_on = self.blink_on && self.focused;
        let hover = self.hover;
        let lib = lib();
        let profiles = self.profiles().clone();
        let (is_script, existing, coll, profile) = match self.editor() {
            Some(e) => match &e.kind {
                EditKind::Script(s) => (true, s.is_some(), e.coll.clone(), e.profile.clone()),
                EditKind::Collection(c) => (false, c.is_some(), String::new(), e.profile.clone()),
            },
            None => return,
        };
        let inherited = self.inherited_shell(is_script.then_some(coll.as_str()));
        let coll_name = lib.coll(&coll).map(|c| c.name.clone()).unwrap_or_else(|| "General (new)".into());
        let coll_dir = lib.coll(&coll).and_then(|c| c.cwd.clone());
        let shell = match &profile {
            Some(p) => profiles.iter().find(|x| &x.id == p).map(|x| x.name.clone()).unwrap_or_else(|| format!("{p} (missing)")),
            None => inherited,
        };
        let Some(ed) = self.editor() else { return };
        let max_scroll = (ed.content_h - pane.h).max(0.0);
        ed.scroll = ed.scroll.clamp(0.0, max_scroll);
        let x = pane.x + 20.0;
        let cw = (pane.w - 40.0).min(640.0);
        let mut y = cv.snap(pane.y + 16.0 - ed.scroll);
        let top = y;
        let ui13 = gfx::ui(13.0);
        let mono13 = mono_fmt(13.0);
        let mut hits: Vec<(Hit, R)> = vec![];
        cv.clip(pane);

        // Header: breadcrumb + title, buttons on the right.
        let crumb = "Scripts  ›  ";
        let cwid = gfx::measure(crumb, &ui13).ceil();
        cv.text(crumb, &ui13, R::new(x, y, cwid, 30.0), C::rgb(th().muted));
        let title = match (is_script, existing) {
            (true, true) => "Edit script",
            (true, false) => "New script",
            (false, true) => "Edit collection",
            (false, false) => "New collection",
        };
        cv.text(title, &gfx::format("Segoe UI", 16.0, true, Align::Left), R::new(x + cwid, y, cw - cwid, 30.0), C::rgb(th().text));
        y += 30.0 + 18.0;

        let input_box = |cv: &Canvas, r: R, focused: bool| {
            cv.round(r, 6.0, C::rgb(th().bar));
            cv.stroke_round(r, 6.0, C::rgb(if focused { th().accent } else { th().border }), 1.0);
        };
        let label = |cv: &Canvas, x: f32, y: f32, w: f32, text: &str| {
            cv.text(text, &ui13, R::new(x, y, w, 18.0), C::rgb(th().muted));
        };
        let field = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, ed: &Editor, i: usize, x: f32, y: f32, w: f32, label_text: &str, placeholder: &str| {
            label(cv, x, y, w, label_text);
            let f = &ed.fields[i];
            let r = R::new(x, y + 22.0, w, 30.0);
            let focused = ed.focus == Some(i);
            input_box(cv, r, focused);
            let tr = R::new(r.x + 8.0, r.y, r.w - 16.0, r.h);
            cv.clip(tr);
            if focused {
                f.paint_sel(cv, &ui13, tr.x, r.y + 6.0, 18.0);
            }
            if f.value.is_empty() && !placeholder.is_empty() {
                cv.text(placeholder, &ui13, tr, C::rgb(th().muted));
            }
            cv.text(&f.value, &ui13, R::new(tr.x, tr.y, 4000.0, tr.h), C::rgb(th().text));
            if focused && blink_on {
                let cx = tr.x + gfx::caret_x(&f.value, &ui13, f.caret16());
                cv.fill(R::new(cv.snap(cx), r.y + 7.0, 1.0, 16.0), C::rgb(th().text));
            }
            cv.unclip();
            hits.push((Hit::EdField(i), r));
        };
        let select = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, x: f32, y: f32, w: f32, label_text: &str, value: &str, hit: Hit| {
            label(cv, x, y, w, label_text);
            let r = R::new(x, y + 22.0, w, 30.0);
            input_box(cv, r, false);
            cv.text(value, &ui13, R::new(r.x + 8.0, r.y, r.w - 30.0, r.h), C::rgb(th().text));
            let (ax, ay) = (r.right() - 18.0, r.y + 13.0);
            cv.line(ax, ay, ax + 4.0, ay + 4.0, C::rgb(th().muted), 1.4, true);
            cv.line(ax + 4.0, ay + 4.0, ax + 8.0, ay, C::rgb(th().muted), 1.4, true);
            hits.push((hit, r));
        };
        let hint = |cv: &Canvas, x: f32, y: f32, w: f32, text: &str, warn: bool| {
            cv.text(text, &gfx::ui(11.5), R::new(x, y, w, 16.0), C::rgb(if warn { 0xd29922 } else { th().muted }));
        };
        let half = ((cw - 12.0) / 2.0).floor();
        let x2 = x + half + 12.0;
        let missing = |v: &str| !v.trim().is_empty() && !Path::new(&scripts::expand(v)).is_dir();

        if is_script {
            field(cv, &mut hits, ed, F_NAME, x, y, half, "Name", "e.g. dev server");
            select(cv, &mut hits, x2, y, half, "Collection", &coll_name, Hit::EdColl);
            y += 52.0 + 14.0;

            // Command: multi-line, monospace.
            label(cv, x, y, cw, "Command  ·  each line runs in order (Enter adds a line, Ctrl+Enter saves)");
            let f = &ed.fields[F_CMD];
            let ranges = line_ranges(&f.value);
            let n = ranges.len().max(3);
            let r = R::new(x, y + 22.0, cw, n as f32 * LINE_H + 12.0);
            let focused = ed.focus == Some(F_CMD);
            input_box(cv, r, focused);
            let tx = r.x + 8.0;
            cv.clip(R::new(r.x + 4.0, r.y + 2.0, r.w - 8.0, r.h - 4.0));
            let sel = if focused { f.sel() } else { None };
            for (li, &(a, b)) in ranges.iter().enumerate() {
                let ly = r.y + 6.0 + li as f32 * LINE_H;
                let line = &f.value[a..b];
                if let Some((sa, sb)) = sel {
                    let (s0, s1) = (sa.max(a), sb.min(b));
                    if sa <= b && sb >= a && (s0 < s1 || sb > b) {
                        let x0 = tx + gfx::caret_x(line, &mono13, f.value[a..s0.max(a)].encode_utf16().count());
                        let x1 = tx + gfx::caret_x(line, &mono13, f.value[a..s1.max(a)].encode_utf16().count()) + if sb > b { 6.0 } else { 0.0 };
                        cv.fill(R::new(x0, ly, x1 - x0, LINE_H), C::rgb(th().selection));
                    }
                }
                cv.text(line, &mono13, R::new(tx, ly, 4000.0, LINE_H), C::rgb(th().text));
                if focused && blink_on && f.caret >= a && f.caret <= b {
                    let cx = tx + gfx::caret_x(line, &mono13, f.value[a..f.caret].encode_utf16().count());
                    cv.fill(R::new(cv.snap(cx), ly + 1.0, 1.0, LINE_H - 2.0), C::rgb(th().text));
                }
            }
            if f.value.is_empty() && !focused {
                cv.text("npm run dev", &mono13, R::new(tx, r.y + 6.0, 4000.0, LINE_H), C::rgb(th().muted));
            }
            cv.unclip();
            hits.push((Hit::EdField(F_CMD), r));
            y = r.bottom() + 14.0;

            field(cv, &mut hits, ed, F_DESC, x, y, cw, "Description", "A short note about what it does");
            y += 52.0 + 14.0;

            let dir_ph = match &coll_dir {
                Some(d) => format!("Collection's ({})", scripts::short(&scripts::expand(d))),
                None => "Current folder".to_string(),
            };
            field(cv, &mut hits, ed, F_DIR, x, y, half, "Folder", &dir_ph);
            select(cv, &mut hits, x2, y, half, "Shell", &shell, Hit::EdShell);
            y += 52.0 + 4.0;
            if missing(&ed.fields[F_DIR].value) {
                hint(cv, x, y, half, "This folder doesn't exist.", true);
            } else {
                hint(cv, x, y, half, "Leave empty to use the collection's.", false);
            }
            y += 16.0 + 14.0;
        } else {
            field(cv, &mut hits, ed, F_NAME, x, y, cw, "Name", "e.g. the project's name");
            y += 52.0 + 14.0;
            field(cv, &mut hits, ed, FC_DIR, x, y, half, "Folder", "Leave empty to run in the current folder");
            select(cv, &mut hits, x2, y, half, "Shell", &shell, Hit::EdShell);
            y += 52.0 + 4.0;
            if missing(&ed.fields[FC_DIR].value) {
                hint(cv, x, y, half, "This folder doesn't exist.", true);
                y += 16.0;
            }
            y += 14.0;
            let text = "Scripts in this collection run in this folder with this shell, unless a script sets its own. ~ means your user folder.";
            if let Some((l, hh)) = gfx::wrapped_layout(text, 12.0, cw) {
                cv.text_layout(&l, x, y, C::rgb(th().muted));
                y += hh;
            }
            y += 16.0;
        }
        // Actions at the bottom right, validation message on the left.
        cv.fill(R::new(x, y, cw, 1.0), C::rgb(th().border));
        y += 1.0 + 14.0;
        let bw = |l: &str| gfx::measure(l, &ui13).ceil() + 28.0;
        let save = button(cv, x + cw - bw("Save"), y, "Save", 0, hover == Hit::EdSave);
        let cancel = button(cv, save.x - 8.0 - bw("Cancel"), y, "Cancel", 1, hover == Hit::EdCancel);
        hits.push((Hit::EdSave, save));
        hits.push((Hit::EdCancel, cancel));
        let mut left = cancel.x;
        if existing {
            let del = button(cv, cancel.x - 8.0 - bw("Delete"), y, "Delete", 3, hover == Hit::EdDelete);
            hits.push((Hit::EdDelete, del));
            left = del.x;
        }
        if !ed.error.is_empty() {
            cv.text(&ed.error, &ui13, R::new(x, y, (left - 12.0 - x).max(0.0), 30.0), C::rgb(DANGER));
        }
        y += 30.0 + 16.0;
        ed.content_h = y - top + 8.0;
        cv.unclip();
        self.hits.extend(hits);
    }
}
