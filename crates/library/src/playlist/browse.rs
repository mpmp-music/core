use super::*;

// ---- reads ---

/// How long the summary data of a smart playlist whose query is relative to the current time
/// ([`Value::DaysAgo`]) stay cached for listings ([`summaries`], [`summary`]); a page of
/// such a playlist always counts afresh, so its total matches its rows.
const RELATIVE_STATS_TTL: Duration = Duration::from_secs(60);

/// Bound the ordered prefix used for smart playlist artwork. An arbitrary sort can still
/// inspect the whole library, so cache the resulting covers alongside the count.
const SMART_COVER_SCAN_LIMIT: u64 = 256;

/// Cached count, duration and artwork for playlist listings. An entry is valid while the
/// playlist revision and library data version match.
pub(crate) struct PlaylistStatsCache {
    /// Bumped by the writer after every committed change to tracks, statistics or user
    /// data.
    data_version: Arc<AtomicU64>,
    entries: Mutex<HashMap<PlaylistId, CachedStats>>,
}

struct CachedStats {
    revision: u64,
    data_version: u64,
    /// Set for queries relative to the current time: when the entry stops being valid.
    expires: Option<Instant>,
    stats: PlaylistStats,
}

#[derive(Clone, Default)]
struct PlaylistStats {
    count: u64,
    duration_ms: u64,
    cover_tracks: Vec<TrackId>,
}

impl PlaylistStatsCache {
    pub fn new(data_version: Arc<AtomicU64>) -> Self {
        Self {
            data_version,
            entries: Mutex::default(),
        }
    }

    /// The cache as of now. Take it before the read transaction starts, so a result is never
    /// filed under a newer data version than the snapshot it was computed from.
    pub fn at_current_version(&self) -> StatsSnapshot<'_> {
        StatsSnapshot {
            cache: self,
            data_version: self.data_version.load(Ordering::Acquire),
        }
    }
}

/// [`PlaylistStatsCache`] at one data version.
pub(crate) struct StatsSnapshot<'a> {
    cache: &'a PlaylistStatsCache,
    data_version: u64,
}

impl StatsSnapshot<'_> {
    fn get(
        &self,
        p: &Stored,
        relative: bool,
        read: impl FnOnce() -> Result<PlaylistStats>,
    ) -> Result<PlaylistStats> {
        let lock = || self.cache.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = lock().get(&p.id)
            && c.revision == p.revision
            && c.data_version == self.data_version
            && c.expires.is_none_or(|at| Instant::now() < at)
        {
            return Ok(c.stats.clone());
        }
        let expires = relative.then(|| Instant::now() + RELATIVE_STATS_TTL);
        let stats = read()?;
        let mut entries = lock();
        if entries.len() >= 4096 {
            // Purged playlists leave entries behind, so bound the cache size.
            entries.clear();
        }
        entries.insert(
            p.id,
            CachedStats {
                revision: p.revision,
                data_version: self.data_version,
                expires,
                stats: stats.clone(),
            },
        );
        Ok(stats)
    }
}

fn read_smart_stats(conn: &Connection, p: &Stored, query: &TrackQuery) -> Result<PlaylistStats> {
    let (count, duration_ms) =
        track_query::count_and_duration(conn, query, p.limit.map(u64::from))?;
    let cover_tracks = if count == 0 {
        Vec::new()
    } else {
        // The count already respects max_tracks.
        track_query::cover_tracks(conn, query, count.min(SMART_COVER_SCAN_LIMIT))?
    };
    Ok(PlaylistStats {
        count,
        duration_ms,
        cover_tracks,
    })
}

/// With `fresh`, pin relative times so the stats and a page read with the returned query
/// agree. Otherwise, use the cache.
fn smart_stats(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    p: &Stored,
    query: TrackQuery,
    fresh: bool,
) -> Result<(PlaylistStats, TrackQuery)> {
    let relative = track_query::is_relative(&query.filter);
    if fresh && relative {
        let pinned = track_query::pin_time(&query, now_ms());
        return Ok((read_smart_stats(conn, p, &pinned)?, pinned));
    }
    let value = stats.get(p, relative, || {
        let pinned = relative.then(|| track_query::pin_time(&query, now_ms()));
        read_smart_stats(conn, p, pinned.as_ref().unwrap_or(&query))
    })?;
    Ok((value, query))
}

fn manual_stats(conn: &Connection, id: PlaylistId) -> Result<PlaylistStats> {
    let (count, duration): (i64, i64) = conn
        .prepare_cached(
            "SELECT COUNT(*), COALESCE(SUM(t.duration_ms), 0)
             FROM playlist_items i LEFT JOIN tracks t ON t.id = i.track_id
             WHERE i.playlist_id = ?1",
        )?
        .query_row([id.0], |row| Ok((row.get(0)?, row.get(1)?)))?;
    if count == 0 {
        return Ok(PlaylistStats::default());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT t.id, t.album_key
         FROM playlist_items i JOIN tracks t ON t.id = i.track_id
         WHERE i.playlist_id = ?1 AND t.available = 1 AND (t.has_embedded_art OR t.has_folder_art)
         ORDER BY i.position",
    )?;
    Ok(PlaylistStats {
        count: count.max(0) as u64,
        duration_ms: duration.max(0) as u64,
        cover_tracks: reads::representative_covers(stmt.query([id.0])?)?,
    })
}

/// The summary of `p`, and for a smart playlist with a valid query the query to read its
/// tracks with (see [`smart_stats`]).
pub(super) fn summarize(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    p: Stored,
    fresh: bool,
) -> Result<(PlaylistSummary, Option<TrackQuery>)> {
    let (kind, stats, query_error, read) = if p.smart {
        match p.query() {
            Ok(query) => {
                let (stats, read) = smart_stats(conn, stats, &p, query.clone(), fresh)?;
                let kind = PlaylistKind::Smart {
                    query,
                    max_tracks: p.limit,
                };
                (kind, stats, None, Some(read))
            }
            Err(message) => {
                let kind = PlaylistKind::Smart {
                    query: TrackQuery::default(),
                    max_tracks: p.limit,
                };
                (kind, PlaylistStats::default(), Some(message), None)
            }
        }
    } else {
        let read = || manual_stats(conn, p.id);
        let value = if fresh {
            read()?
        } else {
            stats.get(&p, false, read)?
        };
        (PlaylistKind::Manual, value, None, None)
    };
    let summary = PlaylistSummary {
        id: p.id,
        name: p.name,
        kind,
        track_count: stats.count,
        duration_ms: stats.duration_ms,
        cover_tracks: stats.cover_tracks,
        revision: p.revision,
        created_at: p.created_at,
        updated_at: p.updated_at,
        deleted_at: p.deleted_at,
        query_error,
    };
    Ok((summary, read))
}

pub(crate) fn summaries(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    deleted: bool,
    page: Page,
) -> Result<(Vec<PlaylistSummary>, u64)> {
    let (cond, order) = if deleted {
        ("deleted_at IS NOT NULL", "deleted_at DESC, id DESC")
    } else {
        ("deleted_at IS NULL", "name_norm, id")
    };
    let rows: Vec<Stored> = conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM playlists WHERE {cond} ORDER BY {order} LIMIT ?1 OFFSET ?2"
        ))?
        .query_map(params![page.limit, page.offset], stored_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    let total: i64 = conn
        .prepare_cached(&format!("SELECT COUNT(*) FROM playlists WHERE {cond}"))?
        .query_row([], |row| row.get(0))?;
    let list = rows
        .into_iter()
        .map(|p| Ok(summarize(conn, stats, p, false)?.0))
        .collect::<Result<_>>()?;
    Ok((list, total.max(0) as u64))
}

pub(crate) fn summary(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    id: PlaylistId,
) -> Result<Option<PlaylistSummary>> {
    stored(conn, id)?
        .map(|p| Ok(summarize(conn, stats, p, false)?.0))
        .transpose()
}

/// A playlist's summary and a page of its entries, from one snapshot: the page's total is
/// the summary's `track_count`. `None` if the playlist is unknown or purged. A smart
/// playlist whose stored query is unusable lists no entries (`query_error` says why).
pub(crate) fn summary_and_items(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    id: PlaylistId,
    page: Page,
    tags: &[String],
) -> Result<Option<(PlaylistSummary, Vec<PlaylistEntry>)>> {
    let Some(p) = stored(conn, id)? else {
        return Ok(None);
    };
    let (smart, limit) = (p.smart, p.limit);
    let (summary, read) = summarize(conn, stats, p, true)?;
    let entries = match read {
        Some(query) => smart_entries(conn, limit, &query, page, tags)?,
        None if !smart => manual_entries(conn, id, page, tags)?,
        None => Vec::new(),
    };
    Ok(Some((summary, entries)))
}

/// The effective page of a smart playlist's query under its limit: `(offset, limit)`.
pub(super) fn limited(page: Page, limit: Option<u32>) -> Page {
    match limit {
        None => page,
        Some(limit) => Page::new(
            page.offset,
            page.limit.min(limit.saturating_sub(page.offset)),
        ),
    }
}

pub(crate) fn items(
    conn: &Connection,
    stats: &StatsSnapshot<'_>,
    id: PlaylistId,
    page: Page,
    tags: &[String],
) -> Result<(u64, Vec<PlaylistEntry>, u64)> {
    let p = stored(conn, id)?.ok_or_else(|| playlist_not_found(id))?;
    if p.smart {
        let Ok(query) = p.query() else {
            // An unusable stored query lists no tracks (its summary says why).
            return Ok((p.revision, Vec::new(), 0));
        };
        // The total is the playlist's count (cached unless relative to the time): the
        // query runs once, for the page.
        let (stats, query) = smart_stats(conn, stats, &p, query, true)?;
        let entries = smart_entries(conn, p.limit, &query, page, tags)?;
        return Ok((p.revision, entries, stats.count));
    }
    let total = item_count(conn, id)?.max(0) as u64;
    Ok((p.revision, manual_entries(conn, id, page, tags)?, total))
}

pub(crate) fn loudness_needed(conn: &Connection, id: PlaylistId) -> Result<bool> {
    let playlist = stored(conn, id)?.ok_or_else(|| playlist_not_found(id))?;
    if playlist.smart {
        // Match paging, including its limit and empty fallback for unusable queries.
        return match playlist.query() {
            Ok(query) => track_query::loudness_needed(conn, &query, playlist.limit),
            Err(_) => Ok(false),
        };
    }
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM playlist_items i
         JOIN track_gain_data g ON g.track_id=i.track_id
         WHERE i.playlist_id=?1 AND g.state='none'
             AND NOT EXISTS (SELECT 1 FROM track_loudness_failure f WHERE f.track_id=g.track_id))",
        )?
        .query_row([id.0], |row| row.get(0))?)
}

/// A page of a smart playlist's tracks under its limit.
fn smart_entries(
    conn: &Connection,
    limit: Option<u32>,
    query: &TrackQuery,
    page: Page,
    tags: &[String],
) -> Result<Vec<PlaylistEntry>> {
    let keys = tag_keys(tags)?;
    let page = limited(page, limit);
    let ids = track_query::ids(conn, query, u64::from(page.offset), u64::from(page.limit))?;
    Ok(reads::track_rows(conn, &ids, &keys)?
        .into_iter()
        .map(|row| PlaylistEntry { item: None, row })
        .collect())
}

fn tag_keys(tags: &[String]) -> Result<Vec<String>> {
    tags.iter().map(|k| track_query::tag_key(k)).collect()
}

/// A page of a manual playlist's items.
fn manual_entries(
    conn: &Connection,
    id: PlaylistId,
    page: Page,
    tags: &[String],
) -> Result<Vec<PlaylistEntry>> {
    let keys = tag_keys(tags)?;
    let page_items: Vec<(i64, i64)> = conn
        .prepare_cached(
            "SELECT id, track_id FROM playlist_items WHERE playlist_id = ?1
             ORDER BY position LIMIT ?2 OFFSET ?3",
        )?
        .query_map(params![id.0, page.limit, page.offset], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut unique = Vec::with_capacity(page_items.len());
    let mut seen = HashSet::with_capacity(page_items.len());
    for &(_, track) in &page_items {
        if seen.insert(track) {
            unique.push(TrackId(track));
        }
    }
    let rows: HashMap<TrackId, TrackRow> = reads::track_rows(conn, &unique, &keys)?
        .into_iter()
        .map(|row| (row.track.id, row))
        .collect();
    Ok(page_items
        .into_iter()
        .filter_map(|(item, track)| {
            // Every item has its track (tracks are never hard-deleted; see schema v3).
            rows.get(&TrackId(track)).map(|row| PlaylistEntry {
                item: Some(PlaylistItemId(item)),
                row: row.clone(),
            })
        })
        .collect())
}

/// Resolve tracks and the optional exact item's playable index in the caller's read
/// transaction. Both the revision and item belong to that same snapshot.
pub(crate) fn playback(
    conn: &Connection,
    id: PlaylistId,
    limit: usize,
    start_item: Option<PlaylistItemId>,
    expected_revision: Option<u64>,
) -> Result<(Vec<TrackId>, Option<usize>)> {
    let p = stored(conn, id)?.ok_or_else(|| playlist_not_found(id))?;
    check_revision(&p, expected_revision)?;
    let Some(item) = start_item else {
        return track_ids(conn, id, limit).map(|tracks| (tracks, None));
    };
    require_manual(&p)?;
    let rows = conn
        .prepare_cached(
            "SELECT i.id, i.track_id FROM playlist_items i JOIN tracks t ON t.id = i.track_id
         WHERE i.playlist_id = ?1 AND t.available = 1 ORDER BY i.position LIMIT ?2",
        )?
        .query_map(
            params![id.0, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| Ok((PlaylistItemId(row.get(0)?), TrackId(row.get(1)?))),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let index = rows
        .iter()
        .position(|(candidate, _)| *candidate == item)
        .ok_or_else(|| {
            LibraryError::not_found(
                NotFound::Item,
                format!("item {} is not playable in playlist {}", item.0, id.0),
            )
        })?;
    Ok((
        rows.into_iter().map(|(_, track)| track).collect(),
        Some(index),
    ))
}

/// Track ids to play, in order without unavailable ones, at most `limit`.
pub(crate) fn track_ids(conn: &Connection, id: PlaylistId, limit: usize) -> Result<Vec<TrackId>> {
    let p = stored(conn, id)?.ok_or_else(|| playlist_not_found(id))?;
    let limit = u64::try_from(limit).unwrap_or(u64::MAX);
    if !p.smart {
        return Ok(conn
            .prepare_cached(
                "SELECT i.track_id FROM playlist_items i JOIN tracks t ON t.id = i.track_id
                 WHERE i.playlist_id = ?1 AND t.available = 1
                 ORDER BY i.position LIMIT ?2",
            )?
            .query_map(
                params![id.0, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| Ok(TrackId(row.get(0)?)),
            )?
            .collect::<rusqlite::Result<_>>()?);
    }
    let mut query = p.query_or_error()?;
    if !track_query::mentions_available(&query.filter) {
        // Only available tracks match anyway.
        let limit = p.limit.map_or(limit, |l| limit.min(u64::from(l)));
        return track_query::ids(conn, &query, 0, limit);
    }
    match p.limit {
        // The playlist is the first `l` matches; unavailable ones are left out of those.
        Some(l) => {
            let ids = track_query::ids(conn, &query, 0, u64::from(l))?;
            let available: HashSet<TrackId> = reads::tracks(conn, &ids)?
                .into_iter()
                .filter(|t| t.available)
                .map(|t| t.id)
                .collect();
            Ok(ids
                .into_iter()
                .filter(|id| available.contains(id))
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .collect())
        }
        None => {
            query.filter = Filter::And {
                all: vec![
                    Filter::Compare {
                        field: Field::Available,
                        op: CompareOp::Eq,
                        value: Value::Bool(true),
                    },
                    query.filter,
                ],
            };
            track_query::ids(conn, &query, 0, limit)
        }
    }
}

/// One track of a playlist for export: root path, relative path, duration, artist, title.
pub(crate) struct ExportTrack {
    pub root: String,
    pub rel_path: String,
    pub duration_ms: Option<i64>,
    pub artist: Option<String>,
    pub title: Option<String>,
}

/// All tracks of a playlist in order (manual: every item, including unavailable tracks;
/// smart: the query's tracks under its limit).
pub(crate) fn export_tracks(conn: &Connection, id: PlaylistId) -> Result<Vec<ExportTrack>> {
    let p = stored(conn, id)?.ok_or_else(|| playlist_not_found(id))?;
    let read = |row: &rusqlite::Row<'_>| {
        Ok(ExportTrack {
            root: row.get(0)?,
            rel_path: row.get(1)?,
            duration_ms: row.get(2)?,
            artist: row.get(3)?,
            title: row.get(4)?,
        })
    };
    if !p.smart {
        return Ok(conn
            .prepare(
                "SELECT r.path, t.rel_path, t.duration_ms, t.artist, t.title
                 FROM playlist_items i JOIN tracks t ON t.id = i.track_id
                 JOIN roots r ON r.id = t.root_id
                 WHERE i.playlist_id = ?1 ORDER BY i.position",
            )?
            .query_map([id.0], read)?
            .collect::<rusqlite::Result<_>>()?);
    }
    let query = p.query_or_error()?;
    let ids = track_query::ids(conn, &query, 0, p.limit.map_or(u64::MAX, u64::from))?;
    let mut stmt = conn.prepare_cached(
        "SELECT r.path, t.rel_path, t.duration_ms, t.artist, t.title
         FROM tracks t JOIN roots r ON r.id = t.root_id WHERE t.id = ?1",
    )?;
    let mut tracks = Vec::with_capacity(ids.len());
    for track in ids {
        if let Some(row) = stmt.query_row([track.0], read).optional()? {
            tracks.push(row);
        }
    }
    Ok(tracks)
}
