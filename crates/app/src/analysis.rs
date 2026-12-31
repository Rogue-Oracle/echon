//! Echon 1.1 extras that work on the library as a whole:
//!   * the slow-song scan (listens to a short piece of each song once, in the background)
//!   * songs you own twice (best copy, "Use this one", "Keep both")
//!   * the storage report and "Make it smaller" (compress lyrics, trim the picture cache)

use super::{err, AppState};
use echon_core::rusqlite::Connection;
use echon_core::{db, dupes, lyrics, tempo};
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager, State};

/// The picture cache (small covers made for the album grids) is trimmed to this size.
pub const CACHE_LIMIT_BYTES: u64 = 300 * 1024 * 1024;

// ---------- slow-song scan ----------

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TempoDto {
    running: bool,
    analysed: i64,
    total: i64,
    slow: i64,
}

fn tempo_dto(conn: &Connection, running: bool) -> TempoDto {
    let (analysed, total, slow) = tempo::counts(conn).unwrap_or((0, 0, 0));
    TempoDto { running, analysed, total, slow }
}

/// Starts the scan in the background (does nothing when it already runs). Songs you play most
/// come first; what is done stays done, so it can be stopped and continued at any time.
pub fn start_tempo(app: &AppHandle) {
    start_background(app, true);
}

/// The background work after a start or a scan: languages, picture fingerprints and (when
/// `with_tempo`) the slow-song scan.
pub fn start_background(app: &AppHandle, with_tempo: bool) {
    let state = app.state::<AppState>();
    if state.tempo_busy.swap(true, Ordering::SeqCst) {
        return;
    }
    state.tempo_cancel.store(false, Ordering::SeqCst);
    let db_path = state.db_path.clone();
    let handle = app.clone();
    std::thread::spawn(move || {
        // songs you own twice are found again (the rules improved; this is quick)
        if let Ok(conn) = db::open(&db_path) {
            if dupes::detect(&conn).map(|(_, hidden)| hidden > 0).unwrap_or(false) {
                let _ = handle.emit("langs", 0);
            }
        }
        // libraries scanned by 1.0 get their languages once, here
        if let Ok(conn) = db::open(&db_path) {
            let missing: i64 = conn
                .query_row("SELECT count(*) FROM tracks WHERE lang IS NULL", [], |r| r.get(0))
                .unwrap_or(0);
            if missing > 0 && echon_core::lang::detect(&conn).is_ok() {
                let _ = handle.emit("langs", missing);
            }
        }
        run_arthash(&handle, &db_path);
        if with_tempo {
            run_tempo(&handle, &db_path);
        }
        handle.state::<AppState>().tempo_busy.store(false, Ordering::SeqCst);
    });
}

/// Songs scanned by 1.0 do not have the fingerprint of their inside picture yet. This reads it
/// (tags only, no audio) once, in the background, and then the albums are grouped by picture.
fn run_arthash(app: &AppHandle, db_path: &Path) {
    let Ok(conn) = db::open(db_path) else { return };
    let todo: Vec<(i64, String)> = {
        let Ok(mut stmt) = conn.prepare("SELECT id, path FROM tracks WHERE missing = 0 AND has_art = 1 AND art_hash IS NULL") else { return };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) else { return };
        rows.flatten().collect()
    };
    if todo.is_empty() {
        return;
    }
    let cancelled = || app.state::<AppState>().tempo_cancel.load(Ordering::SeqCst);
    let mut n = 0usize;
    for (id, path) in todo {
        if cancelled() {
            return;
        }
        while super::PLAYING.load(Ordering::Relaxed) && !cancelled() {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if !Path::new(&path).exists() {
            continue;
        }
        // 1 = "has a picture but it could not be read", so the file is not read again every time
        let h = echon_core::tags::embedded_art_hash(Path::new(&path)).unwrap_or(1);
        let _ = conn.execute("UPDATE tracks SET art_hash = ?2 WHERE id = ?1", echon_core::rusqlite::params![id, h]);
        n += 1;
        if n % 2000 == 0 {
            let _ = app.emit("arthash", n);
        }
    }
    let _ = app.emit("arthash", n);
}

fn run_tempo(app: &AppHandle, db_path: &Path) {
    let Ok(conn) = db::open(db_path) else { return };
    let Ok(ids) = tempo::pending_ids(&conn) else { return };
    let cancelled = || app.state::<AppState>().tempo_cancel.load(Ordering::SeqCst);
    let mut n = 0usize;
    for id in ids {
        if cancelled() {
            break;
        }
        // never read the disk for the scan while music plays
        while super::PLAYING.load(Ordering::Relaxed) && !cancelled() {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if cancelled() {
            break;
        }
        let Ok(Some((path, ms))) = tempo::song_file(&conn, id) else { continue };
        if !Path::new(&path).exists() {
            continue; // drive unplugged: try again next time
        }
        let length = ms.map(|m| m.max(0) as u64);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            echon_audio::tempo::analyze_file(Path::new(&path), length)
        }));
        // a file that cannot be read is saved as "nothing usable" so it is not tried every time
        let (bpm, level, pulse) = match result {
            Ok(Ok(a)) => (a.bpm, a.level, a.pulse),
            _ => (0, -90, 0),
        };
        let _ = tempo::save(&conn, id, bpm, level, pulse);
        n += 1;
        if n % 25 == 0 {
            let _ = app.emit("tempo", tempo_dto(&conn, true));
        }
        // leave room for playing music and for the rest of the app
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let _ = app.emit("tempo", tempo_dto(&conn, false));
}

#[tauri::command]
pub fn tempo_start(app: AppHandle) {
    start_tempo(&app);
}

#[tauri::command]
pub fn tempo_stop(state: State<'_, AppState>) {
    state.tempo_cancel.store(true, Ordering::SeqCst);
}

#[tauri::command(async)]
pub fn tempo_status(state: State<'_, AppState>) -> Result<TempoDto, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(tempo_dto(&conn, state.tempo_busy.load(Ordering::SeqCst)))
}

// ---------- songs owned twice ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyDto {
    track_id: i64,
    title: String,
    artist: String,
    album: String,
    codec: String,
    bit_depth: i64,
    sample_rate: i64,
    bitrate_kbps: i64,
    path: String,
    best: bool,
    kept: bool,
}

/// Looks for songs you own twice again (also runs after every scan). Returns (groups, hidden copies).
#[tauri::command(async)]
pub fn dupes_detect(state: State<'_, AppState>) -> Result<(i64, i64), String> {
    let conn = state.conn.lock().map_err(err)?;
    dupes::detect(&conn).map_err(err)
}

#[tauri::command(async)]
pub fn dupes_list(state: State<'_, AppState>) -> Result<Vec<Vec<CopyDto>>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let groups = dupes::list(&conn, 300).map_err(err)?;
    Ok(groups
        .into_iter()
        .map(|g| {
            g.into_iter()
                .map(|c| CopyDto {
                    track_id: c.track_id,
                    title: c.title,
                    artist: c.artist,
                    album: c.album,
                    codec: c.codec,
                    bit_depth: c.bit_depth,
                    sample_rate: c.sample_rate,
                    bitrate_kbps: c.bitrate_kbps,
                    path: c.path,
                    best: c.best,
                    kept: c.kept,
                })
                .collect()
        })
        .collect())
}

/// "Keep both": `keep` shows this extra copy in mixes again; false hides it.
#[tauri::command(async)]
pub fn dupes_keep(state: State<'_, AppState>, track_id: i64, keep: bool) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    dupes::keep(&conn, track_id, keep).map_err(err)
}

/// "Use this one": this copy becomes the one used for its song.
#[tauri::command(async)]
pub fn dupes_pin(state: State<'_, AppState>, track_id: i64) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    dupes::pin(&conn, track_id).map_err(err)
}

// ---------- storage ----------

fn dir_size(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    rd.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn db_bytes(db_path: &Path) -> u64 {
    let wal = db_path.with_file_name("echon.db-wal");
    file_size(db_path) + file_size(&wal)
}

/// Deletes the least recently made small covers until the folder is within `max_bytes`.
pub fn trim_cache(dir: &Path, max_bytes: u64) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut files: Vec<(std::time::SystemTime, u64, std::path::PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("thumb_"))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    let mut freed = 0;
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= len;
            freed += len;
        }
    }
    freed
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageDto {
    songs: i64,
    /// Echon's database (the library index, play history, fixes, lyrics, artist info)
    database_bytes: u64,
    /// covers fetched from the internet
    covers_bytes: u64,
    /// small pictures made for the album grids (can be deleted any time)
    cache_bytes: u64,
    lyrics_songs: i64,
    lyrics_bytes: i64,
    tempo_done: i64,
    hidden_copies: i64,
    /// lyrics still stored as plain text by Echon 1.0
    lyrics_unpacked: i64,
}

#[tauri::command(async)]
pub fn storage_report(state: State<'_, AppState>) -> Result<StorageDto, String> {
    let conn = state.conn.lock().map_err(err)?;
    let one = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
    Ok(StorageDto {
        songs: one("SELECT count(*) FROM tracks WHERE missing = 0"),
        database_bytes: db_bytes(&state.db_path),
        covers_bytes: dir_size(&state.covers_dir),
        cache_bytes: dir_size(&state.cache_dir),
        lyrics_songs: one("SELECT count(*) FROM lyrics"),
        lyrics_bytes: one("SELECT COALESCE(SUM(length(CAST(text AS BLOB))), 0) FROM lyrics"),
        tempo_done: one("SELECT count(*) FROM tempo"),
        hidden_copies: one("SELECT count(*) FROM dupes WHERE status = 'auto'"),
        lyrics_unpacked: one("SELECT count(*) FROM lyrics WHERE typeof(text) = 'text'"),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactDto {
    before: u64,
    after: u64,
    cache_freed: u64,
    lyrics_packed: usize,
}

/// "Make it smaller": compresses lyrics saved by 1.0, trims the picture cache to 300 MB and
/// compacts the database file. Nothing the person made or chose is touched.
#[tauri::command]
pub async fn compact_storage(state: State<'_, AppState>) -> Result<CompactDto, String> {
    let before = db_bytes(&state.db_path);
    let lyrics_packed = {
        let conn = state.conn.lock().map_err(err)?;
        lyrics::repack(&conn).map_err(err)?
    };
    let db_path = state.db_path.clone();
    let cache = state.cache_dir.clone();
    let cache_freed = tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<u64> {
        let conn = db::open(&db_path)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
        Ok(trim_cache(&cache, CACHE_LIMIT_BYTES))
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    Ok(CompactDto { before, after: db_bytes(&state.db_path), cache_freed, lyrics_packed })
}

// ---------- small switches and languages ----------

/// A setting kept with the library (see `settings` table); "" when it was never set.
#[tauri::command(async)]
pub fn get_setting(state: State<'_, AppState>, key: String) -> Result<String, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", [&key], |r| r.get::<_, String>(0))
        .unwrap_or_default())
}

#[tauri::command(async)]
pub fn set_setting(state: State<'_, AppState>, key: String, value: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    conn.execute(
        "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        echon_core::rusqlite::params![key, value],
    )
    .map_err(err)?;
    Ok(())
}

/// The language of an artist (English, Malayalam, Hindi, Tamil or Other) and whether it was set by hand.
#[tauri::command(async)]
pub fn artist_language(state: State<'_, AppState>, artist: String) -> Result<(String, bool), String> {
    let conn = state.conn.lock().map_err(err)?;
    let manual: bool = conn
        .query_row("SELECT manual FROM artist_lang WHERE key = ?1", [echon_core::library::artist_key(&artist)], |r| {
            r.get::<_, i64>(0)
        })
        .map(|m| m != 0)
        .unwrap_or(false);
    Ok((echon_core::lang::of_artist(&conn, &artist), manual))
}

/// `lang` = English | Malayalam | Hindi | Tamil | Other, or "Auto" to let Echon decide again.
#[tauri::command(async)]
pub fn set_artist_language(state: State<'_, AppState>, artist: String, lang: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    echon_core::lang::set_artist(&conn, &artist, &lang).map_err(err)
}

/// Looks at every artist and song again (also runs after every scan). Returns how many songs changed.
#[tauri::command(async)]
pub fn detect_languages(state: State<'_, AppState>) -> Result<usize, String> {
    let conn = state.conn.lock().map_err(err)?;
    echon_core::lang::detect(&conn).map_err(err)
}
