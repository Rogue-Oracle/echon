//! Finds every artist's language on the internet (MusicBrainz and Wikipedia), in the background.
//!
//! For each artist (the ones with most songs first) Echon asks MusicBrainz for the country and tags.
//! For Indian artists (and artists with no country) it also reads the first lines of the Wikipedia
//! article, which say whether they sing in Malayalam, Tamil, Hindi ... The facts are turned into a
//! language by `echon_core::lang::decide`. The answers are saved, so every artist is asked only once;
//! a language set by hand on the artist page always wins. Only the artist's name is sent.

use super::{err, AppState};
use crate::{about, coverfetch};
use anyhow::Result;
use echon_core::library::artist_key;
use echon_core::{db, lang};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};

static BUSY: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WebStatus {
    running: bool,
    /// artists asked in this run
    done: i64,
    /// artists to ask in this run
    total: i64,
    /// of those, how many the internet could place
    found: i64,
    current: String,
    message: String,
    /// artists the internet has placed so far (all runs)
    answered: i64,
    /// artists still to ask
    left: i64,
}

static STATUS: Mutex<(bool, i64, i64, i64, String, String)> = Mutex::new((false, 0, 0, 0, String::new(), String::new()));

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn status_with(conn: Option<&echon_core::rusqlite::Connection>) -> WebStatus {
    let s = STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (answered, left) = conn.map(|c| lang::web_counts(c, now())).unwrap_or((0, 0));
    WebStatus { running: s.0, done: s.1, total: s.2, found: s.3, current: s.4, message: s.5, answered, left }
}

fn set_status(f: impl FnOnce(&mut (bool, i64, i64, i64, String, String))) {
    let mut g = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g);
}

/// Wikipedia first (one request is often enough), then iTunes, and MusicBrainz last because it is the
/// slowest and some networks cannot reach it at all.
/// Ok(None): the internet has no answer. Err: no server could be reached (nothing is saved).
fn lookup(agent: &ureq::Agent, name: &str) -> Result<Option<(&'static str, String)>> {
    let wiki = lookup_wikipedia(agent, name);
    if matches!(wiki, Ok(Some(_))) {
        return wiki;
    }
    let it = lookup_itunes(agent, name);
    if matches!(it, Ok(Some(_))) {
        return it;
    }
    let mb = lookup_mb(agent, name);
    if matches!(mb, Ok(Some(_))) {
        return mb;
    }
    if mb.is_err() && wiki.is_err() && it.is_err() {
        return it;
    }
    Ok(None)
}

fn lookup_itunes(agent: &ureq::Agent, name: &str) -> Result<Option<(&'static str, String)>> {
    let want = artist_key(name);
    let Some(v) = coverfetch::get_json(
        agent,
        "https://itunes.apple.com/search",
        &[("term", name), ("entity", "song"), ("attribute", "artistTerm"), ("country", "IN"), ("limit", "25")],
    )?
    else {
        return Ok(None);
    };
    let mut genres: Vec<String> = Vec::new();
    for r in v["results"].as_array().cloned().unwrap_or_default() {
        let n = r["artistName"].as_str().unwrap_or("");
        if artist_key(n) == want || coverfetch::same_artist(n, name) {
            if let Some(g) = r["primaryGenreName"].as_str() {
                genres.push(g.to_string());
            }
        }
    }
    if genres.is_empty() {
        return Ok(None);
    }
    Ok(lang::decide("", &genres, "").map(|(l, why)| (l, format!("iTunes: {why}"))))
}

/// Wikipedia alone: the article of the artist (found by searching its name), read for nationality
/// and the languages named in it.
fn lookup_wikipedia(agent: &ureq::Agent, name: &str) -> Result<Option<(&'static str, String)>> {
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
        // "Adele", "Adele (singer)": the name must be the artist's own
        let base = title.split(" (").next().unwrap_or(title);
        // "Sujatha" may be written "Sujatha Mohan" on Wikipedia: accepted when the hit is about a musician
        let snippet = hit["snippet"].as_str().unwrap_or("").to_lowercase();
        let musical = ["singer", "band", "musician", "rapper", "composer", "playback", "vocalist"].iter().any(|w| snippet.contains(w));
        let starts = artist_key(base).starts_with(&format!("{want} "));
        if artist_key(base) != want && !coverfetch::same_artist(base, name) && !(starts && musical) {
            continue;
        }
        let Some(text) = about::wikipedia_bio(agent, "en.wikipedia.org", &about::encode_path(title))? else { continue };
        if let Some((l, why)) = lang::decide("", &[], &text) {
            return Ok(Some((l, format!("Wikipedia: {why}"))));
        }
    }
    Ok(None)
}

/// MusicBrainz (country, tags) and, when needed, the Wikipedia article it links to.
fn lookup_mb(agent: &ureq::Agent, name: &str) -> Result<Option<(&'static str, String)>> {
    let want = artist_key(name);
    let query = format!("artist:\"{}\"", name.replace('"', " "));
    let Some(found) = coverfetch::get_json(
        agent,
        "https://musicbrainz.org/ws/2/artist/",
        &[("query", query.as_str()), ("fmt", "json"), ("limit", "6")],
    )?
    else {
        return Ok(None);
    };
    let mut best: Option<(i64, Value)> = None;
    for a in found["artists"].as_array().cloned().unwrap_or_default() {
        let n = a["name"].as_str().unwrap_or("");
        let score = a["score"].as_i64().unwrap_or(0);
        let exact = artist_key(n) == want || coverfetch::same_artist(n, name);
        if exact && score >= 80 && best.as_ref().map_or(true, |(s, _)| score > *s) {
            best = Some((score, a));
        }
    }
    let Some((_, a)) = best else { return Ok(None) };
    let country = a["country"].as_str().or_else(|| a["area"]["iso-3166-1-codes"][0].as_str()).unwrap_or("").to_string();
    let tags: Vec<String> = a["tags"]
        .as_array()
        .map(|t| t.iter().filter_map(|x| x["name"].as_str().map(String::from)).collect())
        .unwrap_or_default();

    // outside India the country and tags are enough
    if country != "IN" {
        if let Some((l, why)) = lang::decide(&country, &tags, "") {
            return Ok(Some((l, format!("MusicBrainz: {why}"))));
        }
    }

    // Indian artist (or no country): the Wikipedia article says which languages they sing in
    let Some(mbid) = a["id"].as_str() else { return Ok(None) };
    let url = format!("https://musicbrainz.org/ws/2/artist/{mbid}");
    let Some(d) = coverfetch::get_json(agent, &url, &[("inc", "url-rels"), ("fmt", "json")])? else { return Ok(None) };
    let mut title: Option<String> = None;
    let mut wikidata: Option<String> = None;
    for r in d["relations"].as_array().cloned().unwrap_or_default() {
        let res = r["url"]["resource"].as_str().unwrap_or("");
        match r["type"].as_str() {
            Some("wikipedia") => {
                if let Some(rest) = res.strip_prefix("https://").or_else(|| res.strip_prefix("http://")) {
                    if let Some((host, path)) = rest.split_once("/wiki/") {
                        let t = path.split('#').next().unwrap_or("");
                        if host.starts_with("en.") && !t.is_empty() {
                            title = Some(t.to_string());
                        }
                    }
                }
            }
            Some("wikidata") => wikidata = res.rsplit('/').next().map(|s| s.to_string()),
            _ => {}
        }
    }
    if title.is_none() {
        if let Some(q) = wikidata.filter(|q| q.starts_with('Q') && q[1..].chars().all(|c| c.is_ascii_digit())) {
            let url = format!("https://www.wikidata.org/wiki/Special:EntityData/{q}.json");
            if let Some(w) = coverfetch::get_json(agent, &url, &[])? {
                if let Some(t) = w["entities"][&q]["sitelinks"]["enwiki"]["title"].as_str() {
                    title = Some(about::encode_path(t));
                }
            }
        }
    }
    let text = match title {
        Some(t) => about::wikipedia_bio(agent, "en.wikipedia.org", &t).ok().flatten().unwrap_or_default(),
        None => String::new(),
    };
    Ok(lang::decide(&country, &tags, &text).map(|(l, why)| (l, format!("MusicBrainz and Wikipedia: {why}"))))
}

fn run(app: &AppHandle, db_path: &Path, only: Option<&std::collections::HashSet<String>>) {
    let Ok(conn) = db::open(db_path) else { return };
    let mut todo = match lang::pending_web(&conn, now(), usize::MAX) {
        Ok(t) => t,
        Err(e) => {
            set_status(|s| *s = (false, 0, 0, 0, String::new(), format!("Could not read the library: {e:#}")));
            let _ = app.emit("langweb", status_with(None));
            return;
        }
    };
    if let Some(keys) = only {
        todo.retain(|(k, _)| keys.contains(k));
    }
    set_status(|s| *s = (true, 0, todo.len() as i64, 0, String::new(), String::new()));
    let _ = app.emit("langweb", status_with(Some(&conn)));
    if todo.is_empty() {
        set_status(|s| s.0 = false);
        return;
    }
    let agent = coverfetch::agent();
    let mut failures = 0usize;
    let mut since_apply = 0usize;
    let mut found_any = false;
    let mut message = String::new();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<Option<(&'static str, String)>>)>();
    std::thread::scope(|sc| {
        // four workers ask the servers; each server still gets its own pause between requests
        for _ in 0..4 {
            let tx = tx.clone();
            let (agent, todo, next, stop) = (&agent, &todo, &next, &stop);
            sc.spawn(move || loop {
                if stop.load(Ordering::SeqCst) || CANCEL.load(Ordering::SeqCst) {
                    break;
                }
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some((_, name)) = todo.get(i) else { break };
                set_status(|s| s.4 = name.clone());
                if tx.send((i, lookup(agent, name))).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        // this thread saves the answers as they come in
        for (i, res) in rx {
            let (key, name) = &todo[i];
            match res {
                Ok(Some((l, why))) => {
                    let _ = lang::save_web(&conn, key, name, l, &why, now());
                    set_status(|s| s.3 += 1);
                    found_any = true;
                    failures = 0;
                }
                Ok(None) => {
                    let _ = lang::save_web(&conn, key, name, "", "", now());
                    failures = 0;
                }
                Err(e) => {
                    failures += 1;
                    let why = format!("{e}");
                    if failures >= 6 {
                        message = format!("The servers could not be reached ({why}). It continues next time.");
                        stop.store(true, Ordering::SeqCst);
                    } else {
                        set_status(|s| s.5 = format!("Trouble reaching the servers: {why}"));
                    }
                    continue;
                }
            }
            set_status(|s| s.1 += 1);
            since_apply += 1;
            if since_apply >= 150 {
                since_apply = 0;
                let _ = lang::detect(&conn);
            }
            let _ = app.emit("langweb", status_with(None));
        }
    });
    if CANCEL.load(Ordering::SeqCst) && message.is_empty() {
        message = "Stopped. It continues where it stopped next time.".into();
    }
    if found_any || since_apply > 0 {
        let _ = lang::detect(&conn);
        let _ = app.emit("langs", 0);
    }
    set_status(|s| {
        s.0 = false;
        s.4.clear();
        s.5 = message;
    });
    let _ = app.emit("langweb", status_with(Some(&conn)));
}

/// Starts the lookup in the background unless it is switched off in Settings or already running.
pub fn start(app: &AppHandle) {
    let on = app
        .state::<AppState>()
        .conn
        .lock()
        .ok()
        .and_then(|c| c.query_row("SELECT value FROM settings WHERE key = 'web_lang'", [], |r| r.get::<_, String>(0)).ok())
        .map_or(true, |v| v != "0");
    if on {
        start_forced(app);
    }
}

fn start_forced(app: &AppHandle) {
    start_with(app, None);
}

fn start_with(app: &AppHandle, only: Option<std::collections::HashSet<String>>) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    CANCEL.store(false, Ordering::SeqCst);
    let db_path = app.state::<AppState>().db_path.clone();
    let handle = app.clone();
    std::thread::spawn(move || {
        run(&handle, &db_path, only.as_ref());
        BUSY.store(false, Ordering::SeqCst);
    });
}

#[tauri::command]
pub fn start_lang_web(app: AppHandle) -> Result<(), String> {
    start_forced(&app);
    Ok(())
}

#[tauri::command]
pub fn stop_lang_web() -> Result<(), String> {
    CANCEL.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command(async)]
pub fn lang_web_status(state: State<'_, AppState>) -> Result<WebStatus, String> {
    let conn = state.conn.lock().map_err(err)?;
    Ok(status_with(Some(&conn)))
}

/// "Rescan unsure artists": forgets the internet's answers for the artists that sit in Other (and were
/// not set by hand) and asks the internet about just those again. Returns how many artists will be asked.
#[tauri::command(async)]
pub fn rescan_unsure_langs(app: AppHandle, state: State<'_, AppState>) -> Result<usize, String> {
    if BUSY.load(Ordering::SeqCst) {
        return Err("The language search is running right now. Press Stop, or wait until it is done, then try again.".into());
    }
    let keys = {
        let conn = state.conn.lock().map_err(err)?;
        lang::reset_unsure(&conn).map_err(err)?
    };
    let n = keys.len();
    if n > 0 {
        start_with(&app, Some(keys.into_iter().collect()));
    }
    Ok(n)
}

/// How many artists are in Other and not set by hand (what "rescan unsure artists" would ask again).
#[tauri::command(async)]
pub fn unsure_lang_count(state: State<'_, AppState>) -> Result<usize, String> {
    let conn = state.conn.lock().map_err(err)?;
    lang::unsure_keys(&conn).map(|k| k.len()).map_err(err)
}
