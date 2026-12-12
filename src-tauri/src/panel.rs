//! Panel lifecycle: the webview exists only while needed.
//! open -> create (or show) | close -> hide, then destroy after the grace period.

use crate::config::Store;
use crate::pty::Sessions;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

pub const LABEL: &str = "panel";

#[derive(Default)]
pub struct PanelState {
    /// Bumped on every show/hide so stale grace timers do nothing.
    generation: AtomicU64,
    /// Our own record of visibility (window.hide() is applied asynchronously).
    visible: AtomicBool,
    pending_action: Mutex<Option<String>>,
    ready: Mutex<Option<Instant>>,
    ready_cv: Condvar,
}

impl PanelState {
    pub fn take_action(&self) -> Option<String> {
        self.pending_action.lock().take()
    }

    pub fn mark_ready(&self) {
        *self.ready.lock() = Some(Instant::now());
        self.ready_cv.notify_all();
    }

    /// Self-test helper: wait until the frontend reports ready.
    pub fn wait_ready(&self, timeout: Duration) -> Option<Instant> {
        let mut g = self.ready.lock();
        if g.is_none() {
            self.ready_cv.wait_for(&mut g, timeout);
        }
        *g
    }
}

pub fn is_visible(app: &AppHandle) -> bool {
    app.get_webview_window(LABEL).is_some() && app.state::<PanelState>().visible.load(Ordering::SeqCst)
}

pub fn toggle(app: &AppHandle) {
    if is_visible(app) {
        hide(app);
    } else {
        show(app);
    }
}

pub fn show_with_action(app: &AppHandle, action: &str) {
    if let Some(w) = app.get_webview_window(LABEL) {
        let _ = w.emit("panel-action", action);
    } else {
        *app.state::<PanelState>().pending_action.lock() = Some(action.to_string());
    }
    show(app);
}

pub fn show(app: &AppHandle) {
    let st = app.state::<PanelState>();
    st.generation.fetch_add(1, Ordering::SeqCst);
    let win = match app.get_webview_window(LABEL) {
        Some(w) => w,
        None => {
            *st.ready.lock() = None;
            let s = app.state::<Store>().get();
            let mut builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()));
            // Fold the GPU and network services into the browser process: two fewer
            // WebView2 processes and ~35 MB less while the panel is open.
            // (Includes Tauri's default --disable-features list, which this replaces.)
            let args = std::env::var("PERCH_WEBVIEW_ARGS").unwrap_or_else(|_| {
                "--in-process-gpu --enable-features=NetworkServiceInProcess2,NetworkServiceInProcess \
                 --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion"
                    .into()
            });
            builder = builder.additional_browser_args(&args);
            let built = builder
                .title("Perch")
                .inner_size(s.panel_width as f64, s.panel_height as f64)
                .min_inner_size(420.0, 260.0)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .resizable(true)
                .shadow(true)
                .visible(false)
                .background_color(tauri::window::Color(13, 17, 23, 255))
                .build();
            match built {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("failed to create panel: {e}");
                    return;
                }
            }
        }
    };
    position(app, &win);
    st.visible.store(true, Ordering::SeqCst);
    let _ = win.show();
    let _ = win.unminimize();
    let _ = win.set_focus();
    let _ = win.emit("panel-shown", ());
    crate::bubble::set_active(true);
}

pub fn hide(app: &AppHandle) {
    let Some(win) = app.get_webview_window(LABEL) else { return };
    // Remember the size the user chose.
    if let (Ok(size), Ok(scale)) = (win.inner_size(), win.scale_factor()) {
        let (w, h) = ((size.width as f64 / scale) as u32, (size.height as f64 / scale) as u32);
        let store = app.state::<Store>();
        let cur = store.get();
        if (cur.panel_width, cur.panel_height) != (w, h) && w > 0 && h > 0 {
            store.update(|s| {
                s.panel_width = w;
                s.panel_height = h;
            });
        }
    }
    app.state::<PanelState>().visible.store(false, Ordering::SeqCst);
    let _ = win.hide();
    crate::bubble::set_active(false);
    schedule_destroy(app, app.state::<Store>().get().grace_seconds);
}

/// Destroy the hidden panel after `secs`, unless it is shown again first.
pub fn schedule_destroy(app: &AppHandle, secs: u64) {
    let gen = app.state::<PanelState>().generation.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        let st = app.state::<PanelState>();
        if st.generation.load(Ordering::SeqCst) != gen || is_visible(&app) {
            return;
        }
        let keep = app.state::<Store>().get().keep_panel_while_sessions;
        if keep && app.state::<Sessions>().count() > 0 {
            return;
        }
        destroy(&app);
    });
}

pub fn destroy(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(LABEL) {
        app.state::<PanelState>().visible.store(false, Ordering::SeqCst);
        app.state::<Sessions>().detach_all();
        let _ = win.destroy();
        crate::bubble::set_active(false);
    }
}

pub fn reposition(app: &AppHandle) {
    if is_visible(app) {
        if let Some(win) = app.get_webview_window(LABEL) {
            position(app, &win);
        }
    }
}

/// Place the panel next to the bubble, inside the bubble's monitor work area.
fn position(app: &AppHandle, win: &tauri::WebviewWindow) {
    let Some((b, work, dpi)) = crate::bubble::anchor() else { return };
    let s = app.state::<Store>().get();
    let scale = dpi as f64 / 96.0;
    let (pw, ph) = match win.inner_size() {
        Ok(sz) if is_visible(app) => (sz.width as i32, sz.height as i32),
        _ => ((s.panel_width as f64 * scale) as i32, (s.panel_height as f64 * scale) as i32),
    };
    let pw = pw.min(work.right - work.left);
    let ph = ph.min(work.bottom - work.top);
    let gap = (10.0 * scale) as i32;
    let bubble_cx = (b.left + b.right) / 2;
    let bubble_cy = (b.top + b.bottom) / 2;
    let work_cx = (work.left + work.right) / 2;
    let work_cy = (work.top + work.bottom) / 2;

    // Open toward the screen centre from the bubble.
    let x = if bubble_cx >= work_cx { b.right - pw } else { b.left };
    let y = if bubble_cy >= work_cy { b.top - gap - ph } else { b.bottom + gap };
    let x = x.clamp(work.left, work.right - pw);
    let y = y.clamp(work.top, work.bottom - ph);
    let _ = win.set_size(PhysicalSize::new(pw as u32, ph as u32));
    let _ = win.set_position(PhysicalPosition::new(x, y));
}
