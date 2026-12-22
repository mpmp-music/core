use super::*;

/// Where an artist stands in the search for pictures. The backlog counts these
/// states and a background lookup only starts for [`Self::Remaining`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtistPhotoState {
    WithPicture,
    Remaining,
    /// Interrupted a moment ago. Still remaining, but not to be asked yet.
    Waiting,
    NeedsChoice,
    NothingFound,
    Failed,
    Excluded,
}

#[derive(Default)]
pub struct ArtistPhotoBacklog {
    pub total: u32,
    pub with_picture: u32,
    pub needs_choice: u32,
    pub nothing_found: u32,
    pub failed: u32,
    pub excluded: u32,
    pub remaining: u32,
    pub next: Vec<String>,
    pub choices: Vec<String>,
}

impl ArtistEvidence {
    /// Whether a lookup without further input may run for a page with this choice.
    pub fn allows_lookup(&self, choice: &ArtistChoice) -> bool {
        match choice {
            ArtistChoice::Auto => self.automatic_lookup,
            ArtistChoice::Pin { .. } => !self.tags_pending && !self.member_tracks.is_empty(),
            _ => false,
        }
    }
}

impl Page {
    fn has_current_auto_photo(&self, conn: &Connection, roots: &str) -> Result<bool> {
        let stored = conn
            .prepare_cached(
                "SELECT 1 FROM metadata_cache WHERE kind='artist_image' AND subject=?1 AND provider='theaudiodb' LIMIT 1",
            )?
            .exists([&self.key])?;
        Ok(stored
            && match self.display_binding(conn, roots)? {
                Some((hash, tag)) => self.has_auto_photo(conn, &hash, tag)?,
                None => false,
            })
    }

    fn photo_state(
        &self,
        conn: &Connection,
        roots: &str,
        epoch: u64,
        now: i64,
    ) -> Result<ArtistPhotoState> {
        use ArtistPhotoState::*;
        let (choice, revision, _) = self.choice(conn)?;
        match &choice {
            ArtistChoice::Auto => {
                if self.has_current_auto_photo(conn, roots)? {
                    return Ok(WithPicture);
                }
            }
            ArtistChoice::Pin { .. } => {
                if self.pin_photo_asset(conn, &choice)?.is_some() {
                    return Ok(WithPicture);
                }
            }
            ArtistChoice::Custom { hash } => {
                let missing = conn
                    .prepare_cached(
                        "SELECT 1 FROM metadata_cache WHERE kind='artist_custom_missing' AND subject=?1",
                    )?
                    .exists([hash])?;
                return Ok(if !missing || self.has_current_auto_photo(conn, roots)? {
                    WithPicture
                } else {
                    Excluded
                });
            }
            ArtistChoice::Never | ArtistChoice::Review | ArtistChoice::AlbumCover { .. } => {
                return Ok(Excluded);
            }
        }
        let evidence = self.evidence(conn, roots, revision, epoch)?;
        if !evidence.allows_lookup(&choice) {
            return Ok(Excluded);
        }
        // One OR branch per kind would let SQLite use its multi-index OR plan, which
        // loses rows of this WITHOUT ROWID table once the planner has statistics.
        let last: Option<String> = conn
            .prepare_cached(
                "SELECT CASE WHEN kind='artist_lookup' THEN status ELSE kind END
                 FROM metadata_cache WHERE subject=?1 AND expires_at_ms>?4
                 AND kind IN ('artist_lookup','artist_failed','artist_retry','artist_evicted')
                 AND (kind='artist_evicted' OR input_hash=?2)
                 AND (kind<>'artist_lookup' OR (match_version=?3
                      AND provider IN ('musicbrainz','theaudiodb')))
                 ORDER BY CASE WHEN kind='artist_evicted' THEN 0 WHEN status='needs_choice' THEN 1
                      WHEN kind='artist_lookup' THEN 2 WHEN kind='artist_failed' THEN 3 ELSE 4 END LIMIT 1",
            )?
            .query_row(
                params![self.key, evidence.input_hash, lookup::RESULT_VERSION, now],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match last.as_deref() {
            None => Remaining,
            Some("artist_evicted") => Excluded,
            Some("artist_retry") => Waiting,
            Some("artist_failed") => Failed,
            Some("needs_choice") => NeedsChoice,
            Some(_) => NothingFound,
        })
    }
}

impl Library {
    pub fn artist_photo_state(
        &self,
        view: ArtistView,
        name: &str,
        now: i64,
    ) -> Result<ArtistPhotoState> {
        let roots = roots_json(&self.inner.file_access.blocked_roots());
        self.inner.pool.read(|conn| {
            let tx = conn.unchecked_transaction()?;
            Page::new(view, name).photo_state(&tx, &roots, self.inner.artist_images.epoch(), now)
        })
    }

    /// Read catalog and publication records in one snapshot. Binary reads and
    /// store reconciliation handle missing files outside this full-library query.
    pub fn artist_photo_backlog(
        &self,
        view: ArtistView,
        now: i64,
        next: u32,
        choice_offset: u32,
        choice_limit: u32,
        active: &HashSet<String>,
    ) -> Result<ArtistPhotoBacklog> {
        let roots = roots_json(&self.inner.file_access.blocked_roots());
        let epoch = self.inner.artist_images.epoch();
        self.inner.pool.read(|conn| {
            let tx = conn.unchecked_transaction()?;
            let sql = match view {
                ArtistView::AlbumGroup => {
                    "SELECT name FROM artists ORDER BY track_count DESC, artist_norm".to_owned()
                }
                ArtistView::Person => format!(
                    "SELECT name FROM ({} GROUP BY p.key) ORDER BY track_count DESC, name_norm",
                    crate::db::reads::PERSON_COUNTS
                ),
            };
            let mut list = tx.prepare_cached(&sql)?;
            let mut names = list.query([])?;
            let mut tally = ArtistPhotoBacklog::default();
            while let Some(row) = names.next()? {
                let name: String = row.get(0)?;
                let page = Page::new(view, &name);
                tally.total += 1;
                match page.photo_state(&tx, &roots, epoch, now)? {
                    ArtistPhotoState::WithPicture => tally.with_picture += 1,
                    ArtistPhotoState::Waiting => tally.remaining += 1,
                    ArtistPhotoState::Remaining => {
                        tally.remaining += 1;
                        if tally.next.len() < next as usize && !active.contains(&page.key) {
                            tally.next.push(name);
                        }
                    }
                    ArtistPhotoState::NeedsChoice => {
                        if tally.needs_choice >= choice_offset
                            && tally.choices.len() < choice_limit as usize
                        {
                            tally.choices.push(name);
                        }
                        tally.needs_choice += 1;
                    }
                    ArtistPhotoState::NothingFound => tally.nothing_found += 1,
                    ArtistPhotoState::Failed => tally.failed += 1,
                    ArtistPhotoState::Excluded => tally.excluded += 1,
                }
            }
            Ok(tally)
        })
    }
}
