//! Startup housekeeping for the database (fork addition).
//!
//! Two things, both as SQLite's own documentation recommends and both without
//! a button:
//!
//! - `PRAGMA optimize` once per start. The app keeps its connections open all
//!   day, and SQLite's advice for such a program is to run it when the
//!   connection opens, so the query planner's statistics follow the mailbox
//!   as it grows. It usually costs milliseconds.
//! - `VACUUM`, but only when a lot of the file is empty. Deleted mail leaves
//!   free pages that new mail reuses, so ordinary use never needs it. Removing
//!   a big account — an imported PST archive, a POP3 mailbox — can leave
//!   gigabytes of free pages that new mail would take years to fill; only then
//!   is the file rebuilt, and only with room on the disk to do it.

use rusqlite::Connection;

/// Free space below this is not worth a rebuild, however large a share of a
/// small file it is.
pub const VACUUM_MIN_FREE_BYTES: u64 = 500 * 1024 * 1024;

/// What the housekeeping did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Statistics refreshed; the file had no free space worth reclaiming.
    Optimized,
    /// The file was rebuilt: its size before and after.
    Vacuumed { before: u64, after: u64 },
    /// Worth reclaiming, but the disk had too little room to rebuild the
    /// file; tried again on the next start.
    NoRoom { free: u64, needed: u64 },
}

/// The file's size and the part of it that is free pages, in bytes.
pub fn sizes(conn: &Connection) -> rusqlite::Result<(u64, u64)> {
    let pragma = |name: &str| -> rusqlite::Result<u64> {
        conn.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0))
            .map(|v| v.max(0) as u64)
    };
    let page = pragma("page_size")?;
    Ok((
        pragma("page_count")? * page,
        pragma("freelist_count")? * page,
    ))
}

/// Worth a rebuild: enough free space in absolute terms, and at least a
/// quarter of the file.
pub fn worth_vacuuming(total: u64, free: u64, min_free: u64) -> bool {
    free >= min_free && free.saturating_mul(4) >= total
}

/// Run the housekeeping. `disk_free` is the room left on the database's disk,
/// when known.
pub fn run(conn: &Connection, disk_free: Option<u64>) -> rusqlite::Result<Outcome> {
    run_with(conn, disk_free, VACUUM_MIN_FREE_BYTES)
}

pub fn run_with(
    conn: &Connection,
    disk_free: Option<u64>,
    min_free: u64,
) -> rusqlite::Result<Outcome> {
    // 0x10002: the variant for a connection that has just opened and will
    // stay open — it also looks at tables that have not been queried yet.
    conn.query_row("PRAGMA optimize=0x10002", [], |_| Ok(()))
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(()),
            other => Err(other),
        })?;

    let (before, free) = sizes(conn)?;
    if !worth_vacuuming(before, free, min_free) {
        return Ok(Outcome::Optimized);
    }
    // In WAL mode the rebuilt database is written through the journal and a
    // temporary copy: allow twice the live data, so a nearly full disk is
    // never what pays for it.
    let needed = (before - free).saturating_mul(2);
    if let Some(disk) = disk_free {
        if disk < needed {
            return Ok(Outcome::NoRoom { free: disk, needed });
        }
    }
    conn.execute_batch("VACUUM")?;
    // Until the journal is folded back, the main file keeps its old size.
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    let (after, _) = sizes(conn)?;
    Ok(Outcome::Vacuumed { before, after })
}

/// Room left on the disk that holds `dir`, in bytes.
#[cfg(windows)]
pub fn disk_free(dir: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call,
    // and `available` is a valid place for the one value asked for.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }
        .ok()
        .map(|_| available)
}

#[cfg(not(windows))]
pub fn disk_free(_dir: &std::path::Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn filled_then_emptied() -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("skim-vacuum-{}", uuid::Uuid::new_v4()));
        let db = Db::open(&dir.join("skim.db")).unwrap();
        db.with(|conn| {
            conn.execute_batch("CREATE TABLE junk (b BLOB)")?;
            let tx = conn.transaction()?;
            for _ in 0..2000 {
                tx.execute("INSERT INTO junk VALUES (zeroblob(4000))", [])?;
            }
            tx.commit()?;
            conn.execute("DELETE FROM junk", [])?;
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        })
        .unwrap();
        (db, dir)
    }

    #[test]
    fn a_mostly_empty_file_is_rebuilt_smaller() {
        let (db, dir) = filled_then_emptied();
        let outcome = db.with(|conn| run_with(conn, None, 1)).unwrap();
        match outcome {
            Outcome::Vacuumed { before, after } => {
                assert!(before > 6_000_000, "{before}");
                assert!(after * 4 < before, "{after} of {before}");
            }
            other => panic!("expected a rebuild, got {other:?}"),
        }
        let on_disk = std::fs::metadata(dir.join("skim.db")).unwrap().len();
        assert!(on_disk < 2_000_000, "{on_disk}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn little_free_space_or_a_full_disk_leaves_the_file_alone() {
        let (db, dir) = filled_then_emptied();
        // The real threshold: a few megabytes free is not worth it.
        assert_eq!(db.with(|conn| run(conn, None)).unwrap(), Outcome::Optimized);
        // Worth it, but no room on the disk.
        let outcome = db.with(|conn| run_with(conn, Some(0), 1)).unwrap();
        assert!(
            matches!(outcome, Outcome::NoRoom { free: 0, .. }),
            "{outcome:?}"
        );
        let (_, free) = db.with(|conn| sizes(conn)).unwrap();
        assert!(free > 6_000_000, "the file was rebuilt anyway");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_threshold_needs_both_size_and_share() {
        let mb = 1024 * 1024;
        assert!(worth_vacuuming(2000 * mb, 600 * mb, VACUUM_MIN_FREE_BYTES));
        assert!(!worth_vacuuming(4000 * mb, 600 * mb, VACUUM_MIN_FREE_BYTES));
        assert!(!worth_vacuuming(800 * mb, 400 * mb, VACUUM_MIN_FREE_BYTES));
    }
}
