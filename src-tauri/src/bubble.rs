//! The floating bubble: a native Win32 layered window (no webview), painted in code
//! with per-pixel alpha. Runs on the main thread inside Tauri's own message loop, like the panel.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static HWND_BUBBLE: AtomicIsize = AtomicIsize::new(0);
static APP: OnceLock<AppHandle> = OnceLock::new();
static BADGE: AtomicBool = AtomicBool::new(false);
/// Terminal activity while the panel is hidden: 0 none, 1 output, 2 bell.
static ATTENTION: AtomicU8 = AtomicU8::new(0);
/// The user wants the bubble shown (setting / tray / menu).
static USER_VISIBLE: AtomicBool = AtomicBool::new(false);
/// Hidden because a fullscreen app is in front on the bubble's monitor.
static SUPPRESSED: AtomicBool = AtomicBool::new(false);
static APPBAR: AtomicBool = AtomicBool::new(false);

const WM_APP_ACTIVE: u32 = WM_APP + 1;
const WM_APP_VISIBLE: u32 = WM_APP + 2;
const WM_APP_REDRAW: u32 = WM_APP + 3;
/// Appbar notifications from the shell (ABN_FULLSCREENAPP).
const WM_APP_APPBAR: u32 = WM_APP + 4;
const DRAG_THRESHOLD: i32 = 4;
const WM_MOUSELEAVE: u32 = 0x02A3;

const MENU_NEW: usize = 1;
const MENU_SETTINGS: usize = 2;
const MENU_HIDE: usize = 3;
const MENU_QUIT: usize = 4;
const MENU_UPDATES: usize = 5;
const MENU_SCRIPTS: usize = 6;
/// Saved scripts are numbered from here in the menu.
const MENU_SCRIPT_BASE: usize = 1000;

#[derive(Default)]
struct BubbleState {
    logical_size: u32,
    px: i32,
    hover: bool,
    pressed: bool,
    dragging: bool,
    active: bool,
    down_cursor: POINT,
    down_window: POINT,
}

thread_local! {
    static STATE: RefCell<BubbleState> = RefCell::new(BubbleState::default());
}

fn hwnd() -> Option<HWND> {
    let v = HWND_BUBBLE.load(Ordering::Relaxed);
    (v != 0).then(|| HWND(v as *mut _))
}

/// Create the bubble. Must be called on the main (UI) thread, e.g. from `setup`.
pub fn create(app: &AppHandle, logical_size: u32, pos: Option<(i32, i32)>, visible: bool) -> windows::core::Result<()> {
    let _ = APP.set(app.clone());
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("CaretBubble");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_HAND)?,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Caret"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinstance),
            None,
        )?;
        HWND_BUBBLE.store(hwnd.0 as isize, Ordering::Relaxed);

        let dpi = GetDpiForWindow(hwnd).max(96);
        let px = (logical_size * dpi / 96) as i32;
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.logical_size = logical_size;
            s.px = px;
        });

        let (x, y) = match pos {
            Some((x, y)) => clamp_to_work_area(hwnd, x, y, px),
            None => default_position(px, dpi),
        };
        SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, px, px, SWP_NOACTIVATE)?;
        render(hwnd);
        USER_VISIBLE.store(visible, Ordering::SeqCst);
        if visible {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }

        // Fullscreen detection without polling: the shell tells appbars when a fullscreen
        // app opens/closes, and a WinEvent hook reports foreground changes.
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            uCallbackMessage: WM_APP_APPBAR,
            ..Default::default()
        };
        APPBAR.store(windows::Win32::UI::Shell::SHAppBarMessage(ABM_NEW, &mut abd) != 0, Ordering::SeqCst);
        let _ = windows::Win32::UI::Accessibility::SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
    }
    check_fullscreen(); // a fullscreen app may already be in front
    Ok(())
}

use windows::Win32::UI::Shell::{APPBARDATA, ABM_NEW, ABM_REMOVE, ABN_FULLSCREENAPP};

/// Unregister the appbar (call before exiting).
pub fn shutdown() {
    if let Some(h) = hwnd() {
        if APPBAR.swap(false, Ordering::SeqCst) {
            let mut abd = APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: h, ..Default::default() };
            unsafe {
                windows::Win32::UI::Shell::SHAppBarMessage(ABM_REMOVE, &mut abd);
            }
        }
    }
}

unsafe extern "system" fn on_foreground(
    _: windows::Win32::UI::Accessibility::HWINEVENTHOOK,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    check_fullscreen();
}

/// Is `w` a fullscreen window (covers its whole monitor) on monitor `mon`?
fn fullscreen_on(w: HWND, mon: HMONITOR) -> bool {
    unsafe {
        if w.0.is_null() || !IsWindowVisible(w).as_bool() || IsIconic(w).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, Some(&mut pid));
        if pid == std::process::id() {
            return false;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(w, &mut cls) as usize;
        let cls = String::from_utf16_lossy(&cls[..n]);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false; // the desktop also covers the monitor
        }
        // A maximized window with a title bar is not fullscreen (it covers the whole
        // monitor when the taskbar auto-hides).
        let style = GetWindowLongW(w, GWL_STYLE) as u32;
        if IsZoomed(w).as_bool() && style & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        if MonitorFromWindow(w, MONITOR_DEFAULTTONULL) != mon {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut r = RECT::default();
        if !GetMonitorInfoW(mon, &mut mi).as_bool() || GetWindowRect(w, &mut r).is_err() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// Re-evaluate whether a fullscreen app hides the bubble.
fn check_fullscreen() {
    let Some(h) = hwnd() else { return };
    let enabled = APP.get().map(|a| a.state::<crate::config::Store>().get().hide_bubble_fullscreen).unwrap_or(false);
    let full = enabled && unsafe { fullscreen_on(GetForegroundWindow(), MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST)) };
    if SUPPRESSED.swap(full, Ordering::SeqCst) != full {
        apply_visibility(h);
    }
}

fn apply_visibility(h: HWND) {
    let show = USER_VISIBLE.load(Ordering::SeqCst) && !SUPPRESSED.load(Ordering::SeqCst);
    unsafe {
        let _ = ShowWindow(h, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
        if show {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE);
        }
    }
}

/// Thread-safe: re-check fullscreen state (e.g. after the setting changed).
pub fn recheck_fullscreen() {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_APPBAR, WPARAM(ABN_FULLSCREENAPP as usize), LPARAM(0));
        }
    }
}

/// Thread-safe: highlight the bubble while the panel is open.
pub fn set_active(active: bool) {
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_ACTIVE, WPARAM(active as usize), LPARAM(0));
        }
    }
}

/// Thread-safe: show or hide the bubble.
/// Show a small dot on the bubble (an update is available).
pub fn set_badge(on: bool) {
    if BADGE.swap(on, Ordering::SeqCst) != on {
        if let Some(h) = hwnd() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_APP_REDRAW, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Thread-safe: show an activity dot (1 = output, 2 = bell, 0 = clear). Never downgrades
/// a bell to plain output.
pub fn set_attention(level: u8) {
    let cur = ATTENTION.load(Ordering::SeqCst);
    let next = if level == 0 { 0 } else { level.max(cur) };
    if cur != next {
        ATTENTION.store(next, Ordering::SeqCst);
        if let Some(h) = hwnd() {
            unsafe {
                let _ = PostMessageW(Some(h), WM_APP_REDRAW, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn set_visible(visible: bool) {
    USER_VISIBLE.store(visible, Ordering::SeqCst);
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_VISIBLE, WPARAM(visible as usize), LPARAM(0));
        }
    }
}

/// Whether the user wants the bubble shown (it may be hidden by a fullscreen app).
pub fn is_visible() -> bool {
    USER_VISIBLE.load(Ordering::SeqCst)
}

/// Bubble rect, its monitor's work area, and DPI (physical pixels).
pub fn anchor() -> Option<(RECT, RECT, u32)> {
    let h = hwnd()?;
    unsafe {
        let mut r = RECT::default();
        GetWindowRect(h, &mut r).ok()?;
        let work = work_area_for(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST));
        Some((r, work, GetDpiForWindow(h).max(96)))
    }
}

fn work_area_for(mon: HMONITOR) -> RECT {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        let _ = GetMonitorInfoW(mon, &mut mi);
    }
    mi.rcWork
}

fn default_position(px: i32, dpi: u32) -> (i32, i32) {
    let work = work_area_for(unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) });
    let margin = (20 * dpi / 96) as i32;
    (work.right - px - margin, work.bottom - px - margin)
}

fn clamp_to_work_area(h: HWND, x: i32, y: i32, px: i32) -> (i32, i32) {
    let mon = unsafe { MonitorFromPoint(POINT { x: x + px / 2, y: y + px / 2 }, MONITOR_DEFAULTTONEAREST) };
    let _ = h;
    let w = work_area_for(mon);
    (x.clamp(w.left, (w.right - px).max(w.left)), y.clamp(w.top, (w.bottom - px).max(w.top)))
}

// ---- painting ---------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rgba(f32, f32, f32, f32);

fn over(dst: &mut Rgba, c: (f32, f32, f32), a: f32) {
    // straight-alpha "source over"
    let out_a = a + dst.3 * (1.0 - a);
    if out_a <= 0.0 {
        return;
    }
    let mix = |s: f32, d: f32| (s * a + d * dst.3 * (1.0 - a)) / out_a;
    *dst = Rgba(mix(c.0, dst.0), mix(c.1, dst.1), mix(c.2, dst.2), out_a);
}

fn cov(d: f32) -> f32 {
    (0.5 - d).clamp(0.0, 1.0) // d = signed distance in pixels, negative inside
}

/// Signed distance to a rounded box centred at the origin (half size `h`, corner radius `cr`).
fn rbox(x: f32, y: f32, hx: f32, hy: f32, cr: f32) -> f32 {
    let (qx, qy) = (x.abs() - (hx - cr), y.abs() - (hy - cr));
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - cr
}

/// The Caret logo: a near-black rounded square with a thick white insertion cursor.
fn paint(px: i32, hover: bool, active: bool) -> Vec<u8> {
    let s = px as f32;
    let c = s / 2.0;
    let r = s / 2.0 - s * 0.08; // half size of the square; leaves room for the shadow
    let cr = r * 0.39; // corner radius (matches the logo artwork)
    let mut buf = vec![0u8; (px * px * 4) as usize];
    let body = if hover { (0.09, 0.09, 0.10) } else { (0.024, 0.024, 0.024) };
    let ring = if active { (0.35, 0.65, 1.0) } else { (1.0, 1.0, 1.0) };
    let ring_a = if active { 0.95 } else { 0.10 };
    let fg = (1.0, 1.0, 1.0);
    // Cursor bar, in units of r: x ±0.178, y ±0.521 (from the 1024 px artwork).
    let (bar_hx, bar_hy, bar_cy) = (r * 0.178, r * 0.521, 0.0);
    let badge = BADGE.load(Ordering::SeqCst);
    let attention = ATTENTION.load(Ordering::SeqCst);

    for y in 0..px {
        for x in 0..px {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut p = Rgba(0.0, 0.0, 0.0, 0.0);
            // soft drop shadow
            let ds = rbox(fx - c, fy - c - s * 0.03, r, r, cr);
            let sh = (1.0 - (ds / (s * 0.08)).clamp(0.0, 1.0)).powi(2) * 0.45;
            over(&mut p, (0.0, 0.0, 0.0), sh);
            // rounded square
            let d = rbox(fx - c, fy - c, r, r, cr);
            over(&mut p, body, cov(d));
            // ring (accent while the panel is open, a faint edge otherwise)
            let ring_w = if active { (s * 0.04).max(1.5) } else { 1.0 };
            over(&mut p, ring, cov((d + ring_w / 2.0).abs() - ring_w / 2.0) * ring_a);
            // insertion cursor
            let db = rbox(fx - c, fy - c - bar_cy, bar_hx, bar_hy, 0.0);
            over(&mut p, fg, cov(db));
            // update badge (top-right)
            if badge {
                let (bx, by, br) = (c + r * 0.66, c - r * 0.66, (s * 0.11).max(3.5));
                let db = ((fx - bx).powi(2) + (fy - by).powi(2)).sqrt();
                over(&mut p, (0.05, 0.07, 0.09), cov(db - br - 1.5));
                over(&mut p, (0.25, 0.73, 0.31), cov(db - br));
            }
            // terminal activity dot (top-left): blue = output, amber = bell
            if attention > 0 {
                let (bx, by, br) = (c - r * 0.66, c - r * 0.66, (s * 0.10).max(3.0));
                let db = ((fx - bx).powi(2) + (fy - by).powi(2)).sqrt();
                let col = if attention >= 2 { (0.89, 0.70, 0.25) } else { (0.35, 0.65, 1.0) };
                over(&mut p, (0.05, 0.07, 0.09), cov(db - br - 1.5));
                over(&mut p, col, cov(db - br));
            }

            let i = ((y * px + x) * 4) as usize;
            let a = p.3;
            buf[i] = (p.2 * a * 255.0).round() as u8; // B (premultiplied)
            buf[i + 1] = (p.1 * a * 255.0).round() as u8; // G
            buf[i + 2] = (p.0 * a * 255.0).round() as u8; // R
            buf[i + 3] = (a * 255.0).round() as u8;
        }
    }
    buf
}

fn render(hwnd: HWND) {
    let (px, hover, active) = STATE.with(|s| {
        let s = s.borrow();
        (s.px, s.hover || s.pressed, s.active)
    });
    let pixels = paint(px, hover, active);
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: px,
                biHeight: -px, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else { return };
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        let mem = CreateCompatibleDC(None);
        let old = SelectObject(mem, bmp.into());
        let size = SIZE { cx: px, cy: px };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(hwnd, None, None, Some(&size), Some(mem), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
        SelectObject(mem, old);
        let _ = DeleteDC(mem);
        let _ = DeleteObject(bmp.into());
    }
}

// ---- input --------------------------------------------------------------------

fn spawn_toggle() {
    crate::panel::toggle();
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_NEW, w!("New terminal"));
        // Scripts submenu: one submenu per collection.
        let lib = APP.get().map(|a| crate::scripts::get(a.state::<crate::config::Store>().dir())).unwrap_or_default();
        let mut ids: Vec<(String, String)> = vec![];
        if let Ok(sub) = CreatePopupMenu() {
            for c in &lib.collections {
                let Ok(cm) = CreatePopupMenu() else { continue };
                for s in &c.scripts {
                    let label = HSTRING::from(s.name.replace('&', "&&"));
                    let _ = AppendMenuW(cm, MF_STRING, MENU_SCRIPT_BASE + ids.len(), &label);
                    ids.push((c.id.clone(), s.id.clone()));
                }
                if c.scripts.is_empty() {
                    let _ = AppendMenuW(cm, MF_STRING | MF_GRAYED, 0, w!("(empty)"));
                }
                let _ = AppendMenuW(sub, MF_POPUP, cm.0 as usize, &HSTRING::from(c.name.replace('&', "&&")));
            }
            if !lib.collections.is_empty() {
                let _ = AppendMenuW(sub, MF_SEPARATOR, 0, PCWSTR::null());
            }
            let _ = AppendMenuW(sub, MF_STRING, MENU_SCRIPTS, w!("Open Scripts…"));
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, w!("Run script"));
        }
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings"));
        let label = if BADGE.load(Ordering::SeqCst) { w!("Update available…") } else { w!("Check for updates…") };
        let _ = AppendMenuW(menu, MF_STRING, MENU_UPDATES, label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_HIDE, w!("Hide bubble (use tray to show)"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit Caret"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, Some(0), hwnd, None);
        let _ = DestroyMenu(menu);
        let Some(app) = APP.get().cloned() else { return };
        match cmd.0 as usize {
            MENU_NEW => crate::panel::run_cmd(crate::panel::Cmd::NewTerminal),
            MENU_SETTINGS => crate::panel::run_cmd(crate::panel::Cmd::Settings),
            MENU_UPDATES => crate::panel::run_cmd(crate::panel::Cmd::Updates),
            MENU_SCRIPTS => crate::panel::run_cmd(crate::panel::Cmd::Scripts),
            n if n >= MENU_SCRIPT_BASE && n - MENU_SCRIPT_BASE < ids.len() => {
                let (c, s) = &ids[n - MENU_SCRIPT_BASE];
                crate::panel::run_script(c, s);
            }
            MENU_HIDE => {
                set_visible(false);
                app.state::<crate::config::Store>().update(|s| s.bubble_visible = false);
            }
            MENU_QUIT => crate::quit(&app),
            _ => {}
        }
    }
}

fn save_position(hwnd: HWND) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    if let Some(app) = APP.get() {
        app.state::<crate::config::Store>().update(|s| s.bubble_pos = Some((r.left, r.top)));
        crate::panel::run_cmd(crate::panel::Cmd::Reposition);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.pressed = true;
                s.dragging = false;
                s.down_cursor = cur;
                s.down_window = POINT { x: r.left, y: r.top };
            });
            render(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let mut needs_render = false;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            let mv = STATE.with(|s| {
                let mut s = s.borrow_mut();
                if !s.hover {
                    s.hover = true;
                    needs_render = true;
                }
                if !s.pressed {
                    return None;
                }
                let (dx, dy) = (cur.x - s.down_cursor.x, cur.y - s.down_cursor.y);
                if !s.dragging && (dx.abs() > DRAG_THRESHOLD || dy.abs() > DRAG_THRESHOLD) {
                    s.dragging = true;
                }
                s.dragging.then(|| (s.down_window.x + dx, s.down_window.y + dy))
            });
            if let Some((x, y)) = mv {
                let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            if needs_render {
                render(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            STATE.with(|s| s.borrow_mut().hover = false);
            render(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (was_pressed, dragged, px) = STATE.with(|s| {
                let mut s = s.borrow_mut();
                let r = (s.pressed, s.dragging, s.px);
                s.pressed = false;
                s.dragging = false;
                r
            });
            let _ = ReleaseCapture();
            render(hwnd);
            if dragged {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                let (x, y) = clamp_to_work_area(hwnd, r.left, r.top, px);
                let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                save_position(hwnd);
            } else if was_pressed {
                spawn_toggle();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            STATE.with(|s| s.borrow_mut().pressed = false);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_menu(hwnd);
            LRESULT(0)
        }
        WM_APP_REDRAW => {
            render(hwnd);
            LRESULT(0)
        }
        WM_APP_ACTIVE => {
            STATE.with(|s| s.borrow_mut().active = wparam.0 != 0);
            render(hwnd);
            LRESULT(0)
        }
        WM_APP_VISIBLE => {
            apply_visibility(hwnd);
            LRESULT(0)
        }
        WM_APP_APPBAR => {
            if wparam.0 as u32 == ABN_FULLSCREENAPP {
                check_fullscreen();
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xffff) as u32;
            let px = STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.px = (s.logical_size * dpi / 96) as i32;
                s.px
            });
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            let _ = SetWindowPos(hwnd, None, r.left, r.top, px, px, SWP_NOZORDER | SWP_NOACTIVATE);
            render(hwnd);
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            let px = STATE.with(|s| s.borrow().px);
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            let (x, y) = clamp_to_work_area(hwnd, r.left, r.top, px);
            if (x, y) != (r.left, r.top) {
                let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

