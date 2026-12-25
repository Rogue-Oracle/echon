//! Lyrics for the song that is playing.
//!
//! Where they come from, best first:
//!   1. a timed `.lrc` file next to the song (same name, e.g. `Song.flac` + `Song.lrc`)
//!   2. the lyrics tag inside the song file (plain text, or timed text in LRC form)
//!   3. lyrics found on the internet (done by the app, saved with `save` below)
//! A timed version always beats a plain one. Nothing is ever written into your music folders:
//! lyrics from the internet live in Echon's own database.

use anyhow::Result;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use crate::pack;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A song without lyrics on the internet is not asked about again for this long.
pub const MISS_SECS: i64 = 30 * 24 * 3600;

/// One line of lyrics. `ms` is when it starts, or -1 when the lyrics have no timing.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub ms: i64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Lyrics {
    /// "LRC file", "song tag", "LRCLIB" ...
    pub source: String,
    /// every line has a start time
    pub synced: bool,
    pub lines: Vec<Line>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Reading text of any common encoding
// ---------------------------------------------------------------------------

/// Text from file bytes: UTF-8 (with or without BOM), UTF-16 with BOM, else Latin-1.
pub fn decode_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let b = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&x| x as char).collect(),
    }
}

// ---------------------------------------------------------------------------
// LRC parsing
// ---------------------------------------------------------------------------

/// "01:23.45", "1:23", "01:23:45" or "01:23,456" in milliseconds.
fn parse_stamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (min, rest) = s.split_once(':')?;
    if min.is_empty() || min.len() > 3 || !min.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (sec, frac) = match rest.find(|c: char| c == '.' || c == ':' || c == ',') {
        Some(p) => (&rest[..p], &rest[p + 1..]),
        None => (rest, ""),
    };
    if sec.is_empty() || sec.len() > 2 || !sec.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !frac.chars().all(|c| c.is_ascii_digit()) || frac.len() > 3 {
        return None;
    }
    let ms_part = match frac.len() {
        0 => 0,
        1 => frac.parse::<i64>().ok()? * 100,
        2 => frac.parse::<i64>().ok()? * 10,
        _ => frac.parse::<i64>().ok()?,
    };
    Some(min.parse::<i64>().ok()? * 60_000 + sec.parse::<i64>().ok()? * 1000 + ms_part)
}

/// Removes enhanced-LRC word times such as `<00:12.50>` from a line.
fn strip_word_times(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        match rest[open..].find('>') {
            Some(close) if parse_stamp(&rest[open + 1..open + close]).is_some() => {
                out.push_str(&rest[..open]);
                rest = &rest[open + close + 1..];
            }
            _ => {
                out.push_str(&rest[..open + 1]);
                rest = &rest[open + 1..];
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Timed lyrics in LRC form. `None` when the text has no time stamps at all.
/// Handles several stamps on one line, `[offset:+500]`, `[ar:..]` style info lines, enhanced
/// word times and stamps with 1, 2 or 3 decimals.
pub fn parse_lrc(text: &str) -> Option<Vec<Line>> {
    let mut offset = 0i64;
    let mut lines: Vec<Line> = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start_matches('\u{feff}').trim();
        let mut stamps: Vec<i64> = Vec::new();
        while rest.starts_with('[') {
            let Some(close) = rest.find(']') else { break };
            let inner = &rest[1..close];
            if let Some(ms) = parse_stamp(inner) {
                stamps.push(ms);
            } else if let Some((k, v)) = inner.split_once(':') {
                if k.trim().eq_ignore_ascii_case("offset") {
                    offset = v.trim().trim_start_matches('+').parse::<i64>().unwrap_or(0);
                }
            }
            rest = rest[close + 1..].trim_start();
        }
        if stamps.is_empty() {
            continue;
        }
        let words = strip_word_times(rest);
        for ms in stamps {
            lines.push(Line { ms, text: words.clone() });
        }
    }
    if lines.is_empty() {
        return None;
    }
    // a positive offset makes the words appear earlier
    for l in &mut lines {
        l.ms = (l.ms - offset).max(0);
    }
    lines.sort_by_key(|l| l.ms);
    Some(lines)
}

/// Plain lyrics: one entry per line, no timing, blank runs collapsed to one blank line.
pub fn parse_plain(text: &str) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for raw in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let t = raw.trim_end().to_string();
        if t.is_empty() && out.last().map_or(true, |l| l.text.is_empty()) {
            continue;
        }
        out.push(Line { ms: -1, text: t });
    }
    while out.last().map_or(false, |l| l.text.is_empty()) {
        out.pop();
    }
    out
}

/// Lyrics from any text: timed when it holds LRC time stamps, plain otherwise.
pub fn from_text(text: &str, source: &str) -> Option<Lyrics> {
    if text.trim().is_empty() {
        return None;
    }
    if let Some(lines) = parse_lrc(text) {
        return Some(Lyrics { source: source.to_string(), synced: true, lines });
    }
    let lines = parse_plain(text);
    if lines.is_empty() {
        None
    } else {
        Some(Lyrics { source: source.to_string(), synced: false, lines })
    }
}

// ---------------------------------------------------------------------------
// Local sources
// ---------------------------------------------------------------------------

/// The `.lrc` file that belongs to a song: same folder, same name, any letter case.
pub fn lrc_path(audio: &Path) -> Option<PathBuf> {
    let dir = audio.parent()?;
    let stem = audio.file_stem()?.to_string_lossy().to_lowercase();
    let exact = dir.join(format!("{}.lrc", audio.file_stem()?.to_string_lossy()));
    if exact.is_file() {
        return Some(exact);
    }
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        let is_lrc = p.extension().map_or(false, |x| x.to_string_lossy().eq_ignore_ascii_case("lrc"));
        let same = p.file_stem().map_or(false, |s| s.to_string_lossy().to_lowercase() == stem);
        if is_lrc && same && p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn from_lrc_file(audio: &Path) -> Option<Lyrics> {
    let p = lrc_path(audio)?;
    let bytes = std::fs::read(&p).ok()?;
    if bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    from_text(&decode_bytes(&bytes), "LRC file")
}

pub fn from_tags(audio: &Path) -> Option<Lyrics> {
    let tagged = Probe::open(audio).ok()?.read().ok()?;
    for tag in tagged.tags() {
        if let Some(text) = tag.get_string(&ItemKey::Lyrics) {
            if let Some(l) = from_text(text, "song tag") {
                return Some(l);
            }
        }
    }
    None
}

/// Lyrics that are on this computer: the best of the `.lrc` file and the song's tag.
pub fn local(audio: &Path) -> Option<Lyrics> {
    let found: Vec<Lyrics> = [from_lrc_file(audio), from_tags(audio)].into_iter().flatten().collect();
    if let Some(i) = found.iter().position(|l| l.synced) {
        return found.into_iter().nth(i);
    }
    found.into_iter().next()
}

// ---------------------------------------------------------------------------
// Lyrics from the internet, kept in Echon's database
// ---------------------------------------------------------------------------

pub fn cached(conn: &Connection, track_id: i64) -> Result<Option<Lyrics>> {
    // stored compressed (a blob); rows saved by 1.0 hold plain text and are read as before
    let row: Option<(String, i64, String)> = conn
        .query_row("SELECT source, synced, text FROM lyrics WHERE track_id = ?1", [track_id], |r| {
            let text = match r.get_ref(2)? {
                ValueRef::Blob(b) => pack::unpack_str(b).unwrap_or_default(),
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => String::new(),
            };
            Ok((r.get(0)?, r.get(1)?, text))
        })
        .optional()?;
    Ok(row.and_then(|(source, synced, text)| {
        let l = from_text(&text, &source)?;
        // a row saved as plain must not turn into timed lyrics by accident
        if synced == 0 && l.synced {
            Some(Lyrics { source, synced: false, lines: parse_plain(&text) })
        } else {
            Some(l)
        }
    }))
}

/// Keeps found lyrics (`text` as the server sent it) and forgets an earlier "nothing found".
pub fn save(conn: &Connection, track_id: i64, source: &str, synced: bool, text: &str) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO lyrics(track_id, source, synced, text, fetched_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![track_id, source, synced as i64, pack::pack_str(text), now()],
    )?;
    conn.execute("DELETE FROM lyrics_miss WHERE track_id = ?1", [track_id])?;
    Ok(())
}

/// Compresses lyrics saved as plain text by Echon 1.0. Returns how many rows were changed.
pub fn repack(conn: &Connection) -> Result<usize> {
    let old: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT track_id, text FROM lyrics WHERE typeof(text) = 'text'")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let tx = conn.unchecked_transaction()?;
    for (id, text) in &old {
        tx.execute("UPDATE lyrics SET text = ?2 WHERE track_id = ?1", params![id, pack::pack_str(text)])?;
    }
    tx.commit()?;
    Ok(old.len())
}

pub fn save_miss(conn: &Connection, track_id: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO lyrics_miss(track_id, tried_at) VALUES (?1, ?2)",
        params![track_id, now()],
    )?;
    Ok(())
}

/// The internet had nothing for this song less than 30 days ago.
pub fn missed_recently(conn: &Connection, track_id: i64) -> bool {
    conn.query_row("SELECT tried_at FROM lyrics_miss WHERE track_id = ?1", [track_id], |r| r.get::<_, i64>(0))
        .optional()
        .ok()
        .flatten()
        .map_or(false, |t| now() - t < MISS_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn stamps_in_every_common_form() {
        assert_eq!(parse_stamp("01:23.45"), Some(83_450));
        assert_eq!(parse_stamp("1:23"), Some(83_000));
        assert_eq!(parse_stamp("00:05.5"), Some(5_500));
        assert_eq!(parse_stamp("00:05,250"), Some(5_250));
        assert_eq!(parse_stamp("00:05:25"), Some(5_250));
        assert_eq!(parse_stamp("ar:Someone"), None);
        assert_eq!(parse_stamp("00:5"), Some(5_000));
        assert_eq!(parse_stamp("abc"), None);
    }

    #[test]
    fn lrc_with_info_lines_repeats_offset_and_word_times() {
        let t = "\u{feff}[ar:Band]\n[ti:Song]\n[offset:+500]\n[00:10.00]First line\n[00:20.00][01:30.00]Chorus <00:20.50>words here\n[00:15.00]\nnot timed\n";
        let l = parse_lrc(t).unwrap();
        let got: Vec<(i64, &str)> = l.iter().map(|x| (x.ms, x.text.as_str())).collect();
        assert_eq!(
            got,
            vec![(9_500, "First line"), (14_500, ""), (19_500, "Chorus words here"), (89_500, "Chorus words here")]
        );
    }

    #[test]
    fn lrc_offset_never_goes_below_zero() {
        let l = parse_lrc("[offset:+2000]\n[00:01.00]Early").unwrap();
        assert_eq!(l[0].ms, 0);
    }

    #[test]
    fn plain_text_is_not_mistaken_for_timed() {
        assert!(parse_lrc("Just some words\nand more words\n[Chorus]\nla la").is_none());
        let l = from_text("Line one\r\nLine two\r\n\r\n\r\n\r\nLine three\r\n\r\n", "song tag").unwrap();
        assert!(!l.synced);
        let t: Vec<&str> = l.lines.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(t, ["Line one", "Line two", "", "Line three"]);
        assert!(l.lines.iter().all(|x| x.ms == -1));
        assert!(from_text("   \n  ", "x").is_none());
    }

    #[test]
    fn timed_text_inside_a_tag_counts_as_timed() {
        let l = from_text("[00:01.00]a\n[00:02.00]b", "song tag").unwrap();
        assert!(l.synced);
        assert_eq!(l.lines.len(), 2);
    }

    #[test]
    fn decodes_utf16_utf8_and_latin1() {
        let mut u16le = vec![0xFF, 0xFE];
        for u in "[00:01.00]Héllo".encode_utf16() {
            u16le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_bytes(&u16le), "[00:01.00]Héllo");
        assert_eq!(decode_bytes(b"\xEF\xBB\xBFabc"), "abc");
        assert_eq!(decode_bytes("naïve".as_bytes()), "naïve");
        assert_eq!(decode_bytes(b"caf\xE9"), "café");
    }

    #[test]
    fn finds_the_lrc_next_to_a_song_whatever_the_letter_case() {
        let dir = std::env::temp_dir().join(format!("echon-lrc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let song = dir.join("My Song.flac");
        std::fs::write(&song, b"x").unwrap();
        assert!(lrc_path(&song).is_none());
        std::fs::write(dir.join("my song.LRC"), "[00:01.00]hello\n[00:03.00]world").unwrap();
        assert!(lrc_path(&song).is_some());
        let l = from_lrc_file(&song).unwrap();
        assert!(l.synced);
        assert_eq!(l.source, "LRC file");
        assert_eq!(l.lines[1].text, "world");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn internet_lyrics_are_cached_and_misses_expire() {
        let conn = db::open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,added_at,scanned_at) VALUES ('/a.flac',1,1,'flac','A',0,0)",
            [],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        assert!(cached(&conn, id).unwrap().is_none());
        save_miss(&conn, id).unwrap();
        assert!(missed_recently(&conn, id));
        conn.execute("UPDATE lyrics_miss SET tried_at = ?1", [now() - MISS_SECS - 10]).unwrap();
        assert!(!missed_recently(&conn, id));
        save(&conn, id, "LRCLIB", true, "[00:01.00]hi\n[00:02.00]there").unwrap();
        let l = cached(&conn, id).unwrap().unwrap();
        assert!(l.synced);
        assert_eq!((l.source.as_str(), l.lines.len()), ("LRCLIB", 2));
        save(&conn, id, "LRCLIB", false, "plain words\nsecond").unwrap();
        assert!(!cached(&conn, id).unwrap().unwrap().synced);

        // a row written as plain text by Echon 1.0 still reads, and can be compressed afterwards
        let lines = "[00:01.00]la la la la la\n".repeat(60);
        conn.execute("UPDATE lyrics SET text = ?1, synced = 1", [&lines]).unwrap();
        assert_eq!(cached(&conn, id).unwrap().unwrap().lines.len(), 60);
        assert_eq!(repack(&conn).unwrap(), 1);
        assert_eq!(repack(&conn).unwrap(), 0);
        let stored: i64 = conn.query_row("SELECT length(text) FROM lyrics", [], |r| r.get(0)).unwrap();
        assert!((stored as usize) * 3 < lines.len());
        assert_eq!(cached(&conn, id).unwrap().unwrap().lines.len(), 60);
    }
}
