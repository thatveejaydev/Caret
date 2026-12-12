//! The panel: a native Win32 window drawn with Direct2D/DirectWrite. Tabs, terminals,
//! the launcher menu and settings all live here. UI state outlives the window, which
//! is destroyed after the grace period to free its drawing resources.

use crate::config::{Settings, Store};
use crate::gfx::{self, Align, Canvas, Mono, C, R};
use crate::keys::{self, Mods};
use crate::profiles::{self, Profile};
use crate::pty::{Session, Sessions, Term};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tauri::{AppHandle, Manager};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmFlush, DwmSetWindowAttribute, DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_CAPTION_COLOR,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

mod scripts_view;
use scripts_view::*;

// ---- themes -----------------------------------------------------------------------

struct Theme {
    bg: u32,
    bar: u32,
    surface: u32,
    surface2: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    selection: u32,
    find_match: u32,
    find_cur: u32,
    ansi: [u32; 16],
}

/// Same order as THEMES.
const THEME_DEFS: [Theme; 4] = [
    // dark (GitHub-dark-like, the original palette)
    Theme {
        bg: 0x0d1117,
        bar: 0x010409,
        surface: 0x161b22,
        surface2: 0x1f2630,
        border: 0x30363d,
        text: 0xe6edf3,
        muted: 0x8b949e,
        accent: 0x58a6ff,
        selection: 0x264f78,
        find_match: 0x4d3e12,
        find_cur: 0x9e6a03,
        ansi: [
            0x484f58, 0xff7b72, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4, //
            0x6e7681, 0xffa198, 0x56d364, 0xe3b341, 0x79c0ff, 0xd2a8ff, 0x56d4dd, 0xffffff,
        ],
    },
    // light
    Theme {
        bg: 0xffffff,
        bar: 0xf6f8fa,
        surface: 0xffffff,
        surface2: 0xeaeef2,
        border: 0xd0d7de,
        text: 0x1f2328,
        muted: 0x656d76,
        accent: 0x0969da,
        selection: 0xb6d7ff,
        find_match: 0xfff2b3,
        find_cur: 0xf2cc60,
        ansi: [
            0x24292f, 0xcf222e, 0x116329, 0x4d2d00, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781, //
            0x57606a, 0xa40e26, 0x1a7f37, 0x633c01, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
        ],
    },
    // midnight
    Theme {
        bg: 0x0b0e14,
        bar: 0x07090d,
        surface: 0x121722,
        surface2: 0x1a2130,
        border: 0x263043,
        text: 0xd6deeb,
        muted: 0x7f8ba3,
        accent: 0x82aaff,
        selection: 0x1d3b53,
        find_match: 0x3d3510,
        find_cur: 0x7a6a10,
        ansi: [
            0x1d2330, 0xef5350, 0x22da6e, 0xffcb6b, 0x82aaff, 0xc792ea, 0x21c7a8, 0xd6deeb, //
            0x637777, 0xff6e6e, 0x7fdbca, 0xffd580, 0x9cc4ff, 0xd7a9f5, 0x7fe7d5, 0xffffff,
        ],
    },
    // warm
    Theme {
        bg: 0x1c1917,
        bar: 0x141210,
        surface: 0x26221f,
        surface2: 0x302a26,
        border: 0x44403c,
        text: 0xede6dd,
        muted: 0xa8a29e,
        accent: 0xf59e0b,
        selection: 0x4a3a28,
        find_match: 0x4d3a12,
        find_cur: 0xa16207,
        ansi: [
            0x3f3a36, 0xef6b5b, 0xa3be6c, 0xe5b567, 0x7fa7d9, 0xc39ac9, 0x7cbcae, 0xd6cfc7, //
            0x78716c, 0xff8a7a, 0xb9d48a, 0xf2c97d, 0x9cc0ea, 0xd6b1dc, 0x98d1c4, 0xfaf7f2,
        ],
    },
];

static THEME: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn th() -> &'static Theme {
    &THEME_DEFS[THEME.load(Ordering::Relaxed).min(THEME_DEFS.len() - 1)]
}

/// Switch the colour theme (also what the terminal reports for OSC 10/11 queries).
fn set_theme(name: &str) {
    let i = THEMES.iter().position(|t| t.0 == name).unwrap_or(0);
    THEME.store(i, Ordering::Relaxed);
    crate::pty::set_report_colors(th().text, th().bg);
    invalidate();
}

const BAR_H: f32 = 38.0;
const SCROLLBAR_W: f32 = 10.0;
const CLASS: PCWSTR = w!("CaretPanel");
const WM_APP_DIRTY: u32 = WM_APP + 10;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_BLINK: usize = 1;
const TIMER_TOAST: usize = 2;
const TIMER_DESTROY: usize = 3;
const TIMER_STATUS: usize = 4;
const TIMER_FLASH: usize = 5;
const TIMER_FIND: usize = 6;
const TIMER_TIP: usize = 7;

static HWND_PANEL: AtomicIsize = AtomicIsize::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);
/// Saved tabs are restored once per run, on the first show.
static RESTORED: AtomicBool = AtomicBool::new(false);
static APP: OnceLock<AppHandle> = OnceLock::new();

fn app() -> &'static AppHandle {
    APP.get().expect("panel::init not called")
}

fn store() -> tauri::State<'static, Store> {
    app().state::<Store>()
}

fn sessions() -> tauri::State<'static, Sessions> {
    app().state::<Sessions>()
}

fn hwnd() -> Option<HWND> {
    let v = HWND_PANEL.load(Ordering::SeqCst);
    (v != 0).then(|| HWND(v as *mut _))
}

pub fn init(app: &AppHandle) {
    let _ = APP.set(app.clone());
    set_theme(&store().get().theme);
}

/// Thread-safe: a session changed; repaint soon (coalesced, only while visible).
pub fn notify() {
    if VISIBLE.load(Ordering::SeqCst) && !DIRTY.swap(true, Ordering::SeqCst) {
        if let Some(h) = hwnd() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_APP_DIRTY, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Thread-safe: a session produced output (`settled`: not just its startup banner) or rang
/// the bell. While the panel is hidden this lights the bubble's activity dot.
pub fn notify_output(settled: bool, bell: bool) {
    if !VISIBLE.load(Ordering::SeqCst) {
        if bell {
            crate::bubble::set_attention(2);
        } else if settled {
            crate::bubble::set_attention(1);
        }
    }
    notify();
}

/// Session whose "command finished" notification was shown last (a click focuses it).
static LAST_NOTIFIED: AtomicU32 = AtomicU32::new(0);

/// Thread-safe: a command finished in session `id` (from the PTY reader).
pub fn command_finished(id: u32, f: crate::pty::Finished) {
    let Some(app) = APP.get() else { return };
    let _ = app.run_on_main_thread(move || {
        run_ui(|u| u.on_command_finished(id, f));
        invalidate();
    });
}

/// A notification was clicked: show the panel at the session that finished.
pub fn notification_clicked() {
    post(Cmd::Focus(LAST_NOTIFIED.load(Ordering::SeqCst)));
}

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

fn fmt_duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

/// Thread-safe: run a panel command on the UI thread.
pub fn post(cmd: Cmd) {
    let _ = app().run_on_main_thread(move || run_cmd(cmd));
}

#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Toggle,
    Show,
    Hide,
    NewTerminal,
    Settings,
    Reposition,
    Destroy,
    /// Open Settings at the Updates section and check (unless an update is already known).
    Updates,
    /// Write tabs.json now (before quitting).
    SaveTabs,
    /// Show the panel at the tab holding this session.
    Focus(u32),
    /// Open the Scripts tab.
    Scripts,
}

/// Run a saved script in a new tab (bubble menu).
pub fn run_script(cid: &str, sid: &str) {
    show();
    run_ui(|u| u.run_script(cid, sid, Target::NewTab));
    invalidate();
}

/// Run a saved script by name, "Collection/Script" or "Script" (`caret.exe --run`). Thread-safe.
pub fn run_named(spec: String) {
    let _ = app().run_on_main_thread(move || {
        show();
        run_ui(|u| u.run_named(&spec));
        invalidate();
    });
}

pub fn run_cmd(cmd: Cmd) {
    match cmd {
        Cmd::Toggle => toggle(),
        Cmd::Show => show(),
        Cmd::Hide => hide(),
        Cmd::NewTerminal => {
            show();
            run_ui(|u| u.new_terminal(None));
        }
        Cmd::Settings => {
            show();
            run_ui(|u| u.open_settings());
        }
        Cmd::Scripts => {
            show();
            run_ui(|u| u.open_scripts());
        }
        Cmd::Reposition => {
            if VISIBLE.load(Ordering::SeqCst) {
                if let Some(h) = hwnd() {
                    position(h, false);
                }
            }
        }
        Cmd::Destroy => destroy(),
        Cmd::SaveTabs => {
            run_ui(|u| u.save_tabs());
        }
        Cmd::Focus(id) => {
            show();
            run_ui(|u| u.focus_session(id));
        }
        Cmd::Updates => {
            show();
            run_ui(|u| {
                u.open_settings();
                if let Some(Tab::Settings(f)) = u.tabs.get_mut(u.active) {
                    f.jump_updates = true;
                }
            });
            use crate::updater::Status;
            if !matches!(crate::updater::snapshot().0, Status::Available | Status::Downloading(..) | Status::Installing) {
                crate::updater::check(app(), true);
            }
        }
    }
    invalidate();
}

// ---- UI state ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Hit {
    #[default]
    None,
    /// An unfocused split pane (index into the tab's panes).
    Pane(usize),
    /// A divider between panes (index into `Ui::dividers`).
    Divider(usize),
    Tab(usize),
    TabClose(usize),
    New,
    MenuBtn,
    Hide,
    MenuItem(usize),
    MenuBox,
    Term,
    Scrollbar,
    Select,
    Field(usize),
    Check(usize),
    OpenJson,
    UpdCheck,
    UpdInstall,
    UpdPage,
    MenuQuery,
    CtxBox,
    CtxItem(u8),
    CtxColor(usize),
    Rename,
    ConfirmBox,
    ConfirmYes,
    ConfirmNo,
    FindBox,
    FindQuery,
    FindPrev,
    FindNext,
    FindClose,
    ThemeSelect,
    ProfRemove(usize),
    ProfAdd,
    // Scripts tab
    ScAddScript,
    ScAddColl,
    ScOpenJson,
    /// Collection header (toggles collapse) and its "⋯" button.
    ScHead(usize),
    ScMore(usize),
    /// Script row, its run button and its "⋯" button (collection, script).
    ScRow(usize, usize),
    ScPlay(usize, usize),
    ScDots(usize, usize),
    ScCtxBox,
    ScCtxItem(u8),
    EdField(usize),
    EdSave,
    EdCancel,
    EdDelete,
    EdColl,
    EdShell,
    // Folder-scripts dropdown (left of the tabs)
    FdBtn,
    /// The button while the current folder has no scripts.
    FdOff,
    FdBox,
    FdItem(usize),
    FdOpen,
}

/// A tab being dragged to a new position.
#[derive(Clone, Copy, Debug)]
struct TabDrag {
    /// Current index of the dragged tab (follows it as it moves).
    idx: usize,
    /// Mouse x at press, to tell a click from a drag.
    start_x: f32,
    /// Offset of the mouse from the tab's left edge.
    grab: f32,
    moved: bool,
}

#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
struct Pos {
    line: i64,
    col: u16,
}

#[derive(Clone, Copy, Debug)]
struct Sel {
    a: Pos,
    b: Pos,
}

impl Sel {
    fn ordered(&self) -> (Pos, Pos) {
        if self.a <= self.b {
            (self.a, self.b)
        } else {
            (self.b, self.a)
        }
    }
    fn contains(&self, line: i64, col: u16) -> bool {
        let (s, e) = self.ordered();
        let p = Pos { line, col };
        p >= s && p < e
    }
    fn is_empty(&self) -> bool {
        self.a == self.b
    }
}

/// One terminal in a tab (a tab holds one or more split panes).
struct Pane {
    s: Arc<Session>,
    scroll: usize,
    last_total: u64,
    sel: Option<Sel>,
}

impl Pane {
    fn new(s: Arc<Session>) -> Self {
        Pane { s, scroll: 0, last_total: 0, sel: None }
    }
}

/// Space between split panes (DIPs); the divider line runs down its middle.
const PANE_GAP: f32 = 12.0;
/// Smallest pane a split may create.
const MIN_PANE_COLS: u16 = 20;
const MIN_PANE_ROWS: u16 = 5;

/// Split layout of a tab. Leaves hold session ids.
#[derive(Clone, Debug, PartialEq)]
enum Node {
    Leaf(u32),
    /// `side`: children side by side (vertical divider); otherwise stacked.
    Split { side: bool, ratio: f32, a: Box<Node>, b: Box<Node> },
}

/// A divider between two panes, for dragging.
#[derive(Clone, Debug)]
struct Divider {
    path: Vec<bool>,
    parent: R,
    side: bool,
    r: R,
}

impl Node {
    fn leaves(&self, out: &mut Vec<u32>) {
        match self {
            Node::Leaf(id) => out.push(*id),
            Node::Split { a, b, .. } => {
                a.leaves(out);
                b.leaves(out);
            }
        }
    }

    /// Lay out the panes in `area`. `snap` rounds a coordinate to whole pixels.
    fn layout(&self, area: R, snap: &dyn Fn(f32) -> f32, path: &mut Vec<bool>, rects: &mut Vec<(u32, R)>, divs: &mut Vec<Divider>) {
        match self {
            Node::Leaf(id) => rects.push((*id, area)),
            Node::Split { side, ratio, a, b } => {
                let (ra, rb, dr) = if *side {
                    let wa = snap(((area.w - PANE_GAP) * ratio).max(0.0));
                    let bx = area.x + wa + PANE_GAP;
                    (
                        R::new(area.x, area.y, wa, area.h),
                        R::new(bx, area.y, (area.right() - bx).max(0.0), area.h),
                        R::new(area.x + wa, area.y, PANE_GAP, area.h),
                    )
                } else {
                    let ha = snap(((area.h - PANE_GAP) * ratio).max(0.0));
                    let by = area.y + ha + PANE_GAP;
                    (
                        R::new(area.x, area.y, area.w, ha),
                        R::new(area.x, by, area.w, (area.bottom() - by).max(0.0)),
                        R::new(area.x, area.y + ha, area.w, PANE_GAP),
                    )
                };
                divs.push(Divider { path: path.clone(), parent: area, side: *side, r: dr });
                path.push(false);
                a.layout(ra, snap, path, rects, divs);
                path.pop();
                path.push(true);
                b.layout(rb, snap, path, rects, divs);
                path.pop();
            }
        }
    }

    /// Replace leaf `id` with a split of it and `new` (new pane second).
    fn split_leaf(&mut self, id: u32, new: u32, side: bool) -> bool {
        match self {
            Node::Leaf(l) if *l == id => {
                *self = Node::Split { side, ratio: 0.5, a: Box::new(Node::Leaf(id)), b: Box::new(Node::Leaf(new)) };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split_leaf(id, new, side) || b.split_leaf(id, new, side),
        }
    }

    /// The layout without leaf `id` (its sibling takes its place). None if nothing is left.
    fn without(self, id: u32) -> Option<Node> {
        match self {
            Node::Leaf(l) => (l != id).then_some(Node::Leaf(l)),
            Node::Split { side, ratio, a, b } => match (a.without(id), b.without(id)) {
                (Some(a), Some(b)) => Some(Node::Split { side, ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(n), None) | (None, Some(n)) => Some(n),
                (None, None) => None,
            },
        }
    }

    fn at_mut(&mut self, path: &[bool]) -> Option<&mut Node> {
        match (path.split_first(), self) {
            (None, n) => Some(n),
            (Some((&second, rest)), Node::Split { a, b, .. }) => if second { b } else { a }.at_mut(rest),
            _ => None,
        }
    }
}

/// Pane to move focus to from `cur` in direction (dx, dy): the nearest pane on that side,
/// preferring the one that overlaps most.
fn neighbor(rects: &[(u32, R)], cur: R, dx: i32, dy: i32) -> Option<u32> {
    let overlap = |a0: f32, a1: f32, b0: f32, b1: f32| (a1.min(b1) - a0.max(b0)).max(0.0);
    rects
        .iter()
        .filter_map(|&(id, r)| {
            let (dist, ov) = match (dx, dy) {
                (-1, _) => (cur.x - r.right(), overlap(cur.y, cur.bottom(), r.y, r.bottom())),
                (1, _) => (r.x - cur.right(), overlap(cur.y, cur.bottom(), r.y, r.bottom())),
                (_, -1) => (cur.y - r.bottom(), overlap(cur.x, cur.right(), r.x, r.right())),
                _ => (r.y - cur.bottom(), overlap(cur.x, cur.right(), r.x, r.right())),
            };
            (dist >= -1.0 && ov > 0.0).then_some((id, dist, ov))
        })
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap().then(b.2.partial_cmp(&a.2).unwrap()))
        .map(|(id, ..)| id)
}

/// A terminal tab: its panes, their layout, and tab-level state. Derefs to the focused pane.
struct TermTab {
    panes: Vec<Pane>,
    /// Index into `panes` of the focused pane.
    focus: usize,
    layout: Node,
    /// User-chosen name (overrides the shell's title).
    name: Option<String>,
    /// Tab colour (0xRRGGBB).
    color: Option<u32>,
    /// Output count when the tab was last looked at (activity dot).
    seen: u64,
    /// A bell rang while the tab was in the background.
    bell: bool,
}

impl std::ops::Deref for TermTab {
    type Target = Pane;
    fn deref(&self) -> &Pane {
        &self.panes[self.focus]
    }
}

impl std::ops::DerefMut for TermTab {
    fn deref_mut(&mut self) -> &mut Pane {
        &mut self.panes[self.focus]
    }
}

impl TermTab {
    fn new(s: Arc<Session>) -> Self {
        let layout = Node::Leaf(s.id);
        TermTab { panes: vec![Pane::new(s)], focus: 0, layout, name: None, color: None, seen: 0, bell: false }
    }
    fn pane_index(&self, id: u32) -> Option<usize> {
        self.panes.iter().position(|p| p.s.id == id)
    }
    fn saved_node(&self, n: &Node) -> SavedNode {
        match n {
            Node::Leaf(id) => {
                let s = self.pane_index(*id).map(|i| &self.panes[i].s);
                SavedNode::Pane {
                    profile_id: s.map(|s| s.profile_id.clone()).unwrap_or_default(),
                    cwd: s.and_then(|s| s.cwd()),
                    focused: s.is_some_and(|s| s.id == self.s.id),
                }
            }
            Node::Split { side, ratio, a, b } => SavedNode::Split {
                side: *side,
                ratio: *ratio,
                a: Box::new(self.saved_node(a)),
                b: Box::new(self.saved_node(b)),
            },
        }
    }
    fn saved(&self) -> SavedTab {
        SavedTab {
            profile_id: self.s.profile_id.clone(),
            name: self.name.clone(),
            color: self.color,
            cwd: self.s.cwd(),
            layout: (self.panes.len() > 1).then(|| self.saved_node(&self.layout)),
        }
    }
    fn title(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.s.title())
    }
    /// Output bytes of all panes (activity dot).
    fn output(&self) -> u64 {
        self.panes.iter().map(|p| p.s.output.load(Ordering::Relaxed)).sum()
    }
    fn busy(&self) -> bool {
        self.panes.iter().any(|p| p.s.busy())
    }
    fn cwds(&self) -> Vec<Option<String>> {
        self.panes.iter().map(|p| p.s.cwd()).collect()
    }
}

/// Tab colours offered in the context menu (None = default).
const TAB_COLORS: [Option<u32>; 9] =
    [None, Some(0xf85149), Some(0xdb6d28), Some(0xd29922), Some(0x3fb950), Some(0x39c5cf), Some(0x58a6ff), Some(0xbc8cff), Some(0xf778ba)];

/// Right-click menu on a tab.
#[derive(Clone, Copy, Debug)]
struct Ctx {
    tab: usize,
    x: f32,
    y: f32,
}

const CTX_RENAME: u8 = 0;
const CTX_DUPLICATE: u8 = 1;
const CTX_CLOSE: u8 = 2;
const CTX_REOPEN: u8 = 3;
const CTX_COPY_PATH: u8 = 4;
const CTX_CLOSE_OTHERS: u8 = 5;
const CTX_CLOSE_RIGHT: u8 = 6;
const CTX_SAVE_SCRIPT: u8 = 7;

/// A tab as written to tabs.json (and kept for "reopen closed tab").
#[derive(Clone, Serialize, Deserialize, Default, Debug)]
#[serde(rename_all = "camelCase", default)]
struct SavedTab {
    profile_id: String,
    name: Option<String>,
    color: Option<u32>,
    cwd: Option<String>,
    /// Split layout (absent for a single pane, and in files from before split panes).
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<SavedNode>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", tag = "type")]
enum SavedNode {
    #[serde(rename_all = "camelCase")]
    Pane {
        profile_id: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        focused: bool,
    },
    Split {
        side: bool,
        ratio: f32,
        a: Box<SavedNode>,
        b: Box<SavedNode>,
    },
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct SavedTabs {
    tabs: Vec<SavedTab>,
    active: usize,
}

fn tabs_path() -> std::path::PathBuf {
    store().dir().join("tabs.json")
}

/// What a confirmation dialog does when accepted.
enum ConfirmAct {
    CloseTab(u32),
    ClosePane(u32),
    /// Close the tabs holding these sessions (and the Settings tab if true).
    /// Close the tabs holding these sessions, and the Settings / Scripts tabs if set.
    CloseTabs(Vec<u32>, [bool; 2]),
    Paste(String),
    DeleteScript(String, String),
    DeleteCollection(String),
}

struct Confirm {
    title: String,
    body: String,
    yes: &'static str,
    danger: bool,
    act: ConfirmAct,
}

/// Find-in-scrollback state for the active tab.
struct Find {
    field: Field,
    focused: bool,
    /// (absolute line, start col, end col), oldest first.
    matches: Vec<(i64, u16, u16)>,
    cur: Option<usize>,
    seen_output: u64,
    seen_query: Option<String>,
    /// Last rescan (output-triggered rescans are throttled).
    scanned: Instant,
}

/// All case-insensitive matches of `q` (already lowercased) in scrollback + screen.
fn find_matches(t: &mut Term, q: &str) -> Vec<(i64, u16, u16)> {
    let dropped = t.parser.callbacks().dropped as i64;
    let scr = t.parser.screen_mut();
    let sb = scr.scrollback_len();
    let (rows, cols) = scr.size();
    let (rows, cols) = (rows.get() as usize, cols.get());
    let saved = scr.scrollback();
    let mut out = vec![];
    let mut text = String::new();
    let mut map: Vec<u16> = vec![];
    for l in 0..sb + rows {
        let (off, row) = if l < sb { (sb - l, 0) } else { (0, l - sb) };
        scr.set_scrollback(off);
        text.clear();
        map.clear();
        for c in 0..cols {
            match scr.cell(row as u16, c) {
                Some(cell) if cell.is_wide_continuation() => {}
                Some(cell) if cell.has_contents() => {
                    let low = cell.contents().to_lowercase();
                    map.extend(std::iter::repeat(c).take(low.len()));
                    text.push_str(&low);
                }
                _ => {
                    map.push(c);
                    text.push(' ');
                }
            }
        }
        for (b, m) in text.match_indices(q) {
            let c0 = map[b];
            let c1 = map[b + m.len() - 1] + 1;
            out.push((dropped + l as i64, c0, c1));
        }
    }
    scr.set_scrollback(saved);
    out
}

/// A clicked word as an existing file or folder: absolute Windows paths, MSYS paths
/// (/c/...), ~ paths, or paths relative to the tab's folder. A trailing :line[:col] is ignored.
fn resolve_path(word: &str, cwd: Option<&str>) -> Option<String> {
    let w = word.trim_matches(|c: char| "()[]{},;'\"`<>".contains(c)).trim_end_matches(|c: char| ".:".contains(c));
    let mut cand = w.to_string();
    for _ in 0..2 {
        if let Some(i) = cand.rfind(':') {
            let tail = &cand[i + 1..];
            if i > 1 && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                cand.truncate(i);
            }
        }
    }
    if cand.is_empty() || cand.contains("://") {
        return None;
    }
    let path = if let Some(p) = crate::pty::windows_path(&cand) {
        std::path::PathBuf::from(p)
    } else if let Some(rest) = cand.strip_prefix('~') {
        let home = std::env::var("USERPROFILE").ok()?;
        std::path::PathBuf::from(home).join(rest.trim_start_matches(['/', '\\']).replace('/', "\\"))
    } else {
        std::path::PathBuf::from(cwd?).join(cand.replace('/', "\\"))
    };
    path.exists().then(|| path.to_string_lossy().into_owned())
}

#[derive(Default)]
struct Field {
    label: &'static str,
    value: String,
    caret: usize, // byte index
    /// Other end of the selection (byte index); the selection is anchor..caret.
    anchor: Option<usize>,
}

impl Field {
    fn new(label: &'static str, value: String) -> Self {
        let caret = value.len();
        Self { label, value, caret, anchor: None }
    }
    /// Selected byte range, if non-empty.
    fn sel(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        (a != self.caret).then(|| (a.min(self.caret), a.max(self.caret)))
    }
    fn select_all(&mut self) {
        self.anchor = Some(0);
        self.caret = self.value.len();
    }
    /// Select the word (or run of non-word characters) around the caret.
    fn select_word(&mut self) {
        let is_w = |c: char| c.is_alphanumeric() || c == '_';
        let at = self.value[self.caret..].chars().next().or_else(|| self.value[..self.caret].chars().last());
        let Some(kind) = at.map(is_w) else { return };
        let mut a = self.caret;
        for (i, c) in self.value[..self.caret].char_indices().rev() {
            if is_w(c) != kind {
                break;
            }
            a = i;
        }
        let mut b = self.caret;
        for (i, c) in self.value[self.caret..].char_indices() {
            if is_w(c) != kind {
                break;
            }
            b = self.caret + i + c.len_utf8();
        }
        self.anchor = Some(a);
        self.caret = b;
    }
    fn selected_text(&self) -> Option<String> {
        self.sel().map(|(a, b)| self.value[a..b].to_string())
    }
    fn delete_sel(&mut self) -> bool {
        let Some((a, b)) = self.sel() else {
            self.anchor = None;
            return false;
        };
        self.value.replace_range(a..b, "");
        self.caret = a;
        self.anchor = None;
        true
    }
    fn insert(&mut self, s: &str) {
        self.delete_sel();
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        self.value.insert_str(self.caret, &s);
        self.caret += s.len();
    }
    /// Editing keys. Ctrl+C / Ctrl+X put the text to copy in `copy`.
    fn key(&mut self, vk: VIRTUAL_KEY, m: Mods, copy: &mut Option<String>) -> bool {
        let prev = |s: &str, i: usize| s[..i].char_indices().last().map(|(j, _)| j).unwrap_or(0);
        let next = |s: &str, i: usize| s[i..].chars().next().map(|c| i + c.len_utf8()).unwrap_or(i);
        let word_prev = |s: &str, i: usize| {
            let t = s[..i].trim_end_matches(|c: char| !c.is_alphanumeric());
            t.trim_end_matches(|c: char| c.is_alphanumeric()).len()
        };
        let word_next = |s: &str, i: usize| {
            let rest = &s[i..];
            let t = rest.trim_start_matches(|c: char| c.is_alphanumeric());
            let t = t.trim_start_matches(|c: char| !c.is_alphanumeric());
            i + rest.len() - t.len()
        };
        if m.ctrl && !m.alt {
            match vk.0 {
                0x41 /* A */ => {
                    self.select_all();
                    return true;
                }
                0x43 /* C */ => {
                    *copy = self.selected_text();
                    return true;
                }
                0x58 /* X */ => {
                    *copy = self.selected_text();
                    self.delete_sel();
                    return true;
                }
                _ => {}
            }
        }
        let target = match vk {
            VK_LEFT if m.ctrl => Some(word_prev(&self.value, self.caret)),
            VK_RIGHT if m.ctrl => Some(word_next(&self.value, self.caret)),
            VK_LEFT => Some(match self.sel() {
                Some((a, _)) if !m.shift => a,
                _ => prev(&self.value, self.caret),
            }),
            VK_RIGHT => Some(match self.sel() {
                Some((_, b)) if !m.shift => b,
                _ => next(&self.value, self.caret),
            }),
            VK_HOME => Some(0),
            VK_END => Some(self.value.len()),
            _ => None,
        };
        if let Some(t) = target {
            if m.shift {
                self.anchor.get_or_insert(self.caret);
            } else {
                self.anchor = None;
            }
            self.caret = t;
            return true;
        }
        match vk {
            VK_BACK | VK_DELETE if self.delete_sel() => {}
            VK_BACK if self.caret > 0 => {
                let p = if m.ctrl { word_prev(&self.value, self.caret) } else { prev(&self.value, self.caret) };
                self.value.replace_range(p..self.caret, "");
                self.caret = p;
            }
            VK_DELETE if self.caret < self.value.len() => {
                let n = if m.ctrl { word_next(&self.value, self.caret) } else { next(&self.value, self.caret) };
                self.value.replace_range(self.caret..n, "");
            }
            VK_BACK | VK_DELETE => {}
            _ => return false,
        }
        true
    }
    fn u16_at(&self, byte: usize) -> usize {
        self.value[..byte].encode_utf16().count()
    }
    fn caret16(&self) -> usize {
        self.u16_at(self.caret)
    }
    fn set_caret16(&mut self, i16: usize) {
        let mut n = 0;
        for (i, c) in self.value.char_indices() {
            if n >= i16 {
                self.caret = i;
                return;
            }
            n += c.len_utf16();
        }
        self.caret = self.value.len();
    }
    /// Paint the selection highlight for text drawn at `x`.
    fn paint_sel(&self, cv: &Canvas, fmt: &windows::Win32::Graphics::DirectWrite::IDWriteTextFormat, x: f32, y: f32, h: f32) {
        if let Some((a, b)) = self.sel() {
            let x0 = x + gfx::caret_x(&self.value, fmt, self.u16_at(a));
            let x1 = x + gfx::caret_x(&self.value, fmt, self.u16_at(b));
            cv.fill(R::new(x0, y, x1 - x0, h), C::rgb(th().selection));
        }
    }
}

/// Which text field a mouse drag is selecting in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum FieldTarget {
    Settings(usize),
    /// Script / collection editor field.
    Editor(usize),
    Rename,
    Query,
    Find,
}

/// Fields 0..BASE_FIELDS are fixed settings; after them come 4 per custom shell.
const BASE_FIELDS: usize = 7;
const PROF_FIELDS: usize = 4;

/// Checkbox order in the settings form.
const CHK_BUBBLE: usize = 0;
const CHK_AUTOSTART: usize = 1;
const CHK_AUTO_UPDATE: usize = 2;
const CHK_COPY_SELECT: usize = 3;
const CHK_WARN_PASTE: usize = 4;
const CHK_RESTORE: usize = 5;
const CHK_INHERIT_CWD: usize = 6;
const CHK_CONFIRM_BUSY: usize = 7;
const CHK_INTEGRATION: usize = 8;
const CHK_SNAP: usize = 9;
const CHK_NOTIFY: usize = 10;
const CHK_HIDE_FULLSCREEN: usize = 11;
const N_CHECKS: usize = 12;

const THEMES: [(&str, &str); 4] = [("dark", "Dark"), ("light", "Light"), ("midnight", "Midnight"), ("warm", "Warm")];

/// Join arguments for editing, quoting those with spaces.
fn join_args(args: &[String]) -> String {
    args.iter().map(|a| if a.contains(' ') || a.is_empty() { format!("\"{a}\"") } else { a.clone() }).collect::<Vec<_>>().join(" ")
}

/// Split an argument line on spaces, honouring double quotes.
fn split_args(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

struct Form {
    fields: Vec<Field>,
    profile: Option<String>,
    checks: [bool; N_CHECKS],
    theme: String,
    /// Environment of each custom shell (not editable here; kept as is).
    prof_env: Vec<std::collections::BTreeMap<String, String>>,
    jump_updates: bool,
    focus: Option<usize>,
    scroll: f32,
    content_h: f32,
    status: String,
}

impl Form {
    fn new(s: &Settings) -> Form {
        use tauri_plugin_autostart::ManagerExt;
        let mut fields = vec![
            Field::new("Font family", s.font_family.clone()),
            Field::new("Font size", s.font_size.to_string()),
            Field::new("Global hotkey (e.g. Alt+`, empty = none)", s.hotkey.clone()),
            Field::new("Free memory after the panel is hidden for (seconds)", s.grace_seconds.to_string()),
            Field::new("Scrollback lines", s.scrollback.to_string()),
            Field::new("Panel opacity (30-100 %)", s.opacity.clamp(30, 100).to_string()),
            Field::new("Notify when a command ran longer than (seconds)", s.notify_after_seconds.to_string()),
        ];
        for c in &s.custom_profiles {
            fields.extend(Self::prof_fields(&c.name, &c.command, &join_args(&c.args), c.cwd.as_deref().unwrap_or("")));
        }
        let mut checks = [false; N_CHECKS];
        checks[CHK_BUBBLE] = s.bubble_visible;
        checks[CHK_AUTOSTART] = app().autolaunch().is_enabled().unwrap_or(false);
        checks[CHK_AUTO_UPDATE] = s.auto_check_updates;
        checks[CHK_COPY_SELECT] = s.copy_on_select;
        checks[CHK_WARN_PASTE] = s.warn_multiline_paste;
        checks[CHK_RESTORE] = s.restore_tabs;
        checks[CHK_INHERIT_CWD] = s.new_tab_inherit_cwd;
        checks[CHK_CONFIRM_BUSY] = s.confirm_close_busy;
        checks[CHK_INTEGRATION] = s.shell_integration;
        checks[CHK_SNAP] = s.snap_edges;
        checks[CHK_NOTIFY] = s.notify_on_finish;
        checks[CHK_HIDE_FULLSCREEN] = s.hide_bubble_fullscreen;
        Form {
            fields,
            profile: s.default_profile.clone(),
            checks,
            theme: s.theme.clone(),
            prof_env: s.custom_profiles.iter().map(|c| c.env.clone()).collect(),
            jump_updates: false,
            focus: None,
            scroll: 0.0,
            content_h: 0.0,
            status: String::new(),
        }
    }

    fn prof_fields(name: &str, command: &str, args: &str, cwd: &str) -> [Field; PROF_FIELDS] {
        [
            Field::new("Name", name.into()),
            Field::new("Command (program path or name on PATH)", command.into()),
            Field::new("Arguments", args.into()),
            Field::new("Starting folder (optional)", cwd.into()),
        ]
    }

    fn n_profiles(&self) -> usize {
        (self.fields.len() - BASE_FIELDS) / PROF_FIELDS
    }
}

enum Tab {
    Term(TermTab),
    Settings(Form),
    Scripts(ScriptsView),
}

struct Menu {
    query: Field,
    sel: usize,
    /// First visible entry (the list scrolls when it doesn't fit).
    top: usize,
    /// Command palette (all actions) rather than the shell launcher.
    palette: bool,
    /// A settings dropdown (anchored under its select box) instead of a searchable list.
    pick: Option<(Pick, R)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pick {
    Shell,
    Theme,
    /// Script editor: collection / shell; "Move to…" a collection.
    EdColl,
    EdShell,
    MoveTo,
}

/// What a launcher / command palette entry does.
#[derive(Clone, Debug)]
enum MenuAction {
    NewTab(String),
    Settings,
    Switch(usize),
    Theme(&'static str),
    /// Default shell (None = first detected).
    DefaultShell(Option<String>),
    /// Flip a boolean setting (index into `TOGGLES`).
    Toggle(usize),
    Run(PaletteCmd),
    Scripts,
    /// Run a saved script (collection id, script id).
    RunScript(String, String),
    EdColl(String),
    EdShell(Option<String>),
    MoveScript(String),
}

#[derive(Clone, Copy, Debug)]
enum PaletteCmd {
    NewTab,
    ClosePane,
    CloseTab,
    CloseOthers,
    CloseRight,
    CopyPath,
    Reopen,
    Duplicate,
    Rename,
    SplitRight,
    SplitDown,
    SplitAuto,
    PrevPrompt,
    NextPrompt,
    Find,
    ClearScrollback,
    Paste,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Hide,
    Updates,
    OpenJson,
    SaveScript,
}

struct MenuEntry {
    label: String,
    glyph: &'static str,
    hint: Option<String>,
    exe: Option<String>,
    action: MenuAction,
}

/// Settings the palette can flip directly.
const TOGGLES: [(&str, fn(&mut Settings) -> &mut bool); 7] = [
    ("Show the floating bubble", |s| &mut s.bubble_visible),
    ("Hide the bubble during fullscreen apps", |s| &mut s.hide_bubble_fullscreen),
    ("Notify when long commands finish", |s| &mut s.notify_on_finish),
    ("Copy on select", |s| &mut s.copy_on_select),
    ("Ask before multi-line paste", |s| &mut s.warn_multiline_paste),
    ("Snap the panel to screen edges", |s| &mut s.snap_edges),
    ("Reopen tabs on start", |s| &mut s.restore_tabs),
];

/// A dropped file's path, written the way shell `kind` expects it.
fn quote_path(kind: &str, p: &str) -> String {
    let plain = |s: &str, extra: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || "_-.:\\/".contains(c) || extra.contains(c));
    let unix = |prefix: &str| {
        let b = p.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            format!("{prefix}/{}{}", (b[0] as char).to_ascii_lowercase(), p[2..].replace('\\', "/"))
        } else {
            p.replace('\\', "/")
        }
    };
    let sh = |u: String| if plain(&u, "") { u } else { format!("'{}'", u.replace('\'', "'\\''")) };
    match kind {
        "powershell" | "pwsh" => if plain(p, "") { p.into() } else { format!("'{}'", p.replace('\'', "''")) },
        "git" | "msys2" => sh(unix("")),
        "wsl" => sh(unix("/mnt")),
        _ => if plain(p, "'") { p.into() } else { format!("\"{p}\"") },
    }
}

/// Every query word appears in the label.
fn menu_match(label: &str, q: &str) -> bool {
    let l = label.to_lowercase();
    q.split_whitespace().all(|w| l.contains(w))
}

enum Act {
    Hide,
    OpenJson,
    Save(Settings, bool),
    OpenUrl(String),
    Timer(usize, u32),
    KillTimer(usize),
    Capture(bool),
    Destroy,
    SetPos(i32, i32, i32, i32),
    Redraw,
}

struct Ui {
    hwnd: Option<HWND>,
    tabs: Vec<Tab>,
    active: usize,
    menu: Option<Menu>,
    toast: Option<String>,
    hits: Vec<(Hit, R)>,
    hover: Hit,
    mouse: (f32, f32),
    tracking: bool,
    focused: bool,
    blink_on: bool,
    suppress_char: bool,
    high_surrogate: Option<u16>,
    selecting: bool,
    sb_drag: Option<f32>,
    tab_drag: Option<TabDrag>,
    ctx: Option<Ctx>,
    /// Inline rename of a tab: (tab index, edit field).
    rename: Option<(usize, Field)>,
    field_drag: Option<FieldTarget>,
    confirm: Option<Confirm>,
    find: Option<Find>,
    /// Font size offset from Ctrl+=/- (points; not saved).
    zoom: f32,
    /// Recently closed tabs, newest last.
    closed: Vec<SavedTab>,
    /// Visual bell: the terminal flashes briefly.
    flash: bool,
    /// Folders last written to tabs.json (to notice when a shell changes folder).
    saved_cwds: Vec<Option<String>>,
    /// Whole terminal area of the active tab; `term_area` is its focused pane.
    tab_area: R,
    pane_rects: Vec<(u32, R)>,
    dividers: Vec<Divider>,
    div_drag: Option<usize>,
    /// Dropdown that was open when the mouse went down (a second click on its box closes it).
    pick_at_down: Option<Pick>,
    /// Tooltip zones from the last paint, the zone under the mouse, and the shown tooltip.
    tip_zones: Vec<(R, String)>,
    tip_key: Option<String>,
    tip: Option<(String, f32, f32)>,
    mouse_btn: Option<u8>,
    last_click: (Instant, f32, f32),
    canvas: Option<Canvas>,
    mono: Option<Mono>,
    dpi: u32,
    size: (f32, f32),
    term_area: R,
    profiles: Option<Vec<Profile>>,
    acts: Vec<Act>,
    /// Right-click menu in the Scripts tab.
    sctx: Option<SCtx>,
    /// Script lines waiting for their shell's prompt.
    pending: Vec<Pending>,
    /// Session of the terminal tab that was active last (scripts run there).
    last_term: Option<u32>,
    /// Ignore the next mouse-up (the click only closed a menu).
    swallow_up: bool,
    /// A Scripts row being dragged.
    sdrag: Option<SDrag>,
    /// Folder-scripts dropdown.
    fdrop: Option<FDrop>,
}

impl Default for Ui {
    fn default() -> Self {
        Ui {
            hwnd: None,
            tabs: vec![],
            active: 0,
            menu: None,
            toast: None,
            hits: vec![],
            hover: Hit::None,
            mouse: (-1.0, -1.0),
            tracking: false,
            focused: false,
            blink_on: true,
            suppress_char: false,
            high_surrogate: None,
            selecting: false,
            sb_drag: None,
            tab_drag: None,
            ctx: None,
            rename: None,
            field_drag: None,
            confirm: None,
            find: None,
            zoom: 0.0,
            closed: vec![],
            flash: false,
            saved_cwds: vec![],
            tab_area: R::default(),
            pane_rects: vec![],
            dividers: vec![],
            div_drag: None,
            pick_at_down: None,
            tip_zones: vec![],
            tip_key: None,
            tip: None,
            mouse_btn: None,
            last_click: (Instant::now(), -100.0, -100.0),
            canvas: None,
            mono: None,
            dpi: 96,
            size: (760.0, 480.0),
            term_area: R::default(),
            profiles: None,
            acts: vec![],
            sctx: None,
            pending: vec![],
            last_term: None,
            swallow_up: false,
            sdrag: None,
            fdrop: None,
        }
    }
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui::default());
}

/// Borrow the UI state (None if re-entered), then run deferred actions outside the borrow.
fn run_ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    let r = UI.with(|u| u.try_borrow_mut().ok().map(|mut g| f(&mut g)));
    loop {
        let acts = UI.with(|u| u.try_borrow_mut().map(|mut g| std::mem::take(&mut g.acts)).unwrap_or_default());
        if acts.is_empty() {
            break;
        }
        for a in acts {
            exec(a);
        }
    }
    r
}

fn invalidate() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

fn exec(a: Act) {
    let h = hwnd();
    match a {
        Act::Hide => hide(),
        Act::OpenJson => {
            let p = store().settings_path();
            unsafe {
                ShellExecuteW(None, w!("open"), &HSTRING::from(p.as_os_str()), None, None, SW_SHOWNORMAL);
            }
        }
        Act::OpenUrl(u) => unsafe {
            ShellExecuteW(None, w!("open"), &HSTRING::from(u), None, None, SW_SHOWNORMAL);
        },
        Act::Save(s, autostart) => save_settings(s, autostart),
        Act::Timer(id, ms) => {
            if let Some(h) = h {
                unsafe { SetTimer(Some(h), id, ms, None) };
            }
        }
        Act::KillTimer(id) => {
            if let Some(h) = h {
                unsafe {
                    let _ = KillTimer(Some(h), id);
                }
            }
        }
        Act::Destroy => destroy(),
        Act::Redraw => {}
        Act::SetPos(x, y, w, ht) => {
            if let Some(h) = h {
                unsafe {
                    let _ = SetWindowPos(h, None, x, y, w, ht, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
        }
        Act::Capture(on) => unsafe {
            if on {
                if let Some(h) = h {
                    SetCapture(h);
                }
            } else {
                let _ = ReleaseCapture();
            }
        },
    }
    invalidate();
}

// ---- window lifecycle ---------------------------------------------------------------

pub fn is_visible() -> bool {
    VISIBLE.load(Ordering::SeqCst) && hwnd().is_some()
}

pub fn toggle() {
    if is_visible() {
        hide();
    } else {
        show();
    }
}

pub fn show() {
    let h = match hwnd() {
        Some(h) => h,
        None => match create_window() {
            Some(h) => h,
            None => return,
        },
    };
    unsafe {
        let _ = KillTimer(Some(h), TIMER_DESTROY);
    }
    if !VISIBLE.load(Ordering::SeqCst) {
        position(h, true);
    }
    VISIBLE.store(true, Ordering::SeqCst);
    // Show cloaked and paint the first frame before DWM composes the window, otherwise
    // its blank (white) surface flashes until the first Direct2D paint lands.
    cloak(h, true);
    unsafe {
        let _ = ShowWindow(h, SW_SHOW);
        if !SetForegroundWindow(h).as_bool() {
            // Foreground lock: a synthetic Alt tap lets us take focus (same trick as tao).
            let input = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_MENU, dwFlags: flags, ..Default::default() } },
            };
            SendInput(&[input(KEYBD_EVENT_FLAGS(0)), input(KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(h);
        }
        let _ = SetFocus(Some(h));
    }
    crate::bubble::set_active(true);
    crate::bubble::set_attention(0);
    run_ui(|u| {
        if u.tabs.is_empty() {
            let first = !RESTORED.swap(true, Ordering::SeqCst);
            if !(first && store().get().restore_tabs && u.restore_tabs()) {
                u.new_terminal(None);
            }
        }
        if let Some(v) = crate::updater::take_announce() {
            u.toast(format!("Caret {v} is available. Right-click the bubble or open Settings to update."));
        }
    });
    unsafe {
        let _ = InvalidateRect(Some(h), None, false);
        let _ = UpdateWindow(h);
        // Wait for DWM to pick up the painted frame before revealing the window.
        let _ = DwmFlush();
    }
    cloak(h, false);
}

/// Solid brush in the panel background colour (COLORREF is 0x00BBGGRR), rebuilt when
/// the theme changes.
fn bg_brush() -> HBRUSH {
    static BRUSH: AtomicIsize = AtomicIsize::new(0);
    static FOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
    let bg = th().bg;
    let mut b = BRUSH.load(Ordering::SeqCst);
    if b == 0 || FOR.load(Ordering::SeqCst) != bg {
        let rgb = ((bg & 0xff) << 16) | (bg & 0xff00) | (bg >> 16);
        let nb = unsafe { CreateSolidBrush(COLORREF(rgb)) }.0 as isize;
        if b != 0 {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(b as _));
            }
        }
        b = nb;
        BRUSH.store(b, Ordering::SeqCst);
        FOR.store(bg, Ordering::SeqCst);
    }
    HBRUSH(b as _)
}

fn cloak(h: HWND, on: bool) {
    let v: i32 = on as i32;
    unsafe {
        let _ = DwmSetWindowAttribute(h, DWMWA_CLOAK, &v as *const i32 as *const _, 4);
    }
}

pub fn hide() {
    let Some(h) = hwnd() else { return };
    // Remember the size the user chose (logical pixels).
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    let scale = unsafe { GetDpiForWindow(h) }.max(96) as f32 / 96.0;
    let (w, ht) = (((r.right - r.left) as f32 / scale) as u32, ((r.bottom - r.top) as f32 / scale) as u32);
    let st = store();
    let cur = st.get();
    let key = monitor_key(&r);
    if VISIBLE.load(Ordering::SeqCst) && w > 0 && ht > 0 && cur.panel_sizes.get(&key) != Some(&(w, ht)) {
        st.update(|s| {
            s.panel_width = w;
            s.panel_height = ht;
            if !key.is_empty() {
                s.panel_sizes.insert(key.clone(), (w, ht));
            }
        });
    }
    VISIBLE.store(false, Ordering::SeqCst);
    run_ui(|u| {
        u.menu = None;
        u.save_tabs();
    });
    unsafe {
        let _ = ShowWindow(h, SW_HIDE);
        let _ = KillTimer(Some(h), TIMER_BLINK);
    }
    crate::bubble::set_active(false);
    let grace = cur.grace_seconds;
    if grace == 0 {
        destroy();
    } else {
        unsafe { SetTimer(Some(h), TIMER_DESTROY, (grace.min(86400) * 1000) as u32, None) };
    }
}

pub fn destroy() {
    if let Some(h) = hwnd() {
        VISIBLE.store(false, Ordering::SeqCst);
        unsafe {
            let _ = DestroyWindow(h);
        }
        crate::bubble::set_active(false);
    }
}

fn create_window() -> Option<HWND> {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        static REGISTERED: AtomicBool = AtomicBool::new(false);
        if !REGISTERED.swap(true, Ordering::SeqCst) {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
                hIcon: LoadIconW(Some(hinstance), PCWSTR(32512 as _)).unwrap_or_default(),
                hbrBackground: bg_brush(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        }
        let (x, y, w, h) = placement(None);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            CLASS,
            w!("Caret"),
            WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()?;
        // Keep the DWM shadow (and Windows 11 rounded corners) on a frameless window.
        let m = MARGINS { cxLeftWidth: 1, cxRightWidth: 1, cyTopHeight: 1, cyBottomHeight: 1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &m);
        // No show/hide fade: it would animate the window before its first frame is painted.
        let off: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &off as *const i32 as *const _, 4);
        apply_frame_mode(hwnd);
        HWND_PANEL.store(hwnd.0 as isize, Ordering::SeqCst);
        let dpi = GetDpiForWindow(hwnd).max(96);
        run_ui(|u| {
            u.hwnd = Some(hwnd);
            if u.dpi != dpi {
                u.dpi = dpi;
                u.mono = None;
            }
        });
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_FRAMECHANGED);
        apply_opacity(hwnd);
        windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true);
        Some(hwnd)
    }
}

/// Panel rect next to the bubble, inside the bubble's monitor work area.
fn placement(current: Option<(i32, i32)>) -> (i32, i32, i32, i32) {
    let s = store().get();
    let Some((b, work, dpi)) = crate::bubble::anchor() else {
        return (100, 100, s.panel_width as i32, s.panel_height as i32);
    };
    let scale = dpi as f32 / 96.0;
    let (lw, lh) = s.panel_sizes.get(&monitor_key(&b)).copied().unwrap_or((s.panel_width, s.panel_height));
    let (pw, ph) = current.unwrap_or(((lw as f32 * scale) as i32, (lh as f32 * scale) as i32));
    let pw = pw.min(work.right - work.left);
    let ph = ph.min(work.bottom - work.top);
    let gap = (10.0 * scale) as i32;
    let (bcx, bcy) = ((b.left + b.right) / 2, (b.top + b.bottom) / 2);
    let (wcx, wcy) = ((work.left + work.right) / 2, (work.top + work.bottom) / 2);
    // Open toward the screen centre from the bubble.
    let x = if bcx >= wcx { b.right - pw } else { b.left };
    let y = if bcy >= wcy { b.top - gap - ph } else { b.bottom + gap };
    (x.clamp(work.left, work.right - pw), y.clamp(work.top, work.bottom - ph), pw, ph)
}

fn position(h: HWND, from_settings: bool) {
    let current = if from_settings {
        None
    } else {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(h, &mut r);
        }
        Some((r.right - r.left, r.bottom - r.top))
    };
    let (x, y, w, ht) = placement(current);
    unsafe {
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), x, y, w, ht, SWP_NOACTIVATE);
    }
}

/// While the window grows, DWM fills the area not yet painted using the window's light/dark
/// mode (white by default). Match it to the theme so resize edges stay dark on dark themes.
fn apply_frame_mode(h: HWND) {
    static FOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let bg = th().bg;
    let key = ((h.0 as u64) << 32) ^ bg as u64;
    if FOR.swap(key, Ordering::SeqCst) == key {
        return;
    }
    let (r, g, b) = ((bg >> 16) & 0xff, (bg >> 8) & 0xff, bg & 0xff);
    let dark: i32 = (r * 299 + g * 587 + b * 114 < 128_000) as i32;
    unsafe {
        let p = &dark as *const i32 as *const _;
        if DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, p, 4).is_err() {
            // Windows 10 before 20H1 used attribute 19.
            let _ = DwmSetWindowAttribute(h, windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(19), p, 4);
        }
        // Windows 11: the not-yet-painted area is filled with the caption colour, so use the
        // exact theme background (COLORREF is 0x00BBGGRR). Ignored on Windows 10.
        let cr: u32 = (b << 16) | (g << 8) | r;
        let _ = DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR, &cr as *const u32 as *const _, 4);
    }
}

/// Layered-window alpha for opacity < 100 % (the plain window path is kept otherwise).
fn apply_opacity(h: HWND) {
    let op = store().get().opacity.clamp(30, 100) as u32;
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as isize;
        if op < 100 {
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | layered);
            let _ = SetLayeredWindowAttributes(h, COLORREF(0), (op * 255 / 100) as u8, LWA_ALPHA);
        } else if ex & layered != 0 {
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex & !layered);
        }
    }
    invalidate();
}

/// Monitor device name for a screen rect (key for per-monitor panel sizes).
fn monitor_key(r: &RECT) -> String {
    unsafe {
        let mon = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(mon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
            return String::new();
        }
        let n = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
        String::from_utf16_lossy(&mi.szDevice[..n])
    }
}

/// Snap a window rect being dragged to its monitor's work-area edges.
fn snap_rect(h: HWND, rc: &mut RECT) {
    let scale = unsafe { GetDpiForWindow(h) }.max(96) as f32 / 96.0;
    let near = (14.0 * scale) as i32;
    let work = unsafe {
        let mon = MonitorFromRect(rc, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return;
        }
        mi.rcWork
    };
    let (w, ht) = (rc.right - rc.left, rc.bottom - rc.top);
    let dx = if (rc.left - work.left).abs() < near {
        work.left - rc.left
    } else if (rc.right - work.right).abs() < near {
        work.right - rc.right
    } else {
        0
    };
    let dy = if (rc.top - work.top).abs() < near {
        work.top - rc.top
    } else if (rc.bottom - work.bottom).abs() < near {
        work.bottom - rc.bottom
    } else {
        0
    };
    rc.left += dx;
    rc.top += dy;
    rc.right = rc.left + w;
    rc.bottom = rc.top + ht;
}

fn save_settings(next: Settings, autostart: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let st = store();
    let old = st.get();
    let mut msg = match st.save(next.clone()) {
        Ok(()) => "Saved".to_string(),
        Err(e) => e,
    };
    if old.hotkey != next.hotkey {
        if let Err(e) = crate::register_hotkey(app(), &old.hotkey, &next.hotkey) {
            msg = e;
        }
    }
    if old.bubble_visible != next.bubble_visible {
        crate::bubble::set_visible(next.bubble_visible);
    }
    if old.hide_bubble_fullscreen != next.hide_bubble_fullscreen {
        crate::bubble::recheck_fullscreen();
    }
    let al = app().autolaunch();
    if al.is_enabled().unwrap_or(!autostart) != autostart {
        let r = if autostart { al.enable() } else { al.disable() };
        if let Err(e) = r {
            msg = format!("autostart: {e}");
        }
    }
    if old.opacity != next.opacity {
        if let Some(h) = hwnd() {
            apply_opacity(h);
        }
    }
    if old.theme != next.theme {
        set_theme(&next.theme);
    }
    if old.shell_integration != next.shell_integration || old.custom_profiles.len() != next.custom_profiles.len() {
        msg.push_str(" · applies to new tabs");
    }
    run_ui(|u| {
        u.profiles = None;
        if old.font_family != next.font_family || old.font_size != next.font_size {
            u.mono = None;
            u.resize_active();
        }
        if let Some(Tab::Settings(f)) = u.tabs.get_mut(u.active) {
            f.status = msg;
        }
        u.acts.push(Act::Timer(TIMER_STATUS, 2500));
    });
}

// ---- form widgets -------------------------------------------------------------------

fn checkbox(cv: &Canvas, x: f32, y: f32, label: &str, on: bool) -> R {
    let ui13 = gfx::ui(13.0);
    let b = R::new(x, y + 3.5, 13.0, 13.0);
    if on {
        cv.round(b, 3.0, C::rgb(th().accent));
        cv.line(b.x + 3.0, b.y + 6.5, b.x + 5.5, b.y + 9.0, C::rgb(th().bg), 1.6, true);
        cv.line(b.x + 5.5, b.y + 9.0, b.x + 10.0, b.y + 4.0, C::rgb(th().bg), 1.6, true);
    } else {
        cv.round(b, 3.0, C::rgb(th().bar));
        cv.stroke_round(b, 3.0, C::rgb(th().muted), 1.0);
    }
    let tw = gfx::measure(label, &ui13);
    cv.text(label, &ui13, R::new(x + 21.0, y, tw + 4.0, 20.0), C::rgb(th().text));
    R::new(x, y, 21.0 + tw, 20.0)
}

/// kind: 0 primary (green), 1 secondary, 2 disabled.
fn button(cv: &Canvas, x: f32, y: f32, label: &str, kind: u8, hover: bool) -> R {
    let w = gfx::measure(label, &gfx::ui(13.0)).ceil() + 28.0;
    let r = R::new(x, y, w, 30.0);
    let (fill, border, text) = match kind {
        0 => (if hover { 0x2ea043 } else { 0x238636 }, 0x2ea043, 0xffffff),
        1 => (if hover { th().border } else { th().surface2 }, th().border, th().text),
        3 => (if hover { 0xf85149 } else { 0xda3633 }, 0xf85149, 0xffffff),
        _ => (th().surface, th().border, th().muted),
    };
    cv.round(r, 6.0, C::rgb(fill));
    cv.stroke_round(r, 6.0, C::rgb(border), 1.0);
    cv.text(label, &gfx::format("Segoe UI", 13.0, false, Align::Center), r, C::rgb(text));
    r
}

// ---- clipboard ----------------------------------------------------------------------

fn clipboard_get(h: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(h)).ok()?;
        let mut out = None;
        if let Ok(hmem) = GetClipboardData(13 /* CF_UNICODETEXT */) {
            let g = HGLOBAL(hmem.0);
            let p = GlobalLock(g) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

fn clipboard_set(h: HWND, text: &str) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    unsafe {
        if OpenClipboard(Some(h)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(g) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(g);
                let _ = SetClipboardData(13, Some(HANDLE(g.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

// ---- colours ------------------------------------------------------------------------

fn idx_color(i: u8) -> u32 {
    match i {
        0..=15 => th().ansi[i as usize],
        16..=231 => {
            let i = i - 16;
            let v = [0u32, 95, 135, 175, 215, 255];
            (v[(i / 36) as usize] << 16) | (v[((i / 6) % 6) as usize] << 8) | v[(i % 6) as usize]
        }
        _ => {
            let g = 8 + 10 * (i as u32 - 232);
            (g << 16) | (g << 8) | g
        }
    }
}

fn color(c: vt100::Color, bold: bool) -> Option<u32> {
    match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(idx_color(if bold && i < 8 { i + 8 } else { i })),
        vt100::Color::Rgb(r, g, b) => Some(((r as u32) << 16) | ((g as u32) << 8) | b as u32),
    }
}

/// (foreground, optional background) of a cell.
fn cell_colors(cell: &vt100::Cell) -> (C, Option<u32>) {
    let fg = color(cell.fgcolor(), cell.bold());
    let bg = color(cell.bgcolor(), false);
    let (fg, bg) = if cell.inverse() { (bg.unwrap_or(th().bg), Some(fg.unwrap_or(th().text))) } else { (fg.unwrap_or(th().text), bg) };
    (C(fg, if cell.dim() { 0.5 } else { 1.0 }), bg)
}

fn is_word_char(s: &str) -> bool {
    match s.chars().next() {
        None => false,
        Some(c) => !c.is_whitespace() && !" ()[]{}',\"`│".contains(c),
    }
}

/// Visible-row index -> absolute line (stable while output scrolls).
fn abs_line(dropped: u64, sb_len: usize, scroll: usize, row: u16) -> i64 {
    dropped as i64 + (sb_len as i64 - scroll as i64) + row as i64
}

/// Text between two positions; temporarily moves the scrollback view.
fn extract(t: &mut Term, sel: Sel) -> String {
    let dropped = t.parser.callbacks().dropped as i64;
    let scr = t.parser.screen_mut();
    let sb = scr.scrollback_len() as i64;
    let (rows, cols) = scr.size();
    let (rows, cols) = (rows.get() as i64, cols.get());
    let saved = scr.scrollback();
    let (s, e) = sel.ordered();
    let mut out = String::new();
    for line in s.line..=e.line {
        let idx = line - dropped;
        if idx < 0 {
            continue;
        }
        if idx >= sb + rows {
            break;
        }
        let (off, r) = if idx >= sb { (0, idx - sb) } else { (sb - idx, 0) };
        scr.set_scrollback(off as usize);
        let c0 = if line == s.line { s.col } else { 0 };
        let c1 = if line == e.line { e.col } else { cols };
        let mut row = String::new();
        for c in c0..c1.min(cols) {
            match scr.cell(r as u16, c) {
                Some(cell) if cell.is_wide_continuation() => {}
                Some(cell) if cell.has_contents() => row.push_str(cell.contents()),
                _ => row.push(' '),
            }
        }
        let wrapped = scr.row_wrapped(r as u16) && c1 == cols;
        if wrapped {
            out.push_str(&row);
        } else {
            out.push_str(row.trim_end());
            if line != e.line {
                out.push_str("\r\n");
            }
        }
    }
    scr.set_scrollback(saved);
    out
}

/// Format for a menu / tab glyph. The gear is drawn small in Segoe UI Symbol, so it is
/// scaled up to match the other icons.
fn glyph_fmt(glyph: &str, size: f32) -> windows::Win32::Graphics::DirectWrite::IDWriteTextFormat {
    let size = if glyph == "⚙" { size * 1.35 } else { size };
    gfx::format("Segoe UI Symbol", size, false, Align::Center)
}

fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "pwsh" | "powershell" => "❯",
        "cmd" => "›",
        "git" => "⎇",
        "wsl" => "🐧",
        "msys2" => "M",
        "custom" => "★",
        "settings" => "⚙",
        "scripts" => "▶",
        _ => "›",
    }
}

// ---- Ui behaviour -------------------------------------------------------------------

impl Ui {
    fn profiles(&mut self) -> &Vec<Profile> {
        if self.profiles.is_none() {
            self.profiles = Some(profiles::all(&store().get()));
        }
        self.profiles.as_ref().unwrap()
    }

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn snap(&self, v: f32) -> f32 {
        (v * self.scale()).round() / self.scale()
    }

    fn mono(&mut self) -> &Mono {
        if self.mono.is_none() {
            let s = store().get();
            let size = (s.font_size as f32 + self.zoom).clamp(6.0, 72.0);
            self.mono = Mono::new(&s.font_family, size, self.scale())
                .or_else(|| Mono::new("Consolas", 13.0, self.scale()));
        }
        self.mono.as_ref().expect("no usable monospace font")
    }

    /// Terminal content rectangle for the current window size.
    fn compute_term_area(&mut self) {
        let (w, h) = self.size;
        let x = self.snap(1.0 + 8.0);
        let y = self.snap(1.0 + BAR_H + 6.0);
        self.tab_area = R::new(x, y, (w - 1.0 - x).max(0.0), (h - 1.0 - 4.0 - y).max(0.0));
        self.term_area = self.tab_area;
        self.pane_rects.clear();
        self.dividers.clear();
        let scale = self.scale();
        let snap = move |v: f32| (v * scale).round() / scale;
        if let Some(Tab::Term(t)) = self.tabs.get(self.active) {
            t.layout.layout(self.tab_area, &snap, &mut vec![], &mut self.pane_rects, &mut self.dividers);
            if let Some(r) = self.pane_rects.iter().find(|p| p.0 == t.s.id) {
                self.term_area = r.1;
            }
        }
    }

    fn grid_size(&mut self) -> (u16, u16) {
        if self.tab_area.w <= 0.0 {
            let s = store().get();
            self.size = (s.panel_width as f32, s.panel_height as f32);
            self.compute_term_area();
        }
        let area = self.term_area;
        self.grid_for(area)
    }

    /// Rows and columns that fit in a pane rect.
    fn grid_for(&mut self, area: R) -> (u16, u16) {
        let m = self.mono();
        let cols = ((area.w - SCROLLBAR_W) / m.cell_w).floor().max(10.0) as u16;
        let rows = (area.h / m.cell_h).floor().max(2.0) as u16;
        (rows, cols)
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(msg.into());
        self.acts.push(Act::Timer(TIMER_TOAST, 3000));
    }

    /// Start a shell for a new tab (not yet inserted).
    fn spawn(&mut self, profile_id: Option<&str>, cwd: Option<String>) -> Option<TermTab> {
        let s = store().get();
        let Some(p) = profiles::find(&s, profile_id) else {
            self.toast("No shell profiles found");
            return None;
        };
        let _ = s;
        let (rows, cols) = self.grid_size();
        self.spawn_session(&p, rows, cols, cwd).map(TermTab::new)
    }

    fn spawn_session(&mut self, p: &Profile, rows: u16, cols: u16, cwd: Option<String>) -> Option<Arc<Session>> {
        let s = store().get();
        match sessions().create(p, rows, cols, s.scrollback.min(100_000), cwd.as_deref(), s.shell_integration) {
            Ok(sess) => Some(sess),
            Err(e) => {
                self.toast(e);
                None
            }
        }
    }

    fn spawn_saved(&mut self, st: &SavedTab) -> Option<TermTab> {
        let mut t = match &st.layout {
            Some(node) => {
                let (mut panes, mut focus) = (vec![], None);
                let layout = self.spawn_node(node, &mut panes, &mut focus)?;
                let focus = focus.and_then(|id| panes.iter().position(|p: &Pane| p.s.id == id)).unwrap_or(0);
                TermTab { panes, focus, layout, name: None, color: None, seen: 0, bell: false }
            }
            None => self.spawn(Some(&st.profile_id), st.cwd.clone())?,
        };
        t.name = st.name.clone();
        t.color = st.color;
        Some(t)
    }

    /// Start the shells of a saved split layout. Panes that fail to start are left out.
    fn spawn_node(&mut self, n: &SavedNode, panes: &mut Vec<Pane>, focus: &mut Option<u32>) -> Option<Node> {
        match n {
            SavedNode::Pane { profile_id, cwd, focused } => {
                let s = store().get();
                let p = profiles::find(&s, Some(profile_id))?;
                let (rows, cols) = self.grid_size();
                let sess = self.spawn_session(&p, rows, cols, cwd.clone())?;
                if *focused {
                    *focus = Some(sess.id);
                }
                let id = sess.id;
                panes.push(Pane::new(sess));
                Some(Node::Leaf(id))
            }
            SavedNode::Split { side, ratio, a, b } => {
                let a = self.spawn_node(a, panes, focus);
                let b = self.spawn_node(b, panes, focus);
                match (a, b) {
                    (Some(a), Some(b)) => {
                        Some(Node::Split { side: *side, ratio: ratio.clamp(0.1, 0.9), a: Box::new(a), b: Box::new(b) })
                    }
                    (Some(n), None) | (None, Some(n)) => Some(n),
                    _ => None,
                }
            }
        }
    }

    /// Split the focused pane: `side` = new pane to the right, otherwise below; None picks
    /// the longer direction. The new pane runs the same shell in the same folder.
    fn split_pane(&mut self, side: Option<bool>) {
        let r = self.term_area;
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return };
        let (profile_id, cwd, cur) = (t.s.profile_id.clone(), t.s.cwd(), t.s.id);
        let m = self.mono();
        let side = side.unwrap_or(r.w / m.cell_w >= 2.2 * (r.h / m.cell_h));
        let half = if side {
            R::new(r.x, r.y, (r.w - PANE_GAP) / 2.0, r.h)
        } else {
            R::new(r.x, r.y, r.w, (r.h - PANE_GAP) / 2.0)
        };
        let (rows, cols) = self.grid_for(half);
        let m = self.mono();
        if (half.w - SCROLLBAR_W) / m.cell_w < MIN_PANE_COLS as f32 || half.h / m.cell_h < MIN_PANE_ROWS as f32 {
            self.toast("Not enough room to split this pane");
            return;
        }
        let s = store().get();
        let Some(p) = profiles::find(&s, Some(&profile_id)) else { return };
        let Some(sess) = self.spawn_session(&p, rows, cols, cwd) else { return };
        let Some(Tab::Term(t)) = self.tabs.get_mut(self.active) else { return };
        t.layout.split_leaf(cur, sess.id, side);
        t.panes.push(Pane::new(sess));
        t.focus = t.panes.len() - 1;
        self.after_pane_change();
    }

    /// Focus moved or the layout changed: recompute rects, resize, drop pane-bound state.
    fn after_pane_change(&mut self) {
        self.find = None;
        self.selecting = false;
        self.blink_on = true;
        self.compute_term_area();
        self.resize_active();
        self.save_tabs();
    }

    fn focus_pane(&mut self, k: usize) {
        let Some(Tab::Term(t)) = self.tabs.get_mut(self.active) else { return };
        if k < t.panes.len() && k != t.focus {
            t.focus = k;
            self.find = None;
            self.selecting = false;
            self.blink_on = true;
            self.compute_term_area();
        }
    }

    /// Alt+arrow: focus the neighbouring pane. False if there is none (key goes to the shell).
    fn move_focus(&mut self, dx: i32, dy: i32) -> bool {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return false };
        if t.panes.len() < 2 {
            return false;
        }
        let Some(&(_, cur)) = self.pane_rects.iter().find(|p| p.0 == t.s.id) else { return false };
        let others: Vec<(u32, R)> = self.pane_rects.iter().copied().filter(|p| p.0 != t.s.id).collect();
        match neighbor(&others, cur, dx, dy).and_then(|id| t.pane_index(id)) {
            Some(k) => {
                self.focus_pane(k);
                true
            }
            None => true, // at the edge: still swallow the key
        }
    }

    /// Copy the folder of tab `i`'s focused pane.
    fn copy_path(&mut self, i: usize) {
        let Some(h) = self.hwnd else { return };
        match self.tabs.get(i) {
            Some(Tab::Term(t)) => match t.s.cwd() {
                Some(c) => {
                    clipboard_set(h, &c);
                    self.toast("Folder path copied");
                }
                None => self.toast("This shell hasn't reported its folder"),
            },
            _ => {}
        }
    }

    /// Close every tab but `keep` (or only those to its right), asking once if any is busy.
    fn close_tabs(&mut self, keep: usize, right_only: bool) {
        let targets: Vec<usize> = (0..self.tabs.len()).filter(|&i| if right_only { i > keep } else { i != keep }).collect();
        let mut ids = vec![];
        let (mut settings, mut busy) = ([false; 2], false);
        for &i in &targets {
            match &self.tabs[i] {
                Tab::Term(t) => {
                    ids.push(t.panes[0].s.id);
                    busy |= t.busy();
                }
                Tab::Settings(_) => settings[0] = true,
                Tab::Scripts(_) => settings[1] = true,
            }
        }
        if targets.is_empty() {
            return;
        }
        if busy && store().get().confirm_close_busy {
            self.confirm = Some(Confirm {
                title: format!("Close {} tabs?", targets.len()),
                body: "Some of these tabs are still running a program. Closing them will stop it.".into(),
                yes: "Close tabs",
                danger: true,
                act: ConfirmAct::CloseTabs(ids, settings),
            });
            return;
        }
        self.close_tabs_now(&ids, settings);
    }

    fn close_tabs_now(&mut self, ids: &[u32], settings: [bool; 2]) {
        if settings[0] {
            if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Settings(_))) {
                self.close_tab(i);
            }
        }
        if settings[1] {
            if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Scripts(_))) {
                self.close_tab(i);
            }
        }
        for &id in ids {
            if let Some(i) = self.tab_of_session(id) {
                self.close_tab(i);
            }
        }
    }

    /// Ctrl+Up/Down: scroll the previous/next prompt to the top. False (key goes to the
    /// shell) without prompt marks, on the alternate screen or when the app wants the mouse.
    fn jump_prompt(&mut self, back: bool) -> bool {
        if self.mouse_mode().is_some() {
            return false;
        }
        let Some(t) = self.term() else { return false };
        let target = {
            let term = t.s.term.lock();
            let scr = term.parser.screen();
            if scr.alternate_screen() {
                return false;
            }
            let cb = term.parser.callbacks();
            let (dropped, sb) = (cb.dropped, scr.scrollback_len());
            let marks: Vec<u64> = cb.marks.iter().map(|m| m.0).filter(|&l| l >= dropped).collect();
            if marks.is_empty() {
                return false;
            }
            let top = dropped + (sb - t.scroll.min(sb)) as u64;
            let idx = |l: u64| (l - dropped) as usize; // row in scrollback + screen
            if back {
                marks.iter().rev().find(|&&l| l < top).map(|&l| sb.saturating_sub(idx(l)))
            } else {
                Some(marks.iter().find(|&&l| l > top).map(|&l| sb.saturating_sub(idx(l))).unwrap_or(0))
            }
        };
        if let Some(scroll) = target {
            t.scroll = scroll;
        }
        true
    }

    /// Close the focused pane, asking first if it is running a program. The last pane
    /// closes the tab.
    fn request_close_pane(&mut self) {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else {
            self.request_close(self.active);
            return;
        };
        if t.panes.len() < 2 {
            self.request_close(self.active);
            return;
        }
        if store().get().confirm_close_busy && t.s.busy() {
            self.confirm = Some(Confirm {
                title: "Close this pane?".into(),
                body: format!("\"{}\" is still running a program. Closing the pane will stop it.", t.s.title()),
                yes: "Close pane",
                danger: true,
                act: ConfirmAct::ClosePane(t.s.id),
            });
            return;
        }
        let id = t.s.id;
        self.close_pane(id);
    }

    /// Close the pane running session `id` (in whichever tab holds it).
    fn close_pane(&mut self, id: u32) {
        let Some(i) = self.tab_of_session(id) else { return };
        let Some(Tab::Term(t)) = self.tabs.get_mut(i) else { return };
        if t.panes.len() < 2 {
            self.close_tab(i);
            return;
        }
        let mut order = vec![];
        t.layout.leaves(&mut order);
        let pos = order.iter().position(|&l| l == id).unwrap_or(0);
        let focus_id = t.s.id;
        sessions().close(id);
        let layout = std::mem::replace(&mut t.layout, Node::Leaf(0));
        t.layout = layout.without(id).unwrap_or(Node::Leaf(0));
        if let Some(k) = t.pane_index(id) {
            t.panes.remove(k);
        }
        // Focus the pane next to it in layout order, or keep the current focus.
        let next = if focus_id == id { order.get(if pos > 0 { pos - 1 } else { 1 }).copied() } else { Some(focus_id) };
        t.focus = next.and_then(|n| t.pane_index(n)).unwrap_or(0);
        if i == self.active {
            self.after_pane_change();
        } else {
            self.save_tabs();
        }
    }

    fn insert_tab(&mut self, at: usize, t: TermTab) {
        self.rename = None;
        self.ctx = None;
        let at = at.min(self.tabs.len());
        self.tabs.insert(at, Tab::Term(t));
        self.activate(at);
        self.save_tabs();
    }

    fn active_cwd(&self) -> Option<String> {
        match self.tabs.get(self.active) {
            Some(Tab::Term(t)) => t.s.cwd(),
            _ => None,
        }
    }


    fn new_terminal(&mut self, profile_id: Option<String>) {
        let cwd = if store().get().new_tab_inherit_cwd { self.active_cwd() } else { None };
        if let Some(t) = self.spawn(profile_id.as_deref(), cwd) {
            self.insert_tab(self.tabs.len(), t);
        }
    }

    /// Open a new tab with the same shell, folder, name and colour right after tab `i`.
    fn duplicate_tab(&mut self, i: usize) {
        let Some(Tab::Term(src)) = self.tabs.get(i) else { return };
        let st = src.saved();
        if let Some(t) = self.spawn_saved(&st) {
            self.insert_tab(i + 1, t);
        }
    }

    fn reopen_closed(&mut self) {
        let Some(st) = self.closed.pop() else {
            self.toast("No recently closed tabs");
            return;
        };
        if let Some(t) = self.spawn_saved(&st) {
            self.insert_tab(self.tabs.len(), t);
        }
    }

    /// Reopen last run's tabs. False if there was nothing to restore.
    fn restore_tabs(&mut self) -> bool {
        let Some(saved) = std::fs::read_to_string(tabs_path()).ok().and_then(|s| serde_json::from_str::<SavedTabs>(&s).ok()) else {
            return false;
        };
        for st in &saved.tabs {
            if let Some(t) = self.spawn_saved(st) {
                self.tabs.push(Tab::Term(t));
            }
        }
        if self.tabs.is_empty() {
            return false;
        }
        self.activate(saved.active.min(self.tabs.len() - 1));
        self.save_tabs();
        true
    }

    /// Write the terminal tabs to tabs.json (UI thread only: the state is thread-local).
    fn save_tabs(&mut self) {
        let mut saved = SavedTabs::default();
        for (i, t) in self.tabs.iter().enumerate() {
            if let Tab::Term(t) = t {
                if i == self.active {
                    saved.active = saved.tabs.len();
                }
                saved.tabs.push(t.saved());
            }
        }
        self.saved_cwds = self.tabs.iter().filter_map(|t| if let Tab::Term(t) = t { Some(t.cwds()) } else { None }).flatten().collect();
        if let Ok(json) = serde_json::to_string_pretty(&saved) {
            let _ = crate::config::write_atomic(&tabs_path(), json.as_bytes());
        }
    }

    /// Save again when a shell reports a new folder.
    fn save_tabs_if_moved(&mut self) {
        let now: Vec<Option<String>> =
            self.tabs.iter().filter_map(|t| if let Tab::Term(t) = t { Some(t.cwds()) } else { None }).flatten().collect();
        if now != self.saved_cwds {
            self.save_tabs();
        }
    }

    /// Close a tab, asking first if its shell is still running a program.
    fn request_close(&mut self, i: usize) {
        if let Some(Tab::Term(t)) = self.tabs.get(i) {
            if store().get().confirm_close_busy && t.busy() {
                self.confirm = Some(Confirm {
                    title: "Close this tab?".into(),
                    body: format!("\"{}\" is still running a program. Closing the tab will stop it.", t.title()),
                    yes: "Close tab",
                    danger: true,
                    act: ConfirmAct::CloseTab(t.s.id),
                });
                return;
            }
        }
        self.close_tab(i);
    }

    fn confirm_yes(&mut self) {
        let Some(c) = self.confirm.take() else { return };
        match c.act {
            ConfirmAct::CloseTab(id) => {
                if let Some(i) = self.tab_of_session(id) {
                    self.close_tab(i);
                }
            }
            ConfirmAct::ClosePane(id) => self.close_pane(id),
            ConfirmAct::CloseTabs(ids, settings) => self.close_tabs_now(&ids, settings),
            ConfirmAct::Paste(text) => self.paste_term(text),
            ConfirmAct::DeleteScript(c, s) => self.delete_item(&c, Some(&s)),
            ConfirmAct::DeleteCollection(c) => self.delete_item(&c, None),
        }
    }

    fn zoom(&mut self, step: i32) {
        self.zoom = if step == 0 { 0.0 } else { (self.zoom + step as f32).clamp(-8.0, 40.0) };
        self.mono = None;
        self.resize_active();
        let base = store().get().font_size as f32;
        let size = (base + self.zoom).clamp(6.0, 72.0);
        self.toast(format!("Font size {size}  ·  Ctrl+0 resets"));
    }

    fn clear_scrollback(&mut self) {
        if let Some(t) = self.term() {
            t.s.clear_scrollback();
            t.scroll = 0;
            t.sel = None;
        }
    }

    fn open_find(&mut self) {
        if !matches!(self.tabs.get(self.active), Some(Tab::Term(_))) {
            return;
        }
        match &mut self.find {
            Some(f) => {
                f.focused = true;
                f.field.select_all();
            }
            None => {
                self.find = Some(Find {
                    field: Field::new("", String::new()),
                    focused: true,
                    matches: vec![],
                    cur: None,
                    seen_output: 0,
                    seen_query: None,
                    scanned: Instant::now(),
                });
            }
        }
        self.blink_on = true;
    }

    /// Recompute matches when the query or the terminal output changed.
    fn find_refresh(&mut self) {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else {
            self.find = None;
            return;
        };
        let s = t.s.clone();
        let Some(f) = &mut self.find else { return };
        let out = s.output.load(Ordering::Relaxed);
        let query_changed = f.seen_query.as_deref() != Some(f.field.value.as_str());
        if !query_changed && (f.seen_output == out || f.scanned.elapsed().as_millis() < 300) {
            if f.seen_output != out {
                self.acts.push(Act::Timer(TIMER_FIND, 320)); // rescan once output settles
            }
            return;
        }
        f.scanned = Instant::now();
        f.seen_query = Some(f.field.value.clone());
        f.seen_output = out;
        let q = f.field.value.to_lowercase();
        f.matches = if q.is_empty() { vec![] } else { find_matches(&mut s.term.lock(), &q) };
        let n = f.matches.len();
        f.cur = if n == 0 {
            None
        } else if query_changed {
            Some(n - 1)
        } else {
            f.cur.map(|c| c.min(n - 1))
        };
        if query_changed {
            self.scroll_to_match();
        }
    }

    /// Next match: `older` goes up (towards the top of the scrollback).
    fn find_step(&mut self, older: bool) {
        self.find_refresh();
        let Some(f) = &mut self.find else { return };
        let n = f.matches.len();
        if n == 0 {
            return;
        }
        f.cur = Some(match f.cur {
            None => n - 1,
            Some(c) if older => (c + n - 1) % n,
            Some(c) => (c + 1) % n,
        });
        self.scroll_to_match();
    }

    fn scroll_to_match(&mut self) {
        let Some(line) = self.find.as_ref().and_then(|f| f.cur.map(|c| f.matches[c].0)) else { return };
        let (rows, _) = self.grid_size();
        let Some(t) = self.term() else { return };
        let (dropped, sb) = {
            let term = t.s.term.lock();
            (term.parser.callbacks().dropped as i64, term.parser.screen().scrollback_len() as i64)
        };
        let idx = line - dropped;
        if idx < 0 {
            return;
        }
        let top = sb - t.scroll as i64;
        if idx >= top && idx < top + rows as i64 {
            return;
        }
        t.scroll = (sb - idx + rows as i64 / 2).clamp(0, sb) as usize;
    }

    fn path_at(&self, row: u16, col: u16) -> Option<String> {
        let cells = self.row_cells(row);
        let (s, e) = Self::word_bounds(&cells, col, |c| !c.is_empty() && !c.chars().all(char::is_whitespace) && !"\"'`<>|".contains(c))?;
        let word: String = cells[s as usize..e as usize].concat();
        resolve_path(&word, self.active_cwd().as_deref())
    }

    fn start_rename(&mut self, i: usize) {
        if let Some(Tab::Term(t)) = self.tabs.get(i) {
            let mut f = Field::new("", t.title());
            f.select_all();
            self.rename = Some((i, f));
            self.blink_on = true;
        }
    }

    /// Apply the inline rename; an empty name goes back to the shell's own title.
    fn commit_rename(&mut self) {
        if let Some((i, f)) = self.rename.take() {
            if let Some(Tab::Term(t)) = self.tabs.get_mut(i) {
                let v = f.value.trim();
                t.name = (!v.is_empty()).then(|| v.to_string());
            }
            self.save_tabs();
        }
    }

    fn open_settings(&mut self) {
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Settings(_))) {
            self.activate(i);
            return;
        }
        self.tabs.push(Tab::Settings(Form::new(&store().get())));
        self.activate(self.tabs.len() - 1);
    }

    /// Index of the tab running session `id`.
    fn tab_of_session(&self, id: u32) -> Option<usize> {
        self.tabs.iter().position(|t| matches!(t, Tab::Term(t) if t.pane_index(id).is_some()))
    }

    fn focus_session(&mut self, id: u32) {
        if let Some(i) = self.tab_of_session(id) {
            self.activate(i);
            if let Some(Tab::Term(t)) = self.tabs.get(i) {
                if let Some(k) = t.pane_index(id) {
                    self.focus_pane(k);
                }
            }
        }
    }

    /// Notify about a long command that finished where the user can't see it.
    fn on_command_finished(&mut self, id: u32, f: crate::pty::Finished) {
        let s = store().get();
        if !s.notify_on_finish || f.millis < s.notify_after_seconds.max(1) * 1000 {
            return;
        }
        let Some(i) = self.tab_of_session(id) else { return };
        let panel_focused = VISIBLE.load(Ordering::SeqCst)
            && hwnd().is_some_and(|h| unsafe { GetForegroundWindow() } == h);
        if panel_focused && i == self.active {
            return;
        }
        let failed = f.exit.is_some_and(|c| c != 0);
        let title = match self.tabs.get_mut(i) {
            Some(Tab::Term(t)) => {
                if i != self.active || !VISIBLE.load(Ordering::SeqCst) {
                    t.bell = true;
                }
                t.title()
            }
            _ => return,
        };
        if !VISIBLE.load(Ordering::SeqCst) {
            crate::bubble::set_attention(if failed { 2 } else { 1 });
        }
        let head = match f.exit {
            Some(0) => "Command finished".to_string(),
            Some(c) => format!("Command failed (exit {c})"),
            None => "Command finished".to_string(),
        };
        let what = if f.cmd.is_empty() { String::new() } else { format!("{}\n", ellipsize(&f.cmd, 120)) };
        let body = format!("{what}{} in {title}", fmt_duration(f.millis));
        LAST_NOTIFIED.store(id, Ordering::SeqCst);
        use tauri_plugin_notification::NotificationExt;
        let _ = app().notification().builder().title(head).body(body).show();
    }

    fn activate(&mut self, i: usize) {
        if i < self.tabs.len() {
            if i != self.active {
                self.find = None;
            }
            if let Tab::Term(t) = &mut self.tabs[i] {
                t.bell = false;
                t.seen = t.output();
                self.last_term = Some(t.s.id);
            }
            self.active = i;
            self.selecting = false;
            self.blink_on = true;
            self.compute_term_area();
            self.resize_active();
        }
    }

    /// Resize every pane of the active tab to its rect.
    fn resize_active(&mut self) {
        let _ = self.grid_size(); // makes sure the layout exists
        let rects = self.pane_rects.clone();
        for (id, r) in rects {
            let (rows, cols) = self.grid_for(r);
            if let Some(Tab::Term(t)) = self.tabs.get(self.active) {
                if let Some(k) = t.pane_index(id) {
                    t.panes[k].s.resize(rows, cols);
                }
            }
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.ctx = None;
        self.rename = None;
        if let Tab::Term(t) = &self.tabs[i] {
            self.closed.push(t.saved());
            if self.closed.len() > 10 {
                self.closed.remove(0);
            }
            for p in &t.panes {
                sessions().close(p.s.id);
            }
        }
        if i == self.active {
            self.find = None;
        }
        self.tabs.remove(i);
        if !self.tabs.is_empty() {
            let next = if i < self.active || self.active >= self.tabs.len() { self.active.saturating_sub(1) } else { self.active };
            self.activate(next.min(self.tabs.len() - 1));
        } else {
            self.active = 0;
        }
        self.save_tabs();
    }

    fn term(&mut self) -> Option<&mut TermTab> {
        match self.tabs.get_mut(self.active) {
            Some(Tab::Term(t)) => Some(t),
            _ => None,
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.blink_on = true;
        if let Some(t) = self.term() {
            t.scroll = 0;
            let _ = t.s.write(bytes);
        }
    }

    fn paste(&mut self) {
        let Some(h) = self.hwnd else { return };
        let Some(text) = clipboard_get(h) else { return };
        if self.confirm.is_some() {
            return;
        }
        if let Some(f) = self.find.as_mut().filter(|f| f.focused) {
            f.field.insert(text.lines().next().unwrap_or(""));
            return;
        }
        if let Some((_, f)) = &mut self.rename {
            f.insert(text.lines().next().unwrap_or(""));
            return;
        }
        if self.menu.is_some() {
            if let Some(m) = &mut self.menu {
                m.query.insert(&text);
                m.sel = 0;
            }
            return;
        }
        match self.tabs.get_mut(self.active) {
            Some(Tab::Settings(f)) => {
                if let Some(i) = f.focus {
                    f.fields[i].insert(&text);
                }
            }
            Some(Tab::Scripts(_)) => self.scripts_paste(&text),
            Some(Tab::Term(_)) => {
                let lines: Vec<&str> = text.trim_end_matches(['\r', '\n']).lines().collect();
                if lines.len() > 1 && store().get().warn_multiline_paste {
                    let mut body: String = lines
                        .iter()
                        .take(6)
                        .map(|l| if l.chars().count() > 70 { format!("{}…", l.chars().take(70).collect::<String>()) } else { l.to_string() })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if lines.len() > 6 {
                        body.push_str(&format!("\n… and {} more lines", lines.len() - 6));
                    }
                    self.confirm = Some(Confirm {
                        title: format!("Paste {} lines?", lines.len()),
                        body: format!("Each line may run as a separate command.\n\n{body}"),
                        yes: "Paste",
                        danger: false,
                        act: ConfirmAct::Paste(text),
                    });
                    return;
                }
                self.paste_term(text);
            }
            None => {}
        }
    }

    fn paste_term(&mut self, text: String) {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return };
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = t.s.term.lock().parser.screen().bracketed_paste();
        let data = if bracketed { format!("\x1b[200~{text}\x1b[201~") } else { text };
        self.send(data.as_bytes());
    }

    fn copy_selection(&mut self, clear: bool) -> bool {
        let Some(h) = self.hwnd else { return false };
        let Some(t) = self.term() else { return false };
        let Some(sel) = t.sel.filter(|s| !s.is_empty()) else { return false };
        let text = extract(&mut t.s.term.lock(), sel);
        if clear {
            t.sel = None;
        }
        clipboard_set(h, &text);
        true
    }

    fn menu_entries(&mut self) -> Vec<MenuEntry> {
        let s = store().get();
        let (q, palette) = self.menu.as_ref().map(|m| (m.query.value.trim().to_lowercase(), m.palette)).unwrap_or_default();
        let e = |label: String, glyph: &'static str, hint: Option<String>, action: MenuAction| MenuEntry { label, glyph, hint, exe: None, action };
        let mut v: Vec<MenuEntry> = vec![];
        let check = |on: bool| if on { "✓" } else { "" };
        match self.menu.as_ref().and_then(|m| m.pick).map(|p| p.0) {
            Some(Pick::Theme) => {
                for (id, name) in THEMES {
                    v.push(e(name.into(), check(s.theme == id), None, MenuAction::Theme(id)));
                }
                return v;
            }
            Some(Pick::Shell) => {
                let cur = match self.tabs.get(self.active) {
                    Some(Tab::Settings(f)) => f.profile.clone(),
                    _ => s.default_profile.clone(),
                };
                v.push(e("First detected".into(), check(cur.is_none()), None, MenuAction::DefaultShell(None)));
                for p in self.profiles().iter() {
                    v.push(MenuEntry {
                        label: p.name.clone(),
                        glyph: check(cur.as_deref() == Some(&p.id)),
                        hint: None,
                        exe: None,
                        action: MenuAction::DefaultShell(Some(p.id.clone())),
                    });
                }
                return v;
            }
            Some(p @ (Pick::EdColl | Pick::EdShell | Pick::MoveTo)) => return self.script_pick_entries(p),
            None => {}
        }
        let is_term = matches!(self.tabs.get(self.active), Some(Tab::Term(_)));
        if palette {
            use PaletteCmd as P;
            let mut cmd = |label: &str, hint: &str, c: P| {
                v.push(e(label.into(), "›", (!hint.is_empty()).then(|| hint.to_string()), MenuAction::Run(c)));
            };
            cmd("New tab", "Ctrl+Shift+T", P::NewTab);
            if is_term {
                cmd("Split pane right", "Alt+Shift+=", P::SplitRight);
                cmd("Split pane down", "Alt+Shift+-", P::SplitDown);
                cmd("Split pane (auto)", "Alt+Shift+D", P::SplitAuto);
                cmd("Close pane", "Ctrl+Shift+W", P::ClosePane);
            }
            cmd("Close tab", "", P::CloseTab);
            if self.tabs.len() > 1 {
                cmd("Close other tabs", "", P::CloseOthers);
            }
            if self.active + 1 < self.tabs.len() {
                cmd("Close tabs to the right", "", P::CloseRight);
            }
            if is_term {
                cmd("Copy folder path", "", P::CopyPath);
            }
            cmd("Reopen closed tab", "Ctrl+Shift+Z", P::Reopen);
            if is_term {
                cmd("Duplicate tab", "", P::Duplicate);
                cmd("Rename tab", "", P::Rename);
                cmd("Jump to previous prompt", "Ctrl+Up", P::PrevPrompt);
                cmd("Jump to next prompt", "Ctrl+Down", P::NextPrompt);
                cmd("Find", "Ctrl+Shift+F", P::Find);
                cmd("Clear scrollback", "Ctrl+Shift+K", P::ClearScrollback);
                cmd("Paste", "Ctrl+V", P::Paste);
                cmd("Save command as script…", "", P::SaveScript);
            }
            cmd("Zoom in", "Ctrl+=", P::ZoomIn);
            cmd("Zoom out", "Ctrl+-", P::ZoomOut);
            cmd("Reset zoom", "Ctrl+0", P::ZoomReset);
            cmd("Hide panel", "", P::Hide);
            cmd("Check for updates", "", P::Updates);
            cmd("Open settings file (JSON)", "", P::OpenJson);
            v.push(e("Settings".into(), kind_icon("settings"), None, MenuAction::Settings));
            v.push(e("Open Scripts".into(), kind_icon("scripts"), Some("Ctrl+Shift+R".into()), MenuAction::Scripts));
            // Saved scripts: first when searching (that is how they are found), last otherwise.
            let runs = self.script_entries();
            if q.is_empty() {
                v.extend(runs);
            } else {
                v.splice(0..0, runs);
            }
            for (i, t) in self.tabs.iter().enumerate() {
                let title = match t {
                    Tab::Term(t) => t.title(),
                    Tab::Settings(_) => "Settings".into(),
                    Tab::Scripts(_) => "Scripts".into(),
                };
                let hint = (i < 9).then(|| format!("Ctrl+{}", i + 1));
                v.push(e(format!("Switch to tab: {title}"), "⇥", hint, MenuAction::Switch(i)));
            }
            for (id, name) in THEMES {
                let hint = (s.theme == id).then(|| "current".to_string());
                v.push(e(format!("Theme: {name}"), "◐", hint, MenuAction::Theme(id)));
            }
            for (k, (label, get)) in TOGGLES.iter().enumerate() {
                let mut c = s.clone();
                let on = *get(&mut c);
                v.push(e(format!("Toggle: {label}"), "◧", Some(if on { "on" } else { "off" }.into()), MenuAction::Toggle(k)));
            }
        }
        let default = s.default_profile.clone();
        for p in self.profiles().iter() {
            let hint = (Some(&p.id) == default.as_ref()).then(|| "default".to_string());
            let label = if palette { format!("New tab: {}", p.name) } else { p.name.clone() };
            v.push(MenuEntry { label, glyph: kind_icon(&p.kind), hint, exe: p.icon.clone(), action: MenuAction::NewTab(p.id.clone()) });
        }
        if !palette {
            v.push(e("Scripts".into(), kind_icon("scripts"), Some("Ctrl+Shift+R".into()), MenuAction::Scripts));
            v.push(e("Settings".into(), kind_icon("settings"), None, MenuAction::Settings));
        }
        if !q.is_empty() {
            // Scripts are also found by their description.
            v.retain(|e| match e.action {
                MenuAction::RunScript(..) => menu_match(&format!("{} {}", e.label, e.hint.as_deref().unwrap_or("")), &q),
                _ => menu_match(&e.label, &q),
            });
        }
        v
    }

    fn run_menu(&mut self, i: usize) {
        let entries = self.menu_entries();
        self.menu = None;
        let Some(e) = entries.into_iter().nth(i) else { return };
        use PaletteCmd as P;
        match e.action {
            MenuAction::NewTab(id) => self.new_terminal(Some(id)),
            MenuAction::Settings => self.open_settings(),
            MenuAction::Switch(i) => self.activate(i),
            MenuAction::Theme(id) => {
                // Like the settings form: applied at once, without rebuilding the form.
                store().update(|s| s.theme = id.to_string());
                set_theme(id);
                for t in self.tabs.iter_mut() {
                    if let Tab::Settings(f) = t {
                        f.theme = id.to_string();
                    }
                }
                self.acts.push(Act::Redraw);
            }
            MenuAction::DefaultShell(pick) => {
                store().update(|s| s.default_profile = pick.clone());
                for t in self.tabs.iter_mut() {
                    if let Tab::Settings(f) = t {
                        f.profile = pick.clone();
                    }
                }
                self.toast("Default shell updated");
            }
            MenuAction::Toggle(k) => {
                let (label, get) = TOGGLES[k];
                let mut on = false;
                self.set_setting(|s| {
                    let v = get(s);
                    *v = !*v;
                    on = *v;
                });
                self.toast(format!("{label}: {}", if on { "on" } else { "off" }));
            }
            MenuAction::Scripts => self.open_scripts(),
            MenuAction::RunScript(c, s) => {
                let m = Mods::now();
                let target = if m.shift { Target::Pane } else if m.ctrl { Target::Insert } else { Target::NewTab };
                self.run_script(&c, &s, target);
            }
            MenuAction::EdColl(id) => {
                if let Some(Tab::Scripts(v)) = self.tabs.get_mut(self.active) {
                    if let Some(ed) = &mut v.edit {
                        ed.coll = id;
                    }
                }
            }
            MenuAction::EdShell(p) => {
                if let Some(Tab::Scripts(v)) = self.tabs.get_mut(self.active) {
                    if let Some(ed) = &mut v.edit {
                        ed.profile = p;
                    }
                }
            }
            MenuAction::MoveScript(to) => self.move_script_to(&to),
            MenuAction::Run(c) => match c {
                P::NewTab => self.new_terminal(None),
                P::ClosePane => self.request_close_pane(),
                P::CloseTab => self.request_close(self.active),
                P::CloseOthers => self.close_tabs(self.active, false),
                P::CloseRight => self.close_tabs(self.active, true),
                P::CopyPath => self.copy_path(self.active),
                P::Reopen => self.reopen_closed(),
                P::Duplicate => self.duplicate_tab(self.active),
                P::Rename => self.start_rename(self.active),
                P::SplitRight => self.split_pane(Some(true)),
                P::SplitDown => self.split_pane(Some(false)),
                P::SplitAuto => self.split_pane(None),
                P::PrevPrompt | P::NextPrompt => {
                    if !self.jump_prompt(matches!(c, P::PrevPrompt)) {
                        self.toast("No prompts to jump to (needs folder tracking)");
                    }
                }
                P::Find => self.open_find(),
                P::ClearScrollback => self.clear_scrollback(),
                P::Paste => self.paste(),
                P::ZoomIn => self.zoom(1),
                P::ZoomOut => self.zoom(-1),
                P::ZoomReset => self.zoom(0),
                P::Hide => self.acts.push(Act::Hide),
                P::Updates => post(Cmd::Updates),
                P::OpenJson => self.acts.push(Act::OpenJson),
                P::SaveScript => self.save_command_as_script(self.active),
            },
        }
    }

    /// Change a setting from the palette and apply it like the settings form does.
    fn set_setting(&mut self, f: impl FnOnce(&mut Settings)) {
        use tauri_plugin_autostart::ManagerExt;
        let mut s = store().get();
        f(&mut s);
        if let Some(i) = self.tabs.iter().position(|t| matches!(t, Tab::Settings(_))) {
            self.tabs[i] = Tab::Settings(Form::new(&s));
        }
        let autostart = app().autolaunch().is_enabled().unwrap_or(false);
        self.profiles = None;
        self.acts.push(Act::Save(s, autostart));
    }

    fn toggle_menu(&mut self) {
        self.open_menu(false);
    }

    /// Open the launcher (`palette` false) or the command palette; the same kind again closes it.
    fn open_menu(&mut self, palette: bool) {
        if self.menu.as_ref().is_some_and(|m| m.palette == palette) {
            self.menu = None;
        } else {
            self.ctx = None;
            self.menu = Some(Menu { query: Field::default(), sel: 0, top: 0, palette, pick: None });
            self.blink_on = true;
        }
    }

    /// Open a settings dropdown under `anchor` (the same one again closes it).
    fn open_pick(&mut self, pick: Pick, anchor: R, was_open: Option<Pick>) {
        if was_open == Some(pick) {
            self.menu = None;
            return;
        }
        self.menu = Some(Menu { query: Field::default(), sel: 0, top: 0, palette: false, pick: Some((pick, anchor)) });
        let n = self.menu_entries().iter().position(|e| e.glyph == "✓").unwrap_or(0);
        if let Some(m) = &mut self.menu {
            m.sel = n;
        }
    }

    /// Move the menu selection by `d` entries (clamped).
    fn menu_move(&mut self, d: i32) {
        let n = self.menu_entries().len();
        if let Some(m) = &mut self.menu {
            m.sel = (m.sel as i64 + d as i64).clamp(0, n.saturating_sub(1) as i64) as usize;
        }
    }

    /// Apply the settings form (called whenever a value is committed).
    fn save_form(&mut self) {
        let Some(Tab::Settings(f)) = self.tabs.iter().find(|t| matches!(t, Tab::Settings(_))) else { return };
        let mut s = store().get();
        let num = |i: usize| f.fields[i].value.trim().parse::<u64>().ok();
        s.default_profile = f.profile.clone();
        let family = f.fields[0].value.trim();
        if !family.is_empty() {
            s.font_family = family.to_string();
        }
        s.font_size = num(1).unwrap_or(s.font_size as u64).clamp(8, 32) as u16;
        s.hotkey = f.fields[2].value.trim().to_string();
        s.grace_seconds = num(3).unwrap_or(s.grace_seconds).min(86400);
        s.scrollback = num(4).unwrap_or(s.scrollback as u64).min(100_000) as usize;
        s.opacity = num(5).unwrap_or(s.opacity as u64).clamp(30, 100) as u8;
        s.bubble_visible = f.checks[CHK_BUBBLE];
        s.auto_check_updates = f.checks[CHK_AUTO_UPDATE];
        s.copy_on_select = f.checks[CHK_COPY_SELECT];
        s.warn_multiline_paste = f.checks[CHK_WARN_PASTE];
        s.restore_tabs = f.checks[CHK_RESTORE];
        s.new_tab_inherit_cwd = f.checks[CHK_INHERIT_CWD];
        s.confirm_close_busy = f.checks[CHK_CONFIRM_BUSY];
        s.shell_integration = f.checks[CHK_INTEGRATION];
        s.snap_edges = f.checks[CHK_SNAP];
        s.notify_after_seconds = num(6).unwrap_or(s.notify_after_seconds).min(86400);
        s.notify_on_finish = f.checks[CHK_NOTIFY];
        s.hide_bubble_fullscreen = f.checks[CHK_HIDE_FULLSCREEN];
        s.theme = f.theme.clone();
        s.custom_profiles = (0..f.n_profiles())
            .filter_map(|k| {
                let v = |j: usize| f.fields[BASE_FIELDS + k * PROF_FIELDS + j].value.trim().to_string();
                let (name, command) = (v(0), v(1));
                if name.is_empty() || command.is_empty() {
                    return None;
                }
                let cwd = v(3);
                Some(crate::config::CustomProfile {
                    name,
                    command,
                    args: split_args(&v(2)),
                    env: f.prof_env.get(k).cloned().unwrap_or_default(),
                    cwd: (!cwd.is_empty()).then_some(cwd),
                })
            })
            .collect();
        let autostart = f.checks[CHK_AUTOSTART];
        self.profiles = None;
        self.acts.push(Act::Save(s, autostart));
    }

    /// Settings field focus moves from `old` to `new`: commit the edit that was in progress.
    fn settings_focus(&mut self, new: Option<usize>) {
        let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) else { return };
        let old = f.focus;
        if old == new {
            return;
        }
        if let Some(o) = old.and_then(|o| f.fields.get_mut(o)) {
            o.anchor = None;
        }
        f.focus = new;
        if old.is_some() {
            self.save_form();
        }
    }

    // ---- painting ----------------------------------------------------------------

    fn paint(&mut self, h: HWND) {
        DIRTY.store(false, Ordering::SeqCst);
        apply_frame_mode(h);
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(h, &mut rc);
        }
        let (pw, ph) = ((rc.right - rc.left) as u32, (rc.bottom - rc.top) as u32);
        let dpi = unsafe { GetDpiForWindow(h) }.max(96);
        if dpi != self.dpi {
            self.dpi = dpi;
            self.mono = None;
            if let Some(c) = &mut self.canvas {
                c.set_dpi(dpi);
            }
        }
        let scale = self.scale();
        let size = (pw as f32 / scale, ph as f32 / scale);
        if size != self.size {
            self.size = size;
            if let Some(c) = &self.canvas {
                c.resize(pw, ph);
            }
        }
        self.compute_term_area();
        self.resize_active();
        if self.canvas.is_none() {
            self.canvas = Canvas::new(h, pw, ph, dpi);
        }
        let Some(cv) = self.canvas.take() else { return };
        self.hits.clear();
        self.tip_zones.clear();
        cv.begin(C::rgb(th().bg));
        self.paint_bar(&cv);
        match self.tabs.get(self.active) {
            Some(Tab::Term(_)) => self.paint_term(&cv),
            Some(Tab::Settings(_)) => self.paint_settings(&cv),
            Some(Tab::Scripts(_)) => self.paint_scripts(&cv),
            None => {
                let r = R::new(1.0, 1.0 + BAR_H, size.0 - 2.0, size.1 - 2.0 - BAR_H);
                cv.text(
                    "No tabs open. Press + or Ctrl+Shift+T to start a terminal (Ctrl+Shift+Z reopens the last one).",
                    &gfx::format("Segoe UI", 13.0, false, Align::Center),
                    r,
                    C::rgb(th().muted),
                );
            }
        }
        self.paint_menu(&cv);
        self.paint_fdrop(&cv);
        self.paint_ctx(&cv);
        self.paint_sctx(&cv);
        self.paint_toast(&cv);
        self.paint_tip(&cv);
        self.paint_confirm(&cv);
        // #app border
        cv.stroke_round(R::new(0.0, 0.0, size.0, size.1), 0.0, C::rgb(th().border), 1.0);
        if cv.end() {
            self.canvas = Some(cv);
        } // else: target lost; recreated on the next paint
        self.save_tabs_if_moved();
    }

    fn paint_bar(&mut self, cv: &Canvas) {
        let (w, _) = self.size;
        // Activity / bell bookkeeping for the tab dots.
        let visible = VISIBLE.load(Ordering::SeqCst);
        let mut flash = false;
        for (i, t) in self.tabs.iter_mut().enumerate() {
            let Tab::Term(t) = t else { continue };
            let out = t.output();
            let looking = i == self.active && visible;
            if looking || t.panes.iter().any(|p| p.s.created.elapsed().as_millis() < 4000) {
                t.seen = out;
            }
            let rang = t.panes.iter().fold(false, |acc, p| p.s.take_bell() | acc);
            if rang {
                if looking {
                    flash = true;
                } else {
                    t.bell = true;
                }
            }
        }
        if flash && !self.flash {
            self.flash = true;
            self.acts.push(Act::Timer(TIMER_FLASH, 120));
        }
        cv.fill(R::new(1.0, 1.0, w - 2.0, BAR_H), C::rgb(th().bar));
        cv.fill(R::new(1.0, BAR_H, w - 2.0, 1.0), C::rgb(th().border));
        let ui13 = gfx::ui(13.0);
        let close_fmt = gfx::format("Segoe UI", 15.0, false, Align::Center);
        let y = cv.snap(1.0 + (BAR_H - 1.0 - 28.0) / 2.0);
        let mut x = 1.0 + 6.0;
        // Scripts for the current folder, left of the tabs.
        let fd_w = self.paint_fd_button(cv, x, y);
        x += fd_w;
        // Space for the tabs: everything minus the buttons and gaps.
        let avail = (w - 2.0 - 12.0 - fd_w - 28.0 * 3.0 - 4.0 * 3.0).max(60.0);
        let titles: Vec<(String, &str, bool, Option<String>)> = self
            .tabs
            .iter()
            .map(|t| match t {
                Tab::Term(t) => (t.title(), kind_icon(&t.s.kind), !t.s.alive(), t.s.icon.clone()),
                Tab::Settings(_) => ("Settings".to_string(), kind_icon("settings"), false, None),
                Tab::Scripts(_) => ("Scripts".to_string(), kind_icon("scripts"), false, None),
            })
            .collect();
        let renaming = self.rename.as_ref().map(|(i, f)| (*i, f.value.clone(), f.caret16()));
        let natural: Vec<f32> = titles
            .iter()
            .enumerate()
            .map(|(i, (t, ..))| match &renaming {
                Some((ri, v, _)) if *ri == i => (60.0 + gfx::measure(v, &ui13).ceil() + 16.0).clamp(160.0, 260.0),
                _ => (60.0 + gfx::measure(t, &ui13).ceil()).min(200.0),
            })
            .collect();
        let total: f32 = natural.iter().sum::<f32>() + 4.0 * natural.len().saturating_sub(1) as f32;
        let shrink = if total > avail { avail / total } else { 1.0 };
        let mut slots = Vec::with_capacity(titles.len());
        for i in 0..titles.len() {
            let tw = cv.snap((natural[i] * shrink).max(44.0));
            let r = R::new(cv.snap(x), y, tw, 28.0);
            slots.push(r);
            x = r.right() + 4.0;
        }
        let tabs_end = x;
        // The dragged tab follows the mouse and is painted on top of the others.
        let dragged = self.tab_drag.filter(|d| d.moved && d.idx < titles.len());
        let mut order: Vec<usize> = (0..titles.len()).filter(|&i| Some(i) != dragged.map(|d| d.idx)).collect();
        order.extend(dragged.map(|d| d.idx));
        for i in order {
            let (title, icon, dead, exe) = &titles[i];
            let slot = slots[i];
            let mut r = slot;
            if let Some(d) = dragged.filter(|d| d.idx == i) {
                let max_x = (tabs_end - 4.0 - r.w).max(slots[0].x);
                r.x = cv.snap((self.mouse.0 - d.grab).clamp(slots[0].x, max_x));
            }
            let close = R::new(r.right() - 4.0 - 20.0, r.y + 4.0, 20.0, 20.0);
            let active = i == self.active;
            let hover = dragged.is_none() && matches!(self.hover, Hit::Tab(j) | Hit::TabClose(j) if j == i);
            if active {
                cv.round(r, 6.0, C::rgb(th().surface2));
            } else if hover {
                cv.round(r, 6.0, C::rgb(th().surface));
            }
            let color = match &self.tabs[i] {
                Tab::Term(t) => t.color,
                _ => None,
            };
            if let Some(c) = color {
                cv.round(r, 6.0, C(c, if active { 0.20 } else if hover { 0.16 } else { 0.10 }));
                cv.round(R::new(r.x + 8.0, r.bottom() - 2.5, r.w - 16.0, 2.0), 1.0, C::rgb(c));
            }
            let fg = if active || hover { th().text } else { th().muted };
            let ir = R::new(r.x + 9.0, r.y + 6.0, 16.0, 16.0);
            if !exe.as_deref().is_some_and(|p| cv.icon(p, ir)) {
                cv.text(icon, &glyph_fmt(icon, 12.0), R::new(r.x + 7.0, r.y, 20.0, 28.0), C::rgb(th().accent));
            }
            // Background tab activity: amber = bell, accent = new output.
            if let Tab::Term(t) = &self.tabs[i] {
                if !active {
                    let dot = if t.bell {
                        Some(0xe3b341)
                    } else if t.output() > t.seen {
                        Some(th().accent)
                    } else {
                        None
                    };
                    if let Some(c) = dot {
                        let d = R::new(ir.right() - 3.0, ir.y - 2.0, 7.0, 7.0);
                        cv.round(d.inset(-1.5, -1.5), 5.0, C::rgb(th().bar));
                        cv.round(d, 3.5, C::rgb(c));
                    }
                }
            }
            let tr = R::new(r.x + 30.0, r.y, (close.x - 6.0 - r.x - 30.0).max(0.0), 28.0);
            if let Some((_, v, caret)) = renaming.as_ref().filter(|(ri, ..)| *ri == i) {
                let fr = R::new(tr.x - 4.0, r.y + 4.0, (r.right() - 6.0 - (tr.x - 4.0)).max(0.0), 20.0);
                cv.round(fr, 4.0, C::rgb(th().bg));
                cv.stroke_round(fr, 4.0, C::rgb(th().accent), 1.0);
                let text_r = R::new(fr.x + 4.0, r.y, fr.w - 8.0, 28.0);
                cv.clip(fr);
                if let Some((_, f)) = &self.rename {
                    f.paint_sel(cv, &ui13, text_r.x, r.y + 6.0, 16.0);
                }
                cv.text(v, &ui13, text_r, C::rgb(th().text));
                if self.blink_on {
                    let cx = text_r.x + gfx::caret_x(v, &ui13, *caret);
                    cv.fill(R::new(cv.snap(cx), r.y + 7.0, 1.0, 14.0), C::rgb(th().text));
                }
                cv.unclip();
                self.hits.push((Hit::Tab(i), slot));
                self.hits.push((Hit::Rename, fr));
                continue;
            }
            if *dead {
                cv.text(title, &ui13, tr, C(fg, 0.6));
                let lw = gfx::measure(title, &ui13).min(tr.w);
                cv.fill(R::new(tr.x, cv.snap(r.y + 14.5), lw, 1.0), C(fg, 0.6));
            } else {
                cv.text(title, &ui13, tr, C::rgb(fg));
            }
            if gfx::measure(title, &ui13) > tr.w + 0.5 {
                self.tip_zones.push((slot, title.clone()));
            }
            if active || hover {
                let ch = self.hover == Hit::TabClose(i);
                if ch {
                    cv.round(close, 4.0, C::rgb(th().border));
                }
                cv.text("×", &close_fmt, close.inset(0.0, -2.0), C::rgb(if ch { th().text } else { th().muted }));
            }
            self.hits.push((Hit::Tab(i), slot));
            if dragged.is_none() {
                self.hits.push((Hit::TabClose(i), close));
            }
        }
        x = tabs_end;
        // "+" and the launcher chevron right after the tabs.
        let btn = |cv: &Canvas, ui: &mut Ui, x: f32, hit: Hit| -> R {
            let r = R::new(cv.snap(x), y, 28.0, 28.0);
            let hov = ui.hover == hit || (hit == Hit::MenuBtn && ui.menu.is_some());
            if hov {
                cv.round(r, 6.0, C::rgb(th().surface2));
            }
            ui.hits.push((hit, r));
            r
        };
        let r = btn(cv, self, x, Hit::New);
        let fg = |ui: &Ui, hit: Hit| C::rgb(if ui.hover == hit { th().text } else { th().muted });
        cv.text("+", &gfx::format("Segoe UI", 18.0, false, Align::Center), r.inset(0.0, -2.0), fg(self, Hit::New));
        let r = btn(cv, self, r.right(), Hit::MenuBtn);
        let (cx, cy) = (r.x + 9.0, r.y + 9.0);
        let c = if self.menu.is_some() { C::rgb(th().text) } else { fg(self, Hit::MenuBtn) };
        cv.line(cx + 1.5, cy + 3.5, cx + 5.0, cy + 7.0, c, 1.4, true);
        cv.line(cx + 5.0, cy + 7.0, cx + 8.5, cy + 3.5, c, 1.4, true);
        // Hide button at the far right.
        let r = btn(cv, self, w - 1.0 - 6.0 - 28.0, Hit::Hide);
        let (cx, cy) = (r.x + 9.0, r.y + 9.0);
        cv.line(cx + 1.5, cy + 5.0, cx + 8.5, cy + 5.0, fg(self, Hit::Hide), 1.4, true);
    }

    fn paint_term(&mut self, cv: &Canvas) {
        self.find_refresh();
        let rects = self.pane_rects.clone();
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return };
        let focus_id = t.s.id;
        let multi = t.panes.len() > 1;
        for (id, r) in &rects {
            let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return };
            if let Some(k) = t.pane_index(*id) {
                self.paint_pane(cv, k, *r, *id == focus_id);
            }
        }
        if multi {
            for (k, d) in self.dividers.iter().enumerate() {
                let hot = self.div_drag == Some(k) || self.hover == Hit::Divider(k);
                let col = if hot { C::rgb(th().accent) } else { C::rgb(th().border) };
                let line = if d.side {
                    R::new(cv.snap(d.r.x + d.r.w / 2.0 - 0.5), d.r.y, cv.snap(1.0).max(1.0 / cv.scale), d.r.h)
                } else {
                    R::new(d.r.x, cv.snap(d.r.y + d.r.h / 2.0 - 0.5), d.r.w, cv.snap(1.0).max(1.0 / cv.scale))
                };
                cv.fill(line, col);
            }
            for k in 0..self.dividers.len() {
                let r = self.dividers[k].r;
                self.hits.push((Hit::Divider(k), r));
            }
            // Focused pane: a small accent dot near its top-right corner, inset from the edges.
            let a = self.term_area;
            let (d, inset) = (6.0, 10.0);
            let x = cv.snap(a.x + a.w - inset - d);
            let y = cv.snap(a.y + inset - 4.0);
            cv.round(R::new(x, y, d, d), d / 2.0, C(th().accent, 0.9));
        }
        self.paint_find(cv);
    }

    /// Paint pane `k` of the active tab into `area`.
    fn paint_pane(&mut self, cv: &Canvas, k: usize, area: R, is_focus: bool) {
        let find_hl: Vec<(i64, u16, u16, bool)> = match &self.find {
            Some(f) if is_focus => f.matches.iter().enumerate().map(|(k, m)| (m.0, m.1, m.2, Some(k) == f.cur)).collect(),
            _ => vec![],
        };
        let focused = self.focused && is_focus;
        let show_unfocused_cursor = is_focus;
        let blink_on = self.blink_on;
        let hover_term = is_focus && (matches!(self.hover, Hit::Term | Hit::Scrollbar) || self.sb_drag.is_some());
        self.mono();
        let mono = self.mono.take().unwrap();
        let Some(Tab::Term(tt)) = self.tabs.get_mut(self.active) else {
            self.mono = Some(mono);
            return;
        };
        let tab = &mut tt.panes[k];
        let (cw, ch) = (mono.cell_w, mono.cell_h);
        let mut term = tab.s.term.lock();
        let dropped = term.parser.callbacks().dropped;
        let scr = term.parser.screen_mut();
        let sb_len = scr.scrollback_len();
        let total = dropped + sb_len as u64;
        if tab.scroll > 0 {
            tab.scroll += total.saturating_sub(tab.last_total) as usize;
        }
        tab.scroll = tab.scroll.min(sb_len);
        tab.last_total = total;
        scr.set_scrollback(tab.scroll);
        let (rows, cols) = scr.size();
        let (rows, cols) = (rows.get(), cols.get());
        let (crow, ccol) = scr.cursor_position();
        let show_cursor = tab.scroll == 0 && !scr.hide_cursor();
        let style = scr.cursor_style();
        use vt100::CursorStyle as CS;
        let steady = matches!(style, CS::SteadyBlock | CS::SteadyUnderline | CS::SteadyVerticalBar);
        let shape = match style {
            CS::BlinkUnderline | CS::SteadyUnderline => 1,
            CS::BlinkVerticalBar | CS::SteadyVerticalBar => 2,
            _ => 0,
        };
        let cursor_lit = show_cursor && focused && (blink_on || steady);
        let block_cursor = cursor_lit && shape == 0;

        cv.clip(area);
        let mut cps: Vec<u32> = Vec::with_capacity(cols as usize);
        let mut advs: Vec<f32> = Vec::with_capacity(cols as usize);
        let mut glyphs: Vec<u16> = Vec::with_capacity(cols as usize);
        let mut space = Vec::new();
        mono.glyphs(0, &[' ' as u32], &mut space);
        let space = space[0];
        for r in 0..rows {
            let y = area.y + r as f32 * ch;
            let line = abs_line(dropped, sb_len, tab.scroll, r);
            let lo = find_hl.partition_point(|m| m.0 < line);
            let hi = find_hl.partition_point(|m| m.0 <= line);
            let row_hl = &find_hl[lo..hi];
            // Backgrounds (incl. selection and block cursor), merged into runs.
            let mut run: Option<(u16, u32)> = None;
            for c in 0..=cols {
                let bg = if c == cols {
                    None
                } else {
                    let cell = scr.cell(r, c);
                    let mut bg = cell.and_then(|cell| cell_colors(cell).1);
                    if let Some(m) = row_hl.iter().find(|m| c >= m.1 && c < m.2) {
                        bg = Some(if m.3 { th().find_cur } else { th().find_match });
                    }
                    if tab.sel.map(|s| s.contains(line, c)).unwrap_or(false) {
                        bg = Some(th().selection);
                    }
                    if block_cursor && r == crow && c == ccol {
                        bg = Some(th().text);
                    }
                    bg
                };
                if run.map(|(_, b)| Some(b)) != Some(bg) {
                    if let Some((start, b)) = run.take() {
                        cv.fill(R::new(area.x + start as f32 * cw, y, (c - start) as f32 * cw, ch), C::rgb(b));
                    }
                    run = bg.map(|b| (c, b));
                }
            }
            // Text: runs of same style drawn as glyph runs at exact cell advances.
            let mut c = 0u16;
            while c < cols {
                let Some(cell) = scr.cell(r, c) else { break };
                let (mut fg, _) = cell_colors(cell);
                if block_cursor && r == crow && c == ccol {
                    fg = C::rgb(th().bg);
                }
                let face = cell.bold() as usize + 2 * cell.italic() as usize;
                let underline = cell.underline();
                let start = c;
                cps.clear();
                advs.clear();
                let mut fallback: Vec<(u16, String, bool)> = vec![];
                while c < cols {
                    let Some(cell) = scr.cell(r, c) else { break };
                    let (mut f2, _) = cell_colors(cell);
                    if block_cursor && r == crow && c == ccol {
                        f2 = C::rgb(th().bg);
                    }
                    let face2 = cell.bold() as usize + 2 * cell.italic() as usize;
                    if c != start && (f2 != fg || face2 != face || cell.underline() != underline) {
                        break;
                    }
                    let wide = cell.is_wide();
                    let adv = if wide { 2.0 * cw } else { cw };
                    let s = cell.contents();
                    let mut it = s.chars();
                    match (it.next(), it.next()) {
                        (None, _) => cps.push(' ' as u32),
                        (Some(ch1), None) if !wide => cps.push(ch1 as u32),
                        _ => {
                            fallback.push((c, s.to_string(), wide));
                            cps.push(' ' as u32);
                        }
                    }
                    advs.push(adv);
                    c += if wide { 2 } else { 1 };
                }
                if cps.iter().all(|&p| p == ' ' as u32) && fallback.is_empty() && !underline {
                    continue;
                }
                mono.glyphs(face, &cps, &mut glyphs);
                // Characters missing from the font go through DirectWrite font fallback.
                let mut col = start;
                for (k, g) in glyphs.iter_mut().enumerate() {
                    if *g == 0 {
                        if let Some(ch1) = char::from_u32(cps[k]) {
                            fallback.push((col, ch1.to_string(), false));
                        }
                        *g = space;
                    }
                    col += (advs[k] / cw).round() as u16;
                }
                let x = area.x + start as f32 * cw;
                cv.glyphs(&mono.faces[face], mono.size, &glyphs, &advs, x, y + mono.baseline, fg);
                for (fc, s, wide) in fallback {
                    let wcells = if wide { 2.0 } else { 1.0 };
                    let rr = R::new(area.x + fc as f32 * cw - cw, y, cw * (wcells + 2.0), ch);
                    cv.text(&s, &mono.fallback[(face & 1) as usize], rr, fg);
                }
                if underline {
                    let width: f32 = advs.iter().sum();
                    cv.fill(R::new(x, y + mono.baseline + cv.snap(1.0).max(1.0 / cv.scale), width, cv.snap(1.0).max(1.0 / cv.scale)), fg);
                }
            }
        }
        // Non-block / unfocused cursor.
        if show_cursor && (focused || show_unfocused_cursor) && crow < rows && ccol < cols {
            let x = area.x + ccol as f32 * cw;
            let y = area.y + crow as f32 * ch;
            let cc = C::rgb(th().text);
            if !focused {
                cv.stroke_round(R::new(x, y, cw, ch), 0.0, cc, 1.0);
            } else if cursor_lit && shape == 1 {
                cv.fill(R::new(x, y + ch - 2.0, cw, 2.0), cc);
            } else if cursor_lit && shape == 2 {
                cv.fill(R::new(x, y, cv.snap(1.0).max(1.0), ch), cc);
            }
        }
        cv.unclip();
        // Scrollbar thumb (overlay, only while hovering or scrolled back).
        let track = R::new(area.right() - SCROLLBAR_W, area.y, SCROLLBAR_W, rows as f32 * ch);
        if sb_len > 0 && (hover_term || tab.scroll > 0) {
            let thumb = (track.h * rows as f32 / (rows as f32 + sb_len as f32)).max(20.0);
            let ty = track.y + (track.h - thumb) * (1.0 - tab.scroll as f32 / sb_len as f32);
            // Thin visible thumb; the full SCROLLBAR_W column stays grabbable.
            let w = 3.0;
            cv.round(R::new(track.right() - w - 2.0, ty, w, thumb), w / 2.0, C(th().border, 0.6));
        }
        scr.set_scrollback(0);
        drop(term);
        self.mono = Some(mono);
        if !is_focus {
            self.hits.push((Hit::Pane(k), area));
            return;
        }
        let pad = if self.pane_rects.len() > 1 { R::new(area.x - 2.0, area.y - 2.0, area.w + 4.0, area.h + 4.0) } else {
            R::new(area.x - 8.0, area.y - 6.0, area.w + 8.0, area.h + 10.0)
        };
        self.hits.push((Hit::Term, pad));
        if sb_len > 0 {
            self.hits.push((Hit::Scrollbar, track));
        }
        if self.flash {
            cv.fill(area, C(th().text, 0.07));
        }
    }

    fn paint_find(&mut self, cv: &Canvas) {
        let area = self.term_area;
        let hover = self.hover;
        let blink_on = self.blink_on && self.focused;
        let Some(f) = &self.find else { return };
        let bw = 340.0f32.min(area.w - 16.0);
        let r = R::new(cv.snap(area.right() - bw - 14.0), cv.snap(area.y + 2.0), bw, 36.0);
        cv.round(R::new(r.x, r.y + 2.0, r.w, r.h), 8.0, C(0, 0.25));
        cv.round(r, 8.0, C::rgb(th().surface));
        cv.stroke_round(r, 8.0, C::rgb(th().border), 1.0);
        let ui13 = gfx::ui(13.0);
        let small = gfx::format("Segoe UI", 12.0, false, Align::Right);
        let btn_w = 26.0;
        let close = R::new(r.right() - 4.0 - btn_w, r.y + 5.0, btn_w, 26.0);
        let next = R::new(close.x - 2.0 - btn_w, close.y, btn_w, 26.0);
        let prev = R::new(next.x - 2.0 - btn_w, close.y, btn_w, 26.0);
        let count = match (f.cur, f.matches.len(), f.field.value.is_empty()) {
            (_, _, true) => String::new(),
            (_, 0, _) => "No results".into(),
            (Some(c), n, _) => format!("{}/{}", c + 1, n),
            (None, n, _) => format!("{n}"),
        };
        let cr = R::new(prev.x - 84.0, r.y, 80.0, r.h);
        cv.text(&count, &small, cr, C::rgb(th().muted));
        let fr = R::new(r.x + 6.0, r.y + 5.0, (cr.x - 4.0 - (r.x + 6.0)).max(40.0), 26.0);
        cv.round(fr, 5.0, C::rgb(th().bg));
        cv.stroke_round(fr, 5.0, C::rgb(if f.focused { th().accent } else { th().border }), 1.0);
        let tr = R::new(fr.x + 8.0, fr.y, fr.w - 16.0, fr.h);
        cv.clip(tr);
        if f.field.value.is_empty() {
            cv.text("Find", &ui13, tr, C::rgb(th().muted));
        } else {
            if f.focused {
                f.field.paint_sel(cv, &ui13, tr.x, fr.y + 4.0, 18.0);
            }
            cv.text(&f.field.value, &ui13, R::new(tr.x, tr.y, 4000.0, tr.h), C::rgb(th().text));
        }
        if f.focused && blink_on {
            let cx = tr.x + gfx::caret_x(&f.field.value, &ui13, f.field.caret16());
            cv.fill(R::new(cv.snap(cx), fr.y + 5.0, 1.0, 16.0), C::rgb(th().text));
        }
        cv.unclip();
        let chevron = |cv: &Canvas, b: R, up: bool, hit: Hit| {
            if hover == hit {
                cv.round(b, 5.0, C::rgb(th().surface2));
            }
            let c = C::rgb(if hover == hit { th().text } else { th().muted });
            let (cx, cy) = (b.x + b.w / 2.0, b.y + b.h / 2.0);
            let d = if up { -2.0 } else { 2.0 };
            cv.line(cx - 4.0, cy - d, cx, cy + d, c, 1.4, true);
            cv.line(cx, cy + d, cx + 4.0, cy - d, c, 1.4, true);
        };
        chevron(cv, prev, true, Hit::FindPrev);
        chevron(cv, next, false, Hit::FindNext);
        if hover == Hit::FindClose {
            cv.round(close, 5.0, C::rgb(th().surface2));
        }
        cv.text("×", &gfx::format("Segoe UI", 15.0, false, Align::Center), close.inset(0.0, -2.0), C::rgb(if hover == Hit::FindClose { th().text } else { th().muted }));
        self.hits.extend([
            (Hit::FindBox, r),
            (Hit::FindQuery, fr),
            (Hit::FindPrev, prev),
            (Hit::FindNext, next),
            (Hit::FindClose, close),
        ]);
    }

    fn paint_confirm(&mut self, cv: &Canvas) {
        let Some(c) = &self.confirm else { return };
        let (w, h) = self.size;
        let hover = self.hover;
        cv.fill(R::new(0.0, 0.0, w, h), C(0, 0.45));
        let bw = 440.0f32.min(w - 40.0);
        let body = gfx::wrapped_layout(&c.body, 13.0, bw - 40.0);
        let body_h = body.as_ref().map(|b| b.1).unwrap_or(0.0);
        let bh = 20.0 + 22.0 + 10.0 + body_h + 20.0 + 30.0 + 18.0;
        let r = R::new(cv.snap((w - bw) / 2.0), cv.snap(((h - bh) / 2.0).max(8.0)), bw, bh);
        cv.round(r, 10.0, C::rgb(th().surface));
        cv.stroke_round(r, 10.0, C::rgb(th().border), 1.0);
        cv.text(&c.title, &gfx::format("Segoe UI", 15.0, true, Align::Left), R::new(r.x + 20.0, r.y + 18.0, bw - 40.0, 22.0), C::rgb(th().text));
        if let Some((l, _)) = &body {
            cv.text_layout(l, r.x + 20.0, r.y + 20.0 + 22.0 + 10.0, C::rgb(th().muted));
        }
        let by = r.bottom() - 18.0 - 30.0;
        let yes_w = gfx::measure(c.yes, &gfx::ui(13.0)).ceil() + 28.0;
        let yes_x = r.right() - 20.0 - yes_w;
        let yes = button(cv, yes_x, by, c.yes, if c.danger { 3 } else { 0 }, hover == Hit::ConfirmYes);
        let no_w = gfx::measure("Cancel", &gfx::ui(13.0)).ceil() + 28.0;
        let no = button(cv, yes.x - 8.0 - no_w, by, "Cancel", 1, hover == Hit::ConfirmNo);
        self.hits.extend([(Hit::ConfirmBox, r), (Hit::ConfirmYes, yes), (Hit::ConfirmNo, no)]);
    }

    fn paint_settings(&mut self, cv: &Canvas) {
        let (w, h) = self.size;
        let pane = R::new(1.0, 1.0 + BAR_H, w - 2.0, h - 2.0 - BAR_H);
        let blink_on = self.blink_on && self.focused;
        let profiles = self.profiles().clone();
        let hover = self.hover;
        let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) else { return };
        let max_scroll = (f.content_h - pane.h).max(0.0);
        f.scroll = f.scroll.clamp(0.0, max_scroll);
        let x = pane.x + 20.0;
        let cw = (pane.w - 40.0).min(480.0);
        let mut y = cv.snap(pane.y + 16.0 - f.scroll);
        let top = y;
        let ui13 = gfx::ui(13.0);
        let mut hits = vec![];
        cv.clip(pane);
        cv.text("Settings", &gfx::format("Segoe UI", 16.0, true, Align::Left), R::new(x, y, cw, 22.0), C::rgb(th().text));
        y += 22.0 + 4.0 + 12.0;

        let input_box = |cv: &Canvas, r: R, focused: bool| {
            cv.round(r, 6.0, C::rgb(th().bar));
            cv.stroke_round(r, 6.0, C::rgb(if focused { th().accent } else { th().border }), 1.0);
        };
        let section = |cv: &Canvas, y: &mut f32, title: &str| {
            *y += 6.0;
            cv.text(title, &gfx::format("Segoe UI", 14.0, true, Align::Left), R::new(x, *y, cw, 20.0), C::rgb(th().text));
            *y += 20.0 + 10.0;
        };
        // A drop-down style picker (opens a menu).
        let select = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, y: &mut f32, label: &str, value: &str, hit: Hit| {
            cv.text(label, &ui13, R::new(x, *y, cw, 18.0), C::rgb(th().muted));
            let r = R::new(x, *y + 22.0, cw, 30.0);
            input_box(cv, r, false);
            cv.text(value, &ui13, R::new(r.x + 8.0, r.y, r.w - 30.0, r.h), C::rgb(th().text));
            let (ax, ay) = (r.right() - 18.0, r.y + 13.0);
            cv.line(ax, ay, ax + 4.0, ay + 4.0, C::rgb(th().muted), 1.4, true);
            cv.line(ax + 4.0, ay + 4.0, ax + 8.0, ay, C::rgb(th().muted), 1.4, true);
            hits.push((hit, r));
            *y += 52.0 + 12.0;
        };
        let field = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, y: &mut f32, f: &Form, i: usize, width: f32| {
            let fld = &f.fields[i];
            cv.text(fld.label, &ui13, R::new(x, *y, width, 18.0), C::rgb(th().muted));
            let r = R::new(x, *y + 22.0, width, 30.0);
            let focused = f.focus == Some(i);
            input_box(cv, r, focused);
            let tr = R::new(r.x + 8.0, r.y, r.w - 16.0, r.h);
            cv.clip(tr);
            if focused {
                fld.paint_sel(cv, &ui13, tr.x, r.y + 6.0, 18.0);
            }
            cv.text(&fld.value, &ui13, R::new(tr.x, tr.y, 4000.0, tr.h), C::rgb(th().text));
            if focused && blink_on {
                let cx = tr.x + gfx::caret_x(&fld.value, &ui13, fld.caret16());
                cv.fill(R::new(cv.snap(cx), r.y + 7.0, 1.0, 16.0), C::rgb(th().text));
            }
            cv.unclip();
            hits.push((Hit::Field(i), r));
            *y += 52.0 + 12.0;
        };
        let check = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, y: &mut f32, f: &Form, i: usize, label: &str| {
            hits.push((Hit::Check(i), checkbox(cv, x, *y, label, f.checks[i])));
            *y += 20.0 + 12.0;
        };

        cv.text("Changes are saved as you make them.", &ui13, R::new(x, y - 8.0, cw, 18.0), C::rgb(th().muted));
        y += 16.0;

        section(cv, &mut y, "General");
        let shell = f
            .profile
            .as_ref()
            .and_then(|id| profiles.iter().find(|p| &p.id == id))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "First detected".into());
        select(cv, &mut hits, &mut y, "Default shell", &shell, Hit::Select);
        check(cv, &mut hits, &mut y, f, CHK_BUBBLE, "Show the floating bubble");
        check(cv, &mut hits, &mut y, f, CHK_AUTOSTART, "Launch Caret when Windows starts");
        check(cv, &mut hits, &mut y, f, CHK_HIDE_FULLSCREEN, "Hide the bubble while a fullscreen app is in front");
        y += 8.0;

        section(cv, &mut y, "Appearance");
        let theme = THEMES.iter().find(|t| t.0 == f.theme).map(|t| t.1).unwrap_or("Dark");
        select(cv, &mut hits, &mut y, "Theme", theme, Hit::ThemeSelect);
        field(cv, &mut hits, &mut y, f, 0, cw);
        field(cv, &mut hits, &mut y, f, 1, cw);
        field(cv, &mut hits, &mut y, f, 5, cw);
        y += 8.0;

        section(cv, &mut y, "Terminal");
        field(cv, &mut hits, &mut y, f, 4, cw);
        check(cv, &mut hits, &mut y, f, CHK_COPY_SELECT, "Copy text as soon as it is selected");
        check(cv, &mut hits, &mut y, f, CHK_WARN_PASTE, "Ask before pasting more than one line");
        check(cv, &mut hits, &mut y, f, CHK_CONFIRM_BUSY, "Ask before closing a tab that is running a program");
        check(cv, &mut hits, &mut y, f, CHK_NOTIFY, "Notify me when a long command finishes out of sight (needs folder tracking)");
        field(cv, &mut hits, &mut y, f, 6, cw);
        y += 8.0;

        section(cv, &mut y, "Tabs and folders");
        check(cv, &mut hits, &mut y, f, CHK_RESTORE, "Reopen my tabs when Caret starts");
        check(cv, &mut hits, &mut y, f, CHK_INHERIT_CWD, "Open new tabs in the current tab's folder");
        check(cv, &mut hits, &mut y, f, CHK_INTEGRATION, "Track the current folder (adds a prompt hook to PowerShell, cmd and bash)");
        y += 8.0;

        section(cv, &mut y, "Panel");
        field(cv, &mut hits, &mut y, f, 2, cw);
        field(cv, &mut hits, &mut y, f, 3, cw);
        check(cv, &mut hits, &mut y, f, CHK_SNAP, "Snap the panel to screen edges when dragging");
        y += 8.0;

        section(cv, &mut y, "Custom shells");
        for k in 0..f.n_profiles() {
            let base = BASE_FIELDS + k * PROF_FIELDS;
            let top_k = y;
            let name = f.fields[base].value.trim();
            let head = if name.is_empty() { format!("Shell {}", k + 1) } else { name.to_string() };
            cv.text(&head, &gfx::format("Segoe UI", 13.0, true, Align::Left), R::new(x, y, cw - 80.0, 20.0), C::rgb(th().text));
            let rm_w = gfx::measure("Remove", &ui13).ceil() + 16.0;
            let rm = R::new(x + cw - rm_w, y - 2.0, rm_w, 24.0);
            if hover == Hit::ProfRemove(k) {
                cv.round(rm, 5.0, C::rgb(th().surface2));
            }
            cv.text("Remove", &gfx::format("Segoe UI", 13.0, false, Align::Center), rm, C::rgb(if hover == Hit::ProfRemove(k) { 0xf85149 } else { th().muted }));
            hits.push((Hit::ProfRemove(k), rm));
            y += 26.0;
            for j in 0..PROF_FIELDS {
                field(cv, &mut hits, &mut y, f, base + j, cw);
            }
            cv.fill(R::new(x, y - 4.0, cw, 1.0), C::rgb(th().border));
            y += 8.0;
            let _ = top_k;
        }
        let add = button(cv, x, y, "Add shell", 1, hover == Hit::ProfAdd);
        hits.push((Hit::ProfAdd, add));
        y += 30.0 + 8.0;
        if let Some((l, hh)) = gfx::wrapped_layout("A shell is saved once it has a name and a command. New shells appear in the ⌄ menu.", 12.0, cw) {
            cv.text_layout(&l, x, y, C::rgb(th().muted));
            y += hh;
        }
        y += 16.0;

        let label = "Open settings.json";
        let open = button(cv, x, y, label, 1, hover == Hit::OpenJson);
        cv.text(&f.status, &ui13, R::new(open.right() + 10.0, y, (cw - open.right() - 10.0 + x).max(0.0), 30.0), C::rgb(th().muted));
        hits.push((Hit::OpenJson, open));
        y += 30.0 + 12.0;

        // ---- updates
        y += 8.0;
        cv.fill(R::new(x, y, cw, 1.0), C::rgb(th().border));
        y += 1.0 + 16.0;
        let mut redraw = false;
        if f.jump_updates {
            f.jump_updates = false;
            f.scroll = (y - top - 8.0).max(0.0);
            redraw = true;
        }
        cv.text("Updates", &gfx::format("Segoe UI", 14.0, true, Align::Left), R::new(x, y, cw, 20.0), C::rgb(th().text));
        y += 20.0 + 6.0;
        use crate::updater::Status;
        let (status, info) = crate::updater::snapshot();
        let new_ver = info.as_ref().map(|i| i.version.clone()).unwrap_or_default();
        let state = match &status {
            Status::Idle => String::new(),
            Status::Checking => "Checking for updates…".into(),
            Status::UpToDate => "You're on the latest version.".into(),
            Status::Available => format!("Version {new_ver} is available."),
            Status::Downloading(got, Some(total)) if *total > 0 => format!("Downloading v{new_ver}… {}%", got * 100 / total),
            Status::Downloading(got, _) => format!("Downloading v{new_ver}… {} KB", got / 1024),
            Status::Installing => "Starting the installer…".into(),
            Status::Error(e) => format!("Update failed: {e}"),
        };
        let line = format!("Caret v{}{}{}", crate::updater::current_version(app()), if state.is_empty() { "" } else { "  ·  " }, state);
        if let Some((l, hh)) = gfx::wrapped_layout(&line, 13.0, cw) {
            cv.text_layout(&l, x, y, C::rgb(if matches!(status, Status::Error(_)) { 0xf85149 } else { th().muted }));
            y += hh.max(18.0);
        }
        y += 10.0;
        match &status {
            Status::Downloading(..) | Status::Installing => {
                let frac = match &status {
                    Status::Downloading(got, Some(t)) if *t > 0 => (*got as f32 / *t as f32).min(1.0),
                    Status::Downloading(..) => 0.1,
                    _ => 1.0,
                };
                let bar = R::new(x, y + 2.0, cw, 6.0);
                cv.round(bar, 3.0, C::rgb(th().surface2));
                cv.round(R::new(bar.x, bar.y, (bar.w * frac).max(6.0), bar.h), 3.0, C::rgb(th().accent));
                y += 10.0 + 12.0;
            }
            _ => {
                let (label, hit, kind) = match &status {
                    Status::Available => ("Update && restart", Hit::UpdInstall, 0),
                    Status::Checking => ("Check for updates", Hit::None, 2),
                    _ => ("Check for updates", Hit::UpdCheck, 1),
                };
                let b1 = button(cv, x, y, &label.replace("&&", "&"), kind, hover == hit && hit != Hit::None);
                if hit != Hit::None {
                    hits.push((hit, b1));
                }
                let b2 = button(cv, b1.right() + 8.0, y, "Release notes", 1, hover == Hit::UpdPage);
                hits.push((Hit::UpdPage, b2));
                y += 30.0 + 12.0;
            }
        }
        hits.push((Hit::Check(CHK_AUTO_UPDATE), checkbox(cv, x, y, "Check for updates automatically", f.checks[CHK_AUTO_UPDATE])));
        y += 20.0 + 12.0;
        y += 8.0;

        let hint = "Extra MSYS2 locations (msys2Roots) and custom shell environment variables are edited in settings.json.";
        if let Some((l, hh)) = gfx::wrapped_layout(hint, 12.0, cw) {
            cv.text_layout(&l, x, y, C::rgb(th().muted));
            y += hh;
        }
        y += 24.0;
        f.content_h = y - top + 16.0;
        cv.unclip();
        self.hits.extend(hits);
        if redraw {
            self.acts.push(Act::Redraw);
        }
    }

    fn paint_ctx(&mut self, cv: &Canvas) {
        let Some(ctx) = self.ctx else { return };
        let Some(tab) = self.tabs.get(ctx.tab) else {
            self.ctx = None;
            return;
        };
        let (is_term, cur_color, has_cwd) = match tab {
            Tab::Term(t) => (true, t.color, t.s.cwd().is_some()),
            _ => (false, None, false),
        };
        let n_tabs = self.tabs.len();
        let (w, h) = self.size;
        const ITEM: f32 = 30.0;
        const SW: f32 = 22.0; // swatch cell
        let mw = 8.0 * 2.0 + SW * TAB_COLORS.len() as f32;
        let others = n_tabs > 1;
        let right = ctx.tab + 1 < n_tabs;
        let tail = 2.0 + others as u8 as f32 + right as u8 as f32;
        let top = 3.0 + has_cwd as u8 as f32;
        let mh = if is_term { 6.0 + ITEM * top + 9.0 + 18.0 + SW + 9.0 + ITEM * tail + 6.0 } else { 6.0 + ITEM * tail + 6.0 };
        let x = cv.snap(ctx.x.min(w - mw - 4.0).max(4.0));
        let y = cv.snap(ctx.y.min(h - mh - 4.0).max(4.0));
        let r = R::new(x, y, mw, mh);
        for i in 0..6 {
            let s = 3.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 3.0, r.y + 8.0 - s + 3.0, r.w + 2.0 * s - 6.0, r.h + 2.0 * s - 6.0), 8.0 + s, C(0, 0.07));
        }
        cv.round(r, 8.0, C::rgb(th().surface));
        cv.stroke_round(r, 8.0, C::rgb(th().border), 1.0);
        let ui13 = gfx::ui(13.0);
        let hint_fmt = gfx::format("Segoe UI", 11.0, false, Align::Right);
        let mut hits = vec![(Hit::CtxBox, r)];
        let hover = self.hover;
        let mut cy = r.y + 6.0;
        let item = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, cy: &mut f32, id: u8, label: &str, hint: &str| {
            let ir = R::new(r.x + 6.0, *cy, r.w - 12.0, ITEM);
            if hover == Hit::CtxItem(id) {
                cv.round(ir, 5.0, C::rgb(th().surface2));
            }
            cv.text(label, &ui13, R::new(ir.x + 10.0, ir.y, ir.w - 20.0, ITEM), C::rgb(th().text));
            if !hint.is_empty() {
                cv.text(hint, &hint_fmt, R::new(ir.x, ir.y, ir.w - 10.0, ITEM), C::rgb(th().muted));
            }
            hits.push((Hit::CtxItem(id), ir));
            *cy += ITEM;
        };
        if is_term {
            item(cv, &mut hits, &mut cy, CTX_RENAME, "Rename", "Double-click");
            item(cv, &mut hits, &mut cy, CTX_DUPLICATE, "Duplicate", "");
            if has_cwd {
                item(cv, &mut hits, &mut cy, CTX_COPY_PATH, "Copy folder path", "");
            }
            item(cv, &mut hits, &mut cy, CTX_SAVE_SCRIPT, "Save command as script…", "");
            cv.fill(R::new(r.x + 10.0, cy + 4.0, r.w - 20.0, 1.0), C::rgb(th().border));
            cy += 9.0;
            cv.text("Color", &gfx::ui(11.0), R::new(r.x + 16.0, cy, r.w - 32.0, 18.0), C::rgb(th().muted));
            cy += 18.0;
            for (i, c) in TAB_COLORS.iter().enumerate() {
                let cell = R::new(r.x + 8.0 + i as f32 * SW, cy, SW, SW);
                let dot = R::new(cell.x + 4.0, cell.y + 4.0, SW - 8.0, SW - 8.0);
                let selected = *c == cur_color;
                if selected || hover == Hit::CtxColor(i) {
                    cv.stroke_round(cell.inset(1.0, 1.0), (SW - 2.0) / 2.0, C::rgb(if selected { th().text } else { th().muted }), 1.5);
                }
                match c {
                    Some(c) => cv.round(dot, dot.w / 2.0, C::rgb(*c)),
                    None => {
                        // "No colour": an outlined dot with a slash.
                        cv.stroke_round(dot, dot.w / 2.0, C::rgb(th().muted), 1.2);
                        cv.line(dot.x + 3.0, dot.bottom() - 3.0, dot.right() - 3.0, dot.y + 3.0, C::rgb(th().muted), 1.2, true);
                    }
                }
                hits.push((Hit::CtxColor(i), cell));
            }
            cy += SW + 4.0;
            cv.fill(R::new(r.x + 10.0, cy, r.w - 20.0, 1.0), C::rgb(th().border));
            cy += 5.0;
        }
        item(cv, &mut hits, &mut cy, CTX_REOPEN, "Reopen closed tab", "Ctrl+Shift+Z");
        item(cv, &mut hits, &mut cy, CTX_CLOSE, "Close tab", "Ctrl+Shift+W");
        if others {
            item(cv, &mut hits, &mut cy, CTX_CLOSE_OTHERS, "Close other tabs", "");
        }
        if right {
            item(cv, &mut hits, &mut cy, CTX_CLOSE_RIGHT, "Close tabs to the right", "");
        }
        self.hits.extend(hits);
    }

    fn paint_menu(&mut self, cv: &Canvas) {
        if self.menu.is_none() {
            return;
        }
        let entries = self.menu_entries();
        let has_query = self.menu.as_ref().map(|m| !m.query.value.is_empty()).unwrap_or(false);
        let n_profiles = self.profiles().len();
        let (w, h) = self.size;
        let blink_on = self.blink_on;
        let hover = self.hover;
        let Some(menu) = &mut self.menu else { return };
        menu.sel = menu.sel.min(entries.len().saturating_sub(1));
        let palette = menu.palette;
        let pick = menu.pick;
        let mw = match pick {
            Some((_, a)) => a.w.max(200.0),
            None if palette => 460.0f32,
            None => 320.0f32,
        }
        .min(w - 24.0);
        let sep = pick.is_none() && !palette && !has_query && entries.len() > n_profiles && n_profiles > 0;
        let header = if pick.is_some() { 0.0 } else { 34.0 + 6.0 };
        // Where the list may extend to: below the anchor for a dropdown.
        let (top_y, limit) = match pick {
            Some((_, a)) => (a.bottom() + 4.0, h - 8.0),
            None => (40.0, h - 16.0),
        };
        // Rows that fit; the list scrolls to keep the selection visible.
        let max_rows = (((limit - top_y - 8.0 - header - 8.0 - if sep { 13.0 } else { 0.0 }) / 32.0).floor() as usize).max(1);
        let rows = entries.len().min(max_rows);
        if menu.sel < menu.top {
            menu.top = menu.sel;
        } else if menu.sel >= menu.top + rows {
            menu.top = menu.sel + 1 - rows;
        }
        menu.top = menu.top.min(entries.len().saturating_sub(rows));
        let top = menu.top;
        let items_h = if entries.is_empty() { 38.0 } else { rows as f32 * 32.0 + if sep { 13.0 } else { 0.0 } };
        let mh = (8.0 + header + items_h + 8.0).min(limit - top_y);
        let x = match pick {
            Some((_, a)) => a.x.min(w - mw - 8.0).max(8.0),
            None => (w - mw) / 2.0,
        };
        let r = R::new(cv.snap(x), top_y, mw, mh);
        // soft shadow (0 12px 32px #000a)
        for i in 0..8 {
            let s = 4.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 4.0, r.y + 12.0 - s + 4.0, r.w + 2.0 * s - 8.0, r.h + 2.0 * s - 8.0), 10.0 + s, C(0, 0.07));
        }
        cv.round(r, 10.0, C::rgb(th().surface));
        cv.stroke_round(r, 10.0, C::rgb(th().border), 1.0);
        let ui13 = gfx::ui(13.0);
        let mut hits = vec![(Hit::MenuBox, r)];
        let mut y = r.y + 8.0;
        if pick.is_none() {
            let sr = R::new(r.x + 8.0, r.y + 8.0, r.w - 16.0, 34.0);
            cv.round(sr, 6.0, C::rgb(th().bg));
            cv.stroke_round(sr, 6.0, C::rgb(th().accent), 1.0);
            let tr = R::new(sr.x + 10.0, sr.y, sr.w - 20.0, sr.h);
            if menu.query.value.is_empty() {
                let ph = if palette { "Type a command, shell, tab or setting…" } else { "Search shells…" };
                cv.text(ph, &ui13, tr, C::rgb(th().muted));
            } else {
                menu.query.paint_sel(cv, &ui13, tr.x, sr.y + 8.0, 18.0);
                cv.text(&menu.query.value, &ui13, tr, C::rgb(th().text));
            }
            if blink_on {
                let cx = tr.x + gfx::caret_x(&menu.query.value, &ui13, menu.query.caret16());
                cv.fill(R::new(cv.snap(cx), sr.y + 9.0, 1.0, 16.0), C::rgb(th().text));
            }
            hits.push((Hit::MenuQuery, sr));
            y = sr.bottom() + 6.0;
        }
        cv.clip(R::new(r.x, y, r.w, r.bottom() - 8.0 - y));
        if entries.is_empty() {
            cv.text("No matches", &ui13, R::new(r.x + 18.0, y, r.w - 36.0, 38.0), C::rgb(th().muted));
        }
        for (i, MenuEntry { label, glyph: icon, hint, exe, .. }) in entries.iter().enumerate().skip(top).take(rows) {
            if sep && i == n_profiles {
                cv.fill(R::new(r.x + 12.0, y + 6.0, r.w - 24.0, 1.0), C::rgb(th().border));
                y += 13.0;
            }
            let ir = R::new(r.x + 8.0, y, r.w - 16.0, 32.0);
            if i == menu.sel || hover == Hit::MenuItem(i) {
                cv.round(ir, 6.0, C::rgb(th().surface2));
            }
            let er = R::new(ir.x + 10.0, ir.y + 8.0, 16.0, 16.0);
            if !exe.as_deref().is_some_and(|p| cv.icon(p, er)) {
                cv.text(icon, &glyph_fmt(icon, 13.0), R::new(ir.x + 8.0, ir.y, 20.0, 32.0), C::rgb(th().accent));
            }
            cv.text(label, &ui13, R::new(ir.x + 36.0, ir.y, ir.w - 90.0, 32.0), C::rgb(th().text));
            if let Some(hint) = hint {
                cv.text(hint, &gfx::format("Segoe UI", 11.0, false, Align::Right), R::new(ir.x, ir.y, ir.w - 10.0, 32.0), C::rgb(th().muted));
            }
            hits.push((Hit::MenuItem(i), ir));
            y += 32.0;
        }
        cv.unclip();
        self.hits.extend(hits);
    }

    /// Tooltip (cut-off tab title, or a prompt mark's run time and exit code).
    fn paint_tip(&self, cv: &Canvas) {
        let Some((text, mx, my)) = &self.tip else { return };
        if self.menu.is_some() || self.ctx.is_some() || self.confirm.is_some() {
            return;
        }
        let (w, h) = self.size;
        let f = gfx::ui(12.0);
        let tw = gfx::measure(text, &f).min(w * 0.7);
        let (bw, bh) = (tw + 16.0, 26.0);
        let x = (mx + 12.0).min(w - bw - 6.0).max(6.0);
        let y = if my + 20.0 + bh > h - 6.0 { my - bh - 8.0 } else { my + 20.0 };
        let r = R::new(cv.snap(x), cv.snap(y), bw, bh);
        cv.round(R::new(r.x, r.y + 2.0, r.w, r.h), 6.0, C(0, 0.25));
        cv.round(r, 6.0, C::rgb(th().surface2));
        cv.stroke_round(r, 6.0, C::rgb(th().border), 1.0);
        cv.text(text, &f, R::new(r.x + 8.0, r.y, tw, r.h), C::rgb(th().text));
    }

    fn paint_toast(&self, cv: &Canvas) {
        let Some(msg) = &self.toast else { return };
        let (w, h) = self.size;
        let ui13 = gfx::ui(13.0);
        let tw = gfx::measure(msg, &ui13).min(w * 0.8 - 28.0);
        let r = R::new(cv.snap((w - tw - 28.0) / 2.0), h - 14.0 - 36.0, tw + 28.0, 36.0);
        cv.round(r, 8.0, C::rgb(th().surface2));
        cv.stroke_round(r, 8.0, C::rgb(th().border), 1.0);
        cv.text(msg, &ui13, R::new(r.x + 14.0, r.y, tw, r.h), C::rgb(th().text));
    }

    // ---- input ---------------------------------------------------------------------

    fn hit_at(&self, x: f32, y: f32) -> Hit {
        // A confirmation dialog is modal.
        if self.confirm.is_some() {
            return self
                .hits
                .iter()
                .rev()
                .find(|(h, r)| matches!(h, Hit::ConfirmYes | Hit::ConfirmNo | Hit::ConfirmBox) && r.contains(x, y))
                .map(|(h, _)| *h)
                .unwrap_or_default();
        }
        if self.fdrop.is_some() {
            if let Some((h, _)) = self.hits.iter().rev().find(|(h, r)| matches!(h, Hit::FdItem(_) | Hit::FdOpen) && r.contains(x, y)) {
                return *h;
            }
            if let Some((h, _)) = self.hits.iter().find(|(h, r)| *h == Hit::FdBox && r.contains(x, y)) {
                return *h;
            }
        }
        if self.sctx.is_some() {
            if let Some((h, _)) = self.hits.iter().rev().find(|(h, r)| matches!(h, Hit::ScCtxItem(_)) && r.contains(x, y)) {
                return *h;
            }
            if let Some((h, _)) = self.hits.iter().find(|(h, r)| *h == Hit::ScCtxBox && r.contains(x, y)) {
                return *h;
            }
        }
        // Tab context menu is the topmost overlay.
        if self.ctx.is_some() {
            if let Some((h, _)) = self.hits.iter().rev().find(|(h, r)| matches!(h, Hit::CtxItem(_) | Hit::CtxColor(_)) && r.contains(x, y)) {
                return *h;
            }
            if let Some((h, _)) = self.hits.iter().find(|(h, r)| *h == Hit::CtxBox && r.contains(x, y)) {
                return *h;
            }
        }
        // Menu overlay first (it is drawn on top).
        if self.menu.is_some() {
            if let Some((h, _)) = self.hits.iter().rev().find(|(h, r)| matches!(h, Hit::MenuItem(_) | Hit::MenuQuery) && r.contains(x, y)) {
                return *h;
            }
            if let Some((h, _)) = self.hits.iter().find(|(h, r)| *h == Hit::MenuBox && r.contains(x, y)) {
                return *h;
            }
        }
        self.hits
            .iter()
            .rev()
            .find(|(h, r)| {
                !matches!(h, Hit::MenuItem(_) | Hit::MenuBox | Hit::MenuQuery | Hit::CtxBox | Hit::CtxItem(_) | Hit::CtxColor(_) | Hit::ScCtxBox | Hit::ScCtxItem(_) | Hit::FdBox | Hit::FdItem(_) | Hit::FdOpen)
                    && r.contains(x, y)
            })
            .map(|(h, _)| *h)
            .unwrap_or_default()
    }

    /// Mouse reporting mode of the active terminal (None when the app did not ask).
    fn mouse_mode(&self) -> Option<(vt100::MouseProtocolMode, bool)> {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return None };
        let term = t.s.term.lock();
        let scr = term.parser.screen();
        let mode = scr.mouse_protocol_mode();
        (mode != vt100::MouseProtocolMode::None).then(|| (mode, scr.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr))
    }

    /// Cell under the mouse: (row, col, boundary col) clamped to the grid.
    fn cell_at(&mut self, x: f32, y: f32) -> (u16, u16, u16) {
        let area = self.term_area;
        let (rows, cols) = self.grid_size();
        let m = self.mono();
        let fx = (x - area.x) / m.cell_w;
        let row = ((y - area.y) / m.cell_h).floor().clamp(0.0, rows as f32 - 1.0) as u16;
        let col = fx.floor().clamp(0.0, cols as f32 - 1.0) as u16;
        let bcol = fx.round().clamp(0.0, cols as f32) as u16;
        (row, col, bcol)
    }

    fn term_pos(&mut self, x: f32, y: f32) -> Pos {
        let (row, _, bcol) = self.cell_at(x, y);
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return Pos { line: 0, col: 0 } };
        let term = t.s.term.lock();
        let dropped = term.parser.callbacks().dropped;
        let sb = term.parser.screen().scrollback_len();
        Pos { line: abs_line(dropped, sb, t.scroll.min(sb), row), col: bcol }
    }

    /// Visible row text, cells and the word/URL bounds around `col`.
    fn row_cells(&self, row: u16) -> Vec<String> {
        let Some(Tab::Term(t)) = self.tabs.get(self.active) else { return vec![] };
        let mut term = t.s.term.lock();
        let scr = term.parser.screen_mut();
        scr.set_scrollback(t.scroll);
        let cols = scr.size().1.get();
        let v = (0..cols).map(|c| scr.cell(row, c).map(|x| x.contents().to_string()).unwrap_or_default()).collect();
        scr.set_scrollback(0);
        v
    }

    fn word_bounds(cells: &[String], col: u16, pred: impl Fn(&str) -> bool) -> Option<(u16, u16)> {
        let col = col as usize;
        if col >= cells.len() || !pred(&cells[col]) {
            return None;
        }
        let mut s = col;
        while s > 0 && pred(&cells[s - 1]) {
            s -= 1;
        }
        let mut e = col + 1;
        while e < cells.len() && pred(&cells[e]) {
            e += 1;
        }
        Some((s as u16, e as u16))
    }

    fn url_at(&self, row: u16, col: u16) -> Option<String> {
        let cells = self.row_cells(row);
        let (s, e) = Self::word_bounds(&cells, col, |c| !c.is_empty() && !c.chars().all(char::is_whitespace))?;
        let word: String = cells[s as usize..e as usize].concat();
        let start = word.find("https://").or_else(|| word.find("http://"))?;
        let url = word[start..].trim_end_matches(|c: char| ".,;:!?)]}'\"".contains(c));
        (url.len() > 8).then(|| url.to_string())
    }

    fn mouse_report(&mut self, button: u8, motion: bool, release: bool, x: f32, y: f32) {
        let Some((_, sgr)) = self.mouse_mode() else { return };
        let (row, col, _) = self.cell_at(x, y);
        let bytes = keys::mouse(sgr, button, motion, release, col, row, Mods::now());
        if let Some(Tab::Term(t)) = self.tabs.get(self.active) {
            let _ = t.s.write(&bytes);
        }
    }

    fn field_mut(&mut self, t: FieldTarget) -> Option<&mut Field> {
        match t {
            FieldTarget::Settings(i) => match self.tabs.get_mut(self.active) {
                Some(Tab::Settings(f)) => f.fields.get_mut(i),
                _ => None,
            },
            FieldTarget::Editor(i) => match self.tabs.get_mut(self.active) {
                Some(Tab::Scripts(v)) => v.edit.as_mut().and_then(|e| e.fields.get_mut(i)),
                _ => None,
            },
            FieldTarget::Rename => self.rename.as_mut().map(|(_, f)| f),
            FieldTarget::Query => self.menu.as_mut().map(|m| &mut m.query),
            FieldTarget::Find => self.find.as_mut().map(|f| &mut f.field),
        }
    }

    /// Left edge of a field's text, from the last paint.
    fn field_origin(&self, t: FieldTarget) -> f32 {
        let (hit, pad) = match t {
            FieldTarget::Settings(i) => (Hit::Field(i), 8.0),
            FieldTarget::Editor(i) => (Hit::EdField(i), 8.0),
            FieldTarget::Rename => (Hit::Rename, 4.0),
            FieldTarget::Query => (Hit::MenuQuery, 10.0),
            FieldTarget::Find => (Hit::FindQuery, 8.0),
        };
        self.hits.iter().find(|(h, _)| *h == hit).map(|(_, r)| r.x + pad).unwrap_or(0.0)
    }

    /// Click in a text field: place the caret (Shift extends), double-click selects a word,
    /// and dragging selects.
    fn field_click(&mut self, t: FieldTarget, x: f32, y: f32) {
        let idx = self.field_hit16(t, x, y);
        let now = Instant::now();
        let (t0, lx, ly) = self.last_click;
        let dbl = now.duration_since(t0).as_millis() < unsafe { GetDoubleClickTime() } as u128
            && (x - lx).abs() < 4.0
            && (y - ly).abs() < 4.0;
        self.last_click = (now, x, y);
        self.blink_on = true;
        let shift = Mods::now().shift;
        let Some(f) = self.field_mut(t) else { return };
        let old = f.caret;
        f.set_caret16(idx);
        if dbl {
            f.select_word();
            return;
        }
        if shift {
            f.anchor.get_or_insert(old);
        } else {
            f.anchor = Some(f.caret);
        }
        self.field_drag = Some(t);
        self.acts.push(Act::Capture(true));
    }

    fn copy_text(&self, text: Option<String>) {
        if let (Some(h), Some(t)) = (self.hwnd, text) {
            clipboard_set(h, &t);
        }
    }

    fn on_mouse_down(&mut self, button: u8, x: f32, y: f32, dbl: bool) {
        if self.confirm.is_some() {
            return;
        }
        let mut hit = self.hit_at(x, y);
        self.pick_at_down = self.menu.as_ref().and_then(|m| m.pick).map(|p| p.0);
        self.tip = None;
        // A click in another pane focuses it first, then acts on it as usual.
        if let Hit::Pane(k) = hit {
            if self.menu.is_none() && self.ctx.is_none() {
                self.focus_pane(k);
                let a = self.term_area;
                hit = if x >= a.right() - SCROLLBAR_W { Hit::Scrollbar } else { Hit::Term };
            }
        }
        if let (0, Hit::Divider(k)) = (button, hit) {
            self.div_drag = Some(k);
            self.acts.push(Act::Capture(true));
            return;
        }
        if let Some(f) = &mut self.find {
            f.focused = matches!(hit, Hit::FindQuery | Hit::FindBox | Hit::FindPrev | Hit::FindNext | Hit::FindClose);
        }
        if self.ctx.is_some() && !matches!(hit, Hit::CtxBox | Hit::CtxItem(_) | Hit::CtxColor(_)) {
            self.ctx = None;
        }
        // A click that only closes a Scripts menu or dropdown must not also run a script.
        self.swallow_up = false;
        if self.fdrop.is_some() && !matches!(hit, Hit::FdBox | Hit::FdItem(_) | Hit::FdOpen | Hit::FdBtn) {
            self.fdrop = None;
            self.swallow_up = true;
        }
        let on_scripts = matches!(self.tabs.get(self.active), Some(Tab::Scripts(_)));
        if self.sctx.is_some() && !matches!(hit, Hit::ScCtxBox | Hit::ScCtxItem(_)) {
            self.sctx = None;
            self.swallow_up = true;
        }
        if on_scripts && self.menu.is_some() && !matches!(hit, Hit::MenuItem(_) | Hit::MenuBox | Hit::MenuQuery | Hit::MenuBtn) {
            self.swallow_up = true;
        }
        if self.swallow_up {
            // The click only closes the menu: don't also start a selection or drag (they
            // capture the mouse until a mouse-up that is ignored).
            self.menu = None;
            return;
        }
        if self.rename.is_some() {
            if hit == Hit::Rename {
                if button == 0 {
                    self.field_click(FieldTarget::Rename, x, y);
                }
                return;
            }
            self.commit_rename();
        }
        if self.menu.is_some() && !matches!(hit, Hit::MenuItem(_) | Hit::MenuBox | Hit::MenuQuery | Hit::MenuBtn) {
            self.menu = None;
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Settings(_))) {
            match hit {
                Hit::Field(i) => self.settings_focus(Some(i)),
                _ => self.settings_focus(None),
            }
        }
        if on_scripts && button == 0 && !self.swallow_up {
            self.scripts_mouse_down(hit, x, y);
            self.scripts_drag_start(hit, x, y);
        }
        let mods = Mods::now();
        match (button, hit) {
            (0, Hit::Tab(i)) if dbl => {
                self.activate(i);
                self.start_rename(i);
            }
            (0, Hit::Tab(i)) => {
                self.activate(i);
                let left = self.hits.iter().find(|(h, _)| *h == Hit::Tab(i)).map(|(_, r)| r.x).unwrap_or(x);
                self.tab_drag = Some(TabDrag { idx: i, start_x: x, grab: x - left, moved: false });
                self.acts.push(Act::Capture(true));
            }
            (1, Hit::Tab(i)) => self.request_close(i),
            (0, Hit::FindQuery) => self.field_click(FieldTarget::Find, x, y),
            (0, Hit::Scrollbar) => {
                self.sb_drag = Some(y);
                self.scroll_to_y(y);
                self.acts.push(Act::Capture(true));
            }
            (_, Hit::Term) if self.mouse_mode().is_some() && !mods.shift => {
                self.mouse_btn = Some(button);
                self.mouse_report(button, false, false, x, y);
                self.acts.push(Act::Capture(true));
            }
            (0, Hit::Term) => {
                if mods.ctrl {
                    let (row, col, _) = self.cell_at(x, y);
                    if let Some(url) = self.url_at(row, col).or_else(|| self.path_at(row, col)) {
                        self.acts.push(Act::OpenUrl(url));
                        return;
                    }
                }
                let now = Instant::now();
                let (t0, lx, ly) = self.last_click;
                let dbl = now.duration_since(t0).as_millis() < unsafe { GetDoubleClickTime() } as u128
                    && (x - lx).abs() < 4.0
                    && (y - ly).abs() < 4.0;
                self.last_click = (now, x, y);
                let p = self.term_pos(x, y);
                if dbl {
                    let (row, col, _) = self.cell_at(x, y);
                    let cells = self.row_cells(row);
                    if let Some((s, e)) = Self::word_bounds(&cells, col, is_word_char) {
                        if let Some(t) = self.term() {
                            t.sel = Some(Sel { a: Pos { line: p.line, col: s }, b: Pos { line: p.line, col: e } });
                        }
                        if store().get().copy_on_select {
                            self.copy_selection(false);
                        }
                    }
                    return;
                }
                if let Some(t) = self.term() {
                    t.sel = if mods.shift { t.sel.map(|s| Sel { a: s.a, b: p }) } else { Some(Sel { a: p, b: p }) };
                }
                self.selecting = true;
                self.acts.push(Act::Capture(true));
            }
            (0, Hit::Field(i)) => self.field_click(FieldTarget::Settings(i), x, y),
            (0, Hit::MenuQuery) => self.field_click(FieldTarget::Query, x, y),
            _ => {}
        }
    }

    fn on_mouse_up(&mut self, button: u8, x: f32, y: f32) {
        if button == 0 && self.div_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            self.save_tabs();
            return;
        }
        if button == 0 && self.field_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            return;
        }
        if button == 0 {
            if let Some(d) = self.tab_drag.take() {
                self.acts.push(Act::Capture(false));
                if d.moved {
                    self.save_tabs();
                }
                return;
            }
        }
        if self.confirm.is_some() {
            match (button, self.hit_at(x, y)) {
                (0, Hit::ConfirmYes) => self.confirm_yes(),
                (0, Hit::ConfirmNo) => self.confirm = None,
                _ => {}
            }
            return;
        }
        if std::mem::take(&mut self.swallow_up) {
            self.acts.push(Act::Capture(false));
            return;
        }
        if button == 0 && self.scripts_drag_end(y) {
            return;
        }
        let hit = self.hit_at(x, y);
        if self.sb_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            return;
        }
        if self.selecting && button == 0 {
            self.selecting = false;
            let mut has_sel = false;
            if let Some(t) = self.term() {
                if t.sel.map(|s| s.is_empty()).unwrap_or(false) {
                    t.sel = None;
                }
                has_sel = t.sel.is_some();
            }
            if has_sel && store().get().copy_on_select {
                self.copy_selection(false);
            }
            self.acts.push(Act::Capture(false));
            return;
        }
        if let Some(b) = self.mouse_btn.take() {
            self.mouse_report(b, false, true, x, y);
            self.acts.push(Act::Capture(false));
            return;
        }
        if let Some(ctx) = self.ctx {
            match (button, hit) {
                (0, Hit::CtxItem(id)) => {
                    self.ctx = None;
                    match id {
                        CTX_RENAME => {
                            self.activate(ctx.tab);
                            self.start_rename(ctx.tab);
                        }
                        CTX_DUPLICATE => self.duplicate_tab(ctx.tab),
                        CTX_REOPEN => self.reopen_closed(),
                        CTX_COPY_PATH => self.copy_path(ctx.tab),
                        CTX_SAVE_SCRIPT => self.save_command_as_script(ctx.tab),
                        CTX_CLOSE_OTHERS => self.close_tabs(ctx.tab, false),
                        CTX_CLOSE_RIGHT => self.close_tabs(ctx.tab, true),
                        _ => self.request_close(ctx.tab),
                    }
                }
                (0, Hit::CtxColor(c)) => {
                    self.ctx = None;
                    if let Some(Tab::Term(t)) = self.tabs.get_mut(ctx.tab) {
                        t.color = TAB_COLORS[c];
                    }
                    self.save_tabs();
                }
                _ => {}
            }
            return;
        }
        if button == 0 && hit == Hit::FdBtn {
            self.toggle_fdrop();
            return;
        }
        if self.fdrop.is_some() {
            if button == 0 {
                self.fdrop_click(hit);
            }
            return;
        }
        if self.sctx.is_some() {
            if let (0, Hit::ScCtxItem(id)) = (button, hit) {
                self.sctx_run(id);
            }
            return;
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Scripts(_))) && self.scripts_mouse_up(button, hit, x, y) {
            return;
        }
        match (button, hit) {
            (2, Hit::Tab(i)) | (2, Hit::TabClose(i)) => {
                self.menu = None;
                self.ctx = Some(Ctx { tab: i, x, y });
            }
            (0, Hit::TabClose(i)) => self.request_close(i),
            (0, Hit::New) => self.new_terminal(None),
            (1, Hit::New) => self.toggle_menu(),
            (0, Hit::FindPrev) => self.find_step(true),
            (0, Hit::FindNext) => self.find_step(false),
            (0, Hit::FindClose) => self.find = None,
            (0, Hit::MenuBtn) => self.toggle_menu(),
            (0, Hit::Hide) => self.acts.push(Act::Hide),
            (0, Hit::MenuItem(i)) => self.run_menu(i),
            (0, Hit::Select) => {
                let r = self.hits.iter().find(|(h, _)| *h == Hit::Select).map(|(_, r)| *r).unwrap_or_default();
                self.open_pick(Pick::Shell, r, self.pick_at_down);
            }
            (0, Hit::Check(i)) => {
                if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                    if let Some(c) = f.checks.get_mut(i) {
                        *c = !*c;
                    }
                }
                self.save_form();
            }
            (0, Hit::ThemeSelect) => {
                let r = self.hits.iter().find(|(h, _)| *h == Hit::ThemeSelect).map(|(_, r)| *r).unwrap_or_default();
                self.open_pick(Pick::Theme, r, self.pick_at_down);
            }
            (0, Hit::ProfAdd) => {
                if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                    let first = f.fields.len();
                    f.fields.extend(Form::prof_fields("", "", "", ""));
                    f.prof_env.push(Default::default());
                    f.focus = Some(first);
                    f.content_h += 4.0 * 64.0;
                    f.scroll = f32::MAX; // clamped to the end on the next paint
                }
                self.blink_on = true;
            }
            (0, Hit::ProfRemove(k)) => {
                if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                    let at = BASE_FIELDS + k * PROF_FIELDS;
                    if at + PROF_FIELDS <= f.fields.len() {
                        f.fields.drain(at..at + PROF_FIELDS);
                        if k < f.prof_env.len() {
                            f.prof_env.remove(k);
                        }
                        f.focus = None;
                    }
                }
                self.save_form();
            }
            (0, Hit::OpenJson) => self.acts.push(Act::OpenJson),
            (0, Hit::UpdCheck) => crate::updater::check(app(), true),
            (0, Hit::UpdInstall) => crate::updater::install(app()),
            (0, Hit::UpdPage) => {
                let v = match crate::updater::snapshot() {
                    (crate::updater::Status::Available, Some(i)) => i.version,
                    _ => crate::updater::current_version(app()),
                };
                self.acts.push(Act::OpenUrl(crate::updater::release_page(Some(&v))));
            }
            (2, Hit::Term) => {
                if !self.copy_selection(true) {
                    self.paste();
                }
            }
            _ => {}
        }
    }

    fn scroll_to_y(&mut self, y: f32) {
        let area = self.term_area;
        if let Some(t) = self.term() {
            let sb = t.s.term.lock().parser.screen().scrollback_len();
            let f = ((y - area.y) / area.h.max(1.0)).clamp(0.0, 1.0);
            t.scroll = ((1.0 - f) * sb as f32).round() as usize;
        }
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) -> bool {
        self.mouse = (x, y);
        let hit = self.hit_at(x, y);
        let mut repaint = hit != self.hover;
        self.hover = hit;
        // Tooltip: shown after the mouse rests on a zone for a moment.
        let key = self.tip_zones.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, t)| t.clone());
        if key != self.tip_key {
            self.tip_key = key;
            if self.tip.take().is_some() {
                repaint = true;
            }
            self.acts.push(if self.tip_key.is_some() { Act::Timer(TIMER_TIP, 550) } else { Act::KillTimer(TIMER_TIP) });
        }
        if let Some(k) = self.div_drag {
            if let Some(d) = self.dividers.get(k).cloned() {
                let ratio = if d.side { (x - d.parent.x - PANE_GAP / 2.0) / (d.parent.w - PANE_GAP).max(1.0) } else {
                    (y - d.parent.y - PANE_GAP / 2.0) / (d.parent.h - PANE_GAP).max(1.0)
                };
                // Keep both sides at least the minimum pane size.
                let m = self.mono();
                let span = if d.side { d.parent.w } else { d.parent.h };
                let min = if d.side { MIN_PANE_COLS as f32 * m.cell_w + SCROLLBAR_W } else { MIN_PANE_ROWS as f32 * m.cell_h };
                let lim = (min / span.max(1.0)).min(0.45);
                let ratio = ratio.clamp(lim, 1.0 - lim);
                if let Some(Tab::Term(t)) = self.tabs.get_mut(self.active) {
                    if let Some(Node::Split { ratio: r, .. }) = t.layout.at_mut(&d.path) {
                        *r = ratio;
                    }
                }
                self.compute_term_area();
                self.resize_active();
                // compute_term_area rebuilt the dividers; keep dragging the same one.
                self.div_drag = self.dividers.iter().position(|e| e.path == d.path);
            }
            return true;
        }
        if self.sb_drag.is_some() {
            self.scroll_to_y(y);
            return true;
        }
        if self.scripts_drag_move(x, y) {
            return true;
        }
        if let Some(t) = self.field_drag {
            let idx = self.field_hit16(t, x, y);
            if let Some(f) = self.field_mut(t) {
                f.set_caret16(idx);
            }
            self.blink_on = true;
            return true;
        }
        if let Some(mut d) = self.tab_drag {
            if !d.moved && (x - d.start_x).abs() < 5.0 {
                return repaint;
            }
            d.moved = true;
            // Swap with a neighbour once the dragged tab's centre passes the neighbour's centre.
            let slot = |ui: &Ui, i: usize| ui.hits.iter().find(|(h, _)| *h == Hit::Tab(i)).map(|(_, r)| *r);
            if let Some(cur) = slot(self, d.idx) {
                let centre = x - d.grab + cur.w / 2.0;
                let target = if d.idx + 1 < self.tabs.len() && slot(self, d.idx + 1).is_some_and(|n| centre > n.x + n.w / 2.0) {
                    Some(d.idx + 1)
                } else if d.idx > 0 && slot(self, d.idx - 1).is_some_and(|p| centre < p.x + p.w / 2.0) {
                    Some(d.idx - 1)
                } else {
                    None
                };
                if let Some(t) = target {
                    self.tabs.swap(d.idx, t);
                    if self.active == d.idx {
                        self.active = t;
                    } else if self.active == t {
                        self.active = d.idx;
                    }
                    // Keep slot hit-rects in step until the next paint refreshes them.
                    let (a, b) = (slot(self, d.idx), slot(self, t));
                    if let (Some(a), Some(b)) = (a, b) {
                        let (l, rr) = if a.x < b.x { (a, b) } else { (b, a) };
                        let gap = rr.x - l.right();
                        let (first, second) = if t > d.idx { (d.idx, t) } else { (t, d.idx) };
                        // After the swap, index `first` holds the tab that was at `second`.
                        let w_first = if first == d.idx { b.w } else { a.w };
                        let new_first = R::new(l.x, l.y, w_first, l.h);
                        let new_second = R::new(l.x + w_first + gap, l.y, rr.right() - (l.x + w_first + gap), l.h);
                        for (h, r) in self.hits.iter_mut() {
                            if *h == Hit::Tab(first) {
                                *r = new_first;
                            } else if *h == Hit::Tab(second) {
                                *r = new_second;
                            }
                        }
                    }
                    d.idx = t;
                }
            }
            self.tab_drag = Some(d);
            return true;
        }
        if self.selecting {
            // Drag past the top/bottom edge scrolls.
            let area = self.term_area;
            if let Some(t) = self.term() {
                let sb = t.s.term.lock().parser.screen().scrollback_len();
                if y < area.y {
                    t.scroll = (t.scroll + 1).min(sb);
                } else if y > area.bottom() {
                    t.scroll = t.scroll.saturating_sub(1);
                }
            }
            let p = self.term_pos(x, y);
            if let Some(t) = self.term() {
                if let Some(s) = &mut t.sel {
                    s.b = p;
                }
            }
            return true;
        }
        if let Some(b) = self.mouse_btn {
            self.mouse_report(b, true, false, x, y);
        } else if hit == Hit::Term {
            if let Some((vt100::MouseProtocolMode::AnyMotion, _)) = self.mouse_mode() {
                self.mouse_report(3, true, false, x, y);
            }
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Term(_))) && (hit == Hit::Term) != (self.hover == Hit::Term) {
            repaint = true;
        }
        repaint
    }

    fn on_wheel(&mut self, delta: i32, x: f32, y: f32) {
        let notches = delta as f32 / 120.0;
        if self.fdrop.is_some() && self.confirm.is_none() {
            self.fdrop_wheel(delta);
            return;
        }
        if self.menu.is_some() && self.confirm.is_none() {
            self.menu_move(if delta > 0 { -1 } else { 1 } * notches.abs().round().max(1.0) as i32);
            return;
        }
        if self.confirm.is_some() || self.menu.is_some() || self.ctx.is_some() {
            return;
        }
        if self.sctx.take().is_some() {
            return;
        }
        if Mods::now().ctrl {
            self.zoom(if delta > 0 { 1 } else { -1 });
            return;
        }
        if let Hit::Pane(k) = self.hit_at(x, y) {
            self.focus_pane(k);
        }
        let is_term = matches!(self.tabs.get(self.active), Some(Tab::Term(_)));
        if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
            f.scroll -= notches * 48.0;
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Scripts(_))) {
            self.scripts_wheel(notches);
        }
        match is_term {
            true => {
                if self.mouse_mode().is_some() && !Mods::now().shift {
                    let b = if delta > 0 { 64 } else { 65 };
                    for _ in 0..notches.abs().round().max(1.0) as usize {
                        self.mouse_report(b, false, false, x, y);
                    }
                    return;
                }
                let Some(t) = self.term() else { return };
                let (alt, app_cursor, sb) = {
                    let term = t.s.term.lock();
                    let s = term.parser.screen();
                    (s.alternate_screen(), s.application_cursor(), s.scrollback_len())
                };
                let lines = (notches.abs() * 3.0).round().max(1.0) as usize;
                if alt {
                    // Alternate screen without mouse mode: send arrow keys (like xterm).
                    let seq: &[u8] = match (delta > 0, app_cursor) {
                        (true, true) => b"\x1bOA",
                        (true, false) => b"\x1b[A",
                        (false, true) => b"\x1bOB",
                        (false, false) => b"\x1b[B",
                    };
                    let _ = t.s.write(&seq.repeat(lines));
                } else if delta > 0 {
                    t.scroll = (t.scroll + lines).min(sb);
                } else {
                    t.scroll = t.scroll.saturating_sub(lines);
                }
            }
            false => {}
        }
    }

    /// WM_KEYDOWN / WM_SYSKEYDOWN. Returns true if handled.
    fn on_key(&mut self, vk: VIRTUAL_KEY) -> bool {
        self.suppress_char = false;
        if matches!(vk, VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | VK_CAPITAL) {
            return false;
        }
        let m = Mods::now();
        let handled = self.on_key_inner(vk, m);
        if handled {
            self.suppress_char = true;
            self.blink_on = true;
        }
        handled
    }

    fn on_key_inner(&mut self, vk: VIRTUAL_KEY, m: Mods) -> bool {
        let letter = |c: u8| vk.0 == c as u16;
        if self.confirm.is_some() {
            match vk {
                VK_RETURN => self.confirm_yes(),
                VK_ESCAPE => self.confirm = None,
                _ => {}
            }
            return true;
        }
        if self.ctx.is_some() {
            if vk == VK_ESCAPE {
                self.ctx = None;
                return true;
            }
            self.ctx = None;
        }
        if self.sctx.is_some() {
            self.sctx = None;
            if vk == VK_ESCAPE {
                return true;
            }
        }
        if self.fdrop.is_some() && self.fdrop_key(vk, m) {
            return true;
        }
        if let Some((_, f)) = &mut self.rename {
            match vk {
                VK_RETURN => self.commit_rename(),
                VK_ESCAPE => self.rename = None,
                _ if m.ctrl && !m.alt && letter(b'V') => self.paste(),
                _ => {
                    let mut copy = None;
                    let handled = f.key(vk, m, &mut copy);
                    self.copy_text(copy);
                    if !handled && !m.ctrl && !m.alt {
                        return false; // printable keys arrive as WM_CHAR
                    }
                }
            }
            return true;
        }
        if let Some(f) = self.find.as_mut().filter(|f| f.focused) {
            match vk {
                VK_ESCAPE => self.find = None,
                VK_RETURN | VK_F3 => self.find_step(!m.shift),
                _ if m.ctrl && m.shift && !m.alt && letter(b'F') => f.field.select_all(),
                _ if m.ctrl && !m.alt && letter(b'V') => self.paste(),
                _ => {
                    let mut copy = None;
                    let handled = f.field.key(vk, m, &mut copy);
                    self.copy_text(copy);
                    if handled {
                        return true;
                    }
                    if !m.ctrl && !m.alt {
                        return false; // printable keys arrive as WM_CHAR
                    }
                    // Other Ctrl/Alt chords fall through to the shortcuts below.
                }
            }
            if !(m.ctrl || m.alt) || matches!(vk, VK_ESCAPE | VK_RETURN | VK_F3) || letter(b'F') || letter(b'V') {
                return true;
            }
        }
        let shortcut = m.ctrl && !m.alt;
        if shortcut && m.shift && letter(b'T') {
            self.new_terminal(None);
            return true;
        }
        if shortcut && m.shift && letter(b'W') {
            self.request_close_pane();
            return true;
        }
        if shortcut && m.shift && letter(b'P') {
            self.open_menu(true);
            return true;
        }
        if shortcut && m.shift && letter(b'Z') {
            self.reopen_closed();
            return true;
        }
        if shortcut && m.shift && letter(b'R') {
            self.open_scripts();
            return true;
        }
        if shortcut && m.shift && letter(b'F') {
            self.open_find();
            return true;
        }
        if shortcut && m.shift && letter(b'K') {
            self.clear_scrollback();
            return true;
        }
        if vk == VK_F3 && self.find.is_some() {
            self.find_step(!m.shift);
            return true;
        }
        if shortcut && !m.shift && (b'1'..=b'9').any(|d| letter(d)) && !self.tabs.is_empty() {
            let d = (vk.0 as u8 - b'1') as usize;
            self.activate(if d == 8 { self.tabs.len() - 1 } else { d.min(self.tabs.len() - 1) });
            return true;
        }
        if shortcut && !m.shift && (vk == VK_PRIOR || vk == VK_NEXT) && !self.tabs.is_empty() {
            let n = self.tabs.len();
            self.activate(if vk == VK_PRIOR { (self.active + n - 1) % n } else { (self.active + 1) % n });
            return true;
        }
        if shortcut && matches!(vk, VK_OEM_PLUS | VK_ADD) {
            self.zoom(1);
            return true;
        }
        if shortcut && matches!(vk, VK_OEM_MINUS | VK_SUBTRACT) {
            self.zoom(-1);
            return true;
        }
        if shortcut && !m.shift && (letter(b'0') || vk == VK_NUMPAD0) {
            self.zoom(0);
            return true;
        }
        if m.ctrl && vk == VK_TAB && !self.tabs.is_empty() {
            let n = self.tabs.len();
            self.activate(if m.shift { (self.active + n - 1) % n } else { (self.active + 1) % n });
            return true;
        }
        if m.ctrl && !m.alt && letter(b'V') {
            self.paste();
            return true;
        }
        let is_term = matches!(self.tabs.get(self.active), Some(Tab::Term(_)));
        if is_term && self.menu.is_none() && shortcut && !m.shift && (vk == VK_UP || vk == VK_DOWN) && self.jump_prompt(vk == VK_UP) {
            return true;
        }
        if is_term && self.menu.is_none() && m.alt && m.shift && !m.ctrl {
            let side = match vk {
                VK_OEM_PLUS | VK_ADD => Some(Some(true)),
                VK_OEM_MINUS | VK_SUBTRACT => Some(Some(false)),
                _ if letter(b'D') => Some(None),
                _ => None,
            };
            if let Some(side) = side {
                self.split_pane(side);
                return true;
            }
        }
        if is_term && self.menu.is_none() && m.alt && !m.shift && !m.ctrl {
            let dir = match vk {
                VK_LEFT => Some((-1, 0)),
                VK_RIGHT => Some((1, 0)),
                VK_UP => Some((0, -1)),
                VK_DOWN => Some((0, 1)),
                _ => None,
            };
            if let Some((dx, dy)) = dir {
                if self.move_focus(dx, dy) {
                    return true;
                }
            }
        }
        if let Some(menu) = &mut self.menu {
            match vk {
                VK_ESCAPE => self.menu = None,
                VK_DOWN => self.menu_move(1),
                VK_UP => self.menu_move(-1),
                VK_NEXT => self.menu_move(8),
                VK_PRIOR => self.menu_move(-8),
                VK_RETURN => {
                    let i = menu.sel;
                    self.run_menu(i);
                }
                _ => {
                    let mut copy = None;
                    let handled = menu.query.key(vk, m, &mut copy);
                    if handled && copy.is_none() {
                        menu.sel = 0;
                    }
                    self.copy_text(copy);
                    return handled; // printable keys arrive as WM_CHAR
                }
            }
            return true;
        }
        let kind = match self.tabs.get(self.active) {
            Some(Tab::Term(_)) => 1,
            Some(Tab::Settings(_)) => 2,
            Some(Tab::Scripts(_)) => 3,
            None => 0,
        };
        if kind == 3 {
            return self.scripts_key(vk, m);
        }
        if kind == 2 && vk == VK_RETURN {
            self.save_form();
            return true;
        }
        match self.tabs.get_mut(self.active) {
            Some(Tab::Settings(f)) => {
                if vk == VK_TAB {
                    let n = f.fields.len();
                    let next = match (f.focus, m.shift) {
                        (None, false) => 0,
                        (None, true) => n - 1,
                        (Some(i), false) => (i + 1) % n,
                        (Some(i), true) => (i + n - 1) % n,
                    };
                    self.settings_focus(Some(next));
                    if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                        f.fields[next].select_all();
                    }
                    return true;
                }
                if let Some(i) = f.focus {
                    let mut copy = None;
                    if f.fields[i].key(vk, m, &mut copy) {
                        self.copy_text(copy);
                        return true;
                    }
                }
                false
            }
            Some(Tab::Term(t)) => {
                let alive = t.s.alive();
                let app_cursor = t.s.term.lock().parser.screen().application_cursor();
                if !alive {
                    let id = t.s.id;
                    self.close_pane(id);
                    return true;
                }
                if m.ctrl && !m.alt && letter(b'C') {
                    if self.copy_selection(!m.shift) || m.shift {
                        return true;
                    }
                }
                if m.shift && !m.ctrl && (vk == VK_PRIOR || vk == VK_NEXT) {
                    let (rows, _) = self.grid_size();
                    if let Some(t) = self.term() {
                        let sb = t.s.term.lock().parser.screen().scrollback_len();
                        let page = rows.saturating_sub(1).max(1) as usize;
                        t.scroll = if vk == VK_PRIOR { (t.scroll + page).min(sb) } else { t.scroll.saturating_sub(page) };
                    }
                    return true;
                }
                if let Some(seq) = keys::special(vk, m, app_cursor) {
                    self.send(&seq);
                    return true;
                }
                false
            }
            Some(Tab::Scripts(_)) => false,
            None => {
                if vk == VK_RETURN {
                    self.new_terminal(None);
                    return true;
                }
                false
            }
        }
    }

    fn on_char(&mut self, unit: u16, alt: bool) {
        if std::mem::take(&mut self.suppress_char) {
            return;
        }
        let c = if (0xD800..0xDC00).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        } else if (0xDC00..0xE000).contains(&unit) {
            match self.high_surrogate.take() {
                Some(hi) => char::decode_utf16([hi, unit]).next().and_then(|r| r.ok()),
                None => None,
            }
        } else {
            char::from_u32(unit as u32)
        };
        let Some(c) = c else { return };
        if self.confirm.is_some() {
            return;
        }
        if let Some(f) = self.find.as_mut().filter(|f| f.focused) {
            if !c.is_control() {
                f.field.insert(&c.to_string());
            }
            return;
        }
        if let Some((_, f)) = &mut self.rename {
            if !c.is_control() {
                f.insert(&c.to_string());
            }
            return;
        }
        if let Some(menu) = &mut self.menu {
            if !c.is_control() {
                menu.query.insert(&c.to_string());
                menu.sel = 0;
            }
            return;
        }
        match self.tabs.get_mut(self.active) {
            Some(Tab::Settings(f)) => {
                if let Some(i) = f.focus {
                    if !c.is_control() {
                        f.fields[i].insert(&c.to_string());
                    }
                }
            }
            Some(Tab::Scripts(_)) => self.scripts_char(c),
            Some(Tab::Term(t)) => {
                if !t.s.alive() {
                    let id = t.s.id;
                    self.close_pane(id);
                    return;
                }
                self.send(&keys::chars(c, alt));
            }
            None => {}
        }
    }

    fn handle(&mut self, h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let scale = self.scale();
        let pt = |lp: LPARAM| ((lp.0 & 0xffff) as i16 as f32 / scale, ((lp.0 >> 16) & 0xffff) as i16 as f32 / scale);
        let repaint = |h: HWND| unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        };
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                unsafe { BeginPaint(h, &mut ps) };
                self.paint(h);
                unsafe {
                    let _ = EndPaint(h, &ps);
                }
                Some(LRESULT(0))
            }
            WM_NCHITTEST => {
                let (sx, sy) = ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
                let mut r = RECT::default();
                unsafe {
                    let _ = GetWindowRect(h, &mut r);
                }
                let b = (6.0 * scale) as i32;
                let (l, rt, t, bt) = (sx < r.left + b, sx >= r.right - b, sy < r.top + b, sy >= r.bottom - b);
                let code = match (l, rt, t, bt) {
                    (true, _, true, _) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, true, _, true) => HTBOTTOMRIGHT,
                    (true, ..) => HTLEFT,
                    (_, true, ..) => HTRIGHT,
                    (_, _, true, _) => HTTOP,
                    (.., true) => HTBOTTOM,
                    _ => {
                        let (x, y) = ((sx - r.left) as f32 / scale, (sy - r.top) as f32 / scale);
                        if y < 1.0 + BAR_H && self.hit_at(x, y) == Hit::None {
                            HTCAPTION
                        } else {
                            HTCLIENT
                        }
                    }
                };
                Some(LRESULT(code as isize))
            }
            WM_SETCURSOR => {
                if (lp.0 & 0xffff) as u32 == HTCLIENT {
                    let cur = match self.hover {
                        Hit::Term if self.mouse_mode().is_none() || Mods::now().shift => IDC_IBEAM,
                        Hit::Field(_) | Hit::Rename | Hit::FindQuery => IDC_IBEAM,
                        Hit::Divider(k) => match self.dividers.get(k) {
                            Some(d) if d.side => IDC_SIZEWE,
                            Some(_) => IDC_SIZENS,
                            None => IDC_ARROW,
                        },
                        Hit::Pane(_) => IDC_IBEAM,
                        _ => IDC_ARROW,
                    };
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, cur) {
                            SetCursor(Some(c));
                        }
                    }
                    return Some(LRESULT(1));
                }
                None
            }
            WM_DROPFILES => {
                let drop = windows::Win32::UI::Shell::HDROP(wp.0 as *mut _);
                let mut paths = vec![];
                unsafe {
                    let n = windows::Win32::UI::Shell::DragQueryFileW(drop, u32::MAX, None);
                    for i in 0..n {
                        let len = windows::Win32::UI::Shell::DragQueryFileW(drop, i, None) as usize;
                        let mut buf = vec![0u16; len + 1];
                        let got = windows::Win32::UI::Shell::DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                        paths.push(String::from_utf16_lossy(&buf[..got]));
                    }
                    windows::Win32::UI::Shell::DragFinish(drop);
                }
                if let Some(Tab::Term(t)) = self.tabs.get(self.active) {
                    let kind = t.s.kind.clone();
                    let text = paths.iter().map(|p| quote_path(&kind, p)).collect::<Vec<_>>().join(" ");
                    if !text.is_empty() {
                        self.send(text.as_bytes());
                        unsafe {
                            let _ = SetForegroundWindow(h);
                        }
                    }
                }
                repaint(h);
                Some(LRESULT(0))
            }
            // Paint synchronously while the window is being resized: waiting for WM_PAINT lets
            // DWM show the newly exposed right/bottom strip unpainted (white) for a frame.
            WM_SIZE => {
                self.paint(h);
                unsafe {
                    let _ = ValidateRect(Some(h), None);
                }
                Some(LRESULT(0))
            }
            WM_MOVING if store().get().snap_edges => {
                let rc = unsafe { &mut *(lp.0 as *mut RECT) };
                snap_rect(h, rc);
                Some(LRESULT(1))
            }
            WM_DPICHANGED => {
                let r = unsafe { &*(lp.0 as *const RECT) };
                self.dpi = (wp.0 & 0xffff) as u32;
                self.mono = None;
                if let Some(c) = &mut self.canvas {
                    c.set_dpi(self.dpi);
                }
                // Applied after the borrow is released (SetWindowPos re-enters the wndproc).
                self.acts.push(Act::SetPos(r.left, r.top, r.right - r.left, r.bottom - r.top));
                Some(LRESULT(0))
            }
            WM_SETFOCUS => {
                self.focused = true;
                self.blink_on = true;
                self.acts.push(Act::Timer(TIMER_BLINK, 600));
                repaint(h);
                Some(LRESULT(0))
            }
            WM_KILLFOCUS => {
                self.focused = false;
                self.acts.push(Act::KillTimer(TIMER_BLINK));
                repaint(h);
                Some(LRESULT(0))
            }
            WM_TIMER => {
                match wp.0 {
                    TIMER_BLINK => self.blink_on = !self.blink_on,
                    TIMER_TOAST => {
                        self.toast = None;
                        self.acts.push(Act::KillTimer(TIMER_TOAST));
                    }
                    TIMER_FIND => self.acts.push(Act::KillTimer(TIMER_FIND)),
                    TIMER_PENDING => self.pump_pending(),
                    TIMER_TIP => {
                        self.acts.push(Act::KillTimer(TIMER_TIP));
                        self.tip = self.tip_key.clone().map(|t| (t, self.mouse.0, self.mouse.1));
                    }
                    TIMER_FLASH => {
                        self.flash = false;
                        self.acts.push(Act::KillTimer(TIMER_FLASH));
                    }
                    TIMER_STATUS => {
                        if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                            f.status.clear();
                        }
                        self.acts.push(Act::KillTimer(TIMER_STATUS));
                    }
                    TIMER_DESTROY => {
                        self.acts.push(Act::KillTimer(TIMER_DESTROY));
                        if !VISIBLE.load(Ordering::SeqCst) {
                            self.acts.push(Act::Destroy);
                        }
                    }
                    _ => {}
                }
                repaint(h);
                Some(LRESULT(0))
            }
            WM_APP_DIRTY => {
                repaint(h);
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = VIRTUAL_KEY(wp.0 as u16);
                if msg == WM_SYSKEYDOWN && vk == VK_F4 {
                    return None; // Alt+F4 -> WM_CLOSE -> hide
                }
                let handled = self.on_key(vk);
                repaint(h);
                handled.then_some(LRESULT(0))
            }
            WM_CHAR | WM_SYSCHAR => {
                if msg == WM_SYSCHAR && !matches!(self.tabs.get(self.active), Some(Tab::Term(_))) {
                    return Some(LRESULT(0));
                }
                self.on_char(wp.0 as u16, msg == WM_SYSCHAR);
                repaint(h);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                if !self.tracking {
                    self.tracking = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: h,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
                let (x, y) = pt(lp);
                if self.on_mouse_move(x, y) {
                    repaint(h);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.tip_key = None;
                self.tip = None;
                self.acts.push(Act::KillTimer(TIMER_TIP));
                if self.hover != Hit::None {
                    self.hover = Hit::None;
                    repaint(h);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN | WM_RBUTTONDOWN => {
                let b = match msg {
                    WM_MBUTTONDOWN => 1,
                    WM_RBUTTONDOWN => 2,
                    _ => 0,
                };
                let (x, y) = pt(lp);
                self.on_mouse_down(b, x, y, msg == WM_LBUTTONDBLCLK);
                repaint(h);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP => {
                let b = match msg {
                    WM_MBUTTONUP => 1,
                    WM_RBUTTONUP => 2,
                    _ => 0,
                };
                let (x, y) = pt(lp);
                self.on_mouse_up(b, x, y);
                repaint(h);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as i32;
                let mut p = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                unsafe {
                    let _ = ScreenToClient(h, &mut p);
                }
                self.on_wheel(delta, p.x as f32 / scale, p.y as f32 / scale);
                repaint(h);
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                self.selecting = false;
                self.sb_drag = None;
                self.tab_drag = None;
                self.field_drag = None;
                self.sdrag = None;
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.acts.push(Act::Hide);
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                HWND_PANEL.store(0, Ordering::SeqCst);
                self.canvas = None;
                self.hwnd = None;
                self.menu = None;
                self.ctx = None;
                self.rename = None;
                self.confirm = None;
                self.sctx = None;
                self.fdrop = None;
                self.focused = false;
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Frameless: the whole window is client area (DWM still draws the shadow).
        WM_NCCALCSIZE if wp.0 != 0 => return LRESULT(0),
        // Double-click on empty tab-bar space opens a new tab (and never maximizes).
        WM_NCLBUTTONDBLCLK if wp.0 == HTCAPTION as usize => {
            run_ui(|u| u.new_terminal(None));
            invalidate();
            return LRESULT(0);
        }
        // Fill with the background colour so any area Direct2D hasn't painted yet is dark, not white.
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            let _ = GetClientRect(h, &mut rc);
            FillRect(HDC(wp.0 as _), &rc, bg_brush());
            return LRESULT(1);
        }
        // Never let Windows paint the (hidden) frame over our content when activation changes.
        WM_NCPAINT => return LRESULT(0),
        WM_NCACTIVATE => return DefWindowProcW(h, msg, wp, LPARAM(-1)),
        // Alt taps must not enter menu mode (would swallow the next key).
        WM_SYSCOMMAND if (wp.0 & 0xFFF0) == SC_KEYMENU as usize => return LRESULT(0),
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lp.0 as *mut MINMAXINFO);
            let s = GetDpiForWindow(h).max(96) as f32 / 96.0;
            mmi.ptMinTrackSize = POINT { x: (420.0 * s) as i32, y: (260.0 * s) as i32 };
            return LRESULT(0);
        }
        _ => {}
    }
    match run_ui(|u| u.handle(h, msg, wp, lp)).flatten() {
        Some(r) => r,
        None => DefWindowProcW(h, msg, wp, lp),
    }
}


