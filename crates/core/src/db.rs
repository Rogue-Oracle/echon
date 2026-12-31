use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

const SCHEMA_V2: &str = r#"
CREATE TABLE folders (
    path TEXT PRIMARY KEY
);
CREATE TABLE playlists (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE playlist_tracks (
    id          INTEGER PRIMARY KEY,
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_id    INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL
);
CREATE INDEX idx_pt_playlist ON playlist_tracks(playlist_id, position);
"#;

const SCHEMA_V3: &str = r#"
ALTER TABLE tracks ADD COLUMN rg_album_gain TEXT;
ALTER TABLE tracks ADD COLUMN rg_track_peak TEXT;
ALTER TABLE tracks ADD COLUMN rg_album_peak TEXT;
-- make the next scan re-read every file once so the new columns get filled
UPDATE tracks SET mtime = 0;
"#;

const SCHEMA_V4: &str = r#"
-- covers fetched from the internet; files live in <app data>/covers, never next to the music
CREATE TABLE album_art (
    dir      TEXT NOT NULL,
    album    TEXT NOT NULL,
    path     TEXT,
    source   TEXT,
    status   TEXT NOT NULL,
    tried_at INTEGER NOT NULL,
    PRIMARY KEY (dir, album)
);
"#;

const SCHEMA_V5: &str = r#"
ALTER TABLE album_art ADD COLUMN reason  TEXT;
ALTER TABLE album_art ADD COLUMN version INTEGER NOT NULL DEFAULT 0;
"#;

const SCHEMA_V6: &str = r#"
-- Metadata fixes live here, never in the music files. `new` is shown instead of the
-- tag while status = 'applied'; 'rejected' means "use the original" and stays that way.
CREATE TABLE fixes (
    track_id   INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    field      TEXT NOT NULL,
    old        TEXT,
    new        TEXT NOT NULL,
    reason     TEXT NOT NULL,
    confidence REAL NOT NULL,
    status     TEXT NOT NULL,
    auto       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (track_id, field)
);
CREATE INDEX idx_fixes_status ON fixes(status);
-- play history on this computer only (used for "Made for you" mixes)
CREATE TABLE plays (
    id        INTEGER PRIMARY KEY,
    track_id  INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    played_at INTEGER NOT NULL
);
CREATE INDEX idx_plays_track ON plays(track_id);
CREATE INDEX idx_plays_time  ON plays(played_at);
"#;

const SCHEMA_V7: &str = r#"
-- what the internet told us about an artist (photo, most-played song titles); refreshed after 14 days
CREATE TABLE artist_cache (
    key        TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    picture    BLOB,
    top        TEXT NOT NULL DEFAULT '[]',
    fans       INTEGER,
    fetched_at INTEGER NOT NULL
);
"#;

const SCHEMA_V8: &str = r#"
-- similar artists the internet named for an artist (names only); refreshed after 14 days
CREATE TABLE similar_cache (
    key        TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    similar    TEXT NOT NULL DEFAULT '[]',
    fetched_at INTEGER NOT NULL
);
-- lyrics found on the internet (never written into the music files)
CREATE TABLE lyrics (
    track_id   INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    source     TEXT NOT NULL,
    synced     INTEGER NOT NULL DEFAULT 0,
    text       TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
-- songs the internet had no lyrics for (asked again after 30 days)
CREATE TABLE lyrics_miss (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    tried_at INTEGER NOT NULL
);
"#;

const SCHEMA_V9: &str = r#"
-- Slow-song detection: three small numbers per analysed song (about 10 bytes each)
CREATE TABLE tempo (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    bpm      INTEGER NOT NULL,
    level    INTEGER NOT NULL,
    pulse    INTEGER NOT NULL
);
-- Songs owned twice: one row per extra copy ('auto' = hidden from mixes, 'kept' = the person
-- wants it visible). best_id is the copy to use; pinned copies are rows with status 'pinned'.
CREATE TABLE dupes (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    best_id  INTEGER NOT NULL,
    status   TEXT NOT NULL
);
CREATE INDEX idx_dupes_best ON dupes(best_id);
-- Artist bio, facts and members from the internet, compressed (one small blob per artist visited)
CREATE TABLE artist_about (
    key        TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    data       BLOB NOT NULL,
    fetched_at INTEGER NOT NULL
);
"#;

const SCHEMA_V10: &str = r#"
-- small switches kept with the library (e.g. show_low_quality = '1')
CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
-- a short fingerprint of the picture inside the song file: songs with the same picture are one album
ALTER TABLE tracks ADD COLUMN art_hash INTEGER;
-- language of every artist (English, Malayalam, Hindi, Tamil, Other), found by Echon or set by hand
CREATE TABLE artist_lang (
    key    TEXT PRIMARY KEY,
    lang   TEXT NOT NULL,
    manual INTEGER NOT NULL DEFAULT 0
);
-- the language of the song (that of its artist), so lists can be filtered by language
ALTER TABLE tracks ADD COLUMN lang TEXT;
-- the search index only needs updating when a searched column changes (not for lang / art_hash)
DROP TRIGGER tracks_au;
CREATE TRIGGER tracks_au AFTER UPDATE OF title, artist, album, album_artist, genre ON tracks BEGIN
    INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album, album_artist, genre)
    VALUES ('delete', old.id, old.title, old.artist, old.album, old.album_artist, old.genre);
    INSERT INTO tracks_fts(rowid, title, artist, album, album_artist, genre)
    VALUES (new.id, new.title, new.artist, new.album, new.album_artist, new.genre);
END;
"#;

const SCHEMA_V11: &str = r#"
-- what the internet (MusicBrainz, Wikipedia) said about an artist's language; lang '' = nothing found
CREATE TABLE IF NOT EXISTS artist_lang_web (
    key        TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    lang       TEXT NOT NULL,
    why        TEXT NOT NULL DEFAULT '',
    fetched_at INTEGER NOT NULL
);
"#;

const SCHEMA_V1: &str = r#"
CREATE TABLE tracks (
    id              INTEGER PRIMARY KEY,
    path            TEXT NOT NULL UNIQUE,
    mtime           INTEGER NOT NULL,
    size            INTEGER NOT NULL,
    codec           TEXT NOT NULL,
    sample_rate     INTEGER,
    bit_depth       INTEGER,
    channels        INTEGER,
    bitrate_kbps    INTEGER,
    duration_ms     INTEGER,
    title           TEXT,
    artist          TEXT,
    album_artist    TEXT,
    album           TEXT,
    track_no        INTEGER,
    disc_no         INTEGER,
    year            INTEGER,
    genre           TEXT,
    mb_recording_id TEXT,
    rg_track_gain   TEXT,
    has_art         INTEGER NOT NULL DEFAULT 0,
    has_lyrics      INTEGER NOT NULL DEFAULT 0,
    added_at        INTEGER NOT NULL,
    scanned_at      INTEGER NOT NULL
);
CREATE INDEX idx_tracks_album  ON tracks(album_artist, album);
CREATE INDEX idx_tracks_artist ON tracks(artist);

CREATE VIRTUAL TABLE tracks_fts USING fts5(
    title, artist, album, album_artist, genre,
    content='tracks', content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER tracks_ai AFTER INSERT ON tracks BEGIN
    INSERT INTO tracks_fts(rowid, title, artist, album, album_artist, genre)
    VALUES (new.id, new.title, new.artist, new.album, new.album_artist, new.genre);
END;
CREATE TRIGGER tracks_ad AFTER DELETE ON tracks BEGIN
    INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album, album_artist, genre)
    VALUES ('delete', old.id, old.title, old.artist, old.album, old.album_artist, old.genre);
END;
CREATE TRIGGER tracks_au AFTER UPDATE ON tracks BEGIN
    INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album, album_artist, genre)
    VALUES ('delete', old.id, old.title, old.artist, old.album, old.album_artist, old.genre);
    INSERT INTO tracks_fts(rowid, title, artist, album, album_artist, genre)
    VALUES (new.id, new.title, new.artist, new.album, new.album_artist, new.genre);
END;

CREATE TABLE scan_errors (
    path  TEXT PRIMARY KEY,
    error TEXT NOT NULL,
    at    INTEGER NOT NULL
);
"#;

pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA journal_size_limit=33554432; PRAGMA foreign_keys=ON;")?;
    backup_before_upgrade(&conn, path)?;
    migrate(&conn)?;
    // every transaction takes the write lock at its start and waits for it; one that only takes
    // it at its first write fails at once with "database is locked" if another wrote meanwhile
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    Ok(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    migrate(&conn)?;
    Ok(conn)
}

/// 1 = the last scan did not find the file: hidden, but its playlists, plays and fixes stay.
const SCHEMA_V12: &str = "ALTER TABLE tracks ADD COLUMN missing INTEGER NOT NULL DEFAULT 0;";

const SCHEMAS: [&str; 12] = [
    SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8, SCHEMA_V9, SCHEMA_V10, SCHEMA_V11, SCHEMA_V12,
];

fn version_of(conn: &Connection) -> rusqlite::Result<usize> {
    conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map(|v| v as usize)
}

/// Each step and its version number are saved in one transaction: a crash leaves the database at
/// the previous version, never half way.
fn migrate(conn: &Connection) -> Result<()> {
    while version_of(conn)? < SCHEMAS.len() {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let step = (|| -> Result<()> {
            let v = version_of(conn)?; // another connection may have been first
            if let Some(sql) = SCHEMAS.get(v) {
                conn.execute_batch(sql)?;
                conn.execute_batch(&format!("PRAGMA user_version = {}", v + 1))?;
            }
            Ok(())
        })();
        if let Err(e) = step {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
        conn.execute_batch("COMMIT")?;
    }
    Ok(())
}

/// Before an upgrade of an existing library, a copy is kept next to it: `<name>.v<old>.bak`.
fn backup_before_upgrade(conn: &Connection, path: &Path) -> Result<()> {
    let v = version_of(conn)?;
    if v == 0 || v >= SCHEMAS.len() {
        return Ok(());
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".v{v}.bak"));
    let copy = std::path::PathBuf::from(name);
    if !copy.exists() {
        // written under another name first, so a half-written copy is never taken for a backup
        let part = copy.with_extension("part");
        let _ = std::fs::remove_file(&part);
        conn.execute("VACUUM INTO ?1", [part.to_string_lossy()])?;
        std::fs::rename(&part, &copy)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_library_is_backed_up_and_upgraded() {
        let path = std::env::temp_dir().join(format!("echon_upgrade_{}.db", std::process::id()));
        let copy = std::path::PathBuf::from(format!("{}.v11.bak", path.display()));
        let _ = (std::fs::remove_file(&path), std::fs::remove_file(&copy));
        {
            let old = Connection::open(&path).unwrap();
            for sql in &SCHEMAS[..11] {
                old.execute_batch(sql).unwrap();
            }
            old.execute_batch("PRAGMA user_version = 11").unwrap();
        }
        assert_eq!(version_of(&open(&path).unwrap()).unwrap(), 12);
        assert_eq!(version_of(&Connection::open(&copy).unwrap()).unwrap(), 11);
        let _ = (std::fs::remove_file(&path), std::fs::remove_file(&copy));
    }

    #[test]
    fn migrates_and_fts_follows_inserts_updates_deletes() {
        let conn = open_in_memory().unwrap();
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,artist,added_at,scanned_at)
             VALUES ('/a.flac',1,1,'flac','Café Song','Some Band',0,0)",
            [],
        )
        .unwrap();
        let hits = |q: &str| -> i64 {
            conn.query_row(
                "SELECT count(*) FROM tracks_fts WHERE tracks_fts MATCH ?1",
                [q],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(hits("cafe"), 1); // diacritics folded
        conn.execute("UPDATE tracks SET title='Other' WHERE path='/a.flac'", []).unwrap();
        assert_eq!(hits("cafe"), 0);
        assert_eq!(hits("other"), 1);
        conn.execute("DELETE FROM tracks", []).unwrap();
        assert_eq!(hits("other"), 0);
    }
}
