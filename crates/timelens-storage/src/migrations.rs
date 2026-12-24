//! The database schema: its versioned migrations, and upgrading a dataset under
//! an encrypted backup that puts it back when the upgrade fails or is cut short.
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};

use super::{
    Result, StorageError,
    database::{check_integrity, checkpoint, open_encrypted, schema_version, shm_path, wal_path},
    staging::{copy_atomically, partial_path, remove_file_if_present},
};

pub(crate) const BACKUP_FILE: &str = "timelens.sqlite3.migration-backup";

/// The version the last migration leaves, so adding one raises it by itself.
pub(crate) const LATEST_SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].version;

// Versions count up from 1 without a gap. A restore marks the database it
// migrated as the latest version, so a wrong number would never be noticed later.
const _: () = {
    let mut index = 0;
    while index < MIGRATIONS.len() {
        assert!(
            MIGRATIONS[index].version == index as i64 + 1,
            "migration versions must count up from 1"
        );
        index += 1;
    }
};

#[derive(Clone, Copy)]
pub(crate) struct Migration {
    pub(crate) version: i64,
    pub(crate) sql: &'static str,
}

pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: "
        CREATE TABLE runtime_health (
            component TEXT PRIMARY KEY
                CHECK (component IN ('core', 'collector')),
            last_healthy_utc_ms INTEGER NOT NULL,
            protocol_version INTEGER NOT NULL,
            peer_process_id INTEGER
        ) STRICT;
    ",
    },
    Migration {
        version: 2,
        sql: "
        CREATE TABLE collector_runs (
            run_id BLOB PRIMARY KEY CHECK (length(run_id) = 16),
            first_observed_utc_ms INTEGER NOT NULL,
            last_observed_utc_ms INTEGER NOT NULL,
            last_monotonic_ms INTEGER NOT NULL CHECK (last_monotonic_ms >= 0),
            last_sequence INTEGER NOT NULL CHECK (last_sequence >= 0)
        ) STRICT;

        CREATE TABLE collector_batches (
            run_id BLOB NOT NULL REFERENCES collector_runs(run_id),
            first_sequence INTEGER NOT NULL CHECK (first_sequence > 0),
            last_sequence INTEGER NOT NULL CHECK (last_sequence >= first_sequence),
            event_count INTEGER NOT NULL CHECK (event_count > 0),
            persisted_utc_ms INTEGER NOT NULL,
            PRIMARY KEY (run_id, first_sequence)
        ) STRICT;

        CREATE TABLE applications (
            identity TEXT PRIMARY KEY,
            identity_source INTEGER NOT NULL CHECK (identity_source BETWEEN 1 AND 4),
            first_observed_utc_ms INTEGER NOT NULL,
            last_observed_utc_ms INTEGER NOT NULL
        ) STRICT;

        CREATE TABLE application_metadata_revisions (
            revision_id INTEGER PRIMARY KEY,
            application_identity TEXT NOT NULL REFERENCES applications(identity),
            effective_utc_ms INTEGER NOT NULL,
            run_id BLOB NOT NULL REFERENCES collector_runs(run_id),
            sequence INTEGER NOT NULL,
            executable_path TEXT,
            app_user_model_id TEXT,
            package_identity TEXT,
            UNIQUE (run_id, sequence, application_identity)
        ) STRICT;

        CREATE TABLE window_instances (
            instance_id INTEGER PRIMARY KEY,
            run_id BLOB NOT NULL REFERENCES collector_runs(run_id),
            sensor_window_id INTEGER NOT NULL CHECK (sensor_window_id > 0),
            process_id INTEGER NOT NULL CHECK (process_id > 0),
            process_started_at_100ns INTEGER NOT NULL CHECK (process_started_at_100ns > 0),
            application_identity TEXT NOT NULL REFERENCES applications(identity),
            opened_utc_ms INTEGER NOT NULL,
            opened_monotonic_ms INTEGER NOT NULL CHECK (opened_monotonic_ms >= 0),
            open_sequence INTEGER NOT NULL,
            closed_utc_ms INTEGER,
            closed_monotonic_ms INTEGER,
            close_sequence INTEGER,
            UNIQUE (run_id, open_sequence)
        ) STRICT;

        CREATE UNIQUE INDEX one_open_instance_per_sensor_window
            ON window_instances(run_id, sensor_window_id)
            WHERE closed_utc_ms IS NULL;

        CREATE TABLE window_state_intervals (
            state_id INTEGER PRIMARY KEY,
            window_instance_id INTEGER NOT NULL REFERENCES window_instances(instance_id),
            started_utc_ms INTEGER NOT NULL,
            started_monotonic_ms INTEGER NOT NULL CHECK (started_monotonic_ms >= 0),
            start_run_id BLOB NOT NULL REFERENCES collector_runs(run_id),
            start_sequence INTEGER NOT NULL,
            ended_utc_ms INTEGER,
            ended_monotonic_ms INTEGER,
            displayed INTEGER NOT NULL CHECK (displayed IN (0, 1)),
            focused INTEGER NOT NULL CHECK (focused IN (0, 1)),
            on_current_virtual_desktop INTEGER
                CHECK (on_current_virtual_desktop IS NULL OR on_current_virtual_desktop IN (0, 1)),
            virtual_desktop_id TEXT,
            UNIQUE (start_run_id, start_sequence)
        ) STRICT;

        CREATE TABLE data_availability (
            availability_id INTEGER PRIMARY KEY,
            data_class TEXT NOT NULL CHECK (data_class = 'activity'),
            status TEXT NOT NULL CHECK (status = 'monitoring_gap'),
            started_utc_ms INTEGER NOT NULL,
            ended_utc_ms INTEGER NOT NULL,
            reason TEXT NOT NULL CHECK (reason = 'collector_restart')
        ) STRICT;
    ",
    },
    Migration {
        version: 3,
        sql: "
        ALTER TABLE collector_batches ADD COLUMN batch_checksum INTEGER NOT NULL
            DEFAULT 0 CHECK (batch_checksum BETWEEN 0 AND 4294967295);
    ",
    },
    Migration {
        version: 4,
        sql: "
        ALTER TABLE data_availability RENAME TO data_availability_v3;

        CREATE TABLE data_availability (
            availability_id INTEGER PRIMARY KEY,
            data_class TEXT NOT NULL CHECK (data_class IN ('activity', 'input')),
            status TEXT NOT NULL CHECK (status IN ('monitoring_gap', 'cleaned')),
            started_utc_ms INTEGER NOT NULL,
            ended_utc_ms INTEGER NOT NULL,
            reason TEXT NOT NULL CHECK (reason IN (
                'collector_restart', 'buffer_overflow', 'input_overflow',
                'retention_time', 'retention_space'
            )),
            item_count INTEGER,
            released_bytes INTEGER
        ) STRICT;

        INSERT INTO data_availability (
            availability_id, data_class, status, started_utc_ms,
            ended_utc_ms, reason
        )
        SELECT availability_id, data_class, status, started_utc_ms,
               ended_utc_ms, reason
        FROM data_availability_v3;

        DROP TABLE data_availability_v3;
    ",
    },
    Migration {
        version: 5,
        sql: "
        CREATE TABLE input_minute_buckets (
            bucket_id INTEGER PRIMARY KEY,
            minute_started_utc_ms INTEGER NOT NULL,
            timezone_offset_minutes INTEGER NOT NULL
                CHECK (timezone_offset_minutes BETWEEN -1440 AND 1440),
            local_date TEXT NOT NULL CHECK (length(local_date) = 10),
            focused_application_identity TEXT REFERENCES applications(identity),
            keyboard_count INTEGER NOT NULL CHECK (keyboard_count >= 0),
            left_click_count INTEGER NOT NULL CHECK (left_click_count >= 0),
            middle_click_count INTEGER NOT NULL CHECK (middle_click_count >= 0),
            right_click_count INTEGER NOT NULL CHECK (right_click_count >= 0)
        ) STRICT;

        CREATE INDEX input_minute_time_app
            ON input_minute_buckets(minute_started_utc_ms, focused_application_identity);

        CREATE TABLE daily_physical_key_frequency (
            local_date TEXT NOT NULL CHECK (length(local_date) = 10),
            timezone_offset_minutes INTEGER NOT NULL
                CHECK (timezone_offset_minutes BETWEEN -1440 AND 1440),
            scan_code INTEGER NOT NULL CHECK (scan_code BETWEEN 0 AND 511),
            keyboard_layout INTEGER NOT NULL CHECK (keyboard_layout >= 0),
            key_count INTEGER NOT NULL CHECK (key_count > 0),
            PRIMARY KEY (
                local_date, timezone_offset_minutes, scan_code, keyboard_layout
            )
        ) STRICT;

        CREATE TABLE anonymous_daily_input_ledger (
            local_date TEXT NOT NULL CHECK (length(local_date) = 10),
            timezone_offset_minutes INTEGER NOT NULL
                CHECK (timezone_offset_minutes BETWEEN -1440 AND 1440),
            keyboard_count INTEGER NOT NULL CHECK (keyboard_count >= 0),
            left_click_count INTEGER NOT NULL CHECK (left_click_count >= 0),
            middle_click_count INTEGER NOT NULL CHECK (middle_click_count >= 0),
            right_click_count INTEGER NOT NULL CHECK (right_click_count >= 0),
            PRIMARY KEY (local_date, timezone_offset_minutes)
        ) STRICT;
    ",
    },
    Migration {
        version: 6,
        sql: "
        CREATE TABLE tray_background_intervals (
            interval_id INTEGER PRIMARY KEY,
            application_identity TEXT NOT NULL REFERENCES applications(identity),
            process_id INTEGER NOT NULL CHECK (process_id > 0),
            process_started_at_100ns INTEGER NOT NULL
                CHECK (process_started_at_100ns > 0),
            started_utc_ms INTEGER NOT NULL,
            started_monotonic_ms INTEGER NOT NULL CHECK (started_monotonic_ms >= 0),
            start_run_id BLOB NOT NULL REFERENCES collector_runs(run_id),
            start_sequence INTEGER NOT NULL,
            ended_utc_ms INTEGER,
            ended_monotonic_ms INTEGER,
            end_run_id BLOB REFERENCES collector_runs(run_id),
            end_sequence INTEGER,
            UNIQUE (start_run_id, start_sequence)
        ) STRICT;

        CREATE UNIQUE INDEX one_open_tray_interval_per_application_process
            ON tray_background_intervals(
                application_identity, process_id, process_started_at_100ns
            ) WHERE ended_utc_ms IS NULL;
    ",
    },
    Migration {
        version: 7,
        sql: "
        CREATE TABLE retention_policy (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            retention_days INTEGER CHECK (
                retention_days IS NULL OR retention_days BETWEEN 1 AND 36500
            ),
            max_detail_bytes INTEGER NOT NULL CHECK (max_detail_bytes >= 1048576)
        ) STRICT;

        INSERT INTO retention_policy (
            singleton_id, retention_days, max_detail_bytes
        ) VALUES (1, 30, 104857600);
    ",
    },
    Migration {
        version: 8,
        sql: "
        CREATE UNIQUE INDEX one_open_state_per_window_instance
            ON window_state_intervals(window_instance_id)
            WHERE ended_utc_ms IS NULL;

        CREATE INDEX window_instances_timeline
            ON window_instances(opened_utc_ms, closed_utc_ms, application_identity);

        CREATE INDEX window_states_timeline
            ON window_state_intervals(
                started_utc_ms, ended_utc_ms, window_instance_id
            );

        CREATE INDEX tray_intervals_timeline
            ON tray_background_intervals(
                started_utc_ms, ended_utc_ms, application_identity
            );

        CREATE INDEX application_metadata_latest
            ON application_metadata_revisions(application_identity, revision_id DESC);
    ",
    },
    Migration {
        version: 9,
        sql: "
        CREATE TABLE snapshot_policy (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            interval_minutes INTEGER NOT NULL CHECK (
                interval_minutes IN (1, 3, 5, 10, 15, 30, 60)
            ),
            capture_all_displays INTEGER NOT NULL
                CHECK (capture_all_displays IN (0, 1)),
            cycle_started_utc_ms INTEGER NOT NULL,
            retention_days INTEGER CHECK (
                retention_days IS NULL OR retention_days BETWEEN 1 AND 36500
            ),
            max_snapshot_bytes INTEGER NOT NULL
                CHECK (max_snapshot_bytes >= 1048576)
        ) STRICT;

        INSERT INTO snapshot_policy (
            singleton_id, enabled, interval_minutes, capture_all_displays,
            cycle_started_utc_ms, retention_days, max_snapshot_bytes
        ) VALUES (1, 1, 5, 0, 0, 7, 1073741824);

        CREATE TABLE snapshot_exclusions (
            application_identity TEXT PRIMARY KEY,
            added_utc_ms INTEGER NOT NULL
        ) STRICT;

        CREATE TABLE snapshot_blobs (
            blob_id INTEGER PRIMARY KEY,
            file_name TEXT NOT NULL UNIQUE,
            content_sha256 BLOB NOT NULL UNIQUE CHECK (length(content_sha256) = 32),
            plaintext_bytes INTEGER NOT NULL CHECK (plaintext_bytes > 0),
            encrypted_bytes INTEGER NOT NULL CHECK (encrypted_bytes > 0),
            pixel_width INTEGER NOT NULL CHECK (pixel_width > 0),
            pixel_height INTEGER NOT NULL CHECK (pixel_height > 0),
            created_utc_ms INTEGER NOT NULL
        ) STRICT;

        CREATE TABLE snapshot_slots (
            slot_id INTEGER PRIMARY KEY,
            slot_started_utc_ms INTEGER NOT NULL,
            captured_at_utc_ms INTEGER,
            display_key TEXT NOT NULL,
            display_x INTEGER NOT NULL,
            display_y INTEGER NOT NULL,
            display_width INTEGER NOT NULL CHECK (display_width >= 0),
            display_height INTEGER NOT NULL CHECK (display_height >= 0),
            orientation_degrees INTEGER NOT NULL
                CHECK (orientation_degrees IN (0, 90, 180, 270)),
            pixel_width INTEGER NOT NULL CHECK (pixel_width >= 0),
            pixel_height INTEGER NOT NULL CHECK (pixel_height >= 0),
            blob_id INTEGER REFERENCES snapshot_blobs(blob_id),
            trigger TEXT NOT NULL CHECK (trigger IN ('scheduled', 'manual')),
            capture_method TEXT NOT NULL CHECK (
                capture_method IN ('desktop_duplication', 'none')
            ),
            result TEXT NOT NULL CHECK (result IN ('success', 'missing', 'cleaned')),
            missing_reason TEXT CHECK (missing_reason IN (
                'desktop_idle', 'global_pause', 'locked', 'sleep',
                'secure_desktop', 'session_disconnected', 'remote_session',
                'privacy_exclusion', 'capture_failed', 'low_disk',
                'retention_cleaned', 'user_deleted'
            )),
            timeline_started_utc_ms INTEGER NOT NULL,
            timeline_ended_utc_ms INTEGER NOT NULL,
            CHECK (timeline_ended_utc_ms >= timeline_started_utc_ms),
            CHECK (
                (result = 'success' AND blob_id IS NOT NULL
                    AND captured_at_utc_ms IS NOT NULL
                    AND pixel_width > 0 AND pixel_height > 0
                    AND missing_reason IS NULL)
                OR
                (result IN ('missing', 'cleaned') AND blob_id IS NULL
                    AND missing_reason IS NOT NULL)
            ),
            UNIQUE (slot_started_utc_ms, display_key, trigger)
        ) STRICT;

        CREATE INDEX snapshot_slots_range
            ON snapshot_slots(slot_started_utc_ms, result);
        CREATE INDEX snapshot_slots_blob
            ON snapshot_slots(blob_id) WHERE blob_id IS NOT NULL;

        CREATE TABLE local_reports (
            report_id INTEGER PRIMARY KEY,
            range_started_utc_ms INTEGER NOT NULL,
            range_ended_utc_ms INTEGER NOT NULL,
            generated_utc_ms INTEGER NOT NULL,
            rules_version INTEGER NOT NULL CHECK (rules_version > 0),
            covered_ms INTEGER NOT NULL CHECK (covered_ms >= 0),
            gap_count INTEGER NOT NULL CHECK (gap_count >= 0),
            application_count INTEGER NOT NULL CHECK (application_count >= 0),
            keyboard_count INTEGER NOT NULL CHECK (keyboard_count >= 0),
            left_click_count INTEGER NOT NULL CHECK (left_click_count >= 0),
            middle_click_count INTEGER NOT NULL CHECK (middle_click_count >= 0),
            right_click_count INTEGER NOT NULL CHECK (right_click_count >= 0),
            snapshot_success_count INTEGER NOT NULL CHECK (snapshot_success_count >= 0),
            snapshot_missing_count INTEGER NOT NULL CHECK (snapshot_missing_count >= 0),
            CHECK (range_ended_utc_ms > range_started_utc_ms)
        ) STRICT;

        CREATE INDEX local_reports_generated
            ON local_reports(generated_utc_ms);

        CREATE TABLE local_report_applications (
            report_id INTEGER NOT NULL REFERENCES local_reports(report_id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            application_identity TEXT NOT NULL,
            display_name TEXT NOT NULL,
            opened_ms INTEGER NOT NULL CHECK (opened_ms >= 0),
            displayed_ms INTEGER NOT NULL CHECK (displayed_ms >= 0),
            focused_ms INTEGER NOT NULL CHECK (focused_ms >= 0),
            background_ms INTEGER NOT NULL CHECK (background_ms >= 0),
            window_count INTEGER NOT NULL CHECK (window_count >= 0),
            keyboard_count INTEGER NOT NULL CHECK (keyboard_count >= 0),
            left_click_count INTEGER NOT NULL CHECK (left_click_count >= 0),
            middle_click_count INTEGER NOT NULL CHECK (middle_click_count >= 0),
            right_click_count INTEGER NOT NULL CHECK (right_click_count >= 0),
            PRIMARY KEY (report_id, ordinal)
        ) STRICT;

        CREATE TABLE local_report_gaps (
            report_id INTEGER NOT NULL REFERENCES local_reports(report_id) ON DELETE CASCADE,
            ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
            data_class TEXT NOT NULL,
            started_utc_ms INTEGER NOT NULL,
            ended_utc_ms INTEGER NOT NULL,
            reason TEXT NOT NULL,
            PRIMARY KEY (report_id, ordinal)
        ) STRICT;

        CREATE TABLE local_report_snapshot_reasons (
            report_id INTEGER NOT NULL REFERENCES local_reports(report_id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            slot_count INTEGER NOT NULL CHECK (slot_count > 0),
            PRIMARY KEY (report_id, reason)
        ) STRICT;
    ",
    },
    Migration {
        version: 10,
        sql: include_str!("ai-schema.sql"),
    },
    Migration {
        version: 11,
        sql: include_str!("collection-schema.sql"),
    },
    Migration {
        version: 12,
        sql: include_str!("recovery-schema.sql"),
    },
    Migration {
        version: 13,
        sql: include_str!("snapshot-container-schema.sql"),
    },
    // AI summaries were removed; their history goes with them.
    Migration {
        version: 14,
        sql: "
        DROP TABLE IF EXISTS ai_image_authorizations;
        DROP TABLE IF EXISTS ai_version_sources;
        DROP TABLE IF EXISTS ai_compressions;
        DROP TABLE IF EXISTS ai_messages;
        DROP TABLE IF EXISTS ai_versions;
        DROP TABLE IF EXISTS ai_jobs;
        DROP TABLE IF EXISTS ai_schedules;
        DROP TABLE IF EXISTS ai_settings;
        DROP TABLE IF EXISTS ai_prompts;
        DROP TABLE IF EXISTS ai_profiles;
    ",
    },
    // The statistics show any range live, so stored usage reports went too.
    Migration {
        version: 15,
        sql: "
        DROP TABLE IF EXISTS local_report_snapshot_reasons;
        DROP TABLE IF EXISTS local_report_gaps;
        DROP TABLE IF EXISTS local_report_applications;
        DROP TABLE IF EXISTS local_reports;
    ",
    },
    // What the user deleted of an application's history lately, so batches
    // still on their way from the collector do not bring it back.
    Migration {
        version: 16,
        sql: "
        CREATE TABLE IF NOT EXISTS deleted_application_stretches (
            application_identity TEXT NOT NULL,
            started_utc_ms INTEGER NOT NULL,
            ended_utc_ms INTEGER NOT NULL CHECK (ended_utc_ms > started_utc_ms)
        ) STRICT;
        CREATE INDEX IF NOT EXISTS deleted_application_stretches_by_identity
            ON deleted_application_stretches (application_identity, ended_utc_ms);
    ",
    },
    // Categories group applications for the statistics, chosen by hand or by
    // folder. Five presets start every dataset; their names follow the
    // interface language until the user renames them.
    Migration {
        version: 17,
        sql: "
        CREATE TABLE IF NOT EXISTS application_categories (
            category_id INTEGER PRIMARY KEY,
            preset TEXT UNIQUE
                CHECK (preset IN ('work', 'study', 'entertainment', 'social', 'tools')),
            name TEXT CHECK (name IS NULL OR length(name) BETWEEN 1 AND 40),
            color INTEGER NOT NULL CHECK (color >= 0),
            position INTEGER NOT NULL,
            CHECK (preset IS NOT NULL OR name IS NOT NULL)
        ) STRICT;
        CREATE TABLE IF NOT EXISTS application_category_folders (
            folder TEXT PRIMARY KEY CHECK (length(folder) > 0),
            category_id INTEGER NOT NULL
                REFERENCES application_categories(category_id) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE IF NOT EXISTS application_category_assignments (
            application_identity TEXT PRIMARY KEY,
            category_id INTEGER
                REFERENCES application_categories(category_id) ON DELETE CASCADE,
            assigned_utc_ms INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS application_category_folders_by_category
            ON application_category_folders (category_id);
        CREATE INDEX IF NOT EXISTS application_category_assignments_by_category
            ON application_category_assignments (category_id);
        INSERT OR IGNORE INTO application_categories (preset, color, position) VALUES
            ('work', 0, 0), ('study', 1, 1), ('entertainment', 2, 2),
            ('social', 3, 3), ('tools', 4, 4);
    ",
    },
    Migration {
        version: 18,
        sql: include_str!("timeline-index-schema.sql"),
    },
];

/// Open the database writable and bring it up to the last of `migrations`. One
/// that is already there is not checked again: the caller has just done so, and
/// the check reads the whole file.
pub(crate) fn migrate_database(
    database_path: &Path,
    backup_path: &Path,
    key: &[u8],
    migrations: &[Migration],
) -> Result<Connection> {
    let had_existing_database = database_path
        .metadata()
        .is_ok_and(|metadata| metadata.len() > 0);
    let mut connection = open_encrypted(database_path, key, false)?;
    let current_version = schema_version(&connection)?;
    let target_version = migrations
        .last()
        .map_or(current_version, |migration| migration.version);
    if current_version > target_version.max(LATEST_SCHEMA_VERSION) {
        return Err(StorageError::SchemaTooNew {
            found: current_version,
            supported: target_version.max(LATEST_SCHEMA_VERSION),
        });
    }
    if current_version >= target_version {
        return Ok(connection);
    }

    if had_existing_database {
        check_integrity(&connection)?;
        // The copy takes the database file alone, so the log must be empty.
        checkpoint(&connection)?;
        drop(connection);
        copy_atomically(database_path, backup_path)?;
        connection = open_encrypted(database_path, key, false)?;
    }

    let migration_result = (|| -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for migration in migrations
            .iter()
            .filter(|migration| migration.version > current_version)
        {
            transaction.execute_batch(migration.sql)?;
            transaction.pragma_update(None, "user_version", migration.version)?;
        }
        transaction.commit()?;
        check_integrity(&connection)?;
        Ok(())
    })();

    if let Err(error) = migration_result {
        drop(connection);
        if had_existing_database {
            restore_backup(database_path, backup_path)?;
        }
        return Err(StorageError::MigrationRolledBack(error.to_string()));
    }

    if had_existing_database {
        remove_file_if_present(backup_path)?;
    }
    Ok(connection)
}

pub(crate) fn recover_interrupted_migration(
    database_path: &Path,
    backup_path: &Path,
    key: &[u8],
) -> Result<()> {
    // A copy cut short (by power loss or a full disk) never replaced anything.
    remove_file_if_present(&partial_path(backup_path))?;
    remove_file_if_present(&partial_path(database_path))?;
    if !backup_path.exists() {
        return Ok(());
    }
    if !database_path.exists() {
        restore_backup(database_path, backup_path)?;
        return Ok(());
    }

    let backup_version = match inspect_database(backup_path, key) {
        Ok(version) => version,
        // A copy cut short is not a database, or fails its integrity check. The
        // database it was taken of then never changed, so when that one is
        // populated and sound it is the one to keep. Any other failure, such as
        // another program briefly holding the copy, leaves both as they are.
        Err(error) if is_damage(&error) => {
            let populated = database_path.metadata().is_ok_and(|m| m.len() > 0)
                && inspect_database(database_path, key).is_ok_and(|version| version > 0);
            if populated {
                remove_file_if_present(backup_path)?;
                return Ok(());
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    match inspect_database(database_path, key) {
        Ok(current_version) if current_version >= backup_version => {
            remove_file_if_present(backup_path)?;
        }
        _ => restore_backup(database_path, backup_path)?,
    }
    Ok(())
}

/// Whether opening a file failed because it is not a sound database, rather
/// than because it could not be read just now.
fn is_damage(error: &StorageError) -> bool {
    match error {
        StorageError::Integrity(_) => true,
        StorageError::Sqlite(error) => matches!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
        ),
        _ => false,
    }
}

pub(crate) fn inspect_database(path: &Path, key: &[u8]) -> Result<i64> {
    let connection = open_encrypted(path, key, true)?;
    check_integrity(&connection)?;
    schema_version(&connection)
}

fn restore_backup(database_path: &Path, backup_path: &Path) -> Result<()> {
    remove_file_if_present(&wal_path(database_path))?;
    remove_file_if_present(&shm_path(database_path))?;
    copy_atomically(backup_path, database_path)?;
    remove_file_if_present(backup_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io};
    use zeroize::Zeroizing;

    use crate::{
        Storage,
        database::DATABASE_FILE,
        faults::{fail_after, fail_at, failed},
        keys::{KEY_FILE, load_key, load_or_create_key},
        unix_time_ms,
    };
    #[test]
    fn a_torn_migration_backup_does_not_block_an_intact_database() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage.maintenance().checkpoint().unwrap();
        drop(storage);
        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        // The copy was cut short half way, and a side copy was left behind too.
        let bytes = fs::read(&database_path).unwrap();
        fs::write(&backup_path, &bytes[..bytes.len() / 2]).unwrap();
        fs::write(partial_path(&backup_path), &bytes[..10]).unwrap();
        let reopened = Storage::open(directory.path()).unwrap();
        reopened.maintenance().verify_integrity().unwrap();
        assert!(!backup_path.exists());
        assert!(!partial_path(&backup_path).exists());
    }

    #[test]
    fn upgrade_drops_ai_summaries_and_their_history() {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        let key = load_or_create_key(&directory.path().join(KEY_FILE)).unwrap();
        let connection =
            migrate_database(&database_path, &backup_path, &key, &MIGRATIONS[..13]).unwrap();
        connection
            .execute_batch(
                "INSERT INTO ai_profiles VALUES('p','{}');
                 INSERT INTO ai_jobs(job_id,state,priority,group_key,started_utc_ms,ended_utc_ms,created_utc_ms,updated_utc_ms,next_attempt_utc_ms,spec_json)
                    VALUES(1,'completed',0,'g',1000,6000,7000,7000,7000,'{}');
                 INSERT INTO ai_versions(version_id,job_id,group_key,created_utc_ms,answer,reasoning,usage_json,snapshot_json)
                    VALUES(1,1,'g',7000,'answer-private-marker','','{}','{}');
                 INSERT INTO ai_jobs(job_id,state,priority,group_key,started_utc_ms,ended_utc_ms,created_utc_ms,updated_utc_ms,next_attempt_utc_ms,spec_json,target_version)
                    VALUES(2,'queued',0,'g',1000,6000,8000,8000,8000,'{}',1);
                 INSERT INTO ai_messages(message_id,version_id,role,body,created_utc_ms) VALUES(1,1,'user','q',8000);
                 INSERT INTO ai_version_sources VALUES(1,'path:c:\\private\\editor.exe');",
            )
            .unwrap();
        drop(connection);

        let upgraded = Storage::open(directory.path()).unwrap();
        assert_eq!(upgraded.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let ai_tables: i64 = upgraded
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE 'ai\\_%' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ai_tables, 0);
        upgraded.maintenance().verify_integrity().unwrap();
    }

    #[test]
    fn upgrade_drops_stored_usage_reports() {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        let key = load_or_create_key(&directory.path().join(KEY_FILE)).unwrap();
        let connection =
            migrate_database(&database_path, &backup_path, &key, &MIGRATIONS[..14]).unwrap();
        connection
            .execute_batch(
                "INSERT INTO local_reports VALUES(1,1000,6000,7000,2,5000,0,1,0,0,0,0,0,0);
                 INSERT INTO local_report_applications VALUES(1,0,'path:c:\\editor.exe','Editor',5000,5000,5000,0,1,0,0,0,0);",
            )
            .unwrap();
        drop(connection);

        let upgraded = Storage::open(directory.path()).unwrap();
        assert_eq!(upgraded.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let report_tables: i64 = upgraded
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE 'local\\_report%' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(report_tables, 0);
        upgraded.maintenance().verify_integrity().unwrap();
    }

    #[test]
    fn upgrades_schema_two_with_batch_content_checksums() {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        let key = load_or_create_key(&directory.path().join(KEY_FILE)).unwrap();
        let connection =
            migrate_database(&database_path, &backup_path, &key, &MIGRATIONS[..2]).unwrap();
        assert_eq!(schema_version(&connection).unwrap(), 2);
        drop(connection);

        let upgraded = Storage::open(directory.path()).unwrap();
        assert_eq!(upgraded.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        upgraded
            .connection
            .prepare("SELECT batch_checksum FROM collector_batches")
            .unwrap();
        upgraded
            .connection
            .prepare("SELECT item_count, released_bytes FROM data_availability")
            .unwrap();
        upgraded
            .connection
            .prepare("SELECT keyboard_count FROM input_minute_buckets")
            .unwrap();
        upgraded
            .connection
            .prepare("SELECT result, missing_reason FROM snapshot_slots")
            .unwrap();
        let timeline_indexes: i64 = upgraded
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                 WHERE type = 'index' AND name IN (
                    'one_open_state_per_window_instance',
                    'window_instances_by_end', 'window_states_by_end',
                    'tray_intervals_by_end', 'application_metadata_latest'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(timeline_indexes, 5);
    }

    #[test]
    fn only_damage_lets_a_migration_backup_go() {
        assert!(is_damage(&StorageError::Integrity("bad".into())));
        assert!(!is_damage(&StorageError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "in use"
        ))));
    }

    #[test]
    fn failed_migration_restores_the_encrypted_backup() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(directory.path()).unwrap();
        storage.record_component_health("core", 1, None).unwrap();
        storage.maintenance().checkpoint().unwrap();
        drop(storage);

        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        let key = load_key(&directory.path().join(KEY_FILE)).unwrap();
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push(Migration {
            version: LATEST_SCHEMA_VERSION + 1,
            sql: "CREATE TABLE should_rollback (id INTEGER); INVALID SQL;",
        });
        let error = migrate_database(&database_path, &backup_path, &key, &migrations).unwrap_err();
        assert!(error.to_string().contains("restored"));
        assert!(!backup_path.exists());

        let connection = open_encrypted(&database_path, &key, false).unwrap();
        assert_eq!(schema_version(&connection).unwrap(), LATEST_SCHEMA_VERSION);
        let core_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM runtime_health WHERE component = 'core'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(core_rows, 1);
        let rollback_table: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'should_rollback'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rollback_table, 0);
    }

    /// A dataset still at schema version 2, as an older Timelens left it.
    fn old_dataset(directory: &Path) -> Zeroizing<Vec<u8>> {
        let key = load_or_create_key(&directory.join(KEY_FILE)).unwrap();
        let connection = migrate_database(
            &directory.join(DATABASE_FILE),
            &directory.join(BACKUP_FILE),
            &key,
            &MIGRATIONS[..2],
        )
        .unwrap();
        connection
            .execute_batch(
                "INSERT INTO runtime_health VALUES ('core', 4242, 1, NULL);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        key
    }

    #[test]
    fn an_upgrade_interrupted_while_backing_up_starts_over_next_time() {
        for point in ["chunk_copied", "side_file_written", "replace_file"] {
            let directory = tempfile::tempdir().unwrap();
            let key = old_dataset(directory.path());
            let database_path = directory.path().join(DATABASE_FILE);
            let backup_path = directory.path().join(BACKUP_FILE);
            fail_at(point);
            assert!(Storage::open(directory.path()).is_err(), "{point}");
            assert!(failed(), "{point}");
            assert_eq!(inspect_database(&database_path, &key).unwrap(), 2);
            assert!(!backup_path.exists(), "{point}");
            assert!(!partial_path(&backup_path).exists(), "{point}");

            let upgraded = Storage::open(directory.path()).unwrap();
            assert_eq!(upgraded.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        }
    }

    #[test]
    fn a_rollback_interrupted_while_restoring_finishes_next_time() {
        let directory = tempfile::tempdir().unwrap();
        let key = old_dataset(directory.path());
        let database_path = directory.path().join(DATABASE_FILE);
        let backup_path = directory.path().join(BACKUP_FILE);
        let mut migrations = MIGRATIONS[..2].to_vec();
        migrations.push(Migration {
            version: 3,
            sql: "INVALID SQL;",
        });
        // The first replacement makes the backup, the second puts it back.
        fail_after("replace_file", 1);
        assert!(migrate_database(&database_path, &backup_path, &key, &migrations).is_err());
        assert!(failed());
        assert!(backup_path.exists());
        assert!(!partial_path(&database_path).exists());

        // The database did not survive either, so only the backup can bring it back.
        fs::write(&database_path, b"not a database").unwrap();
        let upgraded = Storage::open(directory.path()).unwrap();
        assert!(!backup_path.exists());
        let kept: i64 = upgraded
            .connection
            .query_row(
                "SELECT last_healthy_utc_ms FROM runtime_health WHERE component = 'core'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 4242);
    }

    /// A dataset as schema 17 left it: an editor closed and a browser still open,
    /// with input, a tray interval, system intervals and a cleanup.
    fn dataset_17(directory: &Path) -> Zeroizing<Vec<u8>> {
        let key = load_or_create_key(&directory.join(KEY_FILE)).unwrap();
        let connection = migrate_database(
            &directory.join(DATABASE_FILE),
            &directory.join(BACKUP_FILE),
            &key,
            &MIGRATIONS[..17],
        )
        .unwrap();
        connection
            .execute_batch(
                "INSERT INTO collector_runs VALUES
                    (x'00000000000000000000000000000001', 1000000, 1100000, 100000, 4),
                    (x'00000000000000000000000000000002', 1200000, 1260000, 60000, 3);
                 INSERT INTO collector_batches VALUES
                    (x'00000000000000000000000000000001', 1, 4, 4, 5000000, 1),
                    (x'00000000000000000000000000000002', 1, 3, 3, 7000000, 2);
                 INSERT INTO applications VALUES
                    ('path:c:\\old\\editor.exe', 1, 1000000, 1100000),
                    ('path:c:\\old\\browser.exe', 1, 1200000, 1260000);
                 INSERT INTO window_instances VALUES
                    (1, x'00000000000000000000000000000001', 5, 6, 7,
                     'path:c:\\old\\editor.exe', 1000000, 0, 1, 1100000, 100000, 4),
                    (2, x'00000000000000000000000000000002', 8, 9, 7,
                     'path:c:\\old\\browser.exe', 1200000, 0, 1, NULL, NULL, NULL);
                 INSERT INTO window_state_intervals VALUES
                    (1, 1, 1000000, 0, x'00000000000000000000000000000001', 1,
                     1040000, 40000, 1, 1, 1, NULL),
                    (2, 1, 1040000, 40000, x'00000000000000000000000000000001', 2,
                     1100000, 100000, 0, 0, 1, NULL),
                    (3, 2, 1200000, 0, x'00000000000000000000000000000002', 1,
                     NULL, NULL, 1, 1, 1, NULL);
                 INSERT INTO tray_background_intervals VALUES
                    (1, 'path:c:\\old\\editor.exe', 6, 7, 1100000, 100000,
                     x'00000000000000000000000000000001', 3, 1120000, 120000, NULL, NULL);
                 INSERT INTO input_minute_buckets VALUES
                    (1, 1020000, 0, '1970-01-01', 'path:c:\\old\\editor.exe', 7, 1, 0, 2);
                 INSERT INTO system_intervals VALUES (1, 'locked', 1110000, 1130000, 20000, 0);
                 INSERT INTO data_availability VALUES
                    (1, 'activity', 'monitoring_gap', 1100000, 1200000, 'collector_restart', NULL, NULL),
                    (2, 'input', 'cleaned', 900000, 1000000, 'retention_time', 3, 0);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        key
    }

    /// That nothing of [`dataset_17`] changed in meaning.
    fn assert_upgraded_from_17(storage: &Storage) {
        assert_eq!(storage.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
        let view = storage.timeline().between(1_000_000, 1_250_000).unwrap();
        assert_eq!(
            view.applications
                .iter()
                .map(|app| (
                    app.display_name.as_str(),
                    app.opened_ms,
                    app.displayed_ms,
                    app.focused_ms,
                    app.window_count,
                    app.keyboard_count,
                ))
                .collect::<Vec<_>>(),
            [
                ("browser", 50_000, 50_000, 50_000, 1, 0),
                ("editor", 120_000, 40_000, 40_000, 1, 7),
            ]
        );
        assert_eq!((view.keyboard_count, view.left_click_count), (7, 1));
        assert_eq!(view.monitoring_gaps.len(), 1);
        let (covered, gaps) = storage.timeline().coverage(1_000_000, 1_250_000).unwrap();
        assert_eq!((covered, gaps.len()), (150_000, 2));
        assert_eq!(
            storage
                .timeline()
                .system_totals(1_000_000, 1_250_000)
                .unwrap()["locked"],
            20_000
        );
        // What was open when it stopped no longer grows with the clock.
        let later = storage.timeline().between(1_000_000, 9_000_000).unwrap();
        assert_eq!(later.applications[0].focused_ms, 150_000);
        storage.maintenance().verify_integrity().unwrap();
    }

    #[test]
    fn upgrade_to_indexes_by_end_keeps_the_statistics() {
        let directory = tempfile::tempdir().unwrap();
        dataset_17(directory.path());
        let upgraded = Storage::open(directory.path()).unwrap();
        assert_upgraded_from_17(&upgraded);
        let old_indexes: i64 = upgraded
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name IN (
                    'window_instances_timeline', 'window_states_timeline',
                    'tray_intervals_timeline')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_indexes, 0);
        // Cleanups go on from the last batch stored.
        let clock: i64 = upgraded
            .connection
            .query_row(
                "SELECT retention_clock_utc_ms FROM storage_checks",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(clock, 7_000_000);
        drop(upgraded);
        // Opening it again upgrades nothing more.
        assert_upgraded_from_17(&Storage::open(directory.path()).unwrap());
    }

    #[test]
    fn an_upgrade_does_not_take_a_batch_from_a_clock_ahead_for_the_last_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let key = dataset_17(directory.path());
        let connection =
            open_encrypted(&directory.path().join(DATABASE_FILE), &key, false).unwrap();
        connection
            .execute(
                "UPDATE collector_batches SET persisted_utc_ms = 9000000000000
                 WHERE first_sequence = 1 AND persisted_utc_ms = 7000000",
                [],
            )
            .unwrap();
        drop(connection);
        let upgraded = Storage::open(directory.path()).unwrap();
        let clock: i64 = upgraded
            .connection
            .query_row(
                "SELECT retention_clock_utc_ms FROM storage_checks",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let now = unix_time_ms();
        assert!((now - 60_000..=now).contains(&clock), "{clock}");
    }

    #[test]
    fn an_upgrade_to_indexes_by_end_cut_short_anywhere_finishes_next_time() {
        // While the safety copy is made.
        for point in ["chunk_copied", "side_file_written", "replace_file"] {
            let directory = tempfile::tempdir().unwrap();
            let key = dataset_17(directory.path());
            fail_at(point);
            assert!(Storage::open(directory.path()).is_err(), "{point}");
            assert!(failed(), "{point}");
            let database_path = directory.path().join(DATABASE_FILE);
            assert_eq!(inspect_database(&database_path, &key).unwrap(), 17);
            assert_upgraded_from_17(&Storage::open(directory.path()).unwrap());
        }
        // Before the upgrade is committed, and after it, with the copy still there.
        for committed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            dataset_17(directory.path());
            let database_path = directory.path().join(DATABASE_FILE);
            let backup_path = directory.path().join(BACKUP_FILE);
            fs::copy(&database_path, directory.path().join("copy")).unwrap();
            if committed {
                drop(Storage::open(directory.path()).unwrap());
            }
            fs::rename(directory.path().join("copy"), &backup_path).unwrap();
            assert_upgraded_from_17(&Storage::open(directory.path()).unwrap());
            assert!(!backup_path.exists());
        }
        // Half written, the database is put back from the copy.
        let directory = tempfile::tempdir().unwrap();
        dataset_17(directory.path());
        let database_path = directory.path().join(DATABASE_FILE);
        fs::copy(&database_path, directory.path().join(BACKUP_FILE)).unwrap();
        let bytes = fs::read(&database_path).unwrap();
        fs::write(&database_path, &bytes[..bytes.len() / 2]).unwrap();
        assert_upgraded_from_17(&Storage::open(directory.path()).unwrap());
    }

    #[test]
    fn a_failed_upgrade_to_indexes_by_end_leaves_schema_17_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let key = dataset_17(directory.path());
        let database_path = directory.path().join(DATABASE_FILE);
        // An index of the name the migration ends with stops it late.
        let connection = open_encrypted(&database_path, &key, false).unwrap();
        connection
            .execute_batch(
                "CREATE INDEX window_states_by_instance ON window_state_intervals(focused);",
            )
            .unwrap();
        drop(connection);
        assert!(matches!(
            Storage::open(directory.path()),
            Err(StorageError::MigrationRolledBack(_))
        ));
        assert_eq!(inspect_database(&database_path, &key).unwrap(), 17);
        let connection = open_encrypted(&database_path, &key, false).unwrap();
        connection
            .execute_batch("DROP INDEX window_states_by_instance;")
            .unwrap();
        drop(connection);
        assert_upgraded_from_17(&Storage::open(directory.path()).unwrap());
    }
}
