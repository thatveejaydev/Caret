mod bubble;
mod config;
mod gfx;
mod keys;
mod panel;
mod profiles;
mod pty;
mod scripts;
mod updater;

use config::Store;
use panel::Cmd;
use pty::Sessions;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

pub fn quit(app: &AppHandle) {
    panel::post(Cmd::SaveTabs);
    bubble::shutdown();
    app.state::<Sessions>().close_all();
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        app.exit(0);
    });
}

/// `--run <name>` or `--run=<name>`: the saved script to run.
fn run_arg(args: &[String]) -> Option<String> {
    let i = args.iter().position(|a| a == "--run" || a.starts_with("--run="))?;
    let v = match args[i].strip_prefix("--run=") {
        Some(v) => v.to_string(),
        None => args.get(i + 1)?.clone(),
    };
    (!v.trim().is_empty()).then_some(v)
}

pub fn register_hotkey(app: &AppHandle, old: &str, new: &str) -> Result<(), String> {
    let gs = app.global_shortcut();
    if !old.trim().is_empty() {
        let _ = gs.unregister(old);
    }
    if !new.trim().is_empty() {
        gs.register(new).map_err(|e| format!("hotkey \"{new}\": {e}"))?;
    }
    Ok(())
}

static UPDATE_ITEM: OnceLock<MenuItem<tauri::Wry>> = OnceLock::new();

/// Reflect update availability in the tray (menu text + tooltip).
pub fn set_update_available(app: &AppHandle, version: Option<&str>) {
    let (text, tip) = match version {
        Some(v) => (format!("Update to v{v}…"), format!("Caret: update v{v} available")),
        None => ("Check for updates…".to_string(), "Caret".to_string()),
    };
    if let Some(item) = UPDATE_ITEM.get() {
        let _ = item.set_text(text);
    }
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(tip));
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let toggle = MenuItem::with_id(app, "toggle", "Open / hide panel", true, None::<&str>)?;
    let new_term = MenuItem::with_id(app, "new", "New terminal", true, None::<&str>)?;
    let bubble = MenuItem::with_id(app, "bubble", "Show / hide bubble", true, None::<&str>)?;
    let scripts = MenuItem::with_id(app, "scripts", "Scripts", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
    let update = MenuItem::with_id(app, "update", "Check for updates…", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit Caret", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle, &new_term, &scripts, &bubble, &settings, &update, &sep, &quit_i])?;
    let _ = UPDATE_ITEM.set(update.clone());
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("app icon"))
        .tooltip("Caret")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| match e.id.as_ref() {
            "toggle" => panel::post(Cmd::Toggle),
            "new" => panel::post(Cmd::NewTerminal),
            "settings" => panel::post(Cmd::Settings),
            "scripts" => panel::post(Cmd::Scripts),
            "update" => panel::post(Cmd::Updates),
            "bubble" => {
                let vis = !bubble::is_visible();
                bubble::set_visible(vis);
                app.state::<Store>().update(|s| s.bubble_visible = vis);
            }
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|_tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                panel::post(Cmd::Toggle);
            }
        })
        .build(app)?;
    Ok(())
}

/// CARET_SELFTEST=N: verify a shell session round-trips through the PTY and the vt100
/// model for every detected profile, then open/destroy the panel N times.
/// Output: selftest.log in the config directory.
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

        let settings = app.state::<Store>().get();
        let profs = profiles::all(&settings);
        line(format!("profiles: {}", profs.iter().map(|p| p.id.as_str()).collect::<Vec<_>>().join(", ")));
        for p in profs.iter().filter(|p| p.kind != "custom") {
            let (cmd, expect): (&[u8], &str) = match p.kind.as_str() {
                "cmd" => (b"echo CARET_%OS%_OK\r", "CARET_Windows_NT_OK"),
                "powershell" | "pwsh" => (b"echo ('CARET_' + 'PS_OK')\r", "CARET_PS_OK"),
                "wsl" => (b"echo CARET_$((40+2))_OK\r", "CARET_42_OK"),
                _ => (b"echo CARET_${MSYSTEM}_OK\r", "_OK"),
            };
            let sessions = app.state::<Sessions>();
            let t0 = Instant::now();
            let result = match sessions.create(p, 24, 100, 1000, None, false) {
                Err(e) => format!("FAIL ({e})"),
                Ok(s) => {
                    while s.screen_text().trim().is_empty() && t0.elapsed() < Duration::from_secs(8) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = s.write(cmd);
                    let mut found = None;
                    while t0.elapsed() < Duration::from_secs(12) {
                        let text = s.screen_text();
                        if let Some(l) = text.lines().find(|l| l.trim_start().starts_with("CARET_") && l.contains(expect)) {
                            found = Some(l.trim().to_string());
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    sessions.close(s.id);
                    match found {
                        Some(l) => format!("PASS ({l}, {} ms)", t0.elapsed().as_millis()),
                        None => format!("FAIL; screen:\n{}", s.screen_text().trim_end()),
                    }
                }
            };
            line(format!("pty {}: {result}", p.id));
        }

        let hold = std::env::var("CARET_SELFTEST_HOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(700);
        for i in 1..=cycles {
            let t0 = Instant::now();
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = app.run_on_main_thread(move || {
                panel::show();
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(Duration::from_secs(15));
            let ms = t0.elapsed().as_millis();
            std::thread::sleep(Duration::from_millis(if i == 1 { hold } else { 700 }));
            panel::post(Cmd::Destroy);
            std::thread::sleep(Duration::from_millis(1500));
            line(format!("cycle {i}: panel shown in {ms} ms"));
        }
        line("selftest cycles done; panel destroyed, idling".into());
    });
}

pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, args, _cwd| {
            // Second launch: `caret.exe [--toggle|--hide|--new|--settings|--scripts]` controls the running instance.
            if let Some(name) = run_arg(&args) {
                panel::run_named(name);
                return;
            }
            panel::post(match args.get(1).map(String::as_str) {
                Some("--toggle") => Cmd::Toggle,
                Some("--hide") => Cmd::Hide,
                Some("--new") => Cmd::NewTerminal,
                Some("--settings") => Cmd::Settings,
                Some("--scripts") => Cmd::Scripts,
                Some("--updates") => Cmd::Updates,
                _ => Cmd::Show,
            })
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|_app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        panel::post(Cmd::Toggle);
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .manage(Sessions::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let store = Store::load(&handle);
            let s = store.get();
            app.manage(store);
            panel::init(&handle);

            // Warm the profile cache off the UI thread (WSL enumeration is slow).
            let warm = s.clone();
            std::thread::spawn(move || {
                profiles::all(&warm);
            });

            if let Err(e) = bubble::create(&handle, s.bubble_size, s.bubble_pos, s.bubble_visible) {
                eprintln!("bubble: {e}");
            }
            build_tray(&handle)?;
            {
                use tauri_plugin_notification::NotificationExt;
                let _ = handle.notification().on_action(|_| panel::notification_clicked());
            }
            if let Err(e) = register_hotkey(&handle, "", &s.hotkey) {
                eprintln!("{e}");
            }
            updater::start_auto(&handle);
            // First launch with `--run "Collection/Script"`: run it once the event loop starts.
            if let Some(name) = run_arg(&std::env::args().collect::<Vec<_>>()) {
                panel::run_named(name);
            }
            if let Some(n) = std::env::var("CARET_SELFTEST").ok().and_then(|v| v.parse().ok()) {
                selftest(handle.clone(), n);
            }
            Ok(())
        });

    let app = builder.build(tauri::generate_context!()).expect("error while building Caret");
    app.run(|app, event| match event {
        // The app lives in the tray: it has no Tauri windows at all.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        RunEvent::Exit => app.state::<Sessions>().close_all(),
        _ => {}
    });
}
