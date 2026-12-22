use super::*;

impl Library {
    /// The worker read the rollback snapshot and calculated matches before
    /// entering the actor. Core holds the user mutation gate until commit.
    /// Automatic analysis and cache writes are independent of this gate.
    pub fn replace_backup<G: Send + 'static>(
        &self,
        data: Data,
        m: Matches,
        restore_id: i64,
        stage: impl FnOnce(&Matches, &HashMap<i64, i64>) -> Result<G> + Send + 'static,
    ) -> Result<G> {
        let scan = self
            .inner
            .scan_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if scan.busy() {
            return Err(LibraryError::Corrupt("scan_running".into()));
        }
        let _lock = self.inner.custom_artist_images.lock();
        let inner = self.inner.clone();
        self.inner.writer.run_data(move |c| {
            let _pages = Sequential::begin(c)?;
            let tx = c.unchecked_transaction()?;
            for picture in &data.pictures {
                picture.stage(&inner.custom_artist_images)?;
            }
            if !data.pictures.is_empty() {
                inner.custom_artist_images.sync_directory()?;
            }
            let lists = data.apply(&tx, &m)?;
            let result = stage(&m, &lists)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES('last_restore',?)",
                [restore_id],
            )?;
            tx.commit()?;
            Ok(result)
        })
    }
}
impl Data {
    fn apply(&self, c: &Connection, m: &Matches) -> Result<HashMap<i64, i64>> {
        // Only IDs witnessed in this database may be reused. Remember the
        // previous revision even if the playlist disappears in this restore,
        // so undo can re-establish its identity with a fresh revision.
        c.execute_batch(
            "INSERT OR REPLACE INTO meta(key,value)
            SELECT 'backup_playlist:'||id,revision FROM playlists WHERE deleted_at IS NULL",
        )?;
        // Trash is device-local. Old undo instructions must never target
        // replacement rows. Keep independent file recovery records.
        c.execute_batch("DELETE FROM track_user; DELETE FROM playlists WHERE deleted_at IS NULL;
            DELETE FROM play_events; DELETE FROM track_stats;
            DELETE FROM metadata_choice WHERE kind IN ('artist_image','lyrics');
            DELETE FROM metadata_cache WHERE kind IN ('artist_rejected','artist_custom_missing');
            DELETE FROM lyrics_offsets; INSERT INTO dirty_albums SELECT album_key FROM album_settings;
            DELETE FROM album_settings; DELETE FROM track_loudness; DELETE FROM album_loudness;
            WITH RECURSIVE obsolete(id) AS (
                SELECT id FROM actions WHERE kind IN ('set_loved','set_rating','set_album_work_grouping','history_clear','clear_history')
                   OR kind GLOB 'playlist_*'
                UNION SELECT a.id FROM actions a JOIN obsolete o ON a.undo_of=o.id
            ) DELETE FROM actions WHERE id IN (SELECT id FROM obsolete);")?;
        for (name, id) in &self.rejected {
            super::super::artist::remember_rejection(c, name, id)?;
        }
        let mut user =
            c.prepare_cached("INSERT INTO track_user(track_id,rating,loved) VALUES(?,?,?)")?;
        for (src, rating, loved) in &self.users {
            if let Some(id) = m.track(*src) {
                user.execute(params![id, rating, loved])?;
            }
        }
        let mut lists = HashMap::new();
        let mut item = c.prepare_cached(
            "INSERT INTO playlist_items(playlist_id,position,track_id) VALUES(?,?,?)",
        )?;
        for p in &self.playlists {
            let query = m.queries.get(&p.id);
            if p.query.is_some() && query.is_none() {
                continue;
            }
            let kind = if query.is_some() { "smart" } else { "manual" };
            let previous: Option<i64> = if m.same {
                c.query_row(
                    "SELECT max(value) FROM meta WHERE key='backup_playlist:'||?1
                    AND NOT EXISTS(SELECT 1 FROM playlists WHERE id=?1)",
                    [p.id],
                    |r| r.get(0),
                )?
            } else {
                None
            };
            let revision = previous.and_then(|n| n.checked_add(1));
            c.prepare_cached(
                "INSERT INTO playlists(id,revision,name,name_norm,kind,query_json,\
                item_limit,created_at,updated_at)
                VALUES(?,?,?,?,?,?,?,?,?)",
            )?
            .execute(params![
                revision.map(|_| p.id),
                revision.unwrap_or(0),
                p.name,
                normalize(&p.name),
                kind,
                query,
                p.limit,
                p.created,
                p.updated
            ])?;
            let id = c.last_insert_rowid();
            lists.insert(p.id, id);
            for (i, track) in p.items.iter().filter_map(|src| m.track(*src)).enumerate() {
                item.execute(params![id, i as i64, track])?;
            }
        }
        let mut event = c.prepare_cached(
            "INSERT INTO play_events(track_id,context,started_at,played_ms,ended_reason,origin)
             VALUES(?,?,?,?,?,?)",
        )?;
        let mut trashed =
            c.prepare("SELECT 1 FROM playlists WHERE id=? AND deleted_at IS NOT NULL")?;
        for p in &self.history {
            if let Some(id) = m.track(p.track) {
                let context = p.context.as_deref().and_then(|raw| {
                    if !raw.contains("\"playlist\"") && !raw.contains("\"album\"") {
                        return Some(raw.to_owned());
                    }
                    let mut value = serde_json::from_str::<serde_json::Value>(raw).ok()?;
                    match value.get("type")?.as_str()? {
                        "playlist" => {
                            let source = value["id"].as_i64()?;
                            // A trashed playlist stays in this library, so a
                            // play from it keeps its source after an undo.
                            let id = lists.get(&source).copied().or_else(|| {
                                let kept = m.same && trashed.exists([source]).unwrap_or(false);
                                kept.then_some(source)
                            })?;
                            value["id"] = id.into()
                        }
                        "album" => {
                            value["key"] = m.album(value["key"].as_str()?)?.to_owned().into()
                        }
                        _ => (),
                    }
                    Some(value.to_string())
                });
                event.execute(params![
                    id, context, p.started, p.played, p.reason, p.origin
                ])?;
            }
        }
        let mut stats = c.prepare_cached("INSERT INTO track_stats VALUES(?,?,?,?,?)")?;
        for (src, plays, skips, first, last) in &self.stats {
            if let Some(id) = m.track(*src) {
                stats.execute(params![
                    id,
                    (*plays).min(i32::MAX as u64) as u32,
                    (*skips).min(i32::MAX as u64) as u32,
                    first,
                    last
                ])?;
            }
        }
        let mut offset = c.prepare_cached("INSERT INTO lyrics_offsets VALUES(?,?)")?;
        for (src, delay) in &self.offsets {
            if let Some(id) = m.track(*src) {
                offset.execute(params![id, delay])?;
            }
        }
        let revision = crate::db::writer::now_ms();
        let mut choice = c.prepare_cached(
            "INSERT INTO metadata_choice(kind,subject,mode,provider,remote_id,artist_mbid,
             qid,file_title,pinned_version,custom_hash,album_key,anchor_track,revision)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for ch in &self.choices {
            let Some(subject) = m.subject(ch) else {
                continue;
            };
            let kind = if ch.kind == "lyrics" {
                "lyrics"
            } else {
                "artist_image"
            };
            let anchor = ch.anchor.and_then(|id| m.track(id));
            choice.execute(params![
                kind,
                subject,
                ch.mode,
                ch.provider,
                ch.remote_id,
                ch.mbid,
                ch.qid,
                ch.title,
                ch.pin,
                ch.custom,
                m.cover(ch),
                anchor,
                revision,
            ])?;
        }
        for (album, mode) in &m.settings {
            c.prepare_cached("INSERT INTO album_settings(album_key,work_grouping) VALUES(?,?)")?
                .execute(params![album, mode])?;
        }
        let roots = rows(c, "SELECT id,forced_encoding FROM roots", |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for (id, old) in roots {
            if !m.mapped_roots.contains(&id) {
                continue;
            }
            let next = m.encodings.get(&id);
            if old.as_ref() != next {
                c.execute(
                    "UPDATE roots SET forced_encoding=? WHERE id=?",
                    params![next, id],
                )?;
                c.execute(
                    "UPDATE tracks SET mtime_ms=-1,metadata_revision=metadata_revision+1 \
                    WHERE root_id=?",
                    [id],
                )?;
                crate::db::schema::request_rescan(c)?;
            }
        }
        c.execute(
            "INSERT INTO dirty_albums SELECT album_key FROM album_settings",
            [],
        )?;
        crate::db::schema::refresh_aggregates(c)?;
        self.measurements(c, m)?;
        // Restore only explicit analysis requests. Retry metadata and
        // automatic import jobs belong to this device and its file versions.
        c.execute_batch(
            "DELETE FROM loudness_queue WHERE origin='user';
            DELETE FROM meta WHERE key IN ('loudness_lane_done','loudness_lane_deferred');
            UPDATE loudness_lane SET pause_reason=NULL WHERE pause_reason='user';",
        )?;
        if self.loudness_paused {
            c.execute(
                "INSERT INTO loudness_lane VALUES(1,'user',0)
                ON CONFLICT(id) DO UPDATE SET pause_reason='user'",
                [],
            )?;
        }
        let mut enqueue = c.prepare_cached(
            "INSERT INTO loudness_queue(track_id,sequence,origin)
            VALUES(?,?,'user') ON CONFLICT(track_id) DO UPDATE SET
            sequence=excluded.sequence,origin='user',retry_version=NULL",
        )?;
        for (i, src) in self.manual_loudness.iter().enumerate() {
            if let Some(id) = m.track(*src) {
                enqueue.execute(params![id, i as i64 - self.manual_loudness.len() as i64])?;
            }
        }
        Ok(lists)
    }

    fn measurements(&self, c: &Connection, m: &Matches) -> Result<()> {
        let same = self.identical(m);
        let mut insert = c.prepare_cached(&format!(
            "INSERT INTO track_loudness(track_id,version,integrated_lufs,sample_peak,measured_at,statistics,analysis_incomplete)
             SELECT t.id,{VERSION},?,?,?,?,? FROM tracks t WHERE t.id=?"
        ))?;
        for l in &self.loudness {
            if same.contains(&l.track) {
                insert.execute(params![
                    l.lufs,
                    l.peak,
                    l.measured,
                    l.statistics()?,
                    l.incomplete,
                    m.tracks[&l.track].id
                ])?;
            }
        }
        let mut album = c.prepare_cached("INSERT INTO album_loudness VALUES(?,?,?,?)")?;
        for (key, lufs, peak, measured) in &m.album_gains {
            album.execute(params![key, lufs, peak, measured])?;
        }
        Ok(())
    }
}
