//! The encrypted database connection: opening it, checking it, and the number
//! conversions every query shares.
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::{Refusal, Result, StorageError};

pub(crate) const DATABASE_FILE: &str = "timelens.sqlite3";

/// Before the next database access, latch corruption reported by any statement.
/// All storage entrypoints use this connection, including UI operations.
pub(crate) struct GuardedConnection {
    raw: Connection,
    quarantined: std::cell::Cell<bool>,
}

impl From<Connection> for GuardedConnection {
    fn from(raw: Connection) -> Self {
        Self {
            raw,
            quarantined: std::cell::Cell::new(false),
        }
    }
}

impl GuardedConnection {
    pub(crate) fn quarantine(&self) {
        if !self.quarantined.replace(true) {
            let _ = self.raw.execute_batch("PRAGMA query_only=ON;");
        }
    }
    pub(crate) fn is_quarantined(&self) -> bool {
        // SAFETY: `self.raw` owns an open connection, so its handle is valid for this read-only query.
        let code = unsafe { rusqlite::ffi::sqlite3_errcode(self.raw.handle()) };
        if matches!(
            code,
            rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB
        ) {
            self.quarantine();
        }
        self.quarantined.get()
    }
}

impl std::ops::Deref for GuardedConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.is_quarantined();
        &self.raw
    }
}

impl std::ops::DerefMut for GuardedConnection {
    fn deref_mut(&mut self) -> &mut Connection {
        self.is_quarantined();
        &mut self.raw
    }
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
    let key_hex = hex::encode(key);
    connection.execute_batch(&format!("PRAGMA key = \"x'{key_hex}'\";"))?;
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
    connection.execute_batch(&format!("PRAGMA rekey = \"x'{}'\";", hex::encode(key)))?;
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
