//! Finds album covers on the internet for albums that have none (or only a tiny
//! picture) and keeps them in Echon's own app-data folder. Nothing is ever written
//! next to the music or into the music files.
//!
//! Sources, in this order (all free, no account needed):
//!   1. MusicBrainz + Cover Art Archive (open data)
//!   2. Deezer public search
//!   3. iTunes public search (US, India and UK stores)

use anyhow::{anyhow, Result};
use echon_core::library::{self, artist_key};
use echon_core::rusqlite::Connection;
use echon_core::{art, coverart, db};
use serde::Serialize;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

const USER_AGENT: &str = "Echon/1.0 (local music player)";
/// Pictures smaller than this (shorter side, in pixels) do not count as album art.
pub const MIN_SIDE: u32 = 250;
/// Bump when the matching rules improve: albums tried with older rules are searched again.
pub const MATCHER_VERSION: i64 = 4;
const RETRY_AFTER_SECS: i64 = 7 * 24 * 3600;
/// The longest one album may be searched before the job moves on (it is tried again next time).
const ALBUM_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ArtProgress {
    pub done: bool,
    pub cancelled: bool,
    pub message: String,
    pub current: String,
    pub checked: usize,
    pub found: usize,
    pub not_found: usize,
    pub total: usize,
}

pub struct Found {
    pub bytes: Vec<u8>,
    pub ext: &'static str,
    pub source: &'static str,
}

pub enum Outcome {
    Found(Found),
    NotFound,
    /// Every source failed to answer (no internet): try again later, do not remember a miss.
    Offline,
    /// Nothing found, but some servers were busy (rate limits), so the miss is not final:
    /// the album is searched again next time instead of after 7 days.
    Busy,
    /// The person pressed Cancel: nothing is remembered about this album.
    Cancelled,
}

enum SourceOut {
    Found(Found),
    NoMatch(String),
}

static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();

/// One shared agent: it keeps connections open between requests, so a search does not pay a new
/// secure handshake for every single call (slow on a poor connection).
pub(crate) fn agent() -> ureq::Agent {
    AGENT
        .get_or_init(|| {
            ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .max_idle_connections_per_host(6)
                .user_agent(USER_AGENT)
                .build()
        })
        .clone()
}

/// Servers that could not be reached at all (blocked by the network, firewall or provider). They are
/// skipped for a while, so a blocked server costs one wait of a few seconds, not one per request.
static DOWN: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn is_down(host: &str) -> bool {
    let d = DOWN.lock().unwrap_or_else(|e| e.into_inner());
    d.iter().any(|(h, t)| h == host && *t > Instant::now())
}

static FAILS: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

/// The server answered (even with an error code): it can be reached.
fn note_ok(host: &str) {
    let mut f = FAILS.lock().unwrap_or_else(|e| e.into_inner());
    f.retain(|(h, _)| h != host);
}

/// The server could not be reached. Only after three failures in a row (with no answer in between)
/// it is left alone for five minutes: one slow request must not switch a server off.
fn note_fail(host: &str) {
    let mut f = FAILS.lock().unwrap_or_else(|e| e.into_inner());
    let n = match f.iter_mut().find(|(h, _)| h == host) {
        Some(e) => {
            e.1 += 1;
            e.1
        }
        None => {
            f.push((host.to_string(), 1));
            1
        }
    };
    if n >= 3 {
        f.retain(|(h, _)| h != host);
        drop(f);
        mark_down(host, 300);
    }
}

fn mark_down(host: &str, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut d = DOWN.lock().unwrap_or_else(|e| e.into_inner());
    match d.iter_mut().find(|(h, _)| h == host) {
        Some(e) => e.1 = until,
        None => d.push((host.to_string(), until)),
    }
}

static LAST_CALL: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
static PAUSED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn host_of(url: &str) -> String {
    url.split("//").nth(1).unwrap_or(url).split('/').next().unwrap_or("").to_string()
}

// ---------- time limit, Cancel and status of the search running on this thread ----------

struct Search {
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    status: Box<dyn Fn(String)>,
    provider: Cell<&'static str>,
    last_status: RefCell<String>,
}

thread_local! {
    /// Only set while a cover is searched; lyrics and artist lookups run without it.
    static SEARCH: RefCell<Option<Rc<Search>>> = const { RefCell::new(None) };
}

fn current_search() -> Option<Rc<Search>> {
    SEARCH.with(|s| s.borrow().clone())
}

/// Runs `f` with a time limit and a Cancel switch that every request inside it obeys.
fn limited<T>(limit: Duration, cancel: Arc<AtomicBool>, status: impl Fn(String) + 'static, f: impl FnOnce() -> T) -> T {
    let search = Search {
        deadline: Instant::now() + limit,
        cancel,
        status: Box::new(status),
        provider: Cell::new(""),
        last_status: RefCell::new(String::new()),
    };
    SEARCH.with(|s| *s.borrow_mut() = Some(Rc::new(search)));
    let out = f();
    SEARCH.with(|s| *s.borrow_mut() = None);
    out
}

fn cancelled() -> bool {
    current_search().is_some_and(|s| s.cancel.load(Ordering::SeqCst))
}

fn out_of_time() -> bool {
    current_search().is_some_and(|s| Instant::now() >= s.deadline)
}

/// Err when the search on this thread must stop now.
fn check_stop() -> Result<()> {
    if cancelled() {
        Err(anyhow!("cancelled"))
    } else if out_of_time() {
        Err(anyhow!("server busy (time limit for this album reached)"))
    } else {
        Ok(())
    }
}

fn tell(what: &str) {
    let Some(s) = current_search() else { return };
    let text = format!("{}: {what}", s.provider.get());
    if !s.cancel.load(Ordering::SeqCst) && *s.last_status.borrow() != text {
        (s.status)(text.clone());
        *s.last_status.borrow_mut() = text;
    }
}

/// Waits until this server may be called again: a minimum gap between calls (MusicBrainz asks
/// for one per second, iTunes allows about 20 per minute) and a longer pause after it said "busy".
/// A call is only booked when it is really made, so a cancelled wait does not delay anyone else.
fn wait_turn(host: &str, why: &str) -> Result<()> {
    let gap = Duration::from_millis(if host.contains("musicbrainz") {
        1100
    } else if host.contains("itunes") {
        3200
    } else if host.contains("deezer") {
        120
    } else {
        0
    });
    loop {
        check_stop()?;
        let left = {
            let mut last = LAST_CALL.lock().unwrap_or_else(|e| e.into_inner());
            let paused = PAUSED.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut ready = now;
            if let Some((_, t)) = last.iter().find(|(h, _)| h == host) {
                ready = ready.max(*t + gap);
            }
            if let Some((_, t)) = paused.iter().find(|(h, _)| h == host) {
                ready = ready.max(*t);
            }
            if ready <= now {
                match last.iter_mut().find(|(h, _)| h == host) {
                    Some(e) => e.1 = now,
                    None => last.push((host.to_string(), now)),
                }
                return Ok(());
            }
            // no point in waiting for a turn that comes after the time limit
            if current_search().is_some_and(|s| ready > s.deadline) {
                return Err(anyhow!("server busy ({why}; the wait is longer than the time left)"));
            }
            ready - now
        };
        tell(&format!("{why}, waiting {} s", left.as_secs() + 1));
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

fn pause_host(host: &str, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    let mut p = PAUSED.lock().unwrap_or_else(|e| e.into_inner());
    match p.iter_mut().find(|(h, _)| h == host) {
        Some(e) => e.1 = e.1.max(until),
        None => p.push((host.to_string(), until)),
    }
}

enum Reply {
    Body(Vec<u8>),
    Nothing,
    Busy(u16),
    Failed(String),
}

/// One request, made on a helper thread so that Cancel and the time limit do not have to wait for
/// it (not even for a slow name lookup, which the request timeout does not cover). A request that
/// is given up on ends by itself; its "busy" answer still pauses the server.
fn request(host: &str, req: ureq::Request, attempt: u64) -> Result<Reply> {
    let (tx, rx) = mpsc::channel();
    let server = host.to_string();
    std::thread::spawn(move || {
        let reply = match req.call() {
            Ok(r) => {
                let mut buf = Vec::new();
                match r.into_reader().take(25 * 1024 * 1024).read_to_end(&mut buf) {
                    Ok(_) => Reply::Body(buf),
                    Err(e) => Reply::Failed(e.to_string()),
                }
            }
            Err(ureq::Error::Status(code, resp)) if code >= 500 || code == 429 => {
                let secs = resp
                    .header("Retry-After")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(4 + attempt * 6)
                    .min(30);
                pause_host(&server, if attempt < 2 { secs } else { secs.max(30) });
                Reply::Busy(code)
            }
            Err(ureq::Error::Status(_, _)) => Reply::Nothing,
            Err(e) => Reply::Failed(e.to_string()),
        };
        let _ = tx.send(reply);
    });
    let started = Instant::now();
    loop {
        check_stop()?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(reply) => return Ok(reply),
            Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("the request stopped unexpectedly")),
            Err(RecvTimeoutError::Timeout) => {
                let secs = started.elapsed().as_secs();
                if secs >= 2 {
                    tell(&format!("waiting for a reply ({secs} s)"));
                }
            }
        }
    }
}

/// GET that separates "the server has nothing" (None) from "could not reach it" (Err).
/// A busy server (429 / 5xx) is retried twice after a wait (its Retry-After if it sends one);
/// when it stays busy the server is left alone for a while so the rest of the job slows down
/// instead of failing.
fn fetch_retry(url: &str, build: impl Fn() -> ureq::Request) -> Result<Option<Vec<u8>>> {
    let host = host_of(url);
    if is_down(&host) {
        return Err(anyhow!("{host} cannot be reached from this computer (skipped for a few minutes)"));
    }
    let mut why = String::from("rate limit");
    let mut code = 0;
    for attempt in 0..3u64 {
        wait_turn(&host, &why)?;
        tell("searching");
        match request(&host, build(), attempt)? {
            Reply::Body(b) => {
                note_ok(&host);
                return Ok(Some(b));
            }
            Reply::Nothing => {
                note_ok(&host);
                return Ok(None);
            }
            Reply::Busy(c) => {
                note_ok(&host);
                code = c;
                why = format!("server busy ({c}), retry {} of 2", attempt + 1);
            }
            Reply::Failed(e) => {
                note_fail(&host);
                return Err(anyhow!("{e}"));
            }
        }
    }
    Err(anyhow!("server busy ({code})"))
}

pub(crate) fn get_json(agent: &ureq::Agent, url: &str, query: &[(&str, &str)]) -> Result<Option<Value>> {
    let build = || {
        let mut req = agent.get(url).set("Accept", "application/json");
        for (k, v) in query {
            req = req.query(k, v);
        }
        req
    };
    match fetch_retry(url, build)? {
        Some(body) => Ok(Some(serde_json::from_slice(&body)?)),
        None => Ok(None),
    }
}

pub(crate) fn get_image(agent: &ureq::Agent, url: &str) -> Result<Option<(Vec<u8>, &'static str)>> {
    let Some(buf) = fetch_retry(url, || agent.get(url))? else { return Ok(None) };
    Ok(valid_image(&buf).map(|ext| (buf, ext)))
}

/// The bytes are a real picture of a usable size: returns its file extension.
pub fn valid_image(bytes: &[u8]) -> Option<&'static str> {
    let ext = match image::guess_format(bytes).ok()? {
        image::ImageFormat::Jpeg => "jpg",
        image::ImageFormat::Png => "png",
        image::ImageFormat::WebP => "webp",
        image::ImageFormat::Bmp => "bmp",
        image::ImageFormat::Gif => "gif",
        _ => return None,
    };
    let img = image::load_from_memory(bytes).ok()?;
    (img.width().min(img.height()) >= MIN_SIDE).then_some(ext)
}

// ---------- name matching ----------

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
    out
}

const JUNK_WORDS: &[&str] = &[
    "remastered", "remaster", "deluxe", "edition", "expanded", "bonus", "version", "anniversary",
    "special", "limited", "reissue", "digitally", "mono", "stereo", "original", "motion", "picture",
];

/// Comparable form of an album title: lower case, no brackets, "&" = "and", "Volume" = "Vol",
/// no "Remastered / Deluxe / Disc 1 ..." words, no punctuation.
pub(crate) fn title_key(s: &str) -> String {
    let lower = strip_brackets(s).to_lowercase().replace('&', " and ").replace('–', "-");
    // "Album - 2009 Remaster": drop a trailing part that only holds such words
    let mut base = lower.clone();
    if let Some(pos) = lower.find(" - ") {
        let tail = &lower[pos + 3..];
        if JUNK_WORDS.iter().any(|w| tail.contains(w)) {
            base = lower[..pos].to_string();
        }
    }
    let words: Vec<&str> = base.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut out = String::new();
    let mut skip_number = false;
    for w in words {
        if skip_number {
            skip_number = false;
            if w.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
        }
        match w {
            "disc" | "disk" | "cd" => {
                skip_number = true;
                continue;
            }
            "volume" | "vols" | "volumes" => out.push_str("vol"),
            w if JUNK_WORDS.contains(&w) => {}
            "the" if out.is_empty() => {}
            w => out.push_str(w),
        }
    }
    out
}

/// Similarity of two strings from 0 to 1 (shared letter pairs).
fn dice(a: &str, b: &str) -> f64 {
    let pairs = |s: &str| -> Vec<(char, char)> {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (pa, mut pb) = (pairs(a), pairs(b));
    if pa.is_empty() || pb.is_empty() {
        return 0.0;
    }
    let total = (pa.len() + pb.len()) as f64;
    let mut shared = 0;
    for p in &pa {
        if let Some(i) = pb.iter().position(|x| x == p) {
            pb.swap_remove(i);
            shared += 1;
        }
    }
    2.0 * shared as f64 / total
}

/// The words that tell one volume of a series from another: numbers and roman numerals.
fn series_numbers(s: &str) -> Vec<String> {
    let lower = strip_brackets(s).to_lowercase().replace('–', "-");
    let base = match lower.find(" - ") {
        Some(pos) if JUNK_WORDS.iter().any(|w| lower[pos + 3..].contains(w)) => &lower[..pos],
        _ => lower.as_str(),
    };
    let mut out = Vec::new();
    let mut disc = false;
    for w in base.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let number = w.chars().all(|c| c.is_ascii_digit());
        if !(disc && number)
            && (number || matches!(w, "ii" | "iii" | "iv" | "v" | "vi" | "vii" | "viii" | "ix" | "x"))
        {
            out.push(w.to_string());
        }
        disc = matches!(w, "disc" | "disk" | "cd");
    }
    out
}

pub(crate) fn same_title(a: &str, b: &str) -> bool {
    if series_numbers(a) != series_numbers(b) {
        return false; // "Greatest Hits" is not "Greatest Hits II"
    }
    let (x, y) = (title_key(a), title_key(b));
    if x.is_empty() || y.is_empty() {
        return false;
    }
    let shortest = x.chars().count().min(y.chars().count());
    x == y
        || (shortest >= 6 && (x.starts_with(&y) || y.starts_with(&x)))
        || (shortest >= 8 && dice(&x, &y) >= 0.88)
}

/// "The Beatles" matches "Beatles", "AC/DC" matches "AC DC".
pub(crate) fn same_artist(a: &str, b: &str) -> bool {
    let (x, y) = (artist_key(a), artist_key(b));
    x == y || (y.len() >= 4 && x.contains(&y)) || (x.len() >= 4 && y.contains(&x))
}

/// The full artist string plus its parts: "A feat. B" / "A; B" / "A & B" -> [full, A, B].
fn artist_names(artist: &str) -> Vec<String> {
    let mut text = artist.to_string();
    for sep in [" feat. ", " feat ", " ft. ", " ft ", " featuring ", " with ", " & ", " and ", " x ", ";", ",", " / "] {
        text = text.replace(sep, "|").replace(&sep.to_uppercase(), "|");
    }
    let mut out = vec![artist.trim().to_string()];
    for part in text.split('|') {
        let p = part.trim().to_string();
        if artist_key(&p).chars().count() >= 3 && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn any_artist(credit: &str, names: &[String]) -> bool {
    names.iter().any(|n| same_artist(credit, n))
}

fn lucene_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

// ---------- sources ----------

fn musicbrainz(agent: &ureq::Agent, names: &[String], album: &str, various: bool) -> Result<SourceOut> {
    let primary = names.get(1).unwrap_or(&names[0]);
    let mut queries: Vec<String> = Vec::new();
    if various {
        queries.push(format!("release:\"{}\"", lucene_escape(album)));
    } else {
        queries.push(format!("release:\"{}\" AND artist:\"{}\"", lucene_escape(album), lucene_escape(primary)));
        queries.push(format!("release:\"{}\"", lucene_escape(album)));
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut closest: Option<String> = None;
    let mut matched = false;
    for q in &queries {
        let Some(v) = get_json(
            agent,
            "https://musicbrainz.org/ws/2/release/",
            &[("query", q.as_str()), ("fmt", "json"), ("limit", "10")],
        )? else {
            continue;
        };
        let Some(releases) = v["releases"].as_array() else { continue };
        let mut tried = 0;
        for rel in releases {
            let id = rel["id"].as_str().unwrap_or("").to_string();
            if !seen.insert(id.clone()) {
                continue;
            }
            let title = rel["title"].as_str().unwrap_or("");
            let credits: Vec<String> = rel["artist-credit"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .flat_map(|c| {
                            [
                                c["name"].as_str().unwrap_or("").to_string(),
                                c["artist"]["name"].as_str().unwrap_or("").to_string(),
                            ]
                        })
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if closest.is_none() {
                closest = Some(format!("\u{2018}{}\u{2019} by {}", title, credits.first().cloned().unwrap_or_default()));
            }
            if rel["score"].as_i64().unwrap_or(0) < 60 || !same_title(title, album) {
                continue;
            }
            if !various && !credits.iter().any(|c| any_artist(c, names)) {
                continue;
            }
            matched = true;
            let mut urls = Vec::new();
            if !id.is_empty() {
                urls.push(format!("https://coverartarchive.org/release/{id}/front-500"));
            }
            if let Some(g) = rel["release-group"]["id"].as_str() {
                urls.push(format!("https://coverartarchive.org/release-group/{g}/front-500"));
            }
            for url in urls {
                if let Some((bytes, ext)) = get_image(agent, &url)? {
                    return Ok(SourceOut::Found(Found { bytes, ext, source: "MusicBrainz / Cover Art Archive" }));
                }
            }
            tried += 1;
            if tried >= 4 {
                break;
            }
        }
    }
    Ok(SourceOut::NoMatch(if matched {
        "release found but nobody uploaded a cover".to_string()
    } else if let Some(c) = closest {
        format!("no matching release (closest: {c})")
    } else {
        "no release with that name".to_string()
    }))
}

fn deezer(agent: &ureq::Agent, names: &[String], album: &str, various: bool) -> Result<SourceOut> {
    let primary = names.get(1).unwrap_or(&names[0]);
    let clean = |s: &str| s.replace('"', "");
    let mut queries = Vec::new();
    if !various {
        queries.push(format!("artist:\"{}\" album:\"{}\"", clean(primary), clean(album)));
        queries.push(format!("{} {}", clean(primary), clean(album)));
    }
    queries.push(format!("album:\"{}\"", clean(album)));

    let mut seen: HashSet<i64> = HashSet::new();
    let mut matched = false;
    for q in &queries {
        let Some(v) = get_json(agent, "https://api.deezer.com/search/album", &[("q", q.as_str()), ("limit", "10")])? else {
            continue;
        };
        if let Some(msg) = v["error"]["message"].as_str() {
            return Err(anyhow!("server busy ({msg})"));
        }
        let Some(items) = v["data"].as_array() else { continue };
        for it in items {
            let id = it["id"].as_i64().unwrap_or(0);
            if !seen.insert(id) {
                continue;
            }
            if !same_title(it["title"].as_str().unwrap_or(""), album) {
                continue;
            }
            if !various && !any_artist(it["artist"]["name"].as_str().unwrap_or(""), names) {
                continue;
            }
            matched = true;
            for key in ["cover_xl", "cover_big"] {
                if let Some(url) = it[key].as_str() {
                    if let Some((bytes, ext)) = get_image(agent, url)? {
                        return Ok(SourceOut::Found(Found { bytes, ext, source: "Deezer" }));
                    }
                }
            }
        }
    }
    Ok(SourceOut::NoMatch(if matched { "match found but no usable picture" } else { "no match" }.to_string()))
}

fn itunes(agent: &ureq::Agent, names: &[String], album: &str, various: bool) -> Result<SourceOut> {
    let primary = names.get(1).unwrap_or(&names[0]);
    let mut matched = false;
    let mut seen: HashSet<i64> = HashSet::new();
    for country in ["US", "IN", "GB"] {
        let terms = if various {
            vec![album.to_string()]
        } else if country == "US" {
            vec![format!("{primary} {album}"), album.to_string()]
        } else {
            vec![format!("{primary} {album}")]
        };
        for term in terms {
            let Some(v) = get_json(
                agent,
                "https://itunes.apple.com/search",
                &[("term", term.as_str()), ("entity", "album"), ("limit", "10"), ("country", country)],
            )? else {
                continue;
            };
            let Some(items) = v["results"].as_array() else { continue };
            for it in items {
                let id = it["collectionId"].as_i64().unwrap_or(0);
                if !seen.insert(id) {
                    continue;
                }
                if !same_title(it["collectionName"].as_str().unwrap_or(""), album) {
                    continue;
                }
                if !various && !any_artist(it["artistName"].as_str().unwrap_or(""), names) {
                    continue;
                }
                matched = true;
                if let Some(url) = it["artworkUrl100"].as_str() {
                    let big = url.replace("100x100bb", "1000x1000bb");
                    for u in [big, url.to_string()] {
                        if let Some((bytes, ext)) = get_image(agent, &u)? {
                            return Ok(SourceOut::Found(Found { bytes, ext, source: "iTunes" }));
                        }
                    }
                }
            }
        }
    }
    Ok(SourceOut::NoMatch(if matched { "match found but no usable picture" } else { "no match" }.to_string()))
}

/// "Led Zeppelin - The Complete Studio Recordings -1970 Led Zeppelin III" -> "Led Zeppelin III".
fn after_year(t: &str) -> Option<String> {
    for (i, c) in t.char_indices() {
        if c != '-' {
            continue;
        }
        let rest = t[i + 1..].trim_start();
        let digits: String = rest.chars().take(4).collect();
        if digits.len() == 4
            && digits.chars().all(|d| d.is_ascii_digit())
            && (digits.starts_with("19") || digits.starts_with("20"))
        {
            let after = rest[4..].trim();
            if after.chars().count() >= 3 && after.chars().next().map_or(false, |c| c.is_alphabetic()) {
                return Some(after.to_string());
            }
        }
    }
    None
}

/// The album name without what folders and rippers add: "(CD1)", "[Remastered]", "(Walrus 002)",
/// "Disc 2", "Flac", and a "Collection - 1970" lead-in.
pub fn clean_album(s: &str) -> String {
    let mut t = strip_brackets(s);
    if t.trim().is_empty() {
        t = s.to_string();
    }
    if let Some(a) = after_year(&t) {
        t = a;
    }
    let mut words: Vec<String> = t.split_whitespace().map(|w| w.to_string()).collect();
    loop {
        let Some(last) = words.last() else { break };
        let l = last.to_lowercase();
        let is_digits = |x: &str| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit());
        let tagged = |x: &str| {
            ["cd", "disc", "disk"].iter().any(|p| x.strip_prefix(p).map_or(false, |r| is_digits(r) || r.is_empty()))
        };
        if matches!(l.as_str(), "flac" | "mp3" | "wav" | "hires" | "hi-res" | "-" | ":") || tagged(&l) {
            words.pop();
        } else if is_digits(&l) && words.len() >= 2 && tagged(&words[words.len() - 2].to_lowercase()) {
            words.pop();
            words.pop();
        } else {
            break;
        }
    }
    let out = words.join(" ");
    let out = out.trim().trim_end_matches(|c: char| c == '-' || c == ':' || c == ',').trim().to_string();
    if out.chars().count() >= 2 { out } else { s.trim().to_string() }
}

fn clean_artist(s: &str) -> String {
    let t = strip_brackets(s);
    let t = t.trim();
    if t.chars().count() >= 2 { t.to_string() } else { s.trim().to_string() }
}

/// Everything worth searching for one album: the names as tagged, cleaned up, with the artist
/// and album tags swapped (film name in the artist tag, singers in the album tag), and for long,
/// distinctive titles by album name alone.
fn search_variants(artist: &str, album: &str, various: bool) -> Vec<(String, String, bool)> {
    fn add(v: &mut Vec<(String, String, bool)>, a: String, b: String, various: bool) {
        if b.trim().is_empty() {
            return;
        }
        if !v.iter().any(|x| x.0 == a && x.1 == b && x.2 == various) {
            v.push((a, b, various));
        }
    }
    let mut v = Vec::new();
    add(&mut v, artist.to_string(), album.to_string(), various);
    let cleaned = clean_album(album);
    let ca = clean_artist(artist);
    add(&mut v, artist.to_string(), cleaned.clone(), various);
    add(&mut v, ca.clone(), cleaned.clone(), various);
    if !various && artist_key(artist).chars().count() >= 2 {
        add(&mut v, cleaned.clone(), ca.clone(), false);
    }
    let key = title_key(&cleaned);
    let generic = ["greatesthits", "bestof", "thebest", "collection", "essential", "hits", "live", "classic"]
        .iter()
        .any(|g| key.contains(g));
    if key.chars().count() >= 14 && !generic {
        add(&mut v, String::new(), cleaned, true);
    }
    v
}

type Src = fn(&ureq::Agent, &[String], &str, bool) -> Result<SourceOut>;

/// Try every source with every spelling. Returns the outcome and plain-language lines.
pub fn find_cover(artist: &str, album: &str, various: bool) -> (Outcome, Vec<String>) {
    let sources: [(&str, Src); 3] = [("Deezer", deezer), ("MusicBrainz", musicbrainz), ("iTunes", itunes)];
    search_sources(&sources, artist, album, various)
}

fn search_sources(sources: &[(&'static str, Src)], artist: &str, album: &str, various: bool) -> (Outcome, Vec<String>) {
    let agent = agent();
    let variants = search_variants(artist, album, various);
    let mut answered = false; // at least one server said "no match"
    let mut busy = 0usize; // servers that were busy
    let mut down = 0usize; // servers that could not be reached at all
    let mut other_down = 0usize; // ... other than MusicBrainz
    let mut parts = Vec::new();
    let mut timed_out = false;
    for (i, (va, vb, vv)) in variants.iter().enumerate() {
        let names = artist_names(va);
        let mut lines = Vec::new();
        for &(name, src) in sources {
            if cancelled() {
                return (Outcome::Cancelled, parts);
            }
            if out_of_time() {
                timed_out = true;
                break;
            }
            if let Some(s) = current_search() {
                s.provider.set(name);
            }
            match src(&agent, &names, vb, *vv) {
                Ok(SourceOut::Found(f)) => return (Outcome::Found(f), parts),
                Ok(SourceOut::NoMatch(why)) => {
                    answered = true;
                    lines.push(format!("{name}: {why}"));
                }
                Err(e) => {
                    let text = e.to_string();
                    if text.contains("busy") {
                        busy += 1;
                        lines.push(format!("{name}: busy, try again later ({text})"));
                    } else {
                        down += 1;
                        // MusicBrainz is blocked on some networks: that alone does not make a miss temporary
                        if name != "MusicBrainz" {
                            other_down += 1;
                        }
                        lines.push(format!("{name}: could not connect ({text})"));
                    }
                }
            }
        }
        if i == 0 {
            parts.extend(lines);
        } else if va.is_empty() {
            parts.push(format!("By album name only \u{201c}{vb}\u{201d}: {}", lines.join(", ")));
        } else {
            parts.push(format!("As \u{201c}{va} \u{2013} {vb}\u{201d}: {}", lines.join(", ")));
        }
        if cancelled() {
            return (Outcome::Cancelled, parts);
        }
        // a last request cut off by the time limit counts too
        if timed_out || (out_of_time() && busy > 0) {
            timed_out = true;
            break;
        }
    }
    if timed_out {
        parts.push("Stopped at the time limit".to_string());
    }
    let outcome = if timed_out {
        Outcome::Busy
    } else if (busy > 0 || other_down > 0) && (answered || down == 0) {
        // a server that should have answered did not: the miss is not final
        Outcome::Busy
    } else if answered {
        Outcome::NotFound
    } else {
        Outcome::Offline
    };
    (outcome, parts)
}

// ---------- what does an album need? ----------

enum Existing {
    None,
    Good(String),
    Tiny(String),
}

/// Art that already exists in the song files or the folder. `check` also measures it.
fn existing_art(conn: &Connection, a: &library::AlbumEntry, check: bool) -> Existing {
    if a.has_embedded_art {
        let desc = "the song files".to_string();
        if !check {
            return Existing::Good(desc);
        }
        let bytes = library::track_by_id(conn, a.cover_track_id)
            .ok()
            .flatten()
            .and_then(|r| art::cover_for(Path::new(&r.path)));
        // only the picture's header is read to get its size (a full decode of every album's art
        // made the start of the search very slow)
        let dims = bytes.and_then(|b| {
            image::ImageReader::new(std::io::Cursor::new(b)).with_guessed_format().ok()?.into_dimensions().ok()
        });
        return match dims {
            Some((w, h)) if w.min(h) >= MIN_SIDE => Existing::Good(desc),
            Some((w, h)) => Existing::Tiny(format!("{desc} ({w}\u{d7}{h})")),
            None => Existing::Tiny(format!("{desc} (unreadable)")),
        };
    }
    if let Some(p) = art::folder_art_path(Path::new(&a.dir)) {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let desc = format!("the folder ({name})");
        if !check {
            return Existing::Good(desc);
        }
        return match image::image_dimensions(&p) {
            Ok((w, h)) if w.min(h) >= MIN_SIDE => Existing::Good(desc),
            Ok((w, h)) => Existing::Tiny(format!("{desc} ({w}\u{d7}{h})")),
            Err(_) => Existing::Tiny(format!("{desc} (unreadable)")),
        };
    }
    Existing::None
}

enum Class {
    /// A good picture already exists in the files / folder.
    HadArt(String),
    /// A cover from the internet is saved (source name).
    Found(String),
    /// Cannot be searched; the text says why.
    Skip(String),
    /// Searched before without luck (reason) and not due for another try.
    NotFound(String),
    /// Needs a lookup. `note`: existing picture is too small. `previous`: why the last try failed.
    Todo { note: Option<String>, previous: Option<String> },
}

fn classify(conn: &Connection, a: &library::AlbumEntry, force: bool, check: bool) -> Class {
    let rec = coverart::record(conn, &a.dir, &a.album).ok().flatten();
    if let Some(r) = &rec {
        if r.status == "found" && r.path.as_deref().map_or(false, |p| Path::new(p).exists()) {
            return Class::Found(r.source.clone().unwrap_or_default());
        }
    }
    let mut note = None;
    match existing_art(conn, a, check) {
        Existing::Good(d) => return Class::HadArt(d),
        Existing::Tiny(d) => note = Some(format!("The picture in {d} is too small")),
        Existing::None => {}
    }
    if a.artist == "Unknown artist" {
        return Class::Skip(
            "No artist tag, so there is nothing to search with. Use \u{201c}Search with another name\u{201d}.".into(),
        );
    }
    if Path::new(&a.dir).file_name().map_or(false, |n| n.to_string_lossy() == a.album.as_str()) {
        return Class::Skip(format!(
            "No album tag (the name \u{201c}{}\u{201d} comes from the folder). Use \u{201c}Search with another name\u{201d}.",
            a.album
        ));
    }
    if let Some(r) = rec {
        if r.status == "none" {
            let reason = r.reason.unwrap_or_else(|| "nothing found".into());
            let due = force || r.version < MATCHER_VERSION || coverart::now_secs() - r.tried_at > RETRY_AFTER_SECS;
            return if due {
                Class::Todo { note, previous: Some(reason) }
            } else {
                Class::NotFound(reason)
            };
        }
    }
    Class::Todo { note, previous: None }
}

// ---------- the report ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtRow {
    pub dir: String,
    pub album: String,
    pub artist: String,
    /// found | not_found | skipped | had_art | pending
    pub status: &'static str,
    pub reason: String,
    pub source: Option<String>,
    pub cover_track_id: i64,
}

pub fn report(conn: &Connection) -> Result<Vec<ArtRow>> {
    let albums = library::album_entries(conn)?;
    let mut rows = Vec::with_capacity(albums.len());
    for a in &albums {
        let (status, reason, source) = match classify(conn, a, false, false) {
            Class::HadArt(d) => ("had_art", format!("Already has a picture in {d}; Echon uses that and never changes it."), None),
            Class::Found(src) => ("found", "Cover saved in Echon's covers folder.".to_string(), Some(src)),
            Class::Skip(why) => ("skipped", why, None),
            Class::NotFound(why) => ("not_found", why, None),
            Class::Todo { previous: Some(why), .. } => ("not_found", format!("{why} (will be searched again)"), None),
            Class::Todo { .. } => ("pending", "Not searched yet.".to_string(), None),
        };
        rows.push(ArtRow {
            dir: a.dir.clone(),
            album: a.album.clone(),
            artist: a.artist.clone(),
            status,
            reason,
            source,
            cover_track_id: a.cover_track_id,
        });
    }
    Ok(rows)
}

// ---------- the background job ----------

fn emit(app: &AppHandle, p: ArtProgress) {
    let _ = app.emit("art", p);
}

fn build_reason(note: Option<&str>, parts: &[String]) -> String {
    let mut s = String::new();
    if let Some(n) = note {
        s.push_str(n);
        s.push_str(". ");
    }
    s.push_str(&parts.join(" \u{b7} "));
    s
}

pub fn run_job(app: &AppHandle, db_path: &Path, covers_dir: &Path, force: bool, cancel: &Arc<AtomicBool>) {
    cancel.store(false, Ordering::SeqCst);
    let mut p = ArtProgress {
        done: false,
        cancelled: false,
        message: "Checking which albums need a cover\u{2026}".into(),
        current: String::new(),
        checked: 0,
        found: 0,
        not_found: 0,
        total: 0,
    };
    emit(app, p.clone());

    let mut busy_count = 0usize;
    let result = (|| -> Result<bool> {
        let conn = db::open(db_path)?;
        let albums = library::album_entries(&conn)?;
        let mut todo: Vec<(&library::AlbumEntry, Option<String>)> = Vec::new();
        // Which albums need a cover: the pictures inside the song files are measured by four helpers
        // at once (a pendrive or an external disk answers slowly, one file at a time takes minutes).
        {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let found: Mutex<Vec<(usize, Option<String>)>> = Mutex::new(Vec::new());
            std::thread::scope(|sc| {
                for _ in 0..4 {
                    sc.spawn(|| {
                        let Ok(c) = db::open(db_path) else { return };
                        loop {
                            if cancel.load(Ordering::SeqCst) {
                                return;
                            }
                            let i = next.fetch_add(1, Ordering::SeqCst);
                            let Some(a) = albums.get(i) else { return };
                            if let Class::Todo { note, .. } = classify(&c, a, force, true) {
                                found.lock().unwrap_or_else(|e| e.into_inner()).push((i, note));
                            }
                        }
                    });
                }
            });
            let mut f = found.into_inner().unwrap_or_else(|e| e.into_inner());
            f.sort_by_key(|x| x.0);
            for (i, note) in f {
                todo.push((&albums[i], note));
            }
        }
        if cancel.load(Ordering::SeqCst) {
            p.cancelled = true;
            return Ok(true);
        }
        p.total = todo.len();
        if todo.is_empty() {
            return Ok(false);
        }
        // Several albums are searched at the same time (the servers still get their polite gaps,
        // see `wait_turn`). While music plays only one worker runs, so the disk and the network
        // stay quiet for the player.
        const WORKERS: usize = 4;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let was_cancelled = AtomicBool::new(false);
        let shared = Arc::new(Mutex::new((p.clone(), 0usize, 0usize))); // (progress, busy, offline in a row)
        std::thread::scope(|sc| {
            for w in 0..WORKERS {
                let (todo, next, stop, was_cancelled, shared) = (&todo, &next, &stop, &was_cancelled, shared.clone());
                sc.spawn(move || {
                    let Ok(conn) = db::open(db_path) else { return };
                    loop {
                        if cancel.load(Ordering::SeqCst) {
                            was_cancelled.store(true, Ordering::SeqCst);
                            return;
                        }
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        if w > 0 && crate::PLAYING.load(Ordering::Relaxed) {
                            if next.load(Ordering::SeqCst) >= todo.len() {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            continue;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some((a, note)) = todo.get(i) else { return };
                        {
                            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                            g.0.current = format!("{} \u{2013} {}", a.artist, a.album);
                            g.0.message = format!("Searching {}/{}", g.0.checked + 1, g.0.total);
                            emit(app, g.0.clone());
                        }
                        let various = a.artist == "Various Artists";
                        let status = {
                            let (app, shared) = (app.clone(), shared.clone());
                            let current = format!("{} \u{2013} {}", a.artist, a.album);
                            move |what: String| {
                                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                                g.0.current = current.clone();
                                g.0.message = format!("Searching {}/{} \u{b7} {what}", g.0.checked + 1, g.0.total);
                                emit(&app, g.0.clone());
                            }
                        };
                        let (outcome, parts) = limited(ALBUM_DEADLINE, cancel.clone(), status, || {
                            find_cover(&a.artist, &a.album, various)
                        });
                        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                        match outcome {
                            Outcome::Cancelled => {
                                was_cancelled.store(true, Ordering::SeqCst);
                                return;
                            }
                            Outcome::Found(f) => {
                                g.2 = 0;
                                if store(&conn, covers_dir, a, f).is_ok() {
                                    g.0.found += 1;
                                } else {
                                    g.0.not_found += 1;
                                }
                            }
                            Outcome::NotFound => {
                                g.2 = 0;
                                let reason = build_reason(note.as_deref(), &parts);
                                let _ = coverart::save_missing(&conn, &a.dir, &a.album, &reason, MATCHER_VERSION);
                                g.0.not_found += 1;
                            }
                            Outcome::Busy => {
                                g.2 = 0;
                                g.1 += 1;
                                let reason = format!(
                                    "The music-info servers were busy or too slow, so this is not final and Echon will try again next time. {}",
                                    build_reason(note.as_deref(), &parts)
                                );
                                let _ = coverart::save_missing(&conn, &a.dir, &a.album, &reason, 0);
                                g.0.not_found += 1;
                            }
                            Outcome::Offline => {
                                g.2 += 1;
                                if g.2 >= 6 {
                                    g.0.message = "No internet connection. The search will continue next time.".into();
                                    stop.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                        g.0.checked += 1;
                    }
                });
            }
        });
        let (done_p, busy, _) = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
        p = done_p;
        busy_count = busy;
        if was_cancelled.load(Ordering::SeqCst) {
            p.cancelled = true;
            return Ok(true);
        }
        if stop.load(Ordering::SeqCst) {
            return Ok(true);
        }
        Ok(false)
    })();

    p.done = true;
    p.current.clear();
    match result {
        Ok(false) if p.total == 0 => p.message = "Album art: nothing missing".into(),
        Ok(false) => {
            p.message = format!("Album art: found {} of {} ({} not found)", p.found, p.total, p.not_found);
            if busy_count > 0 {
                p.message.push_str(&format!(
                    "; {busy_count} were skipped because the servers were busy or slow, press Find missing album art again in a few minutes"
                ));
            }
        }
        Ok(true) if p.cancelled => {
            p.message = format!("Album art search cancelled ({} found so far)", p.found)
        }
        Ok(true) => {}
        Err(e) => p.message = format!("Album art search failed: {e:#}"),
    }
    emit(app, p);
}

/// Search again for one album, optionally with a different artist / album name.
pub fn retry_one(
    db_path: &Path,
    covers_dir: &Path,
    dir: &str,
    album: &str,
    artist: &str,
    search_artist: &str,
    search_album: &str,
) -> Result<String> {
    let conn = db::open(db_path)?;
    let entry = library::AlbumEntry {
        dir: dir.to_string(),
        album: album.to_string(),
        artist: artist.to_string(),
        year: None,
        tracks: 0,
        cover_track_id: 0,
        has_embedded_art: false,
        art_hash: None,
        lang: String::new(),
    };
    let various = search_artist == "Various Artists";
    let (outcome, parts) = limited(ALBUM_DEADLINE, Arc::default(), |_| {}, || {
        find_cover(search_artist, search_album, various)
    });
    match outcome {
        Outcome::Found(f) => {
            let src = f.source;
            store(&conn, covers_dir, &entry, f)?;
            Ok(format!("Found a cover ({src})."))
        }
        Outcome::NotFound => {
            let reason = format!("Searched as \u{201c}{search_artist} \u{2013} {search_album}\u{201d}. {}", parts.join(" \u{b7} "));
            let _ = coverart::save_missing(&conn, dir, album, &reason, MATCHER_VERSION);
            Ok(format!("Nothing found. {}", parts.join(" \u{b7} ")))
        }
        Outcome::Busy => {
            let reason = format!(
                "Searched as \u{201c}{search_artist} \u{2013} {search_album}\u{201d}. The music-info servers were busy or too slow. {}",
                parts.join(" \u{b7} ")
            );
            let _ = coverart::save_missing(&conn, dir, album, &reason, 0);
            Ok(format!("The music-info servers are busy or slow right now. Try again in a minute. {}", parts.join(" \u{b7} ")))
        }
        Outcome::Offline => Err(anyhow!("No internet connection")),
        Outcome::Cancelled => Ok("Search cancelled.".to_string()),
    }
}

/// Save a cover into `<covers>/<Artist>/<Album>.<ext>` and assign it to the album.
pub fn store(conn: &Connection, covers_dir: &Path, a: &library::AlbumEntry, f: Found) -> Result<()> {
    let rel = coverart::relative_path(&a.artist, &a.album, f.ext);
    let mut full: PathBuf = covers_dir.join(&rel);
    // two different albums with the same artist+title: keep both files
    if full.exists() {
        let owner = coverart::art_path(conn, &a.dir, &a.album).ok().flatten();
        if owner.as_deref() != Some(&*full.to_string_lossy()) {
            let tag = artist_key(&a.dir).chars().rev().take(6).collect::<String>();
            full = covers_dir.join(rel.with_file_name(format!(
                "{} [{}].{}",
                coverart::sanitize(&a.album),
                tag,
                f.ext
            )));
        }
    }
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&full, &f.bytes)?;
    coverart::save_found(conn, &a.dir, &a.album, &full.to_string_lossy(), f.source, MATCHER_VERSION)
}

/// Save a cover the user picked by hand (same folder layout).
pub fn store_manual(
    conn: &Connection,
    covers_dir: &Path,
    dir: &str,
    album: &str,
    artist: &str,
    bytes: Vec<u8>,
) -> Result<()> {
    let ext = valid_image(&bytes)
        .ok_or_else(|| anyhow!("that file is not a usable picture (at least {MIN_SIDE} px)"))?;
    let entry = library::AlbumEntry {
        dir: dir.to_string(),
        album: album.to_string(),
        artist: artist.to_string(),
        year: None,
        tracks: 0,
        cover_track_id: 0,
        has_embedded_art: false,
        art_hash: None,
        lang: String::new(),
    };
    store(conn, covers_dir, &entry, Found { bytes, ext, source: "chosen by you" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_ignore_remaster_disc_volume_and_ampersand() {
        assert!(same_title("Back in Black (Remastered)", "Back in Black"));
        assert!(same_title("Greatest Hits - 2009 Remaster", "Greatest Hits"));
        assert!(same_title("Hits Volume 1", "Hits Vol. 1"));
        assert!(same_title("Rock & Roll", "Rock and Roll"));
        assert!(same_title("Thriller (Deluxe Edition)", "Thriller"));
        assert!(same_title("Dark Side of the Moon Disc 1", "Dark Side of the Moon"));
        assert!(!same_title("Thriller", "Bad"));
        assert!(!same_title("Greatest Hits", "Greatest Hits II"));
        assert!(!same_title("Now That's What I Call Music 5", "Now That's What I Call Music 50"));
        assert!(same_title("Led Zeppelin IV", "Led Zeppelin IV (Remastered)"));
        assert!(!same_title("", "Bad"));
    }

    #[test]
    fn multi_artist_strings_are_split() {
        let n = artist_names("Shreya Ghoshal feat. Sonu Nigam");
        assert!(n.contains(&"Shreya Ghoshal".to_string()) && n.contains(&"Sonu Nigam".to_string()));
        assert!(any_artist("The Beatles", &artist_names("Beatles")));
        assert!(any_artist("AC/DC", &artist_names("AC DC")));
        // short fragments of "AC/DC" must not become artists of their own
        assert_eq!(artist_names("AC/DC"), vec!["AC/DC".to_string()]);
        assert!(!any_artist("Someone Else", &artist_names("Adele")));
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn cleans_folder_style_album_names() {
        assert_eq!(clean_album("Kadhalan Flac"), "Kadhalan");
        assert_eq!(clean_album("Dreams of Ordinary Men (Polydor 829 828-2)"), "Dreams of Ordinary Men");
        assert_eq!(clean_album("X&Y (Bonus Disc)"), "X&Y");
        assert_eq!(clean_album("The Essential Judas Priest (CD 2)"), "The Essential Judas Priest");
        assert_eq!(clean_album("Schubert Messen CD2"), "Schubert Messen");
        assert_eq!(clean_album("Michael Bolton - The Essential - Disc 1"), "Michael Bolton - The Essential");
        assert_eq!(
            clean_album("The Complete Studio Recordings - 1970 Led Zeppelin III"),
            "Led Zeppelin III"
        );
        // a year that is the whole point of the title stays
        assert_eq!(clean_album("Sounds Of The Seventies - 1977"), "Sounds Of The Seventies - 1977");
    }

    #[test]
    fn tries_swapped_tags_and_cleaned_names() {
        let v = search_variants("Aashiqui", "Kumar Sanu, Anuradha Paudwal", false);
        assert!(v.iter().any(|x| x.0 == "Kumar Sanu, Anuradha Paudwal" && x.1 == "Aashiqui"));
        let v = search_variants("A.R.Rahman", "Kadhalan Flac", false);
        assert!(v.iter().any(|x| x.0 == "A.R.Rahman" && x.1 == "Kadhalan"));
        // very generic titles are never searched by album name alone
        let v = search_variants("Elton John", "Greatest Hits", false);
        assert!(!v.iter().any(|x| x.0.is_empty()));
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// A local server: with `answer` None it accepts and never replies.
    fn server(answer: Option<&'static str>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for mut c in l.incoming().flatten() {
                if let Some(a) = answer {
                    let _ = c.read(&mut [0u8; 2048]);
                    let _ = c.write_all(a.as_bytes());
                }
                open.push(c);
            }
        });
        url
    }

    fn get(url: &str) -> Result<Option<Value>> {
        get_json(&agent(), url, &[])
    }

    fn cancel_soon() -> Arc<AtomicBool> {
        let c = Arc::new(AtomicBool::new(false));
        let other = c.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            other.store(true, Ordering::SeqCst);
        });
        c
    }

    const BUSY: &str = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 20\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[test]
    fn stalled_server_is_given_up_at_the_time_limit() {
        let url = server(None);
        let start = Instant::now();
        let r = limited(Duration::from_millis(500), Arc::default(), |_| {}, || get(&url));
        assert!(r.unwrap_err().to_string().contains("busy"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cancel_interrupts_a_request_and_a_retry_wait() {
        for url in [server(None), server(Some(BUSY))] {
            let start = Instant::now();
            let r = limited(Duration::from_secs(60), cancel_soon(), |_| {}, || get(&url));
            assert_eq!(r.unwrap_err().to_string(), "cancelled");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn busy_pause_stays_after_the_search_that_saw_it_ends() {
        let url = server(Some(BUSY));
        let _ = limited(Duration::from_millis(500), Arc::default(), |_| {}, || get(&url));
        let start = Instant::now();
        let r = limited(Duration::from_secs(5), Arc::default(), |_| {}, || get(&url));
        assert!(r.unwrap_err().to_string().contains("longer than the time left"));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    static STALLED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    fn stalled(a: &ureq::Agent, _: &[String], _: &str, _: bool) -> Result<SourceOut> {
        get_json(a, STALLED.get_or_init(|| server(None)), &[])?;
        Ok(SourceOut::NoMatch("no match".into()))
    }

    fn empty(_: &ureq::Agent, _: &[String], _: &str, _: bool) -> Result<SourceOut> {
        Ok(SourceOut::NoMatch("no match".into()))
    }

    #[test]
    fn timeout_is_temporary_and_the_next_album_still_runs() {
        let slow: [(&'static str, Src); 2] = [("Empty", empty), ("Stalled", stalled)];
        let run = |sources: &[(&'static str, Src)]| {
            limited(Duration::from_millis(500), Arc::default(), |_| {}, || {
                search_sources(sources, "Seal", "Hits", false).0
            })
        };
        assert!(matches!(run(&slow), Outcome::Busy)); // not remembered as "no cover"
        assert!(matches!(run(&[("Empty", empty)]), Outcome::NotFound));
    }

    #[test]
    fn status_names_the_wait() {
        let url = server(Some(BUSY));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        let _ = limited(Duration::from_secs(60), cancel_soon(), move |t| log.borrow_mut().push(t), || get(&url));
        assert!(seen.borrow().iter().any(|t| t.contains("retry 1 of 2, waiting")));
    }
}
