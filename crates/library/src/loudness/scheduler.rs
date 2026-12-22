use super::*;

const AVAILABLE: &str = "t.available=1 AND t.hidden=0 AND t.mtime_ms != -1 AND r.removed=0";
const TAGGED: &str = "t.rg_track_gain IS NOT NULL AND t.rg_album_gain IS NOT NULL";
const COMPLETE: &str = "length(l.statistics)=8005";

#[derive(Debug, Clone)]
pub struct LoudnessPartial {
    pub version: String,
    /// Source frame range. A missing start denotes whole-file analysis.
    pub range_start: Option<u64>,
    pub range_end: Option<u64>,
    /// Frames measured relative to the beginning of the track.
    pub next_frame: u64,
    pub total_frames: Option<u64>,
    pub state: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub enum LoudnessCandidates<'a> {
    Queue(&'a [TrackId]),
    Partial,
    Album(&'a AlbumKey),
    Frequent,
    Recent,
    Manual { include_import: bool },
    ManualTakeovers(&'a [TrackId]),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoudnessCounts {
    pub measured: u64,
    pub tagged: u64,
    pub partial: u64,
    pub pending: u64,
    pub failed: u64,
    pub batch_pending: u64,
    pub outside_queue: u64,
    /// First 1000 failures, in track order, with stable error codes.
    pub failures: Vec<LoudnessFailure>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LoudnessFailure {
    pub track: TrackId,
    pub code: String,
    pub detail: Option<String>,
    pub failed_at_ms: Option<i64>,
    pub retrying: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LoudnessOverrides {
    pub saver: bool,
    pub thermal: bool,
}

#[derive(Debug, Default)]
pub struct LoudnessLane {
    pub remaining: u64,
    pub awaiting_access: bool,
    /// Transient failures removed from this batch, including after it drains.
    pub deferred: u64,
    pub done: u64,
    pub pause_reason: Option<String>,
    pub overrides: LoudnessOverrides,
}

/// Only retry scheduling data is durable. Transient errors never become
/// media failures or change gain data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoudnessRetry {
    pub attempts: u32,
    pub retry_at_ms: i64,
    pub rescan: bool,
    pub awaiting_metadata: bool,
}

/// Every persisted queue row, including those that cannot yet be opened.
/// A manual scheduler must account for the entire snapshot.
#[derive(Debug)]
pub struct LoudnessQueueEntry {
    pub root: crate::RootId,
    pub track: TrackId,
    pub version: String,
    pub ready: bool,
    pub released: bool,
    pub user: bool,
    pub retry: Option<LoudnessRetry>,
}

pub enum LoudnessEnqueue {
    Tracks(Vec<TrackId>),
    Album(AlbumKey),
    AllPending,
    RetryFailed,
    Import,
    ImportPaused(&'static str, LoudnessOverrides),
    DiscardImport,
}

#[derive(Debug, Default)]
pub struct LoudnessEnqueueResult {
    pub changed: bool,
    pub resumed: bool,
    /// Failures newly queued for another attempt.
    pub retried: Vec<TrackId>,
}

impl Library {
    pub fn loudness_partial(&self, track: TrackId) -> Result<Option<LoudnessPartial>> {
        self.inner().pool.read(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT p.version,p.range_start,p.range_end,p.next_frame,p.total_frames,p.state
                     FROM track_loudness_partial p JOIN tracks t ON t.id=p.track_id
                     JOIN roots r ON r.id=t.root_id WHERE t.id=?1 AND {AVAILABLE} AND \
                        p.version={VERSION}"
                    ),
                    [track.0],
                    |r| {
                        Ok(LoudnessPartial {
                            version: r.get(0)?,
                            range_start: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                            range_end: r.get::<_, Option<i64>>(2)?.map(|v| v as u64),
                            next_frame: r.get::<_, i64>(3)? as u64,
                            total_frames: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                            state: r.get(5)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Shared by live analysis and the playback tap. A stale writer cannot restore a
    /// checkpoint after completion, or overwrite farther progress of the same range.
    pub fn store_loudness_partial(&self, track: TrackId, partial: LoudnessPartial) -> Result<bool> {
        if partial.next_frame == 0 || partial.state.is_empty() {
            return Ok(false);
        }
        self.inner().writer.run_data(move |conn| {
            Ok(conn.execute(
                &format!("INSERT INTO track_loudness_partial
                          SELECT t.id,?2,?3,?4,?5,?6,?7,?8
                          FROM tracks t JOIN roots r ON r.id=t.root_id
                          LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                          WHERE t.id=?1 AND {AVAILABLE} AND {VERSION}=?2 AND ({COMPLETE}) IS NOT TRUE
                          ON CONFLICT(track_id) DO UPDATE SET version=excluded.version,
                            range_start=excluded.range_start,range_end=excluded.range_end,
                            next_frame=excluded.next_frame,total_frames=excluded.total_frames,
                            state=excluded.state,updated_at=excluded.updated_at
                          WHERE version IS NOT excluded.version OR range_start IS NOT excluded.range_start
                             OR range_end IS NOT excluded.range_end OR \
                             next_frame<=excluded.next_frame"),
                params![track.0, partial.version, sql_frame(partial.range_start)?,
                    sql_frame(partial.range_end)?,
                    sql_frame(Some(partial.next_frame))?, sql_frame(partial.total_frames)?,
                    partial.state, crate::db::writer::now_ms()],
            )? != 0)
        })
    }

    /// Remove only the checkpoint that the decoder rejected. A newer write,
    /// including another checkpoint of the same version, must survive.
    pub fn discard_loudness_partial(&self, track: TrackId, saved: LoudnessPartial) -> Result<()> {
        self.inner().writer.run_data(move |conn| {
            conn.execute(
                "DELETE FROM track_loudness_partial WHERE track_id=?1 AND version=?2
                 AND next_frame=?3 AND state=?4 AND range_start IS ?5 AND range_end IS ?6",
                params![
                    track.0,
                    saved.version,
                    sql_frame(Some(saved.next_frame))?,
                    saved.state,
                    sql_frame(saved.range_start)?,
                    sql_frame(saved.range_end)?
                ],
            )?;
            Ok(())
        })
    }

    /// Reject stale failures just like measurements. A concurrent success wins.
    pub fn store_loudness_failure(
        &self,
        track: TrackId,
        version: String,
        code: String,
    ) -> Result<bool> {
        self.store_loudness_failure_with_detail(track, version, code.clone(), code)
    }

    pub fn store_loudness_failure_with_detail(
        &self,
        track: TrackId,
        version: String,
        code: String,
        detail: String,
    ) -> Result<bool> {
        if !matches!(
            code.as_str(),
            "unsupported_format" | "decode_error" | "corrupt_data"
        ) {
            return Ok(false);
        }
        let detail = failure_detail(&detail, &code);
        let stored = self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                &format!("INSERT INTO track_loudness_failure
                            (track_id,version,code,detail,failed_at_ms,analyser_version)
                          SELECT t.id,?2,?3,?4,?5,?6 FROM tracks t JOIN roots r ON r.id=t.root_id
                          LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                          WHERE t.id=?1 AND {AVAILABLE} AND {VERSION}=?2 AND ({COMPLETE}) IS NOT TRUE
                          ON CONFLICT(track_id) DO UPDATE SET version=excluded.version,code=excluded.code,
                            detail=excluded.detail,failed_at_ms=excluded.failed_at_ms,
                            analyser_version=excluded.analyser_version"),
                params![
                    track.0, version, code, detail, crate::db::writer::now_ms(), ANALYSER_VERSION
                ],
            )? != 0;
            if changed {
                tx.execute(
                    "UPDATE loudness_queue SET retry_version=NULL WHERE track_id=?1", [track.0]
                )?;
            }
            tx.commit()?;
            if changed {
                tracing::warn!(track = track.0, %code, %detail, "loudness measurement failed");
            }
            Ok(changed)
        })?;
        if stored {
            self.note_loudness_write(&[track]);
        }
        Ok(stored)
    }

    /// Exclusions are JSON pairs [track, version]. Failures in backoff are scoped
    /// to their file version, while a playback tap excludes its track with a null version.
    pub fn loudness_candidates(
        &self,
        source: LoudnessCandidates<'_>,
        limit: usize,
        current: Option<TrackId>,
        exclude_tags: bool,
        deferred: &str,
    ) -> Result<Vec<TrackId>> {
        let (join, filter, order, arg) = match source {
            LoudnessCandidates::Queue(tracks) => (
                "JOIN json_each(:source) q ON t.id=q.value",
                "1",
                "q.key",
                track_json(tracks),
            ),
            LoudnessCandidates::Partial => (
                "JOIN track_loudness_partial p ON p.track_id=t.id",
                "partial",
                "p.total_frames IS NULL, max(0,p.total_frames-p.next_frame), t.id",
                String::new(),
            ),
            LoudnessCandidates::Album(album) => {
                if album.is_unknown_album() {
                    return Ok(vec![]);
                }
                (
                    "",
                    "t.album_key=:source",
                    "t.disc_no,t.track_no,t.id",
                    album.as_str().to_owned(),
                )
            }
            LoudnessCandidates::Frequent => (
                "JOIN track_stats s ON s.track_id=t.id",
                "s.play_count>=2",
                "s.play_count DESC,s.last_played_at DESC,t.id",
                String::new(),
            ),
            LoudnessCandidates::Recent => ("", "1", "t.added_at DESC,t.id DESC", String::new()),
            LoudnessCandidates::Manual { include_import } => (
                "",
                if include_import {
                    "1"
                } else {
                    "m.origin='user'"
                },
                "m.sequence,m.track_id",
                String::new(),
            ),
            LoudnessCandidates::ManualTakeovers(tracks) => (
                "JOIN loudness_queue m ON m.track_id=t.id JOIN json_each(:source) q ON t.id=q.value",
                "m.origin='user'",
                "m.sequence,t.id",
                track_json(tracks),
            ),
        };
        // Start manual selection in queue order. Even with stale planner
        // statistics, deferred versions need checking only for queued rows.
        let from = if matches!(source, LoudnessCandidates::Manual { .. }) {
            "loudness_queue m CROSS JOIN tracks t ON t.id=m.track_id"
        } else {
            "tracks t"
        };
        let filter = if filter == "partial" {
            format!("p.version={VERSION}")
        } else {
            filter.to_owned()
        };
        let retry = match source {
            LoudnessCandidates::Manual { .. } | LoudnessCandidates::ManualTakeovers(_) => {
                "m.retry_version=f.version".to_owned()
            }
            _ => automatic_retry(),
        };
        self.inner().pool.read(|conn| {
            let mut query = conn.prepare(&format!(
                "SELECT t.id FROM {from} JOIN roots r ON r.id=t.root_id {join}
                 LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                 LEFT JOIN track_loudness_failure f ON f.track_id=t.id
                 WHERE {AVAILABLE} AND ({COMPLETE}) IS NOT TRUE AND ({filter})
                 AND t.id IS NOT :current AND ((f.track_id IS NULL AND (NOT :exclude OR NOT ({TAGGED})))
                     OR ({retry}))
                 AND t.id NOT IN (
                     SELECT t.id FROM json_each(:deferred) d CROSS JOIN tracks t
                     ON t.id=json_extract(d.value,'$[0]')
                     WHERE json_type(d.value,'$[1]')='null' OR {VERSION}=json_extract(d.value,'$[1]'))
                 AND :source IS NOT NULL
                 ORDER BY {order} LIMIT :limit"
            ))?;
            Ok(query.query_map(
                rusqlite::named_params! { ":source": arg, ":current": current.map(|t| t.0),
                    ":exclude": exclude_tags, ":deferred": deferred,
                    ":limit": limit.min(128) as i64 },
                |r| Ok(TrackId(r.get(0)?)),
            )?.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn loudness_counts(&self) -> Result<LoudnessCounts> {
        self.loudness_counts_for(true)
    }

    /// Batch counts use the same tag policy and eligibility as AllPending.
    pub fn loudness_counts_for(&self, exclude_tags: bool) -> Result<LoudnessCounts> {
        self.loudness_status_for(exclude_tags)
            .map(|(counts, _)| counts)
    }

    /// The batch counts and manual progress must describe one SQLite snapshot.
    pub fn loudness_status_for(
        &self,
        exclude_tags: bool,
    ) -> Result<(LoudnessCounts, LoudnessLane)> {
        self.inner().pool.read(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut counts = tx.query_row(&format!(
                "WITH eligible AS (
                    SELECT ({COMPLETE}) IS TRUE AS measured, ({TAGGED}) AS tagged,
                           p.track_id IS NOT NULL AS partial, f.track_id IS NOT NULL AS failed,
                           q.track_id IS NULL AS outside,
                           ({COMPLETE}) IS NOT TRUE AND f.track_id IS NULL
                             AND (NOT ?1 OR NOT ({TAGGED})) AS batch
                    FROM tracks t JOIN roots r ON r.id=t.root_id
                    LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                    LEFT JOIN track_loudness_partial p ON p.track_id=t.id AND p.version={VERSION}
                    LEFT JOIN track_loudness_failure f ON f.track_id=t.id
                    LEFT JOIN loudness_queue q ON q.track_id=t.id
                    WHERE {AVAILABLE})
                 SELECT count(*) FILTER(WHERE measured),
                        count(*) FILTER(WHERE NOT measured AND NOT failed AND NOT partial AND tagged),
                        count(*) FILTER(WHERE NOT measured AND NOT failed AND partial),
                        count(*) FILTER(WHERE NOT measured AND NOT failed AND NOT partial AND NOT tagged),
                        count(*) FILTER(WHERE failed),
                        count(*) FILTER(WHERE batch),
                        count(*) FILTER(WHERE batch AND outside)
                 FROM eligible"),
                [exclude_tags], |r| Ok(LoudnessCounts {
                    measured: r.get::<_, i64>(0)? as u64,
                    tagged: r.get::<_, i64>(1)? as u64,
                    partial: r.get::<_, i64>(2)? as u64,
                    pending: r.get::<_, i64>(3)? as u64,
                    failed: r.get::<_, i64>(4)? as u64,
                    batch_pending: r.get::<_, i64>(5)? as u64,
                    outside_queue: r.get::<_, i64>(6)? as u64,
                    failures: vec![],
                }),
            )?;
            if counts.failed > 0 {
                counts.failures = tx.prepare(&format!(
                    "SELECT f.track_id,f.code,f.detail,f.failed_at_ms,
                            q.retry_version IS f.version AND NOT EXISTS
                              (SELECT 1 FROM loudness_lane WHERE pause_reason IS NOT NULL)
                     FROM track_loudness_failure f
                     JOIN tracks t ON t.id=f.track_id JOIN roots r ON r.id=t.root_id
                     LEFT JOIN loudness_queue q ON q.track_id=t.id
                     WHERE {AVAILABLE} ORDER BY f.track_id LIMIT 1000"
                ))?.query_map([], |r| Ok(LoudnessFailure {
                    track: TrackId(r.get(0)?),
                    code: r.get(1)?,
                    detail: r.get(2)?,
                    failed_at_ms: r.get(3)?,
                    retrying: r.get(4)?,
                }))?
                    .collect::<rusqlite::Result<_>>()?;
            }
            let lane = read_lane(&tx)?;
            tx.commit()?;
            Ok((counts, lane))
        })
    }

    /// Inserts in one transaction. Explicit scopes move existing entries to the front.
    /// Bulk scopes retain existing entries and rank only the new ones.
    pub fn enqueue_loudness(
        &self,
        scope: LoudnessEnqueue,
        priority: Vec<TrackId>,
        exclude_tags: bool,
    ) -> Result<bool> {
        self.enqueue_loudness_with_consent(scope, priority, exclude_tags, None)
            .map(|result| result.changed)
    }

    /// Enqueue and persist consent in one transaction if user work starts a fresh lane.
    pub fn enqueue_loudness_with_consent(
        &self,
        scope: LoudnessEnqueue,
        priority: Vec<TrackId>,
        exclude_tags: bool,
        consent: Option<LoudnessOverrides>,
    ) -> Result<LoudnessEnqueueResult> {
        self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            let import_pause = match scope {
                LoudnessEnqueue::ImportPaused(reason, overrides) => Some((reason, overrides)),
                _ => None,
            };
            // Snapshot the full current set under the same writer transaction
            // that inserts the queue entries. Repeat requests skip active retries.
            let explicit_tracks = |input| (
                "JOIN (SELECT value,min(key) AS key FROM json_each(?1) GROUP BY value) j ON t.id=j.value",
                "1", "j.key", input, true, "user",
            );
            let (join, filter, order, input, front, origin) = match scope {
                LoudnessEnqueue::Tracks(tracks) => explicit_tracks(track_json(&tracks)),
                LoudnessEnqueue::RetryFailed => {
                    let ids = tx.query_row(&format!(
                        "SELECT json_group_array(f.track_id ORDER BY f.track_id)
                         FROM track_loudness_failure f JOIN tracks t ON t.id=f.track_id
                         JOIN roots r ON r.id=t.root_id LEFT JOIN loudness_queue q ON q.track_id=t.id
                         WHERE {AVAILABLE} AND f.version={VERSION} AND q.retry_version IS NOT f.version"
                    ), [], |r| r.get::<_, String>(0))?;
                    explicit_tracks(ids)
                }
                LoudnessEnqueue::Album(album) => (
                    "", "t.album_key=?1", "t.disc_no,t.track_no,t.id",
                    album.as_str().to_owned(), true, "user",
                ),
                LoudnessEnqueue::AllPending => (
                    "", "1", "q.key IS NULL,q.key,t.added_at DESC,t.id DESC",
                    String::new(), false, "user",
                ),
                LoudnessEnqueue::Import | LoudnessEnqueue::ImportPaused(..) => (
                    "JOIN loudness_import i ON i.track_id=t.id", "1",
                    "q.key IS NULL,q.key,t.added_at DESC,t.id DESC", String::new(), false, "import",
                ),
                LoudnessEnqueue::DiscardImport => {
                    // Ignore ordinary imports under Off/Smart, but keep the
                    // upgrade signal until a new analyser can process it.
                    let retry = automatic_retry();
                    tx.execute(&format!(
                        "DELETE FROM loudness_import WHERE NOT EXISTS (
                            SELECT 1 FROM track_loudness_failure f
                            WHERE f.track_id=loudness_import.track_id AND {retry})"
                    ), [])?;
                    tx.commit()?;
                    return Ok(LoudnessEnqueueResult::default());
                }
            };
            let base = if front {
                "(SELECT coalesce(min(sequence),0) FROM loudness_queue)-count(*) OVER ()-1"
            } else {
                "(SELECT coalesce(max(sequence),0) FROM loudness_queue)"
            };
            // Track/root removal can empty the queue outside of the scheduler.
            // Start the next batch without any progress from the previous one.
            tx.execute(
                "DELETE FROM meta WHERE key='loudness_lane_done' AND NOT EXISTS (SELECT 1 FROM loudness_queue)",
                [],
            )?;
            let fresh: bool = tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM loudness_queue)", [], |r| r.get(0),
            )?;
            let can_resume = consent.is_some() && origin == "user" && tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM loudness_queue)
                     AND NOT EXISTS(SELECT 1 FROM loudness_lane WHERE pause_reason='user')",
                [], |row| row.get::<_, bool>(0),
            )?;
            // The previous outcome stays visible. Only its queue row identifies
            // it as an outstanding retry, across pauses and process restarts.
            let eligible = if front {
                "1".to_owned()
            } else if origin == "import" {
                automatic_retry()
            } else {
                "0".to_owned()
            };
            let retried = if front {
                tx.prepare(&format!(
                    "SELECT f.track_id FROM track_loudness_failure f
                     JOIN tracks t ON t.id=f.track_id JOIN roots r ON r.id=t.root_id {join}
                     LEFT JOIN loudness_queue q ON q.track_id=t.id
                     WHERE {AVAILABLE} AND ({filter}) AND q.retry_version IS NOT f.version"
                ))?.query_map([&input], |r| Ok(TrackId(r.get(0)?)))?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                vec![]
            };
            let changed = tx.execute(&format!(
                "INSERT INTO loudness_queue(track_id,sequence,origin,retry_version)
                 SELECT t.id,{base}+row_number() OVER (ORDER BY {order}),?3,f.version
                 FROM tracks t JOIN roots r ON r.id=t.root_id {join}
                 LEFT JOIN json_each(?2) q ON q.value=t.id
                 LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                 LEFT JOIN track_loudness_failure f ON f.track_id=t.id
                 WHERE {AVAILABLE} AND ({COMPLETE}) IS NOT TRUE AND ({filter})
                 AND ((f.track_id IS NULL AND (NOT ?4 OR NOT ({TAGGED}))) OR ({eligible}))
                 AND ?1 IS NOT NULL
                 ON CONFLICT(track_id) DO UPDATE SET sequence=excluded.sequence,origin=excluded.origin,
                     retry_version=excluded.retry_version WHERE ?5 OR excluded.retry_version IS NOT NULL",
            ), params![input, track_json(&priority), origin, exclude_tags && !front, front])? != 0;
            if !retried.is_empty() {
                // A failed decode may have used a bad checkpoint.
                tx.execute(
                    "DELETE FROM track_loudness_partial WHERE track_id IN (SELECT value FROM json_each(?1))",
                    [track_json(&retried)],
                )?;
            }
            if fresh && changed {
                // A concurrent status read must never observe newly imported
                // work without the device pause that applies to it.
                if let Some((reason, overrides)) = import_pause
                    && !tx.query_row("SELECT EXISTS(SELECT 1 FROM loudness_lane WHERE \
                        pause_reason='user')", [], |r| r.get::<_, bool>(0))? {
                    write_pause(&tx, Some(reason), overrides)?;
                }
                tx.execute("DELETE FROM meta WHERE key='loudness_lane_deferred'", [])?;
            }
            if origin == "import" {
                tx.execute("DELETE FROM loudness_import", [])?;
            }
            let consent = consent.filter(|_| can_resume && changed);
            if let Some(overrides) = consent {
                write_pause(&tx, None, overrides)?;
            }
            tx.commit()?;
            Ok(LoudnessEnqueueResult { changed, resumed: consent.is_some(), retried })
        })
    }

    pub fn loudness_lane(&self) -> Result<LoudnessLane> {
        self.inner().pool.read(read_lane)
    }

    /// Read all origins in queue order. No eligibility predicate may hide
    /// a pending item from the scheduler, including a pending metadata refresh.
    pub fn loudness_queue_entries(&self) -> Result<Vec<LoudnessQueueEntry>> {
        self.inner().pool.read(|conn| {
            let mut query = conn.prepare_cached(&format!(
                "SELECT q.track_id,{VERSION},({AVAILABLE}),t.root_id,q.origin='user',
                        b.attempts,b.retry_at_ms,b.rescan,b.awaiting_metadata
                 FROM loudness_queue q CROSS JOIN tracks t ON t.id=q.track_id
                 CROSS JOIN roots r ON r.id=t.root_id
                 LEFT JOIN loudness_queue_retry b ON b.track_id=q.track_id AND b.version={VERSION}
                 ORDER BY q.sequence,q.track_id"
            ))?;
            let mut released = std::collections::HashMap::new();
            Ok(query
                .query_map([], |row| {
                    let root = crate::RootId(row.get(3)?);
                    Ok(LoudnessQueueEntry {
                        root,
                        track: TrackId(row.get(0)?),
                        version: row.get(1)?,
                        ready: row.get(2)?,
                        released: *released
                            .entry(root)
                            .or_insert_with(|| self.root_released(root)),
                        user: row.get(4)?,
                        retry: match row.get(5)? {
                            Some(attempts) => Some(LoudnessRetry {
                                attempts,
                                retry_at_ms: row.get(6)?,
                                rescan: row.get(7)?,
                                awaiting_metadata: row.get(8)?,
                            }),
                            None => None,
                        },
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Recheck access before spending a manual attempt. A provider's explicit
    /// grant loss is authoritative even if the host has already regained access.
    /// A late result must never suspend a different version's root.
    pub fn loudness_wait_for_access(
        &self,
        track: TrackId,
        version: &str,
        denied: bool,
    ) -> Result<bool> {
        let row = self.inner().pool.read(|conn| {
            let mut query = conn.prepare_cached(&format!(
                "SELECT t.root_id,r.path FROM loudness_queue q JOIN tracks t ON t.id=q.track_id
                 JOIN roots r ON r.id=t.root_id WHERE q.track_id=?1 AND {VERSION}=?2"
            ))?;
            Ok(query
                .query_row(params![track.0, version], |row| {
                    Ok((crate::RootId(row.get(0)?), row.get::<_, String>(1)?))
                })
                .optional()?)
        })?;
        let Some((root, path)) = row else {
            return Ok(true);
        };
        if self.root_released(root) {
            return Ok(true);
        }
        if let Some(grants) = self.inner().storage.files.granted_roots()
            && (denied || !grants.contains(std::path::Path::new(&path)))
        {
            self.inner().file_access.await_grant(root);
            return Ok(true);
        }
        // The host may have started draining during the grant query.
        Ok(self.root_released(root))
    }

    /// Compare the version again on the writer. Return entries that lost
    /// access while waiting for the writer so their cached attempts can be
    /// discarded and restored from the unchanged durable budget.
    pub fn save_loudness_retries(
        &self,
        retries: Vec<(TrackId, String, LoudnessRetry)>,
    ) -> Result<Vec<TrackId>> {
        let access = self.inner().file_access.clone();
        self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            let mut suspended = vec![];
            {
                let mut save = tx.prepare(&format!(
                    "INSERT INTO loudness_queue_retry
                     SELECT q.track_id,?2,?3,?4,?5,?6 FROM loudness_queue q
                     JOIN tracks t ON t.id=q.track_id WHERE q.track_id=?1 AND {VERSION}=?2
                     ON CONFLICT(track_id,version) DO UPDATE SET
                       attempts=excluded.attempts,retry_at_ms=excluded.retry_at_ms,
                       rescan=excluded.rescan,awaiting_metadata=excluded.awaiting_metadata
                     WHERE excluded.attempts>=loudness_queue_retry.attempts"
                ))?;
                for (id, version, retry) in retries {
                    if retry_suspended(&tx, &access, id)? {
                        suspended.push(id);
                        continue;
                    }
                    save.execute(params![
                        id.0,
                        version,
                        retry.attempts,
                        retry.retry_at_ms,
                        retry.rescan,
                        retry.awaiting_metadata
                    ])?;
                }
            }
            tx.commit()?;
            Ok(suspended)
        })
    }

    /// Reserve before dispatch so Android service recreation cannot restart
    /// the rolling window or start another scan for the same stable conflict.
    pub fn reserve_loudness_rescan(
        &self,
        id: TrackId,
        version: String,
        now_ms: i64,
        since_ms: i64,
        limit: u32,
    ) -> Result<bool> {
        self.inner().writer.run_data(move |conn| {
            let retry = automatic_retry();
            Ok(conn.execute(
                &format!(
                    "INSERT INTO loudness_auto_rescan
                 SELECT t.id,?2,?3 FROM tracks t JOIN roots r ON r.id=t.root_id
                 LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                 WHERE t.id=?1 AND {AVAILABLE} AND {VERSION}=?2
                   AND NOT EXISTS(SELECT 1 FROM track_loudness_failure f WHERE f.track_id=t.id AND NOT ({retry}))
                   AND ({COMPLETE}) IS NOT TRUE
                   AND (SELECT count(*) FROM loudness_auto_rescan WHERE requested_ms>?4)<?5
                 ON CONFLICT DO NOTHING"
                ),
                params![id.0, version, now_ms, since_ms, limit],
            )? == 1)
        })
    }

    pub fn pause_loudness_lane(
        &self,
        reason: Option<&'static str>,
        overrides: LoudnessOverrides,
    ) -> Result<()> {
        self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            write_pause(&tx, reason, overrides)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn clear_loudness_lane(&self) -> Result<bool> {
        self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute("DELETE FROM loudness_queue", [])? != 0;
            let reset = tx.execute(
                "DELETE FROM meta WHERE key IN ('loudness_lane_done','loudness_lane_deferred')",
                [],
            )?;
            tx.commit()?;
            Ok(changed || reset > 0)
        })
    }

    /// Reconcile completed entries when the manual lane is active. Paused entries
    /// retain their order until resume, even if a different lane measured them.
    /// Returns the final processed count only when this call drains the queue.
    pub fn reconcile_loudness_lane(&self, track: Option<TrackId>) -> Result<Option<u64>> {
        self.settle_loudness_lane(track, vec![])
            .map(|(_, finished)| finished)
    }

    /// Consume current results first. Expired transient attempts are accounted
    /// for only if the queued source still has exactly the attempted version.
    /// This does not change gain data, failures, checkpoints or import policy.
    pub fn settle_loudness_lane(
        &self,
        track: Option<TrackId>,
        expired: Vec<(TrackId, String)>,
    ) -> Result<(LoudnessLane, Option<u64>)> {
        let access = self.inner().file_access.clone();
        self.inner().writer.run(move |conn| {
            let filter = if track.is_some() {
                "AND q.track_id=?1"
            } else {
                "AND ?1 IS NULL"
            };
            let tx = conn.transaction()?;
            let completed = tx.execute(
                &format!(
                    "DELETE FROM loudness_queue WHERE track_id IN (
                    SELECT t.id FROM loudness_queue q CROSS JOIN tracks t ON t.id=q.track_id
                    LEFT JOIN track_loudness l ON l.track_id=t.id
                    LEFT JOIN track_loudness_failure f ON f.track_id=t.id
                    WHERE (({COMPLETE} AND l.version={VERSION}) OR (f.version={VERSION} AND q.retry_version IS NOT f.version)) {filter})",
                ),
                [track.map(|t| t.0)],
            )?;
            let mut deferred = 0;
            if !expired.is_empty() {
                let mut delete = tx.prepare(&format!(
                    "DELETE FROM loudness_queue WHERE track_id=?1 AND
                     EXISTS (SELECT 1 FROM tracks t WHERE t.id=?1 AND {VERSION}=?2)"
                ))?;
                for (id, version) in expired {
                    if !retry_suspended(&tx, &access, id)? {
                        deferred += delete.execute(params![id.0, version])?;
                    }
                }
                if deferred > 0 {
                    tx.execute(
                        "INSERT INTO meta(key,value) VALUES('loudness_lane_deferred',?1)
                         ON CONFLICT(key) DO UPDATE SET value=value+excluded.value",
                        [deferred as i64],
                    )?;
                }
            }
            let completed = completed + deferred;
            let mut finished = None;
            if completed > 0 {
                tx.execute(
                    "INSERT INTO meta(key,value) VALUES('loudness_lane_done',?1)
                     ON CONFLICT(key) DO UPDATE SET value=value+excluded.value",
                    [completed as i64],
                )?;
                finished = tx
                    .query_row(
                        "DELETE FROM meta WHERE key='loudness_lane_done'
                     AND NOT EXISTS (SELECT 1 FROM loudness_queue) RETURNING value",
                        [],
                        |r| Ok(r.get::<_, i64>(0)? as u64),
                    )
                    .optional()?;
            }
            // Capture the final batch before another writer can enqueue or clear.
            let lane = read_lane(&tx)?;
            tx.commit()?;
            Ok((lane, finished))
        })
    }

    /// Keep a usable gain for playback while scheduling repair of corrupt statistics.
    pub fn repair_loudness_statistics(&self, track: TrackId, statistics: Vec<u8>) -> Result<bool> {
        self.inner().writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "UPDATE track_loudness SET statistics=NULL WHERE track_id=?1 AND statistics=?2",
                params![track.0, statistics],
            )? > 0;
            if changed {
                tx.execute(
                    "INSERT INTO loudness_import VALUES(?1) ON CONFLICT DO NOTHING",
                    [track.0],
                )?;
            }
            tx.commit()?;
            Ok(changed)
        })
    }

    /// Complete albums with an invalidated/missing aggregate, for root, tag and scan edits.
    pub fn loudness_albums_to_rebuild(&self, after: &str, limit: usize) -> Result<Vec<AlbumKey>> {
        self.inner().pool.read(|conn| {
            Ok(conn.prepare(&format!(
                "SELECT a.album_key FROM albums a
                 WHERE a.album_key>?1 AND NOT EXISTS
                       (SELECT 1 FROM album_loudness al WHERE al.album_key=a.album_key)
                 AND NOT EXISTS (
                     SELECT 1 FROM tracks t LEFT JOIN track_loudness l ON l.track_id=t.id AND l.version={VERSION}
                     WHERE t.album_key=a.album_key AND t.available=1 AND t.hidden=0 AND ({COMPLETE}) IS NOT TRUE)
                 ORDER BY a.album_key LIMIT ?2",
            ))?.query_map(params![after, limit.min(128) as i64], |r| r.get(0).map(AlbumKey))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
}

// Decoder diagnostics are normally static messages. Reject a whole message
// with path/URI syntax rather than leaking trailing words of a spaced path.
fn failure_detail(raw: &str, fallback: &str) -> String {
    if raw.contains(['/', '\\', '%'])
        || raw.split_whitespace().any(|word| {
            word.split_once(':')
                .is_some_and(|(_, rest)| !rest.is_empty())
                || word.trim_end_matches('.').contains('.')
        })
    {
        return fallback.to_owned();
    }
    let mut clean = raw
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    clean.truncate(clean.floor_char_boundary(200));
    if clean.is_empty() {
        fallback.to_owned()
    } else {
        clean
    }
}

fn retry_suspended(
    conn: &Connection,
    access: &crate::lease::FileAccess,
    id: TrackId,
) -> Result<bool> {
    let root = conn
        .prepare_cached("SELECT root_id FROM tracks WHERE id=?1")?
        .query_row([id.0], |row| Ok(crate::RootId(row.get(0)?)))
        .optional()?;
    Ok(root.is_some_and(|root| access.released(root)))
}

fn read_lane(conn: &Connection) -> Result<LoudnessLane> {
    Ok(conn.query_row(
        "WITH queue AS (SELECT count(*) AS remaining FROM loudness_queue)
         SELECT remaining,
                CASE WHEN remaining>0 THEN COALESCE((SELECT value FROM meta WHERE key='loudness_lane_done'),0) ELSE 0 END,
                (SELECT pause_reason FROM loudness_lane WHERE id=1),
                COALESCE((SELECT saver_override FROM loudness_lane WHERE id=1),0),
                COALESCE((SELECT value FROM meta WHERE key='loudness_thermal_override'),0),
                remaining>0 AND NOT EXISTS(
                    SELECT 1 FROM loudness_queue q CROSS JOIN tracks t ON t.id=q.track_id
                    WHERE t.available=1),
                COALESCE((SELECT value FROM meta WHERE key='loudness_lane_deferred'),0)
         FROM queue",
        [],
        |r| Ok(LoudnessLane {
            remaining: r.get::<_, i64>(0)? as u64,
            awaiting_access: r.get(5)?,
            deferred: r.get::<_, i64>(6)? as u64,
            done: r.get::<_, i64>(1)? as u64,
            pause_reason: r.get(2)?,
            overrides: LoudnessOverrides {
                saver: r.get(3)?,
                thermal: r.get(4)?,
            },
        }),
    )?)
}

fn write_pause(
    conn: &Connection,
    reason: Option<&str>,
    overrides: LoudnessOverrides,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO loudness_lane VALUES(1,?1,?2)",
        params![reason, overrides.saver],
    )?;
    conn.execute(
        "INSERT INTO meta(key,value) VALUES('loudness_thermal_override',?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [overrides.thermal],
    )?;
    Ok(())
}

fn sql_frame(frame: Option<u64>) -> Result<Option<i64>> {
    frame.map(i64::try_from).transpose().map_err(|_| {
        LibraryError::invalid(
            crate::Invalid::OutOfRange,
            "loudness frame exceeds SQLite integer range",
        )
    })
}

fn track_json(tracks: &[TrackId]) -> String {
    // IDs have an infallible JSON representation.
    serde_json::to_string(&tracks.iter().map(|t| t.0).collect::<Vec<_>>()).unwrap()
}
