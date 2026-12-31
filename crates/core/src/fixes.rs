//! Metadata fixes (round 1 and round 2).
//!
//! Nothing here ever writes to a music file. A fix is a row in the `fixes` table
//! (Echon's own database in the app-data folder). The library queries show the
//! fixed value while the row's status is 'applied'; "Use original" marks it
//! 'rejected' and Echon never proposes that same fix again.
//!
//! First fixes:
//!   * track_no : songs of an album get their proper track order from the numbers
//!                in their file names ("03 - Title.flac") when the tags are
//!                missing or repeat a number.
//!   * genre    : a song with no genre gets the genre most of the same artist's
//!                other songs have.
//!   * artist   : "Eminem feat. Dido" is shown under "Eminem".
//! Round 2 (see `tidy`):
//!   * title    : download tags, web addresses, a leading track number, underscores removed.
//!   * album    : format words ("Kadhalan Flac"), download tags, underscores removed.
//!   (For these two `old` is left empty: the original is read from the song's own tag.)
//!
//! A fix whose confidence is at least `AUTO_AT` is applied automatically; the
//! rest wait for the person's OK on the Quick fix page.

use crate::library::{artist_key, effective_album, parent_dir};
use crate::tidy::{self, Kind};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

/// Fixes at or above this confidence are applied without asking.
pub const AUTO_AT: f64 = 0.85;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub track_id: i64,
    pub field: &'static str,
    pub old: Option<String>,
    pub new: String,
    pub reason: String,
    pub confidence: f64,
}

struct Raw {
    id: i64,
    title: String,
    path: String,
    artist: String,
    album_artist: String,
    album: String,
    track_no: Option<i64>,
    disc_no: Option<i64>,
    genre: String,
}

fn load(conn: &Connection) -> Result<Vec<Raw>> {
    let mut stmt = conn.prepare(
        "SELECT id, path, COALESCE(artist,''), COALESCE(album_artist,''), COALESCE(album,''),
                track_no, disc_no, COALESCE(genre,''), COALESCE(title,'')
         FROM tracks WHERE missing = 0",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Raw {
            id: r.get(0)?,
            path: r.get(1)?,
            artist: r.get::<_, String>(2)?.trim().to_string(),
            album_artist: r.get::<_, String>(3)?.trim().to_string(),
            album: r.get(4)?,
            track_no: r.get(5)?,
            disc_no: r.get(6)?,
            genre: r.get::<_, String>(7)?.trim().to_string(),
            title: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The track number a file name starts with: "03 - Title" -> 3, "7. Title" -> 7,
/// "1-02 Title" (disc-track) -> 2. None when the name does not start with one.
pub fn file_number(path: &str) -> Option<i64> {
    let stem = std::path::Path::new(path).file_stem()?.to_string_lossy().into_owned();
    let s = stem.trim_start();
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 3 {
        return None;
    }
    let rest = &s[digits.len()..];
    match rest.chars().next() {
        Some(' ') | Some('.') | Some('-') | Some('_') | Some(')') => {}
        _ => return None,
    }
    if rest.starts_with('-') {
        let second: String = rest[1..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if !second.is_empty() && second.len() <= 3 {
            return second.parse::<i64>().ok().filter(|n| *n > 0);
        }
    }
    digits.parse::<i64>().ok().filter(|n| *n > 0)
}

/// Clean-up of titles and album names (see `tidy`). One fix per song; `old` stays empty.
fn spelling(rows: &[Raw], out: &mut Vec<Candidate>) {
    for r in rows {
        if let Some(t) = tidy::tidy(&r.title, Kind::Title, file_number(&r.path)) {
            out.push(Candidate { track_id: r.id, field: "title", old: None, new: t.text, reason: t.reason.to_string(), confidence: t.confidence });
        }
        if let Some(a) = tidy::tidy(&r.album, Kind::Album, None) {
            out.push(Candidate { track_id: r.id, field: "album", old: None, new: a.text, reason: a.reason.to_string(), confidence: a.confidence });
        }
    }
}

/// Cover pictures are filed under (folder, album name). When an album fix changes the name that is
/// shown, the saved cover moves with it (`applying` = true), or moves back on "Use original".
fn sync_album_art(conn: &Connection, track_id: i64, applying: bool) -> Result<()> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT t.path, COALESCE(t.album,''), (SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album')
             FROM tracks t WHERE t.id = ?1",
            [track_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((path, album, Some(new))) = row else { return Ok(()) };
    let dir = parent_dir(&path);
    let (from, to) = if applying { (album, new) } else { (new, album) };
    if from != to {
        conn.execute(
            "UPDATE OR IGNORE album_art SET album = ?3 WHERE dir = ?1 AND album = ?2",
            params![dir, from, to],
        )?;
    }
    Ok(())
}

fn track_order(rows: &[Raw], out: &mut Vec<Candidate>) {
    let mut groups: HashMap<(String, String), Vec<&Raw>> = HashMap::new();
    for r in rows {
        groups
            .entry((parent_dir(&r.path), effective_album(&r.path, &r.album)))
            .or_default()
            .push(r);
    }
    for (_, g) in groups {
        if g.len() < 2 {
            continue;
        }
        // every file name must carry a number, and the numbers must not repeat
        let Some(nums) = g.iter().map(|r| file_number(&r.path)).collect::<Option<Vec<i64>>>()
        else {
            continue;
        };
        let mut seen_file = HashSet::new();
        let unique = g
            .iter()
            .zip(nums.iter())
            .all(|(r, n)| seen_file.insert((r.disc_no.unwrap_or(1), *n)));
        if !unique {
            continue;
        }
        // only touch albums whose tags are really wrong: missing or repeated numbers
        let mut seen_tag = HashSet::new();
        let mut broken = false;
        for r in &g {
            match r.track_no {
                Some(n) if n > 0 => {
                    if !seen_tag.insert((r.disc_no.unwrap_or(1), n)) {
                        broken = true;
                    }
                }
                _ => broken = true,
            }
        }
        if !broken {
            continue;
        }
        for (r, n) in g.iter().zip(nums.iter()) {
            if r.track_no == Some(*n) {
                continue;
            }
            out.push(Candidate {
                track_id: r.id,
                field: "track_no",
                old: r.track_no.map(|v| v.to_string()),
                new: n.to_string(),
                reason: "Track number taken from the file name".to_string(),
                confidence: 0.92,
            });
        }
    }
}

fn genres(rows: &[Raw], out: &mut Vec<Candidate>) {
    let who = |r: &Raw| -> String {
        if r.artist.is_empty() {
            r.album_artist.clone()
        } else {
            r.artist.clone()
        }
    };
    // artist key -> lowercase genre -> (spelling, count)
    let mut by: HashMap<String, HashMap<String, (String, u32)>> = HashMap::new();
    for r in rows {
        if r.genre.is_empty() {
            continue;
        }
        let a = who(r);
        if a.is_empty() {
            continue;
        }
        let e = by
            .entry(artist_key(&a))
            .or_default()
            .entry(r.genre.to_lowercase())
            .or_insert((r.genre.clone(), 0));
        e.1 += 1;
    }
    for r in rows {
        if !r.genre.is_empty() {
            continue;
        }
        let a = who(r);
        if a.is_empty() {
            continue;
        }
        let Some(m) = by.get(&artist_key(&a)) else { continue };
        let total: u32 = m.values().map(|v| v.1).sum();
        if total < 3 {
            continue;
        }
        let Some((name, count)) = m
            .values()
            .max_by(|x, y| x.1.cmp(&y.1).then_with(|| y.0.cmp(&x.0)))
            .map(|v| (v.0.clone(), v.1))
        else {
            continue;
        };
        let share = count as f64 / total as f64;
        if share < 0.6 {
            continue;
        }
        let confidence = share * if total >= 5 { 1.0 } else { 0.9 };
        out.push(Candidate {
            track_id: r.id,
            field: "genre",
            old: None,
            reason: format!("Most of {a}'s other songs are tagged {name}"),
            new: name,
            confidence,
        });
    }
}

const FEAT: &[&str] = &[
    " (feat.", " [feat.", " (ft.", " [ft.", " (featuring ", " [featuring ", " feat.", " ft.",
    " featuring ", " feat ", " ft ",
];

/// "Eminem feat. Dido" / "Eminem (ft. Dido)" -> "Eminem".
pub fn strip_feat(name: &str) -> Option<String> {
    let low = name.to_ascii_lowercase(); // same byte layout as `name`
    let mut cut: Option<usize> = None;
    for p in FEAT {
        if let Some(i) = low.find(p) {
            cut = Some(cut.map_or(i, |c| c.min(i)));
        }
    }
    let i = cut?;
    let main = name[..i].trim().trim_end_matches(|c: char| c == '(' || c == '[').trim();
    if main.chars().count() < 2 {
        None
    } else {
        Some(main.to_string())
    }
}

fn featured(rows: &[Raw], out: &mut Vec<Candidate>) {
    let known: HashSet<String> = rows
        .iter()
        .filter(|r| !r.artist.is_empty() && strip_feat(&r.artist).is_none())
        .map(|r| artist_key(&r.artist))
        .collect();
    for r in rows {
        let Some(main) = strip_feat(&r.artist) else { continue };
        let confidence = if known.contains(&artist_key(&main)) { 0.95 } else { 0.7 };
        out.push(Candidate {
            track_id: r.id,
            field: "artist",
            old: Some(r.artist.clone()),
            reason: "Featured artists are listed under the main artist".to_string(),
            new: main,
            confidence,
        });
    }
}

/// Finds fixes and saves them (applied or waiting, depending on confidence).
/// What the person already decided is kept: approved fixes stay, "use original" stays.
/// Returns the number of fixes waiting for approval.
pub fn detect(conn: &Connection) -> Result<i64> {
    let rows = load(conn)?;
    let mut cands: Vec<Candidate> = Vec::new();
    track_order(&rows, &mut cands);
    genres(&rows, &mut cands);
    featured(&rows, &mut cands);
    spelling(&rows, &mut cands);

    let tx = conn.unchecked_transaction()?;
    let mut seen: HashSet<(i64, String)> = HashSet::new();
    for c in &cands {
        seen.insert((c.track_id, c.field.to_string()));
        let existing: Option<(String, i64)> = tx
            .query_row(
                "SELECT status, auto FROM fixes WHERE track_id = ?1 AND field = ?2",
                params![c.track_id, c.field],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let auto = c.confidence >= AUTO_AT;
        let status = if auto { "applied" } else { "pending" };
        match existing {
            // the person decided already: leave it alone
            Some((s, a)) if s == "rejected" || (s == "applied" && a == 0) => {}
            Some(_) => {
                tx.execute(
                    "UPDATE fixes SET old = ?3, new = ?4, reason = ?5, confidence = ?6,
                                      status = ?7, auto = ?8
                     WHERE track_id = ?1 AND field = ?2",
                    params![c.track_id, c.field, c.old, c.new, c.reason, c.confidence, status, auto as i64],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO fixes(track_id, field, old, new, reason, confidence, status, auto)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![c.track_id, c.field, c.old, c.new, c.reason, c.confidence, status, auto as i64],
                )?;
            }
        }
    }
    // fixes Echon suggested earlier that no longer apply (tags changed) are dropped
    let stored: Vec<(i64, String, String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT f.track_id, f.field, f.status, f.auto FROM fixes f JOIN tracks t ON t.id = f.track_id
             WHERE t.missing = 0",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (id, field, status, auto) in stored {
        let keep = status == "rejected"
            || (status == "applied" && auto == 0)
            || seen.contains(&(id, field.clone()));
        if !keep {
            tx.execute("DELETE FROM fixes WHERE track_id = ?1 AND field = ?2", params![id, field])?;
        }
    }
    tx.commit()?;
    // saved covers follow an album fix that is now in effect
    let applied_albums: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT track_id FROM fixes WHERE field = 'album' AND status = 'applied'")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for id in applied_albums {
        sync_album_art(conn, id, true)?;
    }
    Ok(summary(conn)?.0)
}

/// (waiting for approval, applied)
pub fn summary(conn: &Connection) -> Result<(i64, i64)> {
    let one = |status: &str| -> rusqlite::Result<i64> {
        conn.query_row("SELECT count(*) FROM fixes WHERE status = ?1", [status], |r| r.get(0))
    };
    Ok((one("pending")?, one("applied")?))
}

#[derive(Debug, Clone)]
pub struct FixRow {
    pub track_id: i64,
    pub field: String,
    pub old: Option<String>,
    pub new: String,
    pub reason: String,
    pub confidence: f64,
    pub status: String,
    pub auto: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
}

/// Pending and applied fixes (rejected ones are hidden), grouped by field then album.
pub fn list(conn: &Connection, limit: usize) -> Result<Vec<FixRow>> {
    let mut stmt = conn.prepare(
        "SELECT f.track_id, f.field,
                COALESCE(f.old, CASE f.field WHEN 'title' THEN t.title WHEN 'album' THEN t.album END),
                f.new, f.reason, f.confidence, f.status, f.auto,
                COALESCE(t.title,''), COALESCE(t.artist, t.album_artist, ''),
                COALESCE(t.album,''), t.path
         FROM fixes f JOIN tracks t ON t.id = f.track_id
         WHERE f.status != 'rejected' AND t.missing = 0
         ORDER BY f.field, t.album COLLATE NOCASE, t.path
         LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit as i64], |r| {
        let album: String = r.get(10)?;
        let path: String = r.get(11)?;
        Ok(FixRow {
            track_id: r.get(0)?,
            field: r.get(1)?,
            old: r.get(2)?,
            new: r.get(3)?,
            reason: r.get(4)?,
            confidence: r.get(5)?,
            status: r.get(6)?,
            auto: r.get::<_, i64>(7)? != 0,
            title: r.get(8)?,
            artist: r.get(9)?,
            album: effective_album(&path, &album),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `status` is "applied" (the person approved it) or "rejected" ("Use original").
pub fn set_status(conn: &Connection, track_id: i64, field: &str, status: &str) -> Result<()> {
    let status = if status == "applied" { "applied" } else { "rejected" };
    conn.execute(
        "UPDATE fixes SET status = ?3, auto = 0 WHERE track_id = ?1 AND field = ?2",
        params![track_id, field, status],
    )?;
    if field == "album" {
        sync_album_art(conn, track_id, status == "applied")?;
    }
    Ok(())
}

/// Approves everything that is waiting. Returns how many.
pub fn apply_all_pending(conn: &Connection) -> Result<usize> {
    let albums: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT track_id FROM fixes WHERE field = 'album' AND status = 'pending'")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let n = conn.execute("UPDATE fixes SET status = 'applied', auto = 0 WHERE status = 'pending'", [])?;
    for id in albums {
        sync_album_art(conn, id, true)?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, library};

    fn add(conn: &Connection, path: &str, title: &str, artist: &str, album: &str, track: Option<i64>, genre: Option<&str>) {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,album,track_no,genre,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,?3,?4,?5,?6,0,0)",
            params![path, title, artist, album, track, genre],
        )
        .unwrap();
    }

    #[test]
    fn reads_track_numbers_from_file_names() {
        assert_eq!(file_number("/m/03 - Intro.flac"), Some(3));
        assert_eq!(file_number("/m/7. Song.mp3"), Some(7));
        assert_eq!(file_number("/m/1-02 Song.flac"), Some(2));
        assert_eq!(file_number("/m/Song.flac"), None);
        assert_eq!(file_number("/m/1999.flac"), None);
    }

    #[test]
    fn strips_featured_artists() {
        assert_eq!(strip_feat("Eminem feat. Dido").as_deref(), Some("Eminem"));
        assert_eq!(strip_feat("Eminem (ft. Dido)").as_deref(), Some("Eminem"));
        assert_eq!(strip_feat("Eminem"), None);
        assert_eq!(strip_feat("Ft. Lauderdale"), None);
    }

    #[test]
    fn fixes_apply_show_and_undo_without_touching_tracks() {
        let conn = db::open_in_memory().unwrap();
        // tags have no numbers, file names do, and are listed out of order
        add(&conn, "/m/A/02 Second.flac", "Second", "Neela", "Solo", None, Some("Pop"));
        add(&conn, "/m/A/01 First.flac", "First", "Neela", "Solo", None, Some("Pop"));
        add(&conn, "/m/A/03 Third.flac", "Third", "Neela", "Solo", None, Some("Pop"));
        add(&conn, "/m/A/04 Fourth.flac", "Fourth", "Neela", "Solo", None, None);
        add(&conn, "/m/B/x.flac", "Duet", "Neela feat. Ravi", "Other", Some(1), Some("Pop"));

        detect(&conn).unwrap();
        // track order and the genre of the 4th song (all Pop) are applied automatically
        let (pending, applied) = summary(&conn).unwrap();
        assert_eq!(pending, 0);
        assert!(applied >= 5);

        let songs = library::album_entry_tracks(&conn, "/m/A", "Solo").unwrap();
        let titles: Vec<_> = songs.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["First", "Second", "Third", "Fourth"]);
        assert_eq!(songs[0].track_no, Some(1));

        // the featured artist is shown under the main artist
        let duet = library::search(&conn, "Duet", 5).unwrap();
        assert_eq!(duet[0].artist, "Neela");

        // "Use original" brings the tag back and the fix never returns
        set_status(&conn, duet[0].id, "artist", "rejected").unwrap();
        assert_eq!(library::search(&conn, "Duet", 5).unwrap()[0].artist, "Neela feat. Ravi");
        detect(&conn).unwrap();
        assert_eq!(library::search(&conn, "Duet", 5).unwrap()[0].artist, "Neela feat. Ravi");

        // the file rows themselves were never changed
        let raw: Option<i64> = conn
            .query_row("SELECT track_no FROM tracks WHERE path = '/m/A/01 First.flac'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(raw, None);
    }

    #[test]
    fn title_and_album_spelling_fixes_show_everywhere_and_cover_follows_the_name() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, "/m/B/03 - Tum Hi Ho.flac", "03 - Tum Hi Ho [SongsPk.com]", "Arijit", "Aashiqui Flac", Some(3), Some("Pop"));
        add(&conn, "/m/B/04 - Chahun Main.flac", "04 - Chahun Main", "Arijit", "Aashiqui Flac", Some(4), Some("Pop"));
        add(&conn, "/m/C/shout.flac", "WHO ARE YOU", "Someone", "Quiet Album", Some(1), Some("Pop"));
        conn.execute(
            "INSERT INTO album_art(dir, album, path, source, status, tried_at) VALUES ('/m/B', 'Aashiqui Flac', '/covers/a.jpg', 'Deezer', 'found', 0)",
            [],
        )
        .unwrap();

        assert_eq!(detect(&conn).unwrap(), 1); // only the ALL CAPS title waits for an OK

        let found = library::search(&conn, "Tum", 5).unwrap();
        assert_eq!(found[0].title, "Tum Hi Ho");
        assert_eq!(found[0].album, "Aashiqui");
        let songs = library::album_entry_tracks(&conn, "/m/B", "Aashiqui").unwrap();
        assert_eq!(songs.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Tum Hi Ho", "Chahun Main"]);
        let moved: i64 = conn.query_row("SELECT count(*) FROM album_art WHERE album = 'Aashiqui'", [], |r| r.get(0)).unwrap();
        assert_eq!(moved, 1);
        let list = list(&conn, 100).unwrap();
        let f = list.iter().find(|f| f.field == "title" && f.new == "Tum Hi Ho").unwrap();
        assert_eq!(f.old.as_deref(), Some("03 - Tum Hi Ho [SongsPk.com]"));

        set_status(&conn, found[0].id, "album", "rejected").unwrap();
        assert_eq!(library::search(&conn, "Tum", 5).unwrap()[0].album, "Aashiqui Flac");
        let back: i64 = conn.query_row("SELECT count(*) FROM album_art WHERE album = 'Aashiqui Flac'", [], |r| r.get(0)).unwrap();
        assert_eq!(back, 1);
        let raw: String = conn.query_row("SELECT title FROM tracks WHERE path = '/m/B/03 - Tum Hi Ho.flac'", [], |r| r.get(0)).unwrap();
        assert_eq!(raw, "03 - Tum Hi Ho [SongsPk.com]");
    }
}
