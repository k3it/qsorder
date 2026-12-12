//! Global Ctrl+Alt+<key> hotkey that saves the current buffer.

use qsorder::engine::Engine;
use std::sync::Arc;

/// Registers the hotkey on its own thread. Returns an error message if it cannot work here.
#[cfg(all(feature = "hotkey", not(target_os = "macos")))]
pub fn spawn(key: char, engine: Arc<Engine>) -> Result<(), String> {
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};
    let hotkey: HotKey = format!("ctrl+alt+{key}").parse().map_err(|e| format!("{e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // On Windows the manager's hidden window belongs to this thread, which must pump messages.
        let mgr = match GlobalHotKeyManager::new().and_then(|m| m.register(hotkey).map(|_| m)) {
            Ok(m) => m,
            Err(e) => return tx.send(Err(e.to_string())).unwrap_or(()),
        };
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state() == HotKeyState::Pressed {
                engine.log(qsorder::engine::Level::Info, "HOTKEY pressed".into(), None);
                engine.record_now();
            }
        }));
        tx.send(Ok(())).ok();
        pump();
        drop(mgr);
    });
    rx.recv().map_err(|e| e.to_string())?
}

#[cfg(all(feature = "hotkey", windows))]
fn pump() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, TranslateMessage};
    // SAFETY: plain Win32 message loop on the thread that owns the hotkey window.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(all(feature = "hotkey", not(windows), not(target_os = "macos")))]
fn pump() {
    loop {
        std::thread::park(); // the X11 backend runs its own thread; keep the manager alive
    }
}

#[cfg(any(not(feature = "hotkey"), target_os = "macos"))]
pub fn spawn(_key: char, _engine: Arc<Engine>) -> Result<(), String> {
    Err("not supported in this build (use the GUI's Record button)".into())
}
