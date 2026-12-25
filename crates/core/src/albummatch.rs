//! albummatch.rs  --  fuzzy album / artist matching for Echon
//!
//! Put this file in `echon-core/src/albummatch.rs` and add `pub mod albummatch;`
//! to `echon-core/src/lib.rs`.  No extra crates needed.
//!
//! Problem it solves: the same album shows up several times because the tags
//! are spelled slightly differently, e.g.
//!     "Curtain Call (The Hits)"  vs  "Curtain Call: The Hits"
//!
//! How it works
//! 1. Titles are normalised: lowercase, accents removed, "&" -> "and",
//!    punctuation ignored, "the/a/an" dropped, edition noise like
//!    "(Deluxe Edition)", "[Remastered]", "(2011)" dropped, "Vol. II" -> "vol 2".
//! 2. Two normalised titles get a match probability from 0.0 to 1.0
//!    (mix of edit distance, Jaro-Winkler and shared-word overlap).
//! 3. Safety rules: different numbers never merge ("Vol. 1" vs "Vol. 2",
//!    "Thriller" vs "Thriller 25"); artists must match too.
//! 4. Extra evidence: same folder on disk raises the probability,
//!    far-apart release years lowers it.
//! 5. Albums with probability >= MERGE_THRESHOLD are merged into one group.
//!
//! Nothing here touches the music files or folders; it only decides how the
//! library is grouped for display.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Albums at or above this probability are merged automatically.
pub const MERGE_THRESHOLD: f64 = 0.85;
/// Artist spellings at or above this similarity count as the same artist.
pub const ARTIST_THRESHOLD: f64 = 0.92;

/// Words that only describe a release edition, not the album itself.
const NOISE: &[&str] = &[
    "deluxe", "edition", "remastered", "remaster", "expanded", "anniversary",
    "explicit", "bonus", "version", "reissue", "mono", "stereo", "digital",
    "limited", "collectors", "collector", "standard", "international",
];
const STOP: &[&str] = &["the", "a", "an"];
/// Placeholder artists: many unrelated albums share them, so entries under
/// these are only merged when they sit in the same folder.
const GENERIC_ARTISTS: &[&str] = &["various artists", "various", "va", "unknown artist", "unknown"];

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// What the matcher needs to know about one album entry (as currently grouped
/// by exact tag text).
#[derive(Debug, Clone)]
pub struct AlbumRef {
    pub artist: String,
    pub title: String,
    pub year: Option<u16>,
    /// Folders the tracks of this album entry live in.
    pub dirs: BTreeSet<String>,
    pub track_count: usize,
}

/// A merged group of album entries that are really the same album.
#[derive(Debug, Clone)]
pub struct AlbumGroup {
    /// Indices into the slice passed to `group_albums`.
    pub members: Vec<usize>,
    /// Title to display (the spelling used by the most tracks).
    pub title: String,
    /// Weakest link used to build this group (1.0 for a single entry).
    pub confidence: f64,
}

// ---------------------------------------------------------------------------
// Normalisation
// ---------------------------------------------------------------------------

fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(|c| c.to_lowercase()) {
        let m = match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' => 'c',
            'ď' | 'đ' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => 'i',
            'ł' => 'l',
            'ñ' | 'ń' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
            'ř' => 'r',
            'ś' | 'š' | 'ş' => 's',
            'ť' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' => 'y',
            'ź' | 'ż' | 'ž' => 'z',
            '\u{0300}'..='\u{036f}' => continue, // combining accents
            '&' => {
                out.push_str(" and ");
                continue;
            }
            '\'' | '\u{2019}' | '\u{2018}' => continue, // don't -> dont
            _ => c,
        };
        out.push(m);
    }
    out
}

fn split_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

fn is_year(t: &str) -> bool {
    t.len() == 4
        && (t.starts_with("19") || t.starts_with("20"))
        && t.chars().all(|c| c.is_ascii_digit())
}

fn roman(w: &str) -> Option<&'static str> {
    Some(match w {
        "i" => "1",
        "ii" => "2",
        "iii" => "3",
        "iv" => "4",
        "v" => "5",
        "vi" => "6",
        "vii" => "7",
        "viii" => "8",
        "ix" => "9",
        "x" => "10",
        _ => return None,
    })
}

/// Normalised word list of an album title.
pub fn title_tokens(title: &str) -> Vec<String> {
    let s = fold(title);
    let chars: Vec<char> = s.chars().collect();
    let mut flat = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let close = match c {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            _ => None,
        };
        if let Some(cl) = close {
            let mut j = i + 1;
            let mut inner = String::new();
            while j < chars.len() && chars[j] != cl {
                inner.push(chars[j]);
                j += 1;
            }
            let words = split_words(&inner);
            let only_noise = !words.is_empty()
                && words
                    .iter()
                    .all(|w| NOISE.contains(&w.as_str()) || is_year(w));
            flat.push(' ');
            if !only_noise {
                flat.push_str(&inner);
                flat.push(' ');
            }
            i = j + 1;
        } else {
            flat.push(c);
            i += 1;
        }
    }

    let words = split_words(&flat);
    let mut cleaned: Vec<String> = Vec::with_capacity(words.len());
    for (k, w) in words.iter().enumerate() {
        let mut w = w.clone();
        if w == "volume" {
            w = "vol".to_string();
        } else if w == "pt" {
            w = "part".to_string();
        }
        if k > 0 && matches!(words[k - 1].as_str(), "vol" | "volume" | "part" | "pt" | "no" | "number") {
            if let Some(d) = roman(&w) {
                w = d.to_string();
            }
        }
        cleaned.push(w);
    }
    let filtered: Vec<String> = cleaned
        .iter()
        .filter(|w| !STOP.contains(&w.as_str()) && !NOISE.contains(&w.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        cleaned
    } else {
        filtered
    }
}

/// Normalised word list of an artist name ("Eminem feat. Dido" -> ["eminem"]).
pub fn artist_tokens(artist: &str) -> Vec<String> {
    let s = fold(artist);
    let mut cut: &str = s.as_str();
    for sep in [" feat.", " feat ", " ft.", " ft ", " featuring ", ";", " / "] {
        if let Some(p) = cut.find(sep) {
            cut = &cut[..p];
        }
    }
    let words: Vec<String> = split_words(cut).into_iter().filter(|w| w != "the").collect();
    if words.is_empty() {
        split_words(&s)
    } else {
        words
    }
}

// ---------------------------------------------------------------------------
// String similarity (no external crates)
// ---------------------------------------------------------------------------

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a == b {
        return 0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = Vec::with_capacity(b.len() + 1);
        cur.push(i + 1);
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            let v = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
            cur.push(v);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn lev_sim(a: &[char], b: &[char]) -> f64 {
    let m = a.len().max(b.len());
    if m == 0 {
        1.0
    } else {
        1.0 - levenshtein(a, b) as f64 / m as f64
    }
}

fn jaro(a: &[char], b: &[char]) -> f64 {
    if a == b {
        return 1.0;
    }
    let (la, lb) = (a.len(), b.len());
    if la == 0 || lb == 0 {
        return 0.0;
    }
    let d = (la.max(lb) / 2).saturating_sub(1);
    let mut am = vec![false; la];
    let mut bm = vec![false; lb];
    let mut m = 0usize;
    for i in 0..la {
        let lo = i.saturating_sub(d);
        let hi = (i + d + 1).min(lb);
        for j in lo..hi {
            if !bm[j] && a[i] == b[j] {
                am[i] = true;
                bm[j] = true;
                m += 1;
                break;
            }
        }
    }
    if m == 0 {
        return 0.0;
    }
    let mut k = 0usize;
    let mut t = 0usize;
    for i in 0..la {
        if am[i] {
            while !bm[k] {
                k += 1;
            }
            if a[i] != b[k] {
                t += 1;
            }
            k += 1;
        }
    }
    let m = m as f64;
    let t = t as f64 / 2.0;
    (m / la as f64 + m / lb as f64 + (m - t) / m) / 3.0
}

fn jaro_winkler(a: &[char], b: &[char]) -> f64 {
    let j = jaro(a, b);
    let mut l = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        if x == y && l < 4 {
            l += 1;
        } else {
            break;
        }
    }
    j + l as f64 * 0.1 * (1.0 - j)
}

fn chars_of(tokens: &[String]) -> Vec<char> {
    tokens.join(" ").chars().collect()
}

// ---------------------------------------------------------------------------
// Probabilities
// ---------------------------------------------------------------------------

fn number_tokens(t: &[String]) -> BTreeSet<&str> {
    t.iter()
        .filter(|w| w.chars().all(|c| c.is_ascii_digit()))
        .map(|w| w.as_str())
        .collect()
}

fn title_score(ta: &[String], tb: &[String]) -> f64 {
    if ta == tb {
        return 1.0;
    }
    // Different numbers = different album (Vol. 1 / Vol. 2, Thriller / Thriller 25).
    if number_tokens(ta) != number_tokens(tb) {
        return 0.0;
    }
    let a = chars_of(ta);
    let b = chars_of(tb);
    let sa: BTreeSet<&String> = ta.iter().collect();
    let sb: BTreeSet<&String> = tb.iter().collect();
    let union = sa.union(&sb).count();
    let jac = if union == 0 {
        0.0
    } else {
        sa.intersection(&sb).count() as f64 / union as f64
    };
    let mut s = 0.4 * lev_sim(&a, &b) + 0.3 * jaro_winkler(&a, &b) + 0.3 * jac;

    // One title is the other plus a short subtitle ("Curtain Call" vs
    // "Curtain Call The Hits"): likely the same album, but not certain.
    let (short, long) = if ta.len() <= tb.len() { (ta, tb) } else { (tb, ta) };
    if short.len() >= 2 && long[..short.len()] == *short && long.len() - short.len() <= 3 {
        s = s.max(0.80);
    }
    s
}

/// Probability (0..1) that two title strings are the same album title.
pub fn title_similarity(a: &str, b: &str) -> f64 {
    title_score(&title_tokens(a), &title_tokens(b))
}

fn artist_score(ta: &[String], tb: &[String]) -> f64 {
    if ta == tb {
        return 1.0;
    }
    let a = chars_of(ta);
    let b = chars_of(tb);
    0.5 * lev_sim(&a, &b) + 0.5 * jaro_winkler(&a, &b)
}

/// Probability (0..1) that two artist strings are the same artist.
pub fn artist_similarity(a: &str, b: &str) -> f64 {
    artist_score(&artist_tokens(a), &artist_tokens(b))
}

fn adjust_with_evidence(base: f64, a: &AlbumRef, b: &AlbumRef) -> f64 {
    if base <= 0.0 {
        return 0.0;
    }
    let same_dir = a.dirs.iter().any(|d| b.dirs.contains(d));
    let mut s = base;
    if same_dir {
        s += 0.15;
    } else if let (Some(ya), Some(yb)) = (a.year, b.year) {
        if (ya as i32 - yb as i32).abs() > 2 {
            s *= 0.9;
        }
    }
    s.min(1.0)
}

/// Probability (0..1) that two album entries are the same album.
pub fn album_match_probability(a: &AlbumRef, b: &AlbumRef) -> f64 {
    if artist_similarity(&a.artist, &b.artist) < ARTIST_THRESHOLD {
        return 0.0;
    }
    adjust_with_evidence(title_similarity(&a.title, &b.title), a, b)
}

// ---------------------------------------------------------------------------
// Grouping
// ---------------------------------------------------------------------------

struct Dsu {
    p: Vec<usize>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Dsu { p: (0..n).collect() }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.p[x] != x {
            self.p[x] = self.p[self.p[x]];
            x = self.p[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.p[rb] = ra;
        }
    }
}

/// Merge album entries that are really the same album.
/// Returns one `AlbumGroup` per real album, ordered by first member.
pub fn group_albums(albums: &[AlbumRef]) -> Vec<AlbumGroup> {
    let n = albums.len();
    let atoks: Vec<Vec<String>> = albums.iter().map(|a| artist_tokens(&a.artist)).collect();
    let ttoks: Vec<Vec<String>> = albums.iter().map(|a| title_tokens(&a.title)).collect();

    // 1) Cluster artist spellings ("Eminem", "eminem", "Eminem feat. Dido").
    let mut key_ids: HashMap<String, usize> = HashMap::new();
    let mut key_toks: Vec<&Vec<String>> = Vec::new();
    let mut key_of_album: Vec<usize> = Vec::with_capacity(n);
    for toks in &atoks {
        let k = toks.join(" ");
        let id = *key_ids.entry(k).or_insert_with(|| {
            key_toks.push(toks);
            key_toks.len() - 1
        });
        key_of_album.push(id);
    }
    let mut adsu = Dsu::new(key_toks.len());
    for i in 0..key_toks.len() {
        for j in (i + 1)..key_toks.len() {
            if artist_score(key_toks[i], key_toks[j]) >= ARTIST_THRESHOLD {
                adsu.union(i, j);
            }
        }
    }
    let mut buckets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, k) in key_of_album.iter().enumerate() {
        buckets.entry(adsu.find(*k)).or_default().push(idx);
    }

    // 2) Inside each artist, link albums whose titles match.
    let mut dsu = Dsu::new(n);
    let mut links: Vec<(usize, usize, f64)> = Vec::new();
    for members in buckets.values() {
        for x in 0..members.len() {
            for y in (x + 1)..members.len() {
                let (i, j) = (members[x], members[y]);
                let generic = GENERIC_ARTISTS.contains(&atoks[i].join(" ").as_str());
                if generic && !albums[i].dirs.iter().any(|d| albums[j].dirs.contains(d)) {
                    continue;
                }
                let p = adjust_with_evidence(title_score(&ttoks[i], &ttoks[j]), &albums[i], &albums[j]);
                if p >= MERGE_THRESHOLD {
                    dsu.union(i, j);
                    links.push((i, j, p));
                }
            }
        }
    }

    // 2b) The same title with an artist written differently ("Nirvana" / "Nirvana, Kurt Cobain"), or a
    //     "Various Artists" entry in the same folder: still one album.
    {
        let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
        for i in 0..n {
            if !ttoks[i].is_empty() {
                by_title.entry(ttoks[i].join(" ")).or_default().push(i);
            }
        }
        for members in by_title.values() {
            for x in 0..members.len() {
                for y in (x + 1)..members.len() {
                    let (i, j) = (members[x], members[y]);
                    if dsu.find(i) == dsu.find(j) {
                        continue;
                    }
                    let (a, b) = (&atoks[i], &atoks[j]);
                    let generic = |t: &Vec<String>| GENERIC_ARTISTS.contains(&t.join(" ").as_str());
                    let same_dir = albums[i].dirs.iter().any(|d| albums[j].dirs.contains(d));
                    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
                    let contained = !short.is_empty() && short.iter().all(|w| long.contains(w));
                    if (contained && !generic(a) && !generic(b)) || ((generic(a) || generic(b)) && same_dir) {
                        dsu.union(i, j);
                        links.push((i, j, 0.9));
                    }
                }
            }
        }
    }

    // 3) Build the groups.
    let mut by_root: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        by_root.entry(dsu.find(i)).or_default().push(i);
    }
    let mut groups: Vec<AlbumGroup> = Vec::with_capacity(by_root.len());
    for (root, members) in by_root {
        let mut confidence = 1.0f64;
        for (i, _j, p) in &links {
            if dsu.find(*i) == root && *p < confidence {
                confidence = *p;
            }
        }
        // Display title: spelling used by the most tracks (shorter wins a tie).
        let best = members
            .iter()
            .copied()
            .max_by_key(|&i| (albums[i].track_count, std::cmp::Reverse(albums[i].title.len())))
            .unwrap_or(members[0]);
        groups.push(AlbumGroup {
            title: albums[best].title.clone(),
            members,
            confidence,
        });
    }
    groups.sort_by_key(|g| g.members[0]);
    groups
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn album(artist: &str, title: &str, tracks: usize, dir: &str) -> AlbumRef {
        let mut dirs = BTreeSet::new();
        if !dir.is_empty() {
            dirs.insert(dir.to_string());
        }
        AlbumRef {
            artist: artist.into(),
            title: title.into(),
            year: None,
            dirs,
            track_count: tracks,
        }
    }

    fn same(a: &str, b: &str) -> bool {
        title_similarity(a, b) >= MERGE_THRESHOLD
    }

    #[test]
    fn eminem_curtain_call() {
        assert!(same("Curtain Call (The Hits)", "Curtain Call: The Hits"));
        assert!(same("Curtain Call The Hits", "Curtain Call: The Hits [Explicit]"));
    }

    #[test]
    fn edition_noise_ignored() {
        assert!(same("Abbey Road", "Abbey Road (Remastered)"));
        assert!(same("The Marshall Mathers LP", "The Marshall Mathers LP (Deluxe Edition)"));
        assert!(same("Kamikaze", "Kamikaze (Deluxe)"));
    }

    #[test]
    fn spelling_variants() {
        assert!(same("Rock & Roll", "Rock and Roll"));
        assert!(same("Beyoncé", "Beyonce"));
        assert!(same("Dark Side of the Moon", "The Dark Side of the Moon"));
        assert!(same("Greatest Hits Vol. I", "Greatest Hits Vol. 1"));
        assert!(same("Eminem Show", "The Eminem Show"));
    }

    #[test]
    fn different_albums_stay_apart() {
        assert!(!same("The Marshall Mathers LP", "The Marshall Mathers LP 2"));
        assert!(!same("Greatest Hits", "Greatest Hits Vol. 2"));
        assert!(!same("Thriller", "Thriller 25"));
        assert!(!same("Recovery", "Relapse"));
        assert!(!same("Hot Fuss", "Hot Fuzz"));
        assert!(!same("Let It Be", "Let It Bleed"));
        assert!(!same("Love", "Love Songs"));
    }

    #[test]
    fn subtitle_alone_is_not_enough_but_same_folder_is() {
        // 0.80 on its own: stays separate...
        let a = album("Eminem", "Curtain Call", 1, "");
        let b = album("Eminem", "Curtain Call (The Hits)", 1, "");
        assert!(album_match_probability(&a, &b) < MERGE_THRESHOLD);
        // ...but the same folder pushes it over.
        let a = album("Eminem", "Curtain Call", 1, "D:/Music/Eminem/Curtain Call");
        let b = album("Eminem", "Curtain Call (The Hits)", 1, "D:/Music/Eminem/Curtain Call");
        assert!(album_match_probability(&a, &b) >= MERGE_THRESHOLD);
    }

    #[test]
    fn artist_must_match() {
        let a = album("Eminem", "Greatest Hits", 5, "");
        let b = album("Queen", "Greatest Hits", 5, "");
        assert_eq!(album_match_probability(&a, &b), 0.0);
    }

    #[test]
    fn various_artists_only_merge_in_same_folder() {
        let albums = vec![
            album("Various Artists", "Hits 2001", 10, "/m/a"),
            album("Various Artists", "Hits 2001", 12, "/m/b"),
        ];
        assert_eq!(group_albums(&albums).len(), 2);
        let albums = vec![
            album("Various Artists", "Hits 2001", 10, "/m/a"),
            album("Various Artists", "Hits: 2001 (Deluxe)", 2, "/m/a"),
        ];
        assert_eq!(group_albums(&albums).len(), 1);
    }

    #[test]
    fn grouping_matches_screenshot() {
        let albums = vec![
            album("Eminem", "The Marshall Mathers LP", 1, "a"),
            album("Eminem", "Curtain Call (The Hits)", 1, "b"),
            album("Eminem", "Curtain Call: The Hits", 3, "c"),
            album("eminem", "Curtain Call: The Hits", 2, "d"),
        ];
        let g = group_albums(&albums);
        assert_eq!(g.len(), 2);
        assert_eq!(g[1].members, vec![1, 2, 3]);
        assert_eq!(g[1].title, "Curtain Call: The Hits");
        assert!(g[1].confidence >= MERGE_THRESHOLD);
    }
}
