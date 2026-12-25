-- Every timeline read asks for what overlaps a range. Led by when an interval
-- started, an index still visits everything before the range; led by when it
-- ended, it starts at the range, and what is still open stands together at NULL.
DROP INDEX window_instances_timeline;
DROP INDEX window_states_timeline;
DROP INDEX tray_intervals_timeline;
CREATE INDEX window_instances_by_end
    ON window_instances(closed_utc_ms, opened_utc_ms, application_identity);
CREATE INDEX window_instances_by_start ON window_instances(opened_utc_ms);
CREATE INDEX window_states_by_end
    ON window_state_intervals(ended_utc_ms, started_utc_ms);
CREATE INDEX tray_intervals_by_end
    ON tray_background_intervals(ended_utc_ms, started_utc_ms, application_identity);
CREATE INDEX system_intervals_by_end ON system_intervals(ended_utc_ms);
CREATE INDEX data_availability_by_start ON data_availability(started_utc_ms);
CREATE INDEX data_availability_by_end ON data_availability(ended_utc_ms);

-- Deleting a window looks for its states, once to keep one that still has any
-- and once for the foreign key.
CREATE INDEX window_states_by_instance ON window_state_intervals(window_instance_id);

-- The time routine cleanups last trusted, and what the clock first said when it was
-- found out of step with that, so that a wrong clock cannot have one of them delete
-- everything (see retention_clock.rs). The first starts from the last batch stored,
-- unless that came under a clock ahead of today's.
ALTER TABLE storage_checks ADD COLUMN retention_clock_utc_ms INTEGER;
ALTER TABLE storage_checks ADD COLUMN retention_doubted_utc_ms INTEGER;
UPDATE storage_checks SET retention_clock_utc_ms = (
    SELECT MIN(MAX(persisted_utc_ms), CAST(strftime('%s', 'now') AS INTEGER) * 1000)
    FROM collector_batches);
