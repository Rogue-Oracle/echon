//! Online "similar artists" mixes.
//!
//! The internet (Deezer's free public data, no account) only supplies the NAMES of artists that
//! sound like one of yours. The songs always come from your own library: a mix holds some songs
//! of the artist itself plus songs of the similar artists you happen to own. The names are saved
//! in Echon's database for 14 days, so a mix still opens offline once it has been seen.

use super::{err, AppState};
use crate::coverfetch;
use crate::home::MixDto;
use anyhow::{anyhow, Result};
use echon_core::library::artist_key;
use echon_core::mixes;
use echon_core::rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

const FRESH_SECS: i64 = 14 * 24 * 3600;
/// A mix card appears only when the library holds at least this many songs by similar artists.
const MIN_OTHERS: usize = 15;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn read_cache(conn: &Connection, key: &str) -> Option<(Vec<String>, i64)> {
    conn.query_row("SELECT similar, fetched_at FROM similar_cache WHERE key = ?1", [key], |r| {
        let s: String = r.get(0)?;
        Ok((serde_json::from_str::<Vec<String>>(&s).unwrap_or_default(), r.get::<_, i64>(1)?))
    })
    .optional()
    .ok()
    .flatten()
}

fn write_cache(conn: &Connection, key: &str, name: &str, list: &[String]) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO similar_cache(key, name, similar, fetched_at) VALUES (?1, ?2, ?3, ?4)",
        params![key, name, serde_json::to_string(list)?, now()],
    )?;
    Ok(())
}

/// Deezer answers "quota exceeded" with a normal 200 reply that holds an error object.
/// Quota (code 4) is "busy, try later"; any other error just means "nothing here".
fn deezer_busy(v: &Value) -> Result<bool> {
    match v["error"]["code"].as_i64() {
        Some(4) => Err(anyhow!("server busy (quota exceeded)")),
        Some(_) => Ok(true),
        None => match v["error"]["message"].as_str() {
            Some(m) => Err(anyhow!("server busy ({m})")),
            None => Ok(false),
        },
    }
}

/// Asks Deezer which artists are similar to this one. An artist Deezer does not know gives an
/// empty list (remembered for 14 days like any other answer).
fn fetch_online(artist: &str) -> Result<Vec<String>> {
    let agent = coverfetch::agent();
    let want = artist_key(artist);
    let Some(v) = coverfetch::get_json(&agent, "https://api.deezer.com/search/artist", &[("q", artist), ("limit", "8")])?
    else {
        return Ok(vec![]);
    };
    if deezer_busy(&v)? {
        return Ok(vec![]);
    }
    let mut best: Option<i64> = None;
    let mut best_score = (0u8, 0i64);
    for it in v["data"].as_array().cloned().unwrap_or_default() {
        let n = it["name"].as_str().unwrap_or("");
        let score = if artist_key(n) == want {
            2
        } else if coverfetch::same_artist(n, artist) {
            1
        } else {
            0
        };
        let fans = it["nb_fan"].as_i64().unwrap_or(0);
        if score > 0 && (score, fans) > best_score {
            best_score = (score, fans);
            best = it["id"].as_i64();
        }
    }
    let Some(id) = best else { return Ok(vec![]) };
    let url = format!("https://api.deezer.com/artist/{id}/related");
    let Some(r) = coverfetch::get_json(&agent, &url, &[("limit", "50")])? else {
        return Ok(vec![]);
    };
    if deezer_busy(&r)? {
        return Ok(vec![]);
    }
    Ok(r["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["name"].as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default())
}

/// Names of artists similar to `artist`: from the saved answer when it is under 14 days old,
/// else from the internet. An old saved answer is still used when the internet cannot be reached.
pub fn similar_names(state: &AppState, artist: &str) -> Result<Vec<String>> {
    let key = artist_key(artist);
    let cached = {
        let conn = state.conn.lock().map_err(|e| anyhow!("{e}"))?;
        read_cache(&conn, &key)
    };
    if let Some((list, at)) = &cached {
        if now() - at < FRESH_SECS {
            return Ok(list.clone());
        }
    }
    match fetch_online(artist) {
        Ok(list) => {
            if let Ok(conn) = state.conn.lock() {
                let _ = write_cache(&conn, &key, artist, &list);
            }
            Ok(list)
        }
        Err(e) => match cached {
            Some((list, _)) => Ok(list),
            None => Err(e),
        },
    }
}

/// Song ids of a "Like <artist>" mix (a new random order each time).
pub fn similar_mix_ids(state: &AppState, seed: &str) -> Result<Vec<i64>, String> {
    let names = similar_names(state, seed).map_err(|e| {
        format!("Similar-artist mixes need the internet the first time ({e}). Echon keeps the answer afterwards.")
    })?;
    let conn = state.conn.lock().map_err(err)?;
    let ids = mixes::similar_ids(&conn, seed, &names).map_err(err)?;
    if ids.is_empty() {
        return Err("No songs found for this mix in your library.".to_string());
    }
    Ok(ids)
}

/// The online "Made for you" cards: one "Like <artist>" mix for each of your top artists whose
/// similar artists are in your library. Slow the first time (it asks the internet), so the
/// Home screen loads it after everything else and quietly shows nothing when offline.
#[tauri::command(async)]
pub fn similar_mixes(state: State<'_, AppState>) -> Result<Vec<MixDto>, String> {
    let seeds = {
        let conn = state.conn.lock().map_err(err)?;
        mixes::seed_artists(&conn, 3).map_err(err)?
    };
    let mut out = Vec::new();
    for seed in seeds {
        let Ok(names) = similar_names(&state, &seed) else { continue };
        let conn = state.conn.lock().map_err(err)?;
        let (own, others) = mixes::similar_parts(&conn, &seed, &names).map_err(err)?;
        if others.len() >= MIN_OTHERS {
            out.push(MixDto {
                kind: "similar".into(),
                key: seed.clone(),
                title: format!("Like {seed}"),
                reason: format!("Artists similar to {seed} that you own"),
                count: (own.len() + others.len()) as i64,
            });
        }
    }
    Ok(out)
}
