use crate::library::{effective_album, parent_dir};
use crate::{tags, SUPPORTED_EXTENSIONS};
use anyhow::Result;
use rusqlite::{params, Connection, Transaction};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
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
/// Other files under `root` that no longer exist are removed from the index.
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
    {
        let mut stmt = conn.prepare("SELECT path, mtime, size FROM tracks")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?;
        for row in rows {
            let (p, m, s) = row?;
            if Path::new(&p).starts_with(root) {
                known.insert(p, (m, s));
            }
        }
    }

    // what a moved file would still have in common with the path it was known under
    let mut maybe_moved: HashSet<MoveKey> = HashSet::new();
    for (path, &(mtime, size)) in &known {
        if let Some(name) = Path::new(path).file_name() {
            maybe_moved.insert((name.to_os_string(), mtime, size));
        }
    }
    // new files that could be a moved track: decided after the walk, when we know what is missing
    let mut deferred: Vec<(String, i64, i64, tags::TrackInfo)> = Vec::new();

    let tx = conn.transaction()?;
    for entry in WalkDir::new(root).follow_links(false).into_iter().filter_map(|e| e.ok()) {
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
                record_error(&tx, &path_str, &e.to_string(), ts)?;
                report.failed += 1;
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
        if previous == Some((mtime, size)) {
            report.unchanged += 1;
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
                save_track(&tx, &path_str, mtime, size, &t, ts)?;
                if previous.is_some() { report.updated += 1 } else { report.added += 1 }
            }
            Err(e) => {
                record_error(&tx, &path_str, &e.to_string(), ts)?;
                report.failed += 1;
            }
        }
    }

    // Pair new files with missing tracks. Only a one-to-one match counts.
    let mut missing: HashMap<MoveKey, Vec<(String, Option<i64>)>> = HashMap::new();
    for (path, &(mtime, size)) in &known {
        if let Some(name) = Path::new(path).file_name() {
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
    for path in known.keys() {
        tx.execute("DELETE FROM tracks WHERE path = ?1", [path])?;
        report.removed += 1;
    }
    tx.commit()?;
    Ok(report)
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
            scanned_at=excluded.scanned_at, art_hash=excluded.art_hash",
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
}
