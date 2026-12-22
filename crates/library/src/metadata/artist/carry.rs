//! r59 moved hosts' artist pages from album groups to people. What the user and the
//! lookups settled for an album group carries over once to the person of the same name.
use super::*;

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_PERSON_CARRY: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

impl Library {
    /// Each part runs once, recorded by its own marker in `meta`, and copies only to a
    /// person page that has nothing of its own; the album-group pages keep theirs. The
    /// copies don't need the person's tracks, so a person that a backfill adds later
    /// finds them waiting. A failure leaves both markers unset for the next open.
    pub(crate) fn carry_group_pages_to_people(&self) -> Result<()> {
        let roots = roots_json(&self.inner.file_access.blocked_roots());
        let epoch = self.inner.artist_images.epoch();
        #[cfg(test)]
        let fail = FAIL_PERSON_CARRY.with(|fail| fail.get());
        #[cfg(not(test))]
        let fail = false;
        self.inner.writer.run(move |c| {
            let tx = c.transaction()?;
            let mark = |key: &str| -> Result<bool> {
                Ok(tx.execute("INSERT OR IGNORE INTO meta(key,value) VALUES(?1,1)", [key])? == 1)
            };
            let choices = mark("artist_person_choices_v1")?;
            let results = mark("artist_person_results_v1")?;
            if !choices && !results {
                return Ok(());
            }
            if fail {
                return Err(LibraryError::Corrupt("test fault".into()));
            }
            let names = tx
                .prepare(
                    "SELECT DISTINCT group_artist_norm FROM tracks WHERE group_artist_norm<>''",
                )?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for name in names {
                let group = Page::new(ArtistView::AlbumGroup, &name);
                let person = Page::new(ArtistView::Person, &name);
                if choices {
                    carry_choice(&tx, &group, &person)?;
                }
                if results {
                    carry_results(&tx, &group, &person, &roots, epoch)?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }
}

/// Explicit choices: pins, own pictures, album covers, "none" and "review".
fn carry_choice(tx: &Connection, group: &Page, person: &Page) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO metadata_choice(kind,subject,mode,revision,album_key,anchor_track,
            provider,remote_id,artist_mbid,qid,file_title,pinned_version,custom_hash)
         SELECT kind,?2,mode,1,album_key,anchor_track,provider,remote_id,artist_mbid,qid,
            file_title,pinned_version,custom_hash
         FROM metadata_choice WHERE kind='artist_image' AND subject=?1 AND mode<>'auto'",
    )?
    .execute(params![group.key, person.key])?;
    Ok(())
}

/// What automatic lookups found for an automatic page: the picture it shows, a miss or
/// an open question, and an old MusicBrainz binding. Without this a person would show
/// the album cover until a lookup ran, which needs the network and, for a picture
/// checked more than 30 days ago, a new download.
fn carry_results(
    tx: &Connection,
    group: &Page,
    person: &Page,
    roots: &str,
    epoch: u64,
) -> Result<()> {
    // Most pages have no result; they cost one indexed read in the open transaction.
    let found = tx
        .prepare_cached(
            "SELECT 1 FROM metadata_cache WHERE subject=?1
             AND kind IN ('artist_image','artist_lookup','artist_photo_binding') LIMIT 1",
        )?
        .exists([&group.key])?;
    if !found {
        return Ok(());
    }
    let (group_choice, group_revision, _) = group.choice(tx)?;
    let (person_choice, person_revision, _) = person.choice(tx)?;
    if group_choice != ArtistChoice::Auto || person_choice != ArtistChoice::Auto {
        return Ok(());
    }
    // As adopted pictures (match_version 3), they show without the group page's display
    // hash; a person whose tags name another MusicBrainz ID still won't show them. Only
    // the stored asset is required, not an available track: a root that is offline at
    // this one open must not lose the picture for good.
    tx.prepare_cached(
        "INSERT OR IGNORE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,
            match_version,status,remote_id,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
         SELECT c.kind,?2,c.provider,c.input_hash,c.provider_version,3,c.status,c.remote_id,c.format,
            c.asset_hash,c.fetched_at_ms,c.last_used_at_ms,c.expires_at_ms
         FROM metadata_cache c JOIN artist_assets a ON a.provider=c.provider AND a.remote_id=c.remote_id
            AND a.revision=c.format AND a.content_hash=c.asset_hash
         WHERE c.kind='artist_image' AND c.subject=?1 AND NOT EXISTS(
            SELECT 1 FROM metadata_cache p WHERE p.kind='artist_image' AND p.subject=?2)",
    )?
    .execute(params![group.key, person.key])?;
    // Misses and open questions hold for the evidence they were found with.
    let from = group.evidence(tx, roots, group_revision, epoch)?;
    let to = person.evidence(tx, roots, person_revision, epoch)?;
    tx.prepare_cached(
        "INSERT OR IGNORE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,
            match_version,status,remote_id,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
         SELECT kind,?2,provider,?4,provider_version,match_version,status,remote_id,format,asset_hash,
            fetched_at_ms,last_used_at_ms,expires_at_ms
         FROM metadata_cache WHERE kind='artist_lookup' AND subject=?1 AND input_hash=?3",
    )?
    .execute(params![group.key, person.key, from.input_hash, to.input_hash])?;
    tx.prepare_cached(
        "INSERT OR IGNORE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,
            match_version,status,remote_id,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
         SELECT kind,?2,provider,?4,provider_version,match_version,status,remote_id,format,asset_hash,
            fetched_at_ms,last_used_at_ms,expires_at_ms
         FROM metadata_cache WHERE kind='artist_photo_binding' AND subject=?1 AND input_hash=?3",
    )?
    .execute(params![group.key, person.key, from.display_hash, to.display_hash])?;
    Ok(())
}
