//! Phase 1 test harness: scan a folder, then browse/search the index.
//!   echon-cli scan <folder>      echon-cli stats      echon-cli list [n]      echon-cli search <words>
//! Set ECHON_DB to choose the database file (default: ./echon.db).

use anyhow::{bail, Result};
use echon_core::{db, library, scanner};
use std::path::{Path, PathBuf};

fn print_rows(rows: &[library::TrackRow]) {
    for r in rows {
        let secs = r.duration_ms.unwrap_or(0) / 1000;
        println!(
            "{:<14} {:>2}:{:02}  {} - {}  [{}]",
            r.badge(), secs / 60, secs % 60, r.artist, r.title, r.album
        );
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let db_path = PathBuf::from(std::env::var("ECHON_DB").unwrap_or_else(|_| "echon.db".into()));
    let mut conn = db::open(&db_path)?;

    match args.first().map(String::as_str) {
        Some("scan") => {
            let Some(dir) = args.get(1) else { bail!("usage: echon-cli scan <folder>") };
            let root = std::fs::canonicalize(dir)?;
            let report = scanner::scan(&mut conn, &root, |n, p: &Path| {
                if n % 200 == 0 {
                    eprintln!("  {n} files... {}", p.display());
                }
            })?;
            println!("{report:#?}");
        }
        Some("stats") => println!("{:#?}", library::stats(&conn)?),
        Some("list") => {
            let n = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(50);
            print_rows(&library::list(&conn, n)?);
        }
        Some("search") => {
            print_rows(&library::search(&conn, &args[1..].join(" "), 50)?);
        }
        _ => println!("usage: echon-cli scan <folder> | stats | list [n] | search <words>"),
    }
    Ok(())
}
