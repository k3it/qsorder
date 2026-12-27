//! qsorder as a desktop app: the same recorder and web GUI as the console program, shown in a
//! window of its own, with a tray icon. Closing the window keeps recording; the tray's Exit
//! (or the GUI's) stops it.

// No console window on Windows (debug builds keep it, for println and panics).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{Context, Result};
use clap::Parser;
use qsorder::{
    app,
    config::{self, Store},
    engine::{Alert, Engine},
    web::{RESTARTED, RESTARTED_IN_TRAY, WINDOW_HIDDEN},
};
use rfd::{FileDialog, MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
use serde_json::{Map, Value};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};
use tauri::{
    AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::NewWindowResponse,
};
use tauri_plugin_notification::NotificationExt;

const TITLE: &str = "qsorder";

#[derive(Parser)]
struct Args {
    /// Settings file, to run several copies with settings of their own.
    #[arg(long)]
    config: Option<PathBuf>,
}

fn main() {
    if let Err(e) = run() {
        message(MessageLevel::Error, &format!("qsorder could not start:\n\n{e:#}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = Args::try_parse()?;
    let restarted = std::env::var_os(RESTARTED);
    // Restarted while the window was in the tray (the GUI in a browser, which reconnects by
    // itself): the window stays there.
    let in_tray = restarted.as_deref().is_some_and(|v| v == RESTARTED_IN_TRAY);
    WINDOW_HIDDEN.store(in_tray, Ordering::SeqCst);
    let restarted = restarted.is_some();
    let file = args.config.unwrap_or_else(config::default_file);
    let first_run = !file.exists();
    let (mut store, warning) = Store::load(file, Map::new());
    let debug_log = app::init_log(&store, store.effective()?.debug);
    if first_run {
        choose_folder(&store)?;
    }
    check_port(&mut store, restarted)?;

    let mut warnings: Vec<String> = warning.into_iter().collect();
    warnings.extend(debug_log.err());
    let started = app::start(store, true, restarted, warnings, app::UploadArgs::default())?;
    let url = started.gui_url.context("the GUI did not start")?;
    let engine = started.engine;
    let title = engine.cfg().title();

    let e = Arc::clone(&engine);
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .setup(move |a| {
            // `?app` tells the page it is in the app, so it offers "Open in browser".
            let gui: tauri::Url = format!("{url}?app").parse()?;
            let origin = gui.origin();
            let (here, handle) = (origin.clone(), a.handle().clone());
            let (w, h) = window_size(a);
            WebviewWindowBuilder::new(a, "main", WebviewUrl::External(gui))
                // New tabs (Open in browser, the remote address) go to the default browser. When
                // that is this GUI with full control, the window steps aside to the tray.
                .on_new_window(move |to, _| {
                    app::open(to.as_str());
                    if to.origin() == here {
                        hide_window(&handle);
                    }
                    NewWindowResponse::Deny
                })
                // So does any link away from the GUI; the window itself stays on the GUI.
                .on_navigation(move |to| {
                    let ours = to.origin() == origin;
                    if !ours {
                        app::open(to.as_str());
                    }
                    ours
                })
                .title(format!("{title} {}", env!("CARGO_PKG_VERSION")))
                .inner_size(w, h)
                .min_inner_size(640.0, 480.0)
                .center()
                .visible(!in_tray)
                .build()?;
            tray(a.handle(), Arc::clone(&e), &title)?;
            // The window is usually in the tray or behind the logger, so problems that cost
            // recordings are also shown as system notifications. A lost audio input stays in the
            // tray icon's tooltip.
            let handle = a.handle().clone();
            e.set_on_alert(move |about, text| {
                let tip = match about {
                    Alert::InputLost => Some(format!("{title}: NOT RECORDING, no audio input")),
                    Alert::InputAway => Some(format!("{title}: recording from another audio input")),
                    Alert::InputBack => Some(title.clone()),
                    _ => None,
                };
                if tip.is_some()
                    && let Some(t) = handle.tray_by_id("tray")
                {
                    t.set_tooltip(tip).ok();
                }
                if let Err(e) = handle.notification().builder().title(&title).body(text).show() {
                    log::warn!("no notification: {e}");
                }
            });
            Ok(())
        })
        // A recorder should keep running: closing the window only hides it.
        .on_window_event(|w, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                hide_window(w.app_handle());
            }
        })
        .build(tauri::generate_context!())?
        .run(move |_, event| {
            if let RunEvent::Exit = event {
                // Logoff, shutdown, or the tray's Exit after it has saved everything.
                engine.shutdown(true);
            }
        });
    Ok(())
}

/// The tray icon and its menu.
fn tray(a: &AppHandle, engine: Arc<Engine>, title: &str) -> tauri::Result<()> {
    let show = MenuItem::with_id(a, "show", "Show qsorder", true, None::<&str>)?;
    let snap = MenuItem::with_id(a, "snap", "Snap buffer", true, None::<&str>)?;
    let folder = MenuItem::with_id(a, "folder", "Open recordings folder", true, None::<&str>)?;
    let exit = MenuItem::with_id(a, "exit", "Exit", true, None::<&str>)?;
    let line = PredefinedMenuItem::separator(a)?;
    let menu = Menu::with_items(a, &[&show, &snap, &folder, &line, &exit])?;
    let mut tray = TrayIconBuilder::with_id("tray")
        .tooltip(title)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |a, event| match event.id.as_ref() {
            "show" => show_window(a),
            "snap" => engine.record_now(),
            "folder" => app::open(&engine.cfg().dir.to_string_lossy()),
            "exit" => {
                let (a, engine) = (a.clone(), Arc::clone(&engine));
                // Waits for clips still recording their post-roll, so not on the UI thread.
                std::thread::spawn(move || {
                    if let Some(t) = a.tray_by_id("tray") {
                        t.set_tooltip(Some("qsorder: saving the last clips…")).ok();
                    }
                    engine.shutdown(false);
                    a.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|t, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_window(t.app_handle());
            }
        });
    if let Some(icon) = a.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(a)?;
    Ok(())
}

/// Big enough to show the whole GUI without scrolling, but no bigger than the screen.
fn window_size(a: &tauri::App) -> (f64, f64) {
    const WANT: (f64, f64) = (1100.0, 760.0);
    let Ok(Some(m)) = a.primary_monitor() else { return WANT };
    let area = m.work_area().size.to_logical::<f64>(m.scale_factor());
    // Leave room for the title bar and the frame.
    (WANT.0.min(area.width - 16.0), WANT.1.min(area.height - 48.0))
}

fn show_window(a: &AppHandle) {
    if let Some(w) = a.get_webview_window("main") {
        WINDOW_HIDDEN.store(false, Ordering::SeqCst);
        w.show().ok();
        w.unminimize().ok();
        w.set_focus().ok();
    }
}

/// Sends the window to the tray; a restart then keeps it there.
fn hide_window(a: &AppHandle) {
    if let Some(w) = a.get_webview_window("main") {
        WINDOW_HIDDEN.store(true, Ordering::SeqCst);
        w.hide().ok();
    }
}

/// First start: offers the folder found for recordings (N1MM's, or Documents) or another one,
/// and saves the choice. It can be changed later in Config.
fn choose_folder(store: &Store) -> Result<()> {
    let dir = store.effective()?.dir;
    let found = if qsorder::n1mm::recording_dir().is_some() {
        "qsorder will save recordings in N1MM Logger+'s folder:"
    } else {
        "N1MM Logger+ was not found for this user. qsorder will save recordings in:"
    };
    let text = format!("{found}\n\n{}\n\nYou can change this later in Config.", dir.display());
    let answer = MessageDialog::new()
        .set_level(MessageLevel::Info)
        .set_title("qsorder - first start")
        .set_description(text)
        .set_buttons(MessageButtons::OkCancelCustom("Use this folder".into(), "Choose another…".into()))
        .show();
    let chosen = match answer {
        MessageDialogResult::Custom(b) if b.starts_with("Choose") => {
            FileDialog::new().set_title("qsorder recordings folder").set_directory(existing_parent(&dir)).pick_folder()
        }
        _ => None,
    };
    let dir = chosen.unwrap_or(dir);
    store.update(&Map::from_iter([("dir".to_owned(), Value::from(dir.to_string_lossy()))]))?;
    Ok(())
}

/// The UDP port is taken, most likely by another qsorder: run on the next free port (for this
/// run only, the saved settings keep the usual port) or exit.
fn check_port(store: &mut Store, restarted: bool) -> Result<()> {
    let port = store.effective()?.port;
    if app::udp_port_free_after(port, restarted) {
        return Ok(());
    }
    let Some(next) = app::next_free_udp(port) else {
        return Ok(()); // the GUI shows the port error
    };
    let text = format!(
        "UDP port {port} is already in use, probably by another qsorder.\n\n\
         This copy can run on port {next} instead. N1MM Logger+ must then also send contacts \
         to 127.0.0.1:{next} (Broadcast Data tab), or this copy records no QSOs."
    );
    let run_here = format!("Run on port {next}");
    let answer = MessageDialog::new()
        .set_level(MessageLevel::Warning)
        .set_title("qsorder is already running")
        .set_description(text)
        .set_buttons(MessageButtons::OkCancelCustom(run_here.clone(), "Exit".into()))
        .show();
    match answer {
        MessageDialogResult::Custom(b) if b == run_here => {
            store.overrides.insert("port".into(), next.into());
            Ok(())
        }
        _ => std::process::exit(0),
    }
}

/// The nearest folder at or above `dir` that exists, for a picker to start in.
fn existing_parent(dir: &Path) -> &Path {
    dir.ancestors().find(|d| d.is_dir()).unwrap_or(dir)
}

fn message(level: MessageLevel, text: &str) {
    MessageDialog::new().set_level(level).set_title(TITLE).set_description(text).set_buttons(MessageButtons::Ok).show();
}
