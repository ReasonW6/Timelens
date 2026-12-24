//! Portable archives never contain a DPAPI key, credential, runtime spool or log.
//! Plain SQLite exists only in memory. Replacement commits in one SQLite transaction;
//! newly encrypted blobs are installed first and unreferenced blobs are reconciled later.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, Write},
    path::Path,
};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;
use zip::{
    AesMode, CompressionMethod, ZipArchive, ZipWriter, result::ZipError, write::SimpleFileOptions,
};

use super::{
    Backup, Refusal, Result, Storage, StorageError,
    crypto::{encrypt_snapshot, random_snapshot_file_name, sha256},
    database::{
        DATABASE_FILE, Quarantine, cipher_version, full_check, open_encrypted, row_u64,
        schema_version, with_raw_key,
    },
    keys::{KEY_FILE, load_key, load_or_create_key, random_key},
    migrations::{LATEST_SCHEMA_VERSION, MIGRATIONS},
    snapshot_container::{self, FileKey},
    snapshots::snapshot_pixel_hash,
    staging::{RESTORE_STAGE_PREFIX, StageDir, write_new_file},
    unix_time_ms,
};

const FORMAT: u32 = 1;
const MAX_DB: u64 = 512 * 1024 * 1024;
const MAX_IMAGE: u64 = 4 * 1024 * 1024;
const MAX_TOTAL: u64 = 16 * 1024 * 1024 * 1024;
const MAX_FILES: usize = 100_000;

pub struct BackupOptions<'a> {
    pub include_snapshots: bool,
    pub password: Option<&'a str>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupInfo {
    pub format_version: u32,
    pub schema_version: i64,
    pub created_utc_ms: i64,
    pub includes_snapshots: bool,
    pub files: Vec<BackupEntry>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupEntry {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}
pub struct PreparedRestore {
    storage: Storage,
    _directory: StageDir,
    pub info: BackupInfo,
}
pub enum ExportFormat {
    Csv,
    Json,
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::Integrity(message.into())
}
fn json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| invalid(e.to_string()))
}
fn schema_objects(c: &Connection) -> Result<Vec<(String, String, Option<String>)>> {
    Ok(c.prepare(
        "SELECT type,name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name",
    )?
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
    .collect::<rusqlite::Result<_>>()?)
}
pub(crate) fn table_names(c: &Connection) -> Result<Vec<String>> {
    Ok(c.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?.query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?)
}
pub(crate) fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn validate_schema(c: &Connection, version: i64) -> Result<()> {
    if version > LATEST_SCHEMA_VERSION {
        return Err(StorageError::SchemaTooNew {
            found: version,
            supported: LATEST_SCHEMA_VERSION,
        });
    }
    if version < 1 {
        return Err(StorageError::Refused(Refusal::BackupSchemaVersionInvalid));
    }
    let expected = Connection::open_in_memory()?;
    for migration in MIGRATIONS.iter().filter(|m| m.version <= version) {
        expected.execute_batch(migration.sql)?;
    }
    // Reject virtual tables, views, triggers and unexpected schema SQL before reading
    // product rows. Imported SQL is never executed as migration or configuration.
    let normalize = |rows: Vec<(String, String, Option<String>)>| {
        rows.into_iter()
            .map(|(t, n, s)| {
                (
                    t,
                    n,
                    s.map(|s| s.split_whitespace().collect::<Vec<_>>().join(" ")),
                )
            })
            .collect::<Vec<_>>()
    };
    if normalize(schema_objects(c)?) != normalize(schema_objects(&expected)?) {
        return Err(StorageError::Refused(Refusal::BackupSchemaUnknown));
    }
    full_check(c)
}

pub(crate) fn sanitize(c: &Connection, schema: &str, has_snapshots: bool) -> Result<()> {
    let prefix = quoted(schema);
    c.execute_batch(&format!(
        "UPDATE {prefix}.storage_checks SET last_full_check_utc_ms=0;"
    ))?;
    c.execute_batch(&format!("DELETE FROM {prefix}.runtime_health;"))?;
    if !has_snapshots {
        c.execute_batch(&format!("UPDATE {prefix}.snapshot_slots SET blob_id=NULL,result='missing',missing_reason='backup_omitted' WHERE blob_id IS NOT NULL; DELETE FROM {prefix}.snapshot_blobs;"))?;
        c.execute_batch(&format!("DELETE FROM {prefix}.snapshot_slot_days;"))?;
    }
    Ok(())
}

impl Storage {
    pub fn data_directory(&self) -> &Path {
        &self.data_directory
    }
    pub fn is_quarantined(&self) -> bool {
        self.quarantine().is_some()
    }
    /// Why the dataset takes no more writes, if it does not.
    pub fn quarantine(&self) -> Option<Quarantine> {
        self.connection.quarantined()
    }
    pub(crate) fn ensure_writable(&self) -> Result<()> {
        match self.quarantine() {
            None => Ok(()),
            Some(Quarantine::Damaged) => Err(StorageError::Refused(Refusal::Quarantined)),
            Some(Quarantine::KeyUnconfirmed) => {
                Err(StorageError::Refused(Refusal::KeyChangeFailed))
            }
        }
    }

    /// All validation happens before this returns. Stage contents are encrypted with
    /// a new DPAPI-protected key; the plaintext archive database stays in RAM.
    pub fn prepare_restore(
        archive_path: &Path,
        password: Option<&str>,
        stage_parent: &Path,
    ) -> Result<PreparedRestore> {
        let file = File::open(archive_path)?;
        let mut archive = ZipArchive::new(file)?;
        if archive.len() > MAX_FILES {
            return Err(StorageError::Refused(Refusal::ArchiveTooManyFiles));
        }
        let mut names = BTreeSet::new();
        let mut total = 0_u64;
        for index in 0..archive.len() {
            let entry = archive.by_index_raw(index)?;
            let name = entry.name()?;
            let allowed = name == "manifest.json"
                || name == "database.sqlite3"
                || name
                    .strip_prefix("snapshots/")
                    .and_then(|s| s.strip_suffix(".webp"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
            if !allowed || entry.is_dir() || entry.is_symlink() || !names.insert(name.to_string()) {
                return Err(StorageError::Refused(Refusal::ArchiveUnexpectedPath));
            }
            let cap = if name == "database.sqlite3" {
                MAX_DB
            } else if name == "manifest.json" {
                32 * 1024 * 1024
            } else {
                MAX_IMAGE
            };
            total = total
                .checked_add(entry.size())
                .ok_or_else(|| StorageError::Refused(Refusal::ArchiveSizeOverflow))?;
            if entry.size() > cap || total > MAX_TOTAL {
                return Err(StorageError::Refused(Refusal::ArchiveTooLarge));
            }
        }
        let manifest = read_entry(&mut archive, "manifest.json", password, 32 * 1024 * 1024)
            .map_err(|error| match error {
                // The archive holds only two bytes to tell a wrong password by at once.
                // One that passes shows here, when what it decrypts fails its check.
                StorageError::Io(error) if error.kind() == ErrorKind::InvalidData => {
                    StorageError::Refused(Refusal::BackupManifestUnreadable)
                }
                error => error,
            })?;
        let info: BackupInfo = serde_json::from_slice(&manifest)
            .map_err(|_| StorageError::Refused(Refusal::BackupManifestUnreadable))?;
        if info.format_version != FORMAT {
            return Err(StorageError::Refused(Refusal::BackupFormatIncompatible));
        }
        if info.schema_version > LATEST_SCHEMA_VERSION {
            return Err(StorageError::SchemaTooNew {
                found: info.schema_version,
                supported: LATEST_SCHEMA_VERSION,
            });
        }
        let expected: BTreeSet<_> = info
            .files
            .iter()
            .map(|f| f.name.clone())
            .chain(std::iter::once("manifest.json".into()))
            .collect();
        if expected != names || info.files.len() + 1 != names.len() {
            return Err(StorageError::Refused(Refusal::BackupManifestMismatch));
        }
        let entries: BTreeMap<_, _> = info.files.iter().map(|e| (e.name.clone(), e)).collect();
        let db = verified_entry(&mut archive, "database.sqlite3", password, MAX_DB, &entries)?;
        let mut plain = Connection::open_in_memory()?;
        plain.deserialize_read_exact("main", db.as_slice(), db.len(), false)?;
        // SQLite has its own copy now, and this one can take up to MAX_DB.
        drop(db);
        plain.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
        if schema_version(&plain)? != info.schema_version {
            return Err(StorageError::Refused(Refusal::BackupSchemaMismatch));
        }
        validate_schema(&plain, info.schema_version)?;
        // Migrate only our known SQL in memory, then validate the complete result.
        for migration in MIGRATIONS
            .iter()
            .filter(|m| m.version > info.schema_version)
        {
            plain.execute_batch(migration.sql)?;
        }
        plain.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)?;
        sanitize(&plain, "main", info.includes_snapshots)?;
        plain.execute_batch(
            "DELETE FROM snapshot_container_records; DELETE FROM snapshot_containers;",
        )?;
        let directory = StageDir::new(stage_parent, RESTORE_STAGE_PREFIX)?;
        let key = load_or_create_key(&directory.path().join(KEY_FILE))?;
        let database = directory.path().join(DATABASE_FILE);
        plain.execute(
            "ATTACH DATABASE ? AS staged KEY ?",
            params![database.to_string_lossy(), *with_raw_key("", &key, "")],
        )?;
        let export = plain.query_row("SELECT sqlcipher_export('staged')", [], |_| Ok(()));
        if export.is_ok() {
            plain.pragma_update(Some("staged"), "user_version", LATEST_SCHEMA_VERSION)?;
        }
        plain.execute_batch("DETACH DATABASE staged")?;
        export?;
        let cipher_version = cipher_version(&plain)?;
        // The images are next, and the plain database is not needed for them.
        drop(plain);
        let storage = Storage {
            timeline_cache: Default::default(),
            snapshot_files_settled: Default::default(),
            retention_step: Default::default(),
            connection: open_encrypted(&database, &key, false)?.into(),
            data_directory: directory.path().into(),
            control_directory: directory.path().into(),
            key_file: directory.path().join(KEY_FILE).into(),
            database_path: database,
            cipher_version,
        };
        let blobs=storage.connection.prepare("SELECT blob_id,content_sha256,plaintext_bytes,pixel_width,pixel_height FROM snapshot_blobs")?.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Vec<u8>>(1)?,r.get::<_,i64>(2)?,r.get::<_,u32>(3)?,r.get::<_,u32>(4)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if entries.len() != blobs.len() + 1 {
            return Err(StorageError::Refused(Refusal::BackupImageCountMismatch));
        }
        fs::create_dir_all(directory.path().join("snapshots"))?;
        let image_key = random_key()?;
        for (id, hash, size, width, height) in blobs {
            if width > 16384 || height > 16384 || u64::from(width) * u64::from(height) > 33_554_432
            {
                return Err(StorageError::Refused(Refusal::SnapshotPixelsTooLarge));
            }
            let bytes = verified_entry(
                &mut archive,
                &format!("snapshots/{id}.webp"),
                password,
                MAX_IMAGE,
                &entries,
            )?;
            if bytes.len() as i64 != size
                || snapshot_pixel_hash(&bytes, width, height)?.as_slice() != hash
            {
                return Err(StorageError::Refused(Refusal::SnapshotPixelsCorrupt));
            }
            let hash: [u8; 32] = hash
                .try_into()
                .map_err(|_| StorageError::Refused(Refusal::ImageHashInvalid))?;
            let encrypted = encrypt_snapshot(&image_key, &bytes, &hash)?;
            let name = random_snapshot_file_name()?;
            write_new_file(&directory.path().join("snapshots").join(&name), &encrypted)?;
            storage.connection.execute(
                "UPDATE snapshot_blobs SET file_name=?,encrypted_bytes=? WHERE blob_id=?",
                params![name, encrypted.len() as i64, id],
            )?;
        }
        storage.adopt_snapshot_files(&image_key)?;
        storage.verify_snapshot_containers()?;
        full_check(&storage.connection)?;
        storage.maintenance().checkpoint()?;
        Ok(PreparedRestore {
            storage,
            _directory: directory,
            info,
        })
    }
}

fn csv_cell(mut value: String) -> String {
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        value.insert(0, '\'');
    }
    format!("\"{}\"", value.replace('"', "\"\""))
}
/// A database larger than a restore reads would make a backup that can never be
/// restored.
fn fits_a_backup(database_bytes: u64) -> Result<()> {
    if database_bytes > MAX_DB {
        return Err(StorageError::Refused(Refusal::BackupDatabaseTooLarge));
    }
    Ok(())
}

fn read_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    password: Option<&str>,
    cap: u64,
) -> Result<Zeroizing<Vec<u8>>> {
    let entry = archive
        .by_name_decrypt(name, password.unwrap_or("").as_bytes())
        .map_err(|error| match error {
            ZipError::InvalidPassword => StorageError::Refused(Refusal::BackupPasswordWrong),
            error => error.into(),
        })?;
    if entry.size() > cap {
        return Err(StorageError::Refused(Refusal::BackupFileTooLarge));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(entry.size() as usize));
    entry.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(StorageError::Refused(Refusal::BackupFileExpandsTooFar));
    }
    Ok(bytes)
}
fn verified_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    password: Option<&str>,
    cap: u64,
    entries: &BTreeMap<String, &BackupEntry>,
) -> Result<Zeroizing<Vec<u8>>> {
    let expected = entries
        .get(name)
        .ok_or_else(|| StorageError::Refused(Refusal::BackupFileMissing))?;
    let bytes = read_entry(archive, name, password, cap)?;
    if bytes.len() as u64 != expected.bytes || hex::encode(sha256(&bytes)?) != expected.sha256 {
        return Err(StorageError::Refused(Refusal::BackupFileCorrupt));
    }
    Ok(bytes)
}

impl Backup<'_> {
    pub fn export(&mut self, destination: &Path, options: BackupOptions<'_>) -> Result<BackupInfo> {
        if options
            .password
            .is_some_and(|p| p.is_empty() || p.len() > 1024)
        {
            return Err(StorageError::Refused(Refusal::BackupPasswordInvalid));
        }
        if destination.exists() {
            return Err(StorageError::Refused(Refusal::DestinationFileExists));
        }
        // A restore reads at most MAX_DB of database, so a larger one would make a
        // backup that can never be restored. Refuse before copying it into memory.
        fits_a_backup(self.storage.live_database_bytes()?)?;
        let parent = destination
            .parent()
            .ok_or_else(|| StorageError::Refused(Refusal::BackupPathInvalid))?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        let mut archive = ZipWriter::new(temp.as_file_mut());
        let mut info = BackupInfo {
            format_version: FORMAT,
            schema_version: LATEST_SCHEMA_VERSION,
            created_utc_ms: unix_time_ms(),
            includes_snapshots: options.include_snapshots,
            files: vec![],
        };
        let mut add = |name: &str, bytes: &[u8]| -> Result<()> {
            let mut entry =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            if let Some(password) = options.password {
                entry = entry.with_aes_encryption(AesMode::Aes256, password);
            }
            archive.start_file(name, entry)?;
            archive.write_all(bytes)?;
            info.files.push(BackupEntry {
                name: name.into(),
                bytes: bytes.len() as u64,
                sha256: hex::encode(sha256(bytes)?),
            });
            Ok(())
        };
        self.storage.connection.execute_batch(
            // Rows deleted from the copy below, image keys above all, must not stay in
            // its free pages, which go into the backup too.
            "ATTACH DATABASE ':memory:' AS portable KEY ''; PRAGMA portable.journal_mode=MEMORY;
             PRAGMA portable.secure_delete=ON;",
        )?;
        let build: Result<()> = (|| {
            self.storage
                .connection
                .query_row("SELECT sqlcipher_export('portable')", [], |_| Ok(()))?;
            self.storage.connection.pragma_update(
                Some("portable"),
                "user_version",
                LATEST_SCHEMA_VERSION,
            )?;
            sanitize(
                &self.storage.connection,
                "portable",
                options.include_snapshots,
            )?;
            // Container keys and offsets are local storage details. A portable
            // archive contains original WebP bytes and stable local-day metadata.
            self.storage.connection.execute_batch("DELETE FROM portable.snapshot_container_records; DELETE FROM portable.snapshot_containers;")?;
            if options.include_snapshots {
                let copies=self.storage.connection.prepare("SELECT s.blob_id,MIN(s.slot_id) FROM snapshot_slots s LEFT JOIN snapshot_slot_days d USING(slot_id) WHERE s.blob_id IS NOT NULL GROUP BY s.blob_id,d.local_day ORDER BY s.blob_id,d.local_day")?.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                // Each day keeps its own copy of a shared image; any authenticated
                // copy exports it.
                for copies in copies.chunk_by(|a, b| a.0 == b.0) {
                    let image = copies[1..].iter().fold(
                        self.storage.snapshots().load_image(copies[0].1),
                        |image, &(_, slot)| {
                            image.or_else(|_| self.storage.snapshots().load_image(slot))
                        },
                    )?;
                    let bytes = Zeroizing::new(image.webp);
                    add(&format!("snapshots/{}.webp", copies[0].0), &bytes)?;
                }
            }
            let data = self.storage.connection.serialize("portable")?;
            fits_a_backup(data.len() as u64)?;
            add("database.sqlite3", &data)?;
            Ok(())
        })();
        let detach = self
            .storage
            .connection
            .execute_batch("DETACH DATABASE portable");
        build?;
        detach?;
        let manifest = json(&info)?;
        let mut entry =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        if let Some(password) = options.password {
            entry = entry.with_aes_encryption(AesMode::Aes256, password);
        }
        archive.start_file("manifest.json", entry)?;
        archive.write_all(&manifest)?;
        archive.finish()?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(destination)
            .map_err(|e| StorageError::Io(e.error))?;
        Ok(info)
    }

    /// Caller must suspend the collector, and hold the shared storage
    /// lock. No original database copy is made or retained.
    pub fn replace(&self, prepared: PreparedRestore, confirm_replace: bool) -> Result<()> {
        self.storage
            .timeline_cache
            .borrow_mut()
            .clear(self.storage.connection.total_changes());
        self.storage.ensure_writable()?;
        let populated: bool = self.storage.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM collector_runs UNION ALL SELECT 1 FROM snapshot_slots)",
            [],
            |r| r.get(0),
        )?;
        if populated && !confirm_replace {
            return Err(StorageError::Refused(Refusal::ReplaceNeedsConfirmation));
        }
        prepared.storage.verify_snapshot_containers()?;
        let stage_key = load_key(&prepared.storage.key_path())?;
        fs::create_dir_all(self.storage.snapshot_directory())?;
        let containers = prepared
            .storage
            .connection
            .prepare("SELECT local_day,file_name,committed_bytes FROM snapshot_containers")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    row_u64(r, 2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut installed = Vec::new();
        let install: Result<()> = (|| {
            for (day, old_name, expected_bytes) in containers {
                let name = random_snapshot_file_name()?.replace(".tlsnap", ".tlsday");
                let path = self.storage.snapshot_directory().join(&name);
                let mut target = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                installed.push(path);
                let mut source = File::open(prepared.storage.snapshot_directory().join(old_name))?;
                let copied = std::io::copy(&mut source, &mut target)?;
                target.sync_all()?;
                if copied != expected_bytes {
                    return Err(StorageError::Refused(Refusal::RestoreCopyIncomplete));
                }
                prepared.storage.connection.execute(
                    "UPDATE snapshot_containers SET file_name=? WHERE local_day=?",
                    params![name, day],
                )?;
            }
            let ids = prepared.storage.connection.prepare("SELECT MIN(s.slot_id) FROM snapshot_slots s JOIN snapshot_slot_days d USING(slot_id) WHERE s.result='success' GROUP BY d.local_day,s.blob_id")?
                .query_map([], |r| r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                let blob = prepared.storage.connection.query_row(
                    "SELECT blob_id FROM snapshot_slots WHERE slot_id=?",
                    [id],
                    |r| r.get::<_, i64>(0),
                )?;
                snapshot_container::read_payload(
                    &prepared.storage.connection,
                    &self.storage.snapshot_directory(),
                    FileKey::Dataset(&prepared.storage.key_path()),
                    blob,
                    Some(id),
                )?;
            }
            Ok(())
        })();
        if let Err(error) = install {
            for path in installed {
                let _ = fs::remove_file(path);
            }
            return Err(error);
        }
        let _durable = snapshot_container::SnapshotWrite::new(&self.storage.connection)?;
        prepared.storage.maintenance().checkpoint()?;
        self.storage.connection.execute(
            "ATTACH DATABASE ? AS restore_source KEY ?",
            params![
                prepared.storage.database_path.to_string_lossy(),
                *with_raw_key("", &stage_key, "")
            ],
        )?;
        self.storage
            .connection
            .execute_batch("PRAGMA foreign_keys=OFF;")?;
        let replace: Result<()> = (|| {
            let tx = Transaction::new_unchecked(
                &self.storage.connection,
                TransactionBehavior::Exclusive,
            )?;
            let tables = table_names(&tx)?;
            // Cascades are off only while the exclusive, all-table replacement runs.
            // Validate every foreign key explicitly before commit, including cycles.
            for name in &tables {
                tx.execute(&format!("DELETE FROM main.{}", quoted(name)), [])?;
            }
            for name in &tables {
                tx.execute(
                    &format!(
                        "INSERT INTO main.{0} SELECT * FROM restore_source.{0}",
                        quoted(name)
                    ),
                    [],
                )?;
            }
            full_check(&tx)?;
            tx.commit()?;
            Ok(())
        })();
        let detach = self
            .storage
            .connection
            .execute_batch("PRAGMA foreign_keys=ON; DETACH DATABASE restore_source");
        if replace.is_err() {
            let _ = self.storage.reconcile_snapshot_files();
        }
        replace?;
        // The dataset is replaced. What is left only tidies up and the next start
        // does it too, so none of it may make the restore look undone.
        for (step, result) in [
            (
                "letting go of the backup",
                detach.map_err(StorageError::from),
            ),
            (
                "folding the log in",
                self.storage.maintenance().checkpoint(),
            ),
            (
                "removing the previous images",
                self.storage.reconcile_snapshot_files(),
            ),
        ] {
            if let Err(error) = result {
                eprintln!("after the restore, {step} failed: {error}");
            }
        }
        // Until this one is done the collector goes by the previous rules, which the
        // user has to know, but not as a restore that failed.
        self.storage.collection().sync_policy().map_err(|error| {
            eprintln!("after the restore, writing the collection policy failed: {error}");
            StorageError::Refused(Refusal::RestoredRulesPending)
        })
    }

    /// Exports the statistics of a range: each application's time and input,
    /// and what the range is missing.
    pub fn export_range(
        &self,
        range: (i64, i64),
        generated_utc_ms: i64,
        destination: &Path,
        format: ExportFormat,
    ) -> Result<()> {
        let timeline = self.storage.timeline().totals_between(range.0, range.1)?;
        let (covered_ms, gaps) = self.storage.timeline().coverage(range.0, range.1)?;
        let apps=timeline.applications.iter().map(|app|{
            serde_json::json!({"name":app.display_name,"opened_ms":app.opened_ms,"displayed_ms":app.displayed_ms,"focused_ms":app.focused_ms,"background_ms":app.background_ms,"windows":app.window_count,"keyboard":app.keyboard_count,"left_clicks":app.left_click_count,"middle_clicks":app.middle_click_count,"right_clicks":app.right_click_count})
        }).collect::<Vec<_>>();
        let value = serde_json::json!({"format_version":2,"started_utc_ms":range.0,"ended_utc_ms":range.1,"generated_utc_ms":generated_utc_ms,"covered_ms":covered_ms,"applications":apps,"gaps":gaps.iter().map(|g|serde_json::json!({"category":g.data_class,"reason":g.reason,"started_utc_ms":g.started_utc_ms,"ended_utc_ms":g.ended_utc_ms})).collect::<Vec<_>>()});
        let bytes = match format {
            ExportFormat::Json => json(&value)?,
            ExportFormat::Csv => {
                let keys = [
                    "name",
                    "opened_ms",
                    "displayed_ms",
                    "focused_ms",
                    "background_ms",
                    "windows",
                    "keyboard",
                    "left_clicks",
                    "middle_clicks",
                    "right_clicks",
                ];
                // A `range` record, then gaps and applications, so the CSV keeps
                // the same coverage as the JSON even when no application ran.
                let mut out =
                    String::from("\u{feff}record_type,started_utc_ms,ended_utc_ms,covered_ms,");
                out.push_str(&keys.join(","));
                out.push_str(",category,reason\r\n");
                let blank = ",".repeat(keys.len() - 1);
                out.push_str(&format!(
                    "range,{},{},{},{blank},,\r\n",
                    range.0, range.1, covered_ms
                ));
                for gap in &gaps {
                    out.push_str(&format!(
                        "gap,{},{},,{blank},{},{}\r\n",
                        gap.started_utc_ms,
                        gap.ended_utc_ms,
                        csv_cell(gap.data_class.clone()),
                        csv_cell(gap.reason.clone())
                    ));
                }
                for app in &apps {
                    out.push_str(&format!(
                        "application,{},{},{},",
                        range.0, range.1, covered_ms
                    ));
                    out.push_str(
                        &keys
                            .iter()
                            .map(|key| {
                                csv_cell(
                                    app[*key]
                                        .as_str()
                                        .map_or_else(|| app[*key].to_string(), str::to_owned),
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(","),
                    );
                    out.push_str(",,\r\n");
                }
                out.into_bytes()
            }
        };
        write_new_file(destination, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SnapshotDisplay, SnapshotStoreRequest, SnapshotTrigger,
        faults::{fail_at, failed},
        fixtures,
    };

    #[test]
    fn a_database_a_restore_could_not_read_is_not_exported() {
        assert!(fits_a_backup(MAX_DB).is_ok());
        assert!(matches!(
            fits_a_backup(MAX_DB + 1),
            Err(StorageError::Refused(Refusal::BackupDatabaseTooLarge))
        ));
    }
    #[test]
    fn portable_roundtrip_uses_new_key_and_filtered_exports() {
        let (_source, mut source) = fixtures::storage();
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("portable.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots: false,
                    password: None,
                },
            )
            .unwrap();
        let exported = folder.path().join("statistics.json");
        source
            .backup()
            .export_range((1000, 6000), 7000, &exported, ExportFormat::Json)
            .unwrap();
        let text = fs::read_to_string(exported).unwrap();
        assert!(!text.contains("identity"));
        assert!(!text.contains("private"));
        let csv = folder.path().join("statistics.csv");
        source
            .backup()
            .export_range((1000, 6000), 7000, &csv, ExportFormat::Csv)
            .unwrap();
        let text = fs::read_to_string(csv).unwrap();
        assert!(text.contains("covered_ms") && !text.contains("private"));
        let (_, gaps) = source.timeline().coverage(1000, 6000).unwrap();
        let apps = source.timeline().between(1000, 6000).unwrap().applications;
        let rows = text.lines().collect::<Vec<_>>();
        assert_eq!(rows.len(), 2 + gaps.len() + apps.len());
        assert!(rows[1].starts_with("range,1000,6000,"));
        assert_eq!(
            rows.iter().filter(|row| row.starts_with("gap,")).count(),
            gaps.len()
        );
        let mut zip = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let plain = read_entry(&mut zip, "database.sqlite3", None, MAX_DB).unwrap();
        assert_eq!(&plain[..16], b"SQLite format 3\0");
        let target = tempfile::tempdir().unwrap();
        let mut target = Storage::open(target.path()).unwrap();
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        target.backup().replace(prepared, false).unwrap();
        assert_eq!(
            target.timeline().between(1000, 6000).unwrap().applications,
            source.timeline().between(1000, 6000).unwrap().applications
        );
        assert_ne!(
            *load_key(&target.key_path()).unwrap(),
            *load_key(&source.key_path()).unwrap()
        );
        assert!(
            !fs::read(target.database_path())
                .unwrap()
                .windows(10)
                .any(|s| s == b"editor.exe")
        );
        let before = target.timeline().between(1000, 6000).unwrap().applications;
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        assert!(target.backup().replace(prepared, false).is_err());
        assert_eq!(
            before,
            target.timeline().between(1000, 6000).unwrap().applications
        );
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        target.backup().replace(prepared, true).unwrap();
        target.maintenance().verify_integrity().unwrap();
    }
    #[test]
    fn a_restore_whose_rules_cannot_be_written_yet_says_so_and_stays() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_source, mut source) = fixtures::storage();
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("portable.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots: false,
                    password: None,
                },
            )
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut target = Storage::open(directory.path()).unwrap();
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(directory.path().join(timelens_ipc::privacy::POLICY_FILE))
            .unwrap();
        assert!(matches!(
            target.backup().replace(prepared, false),
            Err(StorageError::Refused(Refusal::RestoredRulesPending))
        ));
        drop(held);
        assert_eq!(
            target.timeline().between(1000, 6000).unwrap().applications,
            source.timeline().between(1000, 6000).unwrap().applications
        );
    }
    #[test]
    fn a_restore_that_is_committed_is_not_called_undone_when_a_reader_holds_up_the_log() {
        let (_source, mut source) = fixtures::storage();
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("portable.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots: false,
                    password: None,
                },
            )
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut target = Storage::open(directory.path()).unwrap();
        target
            .connection
            .execute_batch("PRAGMA busy_timeout=0")
            .unwrap();
        let key = load_key(&target.key_path()).unwrap();
        let reader = open_encrypted(&target.database_path, &key, true).unwrap();
        reader
            .execute_batch("BEGIN; SELECT COUNT(*) FROM collector_runs;")
            .unwrap();
        // The next start would write it again, but the collector reads it before.
        let policy = directory.path().join(timelens_ipc::privacy::POLICY_FILE);
        fs::remove_file(&policy).unwrap();
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        target.backup().replace(prepared, false).unwrap();
        assert!(target.maintenance().checkpoint().is_err());
        assert!(policy.exists());
        assert_eq!(
            target.timeline().between(1000, 6000).unwrap().applications,
            source.timeline().between(1000, 6000).unwrap().applications
        );
    }
    #[test]
    fn password_and_tampering_fail_before_replacement() {
        let (_source, mut source) = fixtures::storage();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("locked.zip");
        source
            .backup()
            .export(
                &path,
                BackupOptions {
                    include_snapshots: true,
                    password: Some("independent-passphrase"),
                },
            )
            .unwrap();
        for wrong in [Some("wrong"), None] {
            assert!(matches!(
                Storage::prepare_restore(&path, wrong, folder.path()),
                Err(StorageError::Refused(
                    // One wrong password in 65536 passes the first, short check.
                    Refusal::BackupPasswordWrong | Refusal::BackupManifestUnreadable
                ))
            ));
        }
        assert!(
            Storage::prepare_restore(&path, Some("independent-passphrase"), folder.path()).is_ok()
        );
        let traversal = folder.path().join("traversal.zip");
        let mut zip = ZipWriter::new(File::create(&traversal).unwrap());
        zip.start_file("../escape", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"x").unwrap();
        zip.finish().unwrap();
        assert!(Storage::prepare_restore(&traversal, None, folder.path()).is_err());
        assert!(!folder.path().join("escape").exists());
        let c = Connection::open_in_memory().unwrap();
        for m in MIGRATIONS {
            c.execute_batch(m.sql).unwrap();
        }
        c.pragma_update(None, "user_version", LATEST_SCHEMA_VERSION)
            .unwrap();
        c.execute_batch("CREATE TRIGGER malicious AFTER INSERT ON applications BEGIN DELETE FROM system_intervals; END;").unwrap();
        assert!(validate_schema(&c, LATEST_SCHEMA_VERSION).is_err());
        assert_eq!(csv_cell("=RUN()".into()), "\"'=RUN()\"");
    }
    #[test]
    fn snapshot_pixels_are_portable_and_authenticated() {
        let (_source, mut source) = fixtures::storage();
        let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([40, 80, 120, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::WebP)
            .unwrap();
        let display = SnapshotDisplay {
            key: "synthetic-display".into(),
            x: 0,
            y: 0,
            width: 8,
            height: 8,
            orientation_degrees: 0,
        };
        let id = source
            .snapshots()
            .store(&SnapshotStoreRequest {
                slot_started_utc_ms: 1000,
                captured_at_utc_ms: 1000,
                display,
                trigger: SnapshotTrigger::Manual,
                webp: bytes.into_inner(),
                pixel_width: 8,
                pixel_height: 8,
            })
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("images.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots: true,
                    password: None,
                },
            )
            .unwrap();
        let target = tempfile::tempdir().unwrap();
        let mut target = Storage::open(target.path()).unwrap();
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        target.backup().replace(prepared, false).unwrap();
        assert_eq!(
            source.snapshots().load_image(id).unwrap().webp,
            target.snapshots().load_image(id).unwrap().webp
        );
    }

    #[test]
    fn a_restore_that_cannot_be_prepared_leaves_no_stage() {
        let (_source, mut source) = fixtures::storage();
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("portable.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots: false,
                    password: None,
                },
            )
            .unwrap();
        let stages = tempfile::tempdir().unwrap();
        fail_at("replace_file");
        assert!(Storage::prepare_restore(&archive, None, stages.path()).is_err());
        assert!(failed());
        assert_eq!(fs::read_dir(stages.path()).unwrap().count(), 0);

        let prepared = Storage::prepare_restore(&archive, None, stages.path()).unwrap();
        let names = fs::read_dir(stages.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(&names[..], [name] if name.starts_with(RESTORE_STAGE_PREFIX)));
        drop(prepared);
        assert_eq!(fs::read_dir(stages.path()).unwrap().count(), 0);
    }

    fn exported_database(source: &mut Storage, include_snapshots: bool) -> Zeroizing<Vec<u8>> {
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("portable.zip");
        source
            .backup()
            .export(
                &archive,
                BackupOptions {
                    include_snapshots,
                    password: None,
                },
            )
            .unwrap();
        let mut zip = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        read_entry(&mut zip, "database.sqlite3", None, MAX_DB).unwrap()
    }

    #[test]
    fn no_page_of_a_backup_still_holds_an_image_key() {
        let (_source, mut source) = fixtures::storage();
        for color in 1..40 {
            source
                .snapshots()
                .store(&snapshot_container::tests::request(
                    1_700_000_000_000 + i64::from(color) * 1000,
                    color,
                ))
                .unwrap();
        }
        let keys = source
            .connection
            .prepare("SELECT record_key FROM snapshot_container_records")
            .unwrap()
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(keys.len(), 39);
        for include_snapshots in [false, true] {
            let database = exported_database(&mut source, include_snapshots);
            assert!(fixtures::contains_bytes(&database, b"editor.exe"));
            for key in &keys {
                assert!(!fixtures::contains_bytes(&database, key));
            }
        }
    }

    /// A backup as the version that wrote schema 12 made it, with one image from
    /// before there were daily containers.
    fn backup_of_schema_12(archive: &Path, webp: &[u8]) {
        let mut plain = Connection::open_in_memory().unwrap();
        for migration in &MIGRATIONS[..12] {
            plain.execute_batch(migration.sql).unwrap();
        }
        plain.pragma_update(None, "user_version", 12).unwrap();
        let hash = snapshot_pixel_hash(webp, 16, 12).unwrap();
        plain
            .execute(
                "INSERT INTO snapshot_blobs VALUES(1,'0123456789abcdef0123456789abcdef.tlsnap',?1,?2,?2,16,12,1700000000000)",
                params![hash.as_slice(), webp.len() as i64],
            )
            .unwrap();
        plain
            .execute_batch(
                "INSERT INTO snapshot_slots (
                    slot_started_utc_ms,captured_at_utc_ms,display_key,display_x,display_y,display_width,display_height,
                    orientation_degrees,pixel_width,pixel_height,blob_id,trigger,capture_method,result,missing_reason,timeline_started_utc_ms,timeline_ended_utc_ms)
                 VALUES(1700000000000,1700000000010,'session',0,0,16,12,0,16,12,1,'manual','desktop_duplication','success',NULL,1700000000000,1700000000001);
                 INSERT INTO applications VALUES('path:c:\\old\\editor.exe',1,1000,6000);
                 UPDATE retention_policy SET retention_days=90;",
            )
            .unwrap();
        let database = plain.serialize("main").unwrap();
        let mut zip = ZipWriter::new(File::create(archive).unwrap());
        let mut files = Vec::new();
        for (name, bytes) in [
            ("snapshots/1.webp", webp),
            ("database.sqlite3", &database[..]),
        ] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(bytes).unwrap();
            files.push(BackupEntry {
                name: name.into(),
                bytes: bytes.len() as u64,
                sha256: hex::encode(sha256(bytes).unwrap()),
            });
        }
        let info = BackupInfo {
            format_version: 1,
            schema_version: 12,
            created_utc_ms: 1_700_000_100_000,
            includes_snapshots: true,
            files,
        };
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&json(&info).unwrap()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn a_backup_from_an_older_version_restores_with_its_images() {
        let folder = tempfile::tempdir().unwrap();
        let archive = folder.path().join("old.zip");
        let image = snapshot_container::tests::request(1_700_000_000_000, 10);
        backup_of_schema_12(&archive, &image.webp);
        let target = tempfile::tempdir().unwrap();
        let mut storage = Storage::open(target.path()).unwrap();
        let prepared = Storage::prepare_restore(&archive, None, folder.path()).unwrap();
        storage.backup().replace(prepared, false).unwrap();
        drop(storage);
        let storage = Storage::open(target.path()).unwrap();
        assert_eq!(storage.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        assert_eq!(storage.snapshots().load_image(1).unwrap().webp, image.webp);
        assert_eq!(
            storage.maintenance().retention_policy().unwrap().days,
            Some(90)
        );
        let application: String = storage
            .connection
            .query_row("SELECT identity FROM applications", [], |row| row.get(0))
            .unwrap();
        assert_eq!(application, "path:c:\\old\\editor.exe");
        storage.maintenance().verify_integrity().unwrap();
    }
}
