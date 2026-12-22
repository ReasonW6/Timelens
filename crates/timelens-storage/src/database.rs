//! The encrypted database connection: opening it, checking it, and the number
//! conversions every query shares.
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

use super::{Refusal, Result, StorageError};

pub(crate) const DATABASE_FILE: &str = "timelens.sqlite3";

/// Why a dataset takes no more writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quarantine {
    /// What is stored is damaged: the way on is recovery.
    Damaged,
    /// Which key the file ended up with after a change of the key could not be
    /// confirmed. Nothing is damaged, and the next start finds out.
    KeyUnconfirmed,
}

/// Before the next database access, latch corruption reported by any statement.
/// All storage entrypoints use this connection, including UI operations.
pub(crate) struct GuardedConnection {
    raw: Connection,
    quarantined: std::cell::Cell<Option<Quarantine>>,
}

impl From<Connection> for GuardedConnection {
    fn from(raw: Connection) -> Self {
        Self {
            raw,
            quarantined: Default::default(),
        }
    }
}

impl GuardedConnection {
    /// Stop writing. The first reason stays: under a key that was not confirmed,
    /// sound pages read as damaged ones.
    pub(crate) fn quarantine(&self, reason: Quarantine) {
        if self.quarantined.get().is_none() {
            self.quarantined.set(Some(reason));
            let _ = self.raw.execute_batch("PRAGMA query_only=ON;");
        }
    }
    pub(crate) fn quarantined(&self) -> Option<Quarantine> {
        // SAFETY: `self.raw` owns an open connection, so its handle is valid for this read-only query.
        let code = unsafe { rusqlite::ffi::sqlite3_errcode(self.raw.handle()) };
        if means_damage(code) {
            self.quarantine(Quarantine::Damaged);
        }
        self.quarantined.get()
    }
}

impl std::ops::Deref for GuardedConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.quarantined();
        &self.raw
    }
}

impl std::ops::DerefMut for GuardedConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        self.quarantined();
        &mut self.raw
    }
}

/// Whether SQLite's error code says the file is damaged. Connections report
/// extended codes, such as `SQLITE_CORRUPT_INDEX`, whose low byte is the kind.
fn means_damage(code: std::ffi::c_int) -> bool {
    matches!(
        code & 0xff,
        rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB
    )
}

/// `before`, then `key` as SQLCipher's raw-key literal, then `after`. Built in
/// one allocation of the full length, so wiping it leaves no copy behind.
pub(crate) fn with_raw_key(before: &str, key: &[u8], after: &str) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::with_capacity(
        before.len() + key.len() * 2 + 3 + after.len(),
    ));
    text.push_str(before);
    text.push_str("x'");
    for byte in key {
        for digit in [byte >> 4, byte & 0xf] {
            text.push(char::from(b"0123456789abcdef"[usize::from(digit)]));
        }
    }
    text.push('\'');
    text.push_str(after);
    text
}

pub(crate) fn open_encrypted(path: &Path, key: &[u8], read_only: bool) -> Result<Connection> {
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let connection = Connection::open_with_flags(path, flags)?;
    connection.execute_batch(&with_raw_key("PRAGMA key = \"", key, "\";"))?;
    if cipher_version(&connection)?.is_empty() {
        return Err(StorageError::CipherUnavailable);
    }
    connection.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA busy_timeout = 5000;",
    )?;
    if !read_only {
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
    }
    Ok(connection)
}

pub(crate) fn cipher_version(connection: &Connection) -> Result<String> {
    connection
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .map_err(Into::into)
}

pub(crate) fn schema_version(connection: &Connection) -> Result<i64> {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(Into::into)
}

pub(crate) fn check_integrity(connection: &Connection) -> Result<()> {
    let result: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if result == "ok" {
        if connection
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some()
        {
            return Err(StorageError::Integrity("foreign key violation".into()));
        }
        Ok(())
    } else {
        Err(StorageError::Integrity(result))
    }
}

pub(crate) fn rekey(connection: &Connection, key: &[u8]) -> Result<()> {
    connection.execute_batch(&with_raw_key("PRAGMA rekey = \"", key, "\";"))?;
    Ok(())
}

/// Whether the database at `path` decrypts with `key`, by its first page. A wrong
/// key and a damaged first page look alike; any other failure, such as another
/// program holding the file, is an error.
pub(crate) fn opens_with(path: &Path, key: &[u8]) -> Result<bool> {
    match schema_version(&open_encrypted(path, key, true)?) {
        Ok(_) => Ok(true),
        Err(StorageError::Sqlite(error))
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Fold the whole WAL back into the database and empty it. SQLite reports a
/// checkpoint that another reader kept from finishing in the row it returns,
/// not as an error, so whoever copies the database file or relies on the log
/// being gone would never know.
pub(crate) fn checkpoint(connection: &Connection) -> Result<()> {
    let (busy, remaining): (i64, i64) =
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if busy != 0 || remaining > 0 {
        return Err(StorageError::Refused(Refusal::DatabaseInUse));
    }
    Ok(())
}

pub(crate) fn wal_path(database_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", database_path.display()))
}

pub(crate) fn shm_path(database_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}-shm", database_path.display()))
}

pub(crate) fn database_files_bytes(database_path: &Path) -> u64 {
    [
        database_path.to_owned(),
        wal_path(database_path),
        shm_path(database_path),
    ]
    .iter()
    .filter_map(|path| path.metadata().ok().map(|metadata| metadata.len()))
    .sum()
}

pub(crate) fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value = row.get::<_, i64>(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

pub(crate) fn to_sql_u64(value: u64, label: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| StorageError::Integrity(format!("{label} exceeds SQLite range")))
}

pub(crate) fn nonnegative_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

pub(crate) fn full_check(c: &Connection) -> Result<()> {
    let errors = c
        .prepare("PRAGMA integrity_check")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if errors != ["ok"] {
        return Err(StorageError::Refused(Refusal::DatabaseIntegrityFailed));
    }
    if c.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StorageError::Refused(Refusal::DatabaseReferencesFailed));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fixtures, keys::load_key};

    #[test]
    fn every_kind_of_corruption_counts_as_damage_and_nothing_else_does() {
        for code in [
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_CORRUPT_INDEX,
            rusqlite::ffi::SQLITE_CORRUPT_SEQUENCE,
            rusqlite::ffi::SQLITE_CORRUPT_VTAB,
            rusqlite::ffi::SQLITE_NOTADB,
        ] {
            assert!(means_damage(code), "{code}");
        }
        for code in [
            rusqlite::ffi::SQLITE_OK,
            rusqlite::ffi::SQLITE_DONE,
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_IOERR_READ,
            rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY,
        ] {
            assert!(!means_damage(code), "{code}");
        }
    }

    #[test]
    fn the_key_literal_fills_its_one_allocation() {
        let key = [0x00, 0x1f, 0xa0, 0xff];
        let text = with_raw_key("PRAGMA key = \"", &key, "\";");
        assert_eq!(*text, "PRAGMA key = \"x'001fa0ff'\";");
        assert_eq!(text.capacity(), text.len());
    }

    #[test]
    fn a_checkpoint_a_reader_holds_up_is_reported() {
        let (_directory, storage) = fixtures::storage();
        storage
            .connection
            .execute_batch("PRAGMA busy_timeout=0")
            .unwrap();
        let key = load_key(&storage.key_path()).unwrap();
        let reader = open_encrypted(&storage.database_path, &key, true).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM collector_runs;")
            .unwrap();
        storage.record_component_health("core", 1, None).unwrap();
        assert!(matches!(
            checkpoint(&storage.connection),
            Err(StorageError::Refused(Refusal::DatabaseInUse))
        ));
        drop(reader);
        checkpoint(&storage.connection).unwrap();
        assert_eq!(
            wal_path(&storage.database_path)
                .metadata()
                .map_or(0, |log| log.len()),
            0
        );
    }
}
