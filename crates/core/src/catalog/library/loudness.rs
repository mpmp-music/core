use super::*;

impl Loudness for Library {
    fn loudness_partial(
        &self,
        track: TrackId,
    ) -> Result<Option<mpmp_library::LoudnessPartial>, ContractError> {
        Library::loudness_partial(self, mpmp_library::TrackId(track.0)).map_err(library_error)
    }

    fn store_loudness_partial(
        &self,
        track: TrackId,
        partial: mpmp_library::LoudnessPartial,
    ) -> Result<bool, ContractError> {
        Library::store_loudness_partial(self, mpmp_library::TrackId(track.0), partial)
            .map_err(library_error)
    }

    fn discard_loudness_partial(
        &self,
        track: TrackId,
        saved: mpmp_library::LoudnessPartial,
    ) -> Result<(), ContractError> {
        Library::discard_loudness_partial(self, mpmp_library::TrackId(track.0), saved)
            .map_err(library_error)
    }

    fn store_loudness_failure(
        &self,
        track: TrackId,
        version: String,
        code: ErrorCode,
        detail: String,
    ) -> Result<bool, ContractError> {
        Library::store_loudness_failure_with_detail(
            self,
            mpmp_library::TrackId(track.0),
            version,
            code.as_str(),
            detail,
        )
        .map_err(library_error)
    }

    fn loudness_candidates(
        &self,
        source: mpmp_library::LoudnessCandidates<'_>,
        limit: usize,
        current: Option<TrackId>,
        exclude_tags: bool,
        deferred: &str,
    ) -> Result<Vec<TrackId>, ContractError> {
        Library::loudness_candidates(
            self,
            source,
            limit,
            current.map(|t| mpmp_library::TrackId(t.0)),
            exclude_tags,
            deferred,
        )
        .map_err(library_error)
        .map(|tracks| tracks.into_iter().map(|t| TrackId(t.0)).collect())
    }

    fn tracks_loudness_needed(&self, ids: &[TrackId]) -> Result<bool, ContractError> {
        Library::tracks_loudness_needed(self, &library_ids(ids)).map_err(library_error)
    }

    fn loudness_status(
        &self,
        exclude_tags: bool,
    ) -> Result<(mpmp_library::LoudnessCounts, mpmp_library::LoudnessLane), ContractError> {
        Library::loudness_status_for(self, exclude_tags).map_err(library_error)
    }

    fn enqueue_loudness(
        &self,
        scope: mpmp_library::LoudnessEnqueue,
        priority: Vec<TrackId>,
        exclude_tags: bool,
        consent: Option<mpmp_library::LoudnessOverrides>,
    ) -> Result<mpmp_library::LoudnessEnqueueResult, ContractError> {
        Library::enqueue_loudness_with_consent(
            self,
            scope,
            priority
                .into_iter()
                .map(|t| mpmp_library::TrackId(t.0))
                .collect(),
            exclude_tags,
            consent,
        )
        .map_err(library_error)
    }

    fn loudness_lane(&self) -> Result<mpmp_library::LoudnessLane, ContractError> {
        Library::loudness_lane(self).map_err(library_error)
    }

    fn pause_loudness_lane(
        &self,
        reason: Option<&'static str>,
        overrides: mpmp_library::LoudnessOverrides,
    ) -> Result<(), ContractError> {
        Library::pause_loudness_lane(self, reason, overrides).map_err(library_error)
    }

    fn clear_loudness_lane(&self) -> Result<bool, ContractError> {
        Library::clear_loudness_lane(self).map_err(library_error)
    }

    fn loudness_writes(&self) -> (u64, Option<TrackId>) {
        let (version, last) = Library::loudness_writes(self);
        (version, last.map(|id| TrackId(id.0)))
    }

    fn pending_root_grants(&self) -> bool {
        Library::pending_root_grants(self)
    }

    fn retry_root_grants(&self) -> Result<Vec<RootId>, ContractError> {
        Library::retry_root_grants(self)
            .map(|roots| roots.into_iter().map(|id| RootId(id.0)).collect())
            .map_err(library_error)
    }

    fn loudness_wait_for_access(
        &self,
        track: TrackId,
        version: &str,
        denied: bool,
    ) -> Result<bool, ContractError> {
        Library::loudness_wait_for_access(self, mpmp_library::TrackId(track.0), version, denied)
            .map_err(library_error)
    }

    fn loudness_queue_entries(
        &self,
    ) -> Result<Vec<mpmp_library::LoudnessQueueEntry>, ContractError> {
        Library::loudness_queue_entries(self).map_err(library_error)
    }

    fn save_loudness_retries(
        &self,
        retries: Vec<(mpmp_library::TrackId, String, mpmp_library::LoudnessRetry)>,
    ) -> Result<Vec<mpmp_library::TrackId>, ContractError> {
        Library::save_loudness_retries(self, retries).map_err(library_error)
    }

    fn reserve_loudness_rescan(
        &self,
        track: TrackId,
        version: String,
        now_ms: i64,
        since_ms: i64,
        limit: u32,
    ) -> Result<bool, ContractError> {
        Library::reserve_loudness_rescan(
            self,
            mpmp_library::TrackId(track.0),
            version,
            now_ms,
            since_ms,
            limit,
        )
        .map_err(library_error)
    }

    fn reconcile_loudness_lane(
        &self,
        track: Option<TrackId>,
        expired: Vec<(mpmp_library::TrackId, String)>,
    ) -> Result<(mpmp_library::LoudnessLane, Option<u64>), ContractError> {
        Library::settle_loudness_lane(self, track.map(|t| mpmp_library::TrackId(t.0)), expired)
            .map_err(library_error)
    }

    fn repair_loudness_statistics(
        &self,
        track: TrackId,
        statistics: Vec<u8>,
    ) -> Result<bool, ContractError> {
        Library::repair_loudness_statistics(self, mpmp_library::TrackId(track.0), statistics)
            .map_err(library_error)
    }

    fn loudness_albums_to_rebuild(
        &self,
        after: &str,
        limit: usize,
    ) -> Result<Vec<AlbumKey>, ContractError> {
        Library::loudness_albums_to_rebuild(self, after, limit).map_err(library_error)
    }

    fn loudness_statistics(&self, track: TrackId) -> Result<Option<Vec<u8>>, ContractError> {
        Library::loudness_statistics(self, mpmp_library::TrackId(track.0)).map_err(library_error)
    }

    fn pending_album_loudness(
        &self,
        album: &AlbumKey,
    ) -> Result<mpmp_library::AlbumLoudnessStatistics, ContractError> {
        Library::pending_album_loudness(self, album).map_err(library_error)
    }

    fn store_automatic_album_loudness(
        &self,
        album: mpmp_library::AlbumLoudnessUpdate,
    ) -> Result<bool, ContractError> {
        Library::store_automatic_album_loudness(self, album).map_err(library_error)
    }

    fn store_automatic_loudness(
        &self,
        tracks: Vec<mpmp_library::LoudnessUpdate>,
    ) -> Result<mpmp_library::LoudnessCommit, ContractError> {
        Library::store_automatic_loudness(self, tracks).map_err(library_error)
    }

    fn supports_loudness_scan(&self) -> bool {
        true
    }

    fn loudness_file_stamp(
        &self,
        path: &Path,
    ) -> mpmp_storage::StorageResult<mpmp_storage::FileStamp> {
        Library::loudness_file_stamp(self, path)
    }

    fn loudness_source(
        &self,
        track: TrackId,
    ) -> Result<Option<mpmp_library::LoudnessSource>, ContractError> {
        Library::loudness_source(self, mpmp_library::TrackId(track.0)).map_err(library_error)
    }

    fn loudness(&self, track: TrackId) -> Result<Option<contract::LoudnessInfo>, ContractError> {
        if Library::track(self, mpmp_library::TrackId(track.0))
            .map_err(library_error)?
            .is_none()
        {
            return Err(track_not_found(track));
        }
        Library::loudness(self, mpmp_library::TrackId(track.0))
            .map_err(library_error)
            .map(|m| {
                m.map(|m| contract::LoudnessInfo {
                    analysis_incomplete: m.analysis_incomplete,
                    integrated_lufs: m.integrated_lufs,
                    sample_peak: m.sample_peak,
                    album_lufs: m.album_lufs,
                    album_peak: m.album_peak,
                    measured_at_ms: m.measured_at_ms,
                })
            })
    }
}
