// Hide the console window in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod analysis;
mod artistinfo;
mod coverfetch;
mod home;
mod langweb;
mod levels;
mod photos;
mod lyricsnet;
mod media;
mod similar;

use base64::Engine as _;
use echon_audio::output::list_output_devices;
use echon_audio::{parse_gain_db, Event, Player, QueueItem, Settings, SignalPath};
use echon_core::library::{self, TrackRow};
use echon_core::rusqlite::Connection;
use echon_core::{art, coverart, db, playlists, scanner};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

/// True while a song is playing (not paused). Background work (slow-song scan, cover search,
/// small covers) backs off while it is true so it cannot make the music stutter.
pub(crate) static PLAYING: AtomicBool = AtomicBool::new(false);

struct AppState {
    conn: Mutex<Connection>,
    db_path: PathBuf,
    cache_dir: PathBuf,
    /// Covers fetched from the internet live here (<app data>/covers), never next to the music.
    covers_dir: PathBuf,
    player: Player,
    scanning: AtomicBool,
    art_busy: AtomicBool,
    art_cancel: std::sync::Arc<AtomicBool>,
    tempo_busy: AtomicBool,
    tempo_cancel: AtomicBool,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// ---------- data sent to the UI ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackDto {
    id: i64,
    entry_id: Option<i64>,
    title: String,
    artist: String,
    album: String,
    badge: String,
    duration_ms: i64,
    track_no: Option<i64>,
    disc_no: Option<i64>,
}

fn track_dto(r: &TrackRow, entry_id: Option<i64>) -> TrackDto {
    TrackDto {
        id: r.id,
        entry_id,
        title: r.title.clone(),
        artist: r.artist.clone(),
        album: r.album.clone(),
        badge: r.badge(),
        duration_ms: r.duration_ms.unwrap_or(0),
        track_no: r.track_no.map(|n| n as i64),
        disc_no: r.disc_no.map(|n| n as i64),
    }
}

#[derive(Serialize)]
struct AlbumDto {
    artist: String,
    album: String,
    year: Option<i64>,
    tracks: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueEntry {
    uid: u64,
    track_id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumEntryDto {
    dir: String,
    album: String,
    artist: String,
    year: Option<i64>,
    tracks: i64,
    cover_track_id: i64,
    lang: String,
}

#[derive(Serialize)]
struct ArtistDto {
    artist: String,
    albums: i64,
    tracks: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceDto {
    name: String,
    is_default: bool,
}

#[derive(Serialize)]
struct PlaylistDto {
    id: i64,
    name: String,
    count: i64,
}

#[derive(Serialize, Clone)]
struct SignalDto {
    source: String,
    processing: Vec<String>,
    output: String,
    transparent: bool,
    bit_perfect: bool,
}

impl From<SignalPath> for SignalDto {
    fn from(s: SignalPath) -> Self {
        SignalDto {
            source: s.source,
            processing: s.processing,
            output: s.output,
            transparent: s.transparent,
            bit_perfect: s.bit_perfect,
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum PlayerEventDto {
    Track { uid: u64, signal: SignalDto },
    Signal { signal: SignalDto },
    Position { uid: u64, position_ms: u64, duration_ms: Option<u64> },
    Paused { paused: bool },
    Notice { message: String },
    Stopped,
    Ended,
    Error { message: String },
}

fn to_event(e: Event) -> PlayerEventDto {
    match e {
        Event::TrackStarted { uid, signal, .. } => {
            PlayerEventDto::Track { uid, signal: signal.into() }
        }
        Event::SignalChanged(signal) => PlayerEventDto::Signal { signal: signal.into() },
        Event::Position { uid, position_ms, duration_ms } => {
            PlayerEventDto::Position { uid, position_ms, duration_ms }
        }
        Event::Paused(paused) => PlayerEventDto::Paused { paused },
        Event::Notice(message) => PlayerEventDto::Notice { message },
        Event::Stopped => PlayerEventDto::Stopped,
        Event::QueueEnded => PlayerEventDto::Ended,
        Event::Error(message) => PlayerEventDto::Error { message },
    }
}

#[derive(Serialize, Clone)]
struct ScanDto {
    done: bool,
    message: String,
}

fn to_item(r: &TrackRow, uid: u64) -> QueueItem {
    QueueItem {
        uid,
        path: PathBuf::from(&r.path),
        title: r.title.clone(),
        artist: r.artist.clone(),
        album: r.album.clone(),
        duration_ms: r.duration_ms.map(|d| d.max(0) as u64),
        sample_rate: r.sample_rate,
        channels: r.channels.map(|c| c as u16),
        bit_depth: r.bit_depth,
        replaygain_track_db: r.rg_track_gain.as_deref().and_then(parse_gain_db),
        replaygain_album_db: r.rg_album_gain.as_deref().and_then(parse_gain_db),
        track_peak: r.rg_track_peak.as_deref().and_then(parse_peak),
        album_peak: r.rg_album_peak.as_deref().and_then(parse_peak),
    }
}

fn parse_peak(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0)
}

fn data_url(bytes: &[u8]) -> String {
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) { "image/png" } else { "image/jpeg" };
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

// ---------- library ----------

#[tauri::command(async)]
fn list_tracks(state: State<'_, AppState>, query: Option<String>) -> Result<Vec<TrackDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let q = query.unwrap_or_default();
    let res = if q.trim().is_empty() {
        library::list(&conn, 100_000)
    } else {
        library::search(&conn, &q, 5_000)
    };
    let rows = res.map_err(err)?;
    Ok(rows.iter().map(|r| track_dto(r, None)).collect())
}

#[tauri::command(async)]
fn list_albums(state: State<'_, AppState>) -> Result<Vec<AlbumDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::albums(&conn).map_err(err)?;
    Ok(rows
        .into_iter()
        .map(|a| AlbumDto { artist: a.artist, album: a.album, year: a.year, tracks: a.tracks })
        .collect())
}

#[tauri::command(async)]
fn album_tracks(
    state: State<'_, AppState>,
    artist: String,
    album: String,
) -> Result<Vec<TrackDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::album_tracks(&conn, &artist, &album).map_err(err)?;
    Ok(rows.iter().map(|r| track_dto(r, None)).collect())
}

/// Search the internet for covers of albums that have none (existing art is never replaced).
/// Results are saved in the app-data covers folder; music files and folders are not touched.
#[tauri::command]
fn find_missing_art(app: AppHandle, state: State<'_, AppState>, force: bool) -> Result<(), String> {
    if state.art_busy.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let db_path = state.db_path.clone();
    let covers = state.covers_dir.clone();
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        coverfetch::run_job(&app, &db_path, &covers, force, &state.art_cancel);
        state.art_busy.store(false, Ordering::SeqCst);
    });
    Ok(())
}

#[tauri::command]
fn cancel_art_search(state: State<'_, AppState>) {
    state.art_cancel.store(true, Ordering::SeqCst);
}

/// One line per album: found / not found (with the exact reason) / skipped / already had art.
#[tauri::command(async)]
fn art_report(state: State<'_, AppState>) -> Result<Vec<coverfetch::ArtRow>, String> {
    let conn = state.conn.lock().map_err(err)?;
    coverfetch::report(&conn).map_err(err)
}

/// Search again for one album, optionally under a different artist / album name.
#[tauri::command]
async fn retry_art(
    state: State<'_, AppState>,
    dir: String,
    album: String,
    artist: String,
    search_artist: Option<String>,
    search_album: Option<String>,
) -> Result<String, String> {
    let db_path = state.db_path.clone();
    let covers = state.covers_dir.clone();
    let sa = search_artist.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| artist.clone());
    let sb = search_album.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| album.clone());
    let msg = tauri::async_runtime::spawn_blocking(move || {
        coverfetch::retry_one(&db_path, &covers, &dir, &album, &artist, &sa, &sb)
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    Ok(msg)
}

/// Let the user pick a picture file for an album; it is copied into the covers folder.
#[tauri::command]
async fn set_album_art(
    state: State<'_, AppState>,
    dir: String,
    album: String,
    artist: String,
) -> Result<bool, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose a cover picture")
            .add_filter("Pictures", &["jpg", "jpeg", "png", "webp", "bmp", "gif"])
            .pick_file()
    })
    .await
    .map_err(err)?;
    let Some(file) = picked else { return Ok(false) };
    let bytes = std::fs::read(&file).map_err(err)?;
    let conn = state.conn.lock().map_err(err)?;
    coverfetch::store_manual(&conn, &state.covers_dir, &dir, &album, &artist, bytes).map_err(err)?;
    Ok(true)
}

/// All track ids in browsing order (artist -> album -> track), optionally filtered
/// by a search. The UI pages through them with `get_tracks`.
#[tauri::command(async)]
fn list_track_ids(state: State<'_, AppState>, query: Option<String>) -> Result<Vec<i64>, String> {
    let conn = state.conn.lock().map_err(err)?;
    library::ids(&conn, &query.unwrap_or_default()).map_err(err)
}

/// The Songs page: ids that pass the filters, in the chosen order.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct SongsFilterDto {
    query: String,
    artist: String,
    genre: String,
    year: String,
    quality: String,
    sort: String,
    lang: String,
}

#[tauri::command(async)]
fn songs_page_ids(state: State<'_, AppState>, filter: SongsFilterDto) -> Result<Vec<i64>, String> {
    let conn = state.conn.lock().map_err(err)?;
    echon_core::songs::ids(
        &conn,
        &echon_core::songs::Filter {
            query: filter.query,
            artist: filter.artist,
            genre: filter.genre,
            year: filter.year,
            quality: filter.quality,
            sort: filter.sort,
            lang: filter.lang,
        },
    )
    .map_err(err)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SongsFacetsDto {
    genres: Vec<(String, i64)>,
    years: Vec<(i64, i64)>,
    hires: i64,
    lossless: i64,
    cd: i64,
    lossy: i64,
    artists: Vec<String>,
}

/// What the Songs page filter menus offer (genres, years, quality counts, artist names).
#[tauri::command(async)]
fn songs_page_facets(state: State<'_, AppState>) -> Result<SongsFacetsDto, String> {
    let conn = state.conn.lock().map_err(err)?;
    let f = echon_core::songs::facets(&conn).map_err(err)?;
    Ok(SongsFacetsDto {
        genres: f.genres,
        years: f.years,
        hires: f.hires,
        lossless: f.lossless,
        cd: f.cd,
        lossy: f.lossy,
        artists: f.artists,
    })
}

/// Rows for ids, same order; null where the track no longer exists.
#[tauri::command(async)]
fn get_tracks(state: State<'_, AppState>, ids: Vec<i64>) -> Result<Vec<Option<TrackDto>>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::by_ids(&conn, &ids).map_err(err)?;
    Ok(rows.iter().map(|r| r.as_ref().map(|r| track_dto(r, None))).collect())
}

/// Albums for the file-explorer style library, sorted by artist then year.
#[tauri::command(async)]
fn list_album_entries(state: State<'_, AppState>) -> Result<Vec<AlbumEntryDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::merged_album_entries(&conn).map_err(err)?;
    Ok(rows
        .into_iter()
        .map(|a| AlbumEntryDto {
            dir: a.dir,
            album: a.album,
            artist: a.artist,
            year: a.year,
            tracks: a.tracks,
            cover_track_id: a.cover_track_id,
            lang: a.lang,
        })
        .collect())
}

#[tauri::command(async)]
fn album_entry_tracks(
    state: State<'_, AppState>,
    dir: String,
    album: String,
) -> Result<Vec<TrackDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    // spelling variants of the same album are shown (and played) as one album
    let rows = library::album_group_tracks(&conn, &dir, &album).map_err(err)?;
    Ok(rows.iter().map(|r| track_dto(r, None)).collect())
}

/// Small cover image (cached on disk) so album grids stay light.
#[tauri::command]
async fn thumb(state: State<'_, AppState>, track_id: i64, size: u32) -> Result<Option<String>, String> {
    let (path, fallback) = {
        let conn = state.conn.lock().map_err(err)?;
        let Some(row) = library::track_by_id(&conn, track_id).map_err(err)? else {
            return Ok(None);
        };
        let fb = assigned_art(&conn, &row);
        (row.path, fb)
    };
    let cache_dir = state.cache_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // while music plays only one cover is read from the disk at a time
        let _gate = if PLAYING.load(Ordering::Relaxed) { Some(THUMB_GATE.lock().unwrap_or_else(|e| e.into_inner())) } else { None };
        let cache_file = cache_dir.join(art::thumb_name(Path::new(&path), fallback.as_deref(), size));
        make_thumb(&path, fallback, &cache_file, size)
    })
        .await
        .map_err(err)
}

/// The cover fetched from the internet for this song's album, if one was saved.
fn assigned_art(conn: &Connection, row: &TrackRow) -> Option<PathBuf> {
    let dir = library::parent_dir(&row.path);
    let album = library::effective_album(&row.path, &row.album);
    coverart::art_path(conn, &dir, &album).ok().flatten().map(PathBuf::from)
}

/// The picture that already exists (file / folder) unless it is tiny and a better cover
/// was fetched from the internet; then the fetched one.
fn pick_cover(local: Option<Vec<u8>>, fetched: Option<PathBuf>) -> Option<Vec<u8>> {
    let fetched_bytes = || fetched.as_ref().and_then(|p| std::fs::read(p).ok());
    match local {
        Some(bytes) => {
            let big_enough = image::load_from_memory(&bytes)
                .map(|i| i.width().min(i.height()) >= coverfetch::MIN_SIDE)
                .unwrap_or(false);
            if big_enough {
                Some(bytes)
            } else {
                fetched_bytes().or(Some(bytes))
            }
        }
        None => fetched_bytes(),
    }
}

static THUMB_GATE: Mutex<()> = Mutex::new(());

fn make_thumb(path: &str, fallback: Option<PathBuf>, cache: &Path, size: u32) -> Option<String> {
    if let Ok(bytes) = std::fs::read(cache) {
        return Some(data_url(&bytes));
    }
    let raw = pick_cover(art::cover_for(Path::new(path)), fallback)?;
    let img = image::load_from_memory(&raw).ok()?;
    let small = image::DynamicImage::ImageRgb8(img.thumbnail(size, size).to_rgb8());
    let mut out = std::io::Cursor::new(Vec::new());
    // quality 72 looks the same at this size and saves about a third of the space
    small
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 72))
        .ok()?;
    let bytes = out.into_inner();
    let _ = std::fs::write(cache, &bytes);
    Some(data_url(&bytes))
}

#[tauri::command(async)]
fn list_artists(state: State<'_, AppState>) -> Result<Vec<ArtistDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::artists(&conn).map_err(err)?;
    Ok(rows
        .into_iter()
        .map(|a| ArtistDto { artist: a.artist, albums: a.albums, tracks: a.tracks })
        .collect())
}

#[tauri::command(async)]
fn artist_tracks(state: State<'_, AppState>, artist: String) -> Result<Vec<TrackDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = library::artist_tracks(&conn, &artist).map_err(err)?;
    Ok(rows.iter().map(|r| track_dto(r, None)).collect())
}

#[tauri::command(async)]
fn cover(state: State<'_, AppState>, track_id: i64) -> Result<Option<String>, String> {
    let (path, fallback) = {
        let conn = state.conn.lock().map_err(err)?;
        let Some(row) = library::track_by_id(&conn, track_id).map_err(err)? else {
            return Ok(None);
        };
        let fb = assigned_art(&conn, &row);
        (row.path, fb)
    };
    // art already in the file or its folder first, then a cover fetched from the internet
    let bytes = pick_cover(art::cover_for(Path::new(&path)), fallback);
    Ok(bytes.map(|b| data_url(&b)))
}

#[tauri::command(async)]
fn list_folders(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let conn = state.conn.lock().map_err(err)?;
    library::folders(&conn).map_err(err)
}

#[tauri::command]
async fn add_folder(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new().set_title("Choose your music folder").pick_folder()
    })
    .await
    .map_err(err)?;
    let Some(dir) = picked else { return Ok(None) };
    let dir = dir.to_string_lossy().into_owned();
    let conn = state.conn.lock().map_err(err)?;
    library::add_folder(&conn, &dir).map_err(err)?;
    Ok(Some(dir))
}

#[tauri::command(async)]
fn remove_folder(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    library::remove_folder(&conn, &path).map_err(err)
}

#[derive(serde::Serialize)]
struct Problems {
    missing: Vec<(String, String, String)>,
    errors: Vec<(String, String)>,
}

#[tauri::command(async)]
fn library_problems(state: State<'_, AppState>) -> Result<Problems, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(Problems {
        missing: library::missing_songs(&conn).map_err(err)?,
        errors: library::scan_problems(&conn).map_err(err)?,
    })
}

#[tauri::command(async)]
fn forget_missing(state: State<'_, AppState>) -> Result<usize, String> {
    let conn = state.conn.lock().map_err(err)?;
    library::forget_missing(&conn).map_err(err)
}

#[tauri::command(async)]
fn rescan(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.scanning.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let folders = {
        let conn = state.conn.lock().map_err(err)?;
        library::folders(&conn).map_err(err)?
    };
    let db_path = state.db_path.clone();
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<String> {
            let mut conn = db::open(&db_path)?;
            let mut changed = 0usize;
            let mut offset = 0usize;
            for f in folders {
                let root = PathBuf::from(&f);
                if !root.exists() {
                    continue; // drive unplugged: keep its tracks indexed
                }
                let base = offset;
                let report = scanner::scan(&mut conn, &root, |n, _| {
                    if n % 50 == 0 {
                        let _ = app.emit(
                            "scan",
                            ScanDto { done: false, message: format!("Scanning… {} files", base + n) },
                        );
                    }
                })?;
                offset += report.seen;
                changed += report.added + report.updated + report.removed;
            }
            // metadata fixes are found after every scan (they are saved in Echon's database only)
            let _ = echon_core::fixes::detect(&conn);
            // songs owned twice are found after the fixes (they use the cleaned-up titles)
            let _ = echon_core::dupes::detect(&conn);
            // the language of artists and songs (for the language filters)
            let _ = echon_core::lang::detect(&conn);
            Ok(format!("Library up to date ({offset} files, {changed} changes)"))
        })();
        let message = match result {
            Ok(m) => m,
            Err(e) => format!("Scan failed: {e:#}"),
        };
        let _ = app.emit("scan", ScanDto { done: true, message });
        app.state::<AppState>().scanning.store(false, Ordering::SeqCst);
        // then the slow-song scan continues where it stopped (it does nothing when all is done)
        analysis::start_tempo(&app);
        // and the languages of new artists are looked up on the internet
        langweb::start(&app);
        photos::start(&app);
    });
    Ok(())
}

// ---------- playlists ----------

#[tauri::command(async)]
fn list_playlists(state: State<'_, AppState>) -> Result<Vec<PlaylistDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = playlists::list(&conn).map_err(err)?;
    Ok(rows.into_iter().map(|p| PlaylistDto { id: p.id, name: p.name, count: p.count }).collect())
}

#[tauri::command(async)]
fn create_playlist(state: State<'_, AppState>, name: String) -> Result<i64, String> {
    let conn = state.conn.lock().map_err(err)?;
    playlists::create(&conn, &name).map_err(err)
}

#[tauri::command(async)]
fn rename_playlist(state: State<'_, AppState>, id: i64, name: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    playlists::rename(&conn, id, &name).map_err(err)
}

#[tauri::command(async)]
fn delete_playlist(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    playlists::delete(&conn, id).map_err(err)
}

#[tauri::command(async)]
fn playlist_tracks(state: State<'_, AppState>, id: i64) -> Result<Vec<TrackDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    let rows = playlists::tracks(&conn, id).map_err(err)?;
    Ok(rows.iter().map(|(entry, r)| track_dto(r, Some(*entry))).collect())
}

#[tauri::command(async)]
fn add_to_playlist(
    state: State<'_, AppState>,
    playlist_id: i64,
    track_ids: Vec<i64>,
) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    playlists::add_tracks(&conn, playlist_id, &track_ids).map_err(err)
}

#[tauri::command(async)]
fn remove_from_playlist(state: State<'_, AppState>, entry_id: i64) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    playlists::remove_entry(&conn, entry_id).map_err(err)
}

// ---------- playback ----------

/// `track_ids` is the queue in order (an album, a playlist, or the song list);
/// `index` is where to start. Next/Previous then walk that queue.
fn build_queue(
    state: &State<'_, AppState>,
    entries: &[QueueEntry],
    index: usize,
) -> Result<(Vec<QueueItem>, usize), String> {
    let mut items = Vec::with_capacity(entries.len());
    let mut start = 0usize;
    {
        let conn = state.conn.lock().map_err(err)?;
        for (i, e) in entries.iter().enumerate() {
            if let Some(row) = library::track_by_id(&conn, e.track_id).map_err(err)? {
                if i < index {
                    start = items.len() + 1;
                }
                items.push(to_item(&row, e.uid));
            }
        }
    }
    if start >= items.len() {
        start = 0;
    }
    Ok((items, start))
}

/// Puts last run's queue back, paused. Returns the uids kept: songs now missing are left out.
#[tauri::command(async)]
fn restore_queue(
    state: State<'_, AppState>,
    mut entries: Vec<QueueEntry>,
    index: usize,
    mut ms: u64,
) -> Result<Vec<u64>, String> {
    let current = entries.get(index).map(|e| e.uid);
    let mut at = index;
    {
        let conn = state.conn.lock().map_err(err)?;
        let mut i = 0;
        let mut kept = Vec::with_capacity(entries.len());
        for e in entries.drain(..) {
            if library::is_present(&conn, e.track_id).map_err(err)? {
                kept.push(e);
            } else if i < index {
                at = at.saturating_sub(1);
            }
            i += 1;
        }
        entries = kept;
    }
    at = at.min(entries.len().saturating_sub(1));
    if entries.get(at).map(|e| e.uid) != current {
        ms = 0; // the current song is gone: start the next one from the beginning
    }
    let uids = entries.iter().map(|e| e.uid).collect();
    let (items, start) = build_queue(&state, &entries, at)?;
    state.player.load(items, start, ms);
    Ok(uids)
}

#[tauri::command(async)]
fn play(state: State<'_, AppState>, entries: Vec<QueueEntry>, index: usize) -> Result<(), String> {
    let (items, start) = build_queue(&state, &entries, index)?;
    state.player.play(items, start);
    Ok(())
}

/// Add one song to the playing queue (after `after_uid`). The sound is not interrupted.
#[tauri::command(async)]
fn queue_insert(
    state: State<'_, AppState>,
    after_uid: Option<u64>,
    uid: u64,
    track_id: i64,
) -> Result<(), String> {
    let row = {
        let conn = state.conn.lock().map_err(err)?;
        library::track_by_id(&conn, track_id).map_err(err)?
    };
    if let Some(row) = row {
        state.player.queue_insert(after_uid, to_item(&row, uid));
    }
    Ok(())
}

#[tauri::command]
fn queue_remove(state: State<'_, AppState>, uid: u64) {
    state.player.queue_remove(uid);
}

/// Reorder the queue (shuffle, drag and drop) without interrupting the sound.
#[tauri::command]
fn queue_order(state: State<'_, AppState>, uids: Vec<u64>) {
    state.player.queue_order(uids);
}

/// 0 = off, 1 = repeat all, 2 = repeat one.
#[tauri::command]
fn set_repeat(state: State<'_, AppState>, mode: u8) {
    state.player.set_repeat(mode);
}

#[tauri::command]
async fn list_devices() -> Vec<DeviceDto> {
    list_output_devices()
        .into_iter()
        .map(|d| DeviceDto { name: d.name, is_default: d.is_default })
        .collect()
}

/// `None` = follow the Windows default output (switches when a headset connects).
#[tauri::command]
fn set_device(state: State<'_, AppState>, name: Option<String>) {
    state.player.set_device(name);
}

#[tauri::command]
fn toggle_pause(state: State<'_, AppState>) {
    state.player.toggle_pause();
}

#[tauri::command]
fn next_track(state: State<'_, AppState>) {
    state.player.next();
}

#[tauri::command]
fn prev_track(state: State<'_, AppState>) {
    state.player.prev();
}

#[tauri::command]
fn stop(state: State<'_, AppState>) {
    state.player.stop();
}

#[tauri::command]
fn seek(state: State<'_, AppState>, ms: u64) {
    state.player.seek_ms(ms);
}

#[tauri::command]
fn set_volume(state: State<'_, AppState>, volume: f32) {
    state.player.set_volume(volume);
}

/// 0 = off, 1 = track gain, 2 = album gain.
#[tauri::command]
fn set_replaygain_mode(state: State<'_, AppState>, mode: u8) {
    state.player.set_replaygain_mode(mode);
}

/// True when this build contains the WASAPI exclusive-mode backend.
#[tauri::command]
fn exclusive_available() -> bool {
    echon_audio::exclusive::AVAILABLE
}

#[tauri::command]
fn set_exclusive(state: State<'_, AppState>, on: bool) {
    state.player.set_exclusive(on);
}

#[tauri::command]
fn set_lock_volume(state: State<'_, AppState>, on: bool) {
    state.player.set_lock_volume(on);
}

#[tauri::command]
fn set_buffer_ms(state: State<'_, AppState>, ms: u32) {
    state.player.set_buffer_ms(ms);
}

/// Sends engine events to the UI and mirrors them to the OS media controls.
fn forward_events(
    rx: std::sync::mpsc::Receiver<Event>,
    app: AppHandle,
    media_tx: Sender<media::MediaMsg>,
) {
    let mut paused = false;
    let mut last_pos = 0u64;
    let mut last_sec = u64::MAX;
    while let Ok(ev) = rx.recv() {
        match &ev {
            Event::TrackStarted { title, artist, album, duration_ms, .. } => {
                paused = false;
                PLAYING.store(true, Ordering::Relaxed);
                last_sec = u64::MAX;
                let _ = media_tx.send(media::MediaMsg::Track {
                    title: title.clone(),
                    artist: artist.clone(),
                    album: album.clone(),
                    duration_ms: *duration_ms,
                });
            }
            Event::Position { position_ms, .. } => {
                last_pos = *position_ms;
                let sec = last_pos / 1000;
                if !paused && sec != last_sec {
                    last_sec = sec;
                    let _ = media_tx.send(media::MediaMsg::Playing { pos_ms: last_pos });
                }
            }
            Event::Paused(p) => {
                paused = *p;
                PLAYING.store(!*p, Ordering::Relaxed);
                let _ = media_tx.send(if paused {
                    media::MediaMsg::Paused { pos_ms: last_pos }
                } else {
                    media::MediaMsg::Playing { pos_ms: last_pos }
                });
            }
            Event::Stopped | Event::QueueEnded => {
                paused = false;
                PLAYING.store(false, Ordering::Relaxed);
                let _ = media_tx.send(media::MediaMsg::Stopped);
            }
            _ => {}
        }
        let _ = app.emit("player", to_event(ev));
    }
}

/// Asks the user to update when GitHub has a newer release. Says nothing when offline.
async fn check_for_update(app: AppHandle) {
    let Ok(updater) = app.updater() else { return };
    let Ok(Some(update)) = updater.check().await else { return };
    let answer = rfd::AsyncMessageDialog::new()
        .set_title("Update available")
        .set_description(format!(
            "Echon {} is available. Update now?\nEchon will close while it installs.",
            update.version
        ))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show()
        .await;
    if answer != rfd::MessageDialogResult::Yes {
        return;
    }
    if let Err(e) = update.download_and_install(|_, _| {}, || {}).await {
        rfd::AsyncMessageDialog::new()
            .set_title("Update failed")
            .set_description(e.to_string())
            .show()
            .await;
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            tauri::async_runtime::spawn(check_for_update(app.handle().clone()));
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let db_path = dir.join("echon.db");
            let cache_dir = app.path().app_cache_dir()?;
            std::fs::create_dir_all(&cache_dir)?;
            let covers_dir = dir.join("covers");
            std::fs::create_dir_all(&covers_dir)?;
            let conn = db::open(&db_path)?;

            let (player, rx) = Player::spawn(Settings::default());
            app.manage(AppState {
                conn: Mutex::new(conn),
                db_path,
                cache_dir,
                covers_dir,
                player,
                scanning: AtomicBool::new(false),
                art_busy: AtomicBool::new(false),
                art_cancel: Default::default(),
                tempo_busy: AtomicBool::new(false),
                tempo_cancel: AtomicBool::new(false),
            });
            // lyrics saved by 1.0 as plain text are compressed once; the picture cache stays small
            if let Ok(conn) = app.state::<AppState>().conn.lock() {
                let _ = echon_core::lyrics::repack(&conn);
            }
            // languages and picture fingerprints of a library scanned by 1.0 (quiet background work)
            analysis::start_background(app.handle(), false);
            langweb::start(app.handle());
            photos::start(app.handle());
            let cache_for_trim = app.state::<AppState>().cache_dir.clone();
            std::thread::spawn(move || {
                analysis::trim_cache(&cache_for_trim, analysis::CACHE_LIMIT_BYTES);
            });

            // Native window handle: Windows needs it for the media-key integration.
            #[cfg(windows)]
            let hwnd: Option<usize> = app
                .get_webview_window("main")
                .and_then(|w| w.hwnd().ok())
                .map(|h| h.0 as usize);
            #[cfg(not(windows))]
            let hwnd: Option<usize> = None;
            let media_tx = media::start(app.handle().clone(), hwnd);

            let handle = app.handle().clone();
            std::thread::spawn(move || forward_events(rx, handle, media_tx));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_tracks,
            list_albums,
            album_tracks,
            list_artists,
            artist_tracks,
            list_track_ids,
            find_missing_art,
            cancel_art_search,
            art_report,
            retry_art,
            set_album_art,
            get_tracks,
            list_album_entries,
            album_entry_tracks,
            thumb,
            cover,
            list_folders,
            add_folder,
            remove_folder,
            rescan,
            library_problems,
            forget_missing,
            list_playlists,
            create_playlist,
            rename_playlist,
            delete_playlist,
            playlist_tracks,
            add_to_playlist,
            remove_from_playlist,
            play,
            toggle_pause,
            next_track,
            prev_track,
            stop,
            seek,
            set_volume,
            set_replaygain_mode,
            exclusive_available,
            set_exclusive,
            set_lock_volume,
            set_buffer_ms,
            queue_insert,
            restore_queue,
            queue_remove,
            queue_order,
            set_repeat,
            list_devices,
            set_device,
            home::home_data,
            home::mix_tracks,
            home::list_genres,
            home::genre_track_ids,
            home::log_play,
            home::list_fixes,
            home::fix_set,
            home::fix_apply_all,
            home::detect_fixes,
            artistinfo::search_artists,
            artistinfo::artist_song_ids,
            artistinfo::artist_page,
            about::artist_about,
            analysis::tempo_start,
            analysis::tempo_stop,
            analysis::tempo_status,
            analysis::dupes_detect,
            analysis::dupes_list,
            analysis::dupes_keep,
            analysis::dupes_pin,
            analysis::storage_report,
            analysis::get_setting,
            analysis::set_setting,
            analysis::artist_language,
            analysis::set_artist_language,
            analysis::detect_languages,
            langweb::start_lang_web,
            langweb::stop_lang_web,
            langweb::lang_web_status,
            langweb::rescan_unsure_langs,
            langweb::unsure_lang_count,
            levels::audio_levels,
            photos::start_photos,
            photos::stop_photos,
            photos::photos_status,
            artistinfo::artist_photo,
            analysis::compact_storage,
            similar::similar_mixes,
            lyricsnet::get_lyrics,
            songs_page_ids,
            songs_page_facets,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Echon");
}
