//! Finds the photos of artists that have none yet (Deezer, then Wikipedia), in the background.
//! The Artists page shows them as soon as they arrive. Only the artist's name is sent.

use super::{artistinfo, err, AppState};
use echon_core::db;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

static BUSY: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
// (running, done, total, found, message)
static STATUS: Mutex<(bool, i64, i64, i64, String)> = Mutex::new((false, 0, 0, 0, String::new()));

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PhotoStatus {
    running: bool,
    done: i64,
    total: i64,
    found: i64,
    message: String,
}

fn status() -> PhotoStatus {
    let s = STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    PhotoStatus { running: s.0, done: s.1, total: s.2, found: s.3, message: s.4 }
}

fn set(f: impl FnOnce(&mut (bool, i64, i64, i64, String))) {
    f(&mut STATUS.lock().unwrap_or_else(|e| e.into_inner()));
}

fn run(app: &AppHandle) {
    let db_path = app.state::<AppState>().db_path.clone();
    let Ok(conn) = db::open(&db_path) else { return };
    let todo = artistinfo::artists_without_photo(&conn);
    drop(conn);
    set(|s| *s = (true, 0, todo.len() as i64, 0, String::new()));
    let _ = app.emit("photos", status());
    let mut failures = 0usize;
    let mut message = String::new();
    for name in &todo {
        if CANCEL.load(Ordering::SeqCst) {
            message = "Stopped.".into();
            break;
        }
        match artistinfo::fetch_and_save(&db_path, name) {
            Ok(found) => {
                failures = 0;
                if found {
                    set(|s| s.3 += 1);
                    let _ = app.emit("artistphoto", serde_json::json!({ "artist": name }));
                }
            }
            Err(e) => {
                failures += 1;
                if failures >= 6 {
                    message = format!("The servers could not be reached ({e}). It continues next time.");
                    break;
                }
                continue;
            }
        }
        set(|s| s.1 += 1);
        let _ = app.emit("photos", status());
    }
    set(|s| {
        s.0 = false;
        s.4 = message;
    });
    let _ = app.emit("photos", status());
}

/// Starts the search in the background unless it is switched off in Settings or already running.
pub fn start(app: &AppHandle) {
    let on = app
        .state::<AppState>()
        .conn
        .lock()
        .ok()
        .and_then(|c| c.query_row("SELECT value FROM settings WHERE key = 'web_photos'", [], |r| r.get::<_, String>(0)).ok())
        .map_or(true, |v| v != "0");
    if on {
        start_forced(app);
    }
}

fn start_forced(app: &AppHandle) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    CANCEL.store(false, Ordering::SeqCst);
    let handle = app.clone();
    std::thread::spawn(move || {
        run(&handle);
        BUSY.store(false, Ordering::SeqCst);
    });
}

#[tauri::command]
pub fn start_photos(app: AppHandle) -> Result<(), String> {
    start_forced(&app);
    Ok(())
}

#[tauri::command]
pub fn stop_photos() -> Result<(), String> {
    CANCEL.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command(async)]
pub fn photos_status(state: State<'_, AppState>) -> Result<PhotoStatus, String> {
    drop(state.conn.lock().map_err(err)?);
    Ok(status())
}
