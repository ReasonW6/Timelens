//! Reading recorded activity back as a timeline.
use super::*;

impl Timeline<'_> {
    pub fn between(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
    ) -> Result<TimelineSnapshot> {
        self.storage
            .timeline_snapshot_selected(range_started_utc_ms, range_ended_utc_ms, None)
    }

    /// When the earliest retained application window opened, if any.
    pub fn earliest_activity_utc_ms(&self) -> Result<Option<i64>> {
        Ok(self.storage.connection.query_row(
            "SELECT MIN(opened_utc_ms) FROM window_instances",
            [],
            |row| row.get(0),
        )?)
    }

    /// Latest recorded sources for AUMIDs that may not be registered in AppsFolder.
    pub fn icon_sources(&self) -> Result<Vec<ApplicationIconSource>> {
        let mut statement = self.storage.connection.prepare(ICON_SOURCES_QUERY)?;
        statement
            .query_map([], |row| {
                Ok(ApplicationIconSource {
                    identity: row.get(0)?,
                    executable_path: row.get(1)?,
                    app_user_model_id: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }
}

impl Storage {
    pub(crate) fn timeline_snapshot_selected(
        &self,
        range_started_utc_ms: i64,
        range_ended_utc_ms: i64,
        source_filter: Option<&str>,
    ) -> Result<TimelineSnapshot> {
        if range_started_utc_ms <= 0 || range_ended_utc_ms <= range_started_utc_ms {
            return Err(StorageError::Integrity(
                "timeline range is invalid".to_owned(),
            ));
        }
        let mut applications = BTreeMap::<String, WorkingApplication>::new();
        {
            let mut statement = self.connection.prepare(
                "SELECT instance_id, application_identity, opened_utc_ms,
                        COALESCE(closed_utc_ms, ?2)
                 FROM window_instances
                 WHERE opened_utc_ms < ?2
                   AND COALESCE(closed_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))
                 ORDER BY opened_utc_ms, instance_id",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )?;
            for row in rows {
                let (instance_id, identity, opened, ended) = row?;
                let interval =
                    clipped_interval(opened, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.windows.insert(
                    instance_id,
                    WorkingWindow {
                        opened_utc_ms: interval.0,
                        ended_utc_ms: interval.1,
                        ..WorkingWindow::default()
                    },
                );
            }
        }
        {
            // The window receiving input is on screen, so focused time is always
            // displayed time even when the collector saw it before the restore.
            let mut statement = self.connection.prepare(
                "SELECT states.window_instance_id, instances.application_identity,
                        states.started_utc_ms, COALESCE(states.ended_utc_ms, ?2),
                        states.displayed OR states.focused, states.focused
                 FROM window_state_intervals AS states
                 JOIN window_instances AS instances
                   ON instances.instance_id = states.window_instance_id
                 WHERE states.started_utc_ms < ?2
                   AND COALESCE(states.ended_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR instances.application_identity IN (SELECT value FROM json_each(?3)))",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                },
            )?;
            for row in rows {
                let (instance_id, identity, started, ended, displayed, focused) = row?;
                let interval =
                    clipped_interval(started, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                if displayed {
                    application.displayed_intervals.push(interval);
                }
                if focused {
                    application.focused_intervals.push(interval);
                }
                application.segments.push(TimelineSegment {
                    started_utc_ms: interval.0,
                    ended_utc_ms: interval.1,
                    displayed,
                    focused,
                    inferred_tray: false,
                });
                if let Some(window) = application.windows.get_mut(&instance_id) {
                    if displayed {
                        window.displayed_intervals.push(interval);
                    }
                    if focused {
                        window.focused_intervals.push(interval);
                    }
                }
            }
        }
        {
            let mut statement = self.connection.prepare(
                "SELECT application_identity, started_utc_ms,
                        COALESCE(ended_utc_ms, ?2)
                 FROM tray_background_intervals
                 WHERE started_utc_ms < ?2
                   AND COALESCE(ended_utc_ms, ?2) > ?1
                   AND (?3 IS NULL OR application_identity IN (SELECT value FROM json_each(?3)))",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            for row in rows {
                let (identity, started, ended) = row?;
                let interval =
                    clipped_interval(started, ended, range_started_utc_ms, range_ended_utc_ms);
                let application = applications.entry(identity).or_default();
                application.open_intervals.push(interval);
                application.segments.push(TimelineSegment {
                    started_utc_ms: interval.0,
                    ended_utc_ms: interval.1,
                    displayed: false,
                    focused: false,
                    inferred_tray: true,
                });
            }
        }
        {
            let mut statement = self.connection.prepare(
                "SELECT focused_application_identity,
                        SUM(keyboard_count), SUM(left_click_count),
                        SUM(middle_click_count), SUM(right_click_count)
                 FROM input_minute_buckets
                 WHERE minute_started_utc_ms < ?2
                   AND minute_started_utc_ms + 60000 > ?1
                   AND (?3 IS NULL OR focused_application_identity IN (SELECT value FROM json_each(?3)))
                 GROUP BY focused_application_identity",
            )?;
            let rows = statement.query_map(
                params![range_started_utc_ms, range_ended_utc_ms, source_filter],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )?;
            for row in rows {
                let (Some(identity), keyboard, left, middle, right) = row? else {
                    continue;
                };
                let application = applications.entry(identity).or_default();
                application.keyboard_count = nonnegative_u64(keyboard);
                application.left_click_count = nonnegative_u64(left);
                application.middle_click_count = nonnegative_u64(middle);
                application.right_click_count = nonnegative_u64(right);
            }
        }

        let hidden = self.system_component_identities()?;
        applications.retain(|identity, _| !hidden.contains(identity));
        let mut timeline_applications = Vec::with_capacity(applications.len());
        for (identity, mut working) in self.merge_working_applications(applications)? {
            working
                .segments
                .sort_unstable_by_key(|segment| (segment.started_utc_ms, segment.ended_utc_ms));
            let opened_ms = union_duration_ms(&working.open_intervals);
            let displayed_ms = union_duration_ms(&working.displayed_intervals);
            let focused_ms = union_duration_ms(&working.focused_intervals);
            let mut windows = working.windows.into_iter().collect::<Vec<_>>();
            windows
                .sort_unstable_by_key(|(instance_id, window)| (window.opened_utc_ms, *instance_id));
            let windows = windows
                .into_iter()
                .enumerate()
                .map(|(index, (_, window))| {
                    let opened_ms = duration_ms(window.opened_utc_ms, window.ended_utc_ms);
                    let displayed_ms = union_duration_ms(&window.displayed_intervals);
                    let focused_ms = union_duration_ms(&window.focused_intervals);
                    TimelineWindow {
                        number: index + 1,
                        opened_utc_ms: window.opened_utc_ms,
                        ended_utc_ms: window.ended_utc_ms,
                        opened_ms,
                        displayed_ms,
                        focused_ms,
                        background_ms: opened_ms.saturating_sub(displayed_ms),
                    }
                })
                .collect::<Vec<_>>();
            timeline_applications.push(TimelineApplication {
                display_name: self.application_display_name(&identity)?,
                identity,
                opened_ms,
                displayed_ms,
                focused_ms,
                background_ms: opened_ms.saturating_sub(displayed_ms),
                window_count: windows.len(),
                keyboard_count: working.keyboard_count,
                left_click_count: working.left_click_count,
                middle_click_count: working.middle_click_count,
                right_click_count: working.right_click_count,
                windows: windows.into(),
                segments: working.segments.into(),
            });
        }
        timeline_applications.sort_by(|left, right| {
            right
                .focused_ms
                .cmp(&left.focused_ms)
                .then_with(|| right.opened_ms.cmp(&left.opened_ms))
                .then_with(|| left.display_name.cmp(&right.display_name))
        });

        let input_totals = self.connection.query_row(
            "SELECT COALESCE(SUM(keyboard_count), 0),
                    COALESCE(SUM(left_click_count), 0),
                    COALESCE(SUM(middle_click_count), 0),
                    COALESCE(SUM(right_click_count), 0)
             FROM input_minute_buckets
             WHERE minute_started_utc_ms < ?2
               AND minute_started_utc_ms + 60000 > ?1",
            params![range_started_utc_ms, range_ended_utc_ms],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        let mut gap_statement = self.connection.prepare(
            "SELECT data_class, started_utc_ms, ended_utc_ms, reason
             FROM data_availability
             WHERE status = 'monitoring_gap' AND started_utc_ms < ?2 AND ended_utc_ms > ?1
             ORDER BY started_utc_ms",
        )?;
        let gaps = gap_statement
            .query_map(params![range_started_utc_ms, range_ended_utc_ms], |row| {
                Ok(TimelineGap {
                    data_class: row.get(0)?,
                    started_utc_ms: row.get(1)?,
                    ended_utc_ms: row.get(2)?,
                    reason: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(TimelineSnapshot {
            range_started_utc_ms,
            range_ended_utc_ms,
            applications: timeline_applications,
            keyboard_count: nonnegative_u64(input_totals.0),
            left_click_count: nonnegative_u64(input_totals.1),
            middle_click_count: nonnegative_u64(input_totals.2),
            right_click_count: nonnegative_u64(input_totals.3),
            recent_input_minutes: self.input().stored_minutes_near(unix_time_ms())?,
            monitoring_gaps: gaps,
        })
    }

    pub(crate) fn application_display_name(&self, identity: &str) -> Result<String> {
        let metadata = self
            .connection
            .query_row(
                "SELECT executable_path, app_user_model_id, package_identity
                 FROM application_metadata_revisions
                 WHERE application_identity = ?1
                 ORDER BY effective_utc_ms DESC, revision_id DESC LIMIT 1",
                params![identity],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some((Some(path), _, _)) = &metadata
            && let Some(name) = Path::new(path).file_stem().and_then(OsStr::to_str)
            && !name.is_empty()
        {
            return Ok(name.to_owned());
        }
        if let Some((_, Some(app_user_model_id), _)) = &metadata {
            return Ok(app_user_model_id.clone());
        }
        if let Some((_, _, Some(package_identity))) = metadata {
            return Ok(package_identity);
        }
        if let Some(path) = identity.strip_prefix("path:")
            && let Some(name) = Path::new(path).file_stem().and_then(OsStr::to_str)
            && !name.is_empty()
        {
            return Ok(name.to_owned());
        }
        Ok(identity
            .split_once(':')
            .map_or(identity, |(_, value)| value)
            .to_owned())
    }
}
