use crate::library::{map_row_at, TrackRow, COLS};
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub count: i64,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn create(conn: &Connection, name: &str) -> Result<i64> {
    let name = name.trim();
    if name.is_empty() {
        bail!("playlist name is empty");
    }
    conn.execute(
        "INSERT INTO playlists(name, created_at) VALUES (?1, ?2)",
        params![name, now()],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn rename(conn: &Connection, id: i64, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("playlist name is empty");
    }
    conn.execute("UPDATE playlists SET name = ?1 WHERE id = ?2", params![name, id])?;
    Ok(())
}

pub fn delete(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM playlist_tracks WHERE playlist_id = ?1", [id])?;
    conn.execute("DELETE FROM playlists WHERE id = ?1", [id])?;
    Ok(())
}

pub fn list(conn: &Connection) -> Result<Vec<Playlist>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.name,
                (SELECT count(*) FROM playlist_tracks pt JOIN tracks t ON t.id = pt.track_id
                  WHERE pt.playlist_id = p.id AND t.missing = 0)
         FROM playlists p ORDER BY p.name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Playlist { id: r.get(0)?, name: r.get(1)?, count: r.get(2)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Append tracks to the end of a playlist (duplicates are allowed).
pub fn add_tracks(conn: &Connection, playlist_id: i64, track_ids: &[i64]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let mut pos: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), 0) FROM playlist_tracks WHERE playlist_id = ?1",
        [playlist_id],
        |r| r.get(0),
    )?;
    for id in track_ids {
        pos += 1;
        tx.execute(
            "INSERT INTO playlist_tracks(playlist_id, track_id, position) VALUES (?1, ?2, ?3)",
            params![playlist_id, id, pos],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn remove_entry(conn: &Connection, entry_id: i64) -> Result<()> {
    conn.execute("DELETE FROM playlist_tracks WHERE id = ?1", [entry_id])?;
    Ok(())
}

/// Tracks of a playlist in order, each with its playlist-entry id.
pub fn tracks(conn: &Connection, playlist_id: i64) -> Result<Vec<(i64, TrackRow)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT pt.id, {COLS} FROM playlist_tracks pt
         JOIN tracks t ON t.id = pt.track_id
         WHERE pt.playlist_id = ?1 AND t.missing = 0 ORDER BY pt.position, pt.id"
    ))?;
    let rows = stmt.query_map([playlist_id], |r| Ok((r.get(0)?, map_row_at(r, 1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn add_track(conn: &Connection, path: &str, title: &str) -> i64 {
        conn.execute(
            "INSERT INTO tracks(path,mtime,size,codec,title,added_at,scanned_at)
             VALUES (?1,1,1,'flac',?2,0,0)",
            params![path, title],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn playlist_roundtrip_order_and_cascade() {
        let conn = db::open_in_memory().unwrap();
        let a = add_track(&conn, "/a.flac", "A");
        let b = add_track(&conn, "/b.flac", "B");
        let pl = create(&conn, "  Road trip ").unwrap();
        add_tracks(&conn, pl, &[b, a, b]).unwrap();

        let t = tracks(&conn, pl).unwrap();
        let titles: Vec<_> = t.iter().map(|(_, r)| r.title.as_str()).collect();
        assert_eq!(titles, ["B", "A", "B"]);
        assert_eq!(list(&conn).unwrap()[0].name, "Road trip");
        assert_eq!(list(&conn).unwrap()[0].count, 3);

        remove_entry(&conn, t[0].0).unwrap();
        assert_eq!(tracks(&conn, pl).unwrap().len(), 2);

        // deleting a track (file removed from disk) drops it from playlists
        conn.execute("DELETE FROM tracks WHERE id = ?1", [a]).unwrap();
        assert_eq!(tracks(&conn, pl).unwrap().len(), 1);

        delete(&conn, pl).unwrap();
        assert!(list(&conn).unwrap().is_empty());
        assert!(create(&conn, "   ").is_err());
    }
}
