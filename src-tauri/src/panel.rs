//! The panel: a native Win32 window drawn with Direct2D/DirectWrite. Tabs, terminals,
//! the launcher menu and settings all live here. UI state outlives the window, which
//! is destroyed after the grace period to free its drawing resources.

use crate::config::{Settings, Store};
use crate::gfx::{self, Align, Canvas, Mono, C, R};
use crate::keys::{self, Mods};
use crate::profiles::{self, Profile};
use crate::pty::{Session, Sessions, Term};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tauri::{AppHandle, Manager};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmFlush, DwmSetWindowAttribute, DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED,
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

// ---- palette (GitHub dark, same as the old CSS / xterm theme) ------------------

const BG: u32 = 0x0d1117;
const BAR: u32 = 0x010409;
const SURFACE: u32 = 0x161b22;
const SURFACE2: u32 = 0x1f2630;
const BORDER: u32 = 0x30363d;
const TEXT: u32 = 0xe6edf3;
const MUTED: u32 = 0x8b949e;
const ACCENT: u32 = 0x58a6ff;
const SELECTION: u32 = 0x264f78;
const ANSI: [u32; 16] = [
    0x484f58, 0xff7b72, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4, //
    0x6e7681, 0xffa198, 0x56d364, 0xe3b341, 0x79c0ff, 0xd2a8ff, 0x56d4dd, 0xffffff,
];

const BAR_H: f32 = 38.0;
const SCROLLBAR_W: f32 = 10.0;
const CLASS: PCWSTR = w!("CaretPanel");
const WM_APP_DIRTY: u32 = WM_APP + 10;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_BLINK: usize = 1;
const TIMER_TOAST: usize = 2;
const TIMER_DESTROY: usize = 3;
const TIMER_STATUS: usize = 4;

static HWND_PANEL: AtomicIsize = AtomicIsize::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);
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
        Cmd::Reposition => {
            if VISIBLE.load(Ordering::SeqCst) {
                if let Some(h) = hwnd() {
                    position(h, false);
                }
            }
        }
        Cmd::Destroy => destroy(),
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
    Save,
    OpenJson,
    UpdCheck,
    UpdInstall,
    UpdPage,
    MenuQuery,
    CtxBox,
    CtxItem(u8),
    CtxColor(usize),
    Rename,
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

struct TermTab {
    s: Arc<Session>,
    scroll: usize,
    last_total: u64,
    sel: Option<Sel>,
    /// User-chosen name (overrides the shell's title).
    name: Option<String>,
    /// Tab colour (0xRRGGBB).
    color: Option<u32>,
}

impl TermTab {
    fn new(s: Arc<Session>) -> Self {
        TermTab { s, scroll: 0, last_total: 0, sel: None, name: None, color: None }
    }
    fn title(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.s.title())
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
            cv.fill(R::new(x0, y, x1 - x0, h), C::rgb(SELECTION));
        }
    }
}

/// Which text field a mouse drag is selecting in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum FieldTarget {
    Settings(usize),
    Rename,
    Query,
}

struct Form {
    fields: Vec<Field>,
    profile: Option<String>,
    bubble: bool,
    autostart: bool,
    auto_update: bool,
    jump_updates: bool,
    focus: Option<usize>,
    scroll: f32,
    content_h: f32,
    status: String,
}

impl Form {
    fn new(s: &Settings) -> Form {
        use tauri_plugin_autostart::ManagerExt;
        Form {
            fields: vec![
                Field::new("Font family", s.font_family.clone()),
                Field::new("Font size", s.font_size.to_string()),
                Field::new("Global hotkey", s.hotkey.clone()),
                Field::new("Free memory after the panel is hidden for (seconds)", s.grace_seconds.to_string()),
                Field::new("Scrollback lines", s.scrollback.to_string()),
            ],
            profile: s.default_profile.clone(),
            bubble: s.bubble_visible,
            autostart: app().autolaunch().is_enabled().unwrap_or(false),
            auto_update: s.auto_check_updates,
            jump_updates: false,
            focus: None,
            scroll: 0.0,
            content_h: 0.0,
            status: String::new(),
        }
    }
}

enum Tab {
    Term(TermTab),
    Settings(Form),
}

struct Menu {
    query: Field,
    sel: usize,
}

enum Act {
    Hide,
    ShellPicker(i32, i32),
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
    mouse_btn: Option<u8>,
    last_click: (Instant, f32, f32),
    canvas: Option<Canvas>,
    mono: Option<Mono>,
    dpi: u32,
    size: (f32, f32),
    term_area: R,
    profiles: Option<Vec<Profile>>,
    acts: Vec<Act>,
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
            mouse_btn: None,
            last_click: (Instant::now(), -100.0, -100.0),
            canvas: None,
            mono: None,
            dpi: 96,
            size: (760.0, 480.0),
            term_area: R::default(),
            profiles: None,
            acts: vec![],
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
        Act::ShellPicker(x, y) => shell_picker(x, y),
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
    run_ui(|u| {
        if u.tabs.is_empty() {
            u.new_terminal(None);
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

/// Solid brush in the panel background colour (COLORREF is 0x00BBGGRR).
fn bg_brush() -> HBRUSH {
    static BRUSH: AtomicIsize = AtomicIsize::new(0);
    let mut b = BRUSH.load(Ordering::SeqCst);
    if b == 0 {
        let rgb = ((BG & 0xff) << 16) | (BG & 0xff00) | (BG >> 16);
        b = unsafe { CreateSolidBrush(COLORREF(rgb)) }.0 as isize;
        BRUSH.store(b, Ordering::SeqCst);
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
    if VISIBLE.load(Ordering::SeqCst) && (cur.panel_width, cur.panel_height) != (w, ht) && w > 0 && ht > 0 {
        st.update(|s| {
            s.panel_width = w;
            s.panel_height = ht;
        });
    }
    VISIBLE.store(false, Ordering::SeqCst);
    run_ui(|u| u.menu = None);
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
    let (pw, ph) = current.unwrap_or(((s.panel_width as f32 * scale) as i32, (s.panel_height as f32 * scale) as i32));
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

fn shell_picker(x: i32, y: i32) {
    let Some(h) = hwnd() else { return };
    let (profiles, current) = match run_ui(|u| {
        let cur = match u.tabs.get(u.active) {
            Some(Tab::Settings(f)) => f.profile.clone(),
            _ => None,
        };
        (u.profiles().clone(), cur)
    }) {
        Some(v) => v,
        None => return,
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let flag = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(menu, flag(current.is_none()), 1, w!("First detected"));
        for (i, p) in profiles.iter().enumerate() {
            let _ = AppendMenuW(menu, flag(current.as_deref() == Some(&p.id)), 2 + i, &HSTRING::from(p.name.as_str()));
        }
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, x, y, Some(0), h, None);
        let _ = DestroyMenu(menu);
        let pick = match cmd.0 {
            0 => return,
            1 => None,
            n => profiles.get(n as usize - 2).map(|p| p.id.clone()),
        };
        // Apply right away: new tabs should use it without having to press Save.
        store().update(|s| s.default_profile = pick.clone());
        run_ui(|u| {
            if let Some(Tab::Settings(f)) = u.tabs.get_mut(u.active) {
                f.profile = pick;
            }
            u.toast("Default shell updated".to_string());
        });
    }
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
    let al = app().autolaunch();
    if al.is_enabled().unwrap_or(!autostart) != autostart {
        let r = if autostart { al.enable() } else { al.disable() };
        if let Err(e) = r {
            msg = format!("autostart: {e}");
        }
    }
    run_ui(|u| {
        if old.font_family != next.font_family || old.font_size != next.font_size {
            u.mono = None;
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
        cv.round(b, 3.0, C::rgb(ACCENT));
        cv.line(b.x + 3.0, b.y + 6.5, b.x + 5.5, b.y + 9.0, C::rgb(BG), 1.6, true);
        cv.line(b.x + 5.5, b.y + 9.0, b.x + 10.0, b.y + 4.0, C::rgb(BG), 1.6, true);
    } else {
        cv.round(b, 3.0, C::rgb(BAR));
        cv.stroke_round(b, 3.0, C::rgb(MUTED), 1.0);
    }
    let tw = gfx::measure(label, &ui13);
    cv.text(label, &ui13, R::new(x + 21.0, y, tw + 4.0, 20.0), C::rgb(TEXT));
    R::new(x, y, 21.0 + tw, 20.0)
}

/// kind: 0 primary (green), 1 secondary, 2 disabled.
fn button(cv: &Canvas, x: f32, y: f32, label: &str, kind: u8, hover: bool) -> R {
    let w = gfx::measure(label, &gfx::ui(13.0)).ceil() + 28.0;
    let r = R::new(x, y, w, 30.0);
    let (fill, border, text) = match kind {
        0 => (if hover { 0x2ea043 } else { 0x238636 }, 0x2ea043, 0xffffff),
        1 => (if hover { BORDER } else { SURFACE2 }, BORDER, TEXT),
        _ => (SURFACE, BORDER, MUTED),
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
        0..=15 => ANSI[i as usize],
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
    let (fg, bg) = if cell.inverse() { (bg.unwrap_or(BG), Some(fg.unwrap_or(TEXT))) } else { (fg.unwrap_or(TEXT), bg) };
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

fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "pwsh" | "powershell" => "❯",
        "cmd" => "›",
        "git" => "⎇",
        "wsl" => "🐧",
        "msys2" => "M",
        "custom" => "★",
        "settings" => "⚙",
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
            self.mono = Mono::new(&s.font_family, s.font_size.clamp(6, 72) as f32, self.scale())
                .or_else(|| Mono::new("Consolas", 13.0, self.scale()));
        }
        self.mono.as_ref().expect("no usable monospace font")
    }

    /// Terminal content rectangle for the current window size.
    fn compute_term_area(&mut self) {
        let (w, h) = self.size;
        let x = self.snap(1.0 + 8.0);
        let y = self.snap(1.0 + BAR_H + 6.0);
        self.term_area = R::new(x, y, (w - 1.0 - x).max(0.0), (h - 1.0 - 4.0 - y).max(0.0));
    }

    fn grid_size(&mut self) -> (u16, u16) {
        if self.term_area.w <= 0.0 {
            let s = store().get();
            self.size = (s.panel_width as f32, s.panel_height as f32);
            self.compute_term_area();
        }
        let area = self.term_area;
        let m = self.mono();
        let cols = ((area.w - SCROLLBAR_W) / m.cell_w).floor().max(10.0) as u16;
        let rows = (area.h / m.cell_h).floor().max(2.0) as u16;
        (rows, cols)
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(msg.into());
        self.acts.push(Act::Timer(TIMER_TOAST, 3000));
    }

    fn new_terminal(&mut self, profile_id: Option<String>) {
        let s = store().get();
        let Some(p) = profiles::find(&s, profile_id.as_deref()) else {
            self.toast("No shell profiles found");
            return;
        };
        let (rows, cols) = self.grid_size();
        match sessions().create(&p, rows, cols, s.scrollback.min(100_000)) {
            Ok(sess) => {
                self.tabs.push(Tab::Term(TermTab::new(sess)));
                self.activate(self.tabs.len() - 1);
            }
            Err(e) => self.toast(e),
        }
    }

    /// Open a new tab with the same shell (and name/colour) right after tab `i`.
    fn duplicate_tab(&mut self, i: usize) {
        let Some(Tab::Term(src)) = self.tabs.get(i) else { return };
        let (pid, name, color) = (src.s.profile_id.clone(), src.name.clone(), src.color);
        let s = store().get();
        let Some(p) = profiles::find(&s, Some(&pid)) else {
            self.toast("No shell profiles found");
            return;
        };
        let (rows, cols) = self.grid_size();
        match sessions().create(&p, rows, cols, s.scrollback.min(100_000)) {
            Ok(sess) => {
                let mut t = TermTab::new(sess);
                t.name = name;
                t.color = color;
                self.tabs.insert(i + 1, Tab::Term(t));
                self.activate(i + 1);
            }
            Err(e) => self.toast(e),
        }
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

    fn activate(&mut self, i: usize) {
        if i < self.tabs.len() {
            self.active = i;
            self.selecting = false;
            self.blink_on = true;
            self.resize_active();
        }
    }

    fn resize_active(&mut self) {
        let (rows, cols) = self.grid_size();
        if let Some(Tab::Term(t)) = self.tabs.get(self.active) {
            t.s.resize(rows, cols);
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        self.ctx = None;
        self.rename = None;
        if let Tab::Term(t) = &self.tabs[i] {
            sessions().close(t.s.id);
        }
        self.tabs.remove(i);
        if !self.tabs.is_empty() {
            let next = if i < self.active || self.active >= self.tabs.len() { self.active.saturating_sub(1) } else { self.active };
            self.activate(next.min(self.tabs.len() - 1));
        } else {
            self.active = 0;
        }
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
            Some(Tab::Term(t)) => {
                let text = text.replace("\r\n", "\r").replace('\n', "\r");
                let bracketed = t.s.term.lock().parser.screen().bracketed_paste();
                let data = if bracketed { format!("\x1b[200~{text}\x1b[201~") } else { text };
                self.send(data.as_bytes());
            }
            None => {}
        }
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

    fn menu_entries(&mut self) -> Vec<(String, &'static str, Option<&'static str>, Option<String>, Option<String>)> {
        let default = store().get().default_profile;
        let q = self.menu.as_ref().map(|m| m.query.value.trim().to_lowercase()).unwrap_or_default();
        let mut v: Vec<_> = self
            .profiles()
            .iter()
            .map(|p| {
                let hint = (Some(&p.id) == default.as_ref()).then_some("default");
                (p.name.clone(), kind_icon(&p.kind), hint, Some(p.id.clone()), p.icon.clone())
            })
            .collect();
        v.push(("Settings".into(), kind_icon("settings"), None, None, None));
        if !q.is_empty() {
            v.retain(|e| e.0.to_lowercase().contains(&q));
        }
        v
    }

    fn run_menu(&mut self, i: usize) {
        let entries = self.menu_entries();
        self.menu = None;
        if let Some(e) = entries.into_iter().nth(i) {
            match e.3 {
                Some(id) => self.new_terminal(Some(id)),
                None => self.open_settings(),
            }
        }
    }

    fn toggle_menu(&mut self) {
        if self.menu.is_some() {
            self.menu = None;
        } else {
            self.menu = Some(Menu { query: Field::default(), sel: 0 });
        }
    }

    fn save_form(&mut self) {
        let Some(Tab::Settings(f)) = self.tabs.get(self.active) else { return };
        let mut s = store().get();
        let num = |i: usize| f.fields[i].value.trim().parse::<u64>().ok();
        s.default_profile = f.profile.clone();
        let family = f.fields[0].value.trim();
        if !family.is_empty() {
            s.font_family = family.to_string();
        }
        s.font_size = num(1).unwrap_or(13).clamp(8, 32) as u16;
        s.hotkey = f.fields[2].value.trim().to_string();
        s.grace_seconds = num(3).unwrap_or(s.grace_seconds).min(86400);
        s.scrollback = num(4).unwrap_or(s.scrollback as u64).min(100_000) as usize;
        s.bubble_visible = f.bubble;
        s.auto_check_updates = f.auto_update;
        let autostart = f.autostart;
        self.acts.push(Act::Save(s, autostart));
    }

    // ---- painting ----------------------------------------------------------------

    fn paint(&mut self, h: HWND) {
        DIRTY.store(false, Ordering::SeqCst);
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
        cv.begin(C::rgb(BG));
        self.paint_bar(&cv);
        match self.tabs.get(self.active).map(|t| matches!(t, Tab::Term(_))) {
            Some(true) => self.paint_term(&cv),
            Some(false) => self.paint_settings(&cv),
            None => {
                let r = R::new(1.0, 1.0 + BAR_H, size.0 - 2.0, size.1 - 2.0 - BAR_H);
                cv.text(
                    "No tabs open. Press + or Ctrl+Shift+T to start a terminal.",
                    &gfx::format("Segoe UI", 13.0, false, Align::Center),
                    r,
                    C::rgb(MUTED),
                );
            }
        }
        self.paint_menu(&cv);
        self.paint_ctx(&cv);
        self.paint_toast(&cv);
        // #app border
        cv.stroke_round(R::new(0.0, 0.0, size.0, size.1), 0.0, C::rgb(BORDER), 1.0);
        if cv.end() {
            self.canvas = Some(cv);
        } // else: target lost; recreated on the next paint
    }

    fn paint_bar(&mut self, cv: &Canvas) {
        let (w, _) = self.size;
        cv.fill(R::new(1.0, 1.0, w - 2.0, BAR_H), C::rgb(BAR));
        cv.fill(R::new(1.0, BAR_H, w - 2.0, 1.0), C::rgb(BORDER));
        let ui13 = gfx::ui(13.0);
        let icon_fmt = gfx::format("Segoe UI Symbol", 12.0, false, Align::Center);
        let close_fmt = gfx::format("Segoe UI", 15.0, false, Align::Center);
        let y = cv.snap(1.0 + (BAR_H - 1.0 - 28.0) / 2.0);
        let mut x = 1.0 + 6.0;
        // Space for the tabs: everything minus the three buttons and gaps.
        let avail = (w - 2.0 - 12.0 - 28.0 * 3.0 - 4.0 * 3.0).max(60.0);
        let titles: Vec<(String, &str, bool, Option<String>)> = self
            .tabs
            .iter()
            .map(|t| match t {
                Tab::Term(t) => (t.title(), kind_icon(&t.s.kind), !t.s.alive(), t.s.icon.clone()),
                Tab::Settings(_) => ("Settings".to_string(), kind_icon("settings"), false, None),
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
                cv.round(r, 6.0, C::rgb(SURFACE2));
            } else if hover {
                cv.round(r, 6.0, C::rgb(SURFACE));
            }
            let color = match &self.tabs[i] {
                Tab::Term(t) => t.color,
                _ => None,
            };
            if let Some(c) = color {
                cv.round(r, 6.0, C(c, if active { 0.20 } else if hover { 0.16 } else { 0.10 }));
                cv.round(R::new(r.x + 8.0, r.bottom() - 2.5, r.w - 16.0, 2.0), 1.0, C::rgb(c));
            }
            let fg = if active || hover { TEXT } else { MUTED };
            let ir = R::new(r.x + 9.0, r.y + 6.0, 16.0, 16.0);
            if !exe.as_deref().is_some_and(|p| cv.icon(p, ir)) {
                cv.text(icon, &icon_fmt, R::new(r.x + 10.0, r.y, 14.0, 28.0), C::rgb(ACCENT));
            }
            let tr = R::new(r.x + 30.0, r.y, (close.x - 6.0 - r.x - 30.0).max(0.0), 28.0);
            if let Some((_, v, caret)) = renaming.as_ref().filter(|(ri, ..)| *ri == i) {
                let fr = R::new(tr.x - 4.0, r.y + 4.0, (r.right() - 6.0 - (tr.x - 4.0)).max(0.0), 20.0);
                cv.round(fr, 4.0, C::rgb(BG));
                cv.stroke_round(fr, 4.0, C::rgb(ACCENT), 1.0);
                let text_r = R::new(fr.x + 4.0, r.y, fr.w - 8.0, 28.0);
                cv.clip(fr);
                if let Some((_, f)) = &self.rename {
                    f.paint_sel(cv, &ui13, text_r.x, r.y + 6.0, 16.0);
                }
                cv.text(v, &ui13, text_r, C::rgb(TEXT));
                if self.blink_on {
                    let cx = text_r.x + gfx::caret_x(v, &ui13, *caret);
                    cv.fill(R::new(cv.snap(cx), r.y + 7.0, 1.0, 14.0), C::rgb(TEXT));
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
            if active || hover {
                let ch = self.hover == Hit::TabClose(i);
                if ch {
                    cv.round(close, 4.0, C::rgb(BORDER));
                }
                cv.text("×", &close_fmt, close.inset(0.0, -2.0), C::rgb(if ch { TEXT } else { MUTED }));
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
                cv.round(r, 6.0, C::rgb(SURFACE2));
            }
            ui.hits.push((hit, r));
            r
        };
        let r = btn(cv, self, x, Hit::New);
        let fg = |ui: &Ui, hit: Hit| C::rgb(if ui.hover == hit { TEXT } else { MUTED });
        cv.text("+", &gfx::format("Segoe UI", 18.0, false, Align::Center), r.inset(0.0, -2.0), fg(self, Hit::New));
        let r = btn(cv, self, r.right(), Hit::MenuBtn);
        let (cx, cy) = (r.x + 9.0, r.y + 9.0);
        let c = if self.menu.is_some() { C::rgb(TEXT) } else { fg(self, Hit::MenuBtn) };
        cv.line(cx + 1.5, cy + 3.5, cx + 5.0, cy + 7.0, c, 1.4, true);
        cv.line(cx + 5.0, cy + 7.0, cx + 8.5, cy + 3.5, c, 1.4, true);
        // Hide button at the far right.
        let r = btn(cv, self, w - 1.0 - 6.0 - 28.0, Hit::Hide);
        let (cx, cy) = (r.x + 9.0, r.y + 9.0);
        cv.line(cx + 1.5, cy + 5.0, cx + 8.5, cy + 5.0, fg(self, Hit::Hide), 1.4, true);
    }

    fn paint_term(&mut self, cv: &Canvas) {
        let area = self.term_area;
        let focused = self.focused;
        let blink_on = self.blink_on;
        let hover_term = matches!(self.hover, Hit::Term | Hit::Scrollbar) || self.sb_drag.is_some();
        self.mono();
        let mono = self.mono.take().unwrap();
        let Some(Tab::Term(tab)) = self.tabs.get_mut(self.active) else {
            self.mono = Some(mono);
            return;
        };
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
            // Backgrounds (incl. selection and block cursor), merged into runs.
            let mut run: Option<(u16, u32)> = None;
            for c in 0..=cols {
                let bg = if c == cols {
                    None
                } else {
                    let cell = scr.cell(r, c);
                    let mut bg = cell.and_then(|cell| cell_colors(cell).1);
                    if tab.sel.map(|s| s.contains(line, c)).unwrap_or(false) {
                        bg = Some(SELECTION);
                    }
                    if block_cursor && r == crow && c == ccol {
                        bg = Some(TEXT);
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
                    fg = C::rgb(BG);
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
                        f2 = C::rgb(BG);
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
        if show_cursor && crow < rows && ccol < cols {
            let x = area.x + ccol as f32 * cw;
            let y = area.y + crow as f32 * ch;
            let cc = C::rgb(TEXT);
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
            let th = (track.h * rows as f32 / (rows as f32 + sb_len as f32)).max(20.0);
            let ty = track.y + (track.h - th) * (1.0 - tab.scroll as f32 / sb_len as f32);
            cv.round(R::new(track.x + 1.0, ty, SCROLLBAR_W - 2.0, th), 4.0, C(BORDER, 0.6));
        }
        scr.set_scrollback(0);
        drop(term);
        self.mono = Some(mono);
        self.hits.push((Hit::Term, R::new(area.x - 8.0, area.y - 6.0, area.w + 8.0, area.h + 10.0)));
        if sb_len > 0 {
            self.hits.push((Hit::Scrollbar, track));
        }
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
        cv.text("Settings", &gfx::format("Segoe UI", 16.0, true, Align::Left), R::new(x, y, cw, 22.0), C::rgb(TEXT));
        y += 22.0 + 4.0 + 12.0;

        let input_box = |cv: &Canvas, r: R, focused: bool| {
            cv.round(r, 6.0, C::rgb(BAR));
            cv.stroke_round(r, 6.0, C::rgb(if focused { ACCENT } else { BORDER }), 1.0);
        };
        // Default shell (select)
        cv.text("Default shell", &ui13, R::new(x, y, cw, 18.0), C::rgb(MUTED));
        let r = R::new(x, y + 22.0, cw, 30.0);
        input_box(cv, r, false);
        let name = f
            .profile
            .as_ref()
            .and_then(|id| profiles.iter().find(|p| &p.id == id))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "First detected".into());
        cv.text(&name, &ui13, R::new(r.x + 8.0, r.y, r.w - 30.0, r.h), C::rgb(TEXT));
        let (ax, ay) = (r.right() - 18.0, r.y + 13.0);
        cv.line(ax, ay, ax + 4.0, ay + 4.0, C::rgb(MUTED), 1.4, true);
        cv.line(ax + 4.0, ay + 4.0, ax + 8.0, ay, C::rgb(MUTED), 1.4, true);
        hits.push((Hit::Select, r));
        y += 52.0 + 12.0;

        for (i, fld) in f.fields.iter().enumerate() {
            cv.text(fld.label, &ui13, R::new(x, y, cw, 18.0), C::rgb(MUTED));
            let r = R::new(x, y + 22.0, cw, 30.0);
            let focused = f.focus == Some(i);
            input_box(cv, r, focused);
            let tr = R::new(r.x + 8.0, r.y, r.w - 16.0, r.h);
            cv.clip(tr);
            if focused {
                fld.paint_sel(cv, &ui13, tr.x, r.y + 6.0, 18.0);
            }
            cv.text(&fld.value, &ui13, R::new(tr.x, tr.y, 4000.0, tr.h), C::rgb(TEXT));
            if focused && blink_on {
                let cx = tr.x + gfx::caret_x(&fld.value, &ui13, fld.caret16());
                cv.fill(R::new(cv.snap(cx), r.y + 7.0, 1.0, 16.0), C::rgb(TEXT));
            }
            cv.unclip();
            hits.push((Hit::Field(i), r));
            y += 52.0 + 12.0;
        }

        let checks = [("Show the floating bubble", f.bubble), ("Launch Caret when Windows starts", f.autostart)];
        for (i, (label, on)) in checks.iter().enumerate() {
            hits.push((Hit::Check(i), checkbox(cv, x, y, label, *on)));
            y += 20.0 + 12.0;
        }

        y += 4.0;
        let bw = gfx::measure("Save", &ui13).ceil() + 28.0;
        let save = R::new(x, y, bw, 30.0);
        cv.round(save, 6.0, C::rgb(if hover == Hit::Save { 0x2ea043 } else { 0x238636 }));
        cv.stroke_round(save, 6.0, C::rgb(0x2ea043), 1.0);
        cv.text("Save", &gfx::format("Segoe UI", 13.0, false, Align::Center), save, C::rgb(0xffffff));
        let label = "Open settings.json";
        let ow = gfx::measure(label, &ui13).ceil() + 28.0;
        let open = R::new(save.right() + 8.0, y, ow, 30.0);
        cv.round(open, 6.0, C::rgb(if hover == Hit::OpenJson { BORDER } else { SURFACE2 }));
        cv.stroke_round(open, 6.0, C::rgb(BORDER), 1.0);
        cv.text(label, &gfx::format("Segoe UI", 13.0, false, Align::Center), open, C::rgb(TEXT));
        cv.text(&f.status, &ui13, R::new(open.right() + 8.0, y, (cw - open.right() - 8.0 + x).max(0.0), 30.0), C::rgb(MUTED));
        hits.push((Hit::Save, save));
        hits.push((Hit::OpenJson, open));
        y += 30.0 + 12.0;

        // ---- updates
        y += 8.0;
        cv.fill(R::new(x, y, cw, 1.0), C::rgb(BORDER));
        y += 1.0 + 16.0;
        let mut redraw = false;
        if f.jump_updates {
            f.jump_updates = false;
            f.scroll = (y - top - 8.0).max(0.0);
            redraw = true;
        }
        cv.text("Updates", &gfx::format("Segoe UI", 14.0, true, Align::Left), R::new(x, y, cw, 20.0), C::rgb(TEXT));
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
            cv.text_layout(&l, x, y, C::rgb(if matches!(status, Status::Error(_)) { 0xf85149 } else { MUTED }));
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
                cv.round(bar, 3.0, C::rgb(SURFACE2));
                cv.round(R::new(bar.x, bar.y, (bar.w * frac).max(6.0), bar.h), 3.0, C::rgb(ACCENT));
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
        hits.push((Hit::Check(2), checkbox(cv, x, y, "Check for updates automatically", f.auto_update)));
        y += 20.0 + 12.0;
        if let (Status::Available | Status::Downloading(..) | Status::Installing, Some(i)) = (&status, &info) {
            let head = match &i.date {
                Some(d) => format!("What's new in v{}  ·  {d}", i.version),
                None => format!("What's new in v{}", i.version),
            };
            cv.text(&head, &gfx::format("Segoe UI", 13.0, true, Align::Left), R::new(x, y, cw, 20.0), C::rgb(TEXT));
            y += 20.0 + 8.0;
            if let Some((l, hh)) = gfx::wrapped_layout(&i.notes, 12.5, cw - 24.0) {
                let bx = R::new(x, y, cw, hh + 20.0);
                cv.round(bx, 6.0, C::rgb(SURFACE));
                cv.stroke_round(bx, 6.0, C::rgb(BORDER), 1.0);
                cv.text_layout(&l, x + 12.0, y + 10.0, C::rgb(TEXT));
                y += bx.h + 12.0;
            }
        }
        y += 8.0;

        let hint = "Custom shells (customProfiles) and extra MSYS2 locations (msys2Roots) are edited in settings.json and picked up after restarting Caret.";
        if let Some((l, hh)) = gfx::wrapped_layout(hint, 12.0, cw) {
            cv.text_layout(&l, x, y, C::rgb(MUTED));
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
        let (is_term, cur_color) = match tab {
            Tab::Term(t) => (true, t.color),
            _ => (false, None),
        };
        let (w, h) = self.size;
        const ITEM: f32 = 30.0;
        const SW: f32 = 22.0; // swatch cell
        let mw = 8.0 * 2.0 + SW * TAB_COLORS.len() as f32;
        let mh = if is_term { 6.0 + ITEM * 2.0 + 9.0 + 18.0 + SW + 9.0 + ITEM + 6.0 } else { 6.0 + ITEM + 6.0 };
        let x = cv.snap(ctx.x.min(w - mw - 4.0).max(4.0));
        let y = cv.snap(ctx.y.min(h - mh - 4.0).max(4.0));
        let r = R::new(x, y, mw, mh);
        for i in 0..6 {
            let s = 3.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 3.0, r.y + 8.0 - s + 3.0, r.w + 2.0 * s - 6.0, r.h + 2.0 * s - 6.0), 8.0 + s, C(0, 0.07));
        }
        cv.round(r, 8.0, C::rgb(SURFACE));
        cv.stroke_round(r, 8.0, C::rgb(BORDER), 1.0);
        let ui13 = gfx::ui(13.0);
        let hint_fmt = gfx::format("Segoe UI", 11.0, false, Align::Right);
        let mut hits = vec![(Hit::CtxBox, r)];
        let hover = self.hover;
        let mut cy = r.y + 6.0;
        let item = |cv: &Canvas, hits: &mut Vec<(Hit, R)>, cy: &mut f32, id: u8, label: &str, hint: &str| {
            let ir = R::new(r.x + 6.0, *cy, r.w - 12.0, ITEM);
            if hover == Hit::CtxItem(id) {
                cv.round(ir, 5.0, C::rgb(SURFACE2));
            }
            cv.text(label, &ui13, R::new(ir.x + 10.0, ir.y, ir.w - 20.0, ITEM), C::rgb(TEXT));
            if !hint.is_empty() {
                cv.text(hint, &hint_fmt, R::new(ir.x, ir.y, ir.w - 10.0, ITEM), C::rgb(MUTED));
            }
            hits.push((Hit::CtxItem(id), ir));
            *cy += ITEM;
        };
        if is_term {
            item(cv, &mut hits, &mut cy, CTX_RENAME, "Rename", "");
            item(cv, &mut hits, &mut cy, CTX_DUPLICATE, "Duplicate", "");
            cv.fill(R::new(r.x + 10.0, cy + 4.0, r.w - 20.0, 1.0), C::rgb(BORDER));
            cy += 9.0;
            cv.text("Color", &gfx::ui(11.0), R::new(r.x + 16.0, cy, r.w - 32.0, 18.0), C::rgb(MUTED));
            cy += 18.0;
            for (i, c) in TAB_COLORS.iter().enumerate() {
                let cell = R::new(r.x + 8.0 + i as f32 * SW, cy, SW, SW);
                let dot = R::new(cell.x + 4.0, cell.y + 4.0, SW - 8.0, SW - 8.0);
                let selected = *c == cur_color;
                if selected || hover == Hit::CtxColor(i) {
                    cv.stroke_round(cell.inset(1.0, 1.0), (SW - 2.0) / 2.0, C::rgb(if selected { TEXT } else { MUTED }), 1.5);
                }
                match c {
                    Some(c) => cv.round(dot, dot.w / 2.0, C::rgb(*c)),
                    None => {
                        // "No colour": an outlined dot with a slash.
                        cv.stroke_round(dot, dot.w / 2.0, C::rgb(MUTED), 1.2);
                        cv.line(dot.x + 3.0, dot.bottom() - 3.0, dot.right() - 3.0, dot.y + 3.0, C::rgb(MUTED), 1.2, true);
                    }
                }
                hits.push((Hit::CtxColor(i), cell));
            }
            cy += SW + 4.0;
            cv.fill(R::new(r.x + 10.0, cy, r.w - 20.0, 1.0), C::rgb(BORDER));
            cy += 5.0;
        }
        item(cv, &mut hits, &mut cy, CTX_CLOSE, "Close tab", "Ctrl+Shift+W");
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
        let mw = 320.0f32.min(w - 24.0);
        let sep = !has_query && entries.len() > n_profiles && n_profiles > 0;
        let items_h = if entries.is_empty() { 38.0 } else { entries.len() as f32 * 32.0 + if sep { 13.0 } else { 0.0 } };
        let mh = (8.0 + 34.0 + 6.0 + items_h + 8.0).min(h - 56.0);
        let r = R::new(cv.snap((w - mw) / 2.0), 40.0, mw, mh);
        // soft shadow (0 12px 32px #000a)
        for i in 0..8 {
            let s = 4.0 * (i + 1) as f32;
            cv.round(R::new(r.x - s + 4.0, r.y + 12.0 - s + 4.0, r.w + 2.0 * s - 8.0, r.h + 2.0 * s - 8.0), 10.0 + s, C(0, 0.07));
        }
        cv.round(r, 10.0, C::rgb(SURFACE));
        cv.stroke_round(r, 10.0, C::rgb(BORDER), 1.0);
        let ui13 = gfx::ui(13.0);
        let sr = R::new(r.x + 8.0, r.y + 8.0, r.w - 16.0, 34.0);
        cv.round(sr, 6.0, C::rgb(BG));
        cv.stroke_round(sr, 6.0, C::rgb(ACCENT), 1.0);
        let tr = R::new(sr.x + 10.0, sr.y, sr.w - 20.0, sr.h);
        if menu.query.value.is_empty() {
            cv.text("Search shells…", &ui13, tr, C::rgb(MUTED));
        } else {
            menu.query.paint_sel(cv, &ui13, tr.x, sr.y + 8.0, 18.0);
            cv.text(&menu.query.value, &ui13, tr, C::rgb(TEXT));
        }
        if blink_on {
            let cx = tr.x + gfx::caret_x(&menu.query.value, &ui13, menu.query.caret16());
            cv.fill(R::new(cv.snap(cx), sr.y + 9.0, 1.0, 16.0), C::rgb(TEXT));
        }
        let mut hits = vec![(Hit::MenuBox, r), (Hit::MenuQuery, sr)];
        let mut y = sr.bottom() + 6.0;
        cv.clip(R::new(r.x, y, r.w, r.bottom() - 8.0 - y));
        if entries.is_empty() {
            cv.text("No matches", &ui13, R::new(r.x + 18.0, y, r.w - 36.0, 38.0), C::rgb(MUTED));
        }
        let icon_fmt = gfx::format("Segoe UI Symbol", 13.0, false, Align::Center);
        for (i, (label, icon, hint, _, exe)) in entries.iter().enumerate() {
            if sep && i == n_profiles {
                cv.fill(R::new(r.x + 12.0, y + 6.0, r.w - 24.0, 1.0), C::rgb(BORDER));
                y += 13.0;
            }
            let ir = R::new(r.x + 8.0, y, r.w - 16.0, 32.0);
            if i == menu.sel || hover == Hit::MenuItem(i) {
                cv.round(ir, 6.0, C::rgb(SURFACE2));
            }
            let er = R::new(ir.x + 10.0, ir.y + 8.0, 16.0, 16.0);
            if !exe.as_deref().is_some_and(|p| cv.icon(p, er)) {
                cv.text(icon, &icon_fmt, R::new(ir.x + 10.0, ir.y, 16.0, 32.0), C::rgb(ACCENT));
            }
            cv.text(label, &ui13, R::new(ir.x + 36.0, ir.y, ir.w - 90.0, 32.0), C::rgb(TEXT));
            if let Some(hint) = hint {
                cv.text(hint, &gfx::format("Segoe UI", 11.0, false, Align::Right), R::new(ir.x, ir.y, ir.w - 10.0, 32.0), C::rgb(MUTED));
            }
            hits.push((Hit::MenuItem(i), ir));
            y += 32.0;
        }
        cv.unclip();
        self.hits.extend(hits);
    }

    fn paint_toast(&self, cv: &Canvas) {
        let Some(msg) = &self.toast else { return };
        let (w, h) = self.size;
        let ui13 = gfx::ui(13.0);
        let tw = gfx::measure(msg, &ui13).min(w * 0.8 - 28.0);
        let r = R::new(cv.snap((w - tw - 28.0) / 2.0), h - 14.0 - 36.0, tw + 28.0, 36.0);
        cv.round(r, 8.0, C::rgb(SURFACE2));
        cv.stroke_round(r, 8.0, C::rgb(BORDER), 1.0);
        cv.text(msg, &ui13, R::new(r.x + 14.0, r.y, tw, r.h), C::rgb(TEXT));
    }

    // ---- input ---------------------------------------------------------------------

    fn hit_at(&self, x: f32, y: f32) -> Hit {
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
            .find(|(h, r)| !matches!(h, Hit::MenuItem(_) | Hit::MenuBox | Hit::MenuQuery | Hit::CtxBox | Hit::CtxItem(_) | Hit::CtxColor(_)) && r.contains(x, y))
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
            FieldTarget::Rename => self.rename.as_mut().map(|(_, f)| f),
            FieldTarget::Query => self.menu.as_mut().map(|m| &mut m.query),
        }
    }

    /// Left edge of a field's text, from the last paint.
    fn field_origin(&self, t: FieldTarget) -> f32 {
        let (hit, pad) = match t {
            FieldTarget::Settings(i) => (Hit::Field(i), 8.0),
            FieldTarget::Rename => (Hit::Rename, 4.0),
            FieldTarget::Query => (Hit::MenuQuery, 10.0),
        };
        self.hits.iter().find(|(h, _)| *h == hit).map(|(_, r)| r.x + pad).unwrap_or(0.0)
    }

    /// Click in a text field: place the caret (Shift extends), double-click selects a word,
    /// and dragging selects.
    fn field_click(&mut self, t: FieldTarget, x: f32, y: f32) {
        let ui13 = gfx::ui(13.0);
        let ox = self.field_origin(t);
        let now = Instant::now();
        let (t0, lx, ly) = self.last_click;
        let dbl = now.duration_since(t0).as_millis() < unsafe { GetDoubleClickTime() } as u128
            && (x - lx).abs() < 4.0
            && (y - ly).abs() < 4.0;
        self.last_click = (now, x, y);
        self.blink_on = true;
        let shift = Mods::now().shift;
        let Some(f) = self.field_mut(t) else { return };
        let idx = gfx::hit_index(&f.value, &ui13, x - ox);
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

    fn on_mouse_down(&mut self, button: u8, x: f32, y: f32) {
        let hit = self.hit_at(x, y);
        if self.ctx.is_some() && !matches!(hit, Hit::CtxBox | Hit::CtxItem(_) | Hit::CtxColor(_)) {
            self.ctx = None;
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
        if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
            if !matches!(hit, Hit::Field(_)) {
                f.focus = None;
            }
        }
        let mods = Mods::now();
        match (button, hit) {
            (0, Hit::Tab(i)) => {
                self.activate(i);
                let left = self.hits.iter().find(|(h, _)| *h == Hit::Tab(i)).map(|(_, r)| r.x).unwrap_or(x);
                self.tab_drag = Some(TabDrag { idx: i, start_x: x, grab: x - left, moved: false });
                self.acts.push(Act::Capture(true));
            }
            (1, Hit::Tab(i)) => self.close_tab(i),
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
                    if let Some(url) = self.url_at(row, col) {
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
                    }
                    return;
                }
                if let Some(t) = self.term() {
                    t.sel = if mods.shift { t.sel.map(|s| Sel { a: s.a, b: p }) } else { Some(Sel { a: p, b: p }) };
                }
                self.selecting = true;
                self.acts.push(Act::Capture(true));
            }
            (0, Hit::Field(i)) => {
                if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                    if f.focus != Some(i) {
                        if let Some(old) = f.focus.and_then(|o| f.fields.get_mut(o)) {
                            old.anchor = None;
                        }
                    }
                    f.focus = Some(i);
                }
                self.field_click(FieldTarget::Settings(i), x, y);
            }
            (0, Hit::MenuQuery) => self.field_click(FieldTarget::Query, x, y),
            _ => {}
        }
    }

    fn on_mouse_up(&mut self, button: u8, x: f32, y: f32) {
        if button == 0 && self.field_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            return;
        }
        if button == 0 && self.tab_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            return;
        }
        let hit = self.hit_at(x, y);
        if self.sb_drag.take().is_some() {
            self.acts.push(Act::Capture(false));
            return;
        }
        if self.selecting && button == 0 {
            self.selecting = false;
            if let Some(t) = self.term() {
                if t.sel.map(|s| s.is_empty()).unwrap_or(false) {
                    t.sel = None;
                }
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
                        _ => self.close_tab(ctx.tab),
                    }
                }
                (0, Hit::CtxColor(c)) => {
                    self.ctx = None;
                    if let Some(Tab::Term(t)) = self.tabs.get_mut(ctx.tab) {
                        t.color = TAB_COLORS[c];
                    }
                }
                _ => {}
            }
            return;
        }
        match (button, hit) {
            (2, Hit::Tab(i)) | (2, Hit::TabClose(i)) => {
                self.menu = None;
                self.ctx = Some(Ctx { tab: i, x, y });
            }
            (0, Hit::TabClose(i)) => self.close_tab(i),
            (0, Hit::New) => self.new_terminal(None),
            (0, Hit::MenuBtn) => self.toggle_menu(),
            (0, Hit::Hide) => self.acts.push(Act::Hide),
            (0, Hit::MenuItem(i)) => self.run_menu(i),
            (0, Hit::Select) => {
                let r = self.hits.iter().find(|(h, _)| *h == Hit::Select).map(|(_, r)| *r).unwrap_or_default();
                if let Some(h) = self.hwnd {
                    let s = self.scale();
                    let mut pt = POINT { x: (r.x * s) as i32, y: (r.bottom() * s) as i32 + 2 };
                    unsafe {
                        let _ = ClientToScreen(h, &mut pt);
                    }
                    self.acts.push(Act::ShellPicker(pt.x, pt.y));
                }
            }
            (0, Hit::Check(i)) => {
                if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
                    match i {
                        0 => f.bubble = !f.bubble,
                        1 => f.autostart = !f.autostart,
                        _ => f.auto_update = !f.auto_update,
                    }
                }
            }
            (0, Hit::Save) => self.save_form(),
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
        if self.sb_drag.is_some() {
            self.scroll_to_y(y);
            return true;
        }
        if let Some(t) = self.field_drag {
            let ui13 = gfx::ui(13.0);
            let ox = self.field_origin(t);
            if let Some(f) = self.field_mut(t) {
                let idx = gfx::hit_index(&f.value, &ui13, x - ox);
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
        if self.menu.is_some() || self.ctx.is_some() {
            return;
        }
        let is_term = matches!(self.tabs.get(self.active), Some(Tab::Term(_)));
        if let Some(Tab::Settings(f)) = self.tabs.get_mut(self.active) {
            f.scroll -= notches * 48.0;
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
        if self.ctx.is_some() {
            if vk == VK_ESCAPE {
                self.ctx = None;
                return true;
            }
            self.ctx = None;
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
        if m.ctrl && m.shift && !m.alt && letter(b'T') {
            self.new_terminal(None);
            return true;
        }
        if m.ctrl && m.shift && !m.alt && letter(b'W') {
            self.close_tab(self.active);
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
        if let Some(menu) = &mut self.menu {
            match vk {
                VK_ESCAPE => self.menu = None,
                VK_DOWN => menu.sel += 1,
                VK_UP => menu.sel = menu.sel.saturating_sub(1),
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
            None => 0,
        };
        if kind == 2 && vk == VK_RETURN {
            self.save_form();
            return true;
        }
        match self.tabs.get_mut(self.active) {
            Some(Tab::Settings(f)) => {
                if vk == VK_TAB {
                    let n = f.fields.len();
                    f.focus = Some(match (f.focus, m.shift) {
                        (None, false) => 0,
                        (None, true) => n - 1,
                        (Some(i), false) => (i + 1) % n,
                        (Some(i), true) => (i + n - 1) % n,
                    });
                    for fld in f.fields.iter_mut() {
                        fld.anchor = None;
                    }
                    if let Some(i) = f.focus {
                        f.fields[i].select_all();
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
                    self.close_tab(self.active);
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
            Some(Tab::Term(t)) => {
                if !t.s.alive() {
                    self.close_tab(self.active);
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
                        Hit::Field(_) | Hit::Rename => IDC_IBEAM,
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
            WM_SIZE => {
                repaint(h);
                Some(LRESULT(0))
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
                self.on_mouse_down(b, x, y);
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
        WM_NCLBUTTONDBLCLK if wp.0 == HTCAPTION as usize => return LRESULT(0), // no maximize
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

