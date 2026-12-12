mod bubble;
mod config;
mod panel;
mod profiles;
mod pty;

use config::{Settings, Store};
use panel::PanelState;
use pty::{SessionInfo, Sessions};
use std::time::{Duration, Instant};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

type R<T> = Result<T, String>;

// ---- commands (all async so they never block the UI thread) -----------------

#[tauri::command]
async fn list_profiles(store: State<'_, Store>) -> R<Vec<profiles::Profile>> {
    let s = store.get();
    tauri::async_runtime::spawn_blocking(move || profiles::all(&s)).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn create_session(
    app: AppHandle,
    store: State<'_, Store>,
    sessions: State<'_, Sessions>,
    profile_id: Option<String>,
    rows: u16,
    cols: u16,
) -> R<SessionInfo> {
    let s = store.get();
    let profile = tauri::async_runtime::spawn_blocking(move || profiles::find(&s, profile_id.as_deref()))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no shell profiles found")?;
    sessions.create(&app, &profile, rows, cols)
}

#[tauri::command]
async fn list_sessions(sessions: State<'_, Sessions>) -> R<Vec<SessionInfo>> {
    Ok(sessions.list())
}

#[tauri::command]
async fn attach_session(
    sessions: State<'_, Sessions>,
    id: u32,
    rows: u16,
    cols: u16,
    channel: Channel<InvokeResponseBody>,
) -> R<()> {
    sessions.get(id)?.attach(rows, cols, channel);
    Ok(())
}

#[tauri::command]
async fn write_session(sessions: State<'_, Sessions>, id: u32, data: String) -> R<()> {
    sessions.get(id)?.write(data.as_bytes())
}

#[tauri::command]
async fn resize_session(sessions: State<'_, Sessions>, id: u32, rows: u16, cols: u16) -> R<()> {
    sessions.get(id)?.resize(rows, cols);
    Ok(())
}

#[tauri::command]
async fn ack_session(sessions: State<'_, Sessions>, id: u32, bytes: usize) -> R<()> {
    if let Ok(s) = sessions.get(id) {
        s.ack(bytes);
    }
    Ok(())
}

#[tauri::command]
async fn close_session(sessions: State<'_, Sessions>, id: u32) -> R<()> {
    sessions.close(id);
    Ok(())
}

#[tauri::command]
async fn get_settings(store: State<'_, Store>) -> R<Settings> {
    Ok(store.get())
}

#[tauri::command]
async fn save_settings(app: AppHandle, store: State<'_, Store>, settings: Settings) -> R<()> {
    let old = store.get();
    store.save(settings.clone())?;
    if old.hotkey != settings.hotkey {
        register_hotkey(&app, &old.hotkey, &settings.hotkey)?;
    }
    if old.bubble_visible != settings.bubble_visible {
        bubble::set_visible(settings.bubble_visible);
    }
    Ok(())
}

#[tauri::command]
async fn settings_path(store: State<'_, Store>) -> R<String> {
    Ok(store.settings_path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn get_ui_state(store: State<'_, Store>) -> R<String> {
    Ok(store.ui_state.lock().clone())
}

#[tauri::command]
async fn set_ui_state(store: State<'_, Store>, state: String) -> R<()> {
    store.set_ui_state(state)
}

/// Frontend finished restoring; returns an action queued before the panel existed.
#[tauri::command]
async fn panel_ready(panel: State<'_, PanelState>) -> R<Option<String>> {
    panel.mark_ready();
    Ok(panel.take_action())
}

#[tauri::command]
async fn hide_panel(app: AppHandle) -> R<()> {
    panel::hide(&app);
    Ok(())
}

// ---- app ----------------------------------------------------------------------

/// Run off the event-handler stack: building a webview window synchronously inside a
/// Windows event callback can deadlock.
fn later(app: &AppHandle, f: impl FnOnce(&AppHandle) + Send + 'static) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { f(&app) });
}

pub fn quit(app: &AppHandle) {
    app.state::<Sessions>().close_all();
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        app.exit(0);
    });
}

fn register_hotkey(app: &AppHandle, old: &str, new: &str) -> R<()> {
    let gs = app.global_shortcut();
    if !old.trim().is_empty() {
        let _ = gs.unregister(old);
    }
    if !new.trim().is_empty() {
        gs.register(new).map_err(|e| format!("hotkey \"{new}\": {e}"))?;
    }
    Ok(())
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let toggle = MenuItem::with_id(app, "toggle", "Open / hide panel", true, None::<&str>)?;
    let new_term = MenuItem::with_id(app, "new", "New terminal", true, None::<&str>)?;
    let bubble = MenuItem::with_id(app, "bubble", "Show / hide bubble", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit Perch", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle, &new_term, &bubble, &settings, &sep, &quit_i])?;
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("app icon"))
        .tooltip("Perch")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "toggle" => later(app, |a| panel::toggle(a)),
            "new" => later(app, |a| panel::show_with_action(a, "new-terminal")),
            "settings" => later(app, |a| panel::show_with_action(a, "settings")),
            "bubble" => {
                let vis = !bubble::is_visible();
                bubble::set_visible(vis);
                app.state::<Store>().update(|s| s.bubble_visible = vis);
            }
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                later(tray.app_handle(), |a| panel::toggle(a));
            }
        })
        .build(app)?;
    Ok(())
}

/// PERCH_SELFTEST=N: open/destroy the panel N times and log timings, verify a shell
/// session round-trips through the PTY and the vt100 model. Output: selftest.log.
fn selftest(app: AppHandle, cycles: u32) {
    std::thread::spawn(move || {
        let log_path = app.state::<Store>().dir().join("selftest.log");
        let mut log = String::new();
        let mut line = |s: String| {
            println!("{s}");
            log.push_str(&s);
            log.push('\n');
            let _ = std::fs::write(&log_path, &log);
        };
        line(format!("selftest start pid={}", std::process::id()));
        std::thread::sleep(Duration::from_secs(2));

        // PTY round trip for every detected shell.
        let settings = app.state::<Store>().get();
        let profs = profiles::all(&settings);
        line(format!("profiles: {}", profs.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", ")));
        for p in profs.iter().filter(|p| p.kind != "custom") {
            let (cmd, expect): (&[u8], &str) = match p.kind.as_str() {
                "cmd" => (b"echo PERCH_%OS%_OK\r", "PERCH_Windows_NT_OK"),
                "powershell" | "pwsh" => (b"echo ('PERCH_' + 'PS_OK')\r", "PERCH_PS_OK"),
                "wsl" => (b"echo PERCH_$((40+2))_OK\r", "PERCH_42_OK"),
                _ => (b"echo PERCH_${MSYSTEM}_OK\r", "_OK"),
            };
            let sessions = app.state::<Sessions>();
            let t0 = Instant::now();
            let result = match sessions.create(&app, p, 24, 100) {
                Err(e) => format!("FAIL ({e})"),
                Ok(info) => {
                    let s = sessions.get(info.id).unwrap();
                    // wait for a prompt, then type
                    while s.screen_text().trim().is_empty() && t0.elapsed() < Duration::from_secs(8) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = s.write(cmd);
                    let mut found = None;
                    while t0.elapsed() < Duration::from_secs(12) {
                        let text = s.screen_text();
                        if let Some(l) = text.lines().find(|l| l.trim_start().starts_with("PERCH_") && l.contains(expect)) {
                            found = Some(l.trim().to_string());
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    sessions.close(info.id);
                    match found {
                        Some(l) => format!("PASS ({l}, {} ms)", t0.elapsed().as_millis()),
                        None => format!("FAIL; screen:\n{}", s.screen_text().trim_end()),
                    }
                }
            };
            line(format!("pty {}: {result}", p.id));
        }

        for i in 1..=cycles {
            let t0 = Instant::now();
            panel::show(&app);
            let ready = app.state::<PanelState>().wait_ready(Duration::from_secs(15));
            let ms = ready.map(|r| r.duration_since(t0).as_millis() as i64).unwrap_or(-1);
            let hold = std::env::var("PERCH_SELFTEST_HOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(700);
            std::thread::sleep(Duration::from_millis(if i == 1 { hold } else { 700 }));
            panel::destroy(&app);
            std::thread::sleep(Duration::from_millis(2500));
            line(format!("cycle {i}: panel ready in {ms} ms"));
        }
        line("selftest cycles done; panel destroyed, idling".into());
    });
}

pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Second launch: `perch.exe [--toggle|--hide|--new|--settings]` controls the running instance.
            let cmd = args.get(1).cloned().unwrap_or_default();
            later(app, move |a| match cmd.as_str() {
                "--toggle" => panel::toggle(a),
                "--hide" => panel::hide(a),
                "--new" => panel::show_with_action(a, "new-terminal"),
                "--settings" => panel::show_with_action(a, "settings"),
                _ => panel::show(a),
            })
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        later(app, |a| panel::toggle(a));
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_opener::init())
        .manage(Sessions::default())
        .manage(PanelState::default())
        .invoke_handler(tauri::generate_handler![
            list_profiles,
            create_session,
            list_sessions,
            attach_session,
            write_session,
            resize_session,
            ack_session,
            close_session,
            get_settings,
            save_settings,
            settings_path,
            get_ui_state,
            set_ui_state,
            panel_ready,
            hide_panel,
        ])
        .on_window_event(|window, event| {
            if window.label() == panel::LABEL {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    panel::hide(window.app_handle());
                }
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let store = Store::load(&handle);
            let s = store.get();
            app.manage(store);

            // Warm the profile cache off the UI thread (WSL enumeration is slow).
            let warm = s.clone();
            std::thread::spawn(move || {
                profiles::all(&warm);
            });

            if let Err(e) = bubble::create(&handle, s.bubble_size, s.bubble_pos, s.bubble_visible) {
                eprintln!("bubble: {e}");
            }
            build_tray(&handle)?;
            if let Err(e) = register_hotkey(&handle, "", &s.hotkey) {
                eprintln!("{e}");
            }
            if let Some(n) = std::env::var("PERCH_SELFTEST").ok().and_then(|v| v.parse().ok()) {
                selftest(handle.clone(), n);
            }
            Ok(())
        });

    let app = builder.build(tauri::generate_context!()).expect("error while building Perch");
    app.run(|app, event| match event {
        // The app lives in the tray: destroying the last window must not quit it.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        RunEvent::Exit => app.state::<Sessions>().close_all(),
        _ => {}
    });
}
