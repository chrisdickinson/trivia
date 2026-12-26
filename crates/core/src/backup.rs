use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::{Timestamp, civil::DateTime};
use rusqlite::{
    Connection, MAIN_DB, OptionalExtension, Transaction, TransactionBehavior, backup::NO_PROGRESS,
    params,
};

const KEEP: usize = 5;
const TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// Copies the database at `db_path` into `<db_path>.backups/` if the last
/// trivia to open it was not `version`, then records `version` in it. A
/// database with no tables is only recorded. On error the database is
/// unchanged.
pub(crate) fn backup_on_version_change(
    conn: &mut Connection,
    db_path: &Path,
    version: &str,
) -> Result<()> {
    if recorded_version(conn)?.as_deref() == Some(version) {
        return Ok(());
    }

    // The write lock keeps other processes from writing or migrating during
    // the copy. One that waited here finds `version` recorded and skips.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let previous = recorded_version(&tx)?;
    if previous.as_deref() == Some(version) {
        return Ok(());
    }
    let has_tables: bool =
        tx.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master)", [], |r| r.get(0))?;
    let backup = has_tables
        .then(|| write_backup(db_path, previous.as_deref()))
        .transpose()
        .with_context(|| format!("backing up {} before upgrading it", db_path.display()))?;

    // Until `version` is recorded, every open retries the backup. Dropping the
    // copy on failure and pruning only on success keeps retries from
    // displacing older backups.
    if let Err(e) = record_version(tx, version) {
        if let Some(path) = backup {
            let _ = fs::remove_file(path);
        }
        return Err(e.context(format!("recording trivia version in {}", db_path.display())));
    }
    if let Some(path) = backup {
        eprintln!("trivia: version changed to {version}; backed up database to {}", path.display());
        let dir = backup_dir(db_path);
        if let Err(e) = prune(&dir) {
            eprintln!("trivia: could not prune {}: {e}", dir.display());
        }
    }
    Ok(())
}

fn record_version(tx: Transaction<'_>, version: &str) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS store_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    tx.execute(
        "INSERT INTO store_meta (key, value) VALUES ('trivia_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![version],
    )?;
    tx.commit()?;
    Ok(())
}

fn recorded_version(conn: &Connection) -> Result<Option<String>> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'store_meta')",
        [],
        |r| r.get(0),
    )?;
    if !has_meta {
        return Ok(None);
    }
    Ok(conn
        .query_row("SELECT value FROM store_meta WHERE key = 'trivia_version'", [], |r| r.get(0))
        .optional()?)
}

fn backup_dir(db_path: &Path) -> PathBuf {
    let mut dir = db_path.as_os_str().to_owned();
    dir.push(".backups");
    dir.into()
}

/// Writes one backup and returns its path. The caller holds the write lock.
fn write_backup(db_path: &Path, previous: Option<&str>) -> Result<PathBuf> {
    let dir = backup_dir(db_path);
    fs::create_dir_all(&dir)?;

    let partial = dir.join("partial");
    for leftover in ["partial", "partial-journal", "partial-wal", "partial-shm"] {
        match fs::remove_file(dir.join(leftover)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    // The database can hold OAuth secrets, so the copy gets its permissions
    // before any content.
    fs::File::create_new(&partial)?;
    fs::set_permissions(&partial, fs::metadata(db_path)?.permissions())?;

    // SQLite cannot back up from a connection that holds the write lock.
    Connection::open(db_path)?.backup(MAIN_DB, &partial, NO_PROGRESS)?;

    let label = previous.map_or_else(|| "unversioned".to_owned(), |v| format!("v{v}"));
    let path = dir.join(format!("{}-{label}.db", Timestamp::now().strftime(TIME_FORMAT)));
    fs::rename(&partial, &path)?;
    Ok(path)
}

/// Deletes all but the `KEEP` newest backups. Other files are left alone.
fn prune(dir: &Path) -> Result<()> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_backup_name(name))
        .collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    for name in names.iter().skip(KEEP) {
        fs::remove_file(dir.join(name))?;
    }
    Ok(())
}

fn is_backup_name(name: &str) -> bool {
    name.strip_suffix(".db")
        .and_then(|stem| stem.split_once('-'))
        .is_some_and(|(time, label)| {
            DateTime::strptime(TIME_FORMAT, time).is_ok()
                && (label == "unversioned" || label.starts_with('v'))
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use tempfile::TempDir;

    use crate::MemoryStore;

    use super::*;

    #[track_caller]
    fn backups(db: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(backup_dir(db)) else { return Vec::new() };
        let mut paths: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
        paths.sort();
        paths
    }

    #[test]
    fn test_new_database_is_stamped_without_backup() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        MemoryStore::new(&db)?;
        assert_eq!(
            recorded_version(&Connection::open(&db)?)?.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert!(backups(&db).is_empty());
        Ok(())
    }

    #[test]
    fn test_unversioned_database_is_copied_before_migration() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        Connection::open(&db)?.execute_batch(
            "CREATE TABLE memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                mnemonic TEXT NOT NULL UNIQUE,
                content TEXT NOT NULL,
                tags TEXT DEFAULT '[]',
                created_at TEXT DEFAULT (datetime('now')),
                updated_at TEXT DEFAULT (datetime('now'))
            );
            INSERT INTO memories (mnemonic, content) VALUES ('old', 'row');",
        )?;
        let before = fs::read(&db)?;

        MemoryStore::new(&db)?;

        let copies = backups(&db);
        assert_eq!(copies.len(), 1);
        assert!(copies[0].to_str().unwrap().ends_with("-unversioned.db"));
        let copy = Connection::open(&copies[0])?;
        let columns: i64 =
            copy.query_row("SELECT COUNT(*) FROM pragma_table_info('memories')", [], |r| r.get(0))?;
        assert_eq!(columns, 6, "the copy predates the migration");
        assert_eq!(fs::metadata(&copies[0])?.len(), before.len() as u64);
        let content: String = copy.query_row("SELECT content FROM memories", [], |r| r.get(0))?;
        assert_eq!(content, "row");
        Ok(())
    }

    #[test]
    fn test_each_version_change_backs_up_once() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        let mut conn = Connection::open(&db)?;
        backup_on_version_change(&mut conn, &db, "99.0.0")?;
        backup_on_version_change(&mut conn, &db, "99.0.0")?;
        let copies = backups(&db);
        assert_eq!(copies.len(), 1);
        let suffix = format!("-v{}.db", env!("CARGO_PKG_VERSION"));
        assert!(copies[0].to_str().unwrap().ends_with(&suffix));

        backup_on_version_change(&mut conn, &db, "98.0.0")?;
        assert_eq!(backups(&db).len(), 2, "a downgrade is a change too");
        Ok(())
    }

    #[test]
    fn test_copy_includes_wal_of_database_open_elsewhere() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        let other = Connection::open(&db)?;
        other.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             INSERT INTO memories (mnemonic, title, content) VALUES ('m', 'm', 'only in the wal');",
        )?;
        assert!(fs::metadata(dir.path().join("trivia.db-wal"))?.len() > 0);

        backup_on_version_change(&mut Connection::open(&db)?, &db, "99.0.0")?;

        let copies = backups(&db);
        assert_eq!(copies.len(), 1, "no -wal or partial files remain: {copies:?}");
        let copy = Connection::open(&copies[0])?;
        let content: String = copy.query_row("SELECT content FROM memories", [], |r| r.get(0))?;
        assert_eq!(content, "only in the wal");
        let check: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        assert_eq!(check, "ok");
        Ok(())
    }

    #[test]
    fn test_concurrent_opens_make_one_backup() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        let barrier = Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let mut conn = Connection::open(&db).unwrap();
                    barrier.wait();
                    backup_on_version_change(&mut conn, &db, "99.0.0").unwrap();
                });
            }
        });
        assert_eq!(backups(&db).len(), 1);
        Ok(())
    }

    #[test]
    fn test_failed_backup_leaves_database_unmigrated() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        Connection::open(&db)?.execute_batch("CREATE TABLE memories (id INTEGER PRIMARY KEY);")?;
        let before = fs::read(&db)?;
        fs::write(backup_dir(&db), "a file where the directory should go")?;

        assert!(MemoryStore::new(&db).is_err());
        assert_eq!(fs::read(&db)?, before);
        Ok(())
    }

    #[test]
    fn test_retries_after_failed_migration_make_one_backup() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        Connection::open(&db)?.execute_batch("CREATE TABLE memories (id INTEGER PRIMARY KEY);")?;
        for _ in 0..KEEP + 1 {
            assert!(MemoryStore::new(&db).is_err());
        }
        assert_eq!(backups(&db).len(), 1);
        Ok(())
    }

    #[test]
    fn test_retries_after_failed_version_write_keep_older_backups() -> Result<()> {
        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        fs::create_dir(backup_dir(&db))?;
        for day in 1..=KEEP {
            fs::write(backup_dir(&db).join(format!("2026010{day}T000000Z-v0.{day}.0.db")), "")?;
        }
        let before = backups(&db);
        let mut conn = Connection::open(&db)?;
        conn.execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON store_meta
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )?;
        for _ in 0..KEEP + 1 {
            assert!(backup_on_version_change(&mut conn, &db, "99.0.0").is_err());
        }
        assert_eq!(backups(&db), before);
        Ok(())
    }

    #[test]
    fn test_prune_keeps_newest_and_other_files() -> Result<()> {
        let dir = TempDir::new()?;
        for day in 1..=7 {
            fs::write(dir.path().join(format!("2026010{day}T000000Z-v0.{day}.0.db")), "")?;
        }
        fs::write(dir.path().join("mine.db"), "")?;
        fs::write(dir.path().join("20250101-notes.db"), "")?;

        prune(dir.path())?;

        let mut names: Vec<_> = fs::read_dir(dir.path())?
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [
            "20250101-notes.db",
            "20260103T000000Z-v0.3.0.db",
            "20260104T000000Z-v0.4.0.db",
            "20260105T000000Z-v0.5.0.db",
            "20260106T000000Z-v0.6.0.db",
            "20260107T000000Z-v0.7.0.db",
            "mine.db",
        ]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_copy_keeps_file_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new()?;
        let db = dir.path().join("trivia.db");
        MemoryStore::new(&db)?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
        backup_on_version_change(&mut Connection::open(&db)?, &db, "99.0.0")?;
        assert_eq!(fs::metadata(&backups(&db)[0])?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }
}
