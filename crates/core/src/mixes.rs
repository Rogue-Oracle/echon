//! Data for the Home screen: genres, the hi-res shelf, "continue listening" and the
//! offline "Made for you" mixes. Everything is built from your own library and your
//! play history on this computer; nothing is sent anywhere.

use crate::artists;
use crate::dupes::HIDDEN_SQL;
use crate::tempo::SLOW_SQL;
use crate::library::{artist_key, effective_album, parent_dir};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Params};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// The song's genre as shown (a fix that was applied wins over the tag).
const GENRE: &str = "trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'genre' AND f.status = 'applied'), t.genre, ''))";
/// The song's artist as shown.
const ARTIST: &str = "trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist, ''), t.album_artist, ''))";
const NOT_PEOPLE: &str = "('various artists', 'unknown artist', 'unknown')";
const MIX_SIZE: usize = 100;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn log_play(conn: &Connection, track_id: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO plays(track_id, played_at) VALUES (?1, ?2)",
        params![track_id, now()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Genres
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct GenreRow {
    pub name: String,
    pub tracks: i64,
}

/// Letters and digits only, lower case: "Hip-Hop", "hip hop" and "HipHop" are the same key.
pub(crate) fn gkey(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// The genres named in one genre tag as (key, name to show). A tag can hold several
/// ("Hip-Hop/Rap", "Rock; Pop"); spelling variants and synonyms become one genre:
/// Rap / Hip-Hop / Hip Hop = "Hip hop", RnB / R&B = "R&B", OST / Score = "Soundtrack", ...
/// Placeholders such as "Unknown" or "(17)" are ignored.
pub fn split_genre(raw: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in raw.split(|c: char| matches!(c, ';' | ',' | '/' | '\\' | '|' | '\u{0}')) {
        let p = part.trim();
        let mut k = gkey(p);
        if k.is_empty() || k.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if matches!(k.as_str(), "unknown" | "none" | "other" | "undefined" | "genre" | "misc" | "miscellaneous" | "various") {
            continue;
        }
        if let Some(base) = k.strip_suffix("music") {
            if matches!(base, "pop" | "rock" | "classical" | "jazz" | "country" | "folk" | "metal" | "blues" | "dance" | "latin" | "world" | "indie") {
                k = base.to_string();
            }
        }
        let (key, shown): (String, String) = match k.as_str() {
            "hiphop" | "rap" | "hiphoprap" | "raphiphop" | "hiphopandrap" | "rapandhiphop" | "hiphopr" | "hiphopraprb" => {
                ("hiphop".into(), "Hip hop".into())
            }
            "rb" | "rnb" | "randb" | "rhythmandblues" | "rhythmnblues" | "contemporaryrb" => ("rb".into(), "R&B".into()),
            "electronic" | "electronica" | "electro" | "electronicdance" => ("electronic".into(), "Electronic".into()),
            "soundtrack" | "ost" | "originalsoundtrack" | "score" | "filmscore" | "motionpicturesoundtrack" | "soundtracks" => {
                ("soundtrack".into(), "Soundtrack".into())
            }
            "classical" => ("classical".into(), "Classical".into()),
            "pop" => ("pop".into(), "Pop".into()),
            "rock" => ("rock".into(), "Rock".into()),
            "jazz" => ("jazz".into(), "Jazz".into()),
            "blues" => ("blues".into(), "Blues".into()),
            "country" => ("country".into(), "Country".into()),
            "folk" => ("folk".into(), "Folk".into()),
            "metal" => ("metal".into(), "Metal".into()),
            _ => (k.clone(), p.to_string()),
        };
        if !out.iter().any(|(kk, _)| *kk == key) {
            out.push((key, shown));
        }
    }
    out
}

/// Genres with their song counts, biggest first. A song counts once for each of its genres.
pub fn genres(conn: &Connection) -> Result<Vec<GenreRow>> {
    genres_in(conn, "")
}

/// The same, only for the songs of one language ("" = all languages).
pub fn genres_in(conn: &Connection, lang: &str) -> Result<Vec<GenreRow>> {
    let only = crate::lang::cond("t", lang);
    let sql = format!("SELECT {GENRE} FROM tracks t WHERE (t.genre IS NOT NULL OR EXISTS (SELECT 1 FROM fixes f WHERE f.track_id = t.id AND f.field = 'genre')) AND NOT {HIDDEN_SQL}{only}");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    // key -> (spelling -> count, total)
    let mut by: HashMap<String, (HashMap<String, i64>, i64)> = HashMap::new();
    for raw in rows {
        for (key, shown) in split_genre(&raw?) {
            let e = by.entry(key).or_default();
            *e.0.entry(shown).or_insert(0) += 1;
            e.1 += 1;
        }
    }
    let mut out: Vec<GenreRow> = by
        .into_values()
        .map(|(spell, total)| {
            let name = spell
                .into_iter()
                .max_by(|x, y| x.1.cmp(&y.1).then_with(|| y.0.cmp(&x.0)))
                .map(|(n, _)| n)
                .unwrap_or_default();
            GenreRow { name, tracks: total }
        })
        .collect();
    out.sort_by(|a, b| b.tracks.cmp(&a.tracks).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(out)
}

/// This song is an extra copy of a song you own twice (see `dupes`).
fn is_hidden(conn: &Connection, id: i64) -> bool {
    conn.query_row(&format!("SELECT 1 FROM tracks t WHERE t.id = ?1 AND {HIDDEN_SQL}"), [id], |_| Ok(()))
        .optional()
        .ok()
        .flatten()
        .is_some()
}

fn ids_with<P: Params>(conn: &Connection, sql: &str, p: P) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(p, |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Song ids of one genre, in the order of the SQL given (the genre is matched by `split_genre`).
fn genre_ids_ordered(conn: &Connection, name: &str, order: &str) -> Result<Vec<i64>> {
    genre_ids_ordered_in(conn, name, order, "")
}

fn genre_ids_ordered_in(conn: &Connection, name: &str, order: &str, lang: &str) -> Result<Vec<i64>> {
    let only = crate::lang::cond("t", lang);
    let target = match split_genre(name).into_iter().next() {
        Some((k, _)) => k,
        None => gkey(name),
    };
    let sql = format!("SELECT t.id, {GENRE} FROM tracks t WHERE NOT {HIDDEN_SQL}{only} ORDER BY {order}");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, raw) = row?;
        if split_genre(&raw).iter().any(|(k, _)| *k == target) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Songs of one genre in browsing order (artist -> album -> track).
pub fn genre_ids(conn: &Connection, name: &str) -> Result<Vec<i64>> {
    genre_ids_ordered(
        conn,
        name,
        "COALESCE(t.artist, t.album_artist, '') COLLATE NOCASE, t.album COLLATE NOCASE, t.disc_no, t.track_no, t.title COLLATE NOCASE",
    )
}

/// The same, only for the songs of one language ("" = all languages).
pub fn genre_ids_in(conn: &Connection, name: &str, lang: &str) -> Result<Vec<i64>> {
    genre_ids_ordered_in(
        conn,
        name,
        "COALESCE(t.artist, t.album_artist, '') COLLATE NOCASE, t.album COLLATE NOCASE, t.disc_no, t.track_no, t.title COLLATE NOCASE",
        lang,
    )
}

fn shuffle(v: &mut [i64]) {
    let mut x: u64 = (now() as u64) ^ 0x9E37_79B9_7F4A_7C15;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let j = (x % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

// ---------------------------------------------------------------------------
// Album shelves (Home)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Shelf {
    pub dir: String,
    pub album: String,
    pub artist: String,
    pub cover_track_id: i64,
    /// Quality such as "24/96" (hi-res shelf only).
    pub badge: String,
}

fn quality(bit_depth: i64, sample_rate: i64) -> String {
    let khz = sample_rate as f64 / 1000.0;
    let k = if khz.fract().abs() < f64::EPSILON { format!("{}", khz as i64) } else { format!("{khz:.1}") };
    if bit_depth > 0 {
        format!("{bit_depth}/{k}")
    } else {
        format!("{k} kHz")
    }
}

/// Albums with hi-res songs (more than 16 bit or above 48 kHz, not MP3), best first.
pub fn hires_albums(conn: &Connection, limit: usize) -> Result<Vec<Shelf>> {
    struct Acc {
        artist: String,
        cover: i64,
        n: i64,
        best_bd: i64,
        best_sr: i64,
    }
    let sql = format!(
        "SELECT t.id, t.path, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''), {ARTIST}, COALESCE(t.bit_depth,0), COALESCE(t.sample_rate,0)
         FROM tracks t
         WHERE t.codec != 'mp3' AND (t.bit_depth > 16 OR t.sample_rate > 48000) AND NOT {HIDDEN_SQL}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    let mut map: HashMap<(String, String), Acc> = HashMap::new();
    for row in rows {
        let (id, path, album, artist, bd, sr) = row?;
        let key = (parent_dir(&path), effective_album(&path, &album));
        let acc = map.entry(key).or_insert(Acc { artist, cover: id, n: 0, best_bd: 0, best_sr: 0 });
        acc.n += 1;
        if bd * sr > acc.best_bd * acc.best_sr {
            acc.best_bd = bd;
            acc.best_sr = sr;
        }
    }
    let mut all: Vec<((String, String), Acc)> = map.into_iter().collect();
    all.sort_by(|a, b| {
        (b.1.best_bd * b.1.best_sr, b.1.n)
            .cmp(&(a.1.best_bd * a.1.best_sr, a.1.n))
            .then_with(|| a.0 .1.to_lowercase().cmp(&b.0 .1.to_lowercase()))
    });
    Ok(all
        .into_iter()
        .take(limit)
        .map(|((dir, album), a)| Shelf {
            dir,
            album,
            artist: a.artist,
            cover_track_id: a.cover,
            badge: quality(a.best_bd, a.best_sr),
        })
        .collect())
}

fn shelves_from(rows: Vec<(i64, String, String, String)>, limit: usize) -> Vec<Shelf> {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for (id, path, album, artist) in rows {
        let key = (parent_dir(&path), effective_album(&path, &album));
        if !seen.insert(key.clone()) {
            continue;
        }
        out.push(Shelf { dir: key.0, album: key.1, artist, cover_track_id: id, badge: String::new() });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// "Continue listening": albums you played last. Before you have played anything
/// it shows the albums added most recently. The bool is true for the first case.
pub fn recent_albums(conn: &Connection, limit: usize) -> Result<(bool, Vec<Shelf>)> {
    let read = |sql: String| -> Result<Vec<(i64, String, String, String)>> {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let played = read(format!(
        "SELECT t.id, t.path, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''), {ARTIST}
         FROM (SELECT track_id, MAX(played_at) AS m FROM plays GROUP BY track_id ORDER BY m DESC LIMIT 120) p
         JOIN tracks t ON t.id = p.track_id WHERE t.missing = 0 ORDER BY p.m DESC"
    ))?;
    let shelves = shelves_from(played, limit);
    if !shelves.is_empty() {
        return Ok((true, shelves));
    }
    let added = read(format!(
        "SELECT t.id, t.path, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''), {ARTIST}
         FROM tracks t WHERE NOT {HIDDEN_SQL} ORDER BY t.added_at DESC, t.id DESC LIMIT 600"
    ))?;
    Ok((false, shelves_from(added, limit)))
}

// ---------------------------------------------------------------------------
// "Made for you" mixes (rule based, offline)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Mix {
    /// artist | genre | decade | late | forgotten
    pub kind: String,
    /// artist name, genre name or decade start; empty for late / forgotten
    pub key: String,
    pub title: String,
    /// "Why this mix?"
    pub reason: String,
    pub count: i64,
}

/// The songs of a mix (random order, up to 100).
pub fn mix_ids(conn: &Connection, kind: &str, key: &str) -> Result<Vec<i64>> {
    match kind {
        "artist" => ids_with(
            conn,
            &format!("SELECT t.id FROM tracks t WHERE lower({ARTIST}) = lower(?1) AND NOT {HIDDEN_SQL} ORDER BY random() LIMIT {MIX_SIZE}"),
            [key],
        ),
        "genre" => {
            let mut ids = genre_ids_ordered(conn, key, "t.id")?;
            ids.retain(|id| !is_hidden(conn, *id));
            shuffle(&mut ids);
            ids.truncate(MIX_SIZE);
            Ok(ids)
        }
        "decade" => {
            let start: i64 = key.parse().unwrap_or(0);
            ids_with(
                conn,
                &format!("SELECT t.id FROM tracks t WHERE t.year >= ?1 AND t.year < ?1 + 10 AND NOT {HIDDEN_SQL} ORDER BY random() LIMIT {MIX_SIZE}"),
                [start],
            )
        }
        "late" => {
            // what you play late at night (the larger half) ...
            let mut ids = ids_with(
                conn,
                &format!(
                    "SELECT t.id FROM plays p JOIN tracks t ON t.id = p.track_id
                     WHERE CAST(strftime('%H', p.played_at, 'unixepoch', 'localtime') AS INTEGER) NOT BETWEEN 4 AND 21
                       AND NOT {HIDDEN_SQL}
                     GROUP BY t.id ORDER BY count(*) DESC, random() LIMIT {}",
                    MIX_SIZE * 3 / 5
                ),
                [],
            )?;
            // ... and slow, calm songs found by listening to the music (needs the tempo scan)
            let slow = ids_with(
                conn,
                &format!(
                    "SELECT t.id FROM tempo x JOIN tracks t ON t.id = x.track_id
                     WHERE {SLOW_SQL} AND NOT {HIDDEN_SQL}
                     ORDER BY random() LIMIT {MIX_SIZE}"
                ),
                [],
            )?;
            let have: HashSet<i64> = ids.iter().copied().collect();
            for id in slow {
                if ids.len() >= MIX_SIZE {
                    break;
                }
                if !have.contains(&id) {
                    ids.push(id);
                }
            }
            shuffle(&mut ids);
            Ok(ids)
        }
        "forgotten" => ids_with(
            conn,
            &format!(
                "SELECT t.id FROM tracks t
                 WHERE NOT EXISTS (SELECT 1 FROM plays p WHERE p.track_id = t.id AND p.played_at > ?1)
                   AND NOT {HIDDEN_SQL}
                 ORDER BY random() LIMIT {MIX_SIZE}"
            ),
            [now() - 365 * 86_400],
        ),
        _ => Ok(vec![]),
    }
}

// ---------------------------------------------------------------------------
// "Similar artists" mixes (the names come from the internet, the songs from your library)
// ---------------------------------------------------------------------------

/// Up to `n` artists to build "similar artists" mixes from: the ones you play most (at least
/// 3 plays), or the biggest artists in the library before you have any history.
pub fn seed_artists(conn: &Connection, n: usize) -> Result<Vec<String>> {
    let pick = |sql: String| -> Result<Vec<String>> {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let by_plays = pick(format!(
        "SELECT a FROM (SELECT {ARTIST} AS a FROM plays p JOIN tracks t ON t.id = p.track_id WHERE t.missing = 0)
         WHERE a != '' AND lower(a) NOT IN {NOT_PEOPLE}
         GROUP BY lower(a) HAVING count(*) >= 3 ORDER BY count(*) DESC LIMIT {n}"
    ))?;
    if !by_plays.is_empty() {
        return Ok(by_plays);
    }
    pick(format!(
        "SELECT a FROM (SELECT {ARTIST} AS a FROM tracks t WHERE t.missing = 0)
         WHERE a != '' AND lower(a) NOT IN {NOT_PEOPLE}
         GROUP BY lower(a) HAVING count(*) >= 8 ORDER BY count(*) DESC LIMIT {n}"
    ))
}

/// The two halves of a "similar to <seed>" mix: (the seed's own songs, at most 30, and songs of
/// the similar artists you own, at most 70, taking turns between artists). `similar` = names the
/// internet gave. Each half is in random order.
pub fn similar_parts(conn: &Connection, seed: &str, similar: &[String]) -> Result<(Vec<i64>, Vec<i64>)> {
    let seed_key = artist_key(seed);
    let keys: HashSet<String> = similar.iter().map(|s| artist_key(s)).filter(|k| !k.is_empty() && *k != seed_key).collect();
    let by = artists::ids_by_artist(conn, &keys)?;

    let mut own = artists::song_ids(conn, seed)?;
    shuffle(&mut own);
    own.truncate(30);
    let taken: HashSet<i64> = own.iter().copied().collect();

    // take turns between the similar artists so no single one fills the mix
    let mut pools: Vec<Vec<i64>> = by.into_values().collect();
    pools.sort_by(|a, b| b.len().cmp(&a.len()));
    for p in &mut pools {
        shuffle(p);
    }
    let mut others: Vec<i64> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut round = 0;
    while others.len() < MIX_SIZE - 30 {
        let mut any = false;
        for p in &pools {
            if let Some(&id) = p.get(round) {
                any = true;
                if !taken.contains(&id) && seen.insert(id) {
                    others.push(id);
                }
            }
        }
        if !any {
            break;
        }
        round += 1;
    }
    others.truncate(MIX_SIZE - 30);
    Ok((own, others))
}

/// A "similar to <seed>" mix: the seed's own songs mixed with songs of similar artists you own.
/// Random order, up to 100 songs.
pub fn similar_ids(conn: &Connection, seed: &str, similar: &[String]) -> Result<Vec<i64>> {
    let (own, others) = similar_parts(conn, seed, similar)?;
    let mut all = own;
    all.extend(others);
    shuffle(&mut all);
    all.truncate(MIX_SIZE);
    Ok(all)
}

/// Mixes that make sense for this library and history (a mix with too few songs is left out).
pub fn mixes(conn: &Connection) -> Result<Vec<Mix>> {
    let mut out: Vec<Mix> = Vec::new();
    let total_plays: i64 = conn.query_row("SELECT count(*) FROM plays", [], |r| r.get(0))?;

    // 1. Artist mix: the artist you play most, else the biggest artist in the library
    let by_plays: Option<String> = conn
        .query_row(
            &format!(
                "SELECT a FROM (SELECT {ARTIST} AS a FROM plays p JOIN tracks t ON t.id = p.track_id WHERE t.missing = 0)
                 WHERE a != '' AND lower(a) NOT IN {NOT_PEOPLE}
                 GROUP BY lower(a) HAVING count(*) >= 3 ORDER BY count(*) DESC LIMIT 1"
            ),
            [],
            |r| r.get(0),
        )
        .optional()?;
    let (artist, reason) = match by_plays {
        Some(a) => (Some(a), "Because you play them most"),
        None => {
            let a: Option<String> = conn
                .query_row(
                    &format!(
                        "SELECT a FROM (SELECT {ARTIST} AS a FROM tracks t WHERE t.missing = 0)
                         WHERE a != '' AND lower(a) NOT IN {NOT_PEOPLE}
                         GROUP BY lower(a) ORDER BY count(*) DESC LIMIT 1"
                    ),
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            (a, "The biggest artist in your library")
        }
    };
    if let Some(a) = artist {
        let n = mix_ids(conn, "artist", &a)?.len() as i64;
        if n >= 5 {
            out.push(Mix { kind: "artist".into(), key: a.clone(), title: format!("{a} mix"), reason: reason.into(), count: n });
        }
    }

    // 2. Late night: songs you play after 10 pm (needs some history)
    let night: i64 = conn.query_row(
        "SELECT count(*) FROM plays
         WHERE CAST(strftime('%H', played_at, 'unixepoch', 'localtime') AS INTEGER) NOT BETWEEN 4 AND 21",
        [],
        |r| r.get(0),
    )?;
    let slow: i64 = conn
        .query_row(&format!("SELECT count(*) FROM tempo x WHERE {SLOW_SQL}"), [], |r| r.get(0))
        .unwrap_or(0);
    if night >= 10 || slow >= 20 {
        let n = mix_ids(conn, "late", "")?.len() as i64;
        if n >= 5 {
            let reason = match (night >= 10, slow >= 20) {
                (true, true) => "Slow, calm songs, and what you play after 10 pm",
                (true, false) => "Songs you play after 10 pm",
                _ => "Slow, calm songs from your library",
            };
            out.push(Mix { kind: "late".into(), key: String::new(), title: "Late night".into(), reason: reason.into(), count: n });
        }
    }

    // 3. Decade: the decade with most songs
    let decade: Option<(i64, i64)> = conn
        .query_row(
            &format!(
                "SELECT (t.year / 10) * 10 AS d, count(*) AS c FROM tracks t
             WHERE t.year >= 1950 AND NOT {HIDDEN_SQL} GROUP BY d ORDER BY c DESC LIMIT 1"
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((d, c)) = decade {
        if c >= 15 {
            out.push(Mix {
                kind: "decade".into(),
                key: d.to_string(),
                title: format!("{d}s mix"),
                reason: format!("Your {d}s songs"),
                count: c.min(MIX_SIZE as i64),
            });
        }
    }

    // 4. Genre: your biggest genre
    if let Some(g) = genres(conn)?.into_iter().find(|g| g.tracks >= 20) {
        out.push(Mix {
            kind: "genre".into(),
            key: g.name.clone(),
            title: format!("{} mix", g.name),
            reason: "Your biggest genre".into(),
            count: g.tracks.min(MIX_SIZE as i64),
        });
    }

    // 5. Forgotten gems
    let n = mix_ids(conn, "forgotten", "")?.len() as i64;
    if n >= 20 {
        out.push(Mix {
            kind: "forgotten".into(),
            key: String::new(),
            title: "Forgotten gems".into(),
            reason: if total_plays > 0 { "Not played in a year".into() } else { "Songs you have not played yet".into() },
            count: n,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn add(conn: &Connection, path: &str, artist: &str, album: &str, genre: &str, sr: i64, bd: i64) {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,sample_rate,bit_depth,title,artist,album,genre,year,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,?3,?1,?4,?5,?6,2004,0,0)",
            params![path, sr, bd, artist, album, genre],
        )
        .unwrap();
    }

    #[test]
    fn genres_hires_and_mixes_work_on_a_small_library() {
        let conn = db::open_in_memory().unwrap();
        for i in 0..8 {
            add(&conn, &format!("/m/Kind/{i}.flac"), "Miles", "Kind of Blue", "Jazz", 192000, 24);
        }
        for i in 0..8 {
            add(&conn, &format!("/m/Hits/{i}.flac"), "Eminem", "Hits", "hip hop", 44100, 16);
        }
        add(&conn, "/m/Hits/x.flac", "Eminem", "Hits", "Hip Hop", 44100, 16);
        add(&conn, "/m/Hits/y.flac", "Eminem", "Hits", "Hip-Hop/Rap", 44100, 16);
        add(&conn, "/m/Hits/z.flac", "Eminem", "Hits", "Rap", 44100, 16);

        let g = genres(&conn).unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].name, "Hip hop");
        assert_eq!(g[0].tracks, 11); // hip hop, Hip Hop, Hip-Hop/Rap and Rap are one genre
        assert_eq!(genre_ids(&conn, "JAZZ").unwrap().len(), 8);
        assert_eq!(genre_ids(&conn, "rap").unwrap().len(), 11);
        let sp = split_genre("R&B/Soul; (17); Unknown");
        assert_eq!(sp.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), ["R&B", "Soul"]);

        let hi = hires_albums(&conn, 5).unwrap();
        assert_eq!(hi.len(), 1);
        assert_eq!((hi[0].album.as_str(), hi[0].badge.as_str()), ("Kind of Blue", "24/192"));

        let (from_plays, recent) = recent_albums(&conn, 5).unwrap();
        assert!(!from_plays);
        assert_eq!(recent.len(), 2);

        let m = mixes(&conn).unwrap();
        assert!(m.iter().any(|x| x.kind == "artist" && x.title == "Eminem mix"));
        assert!(m.iter().any(|x| x.kind == "decade"));
        log_play(&conn, 1).unwrap();
        assert!(!mix_ids(&conn, "artist", "eminem").unwrap().is_empty());
    }

    #[test]
    fn similar_mix_uses_only_similar_artists_you_own() {
        let conn = db::open_in_memory().unwrap();
        for i in 0..8 {
            add(&conn, &format!("/m/E/{i}.flac"), "Eminem", "Hits", "Rap", 44100, 16);
        }
        for i in 0..5 {
            add(&conn, &format!("/m/D/{i}.flac"), "Dr. Dre", "2001", "Rap", 44100, 16);
            add(&conn, &format!("/m/F/{i}.flac"), "50 Cent", "Curtis", "Rap", 44100, 16);
        }
        for i in 0..8 {
            add(&conn, &format!("/m/K/{i}.flac"), "Miles", "Kind of Blue", "Jazz", 44100, 16);
        }
        let similar = vec!["Dr Dre".to_string(), "50 Cent".to_string(), "Nobody I Own".to_string(), "Eminem".to_string()];
        let ids = similar_ids(&conn, "Eminem", &similar).unwrap();
        let artist_of = |id: i64| -> String {
            conn.query_row("SELECT artist FROM tracks WHERE id = ?1", [id], |r| r.get::<_, String>(0)).unwrap()
        };
        let who: HashSet<String> = ids.iter().map(|&i| artist_of(i)).collect();
        assert!(who.contains("Eminem") && who.contains("Dr. Dre") && who.contains("50 Cent"));
        assert!(!who.contains("Miles"));
        assert_eq!(ids.len(), 8 + 10); // all of Eminem (under 30), all of both similar artists, no repeats
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());

        // plays decide the seed artists
        assert_eq!(seed_artists(&conn, 3).unwrap().len(), 2); // Eminem and Miles have 8 songs, Dre/50 only 5
        for _ in 0..3 {
            log_play(&conn, 1).unwrap();
        }
        assert_eq!(seed_artists(&conn, 3).unwrap(), vec!["Eminem".to_string()]);
    }
}
