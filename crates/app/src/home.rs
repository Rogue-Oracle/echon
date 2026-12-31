//! Commands for the Home screen, genres, metadata fixes and the play log.
//! The data logic lives in `echon_core::{mixes, fixes}`; this file only moves it to the UI.

use super::{err, AppState};
use echon_core::{fixes, mixes};
use serde::Serialize;
use tauri::State;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MixDto {
    pub kind: String,
    pub key: String,
    pub title: String,
    pub reason: String,
    pub count: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfDto {
    dir: String,
    album: String,
    artist: String,
    cover_track_id: i64,
    badge: String,
}

#[derive(Serialize)]
pub struct GenreDto {
    name: String,
    tracks: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeDto {
    mixes: Vec<MixDto>,
    recent: Vec<ShelfDto>,
    recent_from_plays: bool,
    hires: Vec<ShelfDto>,
    genres: Vec<GenreDto>,
    fixes_pending: i64,
    fixes_applied: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FixDto {
    track_id: i64,
    field: String,
    old: Option<String>,
    new: String,
    reason: String,
    confidence: f64,
    status: String,
    auto: bool,
    title: String,
    artist: String,
    album: String,
}

fn shelf(s: mixes::Shelf) -> ShelfDto {
    ShelfDto { dir: s.dir, album: s.album, artist: s.artist, cover_track_id: s.cover_track_id, badge: s.badge }
}

#[tauri::command(async)]
pub fn home_data(state: State<'_, AppState>) -> Result<HomeDto, String> {
    let conn = state.conn.lock().map_err(err)?;
    let (recent_from_plays, recent) = mixes::recent_albums(&conn, 12).map_err(err)?;
    let (fixes_pending, fixes_applied) = fixes::summary(&conn).map_err(err)?;
    Ok(HomeDto {
        mixes: mixes::mixes(&conn)
            .map_err(err)?
            .into_iter()
            .map(|m| MixDto { kind: m.kind, key: m.key, title: m.title, reason: m.reason, count: m.count })
            .collect(),
        recent: recent.into_iter().map(shelf).collect(),
        recent_from_plays,
        hires: mixes::hires_albums(&conn, 12).map_err(err)?.into_iter().map(shelf).collect(),
        genres: mixes::genres(&conn)
            .map_err(err)?
            .into_iter()
            .take(14)
            .map(|g| GenreDto { name: g.name, tracks: g.tracks })
            .collect(),
        fixes_pending,
        fixes_applied,
    })
}

/// Song ids of a "Made for you" mix (a new random order each time).
#[tauri::command(async)]
pub fn mix_tracks(state: State<'_, AppState>, kind: String, key: String) -> Result<Vec<i64>, String> {
    if kind == "similar" {
        // needs the internet the first time (names of similar artists), then works from the cache
        return crate::similar::similar_mix_ids(&state, &key);
    }
    let conn = state.conn.lock().map_err(err)?;
    mixes::mix_ids(&conn, &kind, &key).map_err(err)
}

#[tauri::command(async)]
pub fn list_genres(state: State<'_, AppState>, lang: Option<String>) -> Result<Vec<GenreDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(mixes::genres_in(&conn, lang.as_deref().unwrap_or(""))
        .map_err(err)?
        .into_iter()
        .map(|g| GenreDto { name: g.name, tracks: g.tracks })
        .collect())
}

#[tauri::command(async)]
pub fn genre_track_ids(state: State<'_, AppState>, name: String, lang: Option<String>) -> Result<Vec<i64>, String> {
    let conn = state.conn.lock().map_err(err)?;
    mixes::genre_ids_in(&conn, &name, lang.as_deref().unwrap_or("")).map_err(err)
}

/// Counts one listen (the UI calls it after 20 seconds of a song).
#[tauri::command(async)]
pub fn log_play(state: State<'_, AppState>, track_id: i64) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    mixes::log_play(&conn, track_id).map_err(err)
}

#[tauri::command(async)]
pub fn list_fixes(state: State<'_, AppState>) -> Result<Vec<FixDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(fixes::list(&conn, 30000)
        .map_err(err)?
        .into_iter()
        .map(|f| FixDto {
            track_id: f.track_id,
            field: f.field,
            old: f.old,
            new: f.new,
            reason: f.reason,
            confidence: f.confidence,
            status: f.status,
            auto: f.auto,
            title: f.title,
            artist: f.artist,
            album: f.album,
        })
        .collect())
}

/// status: "applied" (approve) or "rejected" (use the original).
#[tauri::command(async)]
pub fn fix_set(state: State<'_, AppState>, track_id: i64, field: String, status: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(err)?;
    fixes::set_status(&conn, track_id, &field, &status).map_err(err)
}

#[tauri::command(async)]
pub fn fix_apply_all(state: State<'_, AppState>) -> Result<usize, String> {
    let conn = state.conn.lock().map_err(err)?;
    fixes::apply_all_pending(&conn).map_err(err)
}

/// Looks for fixes again (also runs after every scan). Returns how many wait for approval.
#[tauri::command(async)]
pub fn detect_fixes(state: State<'_, AppState>) -> Result<i64, String> {
    let conn = state.conn.lock().map_err(err)?;
    fixes::detect(&conn).map_err(err)
}
