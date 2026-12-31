//! Songs you own twice (metadata fixes, round 2).
//!
//! Two files are the same song when their title, artist and album are the same (letters and digits
//! only, capitals ignored) and their lengths are within 3 seconds. A song that also sits on a
//! "Best of" album is not a copy: only the same song on the same album counts. A "(Live)" or "(Remix)" version has a
//! different title, so it is never mixed up with the studio one.
//!
//! Of every group Echon picks the best copy: lossless before lossy, then more bits, a higher sample
//! rate, a higher bitrate, a bigger file. Nothing is deleted or changed: the other copies are only
//! left out of mixes and popular-song matches. The Quick fix page lists the groups so the person can
//! pick another copy ("Use this one") or show a copy again ("Keep both").
//!
//! The table `dupes` has one row per song that belongs to a group:
//!   status 'auto'   - an extra copy, hidden from mixes
//!   status 'kept'   - an extra copy the person wants shown
//!   status 'pinned' - the copy the person chose as the one to use (best_id = its own id)
//! Songs that are the best copy of an unpinned group have no row of their own: their extra copies
//! point at them with best_id.

use crate::library::TITLE_SQL;
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

/// SQL condition (table alias `t`): this song is a lower-quality copy that is left out everywhere
/// (lists, albums, artists, mixes) unless Settings > "Also show lower-quality copies" is on.
pub const HIDDEN_SQL: &str = "(t.missing = 1 OR (EXISTS (SELECT 1 FROM dupes d WHERE d.track_id = t.id AND d.status = 'auto') AND NOT EXISTS (SELECT 1 FROM settings s WHERE s.key = 'show_low_quality' AND s.value = '1')))";
/// The same for queries that read `tracks` without an alias.
pub const HIDDEN_PLAIN: &str = "(tracks.missing = 1 OR (EXISTS (SELECT 1 FROM dupes d WHERE d.track_id = tracks.id AND d.status = 'auto') AND NOT EXISTS (SELECT 1 FROM settings s WHERE s.key = 'show_low_quality' AND s.value = '1')))";

const SAME_SONG_MS: i64 = 3000;

struct Cand {
    id: i64,
    key: String,
    ms: i64,
    score: (u8, i64, i64, i64, i64),
}

/// An album title without edition words: "Divide", "Divide (Deluxe Edition)" and "DIVIDE" give the
/// same key. Titles that are only a symbol ("\u{f7}") keep that symbol, so two such albums stay apart.
fn album_key(album: &str) -> String {
    let t = crate::albummatch::title_tokens(album);
    if t.is_empty() {
        album.split(|c| c == '(' || c == '[').next().unwrap_or("").trim().to_lowercase()
    } else {
        t.join(" ")
    }
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

fn load(conn: &Connection) -> Result<Vec<Cand>> {
    let sql = format!(
        "SELECT t.id, {TITLE_SQL},
                trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist,''), t.album_artist, '')),
                COALESCE(t.duration_ms, 0), COALESCE(t.codec,''), COALESCE(t.bit_depth,0),
                COALESCE(t.sample_rate,0), COALESCE(t.bitrate_kbps,0), t.size,
                COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, '')
         FROM tracks t WHERE t.missing = 0"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        let title: String = r.get(1)?;
        let artist: String = r.get(2)?;
        let codec: String = r.get(4)?;
        let album: String = r.get(9)?;
        let lossless = matches!(codec.to_lowercase().as_str(), "flac" | "wav");
        Ok((
            r.get::<_, i64>(0)?,
            norm(&title),
            format!("{}|{}", norm(&artist), album_key(&album)),
            r.get::<_, i64>(3)?,
            (lossless as u8, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?, r.get::<_, i64>(8)?),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, title, artist, ms, score) = row?;
        if title.chars().count() >= 2 && !artist.starts_with('|') && ms > 0 {
            out.push(Cand { id, key: format!("{artist}|{title}"), ms, score });
        }
    }
    Ok(out)
}

/// Groups of ids that are the same song (two or more each).
fn groups(cands: Vec<Cand>) -> Vec<Vec<Cand>> {
    let mut by_key: HashMap<String, Vec<Cand>> = HashMap::new();
    for c in cands {
        by_key.entry(c.key.clone()).or_default().push(c);
    }
    let mut out = Vec::new();
    for (_, mut v) in by_key {
        if v.len() < 2 {
            continue;
        }
        v.sort_by_key(|c| c.ms);
        let mut cur: Vec<Cand> = Vec::new();
        let mut start = 0;
        for c in v {
            if !cur.is_empty() && c.ms - start > SAME_SONG_MS {
                if cur.len() > 1 {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
            if cur.is_empty() {
                start = c.ms;
            }
            cur.push(c);
        }
        if cur.len() > 1 {
            out.push(cur);
        }
    }
    out
}

/// Finds the groups and saves them. What the person decided ('kept', 'pinned') stays.
/// Returns (groups, extra copies hidden from mixes).
pub fn detect(conn: &Connection) -> Result<(i64, i64)> {
    let found = groups(load(conn)?);
    let old: HashMap<i64, String> = {
        let mut stmt = conn.prepare("SELECT track_id, status FROM dupes")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let tx = conn.unchecked_transaction()?;
    // a missing song keeps the choice made by hand ("kept" / "pinned") for when it returns
    tx.execute("DELETE FROM dupes WHERE status = 'auto' OR track_id IN (SELECT id FROM tracks WHERE missing = 0)", [])?;
    for g in &found {
        let pinned = g.iter().find(|c| old.get(&c.id).map(String::as_str) == Some("pinned"));
        let best = pinned
            .or_else(|| g.iter().max_by(|a, b| a.score.cmp(&b.score).then(b.id.cmp(&a.id))))
            .map(|c| c.id)
            .unwrap_or(g[0].id);
        for c in g {
            if c.id == best {
                if pinned.is_some() {
                    tx.execute("INSERT INTO dupes(track_id, best_id, status) VALUES (?1, ?1, 'pinned')", [c.id])?;
                }
                continue;
            }
            let status = if old.get(&c.id).map(String::as_str) == Some("kept") { "kept" } else { "auto" };
            tx.execute(
                "INSERT INTO dupes(track_id, best_id, status) VALUES (?1, ?2, ?3)",
                params![c.id, best, status],
            )?;
        }
    }
    tx.commit()?;
    let hidden: i64 = conn.query_row("SELECT count(*) FROM dupes WHERE status = 'auto'", [], |r| r.get(0))?;
    Ok((found.len() as i64, hidden))
}

/// "Use this one": this copy becomes the one to use, the others are hidden again.
pub fn pin(conn: &Connection, track_id: i64) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    // the group = this song's current best and every copy pointing at it
    let best: i64 = tx
        .query_row("SELECT best_id FROM dupes WHERE track_id = ?1", [track_id], |r| r.get(0))
        .unwrap_or(track_id);
    tx.execute("DELETE FROM dupes WHERE track_id = ?1 AND status = 'pinned'", [best])?;
    tx.execute("DELETE FROM dupes WHERE track_id = ?1", [track_id])?;
    tx.execute("UPDATE dupes SET best_id = ?1, status = CASE status WHEN 'kept' THEN 'kept' ELSE 'auto' END WHERE best_id = ?2", params![track_id, best])?;
    if best != track_id {
        tx.execute("INSERT OR REPLACE INTO dupes(track_id, best_id, status) VALUES (?1, ?2, 'auto')", params![best, track_id])?;
    }
    tx.execute("INSERT OR REPLACE INTO dupes(track_id, best_id, status) VALUES (?1, ?1, 'pinned')", [track_id])?;
    tx.commit()?;
    Ok(())
}

/// "Keep both": show this extra copy again (`keep` = true), or hide it (false).
pub fn keep(conn: &Connection, track_id: i64, keep: bool) -> Result<()> {
    conn.execute(
        "UPDATE dupes SET status = ?2 WHERE track_id = ?1 AND status != 'pinned'",
        params![track_id, if keep { "kept" } else { "auto" }],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Copy {
    pub track_id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub codec: String,
    pub bit_depth: i64,
    pub sample_rate: i64,
    pub bitrate_kbps: i64,
    pub path: String,
    pub best: bool,
    pub kept: bool,
}

/// Every group, best copy first, for the review page (at most `limit` groups).
pub fn list(conn: &Connection, limit: usize) -> Result<Vec<Vec<Copy>>> {
    let sql = format!(
        "SELECT t.id, {TITLE_SQL}, COALESCE(t.artist, t.album_artist, ''),
                COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''),
                COALESCE(t.codec,''), COALESCE(t.bit_depth,0), COALESCE(t.sample_rate,0), COALESCE(t.bitrate_kbps,0), t.path,
                d.best_id, d.status
         FROM dupes d JOIN tracks t ON t.id = d.track_id
         WHERE t.missing = 0
         ORDER BY d.best_id, t.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(9)?,
            r.get::<_, String>(10)?,
            Copy {
                track_id: r.get(0)?,
                title: r.get(1)?,
                artist: r.get(2)?,
                album: r.get(3)?,
                codec: r.get(4)?,
                bit_depth: r.get(5)?,
                sample_rate: r.get(6)?,
                bitrate_kbps: r.get(7)?,
                path: r.get(8)?,
                best: false,
                kept: false,
            },
        ))
    })?;
    let mut by_best: Vec<(i64, Vec<Copy>)> = Vec::new();
    for row in rows {
        let (best, status, mut c) = row?;
        c.kept = status == "kept";
        c.best = status == "pinned";
        match by_best.last_mut() {
            Some((b, v)) if *b == best => v.push(c),
            _ => by_best.push((best, vec![c])),
        }
    }
    let mut out = Vec::new();
    for (best, mut v) in by_best.into_iter().take(limit) {
        // an unpinned best copy has no row of its own: load it
        if !v.iter().any(|c| c.track_id == best) {
            let sql = format!(
                "SELECT t.id, {TITLE_SQL}, COALESCE(t.artist, t.album_artist, ''),
                        COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''),
                        COALESCE(t.codec,''), COALESCE(t.bit_depth,0), COALESCE(t.sample_rate,0), COALESCE(t.bitrate_kbps,0), t.path
                 FROM tracks t WHERE t.id = ?1"
            );
            if let Ok(c) = conn.query_row(&sql, [best], |r| {
                Ok(Copy {
                    track_id: r.get(0)?,
                    title: r.get(1)?,
                    artist: r.get(2)?,
                    album: r.get(3)?,
                    codec: r.get(4)?,
                    bit_depth: r.get(5)?,
                    sample_rate: r.get(6)?,
                    bitrate_kbps: r.get(7)?,
                    path: r.get(8)?,
                    best: true,
                    kept: false,
                })
            }) {
                v.insert(0, c);
            }
        } else {
            v.sort_by_key(|c| !(c.track_id == best));
            if let Some(c) = v.iter_mut().find(|c| c.track_id == best) {
                c.best = true;
            }
        }
        out.push(v);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn add(conn: &Connection, path: &str, title: &str, artist: &str, codec: &str, bits: i64, ms: i64) -> i64 {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,bit_depth,duration_ms,title,artist,album,added_at,scanned_at)
             VALUES (?1,1,5000,?2,?3,?4,?5,?6,'The Eminem Show',0,0)",
            params![path, codec, bits, ms, title, artist],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn editions_of_one_album_are_the_same_album() {
        assert_eq!(album_key("\u{f7}"), album_key("\u{f7} (Deluxe)"));
        assert_ne!(album_key("\u{f7}"), album_key("\u{d7}"));
        assert_eq!(album_key("Divide (Deluxe Edition)"), album_key("DIVIDE"));
        assert_ne!(album_key("Divide"), album_key("Greatest Hits"));
    }

    #[test]
    fn finds_copies_picks_the_best_and_respects_choices() {
        let conn = db::open_in_memory().unwrap();
        let mp3 = add(&conn, "/a/Stan.mp3", "Stan", "Eminem", "mp3", 0, 404_000);
        let flac16 = add(&conn, "/b/stan.flac", "STAN", "eminem", "flac", 16, 404_900);
        let flac24 = add(&conn, "/c/Stan.flac", "Stan!", "Eminem", "flac", 24, 405_500);
        let live = add(&conn, "/d/Stan live.flac", "Stan (Live)", "Eminem", "flac", 16, 404_000);
        let other_len = add(&conn, "/e/Stan.flac", "Stan", "Eminem", "flac", 16, 250_000);
        let _solo = add(&conn, "/f/Lose Yourself.flac", "Lose Yourself", "Eminem", "flac", 16, 326_000);

        assert_eq!(detect(&conn).unwrap(), (1, 2));
        let hidden = |id: i64| -> bool {
            conn.query_row("SELECT count(*) FROM dupes WHERE track_id = ?1 AND status = 'auto'", [id], |r| r.get::<_, i64>(0)).unwrap() == 1
        };
        assert!(hidden(mp3) && hidden(flac16));
        assert!(!hidden(flac24) && !hidden(live) && !hidden(other_len));

        // the person picks the 16 bit copy: it stays the best after a new search
        pin(&conn, flac16).unwrap();
        detect(&conn).unwrap();
        assert!(hidden(flac24) && hidden(mp3) && !hidden(flac16));

        // "Keep both" shows an extra copy again, and survives a new search
        keep(&conn, mp3, true).unwrap();
        detect(&conn).unwrap();
        assert!(!hidden(mp3));

        let g = list(&conn, 10).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].len(), 3);
        assert_eq!(g[0][0].track_id, flac16);
        assert!(g[0][0].best);
    }
}
