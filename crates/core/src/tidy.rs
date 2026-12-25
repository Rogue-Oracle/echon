//! Spelling clean-up for song titles and album names (metadata fixes, round 2).
//!
//! Removes the clutter that downloads and rips leave behind, never anything that could be part
//! of a real name:
//!   * download / format tags in brackets: "[FLAC]", "(320kbps)", "(Official Video)", "[SongsPk.com]"
//!   * web addresses ("www.site.com", "DJMaza.info")
//!   * a track number at the start of a title ("03 - Tum Hi Ho") when the file name starts with
//!     the same number
//!   * a format word at the end of an album ("Kadhalan Flac")
//!   * underscores used as spaces, doubled spaces, stray symbols at the ends
//!   * ALL CAPS shown as Title Case (only suggested, never applied without a click)
//! Each result carries a confidence: 0.85 or more is applied automatically, lower waits for OK.

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Title,
    Album,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tidy {
    pub text: String,
    pub confidence: f64,
    pub reason: &'static str,
}

const SITE_ENDS: &[&str] = &[".com", ".net", ".org", ".in", ".pk", ".info", ".me", ".co", ".biz", ".ws", ".fm", ".cc", ".tv", ".ru", ".xyz", ".io"];
/// Words that, on their own inside brackets, are download / format clutter.
const JUNK_WORDS: &[&str] = &[
    "flac", "mp3", "wav", "hq", "hd", "lossless", "web", "audio", "video", "lyrics", "lyric", "official", "music", "free", "download", "dl",
];
const SMALL_WORDS: &[&str] = &["a", "an", "and", "as", "at", "but", "by", "for", "in", "nor", "of", "on", "or", "the", "to", "vs", "vs."];

fn is_bitrate(w: &str) -> bool {
    let w = w.to_lowercase();
    match w.strip_suffix("kbps") {
        Some(n) => (2..=4).contains(&n.len()) && n.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

fn is_site(token: &str) -> bool {
    let t = token.trim_matches(|c: char| matches!(c, '-' | '|' | '[' | ']' | '(' | ')' | '{' | '}' | ',' | ';' | ':' | '~' | '*')).to_lowercase();
    if t.contains(char::is_whitespace) || t.len() < 5 {
        return false;
    }
    if let Some(rest) = t.strip_prefix("www.") {
        return rest.contains('.');
    }
    SITE_ENDS.iter().any(|e| t.ends_with(e) && t.len() > e.len() + 1 && t[..t.len() - e.len()].chars().any(|c| c.is_alphabetic()))
}

fn junk_word(w: &str) -> bool {
    let l = w.trim_matches(|c: char| matches!(c, ',' | ';' | '-' | '|')).to_lowercase();
    !l.is_empty() && (JUNK_WORDS.contains(&l.as_str()) || is_bitrate(&l) || is_site(&l))
}

/// A bracket group made only of junk words (and at least one word).
fn junk_group(content: &str) -> bool {
    let words: Vec<&str> = content.split_whitespace().collect();
    !words.is_empty() && words.iter().all(|w| junk_word(w))
}

/// The text without bracket groups that are only clutter. The bool says whether any went.
fn drop_junk_groups(s: &str) -> (String, bool) {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut removed = false;
    let mut i = 0;
    while i < chars.len() {
        let close = match chars[i] {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            _ => None,
        };
        if let Some(c) = close {
            if let Some(off) = chars[i + 1..].iter().position(|x| *x == c) {
                let inner: String = chars[i + 1..i + 1 + off].iter().collect();
                if junk_group(&inner) {
                    removed = true;
                    i += off + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, removed)
}

/// "03 - Title" -> (3, "Title"); "1-02 Title" -> (2, "Title"). Same reading as the file names.
fn split_track_number(s: &str) -> Option<(i64, String)> {
    let t = s.trim_start();
    let d1: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if d1.is_empty() || d1.len() > 3 {
        return None;
    }
    let mut rest = &t[d1.len()..];
    let mut num: i64 = d1.parse().ok()?;
    let mut disc_track = false;
    if let Some(r) = rest.strip_prefix('-') {
        let d2: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !d2.is_empty() && d2.len() <= 3 {
            num = d2.parse().ok()?;
            rest = &r[d2.len()..];
            disc_track = true; // "1-02 Title": a space after the numbers is enough
        }
    }
    let after = rest.trim_start();
    if !disc_track && !after.starts_with(|c: char| matches!(c, '.' | '-' | '_' | ')')) {
        return None;
    }
    let text = after.trim_start_matches(|c: char| matches!(c, '.' | '-' | '_' | ')') || c.is_whitespace());
    if text.chars().any(|c| c.is_alphabetic()) {
        Some((num, text.to_string()))
    } else {
        None
    }
}

fn is_shouting(s: &str) -> bool {
    let letters = s.chars().filter(|c| c.is_alphabetic()).count();
    let upper = s.chars().filter(|c| c.is_uppercase()).count();
    letters >= 5 && upper == letters
}

fn title_case(s: &str) -> String {
    let mut first = true;
    s.split(' ')
        .map(|w| {
            let lower = w.to_lowercase();
            let out = if !first && SMALL_WORDS.contains(&lower.as_str()) {
                lower
            } else {
                let mut cs = lower.chars();
                match cs.next() {
                    Some(c) => c.to_uppercase().collect::<String>() + cs.as_str(),
                    None => String::new(),
                }
            };
            if !w.is_empty() {
                first = false;
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn trim_edges(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| matches!(c, ' ' | '-' | '_' | '.' | ',' | '|' | '~' | ':'))
        .to_string()
}

/// The cleaned-up text, or `None` when there is nothing to fix.
/// `file_no`: the number the song's file name starts with (see `fixes::file_number`).
pub fn tidy(raw: &str, kind: Kind, file_no: Option<i64>) -> Option<Tidy> {
    let original = raw.trim();
    if original.is_empty() {
        return None;
    }
    let mut s = original.to_string();
    let mut notes: Vec<(f64, &'static str)> = Vec::new();

    if s.contains('_') {
        s = s.replace('_', " ");
        notes.push((0.9, "Underscores shown as spaces"));
    }
    let (t, removed) = drop_junk_groups(&s);
    if removed {
        s = t;
        notes.push((0.9, "Download or format tag removed"));
    }
    // web addresses outside brackets
    let kept: Vec<&str> = s.split_whitespace().filter(|w| !is_site(w)).collect();
    if kept.len() != s.split_whitespace().count() {
        s = kept.join(" ");
        notes.push((0.9, "Web address removed"));
    }
    if kind == Kind::Title {
        if let Some((n, rest)) = split_track_number(&s) {
            match file_no {
                Some(f) if f == n => {
                    s = rest;
                    notes.push((0.9, "Track number removed from the title"));
                }
                None => {
                    s = rest;
                    notes.push((0.6, "Looks like a track number at the start of the title"));
                }
                _ => {}
            }
        }
    }
    if kind == Kind::Album {
        let words: Vec<&str> = s.split_whitespace().collect();
        if words.len() >= 2 {
            let last = words[words.len() - 1].to_lowercase();
            if matches!(last.as_str(), "flac" | "mp3" | "wav" | "lossless") || is_bitrate(&last) {
                s = words[..words.len() - 1].join(" ");
                notes.push((0.85, "Format word removed from the album name"));
            }
        }
    }
    let tidy_text = trim_edges(&s);
    if tidy_text != s.trim() && tidy_text.chars().any(|c| c.is_alphanumeric()) && notes.is_empty() {
        notes.push((0.95, "Extra spaces and symbols tidied"));
    }
    s = tidy_text;
    if s.chars().all(|c| !c.is_alphanumeric()) {
        return None; // nothing readable would be left: leave the tag alone
    }
    if is_shouting(&s) {
        s = title_case(&s);
        notes.push((0.6, "ALL CAPS shown as Title Case"));
    }
    if s == original || notes.is_empty() {
        return None;
    }
    // the least sure step decides whether it waits for an OK
    let (confidence, reason) = notes.iter().cloned().fold((2.0f64, ""), |acc, n| if n.0 < acc.0 { n } else { acc });
    Some(Tidy { text: s, confidence, reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(raw: &str, kind: Kind, no: Option<i64>) -> Option<(String, bool)> {
        tidy(raw, kind, no).map(|x| (x.text, x.confidence >= 0.85))
    }

    #[test]
    fn titles_lose_clutter_but_keep_real_names() {
        assert_eq!(t("Tum Hi Ho [SongsPk.com]", Kind::Title, None), Some(("Tum Hi Ho".into(), true)));
        assert_eq!(t("Stan (320kbps)", Kind::Title, None), Some(("Stan".into(), true)));
        assert_eq!(t("Stan (Official Music Video)", Kind::Title, None), Some(("Stan".into(), true)));
        assert_eq!(t("Tum_Hi_Ho", Kind::Title, None), Some(("Tum Hi Ho".into(), true)));
        assert_eq!(t("Tum Hi Ho www.djmaza.info", Kind::Title, None), Some(("Tum Hi Ho".into(), true)));
        assert_eq!(t("  Song   Name  - ", Kind::Title, None), Some(("Song Name".into(), true)));
        // real names stay
        assert_eq!(tidy("Stan (feat. Dido)", Kind::Title, None), None);
        assert_eq!(tidy("Stan (Live)", Kind::Title, None), None);
        assert_eq!(tidy("Hello (Remastered 2011)", Kind::Title, None), None);
        assert_eq!(tidy("Dot.Com", Kind::Title, None), None);
        assert_eq!(tidy("21 Guns", Kind::Title, Some(1)), None);
        assert_eq!(tidy("1-800-273-8255", Kind::Title, Some(3)), None);
        assert_eq!(tidy("", Kind::Title, None), None);
        assert_eq!(tidy("(FLAC)", Kind::Title, None), None); // nothing readable would be left
    }

    #[test]
    fn track_numbers_are_removed_only_when_the_file_name_agrees() {
        assert_eq!(t("03 - Tum Hi Ho", Kind::Title, Some(3)), Some(("Tum Hi Ho".into(), true)));
        assert_eq!(t("1-02 Title", Kind::Title, Some(2)), Some(("Title".into(), true)));
        assert_eq!(tidy("03 - Tum Hi Ho", Kind::Title, Some(7)), None); // different number: leave it
        // the file name has no number: only suggested
        assert_eq!(t("03 - Tum Hi Ho", Kind::Title, None), Some(("Tum Hi Ho".into(), false)));
    }

    #[test]
    fn albums_lose_format_words() {
        assert_eq!(t("Kadhalan Flac", Kind::Album, None), Some(("Kadhalan".into(), true)));
        assert_eq!(t("Led Zeppelin III [FLAC]", Kind::Album, None), Some(("Led Zeppelin III".into(), true)));
        assert_eq!(t("Thriller (320kbps)", Kind::Album, None), Some(("Thriller".into(), true)));
        assert_eq!(t("Aashiqui [SongsPk.com]", Kind::Album, None), Some(("Aashiqui".into(), true)));
        assert_eq!(tidy("Flac", Kind::Album, None), None); // a lone word is never removed
        assert_eq!(tidy("Abbey Road (Deluxe Edition)", Kind::Album, None), None);
        assert_eq!(tidy("21", Kind::Album, None), None);
    }

    #[test]
    fn shouting_is_only_suggested() {
        assert_eq!(t("THRILLER", Kind::Album, None), Some(("Thriller".into(), false)));
        assert_eq!(t("TUM HI HO", Kind::Title, None), Some(("Tum Hi Ho".into(), false)));
        assert_eq!(t("THE SOUND OF SILENCE", Kind::Title, None), Some(("The Sound of Silence".into(), false)));
        assert_eq!(tidy("INXS", Kind::Album, None), None); // short names are left alone
        assert_eq!(tidy("Tum Hi Ho", Kind::Title, None), None);
    }
}
