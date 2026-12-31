use crate::library::{effective_album, parent_dir};
use crate::{tags, SUPPORTED_EXTENSIONS};
use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use rusqlite::TransactionBehavior;
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

#[derive(Debug, Default)]
pub struct ScanReport {
    pub seen: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Incremental scan: only files whose mtime or size changed are re-read.
/// A file that was renamed or moved (same file name, size, mtime and duration as exactly one
/// missing track) keeps its track, so playlists, fixes, plays and lyrics stay with it.
/// Other files under `root` that are no longer found are marked missing, never deleted: they are
/// hidden, keep their playlists, fixes and plays, and return when the file does.
/// Nothing is marked below a folder that could not be read.
/// `report.removed` counts the songs newly marked missing.
/// `progress` is called after each supported file with the running count.
pub fn scan(
    conn: &mut Connection,
    root: &Path,
    mut progress: impl FnMut(usize, &Path),
) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    let ts = now();

    // path -> (mtime, size) for everything already indexed under root
    let mut known: HashMap<String, (i64, i64)> = HashMap::new();
    let mut gone: HashSet<String> = HashSet::new(); // already marked missing
    {
        let mut stmt = conn.prepare("SELECT path, mtime, size, missing FROM tracks")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, bool>(3)?)))?;
        for row in rows {
            let (p, m, s, missing) = row?;
            if Path::new(&p).starts_with(root) {
                if missing {
                    gone.insert(p.clone());
                }
                known.insert(p, (m, s));
            }
        }
    }

    // what a moved file would still have in common with the path it was known under
    let mut maybe_moved: HashSet<MoveKey> = HashSet::new();
    for (path, &(mtime, size)) in &known {
        if let Some(name) = Path::new(original(path)).file_name() {
            maybe_moved.insert((name.to_os_string(), mtime, size));
        }
    }
    // new files that could be a moved track: decided after the walk, when we know what is missing
    let mut deferred: Vec<(String, i64, i64, tags::TrackInfo)> = Vec::new();

    // The walk holds no lock: what it finds is written in short batches, so playlists and settings
    // can be changed while a scan runs. Songs are only marked missing at the very end, so a scan
    // that is interrupted never hides anything it had not reached.
    let root_str = root.to_string_lossy().into_owned();
    let registered = crate::library::folders(conn)?.contains(&root_str);
    let mut ops: Vec<Op> = Vec::new();
    let mut flushed = Instant::now();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut unreadable: Vec<PathBuf> = Vec::new();
    // problems under this folder are listed afresh by every scan
    let old_errors: Vec<String> = {
        let mut q = tx.prepare("SELECT path FROM scan_errors")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for p in old_errors.iter().filter(|p| Path::new(p).starts_with(root)) {
        tx.execute("DELETE FROM scan_errors WHERE path = ?1", [p])?;
    }
    tx.commit()?;
    for entry in WalkDir::new(root).follow_links(false) {
        if ops.len() >= 100 || (!ops.is_empty() && flushed.elapsed() >= Duration::from_millis(500)) {
            if !flush(conn, &mut ops, registered.then_some(root), ts)? {
                return Ok(report); // the folder was removed while it was being scanned
            }
            flushed = Instant::now();
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let at = e.path().unwrap_or(root).to_path_buf();
                ops.push(Op::Error(at.to_string_lossy().into_owned(), e.to_string()));
                unreadable.push(at);
                report.failed += 1;
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file() || !is_supported(path) {
            continue;
        }
        report.seen += 1;
        progress(report.seen, path);

        let path_str = path.to_string_lossy().into_owned();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                ops.push(Op::Error(path_str.clone(), e.to_string()));
                report.failed += 1;
                known.remove(&path_str); // it is there, only unreadable
                continue;
            }
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let size = meta.len() as i64;

        let previous = known.remove(&path_str);
        // a song that was set aside is back (the original drive or file returned)
        if previous != Some((mtime, size)) {
            let back = known
                .iter()
                .find(|(p, v)| p.contains('\u{1}') && original(p) == path_str && **v == (mtime, size))
                .map(|(p, _)| p.clone());
            if let Some(back) = back {
                ops.push(Op::Back { path: path_str, back: back.clone() });
                known.remove(&back);
                report.updated += 1;
                continue;
            }
        }
        if previous == Some((mtime, size)) {
            if gone.contains(&path_str) {
                ops.push(Op::Found(path_str));
                report.updated += 1;
            } else {
                report.unchanged += 1;
            }
            continue;
        }

        match tags::read_track(path) {
            Ok(t) => {
                let could_be_moved = previous.is_none()
                    && path.file_name().is_some_and(|n| maybe_moved.contains(&(n.to_os_string(), mtime, size)));
                if could_be_moved {
                    deferred.push((path_str, mtime, size, t));
                    continue;
                }
                ops.push(Op::Save { path: path_str, mtime, size, info: Box::new(t), known: previous.is_some() });
                if previous.is_some() { report.updated += 1 } else { report.added += 1 }
            }
            Err(e) => {
                ops.push(Op::Error(path_str, e.to_string()));
                report.failed += 1;
            }
        }
    }
    if !flush(conn, &mut ops, registered.then_some(root), ts)? {
        return Ok(report);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // what is below an unreadable folder is unknown, not missing
    known.retain(|p, _| !unreadable.iter().any(|dir| Path::new(p).starts_with(dir)));

    // Pair new files with missing tracks. Only a one-to-one match counts.
    let mut missing: HashMap<MoveKey, Vec<(String, Option<i64>)>> = HashMap::new();
    for (path, &(mtime, size)) in &known {
        if let Some(name) = Path::new(original(path)).file_name() {
            let duration: Option<i64> =
                tx.query_row("SELECT duration_ms FROM tracks WHERE path = ?1", [path], |r| r.get(0))?;
            missing.entry((name.to_os_string(), mtime, size)).or_default().push((path.clone(), duration));
        }
    }
    let key_of = |path: &str, mtime: i64, size: i64| -> MoveKey {
        (Path::new(path).file_name().unwrap_or_default().to_os_string(), mtime, size)
    };
    let mut wanted: HashMap<(MoveKey, Option<i64>), usize> = HashMap::new();
    for (path, mtime, size, t) in &deferred {
        *wanted.entry((key_of(path, *mtime, *size), t.duration_ms.map(|d| d as i64))).or_default() += 1;
    }
    for (path, mtime, size, t) in &deferred {
        let key = key_of(path, *mtime, *size);
        let duration = t.duration_ms.map(|d| d as i64);
        let matches: Vec<&String> = missing
            .get(&key)
            .into_iter()
            .flatten()
            .filter(|(_, d)| *d == duration)
            .map(|(p, _)| p)
            .collect();
        match matches.as_slice() {
            [old] if wanted[&(key.clone(), duration)] == 1 => {
                move_track(&tx, old.as_str(), path, t.album.as_deref().unwrap_or(""))?;
                save_track(&tx, path, *mtime, *size, t, ts)?; // refresh anything read from folder names
                known.remove(old.as_str());
                report.updated += 1;
            }
            _ => {
                save_track(&tx, path, *mtime, *size, t, ts)?;
                report.added += 1;
            }
        }
    }

    // Whatever is left in `known` was not found on disk this time.
    for path in known.keys().filter(|p| !gone.contains(*p)) {
        tx.execute("UPDATE tracks SET missing = 1 WHERE path = ?1", [path])?;
        report.removed += 1;
    }
    report.updated += reunite(&tx)?;
    tx.commit()?;
    Ok(report)
}

/// Something the walk found, waiting to be written.
enum Op {
    Error(String, String),
    /// An unchanged file that had been marked missing.
    Found(String),
    /// A set-aside song is back at `path`.
    Back { path: String, back: String },
    Save { path: String, mtime: i64, size: i64, info: Box<tags::TrackInfo>, known: bool },
}

/// Writes one batch. False: `folder` (a registered music folder) was removed meanwhile; the batch
/// is dropped and everything below it stays hidden.
fn flush(conn: &mut Connection, ops: &mut Vec<Op>, folder: Option<&Path>, ts: i64) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(root) = folder {
        if !crate::library::folders(&tx)?.iter().any(|f| Path::new(f) == root) {
            ops.clear();
            return Ok(false);
        }
    }
    for op in ops.drain(..) {
        match op {
            Op::Error(path, e) => record_error(&tx, &path, &e, ts)?,
            Op::Found(path) => {
                tx.execute("UPDATE tracks SET missing = 0 WHERE path = ?1", [&path])?;
            }
            Op::Back { path, back } => {
                set_aside(&tx, &path)?;
                tx.execute("UPDATE tracks SET path = ?2, missing = 0 WHERE path = ?1", params![back, path])?;
            }
            Op::Save { path, mtime, size, info, known } => {
                if known && !same_song(&tx, &path, &info)? {
                    set_aside(&tx, &path)?;
                }
                save_track(&tx, &path, mtime, size, &info, ts)?;
            }
        }
    }
    tx.commit()?;
    Ok(true)
}

/// A song whose path was taken over by a different file is kept as `path` + U+0001 + id.
fn original(path: &str) -> &str {
    path.split('\u{1}').next().unwrap_or(path)
}

/// Is the file now at this path still the song that was indexed there? Editing tags and
/// re-encoding keep the length; another rip of the same song is within a few seconds and keeps
/// title and artist. Anything else is a different song.
fn same_song(tx: &Transaction, path: &str, t: &tags::TrackInfo) -> Result<bool> {
    let (ms, title, artist): (Option<i64>, Option<String>, Option<String>) = tx.query_row(
        "SELECT duration_ms, title, artist FROM tracks WHERE path = ?1",
        [path],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let (Some(a), Some(b)) = (ms, t.duration_ms.map(|d| d as i64)) else { return Ok(true) };
    let apart = (a - b).abs();
    let same_tags = title.as_deref() == t.title.as_deref() && artist.as_deref() == t.artist.as_deref();
    Ok(apart <= 1000 || (same_tags && apart <= 5000))
}

/// Moves the song at `path` out of the way, keeping everything that belongs to it.
fn set_aside(tx: &Transaction, path: &str) -> Result<()> {
    tx.execute("UPDATE tracks SET path = path || char(1) || id, missing = 1 WHERE path = ?1", [path])?;
    Ok(())
}

/// Moves between music folders: a missing song and exactly one unused present copy of the same
/// file (name, size, time, length) are one song, whichever folder was scanned first.
fn reunite(tx: &Transaction) -> Result<usize> {
    let lost: Vec<(i64, String, i64, i64, Option<i64>)> = {
        let mut q = tx.prepare("SELECT id, path, mtime, size, duration_ms FROM tracks WHERE missing = 1")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let name = |p: &str| Path::new(original(p)).file_name().map(|n| n.to_os_string());
    let mut moved = 0;
    for (id, old, mtime, size, ms) in &lost {
        let twins = lost
            .iter()
            .filter(|x| x.2 == *mtime && x.3 == *size && x.4 == *ms && name(&x.1) == name(old))
            .count();
        let found: Vec<(i64, String, Option<String>)> = {
            let mut q = tx.prepare_cached(
                "SELECT id, path, album FROM tracks t
                 WHERE missing = 0 AND mtime = ?1 AND size = ?2 AND duration_ms IS ?3
                   AND NOT EXISTS (SELECT 1 FROM playlist_tracks WHERE track_id = t.id)
                   AND NOT EXISTS (SELECT 1 FROM plays WHERE track_id = t.id)
                   AND NOT EXISTS (SELECT 1 FROM fixes WHERE track_id = t.id AND (auto = 0 OR status = 'rejected'))",
            )?;
            let rows = q.query_map(params![mtime, size, ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|x: &(i64, String, Option<String>)| name(&x.1) == name(old))
                .collect()
        };
        if let ([(copy, new, album)], 1) = (found.as_slice(), twins) {
            tx.execute("DELETE FROM tracks WHERE id = ?1", [copy])?;
            move_track(tx, old, new, album.as_deref().unwrap_or(""))?;
            tx.execute("UPDATE tracks SET missing = 0 WHERE id = ?1", [id])?;
            moved += 1;
        }
    }
    Ok(moved)
}

/// File name, mtime and size.
type MoveKey = (OsString, i64, i64);

fn save_track(tx: &Transaction, path: &str, mtime: i64, size: i64, t: &tags::TrackInfo, ts: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO tracks (path, mtime, size, codec, sample_rate, bit_depth, channels,
            bitrate_kbps, duration_ms, title, artist, album_artist, album, track_no,
            disc_no, year, genre, mb_recording_id, rg_track_gain, rg_album_gain, rg_track_peak,
            rg_album_peak, has_art, has_lyrics, added_at, scanned_at, art_hash)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?25,?26)
         ON CONFLICT(path) DO UPDATE SET
            mtime=excluded.mtime, size=excluded.size, codec=excluded.codec,
            sample_rate=excluded.sample_rate, bit_depth=excluded.bit_depth,
            channels=excluded.channels, bitrate_kbps=excluded.bitrate_kbps,
            duration_ms=excluded.duration_ms, title=excluded.title,
            artist=excluded.artist, album_artist=excluded.album_artist,
            album=excluded.album, track_no=excluded.track_no, disc_no=excluded.disc_no,
            year=excluded.year, genre=excluded.genre,
            mb_recording_id=excluded.mb_recording_id, rg_track_gain=excluded.rg_track_gain,
            rg_album_gain=excluded.rg_album_gain, rg_track_peak=excluded.rg_track_peak,
            rg_album_peak=excluded.rg_album_peak,
            has_art=excluded.has_art, has_lyrics=excluded.has_lyrics,
            scanned_at=excluded.scanned_at, art_hash=excluded.art_hash, missing=0",
        params![
            path, mtime, size, t.codec, t.sample_rate, t.bit_depth, t.channels,
            t.bitrate_kbps, t.duration_ms, t.title, t.artist, t.album_artist, t.album,
            t.track_no, t.disc_no, t.year, t.genre, t.mb_recording_id, t.rg_track_gain,
            t.rg_album_gain, t.rg_track_peak, t.rg_album_peak,
            t.has_art as i64, t.has_lyrics as i64, ts, t.art_hash
        ],
    )?;
    tx.execute("DELETE FROM scan_errors WHERE path = ?1", [path])?;
    Ok(())
}

/// Gives a track its new path, keeping its id. Covers fetched for the old folder come along.
fn move_track(tx: &Transaction, old: &str, new: &str, album: &str) -> Result<()> {
    tx.execute("UPDATE tracks SET path = ?2 WHERE path = ?1", params![old, new])?;
    let (from, to) = (parent_dir(old), parent_dir(new));
    if from != to {
        tx.execute(
            "INSERT OR IGNORE INTO album_art(dir, album, path, source, status, reason, tried_at, version)
             SELECT ?2, album, path, source, status, reason, tried_at, version FROM album_art WHERE dir = ?1",
            params![from, to],
        )?;
        // a song with no album tag is filed under its folder's name, which may have changed
        let (was, is) = (effective_album(old, album), effective_album(new, album));
        if was != is {
            tx.execute(
                "INSERT OR IGNORE INTO album_art(dir, album, path, source, status, reason, tried_at, version)
                 SELECT ?3, ?4, path, source, status, reason, tried_at, version
                 FROM album_art WHERE dir = ?1 AND album = ?2",
                params![from, was, to, is],
            )?;
        }
    }
    Ok(())
}

fn record_error(tx: &rusqlite::Transaction, path: &str, err: &str, ts: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO scan_errors(path, error, at) VALUES (?1, ?2, ?3)
         ON CONFLICT(path) DO UPDATE SET error=excluded.error, at=excluded.at",
        params![path, err, ts],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A short silent mono WAV with `samples` 16-bit samples.
    fn wav(samples: u32) -> Vec<u8> {
        let data = samples * 2;
        let mut w = b"RIFF".to_vec();
        w.extend((36 + data).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes());
        w.extend(1u16.to_le_bytes());
        w.extend(1u16.to_le_bytes());
        w.extend(8000u32.to_le_bytes());
        w.extend(16000u32.to_le_bytes());
        w.extend(2u16.to_le_bytes());
        w.extend(16u16.to_le_bytes());
        w.extend(b"data");
        w.extend(data.to_le_bytes());
        w.resize(44 + data as usize, 0);
        w
    }

    #[test]
    fn renaming_a_folder_keeps_playlist_entries_and_fixes() {
        let root = std::env::temp_dir().join(format!("echon_move_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Old Album")).unwrap();
        std::fs::write(root.join("Old Album").join("song.wav"), wav(8000)).unwrap();

        let mut conn = crate::db::open(&root.join("library.db")).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        let id: i64 = conn.query_row("SELECT id FROM tracks", [], |r| r.get(0)).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO playlists(id, name, created_at) VALUES (1, 'Mine', 0);
             INSERT INTO playlist_tracks(playlist_id, track_id, position) VALUES (1, {id}, 0);
             INSERT INTO fixes(track_id, field, old, new, reason, confidence, status)
             VALUES ({id}, 'title', 'song', 'Fixed Title', 'test', 1.0, 'applied');"
        ))
        .unwrap();
        // a cover found online for the untagged album, which is named after its folder
        conn.execute(
            "INSERT INTO album_art(dir, album, path, status, tried_at, version)
             VALUES (?1, 'Old Album', 'cover.jpg', 'found', 0, 1)",
            [root.join("Old Album").to_string_lossy().into_owned()],
        )
        .unwrap();

        std::fs::rename(root.join("Old Album"), root.join("New Album")).unwrap();
        let report = scan(&mut conn, &root, |_, _| {}).unwrap();
        assert_eq!((report.added, report.updated, report.removed), (0, 1, 0));

        let (new_id, path): (i64, String) =
            conn.query_row("SELECT id, path FROM tracks", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(new_id, id);
        assert!(path.contains("New Album"));
        let count = |sql: &str| -> i64 { conn.query_row(sql, [id], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM playlist_tracks WHERE track_id = ?1"), 1);
        assert_eq!(count("SELECT count(*) FROM fixes WHERE track_id = ?1 AND new = 'Fixed Title'"), 1);
        let new_dir = root.join("New Album").to_string_lossy().into_owned();
        let cover = crate::coverart::art_path(&conn, &new_dir, "New Album").unwrap();
        assert_eq!(cover.as_deref(), Some("cover.jpg"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn two_identical_copies_are_not_guessed_at() {
        let root = std::env::temp_dir().join(format!("echon_copies_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a").join("song.wav"), wav(8000)).unwrap();
        let mut conn = crate::db::open(&root.join("library.db")).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();

        // one missing track, two new files that both look like it
        for dir in ["b", "c"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            let copy = root.join(dir).join("song.wav");
            std::fs::copy(root.join("a").join("song.wav"), &copy).unwrap();
            let time = std::fs::metadata(root.join("a").join("song.wav")).unwrap().modified().unwrap();
            std::fs::File::options().write(true).open(&copy).unwrap().set_modified(time).unwrap();
        }
        std::fs::remove_dir_all(root.join("a")).unwrap();
        let report = scan(&mut conn, &root, |_, _| {}).unwrap();
        assert_eq!((report.added, report.updated, report.removed), (2, 0, 1));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A library with one song in "a", in a playlist and with a suggested fix.
    fn one_song(name: &str) -> (std::path::PathBuf, Connection) {
        let root = std::env::temp_dir().join(format!("echon_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a").join("song.wav"), wav(8000)).unwrap();
        let mut conn = crate::db::open(&root.join("library.db")).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        conn.execute_batch(
            "INSERT INTO playlists(id, name, created_at) VALUES (1, 'Mine', 0);
             INSERT INTO playlist_tracks(playlist_id, track_id, position) SELECT 1, id, 0 FROM tracks;
             INSERT INTO fixes(track_id, field, old, new, reason, confidence, status)
             SELECT id, 'genre', '', 'Pop', 'test', 0.5, 'pending' FROM tracks;",
        )
        .unwrap();
        (root, conn)
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_vanished_song_is_hidden_not_deleted_and_comes_back() {
        let (root, mut conn) = one_song("missing_test");
        let id = count(&conn, "SELECT id FROM tracks");
        let (song, away) = (root.join("a").join("song.wav"), root.join("song.away"));
        std::fs::rename(&song, &away).unwrap();

        assert_eq!(scan(&mut conn, &root, |_, _| {}).unwrap().removed, 1);
        assert_eq!(scan(&mut conn, &root, |_, _| {}).unwrap().removed, 0); // counted once
        crate::fixes::detect(&conn).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM playlist_tracks"), 1);
        assert_eq!(count(&conn, "SELECT count(*) FROM fixes"), 1);
        assert!(crate::playlists::tracks(&conn, 1).unwrap().is_empty());
        assert!(crate::library::list(&conn, 10).unwrap().is_empty());
        assert_eq!(crate::library::stats(&conn).unwrap().tracks, 0);

        std::fs::rename(&away, &song).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        assert_eq!(crate::playlists::tracks(&conn, 1).unwrap()[0].1.id, id);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_different_file_at_the_same_path_does_not_take_over() {
        let (root, mut conn) = one_song("swap_test");
        let id = count(&conn, "SELECT id FROM tracks");
        let song = root.join("a").join("song.wav");
        let away = root.join("song.away");
        std::fs::rename(&song, &away).unwrap();
        std::fs::write(&song, wav(80_000)).unwrap(); // another song under the same name
        scan(&mut conn, &root, |_, _| {}).unwrap();
        assert!(crate::playlists::tracks(&conn, 1).unwrap().is_empty());
        assert_eq!(count(&conn, "SELECT count(*) FROM tracks"), 2);

        std::fs::remove_file(&song).unwrap();
        std::fs::rename(&away, &song).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        assert_eq!(crate::playlists::tracks(&conn, 1).unwrap()[0].1.id, id);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_move_to_another_music_folder_keeps_the_playlist() {
        let (root, mut conn) = one_song("across_test");
        let id = count(&conn, "SELECT id FROM tracks");
        let other = root.with_extension("other");
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).unwrap();
        std::fs::rename(root.join("a").join("song.wav"), other.join("song.wav")).unwrap();
        // the new folder is scanned first
        scan(&mut conn, &other, |_, _| {}).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        assert_eq!(crate::playlists::tracks(&conn, 1).unwrap()[0].1.id, id);
        assert_eq!(count(&conn, "SELECT count(*) FROM tracks"), 1);
        let _ = (std::fs::remove_dir_all(&root), std::fs::remove_dir_all(&other));
    }

    #[test]
    fn the_library_can_be_changed_while_a_scan_runs() {
        let (root, mut conn) = one_song("busy_test");
        for i in 0..150u32 {
            std::fs::write(root.join("a").join(format!("{i}.wav")), wav(100 + i)).unwrap();
        }
        let other = Connection::open(root.join("library.db")).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap(); // fail at once if locked
        scan(&mut conn, &root, |_, _| {
            other.execute("UPDATE playlists SET name = name", []).unwrap();
        })
        .unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM tracks"), 151);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_interrupted_scan_hides_nothing() {
        let (root, mut conn) = one_song("halt_test");
        std::fs::write(root.join("a").join("other.wav"), wav(100)).unwrap();
        scan(&mut conn, &root, |_, _| {}).unwrap();
        let halted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan(&mut conn, &root, |_, _| panic!("stopped half way"))
        }));
        assert!(halted.is_err());
        assert_eq!(count(&conn, "SELECT count(*) FROM tracks WHERE missing = 0"), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_folder_marks_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (root, mut conn) = one_song("locked_test");
        let dir = root.join("a");
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        // an administrator can read it anyway: nothing to test then
        if std::fs::read_dir(&dir).is_err() {
            let report = scan(&mut conn, &root, |_, _| {}).unwrap();
            assert_eq!((report.removed, report.failed), (0, 1));
            assert_eq!(count(&conn, "SELECT count(*) FROM tracks WHERE missing = 0"), 1);
        }
        mode(0o755);
        let _ = std::fs::remove_dir_all(&root);
    }
}
