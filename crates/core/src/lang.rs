//! Language of artists and songs (English, Malayalam, Hindi, Tamil, Other), so every tab can be
//! filtered by language.
//!
//! The main source is the internet: for every artist Echon asks MusicBrainz (country, tags) and, for
//! Indian artists, the Wikipedia article (which languages they sing in), see `decide`. The app does
//! the asking in the background and saves the answers with `save_web`.
//!
//! Only for artists the internet could not answer (or before it has run), Echon falls back to what is
//! in the library, because tags rarely say which language a song is in:
//!   1. the writing in the title, artist or album (Malayalam, Tamil, Devanagari = Hindi; other scripts
//!      such as Japanese, Korean, Arabic, Cyrillic = Other)
//!   2. words in the folder path or genre ("Malayalam", "Bollywood", "Tamil", "K-Pop", "Spanish" ...)
//! An artist gets the language most of their songs point to; with no sign at all it is English.
//! Songs written in English letters whose folder says nothing (e.g. a Hindi song in a folder
//! "Favourites") can only be found by setting the artist's language by hand (artist page); a hand-set
//! language is never changed by the automatic search.

use crate::artists::split_artists;
use crate::library::{artist_key, parent_dir};
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;

pub const LANGS: [&str; 5] = ["English", "Malayalam", "Hindi", "Tamil", "Other"];

/// SQL condition for a language ("" for all languages or anything that is not one of `LANGS`).
pub fn cond(alias: &str, lang: &str) -> String {
    if LANGS.contains(&lang) {
        format!(" AND COALESCE({alias}.lang, 'English') = '{lang}'")
    } else {
        String::new()
    }
}

fn script_of(c: char) -> Option<&'static str> {
    match c as u32 {
        0x0D00..=0x0D7F => Some("Malayalam"),
        0x0B80..=0x0BFF => Some("Tamil"),
        0x0900..=0x097F => Some("Hindi"),
        // other Indian scripts, Thai/Lao, Greek, Cyrillic, Hebrew, Arabic, kana, Chinese, Korean
        0x0980..=0x0B7F | 0x0C00..=0x0CFF | 0x0D80..=0x0DFF | 0x0E00..=0x0EFF | 0x0370..=0x03FF | 0x0400..=0x04FF
        | 0x0590..=0x06FF | 0x3040..=0x30FF | 0x3400..=0x9FFF | 0xAC00..=0xD7AF => Some("Other"),
        _ => None,
    }
}

/// The language the writing itself shows (the script used by most letters), if it is not Latin.
pub fn from_script(text: &str) -> Option<&'static str> {
    let mut count: HashMap<&'static str, usize> = HashMap::new();
    for c in text.chars() {
        if let Some(l) = script_of(c) {
            *count.entry(l).or_insert(0) += 1;
        }
    }
    count.into_iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0))).map(|(l, _)| l)
}

const HINTS: &[(&str, &str)] = &[
    ("malayalam", "Malayalam"),
    ("mollywood", "Malayalam"),
    ("mallu", "Malayalam"),
    ("tamil", "Tamil"),
    ("kollywood", "Tamil"),
    ("hindi", "Hindi"),
    ("bollywood", "Hindi"),
    ("english", "English"),
    ("telugu", "Other"),
    ("tollywood", "Other"),
    ("kannada", "Other"),
    ("sandalwood", "Other"),
    ("punjabi", "Other"),
    ("bengali", "Other"),
    ("marathi", "Other"),
    ("gujarati", "Other"),
    ("bhojpuri", "Other"),
    ("japanese", "Other"),
    ("j-pop", "Other"),
    ("jpop", "Other"),
    ("anime", "Other"),
    ("k-pop", "Other"),
    ("kpop", "Other"),
    ("korean", "Other"),
    ("spanish", "Other"),
    ("latin", "Other"),
    ("reggaeton", "Other"),
    ("french", "Other"),
    ("german", "Other"),
    ("italian", "Other"),
    ("portuguese", "Other"),
    ("arabic", "Other"),
    ("persian", "Other"),
    ("turkish", "Other"),
    ("russian", "Other"),
    ("chinese", "Other"),
    ("mandarin", "Other"),
    ("cantonese", "Other"),
];

/// The language a folder path or genre names, if it names one.
pub fn from_hint(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    // whole words only ("Platinum Collection" must not count as "latin")
    let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric() && c != '-').collect();
    HINTS
        .iter()
        .find(|(k, _)| if k.contains('-') { t.contains(k) } else { words.contains(k) })
        .map(|(_, l)| *l)
}

struct Row {
    id: i64,
    path: String,
    title: String,
    artist: String,
    album: String,
    genre: String,
    current: Option<String>,
}

const INDIAN_WORDS: &[(&str, &str)] = &[
    ("malayalam", "Malayalam"),
    ("mollywood", "Malayalam"),
    ("malayali", "Malayalam"),
    ("kerala", "Malayalam"),
    ("tamil", "Tamil"),
    ("kollywood", "Tamil"),
    ("hindi", "Hindi"),
    ("bollywood", "Hindi"),
    ("telugu", "Other"),
    ("tollywood", "Other"),
    ("kannada", "Other"),
    ("sandalwood", "Other"),
    ("punjabi", "Other"),
    ("bengali", "Other"),
    ("marathi", "Other"),
    ("gujarati", "Other"),
    ("bhojpuri", "Other"),
    ("odia", "Other"),
];
const ENGLISH_COUNTRIES: &[&str] = &["US", "GB", "CA", "AU", "NZ", "IE", "ZA", "SE", "NO", "DK", "FI", "NL", "IS", "BE", "SG", "PH", "JM"];
const OTHER_COUNTRIES: &[&str] = &[
    "JP", "KR", "KP", "CN", "TW", "HK", "ES", "MX", "AR", "CO", "CL", "PE", "VE", "CU", "PR", "BR", "PT", "RU", "UA", "TR", "IL", "SA",
    "AE", "EG", "LB", "IQ", "IR", "MA", "DZ", "TH", "VN", "ID", "PK", "BD", "LK", "NP", "AF",
];
/// Nationality words in a Wikipedia first line. Used only when MusicBrainz gave no country.
const ENGLISH_NATIONS: &[&str] = &["english", "american", "british", "scottish", "welsh", "irish", "australian", "canadian", "zealand"];
const OTHER_NATIONS: &[&str] = &[
    "japanese", "korean", "chinese", "taiwanese", "spanish", "mexican", "argentine", "colombian", "puerto", "cuban", "brazilian",
    "portuguese", "russian", "ukrainian", "turkish", "arab", "lebanese", "egyptian", "israeli", "thai", "vietnamese", "indonesian",
    "pakistani", "bangladeshi", "nepali",
];
/// iTunes / MusicBrainz genre names that only English-language music has. Used only when no country
/// is known and the genres do not point to India.
const ENGLISH_TAGS: &[&str] = &[
    "rock", "pop", "alternative", "hip-hop/rap", "hip hop", "rap", "r&b/soul", "r&b", "country", "metal", "hard rock", "classic rock",
    "singer/songwriter", "dance", "electronic", "jazz", "blues", "soundtrack", "folk", "indie", "punk", "soul",
];
const OTHER_TAGS: &[&str] = &[
    "k-pop", "kpop", "j-pop", "jpop", "anime", "enka", "latin", "reggaeton", "flamenco", "mandopop", "cantopop", "c-pop", "bossa nova",
    "samba", "chanson", "schlager", "arab", "turkish", "tollywood", "telugu", "kannada", "punjabi", "bhangra",
];

/// What the internet says about one artist, turned into a language. `country` is the MusicBrainz
/// country code ("IN", "US", "" when unknown), `tags` its tags and genres, `text` the first lines of
/// the Wikipedia article ("" when not read). Returns the language and a short reason, or None when
/// the facts do not decide it (the library's own hints are used then).
pub fn decide(country: &str, tags: &[String], text: &str) -> Option<(&'static str, String)> {
    let blob = format!("{} {}", tags.join(" "), text).to_lowercase();
    let words: Vec<&str> = blob.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let foreign_word = ENGLISH_NATIONS.iter().chain(OTHER_NATIONS.iter()).any(|n| words.contains(n));
    let indian = country == "IN"
        || words.contains(&"indian")
        || words.contains(&"india")
        || (matches!(country, "" | "XW") && !foreign_word);
    if indian {
        // the Indian language named most often (the first one named wins a tie)
        let mut best: Option<(usize, std::cmp::Reverse<usize>, &'static str, &'static str)> = None;
        // Malayalam, Tamil and Hindi come first; other Indian languages count only when none of them is named
        let mut order = vec!["Malayalam", "Tamil", "Hindi"];
        if !words.iter().any(|w| INDIAN_WORDS.iter().any(|(k, l)| k == w && *l != "Other")) {
            order.push("Other");
        }
        for lang in order {
            let mut count = 0usize;
            let mut first = usize::MAX;
            let mut word = "";
            for (pos, w) in words.iter().enumerate() {
                if let Some((k, _)) = INDIAN_WORDS.iter().find(|(k, l)| k == w && *l == lang) {
                    count += 1;
                    if pos < first {
                        first = pos;
                        word = *k;
                    }
                }
            }
            if count > 0 {
                let cand = (count, std::cmp::Reverse(first), lang, word);
                if best.map_or(true, |b| (cand.0, cand.1) > (b.0, b.1)) {
                    best = Some(cand);
                }
            }
        }
        if let Some((_, _, lang, word)) = best {
            return Some((lang, format!("the internet mentions \u{201c}{word}\u{201d}")));
        }
    }
    for t in OTHER_TAGS {
        if tags.iter().any(|g| g.to_lowercase().contains(t)) {
            return Some(("Other", format!("tagged \u{201c}{t}\u{201d}")));
        }
    }
    if ENGLISH_COUNTRIES.contains(&country) {
        return Some(("English", format!("country {country}")));
    }
    if OTHER_COUNTRIES.contains(&country) {
        return Some(("Other", format!("country {country}")));
    }
    if matches!(country, "" | "XW") && text.is_empty() && !words.contains(&"indian") && !words.contains(&"india") {
        // only genres known (iTunes): plain western genres mean English
        let western = tags.iter().filter(|g| ENGLISH_TAGS.contains(&g.to_lowercase().as_str())).count();
        if western > 0 && western * 2 >= tags.len() {
            return Some(("English", "genre is a western one".to_string()));
        }
    }
    if matches!(country, "" | "XW") {
        // no country: the first nationality the text names (an English one wins a tie of position)
        let first = |list: &[&str]| words.iter().position(|w| list.contains(w));
        match (first(ENGLISH_NATIONS), first(OTHER_NATIONS)) {
            (Some(e), Some(o)) if o < e => return Some(("Other", "Wikipedia names a non-English country".to_string())),
            (Some(_), _) => return Some(("English", "Wikipedia names an English-speaking country".to_string())),
            (None, Some(_)) => return Some(("Other", "Wikipedia names a non-English country".to_string())),
            _ => {}
        }
    }
    None
}

/// Artists that still have to be looked up on the internet, the ones with most songs first.
/// Hand-set artists, answered artists and artists with no answer in the last 30 days are skipped.
/// Returns (key, name).
pub fn pending_web(conn: &Connection, now: i64, limit: usize) -> Result<Vec<(String, String)>> {
    let sql = "SELECT trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist, ''), t.album_artist, '')) FROM tracks t";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut count: HashMap<String, (String, i64)> = HashMap::new();
    for raw in rows {
        for a in split_artists(&raw?) {
            let lower = a.trim().to_lowercase();
            if lower.is_empty() || ["various artists", "unknown artist", "unknown"].contains(&lower.as_str()) {
                continue;
            }
            let e = count.entry(artist_key(&a)).or_insert((a.clone(), 0));
            e.1 += 1;
        }
    }
    drop(stmt);
    let mut skip: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut st = conn.prepare("SELECT key FROM artist_lang WHERE manual = 1")?;
        for k in st.query_map([], |r| r.get::<_, String>(0))? {
            skip.insert(k?);
        }
        let mut st = conn.prepare("SELECT key FROM artist_lang_web WHERE lang != '' OR fetched_at > ?1")?;
        for k in st.query_map([now - 30 * 24 * 3600], |r| r.get::<_, String>(0))? {
            skip.insert(k?);
        }
    }
    let mut out: Vec<(String, String, i64)> =
        count.into_iter().filter(|(k, _)| !skip.contains(k)).map(|(k, (n, c))| (k, n, c)).collect();
    out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    out.truncate(limit);
    Ok(out.into_iter().map(|(k, n, _)| (k, n)).collect())
}

/// Saves what the internet said ("" as `lang` = it knows nothing; asked again after 30 days).
pub fn save_web(conn: &Connection, key: &str, name: &str, lang: &str, why: &str, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO artist_lang_web(key, name, lang, why, fetched_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET name = excluded.name, lang = excluded.lang, why = excluded.why, fetched_at = excluded.fetched_at",
        params![key, name, lang, why, now],
    )?;
    Ok(())
}

/// (artists answered by the internet, artists still to ask)
pub fn web_counts(conn: &Connection, now: i64) -> (i64, i64) {
    let done: i64 = conn
        .query_row("SELECT count(*) FROM artist_lang_web WHERE lang != ''", [], |r| r.get(0))
        .unwrap_or(0);
    let todo = pending_web(conn, now, usize::MAX).map(|v| v.len() as i64).unwrap_or(0);
    (done, todo)
}

/// Artists Echon is not sure about: the ones that are in "Other" right now (guessed, or placed there by
/// the internet) and were not set by hand. Used by the "rescan unsure artists" button.
pub fn unsure_keys(conn: &Connection) -> Result<Vec<String>> {
    let mut st = conn.prepare(
        "SELECT key FROM artist_lang WHERE lang = 'Other' AND manual = 0
         UNION SELECT key FROM artist_lang_web WHERE lang = 'Other'
         EXCEPT SELECT key FROM artist_lang WHERE manual = 1",
    )?;
    let keys = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(keys)
}

/// Forgets what the internet said about the unsure artists, so they are asked again. Everything else
/// (English, Malayalam, Hindi, Tamil answers and hand-set languages) is left alone. Returns their keys.
pub fn reset_unsure(conn: &Connection) -> Result<Vec<String>> {
    let keys = unsure_keys(conn)?;
    let tx = conn.unchecked_transaction()?;
    for k in &keys {
        tx.execute("DELETE FROM artist_lang_web WHERE key = ?1", [k])?;
    }
    tx.commit()?;
    Ok(keys)
}

/// Works out every artist's language and every song's language. Returns how many songs changed.
pub fn detect(conn: &Connection) -> Result<usize> {
    let sql = "SELECT t.id, t.path, COALESCE(t.title,''),
                trim(COALESCE((SELECT f.new FROM fixes f WHERE f.track_id = t.id AND f.field = 'artist' AND f.status = 'applied'), NULLIF(t.artist, ''), t.album_artist, '')),
                COALESCE(t.album,''), COALESCE(t.genre,''), t.lang
         FROM tracks t";
    let mut stmt = conn.prepare(sql)?;
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            Ok(Row {
                id: r.get(0)?,
                path: r.get(1)?,
                title: r.get(2)?,
                artist: r.get(3)?,
                album: r.get(4)?,
                genre: r.get(5)?,
                current: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);

    // 1) a vote per song from its own signs
    let own: Vec<Option<&'static str>> = rows
        .iter()
        .map(|r| {
            from_script(&format!("{} {} {}", r.title, r.artist, r.album))
                .or_else(|| from_hint(&format!("{} {}", r.path, r.genre)))
        })
        .collect();
    // 2) artist -> language: only when at least half of the artist's songs show it themselves (their
    //    own writing or a language word in their own folder). One song with a Russian title does not
    //    make an English band Russian, and a folder is never spread over the artists next to it.
    let mut total: HashMap<String, usize> = HashMap::new();
    let mut tally: HashMap<String, HashMap<&'static str, usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        for a in split_artists(&r.artist) {
            let k = artist_key(&a);
            *total.entry(k.clone()).or_insert(0) += 1;
            if let Some(l) = own[i] {
                *tally.entry(k).or_default().entry(l).or_insert(0) += 1;
            }
        }
    }
    let mut map: HashMap<String, String> = HashMap::new();
    for (k, m) in &tally {
        if let Some((l, c)) = m.iter().max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0))) {
            if *c * 2 >= total.get(k).copied().unwrap_or(1) {
                map.insert(k.clone(), l.to_string());
            }
        }
    }
    // what the internet said is better than these guesses
    {
        let mut st = conn.prepare("SELECT key, lang FROM artist_lang_web WHERE lang != ''")?;
        let web = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for w in web {
            let (k, l) = w?;
            map.insert(k, l);
        }
    }
    let mut manual_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let tx = conn.unchecked_transaction()?;
    for (k, l) in &map {
        tx.execute(
            "INSERT INTO artist_lang(key, lang, manual) VALUES (?1, ?2, 0)
             ON CONFLICT(key) DO UPDATE SET lang = excluded.lang WHERE manual = 0",
            params![k, l],
        )?;
    }
    // what the person set by hand wins
    {
        let mut st = tx.prepare("SELECT key, lang FROM artist_lang WHERE manual = 1")?;
        let manual = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for m in manual {
            let (k, l) = m?;
            manual_keys.insert(k.clone());
            map.insert(k, l);
        }
    }

    // 3) every song gets the language of its (first) artist
    let mut changed = 0usize;
    {
        let mut up = tx.prepare("UPDATE tracks SET lang = ?2 WHERE id = ?1")?;
        for (i, r) in rows.iter().enumerate() {
            let artists = split_artists(&r.artist);
            let first = artists
                .iter()
                .map(|a| artist_key(a))
                .find(|k| map.contains_key(k))
                .or_else(|| artists.get(1).or_else(|| artists.first()).map(|a| artist_key(a)));
            let mut lang = first.as_ref().and_then(|k| map.get(k)).map(String::as_str).unwrap_or("English");
            // A song that would land in "Other" still gets an Indian language when a co-artist is
            // placed in one, or when the song's own title or folder points to one. A language set by
            // hand on the first artist is never overridden.
            let by_hand = first.as_ref().map_or(false, |k| manual_keys.contains(k));
            if lang == "Other" && !by_hand {
                let indian = |l: &str| matches!(l, "Malayalam" | "Hindi" | "Tamil");
                if let Some(l) = artists.iter().filter_map(|a| map.get(&artist_key(a))).map(String::as_str).find(|l| indian(l)) {
                    lang = l;
                } else if let Some(l) = own[i].filter(|l| indian(l)) {
                    lang = l;
                }
            }
            if r.current.as_deref() != Some(lang) {
                up.execute(params![r.id, lang])?;
                changed += 1;
            }
        }
    }
    tx.commit()?;
    Ok(changed)
}

/// The language of an artist ("English" when nothing is known).
pub fn of_artist(conn: &Connection, artist: &str) -> String {
    conn.query_row("SELECT lang FROM artist_lang WHERE key = ?1", [artist_key(artist)], |r| r.get(0))
        .unwrap_or_else(|_| "English".to_string())
}

/// Sets an artist's language by hand (`lang` = "Auto" goes back to the automatic one).
pub fn set_artist(conn: &Connection, artist: &str, lang: &str) -> Result<()> {
    let key = artist_key(artist);
    if lang == "Auto" {
        conn.execute("DELETE FROM artist_lang WHERE key = ?1 AND manual = 1", [&key])?;
    } else if LANGS.contains(&lang) {
        conn.execute(
            "INSERT INTO artist_lang(key, lang, manual) VALUES (?1, ?2, 1)
             ON CONFLICT(key) DO UPDATE SET lang = excluded.lang, manual = 1",
            params![key, lang],
        )?;
    }
    detect(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn writing_and_folder_names_show_the_language() {
        assert_eq!(from_script("മഴ പെയ്യുന്നു"), Some("Malayalam"));
        assert_eq!(from_script("வணக்கம்"), Some("Tamil"));
        assert_eq!(from_script("तुम ही हो"), Some("Hindi"));
        assert_eq!(from_script("夜に駆ける"), Some("Other"));
        assert_eq!(from_script("Tum Hi Ho"), None);
        assert_eq!(from_hint("D:\\Music\\Malayalam\\Hits\\x.flac"), Some("Malayalam"));
        assert_eq!(from_hint("/m/Bollywood/Aashiqui 2/x.flac"), Some("Hindi"));
        assert_eq!(from_hint("/m/K-Pop/BTS/x.flac"), Some("Other"));
        assert_eq!(from_hint("/m/Rock/Queen/x.flac"), None);
        assert_eq!(from_hint("/m/Platinum Collection/x.flac"), None);
    }

    #[test]
    fn the_internet_facts_decide_the_language() {
        let t = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let wiki = "K. J. Yesudas is an Indian playback singer who sings in Malayalam, Tamil, Hindi and Telugu films.";
        assert_eq!(decide("IN", &[], wiki).unwrap().0, "Malayalam");
        let wiki = "Arijit Singh is an Indian playback singer, mostly for Hindi films, also Bengali and Tamil.";
        assert_eq!(decide("IN", &t(&["bollywood"]), wiki).unwrap().0, "Hindi");
        assert_eq!(decide("IN", &[], "Anirudh Ravichander is an Indian composer in Tamil cinema.").unwrap().0, "Tamil");
        assert_eq!(decide("IN", &[], "An Indian singer."), None);
        assert_eq!(decide("US", &t(&["rock"]), "").unwrap().0, "English");
        assert_eq!(decide("GB", &[], "").unwrap().0, "English");
        assert_eq!(decide("JP", &[], "").unwrap().0, "Other");
        assert_eq!(decide("KR", &t(&["k-pop"]), "").unwrap().0, "Other");
        assert_eq!(decide("", &[], ""), None);
        // iTunes genres only
        assert_eq!(decide("", &t(&["Malayalam", "Malayalam", "Bollywood"]), "").unwrap().0, "Malayalam");
        assert_eq!(decide("", &t(&["Bollywood", "Bollywood", "Tamil"]), "").unwrap().0, "Hindi");
        assert_eq!(decide("", &t(&["Tamil"]), "").unwrap().0, "Tamil");
        assert_eq!(decide("", &t(&["Rock", "Rock", "Pop"]), "").unwrap().0, "English");
        assert_eq!(decide("", &t(&["Indian Pop"]), ""), None);
        assert_eq!(decide("", &t(&["K-Pop"]), "").unwrap().0, "Other");
        // Wikipedia only (MusicBrainz gave no country)
        assert_eq!(decide("", &[], "Ed Sheeran is an English singer-songwriter.").unwrap().0, "English");
        assert_eq!(decide("", &[], "Yui is a Japanese singer.").unwrap().0, "Other");
        assert_eq!(decide("", &[], "Shreya Ghoshal is an Indian playback singer, mostly for Hindi films.").unwrap().0, "Hindi");
        // an English band whose article mentions "Hindi" once is not an Indian artist
        assert_eq!(decide("GB", &[], "The band toured and a track was used in a Hindi film.").unwrap().0, "English");
    }

    #[test]
    fn web_answers_beat_guesses_and_hand_choices_beat_the_web() {
        let conn = db::open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,added_at,scanned_at) VALUES ('/m/x/a.flac',1,1,'flac','Hello','Adele',0,0)",
            [],
        )
        .unwrap();
        let pending = pending_web(&conn, 1_000_000, 10).unwrap();
        assert_eq!(pending, vec![("adele".to_string(), "Adele".to_string())]);
        save_web(&conn, "adele", "Adele", "Other", "test", 1_000_000).unwrap();
        detect(&conn).unwrap();
        assert_eq!(of_artist(&conn, "Adele"), "Other");
        assert!(pending_web(&conn, 1_000_100, 10).unwrap().is_empty());
        set_artist(&conn, "Adele", "English").unwrap();
        assert_eq!(of_artist(&conn, "Adele"), "English");
        // asked and nothing found: retried only after 30 days
        save_web(&conn, "adele", "Adele", "", "", 1_000_000).unwrap();
        assert!(pending_web(&conn, 1_000_100, 10).unwrap().is_empty());
    }

    #[test]
    fn artists_songs_and_hand_set_languages() {
        let conn = db::open_in_memory().unwrap();
        let add = |path: &str, title: &str, artist: &str| {
            conn.execute(
                "INSERT INTO tracks(path,mtime,size,codec,title,artist,added_at,scanned_at) VALUES (?1,1,1,'flac',?2,?3,0,0)",
                params![path, title, artist],
            )
            .unwrap();
        };
        add("/m/Malayalam/Hits/01 a.flac", "Mazha", "Yesudas");
        add("/m/Malayalam/Hits/02 b.flac", "Kadal", "Yesudas");
        add("/m/Rock/Queen/01 c.flac", "Bohemian Rhapsody", "Queen");
        add("/m/Faves/01 d.flac", "Tum Hi Ho", "Arijit Singh");
        add("/m/Faves/02 e.flac", "तेरी गलियां", "Arijit Singh");
        detect(&conn).unwrap();
        assert_eq!(of_artist(&conn, "Yesudas"), "Malayalam");
        assert_eq!(of_artist(&conn, "Queen"), "English");
        // the Latin-letter song of an artist with a Devanagari song follows the artist
        assert_eq!(of_artist(&conn, "Arijit Singh"), "Hindi");
        let n: i64 = conn.query_row("SELECT count(*) FROM tracks WHERE lang = 'Hindi'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        // by hand: wins over the search, and "Auto" gives it back
        set_artist(&conn, "Queen", "Other").unwrap();
        assert_eq!(of_artist(&conn, "Queen"), "Other");
        set_artist(&conn, "Queen", "Auto").unwrap();
        assert_eq!(of_artist(&conn, "Queen"), "English");
        assert_eq!(cond("t", "Hindi"), " AND COALESCE(t.lang, 'English') = 'Hindi'");
    }

    #[test]
    fn a_folder_or_one_odd_song_does_not_make_an_artist_non_english() {
        let conn = db::open_in_memory().unwrap();
        let add = |path: &str, title: &str, artist: &str| {
            conn.execute(
                "INSERT INTO tracks(path,mtime,size,codec,title,artist,added_at,scanned_at) VALUES (?1,1,1,'flac',?2,?3,0,0)",
                params![path, title, artist],
            )
            .unwrap();
        };
        add("/m/Malayalam/a.flac", "Mazha", "Yesudas");
        // one Russian title among many English songs
        add("/m/Pop/d.flac", "Imagine", "Lennon");
        add("/m/Pop/e.flac", "Помни", "Lennon");
        add("/m/Pop/f.flac", "Help", "Lennon");
        add("/m/Pop/g.flac", "Girl", "Lennon");
        detect(&conn).unwrap();
        assert_eq!(of_artist(&conn, "Yesudas"), "Malayalam");
        assert_eq!(of_artist(&conn, "Lennon"), "English");
        // German, French and Italian acts are no longer "Other" by country or nationality alone
        assert_eq!(decide("DE", &[], ""), None);
        assert_eq!(decide("", &[], "Scorpions are a German rock band."), None);
        // Malayalam beats Telugu when both are named
        assert_eq!(decide("IN", &[], "An Indian singer in Telugu and Malayalam films.").unwrap().0, "Malayalam");
        assert_eq!(cond("t", ""), "");
    }
    #[test]
    fn rescan_only_forgets_unsure_artists_and_other_songs_follow_their_signs() {
        let conn = db::open_in_memory().unwrap();
        let add = |path: &str, title: &str, artist: &str| {
            conn.execute(
                "INSERT INTO tracks(path,mtime,size,codec,title,artist,added_at,scanned_at) VALUES (?1,1,1,'flac',?2,?3,0,0)",
                params![path, title, artist],
            )
            .unwrap();
        };
        add("/m/a/1.flac", "Hello", "Adele");
        add("/m/b/1.flac", "Song", "Mystery Singer");
        add("/m/c/1.flac", "Song", "Mystery Singer, Rahman Tamil");
        add("/m/Tamil/d/1.flac", "Song", "Someone Else");
        save_web(&conn, "adele", "Adele", "English", "test", 10).unwrap();
        save_web(&conn, "mysterysinger", "Mystery Singer", "Other", "test", 10).unwrap();
        save_web(&conn, "rahmantamil", "Rahman Tamil", "Tamil", "test", 10).unwrap();
        save_web(&conn, "someoneelse", "Someone Else", "Other", "test", 10).unwrap();
        detect(&conn).unwrap();
        let lang_of = |p: &str| -> String { conn.query_row("SELECT lang FROM tracks WHERE path = ?1", [p], |r| r.get(0)).unwrap() };
        assert_eq!(lang_of("/m/b/1.flac"), "Other");
        // first artist is unsure, a co-artist is Tamil: the song is Tamil
        assert_eq!(lang_of("/m/c/1.flac"), "Tamil");
        // the artist is unsure but the song sits in a Tamil folder
        assert_eq!(lang_of("/m/Tamil/d/1.flac"), "Tamil");

        let keys = unsure_keys(&conn).unwrap();
        assert!(keys.contains(&"mysterysinger".to_string()));
        assert!(!keys.contains(&"adele".to_string()));
        assert!(!keys.contains(&"rahmantamil".to_string()));
        reset_unsure(&conn).unwrap();
        let left: i64 = conn.query_row("SELECT count(*) FROM artist_lang_web WHERE lang = 'Other'", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
        let kept: i64 = conn.query_row("SELECT count(*) FROM artist_lang_web WHERE lang IN ('English','Tamil')", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 2);
        let pending: Vec<String> = pending_web(&conn, 100, 10).unwrap().into_iter().map(|(k, _)| k).collect();
        assert!(pending.contains(&"mysterysinger".to_string()));
        // a hand-set language is never rescanned
        set_artist(&conn, "Mystery Singer", "Other").unwrap();
        assert!(!unsure_keys(&conn).unwrap().contains(&"mysterysinger".to_string()));
    }
}
