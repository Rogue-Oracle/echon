//! Artists as people see them: one entry per singer or band, even when a song lists
//! several ("Kumar Sanu, Alka Yagnik", "Eminem feat. Dido"), with their songs and albums.
//! Built from the fixed-up artist names (a fix that was applied wins over the tag).

use crate::dupes::HIDDEN_SQL;
use crate::library::{artist_key, effective_album, parent_dir};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

const ARTIST: &str = "trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist, ''), t.album_artist, ''))";

struct Row {
    id: i64,
    title: String,
    artist: String,
    album_artist: String,
    album: String,
    path: String,
    year: Option<i64>,
    plays: i64,
    has_art: bool,
}

fn load(conn: &Connection) -> Result<Vec<Row>> {
    let sql = format!(
        "SELECT t.id, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'title' AND f.status = 'applied'), t.title, ''), {ARTIST}, COALESCE(t.album_artist,''), COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''),
                t.path, t.year, (SELECT count(*) FROM plays p WHERE p.track_id = t.id), t.has_art
         FROM tracks t WHERE NOT {HIDDEN_SQL}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(Row {
            id: r.get(0)?,
            title: r.get(1)?,
            artist: r.get(2)?,
            album_artist: r.get(3)?,
            album: r.get(4)?,
            path: r.get(5)?,
            year: r.get(6)?,
            plays: r.get(7)?,
            has_art: r.get::<_, i64>(8)? != 0,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// "Kumar Sanu, Alka Yagnik" -> [that text, "Kumar Sanu", "Alka Yagnik"];
/// "Eminem feat. Dido" -> [that text, "Eminem", "Dido"]. The whole text comes first.
pub fn split_artists(name: &str) -> Vec<String> {
    let mut text = name.to_string();
    for sep in [
        " feat. ", " feat ", " ft. ", " ft ", " featuring ", " with ", " & ", " and ", " x ", " vs. ", " vs ", ";", ",", " / ", "/",
    ] {
        text = text.replace(sep, "|");
        let up = sep.to_uppercase();
        if up != sep {
            text = text.replace(&up, "|");
        }
    }
    let mut out = vec![name.trim().to_string()];
    for part in text.split('|') {
        let p = part.trim().trim_matches(|c| c == '(' || c == ')').trim().to_string();
        if artist_key(&p).chars().count() >= 2 && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn fold(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// Does this song belong to the artist with this key (any of the names it lists)?
fn belongs(r: &Row, key: &str) -> bool {
    split_artists(&r.artist).iter().any(|n| artist_key(n) == key)
        || (!r.album_artist.is_empty() && artist_key(&r.album_artist) == key)
}

/// For each wanted artist key, the ids of the songs that artist is on (a song credited to
/// several singers counts for each). Keys nobody in the library matches are left out.
pub fn ids_by_artist(conn: &Connection, keys: &HashSet<String>) -> Result<HashMap<String, Vec<i64>>> {
    let mut out: HashMap<String, Vec<i64>> = HashMap::new();
    for r in load(conn)? {
        let mut hit: HashSet<String> = HashSet::new();
        for n in split_artists(&r.artist) {
            let k = artist_key(&n);
            if keys.contains(&k) {
                hit.insert(k);
            }
        }
        if !r.album_artist.is_empty() {
            let k = artist_key(&r.album_artist);
            if keys.contains(&k) {
                hit.insert(k);
            }
        }
        for k in hit {
            out.entry(k).or_default().push(r.id);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct ArtistHit {
    pub name: String,
    pub tracks: i64,
    pub albums: i64,
    pub cover_track_id: i64,
}

/// Artists whose name matches the typed text, best match first: the exact name, then names that
/// start with it, then names with a word that starts with it, then the rest.
pub fn search(conn: &Connection, query: &str, limit: usize) -> Result<Vec<ArtistHit>> {
    let q = fold(query);
    if q.is_empty() {
        return Ok(vec![]);
    }
    struct Acc {
        spell: HashMap<String, i64>,
        tracks: i64,
        albums: HashSet<(String, String)>,
        cover: i64,
        rank: u8,
    }
    let mut map: HashMap<String, Acc> = HashMap::new();
    let words: Vec<String> = query.split_whitespace().map(fold).filter(|w| !w.is_empty()).collect();
    for r in load(conn)? {
        let mut seen_here: HashSet<String> = HashSet::new();
        let parts = split_artists(&r.artist);
        // a credit list ("A, B", "A feat. B") is not an artist itself; "A & B" can be a duo
        let low = r.artist.to_lowercase();
        let credits = parts.len() > 1
            && (low.contains(',') || low.contains(';') || low.contains(" feat") || low.contains(" ft") || low.contains(" with "));
        for n in parts.into_iter().skip(if credits { 1 } else { 0 }) {
            let k = artist_key(&n);
            let f = fold(&n);
            if f.is_empty() || !seen_here.insert(k.clone()) {
                continue;
            }
            if matches!(n.to_lowercase().as_str(), "various artists" | "unknown artist" | "various" | "unknown") {
                continue;
            }
            let rank = if f == q {
                0
            } else if f.starts_with(&q) {
                1
            } else if n.split_whitespace().any(|w| fold(w).starts_with(&q)) || words.iter().all(|w| f.contains(w.as_str())) {
                2
            } else if f.contains(&q) {
                3
            } else {
                continue;
            };
            let e = map.entry(k).or_insert_with(|| Acc {
                spell: HashMap::new(),
                tracks: 0,
                albums: HashSet::new(),
                cover: r.id,
                rank,
            });
            *e.spell.entry(n).or_insert(0) += 1;
            e.tracks += 1;
            e.albums.insert((parent_dir(&r.path), effective_album(&r.path, &r.album)));
            e.rank = e.rank.min(rank);
        }
    }
    let mut hits: Vec<(u8, ArtistHit)> = map
        .into_values()
        .map(|a| {
            let name = a
                .spell
                .into_iter()
                .max_by(|x, y| x.1.cmp(&y.1).then_with(|| y.0.cmp(&x.0)))
                .map(|(n, _)| n)
                .unwrap_or_default();
            (a.rank, ArtistHit { name, tracks: a.tracks, albums: a.albums.len() as i64, cover_track_id: a.cover })
        })
        .collect();
    hits.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.tracks.cmp(&a.1.tracks))
            .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
    });
    Ok(hits.into_iter().take(limit).map(|h| h.1).collect())
}

#[derive(Debug, Clone)]
pub struct ArtistSong {
    pub id: i64,
    pub title: String,
    pub plays: i64,
}

/// All songs of the artist, in album order (album, then track order is applied by the caller's
/// list view; here: album name, then title).
pub fn songs(conn: &Connection, name: &str) -> Result<Vec<ArtistSong>> {
    let key = artist_key(name);
    let mut rows: Vec<Row> = load(conn)?.into_iter().filter(|r| belongs(r, &key)).collect();
    rows.sort_by(|a, b| {
        a.album.to_lowercase().cmp(&b.album.to_lowercase()).then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    Ok(rows.into_iter().map(|r| ArtistSong { id: r.id, title: r.title, plays: r.plays }).collect())
}

/// Song ids of the artist in browsing order (album, disc, track).
pub fn song_ids(conn: &Connection, name: &str) -> Result<Vec<i64>> {
    let key = artist_key(name);
    let ids: HashSet<i64> = load(conn)?.into_iter().filter(|r| belongs(r, &key)).map(|r| r.id).collect();
    let mut stmt = conn.prepare(
        "SELECT t.id FROM tracks t
         ORDER BY t.album COLLATE NOCASE, t.disc_no, t.track_no, t.title COLLATE NOCASE",
    )?;
    let all = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for id in all {
        let id = id?;
        if ids.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct ArtistAlbum {
    pub dir: String,
    pub album: String,
    pub year: Option<i64>,
    /// How many of this artist's songs are on it.
    pub tracks: i64,
    pub cover_track_id: i64,
}

/// Albums that hold songs of the artist, newest first.
pub fn albums(conn: &Connection, name: &str) -> Result<Vec<ArtistAlbum>> {
    let key = artist_key(name);
    // one entry per folder and album name first (cover = a song with a picture inside, if any) ...
    let mut map: HashMap<(String, String), (ArtistAlbum, bool)> = HashMap::new();
    for r in load(conn)?.into_iter().filter(|r| belongs(r, &key)) {
        let k = (parent_dir(&r.path), effective_album(&r.path, &r.album));
        let e = map.entry(k.clone()).or_insert_with(|| {
            (ArtistAlbum { dir: k.0.clone(), album: k.1.clone(), year: None, tracks: 0, cover_track_id: r.id }, false)
        });
        e.0.tracks += 1;
        if r.has_art && !e.1 {
            e.1 = true;
            e.0.cover_track_id = r.id;
        }
        if let Some(y) = r.year.filter(|y| *y > 0) {
            e.0.year = Some(e.0.year.map_or(y, |old| old.max(y)));
        }
    }
    // ... then the same album on several drives, folders or spellings becomes one album
    let mut entries: Vec<(ArtistAlbum, bool)> = map.into_values().collect();
    entries.sort_by(|a, b| (&a.0.dir, &a.0.album).cmp(&(&b.0.dir, &b.0.album)));
    let refs: Vec<crate::albummatch::AlbumRef> = entries
        .iter()
        .map(|(a, _)| crate::albummatch::AlbumRef {
            artist: name.to_string(),
            title: a.album.clone(),
            year: a.year.and_then(|y| u16::try_from(y).ok()),
            dirs: std::iter::once(a.dir.clone()).collect(),
            track_count: a.tracks.max(0) as usize,
        })
        .collect();
    let mut out: Vec<ArtistAlbum> = Vec::new();
    for g in crate::albummatch::group_albums(&refs) {
        // main member: most songs; the cover comes from a member that has a picture
        let best = g.members.iter().copied().max_by_key(|&i| (entries[i].0.tracks, entries[i].1)).unwrap_or(g.members[0]);
        let mut merged = entries[best].0.clone();
        merged.tracks = g.members.iter().map(|&i| entries[i].0.tracks).sum();
        merged.year = g.members.iter().filter_map(|&i| entries[i].0.year).max();
        if !entries[best].1 {
            if let Some(&i) = g.members.iter().find(|&&i| entries[i].1) {
                merged.cover_track_id = entries[i].0.cover_track_id;
            }
        }
        out.push(merged);
    }
    out.sort_by(|a, b| {
        b.year.unwrap_or(0).cmp(&a.year.unwrap_or(0)).then_with(|| a.album.to_lowercase().cmp(&b.album.to_lowercase()))
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::params;

    fn add(conn: &Connection, path: &str, title: &str, artist: &str, album: &str, year: i64) {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,album,year,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,?3,?4,?5,0,0)",
            params![path, title, artist, album, year],
        )
        .unwrap();
    }

    #[test]
    fn the_same_album_on_two_drives_is_one_album() {
        let conn = db::open_in_memory().unwrap();
        for i in 0..3 {
            add(&conn, &format!("/usb1/Load/{i}.flac"), &format!("t{i}"), "Metallica", "Load", 1996);
        }
        add(&conn, "/usb2/Metallica/Load/9.flac", "t9", "Metallica", "Load", 1996);
        add(&conn, "/usb2/Metallica/Reload/1.flac", "r1", "Metallica", "Reload", 1997);
        let a = albums(&conn, "Metallica").unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a.iter().find(|x| x.album == "Load").unwrap().tracks, 4);
    }

    #[test]
    fn splits_names() {
        assert_eq!(split_artists("Kumar Sanu, Alka Yagnik"), ["Kumar Sanu, Alka Yagnik", "Kumar Sanu", "Alka Yagnik"]);
        assert_eq!(split_artists("Eminem feat. Dido"), ["Eminem feat. Dido", "Eminem", "Dido"]);
        assert_eq!(split_artists("Eminem"), ["Eminem"]);
    }

    #[test]
    fn search_puts_the_artist_first_and_finds_singers_inside_film_albums() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, "/m/Hits/1.flac", "Lose Yourself", "Eminem", "Curtain Call", 2005);
        add(&conn, "/m/Hits/2.flac", "Stan", "Eminem feat. Dido", "Curtain Call", 2005);
        add(&conn, "/m/MMLP/1.flac", "The Real Slim Shady", "Eminem", "The Marshall Mathers LP", 2000);
        add(&conn, "/m/Em2/1.flac", "Something", "Emi Meyer", "Other", 2010);
        add(&conn, "/m/Aashiqui/1.flac", "Dheere Dheere", "Kumar Sanu, Anuradha Paudwal", "Aashiqui", 1990);
        add(&conn, "/m/Deewana/1.flac", "Koi Na Koi", "Kumar Sanu", "Deewana", 1992);

        let hits = search(&conn, "emin", 5).unwrap();
        assert_eq!(hits[0].name, "Eminem");
        assert_eq!((hits[0].tracks, hits[0].albums), (3, 2));
        assert!(hits.iter().all(|h| h.name != "Dido" || h.tracks == 1));

        let ks = search(&conn, "kumar", 5).unwrap();
        assert_eq!(ks[0].name, "Kumar Sanu");
        assert_eq!(ks[0].tracks, 2);

        // the artist page: songs and albums (newest first) of "Eminem"
        assert_eq!(songs(&conn, "Eminem").unwrap().len(), 3);
        let al = albums(&conn, "Eminem").unwrap();
        assert_eq!(al[0].album, "Curtain Call");
        assert_eq!(al[1].album, "The Marshall Mathers LP");
        // singers show up with the film albums they sing in
        assert_eq!(albums(&conn, "Kumar Sanu").unwrap().len(), 2);
    }
}
