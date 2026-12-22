use super::*;

/// Validated, oriented and resized bytes. No source file information survives.
pub struct PreparedArtistImage {
    dimensions: (u32, u32),
    variants: [CoverArt; 4],
}

impl Library {
    pub fn prepare_custom_artist_image(bytes: &[u8]) -> Result<PreparedArtistImage> {
        let (dimensions, variants) = crate::cover::thumbnail::prepare_custom_artist_image(bytes)?;
        Ok(PreparedArtistImage {
            dimensions,
            variants,
        })
    }

    pub fn set_custom_artist_image(
        &self,
        view: ArtistView,
        name: &str,
        expected: i64,
        image: PreparedArtistImage,
    ) -> Result<Option<i64>> {
        let store = &self.inner.custom_artist_images;
        let _guard = store.lock();
        let mut hash = Sha256::new();
        for variant in &image.variants {
            hash.update(Sha256::digest(&variant.data));
        }
        let hash = format!("{:x}", hash.finalize());
        if !store.write(&hash, image.dimensions, &image.variants, None)? {
            return Err(LibraryError::CoverInput("image_too_large"));
        }
        let page = Page::new(view, name);
        let saved = self.inner.writer.run(move |conn| {
            let tx = conn.transaction()?;
            page.exists(&tx)?;
            let (current, revision, _) = page.choice(&tx)?;
            if revision != expected {
                return Err(stale());
            }
            let repaired = tx.execute(
                "DELETE FROM metadata_cache WHERE kind='artist_custom_missing' AND subject=?1",
                [&hash],
            )? != 0;
            let next = ArtistChoice::Custom { hash };
            if current == next && !repaired {
                return Ok(None);
            }
            write_choice(&tx, &page.key, revision, &next, None)?;
            tx.commit()?;
            Ok(Some(revision + 1))
        });
        let _ = self.sweep_custom_artist_images();
        saved
    }

    pub fn read_custom_artist_image(&self, hash: &str, max_edge: u32) -> Result<Option<CoverArt>> {
        let store = &self.inner.custom_artist_images;
        let _guard = store.lock();
        let image = store.read(hash, max_edge);
        if image.is_none() {
            store.invalidate(hash)?;
        }
        Ok(image)
    }

    /// The first discovery is reported through the artist's status. The marker
    /// keeps subsequent reads and backlog queries consistent across restarts.
    pub fn mark_custom_artist_image_missing(&self, hash: &str) -> Result<bool> {
        let store = &self.inner.custom_artist_images;
        let _guard = store.lock();
        if store.dimensions(hash).is_some() {
            return Ok(false);
        }
        let hash = hash.to_owned();
        self.inner.writer.run(move |conn| {
            Ok(conn.execute(
                "INSERT OR IGNORE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 VALUES('artist_custom_missing',?1,'custom','1','1',1,'missing',0,0,?2)",
                params![hash, i64::MAX],
            )? != 0)
        })
    }

    pub(crate) fn prune_custom_artist_images(&self) -> Result<()> {
        let _guard = self.inner.custom_artist_images.lock();
        self.sweep_custom_artist_images()
    }

    fn sweep_custom_artist_images(&self) -> Result<()> {
        let refs = self.inner.pool.read(|conn| {
            Ok(conn
                .prepare(
                    "SELECT custom_hash FROM metadata_choice WHERE kind='artist_image' AND \
                    mode='custom'",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?)
        })?;
        self.inner
            .custom_artist_images
            .sweep(&refs, &refs, false, None)?;
        Ok(())
    }
}
