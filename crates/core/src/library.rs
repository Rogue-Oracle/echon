use crate::dupes::{HIDDEN_PLAIN, HIDDEN_SQL};
use crate::albummatch::{self, AlbumRef};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone)]
pub struct TrackRow {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub duration_ms: Option<i64>,
    pub channels: Option<u8>,
    pub rg_track_gain: Option<String>,
    pub rg_album_gain: Option<String>,
    pub rg_track_peak: Option<String>,
    pub rg_album_peak: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
}

impl TrackRow {
    /// Quality badge like "FLAC 24/96" or "MP3".
    pub fn badge(&self) -> String {
        let codec = self.codec.to_uppercase();
        match (self.bit_depth, self.sample_rate) {
            (Some(bd), Some(sr)) if self.codec != "mp3" => {
                let khz = sr as f64 / 1000.0;
                if (khz.fract()).abs() < f64::EPSILON {
                    format!("{codec} {bd}/{}", khz as u32)
                } else {
                    format!("{codec} {bd}/{khz:.1}")
                }
            }
            _ => codec,
        }
    }
}

/// The song's title as shown: an applied title fix wins over the tag (table alias `t`).
pub(crate) const TITLE_SQL: &str = "COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'title' AND f.status = 'applied'), t.title, '')";
/// The song's album as shown: an applied album fix wins over the tag (table alias `t`).
pub(crate) const ALBUM_SQL: &str = "COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, '')";

/// Column list shared by every track query (table alias must be `t`).
pub(crate) const COLS: &str = "t.id, t.path, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'title' AND f.status = 'applied'), t.title, ''), \
     COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), t.artist, ''), \
     COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''), t.codec, t.sample_rate, t.bit_depth, t.duration_ms, \
     t.channels, t.rg_track_gain, t.rg_album_gain, t.rg_track_peak, t.rg_album_peak, \
     COALESCE((SELECT CAST(f.new AS INTEGER) FROM fixes f WHERE f.track_id = t.id AND f.field = 'track_no' AND f.status = 'applied'), t.track_no), \
     t.disc_no";

/// Artist -> album -> disc -> track. The artist is the song's own artist tag
/// (falling back to the album artist), so film/compilation albums sort under
/// each singer.
const ORDER: &str = "ORDER BY COALESCE(t.artist, t.album_artist, '') COLLATE NOCASE, \
     t.album COLLATE NOCASE, t.disc_no, t.track_no, t.title COLLATE NOCASE";

pub(crate) fn map_row_at(r: &rusqlite::Row, off: usize) -> rusqlite::Result<TrackRow> {
    Ok(TrackRow {
        id: r.get(off)?,
        path: r.get(off + 1)?,
        title: r.get(off + 2)?,
        artist: r.get(off + 3)?,
        album: r.get(off + 4)?,
        codec: r.get(off + 5)?,
        sample_rate: r.get(off + 6)?,
        bit_depth: r.get(off + 7)?,
        duration_ms: r.get(off + 8)?,
        channels: r.get(off + 9)?,
        rg_track_gain: r.get(off + 10)?,
        rg_album_gain: r.get(off + 11)?,
        rg_track_peak: r.get(off + 12)?,
        rg_album_peak: r.get(off + 13)?,
        track_no: r.get(off + 14)?,
        disc_no: r.get(off + 15)?,
    })
}

fn map_row(r: &rusqlite::Row) -> rusqlite::Result<TrackRow> {
    map_row_at(r, 0)
}

pub fn list(conn: &Connection, limit: usize) -> Result<Vec<TrackRow>> {
    let mut stmt =
        conn.prepare(&format!("SELECT {COLS} FROM tracks t WHERE NOT {HIDDEN_SQL} {ORDER} LIMIT ?1"))?;
    let rows = stmt.query_map([limit as i64], map_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Prefix search over title/artist/album/genre. User input is quoted so
/// FTS5 operators typed by the user cannot break the query.
fn fts_query(query: &str) -> Option<String> {
    let parts: Vec<String> = query
        .split_whitespace()
        .map(|t| format!("\"{}\"*", t.replace('"', "\"\"")))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

pub fn search(conn: &Connection, query: &str, limit: usize) -> Result<Vec<TrackRow>> {
    let Some(fts) = fts_query(query) else {
        return Ok(vec![]);
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM tracks t
         WHERE t.id IN (SELECT rowid FROM tracks_fts WHERE tracks_fts MATCH ?1) AND NOT {HIDDEN_SQL}
         {ORDER} LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![fts, limit as i64], map_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn track_by_id(conn: &Connection, id: i64) -> Result<Option<TrackRow>> {
    let row = conn
        .query_row(&format!("SELECT {COLS} FROM tracks t WHERE t.id = ?1"), [id], map_row)
        .optional()?;
    Ok(row)
}

/// Track ids in browsing order (artist -> album -> track). Empty query = whole
/// library. The UI keeps this list and fetches rows page by page with `by_ids`.
pub fn ids(conn: &Connection, query: &str) -> Result<Vec<i64>> {
    if query.trim().is_empty() {
        let mut stmt = conn.prepare(&format!("SELECT t.id FROM tracks t WHERE NOT {HIDDEN_SQL} {ORDER}"))?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        return Ok(rows.collect::<rusqlite::Result<_>>()?);
    }
    let Some(fts) = fts_query(query) else {
        return Ok(vec![]);
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT t.id FROM tracks t
         WHERE t.id IN (SELECT rowid FROM tracks_fts WHERE tracks_fts MATCH ?1) AND NOT {HIDDEN_SQL}
         {ORDER}"
    ))?;
    let rows = stmt.query_map([fts], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Rows for the given ids, in the same order; ids no longer in the library give None.
pub fn by_ids(conn: &Connection, ids: &[i64]) -> Result<Vec<Option<TrackRow>>> {
    let mut stmt = conn.prepare_cached(&format!("SELECT {COLS} FROM tracks t WHERE t.id = ?1"))?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(stmt.query_row([id], map_row).optional()?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Album browser: albums as "folders", grouped under their artist.
// An album is the tag `album` inside one directory (files without an album tag
// are grouped by their folder name).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AlbumEntry {
    pub dir: String,
    pub album: String,
    /// Album artist if tagged; else the single track artist; else "Various Artists".
    pub artist: String,
    pub year: Option<i64>,
    pub tracks: i64,
    /// A track to take the cover art from (prefers one with embedded art).
    pub cover_track_id: i64,
    /// At least one song of the album has a picture inside the file.
    pub has_embedded_art: bool,
    /// Fingerprint of the picture most songs of this entry carry (None: not known / no picture).
    pub art_hash: Option<i64>,
    /// Language of the album's songs (most songs decide), see `lang`.
    pub lang: String,
}

/// Key used to decide that two artist spellings are the same artist:
/// case, spaces and punctuation are ignored ("AC/DC" == "AC DC" == "ac-dc").
pub fn artist_key(name: &str) -> String {
    let k: String = name.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect();
    if k.is_empty() {
        name.trim().to_lowercase()
    } else {
        k
    }
}

pub fn parent_dir(path: &str) -> String {
    std::path::Path::new(path)
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn effective_album(path: &str, album: &str) -> String {
    let a = album.trim();
    if !a.is_empty() {
        return a.to_string();
    }
    std::path::Path::new(path)
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Unknown album".to_string())
}

pub fn album_entries(conn: &Connection) -> Result<Vec<AlbumEntry>> {
    use std::collections::{BTreeMap, HashMap};

    struct Acc {
        dir: String,
        album: String,
        album_artists: BTreeMap<String, BTreeMap<String, u32>>, // key -> spelling -> count
        artists: BTreeMap<String, BTreeMap<String, u32>>,
        year: Option<i64>,
        tracks: i64,
        cover: Option<i64>,
        any: i64,
        hashes: BTreeMap<i64, u32>,
        langs: BTreeMap<String, u32>,
    }

    let mut stmt = conn.prepare(&format!(
        "SELECT id, path, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = tracks.id AND f.field = 'album' AND f.status = 'applied'), album, ''), album_artist,
                COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = tracks.id AND f.field = 'artist' AND f.status = 'applied'), artist),
                year, has_art, NULLIF(art_hash, 1), COALESCE(lang, 'English') FROM tracks WHERE NOT {HIDDEN_PLAIN}",
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, Option<i64>>(7)?,
            r.get::<_, String>(8)?,
        ))
    })?;

    let mut map: HashMap<(String, String), Acc> = HashMap::new();
    for row in rows {
        let (id, path, album, album_artist, artist, year, has_art, art_hash, lang) = row?;
        let dir = parent_dir(&path);
        let name = effective_album(&path, &album);
        let acc = map.entry((dir.clone(), name.clone())).or_insert_with(|| Acc {
            dir,
            album: name,
            album_artists: BTreeMap::new(),
            artists: BTreeMap::new(),
            year: None,
            tracks: 0,
            cover: None,
            any: id,
            hashes: BTreeMap::new(),
            langs: BTreeMap::new(),
        });
        acc.tracks += 1;
        *acc.langs.entry(lang).or_insert(0) += 1;
        if let Some(h) = art_hash {
            *acc.hashes.entry(h).or_insert(0) += 1;
        }
        if let Some(a) = album_artist.filter(|a| !a.trim().is_empty()) {
            let a = a.trim().to_string();
            *acc.album_artists.entry(artist_key(&a)).or_default().entry(a).or_insert(0) += 1;
        }
        if let Some(a) = artist.filter(|a| !a.trim().is_empty()) {
            let a = a.trim().to_string();
            *acc.artists.entry(artist_key(&a)).or_default().entry(a).or_insert(0) += 1;
        }
        if let Some(y) = year.filter(|y| *y > 0) {
            acc.year = Some(acc.year.map_or(y, |old| old.max(y)));
        }
        if has_art != 0 && acc.cover.is_none() {
            acc.cover = Some(id);
        }
    }

    let mut out: Vec<AlbumEntry> = map
        .into_values()
        .map(|a| {
            // most used spelling of one artist (several spellings = same key)
            let pick = |m: &BTreeMap<String, u32>| -> String {
                m.iter()
                    .max_by(|x, y| x.1.cmp(y.1).then_with(|| y.0.cmp(x.0)))
                    .map(|(s, _)| s.clone())
                    .unwrap_or_default()
            };
            let artist = if a.album_artists.len() == 1 {
                pick(a.album_artists.values().next().unwrap())
            } else if a.album_artists.len() > 1 {
                "Various Artists".to_string()
            } else if a.artists.len() == 1 {
                pick(a.artists.values().next().unwrap())
            } else if a.artists.len() > 1 {
                "Various Artists".to_string()
            } else {
                "Unknown artist".to_string()
            };
            AlbumEntry {
                dir: a.dir,
                album: a.album,
                artist,
                year: a.year,
                tracks: a.tracks,
                cover_track_id: a.cover.unwrap_or(a.any),
                has_embedded_art: a.cover.is_some(),
                art_hash: a.hashes.iter().max_by_key(|(_, n)| **n).map(|(h, _)| *h),
                lang: a.langs.iter().max_by_key(|(_, n)| **n).map(|(l, _)| l.clone()).unwrap_or_else(|| "English".into()),
            }
        })
        .collect();

    // One spelling per artist across the whole library (the one on most albums),
    // so "AC/DC" and "AC DC" end up under a single artist heading.
    let mut spell: HashMap<String, HashMap<String, i64>> = HashMap::new();
    for e in &out {
        *spell.entry(artist_key(&e.artist)).or_default().entry(e.artist.clone()).or_insert(0) += e.tracks;
    }
    let canon: HashMap<String, String> = spell
        .into_iter()
        .map(|(k, m)| {
            let best = m
                .into_iter()
                .max_by(|x, y| x.1.cmp(&y.1).then_with(|| y.0.cmp(&x.0)))
                .map(|(s, _)| s)
                .unwrap_or_default();
            (k, best)
        })
        .collect();
    for e in out.iter_mut() {
        if let Some(c) = canon.get(&artist_key(&e.artist)) {
            e.artist = c.clone();
        }
    }

    out.sort_by_cached_key(|e| {
        (e.artist.to_lowercase(), e.year.unwrap_or(i64::MAX), e.album.to_lowercase())
    });
    Ok(out)
}

/// The songs of one album entry, in the album's track order (disc, then track
/// number; songs without a number come last, by title).
pub fn album_entry_tracks(conn: &Connection, dir: &str, album: &str) -> Result<Vec<TrackRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM tracks t WHERE substr(t.path, 1, ?2) = ?1 AND NOT {HIDDEN_SQL}"
    ))?;
    let rows = stmt.query_map(params![dir, dir.chars().count() as i64], map_row)?;
    let mut out: Vec<TrackRow> = Vec::new();
    for r in rows {
        let r = r?;
        if parent_dir(&r.path) == dir && effective_album(&r.path, &r.album) == album {
            out.push(r);
        }
    }
    out.sort_by_cached_key(|r| {
        (r.disc_no.unwrap_or(1), r.track_no.unwrap_or(u32::MAX), r.title.to_lowercase())
    });
    Ok(out)
}

/// Merge album entries that are really the same album (spelling differences
/// such as "Curtain Call (The Hits)" / "Curtain Call: The Hits"), see `albummatch`.
/// Returns the merged entry plus the indices of the raw entries it was built from.
/// Nothing on disk is changed; this only decides how the library is shown.
/// Albums whose songs carry the same picture inside the file are one album, even when their album
/// tags differ or some songs ended up alone (same picture + same artist, or same picture + same folder).
/// Only the way the library is shown changes; the tags and files stay as they are.
/// Discs of one set sometimes carry different album names; more than this is not one set.
const MAX_ALBUMS_PER_PICTURE: usize = 4;

fn merge_by_picture(raw: &[AlbumEntry], groups: &mut Vec<albummatch::AlbumGroup>) {
    use std::collections::HashMap;
    let n = groups.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut Vec<usize>, x: usize) -> usize {
        let mut r = x;
        while p[r] != r {
            r = p[r];
        }
        let mut c = x;
        while p[c] != r {
            let next = p[c];
            p[c] = r;
            c = next;
        }
        r
    }
    // a picture shared by many differently named albums (a placeholder, a label logo) proves nothing
    let mut used: HashMap<i64, std::collections::HashSet<usize>> = HashMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for h in g.members.iter().filter_map(|&m| raw[m].art_hash) {
            used.entry(h).or_default().insert(gi);
        }
    }
    let mut seen: HashMap<(i64, String), usize> = HashMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for &m in &g.members {
            let e = &raw[m];
            let Some(h) = e.art_hash.filter(|h| used[h].len() <= MAX_ALBUMS_PER_PICTURE) else { continue };
            for scope in [format!("a:{}", artist_key(&e.artist)), format!("d:{}", e.dir)] {
                match seen.get(&(h, scope.clone())) {
                    Some(&other) => {
                        let (a, b) = (find(&mut parent, gi), find(&mut parent, other));
                        if a != b {
                            parent[a.max(b)] = a.min(b);
                        }
                    }
                    None => {
                        seen.insert((h, scope), gi);
                    }
                }
            }
        }
    }
    if (0..n).all(|i| find(&mut parent, i) == i) {
        return;
    }
    let mut merged: Vec<Option<albummatch::AlbumGroup>> = vec![None; n];
    for gi in 0..n {
        let root = find(&mut parent, gi);
        match &mut merged[root] {
            Some(m) => {
                m.members.extend(groups[gi].members.iter().copied());
            }
            slot => *slot = Some(groups[gi].clone()),
        }
    }
    *groups = merged.into_iter().flatten().collect();
}

fn merge_entries(raw: &[AlbumEntry]) -> Vec<(AlbumEntry, Vec<usize>)> {
    let refs: Vec<AlbumRef> = raw
        .iter()
        .map(|e| AlbumRef {
            artist: e.artist.clone(),
            title: e.album.clone(),
            year: e.year.and_then(|y| u16::try_from(y).ok()),
            dirs: std::iter::once(e.dir.clone()).collect(),
            track_count: e.tracks.max(0) as usize,
        })
        .collect();
    let mut groups = albummatch::group_albums(&refs);
    merge_by_picture(raw, &mut groups);
    groups
        .into_iter()
        .map(|g| {
            // main member: most songs, then one with embedded art, then the shorter title
            let mut best = g.members[0];
            for &i in &g.members {
                let (a, b) = (&raw[i], &raw[best]);
                if (a.tracks, a.has_embedded_art, std::cmp::Reverse(a.album.len()))
                    > (b.tracks, b.has_embedded_art, std::cmp::Reverse(b.album.len()))
                {
                    best = i;
                }
            }
            let p = &raw[best];
            let tracks: i64 = g.members.iter().map(|&i| raw[i].tracks).sum();
            let cover = if p.has_embedded_art {
                p.cover_track_id
            } else {
                g.members
                    .iter()
                    .map(|&i| &raw[i])
                    .find(|e| e.has_embedded_art)
                    .map(|e| e.cover_track_id)
                    .unwrap_or(p.cover_track_id)
            };
            let entry = AlbumEntry {
                dir: p.dir.clone(),
                album: p.album.clone(),
                artist: p.artist.clone(),
                year: p.year,
                tracks,
                cover_track_id: cover,
                has_embedded_art: g.members.iter().any(|&i| raw[i].has_embedded_art),
                art_hash: p.art_hash,
                lang: p.lang.clone(),
            };
            (entry, g.members)
        })
        .collect()
}

/// Albums for the library view: like `album_entries`, but spelling variants of
/// the same album are shown as one album.
pub fn merged_album_entries(conn: &Connection) -> Result<Vec<AlbumEntry>> {
    let raw = album_entries(conn)?;
    Ok(merge_entries(&raw).into_iter().map(|(e, _)| e).collect())
}

/// Songs of an album as shown in the library: every entry merged into the one
/// that contains (dir, album), in album order. Falls back to the single entry.
pub fn album_group_tracks(conn: &Connection, dir: &str, album: &str) -> Result<Vec<TrackRow>> {
    let raw = album_entries(conn)?;
    let members: Vec<usize> = merge_entries(&raw)
        .into_iter()
        .map(|(_, m)| m)
        .find(|m| m.iter().any(|&i| raw[i].dir == dir && raw[i].album == album))
        .unwrap_or_default();
    if members.len() <= 1 {
        return album_entry_tracks(conn, dir, album);
    }
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<TrackRow> = Vec::new();
    for i in members {
        for t in album_entry_tracks(conn, &raw[i].dir, &raw[i].album)? {
            if seen.insert(t.id) {
                out.push(t);
            }
        }
    }
    out.sort_by_cached_key(|r| {
        (r.disc_no.unwrap_or(1), r.track_no.unwrap_or(u32::MAX), r.title.to_lowercase())
    });
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct AlbumRow {
    pub artist: String,
    pub album: String,
    pub year: Option<i64>,
    pub tracks: i64,
}

pub fn albums(conn: &Connection) -> Result<Vec<AlbumRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT COALESCE(album_artist, artist, '') AS a, album, MAX(year), count(*)
         FROM tracks WHERE album IS NOT NULL AND NOT {HIDDEN_PLAIN}
         GROUP BY a, album
         ORDER BY a COLLATE NOCASE, album COLLATE NOCASE",
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(AlbumRow { artist: r.get(0)?, album: r.get(1)?, year: r.get(2)?, tracks: r.get(3)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn album_tracks(conn: &Connection, artist: &str, album: &str) -> Result<Vec<TrackRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM tracks t
         WHERE COALESCE(t.album_artist, t.artist, '') = ?1 AND t.album = ?2 AND NOT {HIDDEN_SQL}
         ORDER BY t.disc_no, t.track_no, t.title COLLATE NOCASE"
    ))?;
    let rows = stmt.query_map(params![artist, album], map_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Debug, Clone)]
pub struct ArtistRow {
    pub artist: String,
    pub albums: i64,
    pub tracks: i64,
}

pub fn artists(conn: &Connection) -> Result<Vec<ArtistRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT COALESCE(artist, album_artist, '') AS a, count(DISTINCT album), count(*)
         FROM tracks WHERE NOT {HIDDEN_PLAIN} GROUP BY a ORDER BY a COLLATE NOCASE",
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(ArtistRow { artist: r.get(0)?, albums: r.get(1)?, tracks: r.get(2)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn artist_tracks(conn: &Connection, artist: &str) -> Result<Vec<TrackRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM tracks t
         WHERE COALESCE(t.artist, t.album_artist, '') = ?1 AND NOT {HIDDEN_SQL}
         ORDER BY t.album COLLATE NOCASE, t.disc_no, t.track_no, t.title COLLATE NOCASE"
    ))?;
    let rows = stmt.query_map(params![artist], map_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn folders(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM folders ORDER BY path")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn add_folder(conn: &Connection, path: &str) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO folders(path) VALUES (?1)", [path])?;
    Ok(())
}

/// Removes the folder. Its songs are hidden, not deleted: adding the folder again brings back
/// their playlists, plays and fixes. `forget_missing` deletes them for good.
pub fn remove_folder(conn: &Connection, path: &str) -> Result<()> {
    conn.execute("DELETE FROM folders WHERE path = ?1", [path])?;
    let all: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, path FROM tracks")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let root = std::path::Path::new(path);
    for (id, p) in all {
        if std::path::Path::new(&p).starts_with(root) {
            conn.execute("UPDATE tracks SET missing = 1 WHERE id = ?1", [id])?;
        }
    }
    Ok(())
}

/// (title, artist, path) of every song the scans could not find.
pub fn missing_songs(conn: &Connection) -> Result<Vec<(String, String, String)>> {
    let mut q = conn.prepare(
        "SELECT COALESCE(title, ''), COALESCE(artist, album_artist, ''), path
         FROM tracks WHERE missing = 1 ORDER BY path",
    )?;
    let rows = q.query_map([], |r| {
        let path: String = r.get(2)?;
        Ok((r.get(0)?, r.get(1)?, path.split('\u{1}').next().unwrap_or("").to_string()))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Deletes the missing songs with their playlist entries, plays and fixes.
pub fn forget_missing(conn: &Connection) -> Result<usize> {
    Ok(conn.execute("DELETE FROM tracks WHERE missing = 1", [])?)
}

/// (path, reason) of files and folders the last scan could not read.
pub fn scan_problems(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut q = conn.prepare("SELECT path, error FROM scan_errors ORDER BY path")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// False for a song that is gone or marked missing.
pub fn is_present(conn: &Connection, id: i64) -> Result<bool> {
    let n: i64 = conn.query_row("SELECT count(*) FROM tracks WHERE id = ?1 AND missing = 0", [id], |r| r.get(0))?;
    Ok(n > 0)
}

#[derive(Debug)]
pub struct Stats {
    pub tracks: i64,
    pub albums: i64,
    pub artists: i64,
    pub hires: i64,
    pub errors: i64,
}

pub fn stats(conn: &Connection) -> Result<Stats> {
    let one = |sql: &str| -> rusqlite::Result<i64> { conn.query_row(sql, [], |r| r.get(0)) };
    Ok(Stats {
        tracks: one("SELECT count(*) FROM tracks WHERE missing = 0")?,
        albums: one("SELECT count(DISTINCT COALESCE(album_artist, artist, '') || '|' || COALESCE(album,'')) FROM tracks WHERE missing = 0 AND album IS NOT NULL")?,
        artists: one("SELECT count(DISTINCT COALESCE(album_artist, artist)) FROM tracks WHERE missing = 0 AND COALESCE(album_artist, artist) IS NOT NULL")?,
        hires: one("SELECT count(*) FROM tracks WHERE missing = 0 AND codec != 'mp3' AND (bit_depth > 16 OR sample_rate > 48000)")?,
        errors: one("SELECT count(*) FROM scan_errors")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn add(conn: &Connection, path: &str, title: &str, artist: &str, album: &str, track: i64) {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,album,track_no,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,?3,?4,?5,0,0)",
            params![path, title, artist, album, track],
        )
        .unwrap();
    }

    #[test]
    fn songs_sort_artist_then_album_then_track() {
        let conn = db::open_in_memory().unwrap();
        add(&conn, "/1", "b-side", "Zed", "First", 2);
        add(&conn, "/2", "opener", "Zed", "First", 1);
        add(&conn, "/3", "late", "abba", "Second", 1);
        add(&conn, "/4", "early", "abba", "First", 1);
        let titles: Vec<String> = list(&conn, 10).unwrap().into_iter().map(|r| r.title).collect();
        assert_eq!(titles, ["early", "late", "opener", "b-side"]);

        let a = artists(&conn).unwrap();
        assert_eq!(a[0].artist, "abba");
        assert_eq!(a[0].albums, 2);
        assert_eq!(artist_tracks(&conn, "Zed").unwrap().len(), 2);
    }

    fn add_in(conn: &Connection, path: &str, title: &str, artist: &str, album: Option<&str>, track: Option<i64>) {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,album,track_no,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,?3,?4,?5,0,0)",
            params![path, title, artist, album, track],
        )
        .unwrap();
    }

    #[test]
    fn albums_group_by_folder_and_pick_artist() {
        let conn = db::open_in_memory().unwrap();
        // one folder, one artist, tracks out of order and one without a number
        add_in(&conn, "/m/Solo/b.flac", "Second", "Neela", Some("Solo"), Some(2));
        add_in(&conn, "/m/Solo/a.flac", "First", "Neela", Some("Solo"), Some(1));
        add_in(&conn, "/m/Solo/z.flac", "Bonus", "Neela", Some("Solo"), None);
        // film soundtrack: several singers, no album artist -> Various Artists
        add_in(&conn, "/m/Film/1.flac", "Song A", "Singer1", Some("Film"), Some(1));
        add_in(&conn, "/m/Film/2.flac", "Song B", "Singer2", Some("Film"), Some(2));
        // no album tag at all: grouped by folder name
        add_in(&conn, "/m/Loose Files/x.flac", "Loose", "Someone", None, None);

        let albums = album_entries(&conn).unwrap();
        assert_eq!(albums.len(), 3);
        let solo = albums.iter().find(|a| a.album == "Solo").unwrap();
        assert_eq!((solo.artist.as_str(), solo.tracks), ("Neela", 3));
        let film = albums.iter().find(|a| a.album == "Film").unwrap();
        assert_eq!(film.artist, "Various Artists");
        let loose = albums.iter().find(|a| a.album == "Loose Files").unwrap();
        assert_eq!(loose.artist, "Someone");

        let t = album_entry_tracks(&conn, "/m/Solo", "Solo").unwrap();
        let titles: Vec<_> = t.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["First", "Second", "Bonus"]);

        let ids_all = ids(&conn, "").unwrap();
        assert_eq!(ids_all.len(), 6);
        let rows = by_ids(&conn, &[ids_all[0], 9999]).unwrap();
        assert!(rows[0].is_some() && rows[1].is_none());
    }

    #[test]
    fn same_artist_with_different_spellings_is_merged() {
        let conn = db::open_in_memory().unwrap();
        add_in(&conn, "/m/BiB/1.flac", "Hells Bells", "AC/DC", Some("Back in Black"), Some(1));
        add_in(&conn, "/m/BiB/2.flac", "Shoot to Thrill", "AC DC", Some("Back in Black"), Some(2));
        add_in(&conn, "/m/BiB/3.flac", "Rock and Roll Ain't Noise Pollution", "AC/DC", Some("Back in Black"), Some(3));
        add_in(&conn, "/m/HTH/1.flac", "Highway to Hell", "AC DC", Some("Highway to Hell"), Some(1));

        assert_eq!(artist_key("AC/DC"), artist_key("ac dc"));
        let albums = album_entries(&conn).unwrap();
        assert_eq!(albums.len(), 2);
        // same album (mixed spellings) is NOT "Various Artists", and both albums share one spelling
        assert_eq!(albums[0].artist, albums[1].artist);
        assert_eq!(albums[0].artist, "AC/DC");
    }
    #[test]
    fn spelling_variants_of_one_album_are_merged() {
        let conn = db::open_in_memory().unwrap();
        add_in(&conn, "/m/Eminem/MMLP/1.flac", "Public Service Announcement", "Eminem", Some("The Marshall Mathers LP"), Some(1));
        add_in(&conn, "/m/Hits/1.flac", "Intro", "Eminem", Some("Curtain Call (The Hits)"), Some(1));
        add_in(&conn, "/m/Hits2/1.flac", "Fack", "Eminem", Some("Curtain Call: The Hits"), Some(2));
        add_in(&conn, "/m/Hits2/2.flac", "Business", "Eminem", Some("Curtain Call: The Hits"), Some(3));
        add_in(&conn, "/m/Hits2/3.flac", "Just Lose It", "Eminem", Some("Curtain Call: The Hits"), Some(4));

        assert_eq!(album_entries(&conn).unwrap().len(), 3); // raw: still separate
        let merged = merged_album_entries(&conn).unwrap();
        assert_eq!(merged.len(), 2);
        let cc = merged.iter().find(|a| a.album.starts_with("Curtain Call")).unwrap();
        assert_eq!((cc.album.as_str(), cc.tracks), ("Curtain Call: The Hits", 4));

        // opening it from either spelling gives all four songs
        let t = album_group_tracks(&conn, "/m/Hits", "Curtain Call (The Hits)").unwrap();
        assert_eq!(t.len(), 4);
        assert_eq!(t[0].title, "Intro");
        let t = album_group_tracks(&conn, &cc.dir, &cc.album).unwrap();
        assert_eq!(t.len(), 4);
    }
}
