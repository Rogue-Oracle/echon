//! Slow-song detection: which songs are slow and quiet, found by listening to a short piece of
//! each song once (see `echon_audio::tempo`) and keeping three small numbers per song:
//!   bpm   - beats per minute
//!   level - average loudness in dB (about -8 very loud ... -30 very quiet)
//!   pulse - how clear the beat is, 0 to 100 (ambient, classical and many ballads score low)
//! About 10 bytes per song, so 200 000 songs are roughly 2 MB. Used by the "Late night" mix.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// A song counts as slow and calm when this holds (table alias `x` = `tempo`).
pub const SLOW_SQL: &str = "(x.bpm > 0 AND ((x.bpm <= 100 AND x.level <= -13) OR (x.bpm <= 75 AND x.level <= -9) OR (x.pulse < 50 AND x.level <= -20)))";

/// Songs not analysed yet: the ones you play most first, then the rest.
pub fn pending_ids(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT t.id FROM tracks t
         WHERE t.missing = 0 AND NOT EXISTS (SELECT 1 FROM tempo x WHERE x.track_id = t.id)
         ORDER BY (SELECT count(*) FROM plays p WHERE p.track_id = t.id) DESC, t.id",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// (path, length in ms) of a song.
pub fn song_file(conn: &Connection, id: i64) -> Result<Option<(String, Option<i64>)>> {
    Ok(conn
        .query_row("SELECT path, duration_ms FROM tracks WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// `bpm` 0 means "listened, but nothing usable" (silence, too short): saved so it is not retried.
pub fn save(conn: &Connection, track_id: i64, bpm: i64, level: i64, pulse: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO tempo(track_id, bpm, level, pulse) VALUES (?1, ?2, ?3, ?4)",
        params![track_id, bpm, level, pulse],
    )?;
    Ok(())
}

/// (songs analysed, songs in the library, slow songs found)
pub fn counts(conn: &Connection) -> Result<(i64, i64, i64)> {
    let one = |sql: &str| -> rusqlite::Result<i64> { conn.query_row(sql, [], |r| r.get(0)) };
    Ok((
        one("SELECT count(*) FROM tempo x JOIN tracks t ON t.id = x.track_id WHERE t.missing = 0")?,
        one("SELECT count(*) FROM tracks WHERE missing = 0")?,
        one(&format!("SELECT count(*) FROM tempo x JOIN tracks t ON t.id = x.track_id WHERE t.missing = 0 AND {SLOW_SQL}"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn pending_list_puts_played_songs_first_and_slow_rule_is_sane() {
        let conn = db::open_in_memory().unwrap();
        for i in 0..4 {
            conn.execute(
                "INSERT INTO tracks(path,mtime,size,codec,title,added_at,scanned_at) VALUES (?1,1,1,'flac','t',0,0)",
                [format!("/m/{i}.flac")],
            )
            .unwrap();
        }
        crate::mixes::log_play(&conn, 3).unwrap();
        crate::mixes::log_play(&conn, 3).unwrap();
        assert_eq!(pending_ids(&conn).unwrap(), vec![3, 1, 2, 4]);
        save(&conn, 3, 62, -19, 80).unwrap(); // slow ballad
        save(&conn, 1, 128, -9, 90).unwrap(); // loud dance track
        save(&conn, 2, 117, -27, 30).unwrap(); // quiet, no clear beat (ambient)
        save(&conn, 4, 0, -80, 0).unwrap(); // silence: kept, never counted as slow
        assert_eq!(pending_ids(&conn).unwrap().len(), 0);
        assert_eq!(counts(&conn).unwrap(), (4, 4, 2));
        let slow: Vec<i64> = {
            let mut s = conn.prepare(&format!("SELECT x.track_id FROM tempo x WHERE {SLOW_SQL} ORDER BY 1")).unwrap();
            let r = s.query_map([], |r| r.get(0)).unwrap();
            r.map(|x| x.unwrap()).collect()
        };
        assert_eq!(slow, vec![2, 3]);
    }
}
