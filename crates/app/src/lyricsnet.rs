//! Lyrics for the song that is playing.
//!
//! Timed lyrics come first. Order: a timed `.lrc` file or timed tag, then timed lyrics saved
//! earlier, then a timed lookup on LRCLIB (free, no account). Plain lyrics (from the song, or saved
//! earlier) are shown only when no timed version can be had. Found lyrics are kept in Echon's
//! database, never in your music folders. LRCLIB is not asked again for 30 days after it had
//! nothing timed.

use super::{err, AppState};
use crate::coverfetch;
use anyhow::Result;
use echon_core::artists::split_artists;
use echon_core::library;
use echon_core::lyrics::{self, Lyrics};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use tauri::State;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineDto {
    ms: i64,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricsDto {
    /// found | none | instrumental | offline
    status: String,
    source: String,
    synced: bool,
    lines: Vec<LineDto>,
    /// a short extra message for the screen
    note: String,
}

fn found(l: &Lyrics, note: &str) -> LyricsDto {
    LyricsDto {
        status: "found".into(),
        source: l.source.clone(),
        synced: l.synced,
        lines: l.lines.iter().map(|x| LineDto { ms: x.ms, text: x.text.clone() }).collect(),
        note: note.to_string(),
    }
}

fn empty(status: &str, note: &str) -> LyricsDto {
    LyricsDto { status: status.into(), source: String::new(), synced: false, lines: vec![], note: note.to_string() }
}

// ---------- cleaning names for the search ----------

fn strip_brackets(s: &str) -> String {
    let mut depth = 0i32;
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "03 - Tum Hi Ho" -> "Tum Hi Ho" (but "21 Guns" and "7 Rings" stay as they are).
fn strip_track_no(s: &str) -> String {
    let t = s.trim();
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 3 {
        let after = t[digits..].trim_start();
        if after.starts_with(|c: char| matches!(c, '.' | '-' | '_' | ')')) {
            let rest = after.trim_start_matches(|c: char| matches!(c, '.' | '-' | '_' | ')') || c.is_whitespace());
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    t.to_string()
}

fn clean_title(raw: &str) -> String {
    let t = strip_track_no(&strip_brackets(raw));
    if t.is_empty() {
        raw.trim().to_string()
    } else {
        t
    }
}

// ---------- LRCLIB ----------

struct Hit {
    synced: bool,
    instrumental: bool,
    text: String,
}

/// A reply is used only when it is this song: the title must match and the length must be
/// within 8 seconds (when both are known).
fn usable(v: &Value, title: &str, secs: Option<i64>) -> Option<Hit> {
    let t = v["trackName"].as_str().or_else(|| v["name"].as_str()).unwrap_or("");
    if !t.is_empty() && !coverfetch::same_title(t, title) {
        return None;
    }
    if let (Some(want), Some(got)) = (secs, v["duration"].as_f64()) {
        if (got - want as f64).abs() > 8.0 {
            return None;
        }
    }
    if v["instrumental"].as_bool() == Some(true) {
        return Some(Hit { synced: false, instrumental: true, text: String::new() });
    }
    if let Some(s) = v["syncedLyrics"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if lyrics::parse_lrc(s).is_some() {
            return Some(Hit { synced: true, instrumental: false, text: s.to_string() });
        }
    }
    let plain = v["plainLyrics"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    Some(Hit { synced: false, instrumental: false, text: plain.to_string() })
}

/// Asks LRCLIB. `Ok(None)` = it has nothing; `Err` = could not reach it (not remembered).
fn lrclib(artist: &str, title_raw: &str, album: &str, duration_ms: Option<i64>) -> Result<Option<Hit>> {
    let artist = artist.trim();
    if artist.is_empty() || artist.eq_ignore_ascii_case("unknown artist") {
        return Ok(None);
    }
    let agent = coverfetch::agent();
    let secs = duration_ms.map(|m| (m + 500) / 1000).filter(|s| *s > 0);
    let title = clean_title(title_raw);
    if title.is_empty() {
        return Ok(None);
    }
    // "Kumar Sanu, Alka Yagnik": try the whole credit, then the first singer
    let mut who: Vec<String> = Vec::new();
    for n in split_artists(artist).into_iter().take(2) {
        if !who.contains(&n) {
            who.push(n);
        }
    }
    let mut titles = vec![title.clone()];
    if !title_raw.trim().is_empty() && title_raw.trim() != title {
        titles.push(title_raw.trim().to_string());
    }

    let mut best: Option<Hit> = None;
    for name in &who {
        for t in &titles {
            let dur = secs.map(|s| s.to_string()).unwrap_or_default();
            let mut q: Vec<(&str, &str)> = vec![("artist_name", name.as_str()), ("track_name", t.as_str())];
            if !album.trim().is_empty() {
                q.push(("album_name", album.trim()));
            }
            if secs.is_some() {
                q.push(("duration", dur.as_str()));
            }
            if let Some(v) = coverfetch::get_json(&agent, "https://lrclib.net/api/get", &q)? {
                if let Some(h) = usable(&v, &title, secs) {
                    if h.synced || h.instrumental {
                        return Ok(Some(h));
                    }
                    if best.is_none() {
                        best = Some(h);
                    }
                }
            }
        }
    }
    // not found by exact name: a looser search, still held to the title, the artist and the length
    let primary = who.last().cloned().unwrap_or_default();
    if let Some(v) = coverfetch::get_json(
        &agent,
        "https://lrclib.net/api/search",
        &[("track_name", title.as_str()), ("artist_name", primary.as_str())],
    )? {
        if let Some(items) = v.as_array() {
            for it in items.iter().take(15) {
                let a = it["artistName"].as_str().unwrap_or("");
                if !who.iter().any(|n| coverfetch::same_artist(a, n)) {
                    continue;
                }
                if let Some(h) = usable(it, &title, secs) {
                    if h.synced || h.instrumental {
                        return Ok(Some(h));
                    }
                    if best.is_none() {
                        best = Some(h);
                    }
                }
            }
        }
    }
    Ok(best)
}

/// Lyrics of one song. `online`: the Settings switch for looking on the internet.
/// `force_online`: the person pressed "Look for timed lyrics online" (also when the song
/// already has plain lyrics, and even if the internet had nothing a while ago).
#[tauri::command(async)]
pub fn get_lyrics(state: State<'_, AppState>, track_id: i64, online: bool, force_online: bool) -> Result<LyricsDto, String> {
    let row = {
        let conn = state.conn.lock().map_err(err)?;
        library::track_by_id(&conn, track_id).map_err(err)?
    };
    let Some(row) = row else { return Ok(empty("none", "This song is no longer in the library.")) };

    let local = lyrics::local(Path::new(&row.path));
    if let Some(l) = local.as_ref().filter(|l| l.synced) {
        return Ok(found(l, ""));
    }
    let cached = {
        let conn = state.conn.lock().map_err(err)?;
        lyrics::cached(&conn, track_id).ok().flatten()
    };
    if let Some(c) = cached.as_ref().filter(|c| c.synced) {
        return Ok(found(c, ""));
    }
    // nothing timed on this computer: the plain text is only the fallback
    let plain = local.or(cached);
    if !force_online {
        if !online {
            return Ok(match &plain {
                Some(p) => found(p, ""),
                None => empty("none", "No lyrics in the song or next to it. Looking on the internet is switched off in Settings."),
            });
        }
        let missed = {
            let conn = state.conn.lock().map_err(err)?;
            lyrics::missed_recently(&conn, track_id)
        };
        if missed {
            return Ok(match &plain {
                Some(p) => found(p, ""),
                None => empty("none", "No lyrics were found for this song online. Echon looks again after 30 days."),
            });
        }
    }

    match lrclib(&row.artist, &row.title, &row.album, row.duration_ms) {
        Ok(hit) => {
            let conn = state.conn.lock().map_err(err)?;
            if let Some(h) = &hit {
                if h.synced {
                    let _ = lyrics::save(&conn, track_id, "LRCLIB", true, &h.text);
                    if let Some(l) = lyrics::from_text(&h.text, "LRCLIB") {
                        return Ok(found(&l, ""));
                    }
                }
            }
            // no timed version: keep what is already here before anything new from the internet
            if let Some(p) = &plain {
                let _ = lyrics::save_miss(&conn, track_id);
                return Ok(found(p, "No timed lyrics were found online."));
            }
            match hit {
                Some(h) if h.instrumental => Ok(empty("instrumental", "")),
                Some(h) => {
                    let _ = lyrics::save(&conn, track_id, "LRCLIB", false, &h.text);
                    let _ = lyrics::save_miss(&conn, track_id); // after save, which clears misses
                    match lyrics::from_text(&h.text, "LRCLIB") {
                        Some(l) => Ok(found(&l, "")),
                        None => Ok(empty("none", "The lyrics server sent an empty answer.")),
                    }
                }
                None => {
                    let _ = lyrics::save_miss(&conn, track_id);
                    Ok(empty("none", "No lyrics found for this song, on this computer or online."))
                }
            }
        }
        Err(e) => match plain {
            Some(p) => Ok(found(&p, "Could not reach the lyrics server.")),
            None => Ok(empty("offline", &format!("Could not reach the lyrics server ({e}). Echon will try again next time."))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_are_cleaned_for_the_search() {
        assert_eq!(clean_title("Tum Hi Ho (From \"Aashiqui 2\")"), "Tum Hi Ho");
        assert_eq!(clean_title("03 - Tum Hi Ho"), "Tum Hi Ho");
        assert_eq!(clean_title("07. Stan [Remastered]"), "Stan");
        assert_eq!(clean_title("21 Guns"), "21 Guns");
        assert_eq!(clean_title("7 Rings"), "7 Rings");
        assert_eq!(clean_title("1999"), "1999");
        assert_eq!(clean_title("(Intro)"), "(Intro)");
    }

    #[test]
    fn a_reply_must_be_this_song() {
        let ok = json!({"trackName":"Stan","duration":404.0,"instrumental":false,
            "plainLyrics":"words","syncedLyrics":"[00:01.00]words"});
        let h = usable(&ok, "Stan", Some(404)).unwrap();
        assert!(h.synced && !h.instrumental);
        // another song with a similar name
        assert!(usable(&json!({"trackName":"Different Song","duration":404.0,"plainLyrics":"x"}), "Stan", Some(404)).is_none());
        // same name, but a live version that is a minute longer
        assert!(usable(&json!({"trackName":"Stan","duration":470.0,"plainLyrics":"x"}), "Stan", Some(404)).is_none());
        // length unknown: the title alone decides
        assert!(usable(&json!({"trackName":"Stan","duration":470.0,"plainLyrics":"x"}), "Stan", None).is_some());
        // timed lyrics that are not really timed fall back to the plain text
        let h = usable(&json!({"trackName":"Stan","syncedLyrics":"not timed","plainLyrics":"plain words"}), "Stan", None).unwrap();
        assert!(!h.synced && h.text == "plain words");
        let i = usable(&json!({"trackName":"Stan","instrumental":true,"plainLyrics":null,"syncedLyrics":null}), "Stan", None).unwrap();
        assert!(i.instrumental);
        assert!(usable(&json!({"trackName":"Stan","plainLyrics":null,"syncedLyrics":null}), "Stan", None).is_none());
    }
}
