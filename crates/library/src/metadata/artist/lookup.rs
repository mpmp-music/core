use super::*;
use std::sync::{Arc, Mutex, MutexGuard};

/// Cancellation and the final transaction share this guard.
#[derive(Clone, Default)]
pub struct ArtistPublication(Arc<Mutex<bool>>);

impl ArtistPublication {
    pub fn cancel(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }

    pub(super) fn lock(&self) -> Result<MutexGuard<'_, bool>> {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            Err(LibraryError::Cancelled)
        } else {
            Ok(guard)
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct ArtistIdentity {
    pub name: String,
    pub aliases: Vec<String>,
}

const ID: &str = "mb_commons";
pub(super) const RESULT_VERSION: u32 = 5;
const DAY: i64 = 86_400_000;

impl Library {
    pub fn artist_negative(
        &self,
        evidence: &ArtistEvidence,
        provider: &str,
        now: i64,
    ) -> Result<Option<String>> {
        self.inner.pool.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT status FROM metadata_cache WHERE kind='artist_lookup' AND subject=?1
                 AND provider=?2 AND input_hash=?3 AND match_version=?4 AND expires_at_ms>?5",
                )?
                .query_row(
                    params![
                        evidence.key,
                        provider,
                        evidence.input_hash,
                        RESULT_VERSION,
                        now
                    ],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    #[cfg(all(test, feature = "desktop-fs"))]
    pub(crate) fn artist_was_evicted(&self, evidence: &ArtistEvidence, now: i64) -> Result<bool> {
        self.inner.pool.read(|conn| {
            Ok(conn.prepare_cached(
                "SELECT 1 FROM metadata_cache WHERE kind='artist_evicted' AND subject=?1 AND expires_at_ms>?2"
            )?.exists(params![evidence.key, now])?)
        })
    }

    /// The caller has finished the job, including publication. Keep the retry
    /// history separate from the durable failures so a short pause is not a failure.
    pub fn record_artist_attempt(
        &self,
        evidence: &ArtistEvidence,
        source: &'static str,
        now: i64,
        retry: bool,
    ) -> Result<bool> {
        let evidence = evidence.clone();
        self.inner.writer.run(move |conn| {
            let tx = conn.transaction()?;
            let revision: Option<i64> = tx.query_row(
                "SELECT revision FROM metadata_choice WHERE kind='artist_image' AND subject=?1",
                [&evidence.key], |r| r.get(0),
            ).optional()?;
            if revision.unwrap_or_default() != evidence.choice_revision { return Ok(false); }
            let retries: u32 = tx.query_row(
                "SELECT max(coalesce(score,0)) FROM metadata_cache WHERE kind='artist_retry' AND subject=?1
                 AND input_hash=?2 AND fetched_at_ms>?3",
                params![evidence.key, evidence.input_hash, now.saturating_sub(DAY)],
                |r| r.get::<_, Option<u32>>(0),
            )?.unwrap_or_default();
            if retry && retries < 2 {
                tx.execute(
                    "DELETE FROM metadata_cache WHERE kind='artist_retry' AND subject=?1",
                    [&evidence.key],
                )?;
                tx.execute(
                    "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,score,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('artist_retry',?1,?2,?3,'1',1,'retry',?4,?5,?5,?6)",
                    params![evidence.key, source, evidence.input_hash, retries + 1, now,
                        now.saturating_add(2_000)],
                )?;
                tx.commit()?;
                return Ok(false);
            }
            let count: u32 = tx.query_row(
                "SELECT score FROM metadata_cache WHERE kind='artist_failed' AND subject=?1 AND provider=?2
                 AND input_hash=?3 AND fetched_at_ms>?4",
                params![evidence.key, source, evidence.input_hash, now.saturating_sub(90 * DAY)],
                |r| r.get(0),
            ).optional()?.unwrap_or_default();
            let days = (1_i64 << count.min(5)).min(30);
            tx.execute(
                "DELETE FROM metadata_cache WHERE subject=?1
                   AND kind IN ('artist_retry','artist_failed') AND (kind='artist_retry' OR provider=?2)",
                params![evidence.key, source],
            )?;
            tx.execute(
                "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,score,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 VALUES('artist_failed',?1,?2,?3,'1',1,'failed',?4,?5,?5,?6)",
                params![evidence.key, source, evidence.input_hash, count.saturating_add(1), now,
                    now.saturating_add(days * DAY)],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    pub fn artist_slot_missing(
        &self,
        evidence: &ArtistEvidence,
        slot: &str,
        now: i64,
    ) -> Result<bool> {
        self.inner.pool.read(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT 1 FROM metadata_cache WHERE kind='artist_slot_missing' AND subject=?1
                 AND provider='theaudiodb' AND input_hash=?2 AND expires_at_ms>?3",
                )?
                .exists(params![evidence.key, slot, now])?)
        })
    }

    pub fn remember_artist_slot_missing(
        &self,
        evidence: &ArtistEvidence,
        slot: String,
        now: i64,
        permit: ArtistPublication,
    ) -> Result<()> {
        let evidence = evidence.clone();
        self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            conn.execute(
                "INSERT OR REPLACE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 VALUES('artist_slot_missing',?1,'theaudiodb',?2,'1',1,'not_found',?3,?3,?4)",
                params![evidence.key, slot, now, now.saturating_add(30 * DAY)],
            )?;
            Ok(())
        })
    }

    /// Rebase deadlines that were written while the wall clock was ahead.
    /// Persist the shorter deadline so polling cannot keep extending it.
    pub fn cap_artist_cache_times(&self, now: i64) -> Result<()> {
        let ttl = format!(
            "CASE
            WHEN kind='artist_retry' THEN 2000
            WHEN kind='artist_failed' THEN min(30, 1 << max(0, min(5, coalesce(score,1)-1))) * {DAY}
            WHEN kind='artist_lookup' AND status='needs_choice' THEN {DAY}
            WHEN kind='artist_lookup' AND provider='musicbrainz' THEN 14 * {DAY}
            ELSE 30 * {DAY} END"
        );
        let filter = format!(
            "kind IN ('artist_lookup','artist_failed','artist_retry',\
            'artist_evicted','artist_slot_missing')
            AND expires_at_ms>?1 AND (fetched_at_ms>?1 OR expires_at_ms>?1+({ttl}))"
        );
        let needs_update = self.inner.pool.read(|conn| {
            Ok(conn
                .prepare_cached(&format!(
                    "SELECT 1 FROM metadata_cache WHERE {filter} LIMIT 1"
                ))?
                .exists([now])?)
        })?;
        if needs_update {
            self.inner.writer.run(move |conn| {
                conn.execute(&format!(
                    "UPDATE metadata_cache SET fetched_at_ms=min(fetched_at_ms,?1), expires_at_ms=min(expires_at_ms,?1+({ttl}))
                     WHERE {filter}"), [now])?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Cache an authoritative miss or retire a disproved asset under the same
    /// choice and evidence observed at lookup start. Pins remain as user intent.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_artist_source(
        &self,
        view: ArtistView,
        name: &str,
        evidence: &ArtistEvidence,
        now: i64,
        provider: &'static str,
        negative: Option<&str>,
        retire: Option<&ArtistAsset>,
        permit: ArtistPublication,
    ) -> Result<()> {
        let page = Page::new(view, name);
        let evidence = evidence.clone();
        let access = self.inner.file_access.clone();
        let retire = retire.cloned();
        let negative = negative.map(str::to_owned);
        let store = &self.inner.artist_images;
        let _lock = store.lock();
        if store.epoch() != evidence.cache_epoch {
            return Err(stale());
        }
        self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            let tx = conn.transaction()?;
            check_evidence(&tx, &page, &evidence, &access)?;
            if let Some(asset) = retire {
                tx.execute(
                    "DELETE FROM metadata_cache WHERE kind='artist_image' AND provider=?1 AND remote_id=?2 AND format=?3",
                    params![asset.provider, asset.remote_id, asset.revision],
                )?;
                tx.execute(
                    "DELETE FROM artist_assets WHERE provider=?1 AND remote_id=?2 AND revision=?3
                     AND NOT EXISTS(
                       SELECT 1 FROM metadata_choice m WHERE m.kind='artist_image' AND m.mode='pin'
                       AND m.provider=?1 AND m.remote_id=?2 AND m.pinned_version=?3)",
                    params![asset.provider, asset.remote_id, asset.revision],
                )?;
            }
            if let Some(status) = negative {
                tx.execute(
                    "DELETE FROM metadata_cache WHERE subject=?1
                     AND kind IN ('artist_retry','artist_failed') AND (kind='artist_retry' OR provider=?2)",
                    params![page.key, provider],
                )?;
                let ttl = if status == "needs_choice" {
                    DAY
                } else if provider == "theaudiodb" {
                    30 * DAY
                } else {
                    14 * DAY
                };
                tx.execute("DELETE FROM metadata_cache WHERE kind='artist_lookup' AND \
                    subject=?1 AND provider=?2", params![page.key, provider])?;
                tx.execute(
                    "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('artist_lookup',?1,?2,?3,'1',?4,?5,?6,?6,?7)",
                    params![page.key, provider, evidence.input_hash, RESULT_VERSION, status, now,
                        now.saturating_add(ttl)],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn legacy_artist_photo_binding(&self, evidence: &ArtistEvidence) -> Result<Option<String>> {
        self.inner.pool.read(|conn| {
            Ok(conn.prepare_cached(
            "SELECT remote_id FROM metadata_cache WHERE kind='artist_photo_binding' AND subject=?1
             AND provider='musicbrainz' AND input_hash=?2"
        )?.query_row(params![evidence.key, evidence.display_hash], |r| r.get(0)).optional()?)
        })
    }

    pub fn artist_was_rejected(&self, name: &str, mbid: &str) -> Result<bool> {
        let subject = crate::normalize(name);
        self.inner
            .pool
            .read(|conn| rejected_artist(conn, &subject, mbid))
    }

    pub fn artist_canonical_id(&self, id: &str) -> Result<Option<String>> {
        self.inner.pool.read(|conn| merged_artist(conn, id))
    }

    pub fn remember_artist_merge(
        &self,
        original: &str,
        canonical: &str,
        permit: ArtistPublication,
    ) -> Result<()> {
        let original = original.to_owned();
        let canonical = canonical.to_owned();
        self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            if !artist_tag_agrees(conn, &canonical, &original)? {
                conn.execute(
                    "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('artist_merge',?1,?2,'v1','1',1,'ready',?3,0,0,?4)
                     ON CONFLICT(kind,subject,provider,input_hash) DO UPDATE SET remote_id=excluded.remote_id",
                    params![original,ID,canonical,i64::MAX],
                )?;
            }
            Ok(())
        })
    }

    pub fn read_artist_identity(&self, mbid: &str, now: i64) -> Result<Option<ArtistIdentity>> {
        self.inner.pool.read(|conn| {
            let text: Option<String> = conn
                .prepare_cached(
                    "SELECT format FROM metadata_cache WHERE kind='artist_identity' AND subject=?1
                 AND provider=?2 AND input_hash='v1' AND expires_at_ms>?3",
                )?
                .query_row(params![mbid, ID, now], |r| r.get(0))
                .optional()?;
            Ok(text.and_then(|s| serde_json::from_str(&s).ok()))
        })
    }

    pub fn remember_artist_identity(
        &self,
        mbid: String,
        identity: ArtistIdentity,
        evidence: &ArtistEvidence,
        now: i64,
        permit: ArtistPublication,
    ) -> Result<()> {
        let data =
            serde_json::to_string(&identity).map_err(|e| LibraryError::Corrupt(e.to_string()))?;
        let _lock = self.inner.artist_images.lock();
        if self.inner.artist_images.epoch() != evidence.cache_epoch {
            return Err(stale());
        }
        self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            conn.execute(
                "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,format,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 VALUES('artist_identity',?1,?2,'v1','1',1,'ready',?3,?4,?4,?5)
                 ON CONFLICT(kind,subject,provider,input_hash) DO UPDATE SET format=excluded.format,
                   fetched_at_ms=excluded.fetched_at_ms,expires_at_ms=excluded.expires_at_ms",
                params![mbid, ID, data, now, now.saturating_add(90 * DAY)],
            )?;
            Ok(())
        })
    }

    pub fn read_artist_binding(
        &self,
        name: &str,
        album_keys: &str,
        now: i64,
    ) -> Result<Option<String>> {
        let subject = crate::normalize(name);
        let fingerprint = format!("{}:%", digest(album_keys.as_bytes()));
        self.inner.pool.read(|conn| {
            Ok(conn.prepare_cached(
                "SELECT CASE WHEN count(*)=1 THEN min(remote_id) END FROM metadata_cache
                 WHERE kind='artist_binding' AND subject=?1 AND provider=?2 AND input_hash LIKE ?3 AND expires_at_ms>?4",
            )?.query_row(params![subject, ID, fingerprint, now], |r| r.get(0))?)
        })
    }

    pub fn remember_artist_binding(
        &self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
        album_keys: &str,
        mbid: &str,
        evidence: &ArtistEvidence,
        now: i64,
        permit: ArtistPublication,
    ) -> Result<()> {
        let subjects = names
            .into_iter()
            .map(|name| crate::normalize(name.as_ref()))
            .collect::<std::collections::BTreeSet<_>>();
        let fingerprint = format!("{}:{mbid}", digest(album_keys.as_bytes()));
        let mbid = mbid.to_owned();
        let _lock = self.inner.artist_images.lock();
        if self.inner.artist_images.epoch() != evidence.cache_epoch {
            return Err(stale());
        }
        self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('artist_binding',?1,?2,?3,'1',2,'ready',?4,?5,?5,?6)
                     ON CONFLICT(kind,subject,provider,input_hash) DO UPDATE SET
                       fetched_at_ms=excluded.fetched_at_ms,expires_at_ms=excluded.expires_at_ms",
                )?;
                for subject in subjects {
                    stmt.execute(params![subject, ID, fingerprint, mbid, now,
                        now.saturating_add(90 * DAY)])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn fresh_artist_asset(
        &self,
        mbid: &str,
        provider: &str,
        now: i64,
    ) -> Result<Option<ArtistPhotoRef>> {
        self.inner.pool.read(|conn| {
            let row = conn.prepare_cached(&format!(
                "SELECT {ASSET_COLUMNS} FROM artist_assets a WHERE a.provider=?1 AND a.artist_mbid=?2
                 AND a.checked_at_ms>?3
                 AND EXISTS(SELECT 1 FROM metadata_cache c WHERE c.kind='artist_image'
                     AND c.provider=a.provider AND c.remote_id=a.remote_id AND c.format=a.revision
                     AND c.asset_hash=a.content_hash)
                 ORDER BY a.checked_at_ms DESC,a.remote_id,a.revision LIMIT 1"
            ))?
            .query_row(params![provider,mbid,now.saturating_sub(PHOTO_TTL_MS)], asset_row)
            .optional()?;
            Ok(row.and_then(|(asset, content_hash, checked_at_ms)| {
                let (width, height) = self.inner.artist_images.dimensions(&content_hash)?;
                Some(ArtistPhotoRef { asset, content_hash, checked_at_ms, width, height })
            }))
        })
    }

    pub fn adopt_artist_asset(
        &self,
        view: ArtistView,
        name: &str,
        evidence: &ArtistEvidence,
        photo: ArtistPhotoRef,
        now: i64,
        permit: ArtistPublication,
    ) -> Result<bool> {
        let page = Page::new(view, name);
        let evidence = evidence.clone();
        let access = self.inner.file_access.clone();
        let store = &self.inner.artist_images;
        let _lock = store.lock();
        if store.epoch() != evidence.cache_epoch || store.dimensions(&photo.content_hash).is_none()
        {
            return Ok(false);
        }
        let linked = self.inner.writer.run(move |conn| {
            let _guard = permit.lock()?;
            let tx = conn.transaction()?;
            check_evidence(&tx, &page, &evidence, &access)?;
            let (choice, _, _) = page.choice(&tx)?;
            let tag_agrees = match evidence.mbids.keys().next() {
                Some(id) => artist_tag_agrees(&tx, id, &photo.asset.artist_mbid)?,
                None => true,
            };
            if choice != ArtistChoice::Auto || !evidence.automatic_lookup
                || !tag_agrees || rejected_artist(&tx, &page.norm, &photo.asset.artist_mbid)?
                || photo.checked_at_ms <= now.saturating_sub(PHOTO_TTL_MS)
            {
                return Ok(false);
            }
            tx.execute("DELETE FROM metadata_cache WHERE kind IN ('artist_image',\
                'artist_lookup','artist_failed','artist_evicted') AND subject=?1 AND \
                provider=?2", params![page.key, photo.asset.provider])?;
            let rows = tx.execute(
                "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 SELECT 'artist_image',?1,provider,?2,'1',3,'ready',remote_id,revision,content_hash,checked_at_ms,?3,?4
                 FROM artist_assets WHERE provider=?5 AND remote_id=?6 AND revision=?7 AND content_hash=?8",
                params![page.key, evidence.display_hash, now,
                    photo.checked_at_ms.saturating_add(PHOTO_TTL_MS),
                    photo.asset.provider, photo.asset.remote_id, photo.asset.revision,
                    photo.content_hash],
            )?;
            if rows == 0 { return Ok(false); }
            tx.commit()?;
            Ok(true)
        })?;
        Ok(linked)
    }

    pub fn prepare_artist_preview(bytes: &[u8]) -> Result<CoverArt> {
        let (_, [_small, preview, _medium, _large]) =
            crate::cover::thumbnail::prepare_artist_photo(bytes)?;
        Ok(preview)
    }
}

fn check_evidence(
    conn: &Connection,
    page: &Page,
    evidence: &ArtistEvidence,
    access: &crate::lease::FileAccess,
) -> Result<()> {
    page.exists(conn)?;
    let (_, revision, _) = page.choice(conn)?;
    let current = page.evidence(
        conn,
        &roots_json(&access.blocked_roots()),
        revision,
        evidence.cache_epoch,
    )?;
    if current.choice_revision != evidence.choice_revision
        || current.key != evidence.key
        || current.input_hash != evidence.input_hash
        || current.member_tracks.is_empty()
    {
        return Err(stale());
    }
    Ok(())
}
