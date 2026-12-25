//! Artist bio, band members and a few facts for the artist page (Echon 1.1).
//!
//! Sources, all free and without an account:
//!   * MusicBrainz: kind (band / person), when and where, genres, other names, band members
//!   * Wikipedia (found through MusicBrainz's link, or Wikidata): the first few sentences as the bio
//! The answer is saved in Echon's database as one small compressed value per artist (about 1 KB),
//! only for artists whose page you open, and used for 60 days (a "nothing found" for 7), so the
//! page still shows it offline.

use super::{err, AppState};
use crate::coverfetch;
use anyhow::Result;
use echon_core::library::artist_key;
use echon_core::pack;
use echon_core::rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

const FRESH_SECS: i64 = 60 * 24 * 3600;
const MISS_SECS: i64 = 7 * 24 * 3600;
const MAX_BIO: usize = 650;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub name: String,
    /// "1996 to now", "1996 to 2005", "" when unknown
    pub years: String,
    pub current: bool,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct About {
    /// false: the internet knew nothing about this artist (remembered for a week)
    pub found: bool,
    /// "Group" | "Person" | ""
    pub kind: String,
    pub bio: String,
    /// where the bio comes from, e.g. "Wikipedia"
    pub bio_source: String,
    pub members: Vec<Member>,
    pub facts: Vec<String>,
}

pub(crate) fn encode_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.replace(' ', "_").bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn year(s: &str) -> Option<&str> {
    let y = s.get(0..4)?;
    if y.chars().all(|c| c.is_ascii_digit()) {
        Some(y)
    } else {
        None
    }
}

/// The first sentences of a text, at most `MAX_BIO` characters, never cut in the middle of one.
fn first_sentences(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut start = 0;
    let mut sentences = 0;
    for i in 0..chars.len() {
        let end_mark = matches!(chars[i], '.' | '!' | '?');
        let boundary = end_mark
            && (i + 1 == chars.len()
                || (chars[i + 1] == ' ' && chars.get(i + 2).map_or(true, |c| c.is_uppercase() || c.is_ascii_digit() || *c == '"')));
        // "St." / "Dr." / one-letter initials are not the end of a sentence
        let word_start = chars[start..=i].iter().rposition(|c| *c == ' ').map_or(start, |p| start + p + 1);
        let last_word: String = chars[word_start..=i].iter().collect();
        let abbreviation = last_word.chars().filter(|c| c.is_alphabetic()).count() <= 2 && last_word.ends_with('.');
        if boundary && !abbreviation {
            let s: String = chars[start..=i].iter().collect();
            if !out.is_empty() && out.chars().count() + s.chars().count() + 1 > MAX_BIO {
                break;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(s.trim());
            sentences += 1;
            start = i + 1;
            if sentences >= 4 || out.chars().count() >= 450 {
                break;
            }
        }
    }
    if out.is_empty() {
        out = chars.iter().take(MAX_BIO).collect();
    }
    out
}

pub(crate) fn wikipedia_bio(agent: &ureq::Agent, host: &str, title_path: &str) -> Result<Option<String>> {
    let url = format!("https://{host}/api/rest_v1/page/summary/{title_path}");
    let Some(v) = coverfetch::get_json(agent, &url, &[])? else { return Ok(None) };
    if v["type"].as_str() == Some("disambiguation") {
        return Ok(None);
    }
    Ok(v["extract"].as_str().filter(|e| e.chars().count() > 40).map(first_sentences))
}

fn join_words(v: &[String]) -> String {
    v.join(", ")
}

/// Asks MusicBrainz and Wikipedia about one artist.
fn fetch(artist: &str) -> Result<About> {
    let agent = coverfetch::agent();
    let want = artist_key(artist);
    let query = format!("artist:\"{}\"", artist.replace('"', " "));
    let Some(found) = coverfetch::get_json(
        &agent,
        "https://musicbrainz.org/ws/2/artist/",
        &[("query", query.as_str()), ("fmt", "json"), ("limit", "6")],
    )?
    else {
        return Ok(About::default());
    };
    // the exact name with the best search score
    let mut best: Option<(i64, String)> = None;
    for a in found["artists"].as_array().cloned().unwrap_or_default() {
        let name = a["name"].as_str().unwrap_or("");
        let score = a["score"].as_i64().unwrap_or(0);
        let exact = artist_key(name) == want || coverfetch::same_artist(name, artist);
        if exact && score >= 80 && best.as_ref().map_or(true, |(s, _)| score > *s) {
            if let Some(id) = a["id"].as_str() {
                best = Some((score, id.to_string()));
            }
        }
    }
    let Some((_, mbid)) = best else { return Ok(About::default()) };

    let url = format!("https://musicbrainz.org/ws/2/artist/{mbid}");
    let Some(d) = coverfetch::get_json(&agent, &url, &[("inc", "artist-rels+url-rels+aliases+genres"), ("fmt", "json")])?
    else {
        return Ok(About::default());
    };

    let kind = d["type"].as_str().unwrap_or("").to_string();
    let group = kind == "Group" || kind == "Orchestra" || kind == "Choir";
    let begin = d["life-span"]["begin"].as_str().unwrap_or("");
    let end = d["life-span"]["end"].as_str().unwrap_or("");
    let ended = d["life-span"]["ended"].as_bool().unwrap_or(false);
    let place = d["begin-area"]["name"].as_str().or_else(|| d["area"]["name"].as_str()).unwrap_or("");

    // members (for a band the related artists point "backward" to it)
    let mut members: Vec<Member> = Vec::new();
    let mut bands: Vec<String> = Vec::new();
    for r in d["relations"].as_array().cloned().unwrap_or_default() {
        if r["type"].as_str() != Some("member of band") {
            continue;
        }
        let name = r["artist"]["name"].as_str().unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let r_ended = r["ended"].as_bool().unwrap_or(false);
        if group && r["direction"].as_str() == Some("backward") {
            let b = r["begin"].as_str().and_then(year);
            let e = r["end"].as_str().and_then(year);
            let years = match (b, e, r_ended) {
                (Some(b), Some(e), _) => format!("{b} to {e}"),
                (Some(b), None, true) => format!("from {b}"),
                (Some(b), None, false) => format!("{b} to now"),
                (None, Some(e), _) => format!("until {e}"),
                _ => String::new(),
            };
            if !members.iter().any(|m| m.name == name) {
                members.push(Member { name, years, current: !r_ended });
            }
        } else if !group && r["direction"].as_str() == Some("forward") && !r_ended && !bands.contains(&name) {
            bands.push(name);
        }
    }
    members.sort_by(|a, b| b.current.cmp(&a.current).then_with(|| a.years.cmp(&b.years)));
    members.truncate(12);

    // a few facts
    let mut facts: Vec<String> = Vec::new();
    let in_place = if place.is_empty() { String::new() } else { format!(" in {place}") };
    match (group, year(begin)) {
        (true, Some(y)) => facts.push(format!("Formed in {y}{in_place}")),
        (false, Some(y)) => facts.push(format!("Born in {y}{in_place}")),
        _ if !place.is_empty() => facts.push(format!("From {place}")),
        _ => {}
    }
    if ended {
        if let Some(y) = year(end) {
            facts.push(if group { format!("Split up in {y}") } else { format!("Died in {y}") });
        }
    }
    let mut genres: Vec<(i64, String)> = d["genres"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|g| Some((g["count"].as_i64().unwrap_or(0), g["name"].as_str()?.to_string())))
        .collect();
    genres.sort_by(|a, b| b.0.cmp(&a.0));
    let genres: Vec<String> = genres.into_iter().take(3).map(|g| g.1).collect();
    if !genres.is_empty() {
        facts.push(format!("Genres: {}", join_words(&genres)));
    }
    let mut also: Vec<String> = Vec::new();
    for a in d["aliases"].as_array().cloned().unwrap_or_default() {
        let n = a["name"].as_str().unwrap_or("");
        if !n.is_empty() && artist_key(n) != want && !also.iter().any(|x| artist_key(x) == artist_key(n)) && n.is_ascii() {
            also.push(n.to_string());
        }
        if also.len() >= 2 {
            break;
        }
    }
    if !also.is_empty() {
        facts.push(format!("Also known as {}", join_words(&also)));
    }
    if group && members.len() >= 2 {
        facts.push(format!("{} members over the years", members.len()));
    }
    if !bands.is_empty() {
        bands.truncate(3);
        facts.push(format!("Member of {}", join_words(&bands)));
    }
    facts.truncate(5);

    // Wikipedia: through MusicBrainz's link, else through Wikidata
    let mut wiki: Option<(String, String)> = None; // (host, title path)
    let mut wikidata: Option<String> = None;
    for r in d["relations"].as_array().cloned().unwrap_or_default() {
        let res = r["url"]["resource"].as_str().unwrap_or("");
        match r["type"].as_str() {
            Some("wikipedia") => {
                if let Some(rest) = res.strip_prefix("https://").or_else(|| res.strip_prefix("http://")) {
                    if let Some((host, path)) = rest.split_once("/wiki/") {
                        let title = path.split('#').next().unwrap_or("").to_string();
                        // an English page is preferred
                        if !title.is_empty() && (wiki.is_none() || host.starts_with("en.")) {
                            wiki = Some((host.to_string(), title));
                        }
                    }
                }
            }
            Some("wikidata") => wikidata = res.rsplit('/').next().map(|s| s.to_string()),
            _ => {}
        }
    }
    if wiki.is_none() {
        if let Some(q) = wikidata.filter(|q| q.starts_with('Q') && q[1..].chars().all(|c| c.is_ascii_digit())) {
            let url = format!("https://www.wikidata.org/wiki/Special:EntityData/{q}.json");
            if let Some(w) = coverfetch::get_json(&agent, &url, &[])? {
                if let Some(t) = w["entities"][&q]["sitelinks"]["enwiki"]["title"].as_str() {
                    wiki = Some(("en.wikipedia.org".to_string(), encode_path(t)));
                }
            }
        }
    }
    let (bio, bio_source) = match wiki {
        Some((host, title)) => match wikipedia_bio(&agent, &host, &title) {
            Ok(Some(b)) => (b, "Wikipedia".to_string()),
            _ => (String::new(), String::new()),
        },
        None => (String::new(), String::new()),
    };

    Ok(About { found: !bio.is_empty() || !members.is_empty() || !facts.is_empty(), kind, bio, bio_source, members, facts })
}

fn read(state: &AppState, key: &str) -> Option<(About, i64)> {
    let conn = state.conn.lock().ok()?;
    let (blob, at): (Vec<u8>, i64) = conn
        .query_row("SELECT data, fetched_at FROM artist_about WHERE key = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .ok()
        .flatten()?;
    let text = pack::unpack_str(&blob)?;
    Some((serde_json::from_str::<About>(&text).ok()?, at))
}

/// Bio, members and facts of an artist: from the saved copy when it is recent, otherwise asked
/// online (a failed attempt falls back to an older saved copy, or to nothing).
#[tauri::command]
pub async fn artist_about(state: State<'_, AppState>, artist: String) -> Result<Option<About>, String> {
    let key = artist_key(&artist);
    let cached = read(&state, &key);
    if let Some((a, at)) = &cached {
        let ttl = if a.found { FRESH_SECS } else { MISS_SECS };
        if now() - at < ttl {
            return Ok(a.found.then(|| a.clone()));
        }
    }
    let name = artist.clone();
    let fetched = tauri::async_runtime::spawn_blocking(move || fetch(&name)).await.map_err(err)?;
    match fetched {
        Ok(about) => {
            if let Ok(conn) = state.conn.lock() {
                if let Ok(json) = serde_json::to_string(&about) {
                    let _ = conn.execute(
                        "INSERT OR REPLACE INTO artist_about(key, name, data, fetched_at) VALUES (?1, ?2, ?3, ?4)",
                        params![key, artist, pack::pack_str(&json), now()],
                    );
                }
            }
            Ok(about.found.then_some(about))
        }
        // offline or busy: an older saved copy is still shown
        Err(_) => Ok(cached.and_then(|(a, _)| a.found.then_some(a))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bio_keeps_whole_sentences() {
        let t = "Marshall Bruce Mathers III (born October 17, 1972), known as Eminem, is an American rapper. He is widely regarded as one of the greatest rappers. ".repeat(6);
        let b = first_sentences(&t);
        assert!(b.chars().count() <= MAX_BIO);
        assert!(b.ends_with('.'));
        assert!(b.starts_with("Marshall Bruce Mathers III"));
    }

    #[test]
    fn titles_are_made_safe_for_urls() {
        assert_eq!(encode_path("AC/DC"), "AC%2FDC");
        assert_eq!(encode_path("Kumar Sanu"), "Kumar_Sanu");
        assert_eq!(encode_path("Beyoncé"), "Beyonc%C3%A9");
    }

    #[test]
    fn years_are_read_from_dates() {
        assert_eq!(year("1996-05-01"), Some("1996"));
        assert_eq!(year("1996"), Some("1996"));
        assert_eq!(year(""), None);
        assert_eq!(year("abcd"), None);
    }
}
