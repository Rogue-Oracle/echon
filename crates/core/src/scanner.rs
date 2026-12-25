use crate::{tags, SUPPORTED_EXTENSIONS};
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;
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
/// Files under `root` that no longer exist are removed from the index.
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
                        path_str, mtime, size, t.codec, t.sample_rate, t.bit_depth, t.channels,
                        t.bitrate_kbps, t.duration_ms, t.title, t.artist, t.album_artist, t.album,
                        t.track_no, t.disc_no, t.year, t.genre, t.mb_recording_id, t.rg_track_gain,
                        t.rg_album_gain, t.rg_track_peak, t.rg_album_peak,
                        t.has_art as i64, t.has_lyrics as i64, ts, t.art_hash
                    ],
                )?;
                tx.execute("DELETE FROM scan_errors WHERE path = ?1", [&path_str])?;
                if previous.is_some() { report.updated += 1 } else { report.added += 1 }
            }
            Err(e) => {
                record_error(&tx, &path_str, &e.to_string(), ts)?;
                report.failed += 1;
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

fn record_error(tx: &rusqlite::Transaction, path: &str, err: &str, ts: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO scan_errors(path, error, at) VALUES (?1, ?2, ?3)
         ON CONFLICT(path) DO UPDATE SET error=excluded.error, at=excluded.at",
        params![path, err, ts],
    )?;
    Ok(())
}
