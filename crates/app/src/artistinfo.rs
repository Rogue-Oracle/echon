//! Artist search and the artist page.
//!
//! Songs and albums come from your own library. The most-played song titles and the photo come
//! from Deezer's free public API (no account) and are cached in Echon's database for 14 days, so
//! the page also opens offline. Popular songs are only ever songs you own: the online list is
//! matched against your files by title.

use super::{data_url, err, AppState};
use crate::{about, coverfetch};
use anyhow::{anyhow, Result};
use echon_core::artists;
use echon_core::library::artist_key;
use echon_core::rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

const FRESH_SECS: i64 = 14 * 24 * 3600;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistHitDto {
    name: String,
    tracks: i64,
    albums: i64,
    cover_track_id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistAlbumDto {
    dir: String,
    album: String,
    artist: String,
    year: Option<i64>,
    tracks: i64,
    cover_track_id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistPageDto {
    name: String,
    picture: Option<String>,
    fans: Option<i64>,
    songs: i64,
    albums: Vec<ArtistAlbumDto>,
    popular: Vec<i64>,
    /// online | mixed | plays | library
    popular_source: String,
    /// the internet could be asked (or a recent answer was cached)
    online: bool,
}

struct Info {
    top: Vec<String>,
    picture: Option<Vec<u8>>,
    fans: Option<i64>,
    fetched_at: i64,
}

fn read_cache(conn: &Connection, key: &str) -> Option<Info> {
    conn.query_row(
        "SELECT top, picture, fans, fetched_at FROM artist_cache WHERE key = ?1",
        [key],
        |r| {
            let top: String = r.get(0)?;
            Ok(Info {
                top: serde_json::from_str(&top).unwrap_or_default(),
                picture: r.get(1)?,
                fans: r.get(2)?,
                fetched_at: r.get(3)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn write_cache(conn: &Connection, key: &str, name: &str, info: &Info) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO artist_cache(key, name, picture, top, fans, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![key, name, info.picture, serde_json::to_string(&info.top)?, info.fans, info.fetched_at],
    )?;
    Ok(())
}

/// The photo is shown in a banner, so a 500 px JPEG is plenty: about 30 KB instead of 150 KB or more.
/// (Pictures saved by 1.0 are shrunk the next time they are refreshed.)
fn shrink_photo(bytes: Vec<u8>) -> Vec<u8> {
    let Ok(img) = image::load_from_memory(&bytes) else { return bytes };
    let small = image::DynamicImage::ImageRgb8(img.thumbnail(500, 500).to_rgb8());
    let mut out = std::io::Cursor::new(Vec::new());
    match small.write_to(&mut out, image::ImageFormat::Jpeg) {
        Ok(()) if out.get_ref().len() < bytes.len() => out.into_inner(),
        _ => bytes,
    }
}

/// Asks Deezer for the artist's photo and most-played songs. An artist Deezer does not know
/// gives an empty answer (remembered, so Echon does not ask again for 14 days).
fn fetch_online(artist: &str) -> Result<Info> {
    let agent = coverfetch::agent();
    let mut info = match fetch_deezer(artist) {
        Ok(i) => i,
        Err(e) => {
            // Deezer could not be reached: a photo from Wikipedia is still worth having
            return match wiki_photo(&agent, artist) {
                Ok(Some(bytes)) => Ok(Info { top: vec![], picture: Some(shrink_photo(bytes)), fans: None, fetched_at: now() }),
                _ => Err(e),
            };
        }
    };
    if info.picture.is_none() {
        // Deezer does not know many Malayalam, Tamil or Hindi artists: Wikipedia often has their picture
        if let Ok(Some(bytes)) = wiki_photo(&agent, artist) {
            info.picture = Some(shrink_photo(bytes));
        }
    }
    Ok(info)
}

/// The picture of the artist's Wikipedia article (found by searching the name; the title must be the
/// artist's own name).
fn wiki_photo(agent: &ureq::Agent, name: &str) -> Result<Option<Vec<u8>>> {
    let want = artist_key(name);
    let q = format!("{name} singer OR band OR musician OR rapper OR composer");
    let Some(v) = coverfetch::get_json(
        agent,
        "https://en.wikipedia.org/w/api.php",
        &[("action", "query"), ("list", "search"), ("srsearch", q.as_str()), ("srlimit", "5"), ("format", "json")],
    )?
    else {
        return Ok(None);
    };
    for hit in v["query"]["search"].as_array().cloned().unwrap_or_default() {
        let title = hit["title"].as_str().unwrap_or("");
        let base = title.split(" (").next().unwrap_or(title);
        if artist_key(base) != want && !coverfetch::same_artist(base, name) {
            continue;
        }
        let url = format!("https://en.wikipedia.org/api/rest_v1/page/summary/{}", about::encode_path(title));
        let Some(s) = coverfetch::get_json(agent, &url, &[])? else { continue };
        let Some(src) = s["thumbnail"]["source"].as_str() else { continue };
        let bigger = src.replacen("/320px-", "/500px-", 1);
        for u in [bigger.as_str(), src] {
            if let Ok(Some((bytes, _))) = coverfetch::get_image(agent, u) {
                return Ok(Some(bytes));
            }
        }
    }
    Ok(None)
}

fn fetch_deezer(artist: &str) -> Result<Info> {
    let agent = coverfetch::agent();
    let want = artist_key(artist);
    let mut info = Info { top: vec![], picture: None, fans: None, fetched_at: now() };
    let Some(v) = coverfetch::get_json(&agent, "https://api.deezer.com/search/artist", &[("q", artist), ("limit", "8")])?
    else {
        return Ok(info);
    };
    if let Some(m) = v["error"]["message"].as_str() {
        return Err(anyhow!("server busy ({m})"));
    }
    let items = v["data"].as_array().cloned().unwrap_or_default();
    // the exact name wins; otherwise a close name with the most fans
    let mut best = None;
    let mut best_score = (0u8, 0i64);
    for it in &items {
        let n = it["name"].as_str().unwrap_or("");
        let score = if artist_key(n) == want {
            2
        } else if coverfetch::same_artist(n, artist) {
            1
        } else {
            0
        };
        if score == 0 {
            continue;
        }
        let fans = it["nb_fan"].as_i64().unwrap_or(0);
        if (score, fans) > best_score {
            best_score = (score, fans);
            best = Some(it);
        }
    }
    let Some(it) = best else { return Ok(info) };
    info.fans = it["nb_fan"].as_i64();
    let id = it["id"].as_i64().unwrap_or(0);
    if id != 0 {
        let url = format!("https://api.deezer.com/artist/{id}/top");
        if let Some(t) = coverfetch::get_json(&agent, &url, &[("limit", "50")])? {
            if let Some(arr) = t["data"].as_array() {
                info.top = arr
                    .iter()
                    .filter_map(|x| x["title_short"].as_str().or_else(|| x["title"].as_str()).map(|s| s.to_string()))
                    .collect();
            }
        }
    }
    for key in ["picture_xl", "picture_big"] {
        if let Some(u) = it[key].as_str() {
            if let Ok(Some((bytes, _))) = coverfetch::get_image(&agent, u) {
                info.picture = Some(shrink_photo(bytes));
                break;
            }
        }
    }
    Ok(info)
}

#[tauri::command(async)]
pub fn search_artists(state: State<'_, AppState>, query: String) -> Result<Vec<ArtistHitDto>, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(artists::search(&conn, &query, 8)
        .map_err(err)?
        .into_iter()
        .map(|h| ArtistHitDto { name: h.name, tracks: h.tracks, albums: h.albums, cover_track_id: h.cover_track_id })
        .collect())
}

/// All songs of an artist in album order.
#[tauri::command(async)]
pub fn artist_song_ids(state: State<'_, AppState>, name: String) -> Result<Vec<i64>, String> {
    let conn = state.conn.lock().map_err(err)?;
    artists::song_ids(&conn, &name).map_err(err)
}

#[tauri::command]
pub async fn artist_page(state: State<'_, AppState>, artist: String) -> Result<ArtistPageDto, String> {
    let key = artist_key(&artist);
    let (songs, albums, cached) = {
        let conn = state.conn.lock().map_err(err)?;
        (
            artists::songs(&conn, &artist).map_err(err)?,
            artists::albums(&conn, &artist).map_err(err)?,
            read_cache(&conn, &key),
        )
    };
    // an answer without a photo is asked again after a day (not after 14 days)
    let fresh = cached
        .as_ref()
        .map_or(false, |c| now() - c.fetched_at < if c.picture.is_some() { FRESH_SECS } else { 24 * 3600 });
    let mut info = cached;
    let mut online = fresh;
    if !fresh {
        if let Ok(new) = fetch_online(&artist) {
            online = true;
            if let Ok(conn) = state.conn.lock() {
                let _ = write_cache(&conn, &key, &artist, &new);
            }
            info = Some(new);
        }
    }

    // popular = the online most-played titles that you own, in that order
    let mut popular: Vec<i64> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
    if let Some(i) = &info {
        for title in &i.top {
            let tk = coverfetch::title_key(title);
            if tk.is_empty() || used.contains(&tk) {
                continue;
            }
            // several copies of one song (album + greatest hits): take the one you play most
            let best = songs
                .iter()
                .filter(|s| coverfetch::same_title(&s.title, title))
                .max_by(|a, b| a.plays.cmp(&b.plays).then_with(|| b.id.cmp(&a.id)));
            if let Some(s) = best {
                used.insert(tk);
                used.insert(coverfetch::title_key(&s.title));
                popular.push(s.id);
            }
        }
    }
    let matched = popular.len();
    // then what you play most on this computer, then (if the list is still short) anything
    let mut rest: Vec<&artists::ArtistSong> =
        songs.iter().filter(|s| !used.contains(&coverfetch::title_key(&s.title))).collect();
    rest.sort_by(|a, b| b.plays.cmp(&a.plays).then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())));
    let mut had_plays = false;
    for s in &rest {
        let tk = coverfetch::title_key(&s.title);
        let want = s.plays > 0 || popular.len() < 5;
        if !want || used.contains(&tk) {
            continue;
        }
        if s.plays > 0 {
            had_plays = true;
        }
        used.insert(tk);
        popular.push(s.id);
        if popular.len() >= 20 {
            break;
        }
    }
    popular.truncate(20);
    let popular_source = if matched >= 5usize.min(songs.len()) && matched > 0 {
        "online"
    } else if matched > 0 {
        "mixed"
    } else if had_plays {
        "plays"
    } else {
        "library"
    };

    let (picture, fans) = match &info {
        Some(i) => (i.picture.as_deref().map(data_url), i.fans),
        None => (None, None),
    };
    Ok(ArtistPageDto {
        name: artist.clone(),
        picture,
        fans,
        songs: songs.len() as i64,
        albums: albums
            .into_iter()
            .map(|a| ArtistAlbumDto {
                dir: a.dir,
                album: a.album,
                artist: artist.clone(),
                year: a.year,
                tracks: a.tracks,
                cover_track_id: a.cover_track_id,
            })
            .collect(),
        popular,
        popular_source: popular_source.to_string(),
        online,
    })
}

/// The saved photo of an artist as a picture the page can show (None: not saved yet).
#[tauri::command(async)]
pub fn artist_photo(state: State<'_, AppState>, artist: String) -> Result<Option<String>, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(read_cache(&conn, &artist_key(&artist)).and_then(|i| i.picture).map(|b| data_url(&b)))
}

/// Artists (most songs first) that have no saved photo and were not asked in the last day.
pub(crate) fn artists_without_photo(conn: &Connection) -> Vec<String> {
    let Ok(entries) = echon_core::library::merged_album_entries(conn) else { return vec![] };
    let mut songs: std::collections::HashMap<String, (String, i64)> = std::collections::HashMap::new();
    for e in entries {
        let lower = e.artist.to_lowercase();
        if ["various artists", "unknown artist", "unknown", ""].contains(&lower.as_str()) {
            continue;
        }
        let x = songs.entry(artist_key(&e.artist)).or_insert((e.artist.clone(), 0));
        x.1 += e.tracks;
    }
    let mut have: HashSet<String> = HashSet::new();
    if let Ok(mut st) = conn.prepare("SELECT key FROM artist_cache WHERE picture IS NOT NULL OR fetched_at > ?1") {
        if let Ok(rows) = st.query_map([now() - 24 * 3600], |r| r.get::<_, String>(0)) {
            for k in rows.flatten() {
                have.insert(k);
            }
        }
    }
    let mut out: Vec<(String, i64)> = songs.into_iter().filter(|(k, _)| !have.contains(k)).map(|(_, v)| v).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.into_iter().map(|(n, _)| n).collect()
}

/// Asks the internet for one artist and saves the answer. True when a photo was found.
pub(crate) fn fetch_and_save(db_path: &std::path::Path, artist: &str) -> Result<bool> {
    let new = fetch_online(artist)?;
    let conn = echon_core::db::open(db_path)?;
    write_cache(&conn, &artist_key(artist), artist, &new)?;
    Ok(new.picture.is_some())
}
