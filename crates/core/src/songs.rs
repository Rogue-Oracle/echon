//! The Songs page: every song in the library, sorted and filtered by artist, genre, year and
//! sound quality (plus the search box). Works on the fixed-up tags (an applied fix wins).

use crate::dupes::HIDDEN_SQL;
use crate::artists::split_artists;
use crate::library::artist_key;
use crate::mixes::{genres, gkey, split_genre};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

const GENRE: &str = "trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'genre' AND f.status = 'applied'), t.genre, ''))";
const ARTIST: &str = "trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist, ''), t.album_artist, ''))";
const NOT_PEOPLE: [&str; 3] = ["various artists", "unknown artist", "unknown"];

/// What the Songs page shows. An empty text means "no filter".
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// words typed in the search box (title, artist, album, genre)
    pub query: String,
    /// part of an artist name ("beat" finds The Beatles)
    pub artist: String,
    /// a genre as listed on the Genres page ("Hip hop" also finds Rap)
    pub genre: String,
    /// "1994" or a decade such as "1990s"
    pub year: String,
    /// hires | lossless | cd | lossy
    pub quality: String,
    /// artist | title | album | newest | oldest | quality | added | plays
    pub sort: String,
    /// English | Malayalam | Hindi | Tamil | Other ("" = all languages)
    pub lang: String,
}

struct Row {
    id: i64,
    title: String,
    artist: String,
    album: String,
    genre: String,
    year: Option<i64>,
    codec: String,
    bit_depth: i64,
    sample_rate: i64,
    disc: i64,
    track: i64,
    added: i64,
    plays: i64,
    lang: String,
}

fn load(conn: &Connection) -> Result<Vec<Row>> {
    let sql = format!(
        "SELECT t.id, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'title' AND f.status = 'applied'), t.title, ''), {ARTIST}, COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'album' AND f.status = 'applied'), t.album, ''), {GENRE}, t.year, t.codec,
                COALESCE(t.bit_depth,0), COALESCE(t.sample_rate,0), COALESCE(t.disc_no,0),
                COALESCE((SELECT CAST(f.new AS INTEGER) FROM fixes f WHERE f.track_id = t.id AND f.field = 'track_no' AND f.status = 'applied'), t.track_no, 0),
                t.added_at, (SELECT count(*) FROM plays p WHERE p.track_id = t.id), COALESCE(t.lang, 'English')
         FROM tracks t WHERE NOT {HIDDEN_SQL}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(Row {
            id: r.get(0)?,
            title: r.get(1)?,
            artist: r.get(2)?,
            album: r.get(3)?,
            genre: r.get(4)?,
            year: r.get(5)?,
            codec: r.get(6)?,
            bit_depth: r.get(7)?,
            sample_rate: r.get(8)?,
            disc: r.get(9)?,
            track: r.get(10)?,
            added: r.get(11)?,
            plays: r.get(12)?,
            lang: r.get(13)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn lossless(r: &Row) -> bool {
    r.codec == "flac" || r.codec == "wav"
}

/// More than 16 bit or above 48 kHz (same rule as the Home hi-res shelf).
fn hires(r: &Row) -> bool {
    r.codec != "mp3" && (r.bit_depth > 16 || r.sample_rate > 48_000)
}

fn quality_ok(r: &Row, q: &str) -> bool {
    match q {
        "hires" => hires(r),
        "lossless" => lossless(r),
        "cd" => lossless(r) && !hires(r),
        "lossy" => !lossless(r),
        _ => true,
    }
}

fn fold(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

fn year_ok(year: Option<i64>, want: &str) -> bool {
    let want = want.trim();
    if want.is_empty() {
        return true;
    }
    let Some(y) = year else { return false };
    if let Some(d) = want.strip_suffix('s') {
        return d.parse::<i64>().map_or(false, |d| y >= d && y < d + 10);
    }
    want.parse::<i64>().map_or(true, |w| w == y)
}

/// Song ids that pass the filter, in the chosen order (default: artist -> album -> track).
pub fn ids(conn: &Connection, f: &Filter) -> Result<Vec<i64>> {
    let from_search: Option<HashSet<i64>> = if f.query.trim().is_empty() {
        None
    } else {
        Some(crate::library::ids(conn, &f.query)?.into_iter().collect())
    };
    let artist = fold(&f.artist);
    let genre_key = if f.genre.trim().is_empty() {
        None
    } else {
        Some(split_genre(&f.genre).into_iter().next().map(|(k, _)| k).unwrap_or_else(|| gkey(&f.genre)))
    };

    let mut rows: Vec<Row> = load(conn)?
        .into_iter()
        .filter(|r| from_search.as_ref().map_or(true, |s| s.contains(&r.id)))
        .filter(|r| artist.is_empty() || fold(&r.artist).contains(&artist))
        .filter(|r| genre_key.as_ref().map_or(true, |g| split_genre(&r.genre).iter().any(|(k, _)| k == g)))
        .filter(|r| year_ok(r.year, &f.year))
        .filter(|r| quality_ok(r, &f.quality))
        .filter(|r| f.lang.is_empty() || r.lang == f.lang)
        .collect();

    let browse = |r: &Row| (r.artist.to_lowercase(), r.album.to_lowercase(), r.disc, r.track, r.title.to_lowercase());
    match f.sort.as_str() {
        "title" => rows.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()).then_with(|| browse(a).cmp(&browse(b)))),
        "album" => rows.sort_by(|a, b| {
            (a.album.to_lowercase(), a.disc, a.track, a.title.to_lowercase())
                .cmp(&(b.album.to_lowercase(), b.disc, b.track, b.title.to_lowercase()))
        }),
        // songs without a year always go last
        "newest" => rows.sort_by(|a, b| {
            b.year.is_some().cmp(&a.year.is_some()).then_with(|| b.year.cmp(&a.year)).then_with(|| browse(a).cmp(&browse(b)))
        }),
        "oldest" => rows.sort_by(|a, b| {
            b.year.is_some().cmp(&a.year.is_some()).then_with(|| a.year.cmp(&b.year)).then_with(|| browse(a).cmp(&browse(b)))
        }),
        "quality" => rows.sort_by(|a, b| {
            let q = |r: &Row| if lossless(r) { r.bit_depth * r.sample_rate + 1 } else { 0 };
            q(b).cmp(&q(a)).then_with(|| browse(a).cmp(&browse(b)))
        }),
        "added" => rows.sort_by(|a, b| b.added.cmp(&a.added).then_with(|| b.id.cmp(&a.id))),
        "plays" => rows.sort_by(|a, b| b.plays.cmp(&a.plays).then_with(|| browse(a).cmp(&browse(b)))),
        _ => rows.sort_by(|a, b| browse(a).cmp(&browse(b))),
    }
    Ok(rows.into_iter().map(|r| r.id).collect())
}

/// What the filter menus offer.
#[derive(Debug, Clone, Default)]
pub struct Facets {
    /// (genre, songs), biggest first
    pub genres: Vec<(String, i64)>,
    /// (year, songs), newest first
    pub years: Vec<(i64, i64)>,
    pub hires: i64,
    pub lossless: i64,
    pub cd: i64,
    pub lossy: i64,
    /// artist names for the artist box, A to Z (the 600 with most songs)
    pub artists: Vec<String>,
}

/// The singers named in an artist tag: "Kumar Sanu, Alka Yagnik" gives both, "AC/DC" stays one.
fn names_for(artist: &str) -> Vec<String> {
    let parts = split_artists(artist);
    if parts.len() <= 1 {
        return parts;
    }
    let lower = artist.to_lowercase();
    let credit_list = artist.contains(',') || artist.contains(';') || lower.contains(" feat") || lower.contains(" ft") || lower.contains("featuring");
    if credit_list {
        parts.into_iter().skip(1).collect()
    } else {
        parts
    }
}

pub fn facets(conn: &Connection) -> Result<Facets> {
    let rows = load(conn)?;
    let mut f = Facets::default();
    let mut years: HashMap<i64, i64> = HashMap::new();
    // artist key -> (name, songs)
    let mut who: HashMap<String, (String, i64)> = HashMap::new();
    for r in &rows {
        if hires(r) {
            f.hires += 1;
        }
        if lossless(r) {
            f.lossless += 1;
            if !hires(r) {
                f.cd += 1;
            }
        } else {
            f.lossy += 1;
        }
        if let Some(y) = r.year {
            if (1900..=2100).contains(&y) {
                *years.entry(y).or_insert(0) += 1;
            }
        }
        for name in names_for(&r.artist) {
            let k = artist_key(&name);
            if k.is_empty() || NOT_PEOPLE.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            who.entry(k).or_insert_with(|| (name.clone(), 0)).1 += 1;
        }
    }
    f.genres = genres(conn)?.into_iter().map(|g| (g.name, g.tracks)).collect();
    let mut y: Vec<(i64, i64)> = years.into_iter().collect();
    y.sort_by(|a, b| b.0.cmp(&a.0));
    f.years = y;
    let mut a: Vec<(String, i64)> = who.into_values().collect();
    a.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.to_lowercase().cmp(&y.0.to_lowercase())));
    a.truncate(600);
    let mut names: Vec<String> = a.into_iter().map(|x| x.0).collect();
    names.sort_by_key(|n| n.to_lowercase());
    f.artists = names;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use rusqlite::params;

    #[allow(clippy::too_many_arguments)]
    fn add(conn: &Connection, path: &str, title: &str, artist: &str, album: &str, genre: &str, year: Option<i64>, codec: &str, bd: i64, sr: i64, track: i64) -> i64 {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,bit_depth,sample_rate,title,artist,album,genre,year,track_no,added_at,scanned_at)
             VALUES (?1,1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0)",
            params![path, codec, bd, sr, title, artist, album, genre, year, track, track * 10],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn library() -> Connection {
        let conn = db::open_in_memory().unwrap();
        add(&conn, "/a/1.flac", "Lose Yourself", "Eminem", "8 Mile", "Rap", Some(2002), "flac", 16, 44100, 1);
        add(&conn, "/a/2.flac", "Stan", "Eminem", "Marshall Mathers LP", "Hip-Hop/Rap", Some(2000), "flac", 24, 96000, 2);
        add(&conn, "/b/1.mp3", "Yesterday", "The Beatles", "Help!", "Rock", Some(1965), "mp3", 0, 44100, 1);
        add(&conn, "/b/2.flac", "Something", "The Beatles", "Abbey Road", "Rock; Pop", Some(1969), "flac", 24, 192000, 2);
        add(&conn, "/c/1.wav", "No year", "Someone", "Demo", "", None, "wav", 16, 44100, 1);
        conn
    }

    fn titles(conn: &Connection, f: &Filter) -> Vec<String> {
        ids(conn, f)
            .unwrap()
            .into_iter()
            .map(|id| conn.query_row("SELECT title FROM tracks WHERE id = ?1", [id], |r| r.get::<_, String>(0)).unwrap())
            .collect()
    }

    #[test]
    fn filters_by_artist_genre_year_and_quality() {
        let c = library();
        let none = Filter::default();
        assert_eq!(titles(&c, &none).len(), 5);
        assert_eq!(titles(&c, &Filter { artist: "beat".into(), ..none.clone() }).len(), 2);
        // Rap and Hip-Hop/Rap are one genre
        assert_eq!(titles(&c, &Filter { genre: "Hip hop".into(), ..none.clone() }).len(), 2);
        assert_eq!(titles(&c, &Filter { genre: "Pop".into(), ..none.clone() }), ["Something"]);
        assert_eq!(titles(&c, &Filter { year: "1960s".into(), sort: "oldest".into(), ..none.clone() }), ["Yesterday", "Something"]);
        assert_eq!(titles(&c, &Filter { year: "2000".into(), ..none.clone() }), ["Stan"]);
        assert_eq!(titles(&c, &Filter { quality: "hires".into(), ..none.clone() }).len(), 2);
        assert_eq!(titles(&c, &Filter { quality: "lossy".into(), ..none.clone() }), ["Yesterday"]);
        assert_eq!(titles(&c, &Filter { quality: "cd".into(), ..none.clone() }).len(), 2);
        assert_eq!(titles(&c, &Filter { quality: "lossless".into(), ..none.clone() }).len(), 4);
        // filters combine
        assert_eq!(titles(&c, &Filter { artist: "eminem".into(), quality: "hires".into(), ..none.clone() }), ["Stan"]);
        assert_eq!(titles(&c, &Filter { query: "stan".into(), ..none.clone() }), ["Stan"]);
    }

    #[test]
    fn sorts_put_songs_without_year_last_and_best_quality_first() {
        let c = library();
        let s = |sort: &str| titles(&c, &Filter { sort: sort.into(), ..Filter::default() });
        let newest = s("newest");
        assert_eq!(newest[0], "Lose Yourself");
        assert_eq!(newest[4], "No year");
        assert_eq!(s("oldest")[0], "Yesterday");
        assert_eq!(s("quality")[0], "Something");
        assert_eq!(s("quality")[4], "Yesterday");
        assert_eq!(s("title")[0], "Lose Yourself");
        assert_eq!(s("artist")[0], "Lose Yourself"); // Eminem before Someone before The Beatles
        assert_eq!(s("added")[0], "Something"); // newest in the library first
    }

    #[test]
    fn facets_count_quality_years_and_people() {
        let c = library();
        let f = facets(&c).unwrap();
        assert_eq!((f.hires, f.lossless, f.cd, f.lossy), (2, 4, 2, 1));
        assert_eq!(f.years.first(), Some(&(2002, 1)));
        assert!(f.artists.iter().any(|a| a == "Eminem"));
        assert!(f.genres.iter().any(|(g, n)| g == "Hip hop" && *n == 2));
    }
}
