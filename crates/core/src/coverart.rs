//! Covers found on the internet are kept in Echon's own app-data folder
//! (`<app data>/covers/<Artist>/<Album>.<ext>`) and assigned to albums through
//! the `album_art` table. Music files and music folders are never touched.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// File-system safe version of a name (no `\ / : * ? " < > |`, no trailing dots).
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == '.' || c == ' ').to_string();
    let limited: String = trimmed.chars().take(100).collect();
    if limited.is_empty() {
        "Unknown".to_string()
    } else {
        limited
    }
}

/// `Artist/Album.ext` inside the covers folder.
pub fn relative_path(artist: &str, album: &str, ext: &str) -> PathBuf {
    PathBuf::from(sanitize(artist)).join(format!("{}.{}", sanitize(album), ext))
}

pub fn art_path(conn: &Connection, dir: &str, album: &str) -> Result<Option<String>> {
    let p = conn
        .query_row(
            "SELECT path FROM album_art WHERE dir = ?1 AND album = ?2 AND status = 'found'",
            params![dir, album],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    Ok(p)
}

/// What was recorded the last time an album was looked up.
#[derive(Debug, Clone)]
pub struct ArtRecord {
    /// "found" | "none"
    pub status: String,
    pub path: Option<String>,
    pub source: Option<String>,
    pub reason: Option<String>,
    pub tried_at: i64,
    /// Version of the matching rules that made this attempt (see coverfetch).
    pub version: i64,
}

pub fn record(conn: &Connection, dir: &str, album: &str) -> Result<Option<ArtRecord>> {
    let s = conn
        .query_row(
            "SELECT status, path, source, reason, tried_at, version FROM album_art
             WHERE dir = ?1 AND album = ?2",
            params![dir, album],
            |r| {
                Ok(ArtRecord {
                    status: r.get(0)?,
                    path: r.get(1)?,
                    source: r.get(2)?,
                    reason: r.get(3)?,
                    tried_at: r.get(4)?,
                    version: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(s)
}

pub fn save_found(
    conn: &Connection,
    dir: &str,
    album: &str,
    path: &str,
    source: &str,
    version: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO album_art(dir, album, path, source, status, reason, tried_at, version)
         VALUES (?1, ?2, ?3, ?4, 'found', NULL, ?5, ?6)
         ON CONFLICT(dir, album) DO UPDATE SET path=excluded.path, source=excluded.source,
            status='found', reason=NULL, tried_at=excluded.tried_at, version=excluded.version",
        params![dir, album, path, source, now(), version],
    )?;
    Ok(())
}

/// Remember that nothing was found (and why), so the internet is not asked again every start.
pub fn save_missing(conn: &Connection, dir: &str, album: &str, reason: &str, version: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO album_art(dir, album, path, source, status, reason, tried_at, version)
         VALUES (?1, ?2, NULL, NULL, 'none', ?3, ?4, ?5)
         ON CONFLICT(dir, album) DO UPDATE SET status='none', reason=excluded.reason,
            tried_at=excluded.tried_at, version=excluded.version
         WHERE album_art.status != 'found'",
        params![dir, album, reason, now(), version],
    )?;
    Ok(())
}

pub fn now_secs() -> i64 {
    now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn sanitizes_names_for_windows() {
        assert_eq!(sanitize("AC/DC"), "AC DC");
        assert_eq!(sanitize("What?: A \"Test\"..."), "What A Test");
        assert_eq!(sanitize("  "), "Unknown");
        assert_eq!(
            relative_path("AC/DC", "Back in Black", "jpg"),
            PathBuf::from("AC DC").join("Back in Black.jpg")
        );
    }

    #[test]
    fn found_and_missing_roundtrip() {
        let conn = db::open_in_memory().unwrap();
        assert!(record(&conn, "/m/a", "A").unwrap().is_none());
        save_missing(&conn, "/m/a", "A", "Deezer: no match", 2).unwrap();
        let r = record(&conn, "/m/a", "A").unwrap().unwrap();
        assert_eq!((r.status.as_str(), r.reason.as_deref(), r.version), ("none", Some("Deezer: no match"), 2));
        assert!(art_path(&conn, "/m/a", "A").unwrap().is_none());
        save_found(&conn, "/m/a", "A", "AC DC/A.jpg", "musicbrainz", 2).unwrap();
        assert_eq!(art_path(&conn, "/m/a", "A").unwrap().as_deref(), Some("AC DC/A.jpg"));
        // a later "nothing found" never erases a cover that was found
        save_missing(&conn, "/m/a", "A", "again", 3).unwrap();
        assert_eq!(record(&conn, "/m/a", "A").unwrap().unwrap().status, "found");
    }
}
