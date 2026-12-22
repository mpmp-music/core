use super::*;

impl Playback {
    fn remap(self, mut state: SavedState, m: &Matches, lists: &HashMap<i64, i64>) -> SavedState {
        let mut current_index = None;
        let mut position_ms = 0;
        let mut entries = Vec::new();
        for (i, id) in self.tracks.iter().enumerate() {
            if let Some(track) = m.track(*id) {
                if current_index.is_none()
                    && self.current_index.is_some_and(|index| i as u32 >= index)
                {
                    current_index = Some(entries.len() as u32);
                    if self.current_index == Some(i as u32) {
                        position_ms = self
                            .position_ms
                            .min(m.duration(*id).unwrap_or(self.position_ms));
                    }
                }
                state.next_entry_id += 1;
                entries.push(SavedEntry {
                    id: state.next_entry_id,
                    track,
                });
            }
        }
        let context = self.context.and_then(|ctx| {
            Some(match ctx {
                SavedContext::Album { key } => SavedContext::Album {
                    key: m.album(&key)?.to_owned(),
                },
                SavedContext::Playlist { playlist } => SavedContext::Playlist {
                    playlist: *lists.get(&playlist)?,
                },
                SavedContext::Tracks { tracks } => SavedContext::Tracks {
                    tracks: tracks.into_iter().filter_map(|id| m.track(id)).collect(),
                },
                ctx => ctx,
            })
        });
        if current_index.is_none() && self.current_index.is_some() && !entries.is_empty() {
            current_index = Some(0)
        }
        state.queue = SavedQueue {
            entries,
            current_index,
            context,
            position_ms,
            shuffle: self.shuffle,
            repeat: Some(self.repeat),
        };
        state.audio.volume = self.volume;
        state.audio.muted = self.muted;
        state.audio.replay_gain = Some(self.replay_gain);
        state.audio.loudness_policy = Some(self.loudness_policy);
        state.queue_revision += 1;
        state
    }
}

impl Actor {
    pub(super) fn commit_restore(
        &mut self,
        doc: Document,
        matches: Matches,
        report: &mut BackupReport,
    ) -> Result<()> {
        let lib = self.catalog.metadata_store().unwrap().clone();
        let dir = lib.backup_directory();
        if !self.scans.jobs.is_empty()
            || !self.workers.tag_jobs.is_empty()
            || self.metadata.waiting().next().is_some()
        {
            journal::discard(dir, None).map_err(failure)?;
            return Err(ContractError::failed(ErrorCode::JobBusy, "scan_running").retryable());
        }
        let id = report.safety_id.clone().expect("prepared safety copy");
        let state = self.capture_state();
        let state_file = self.persistence.state_file.as_mut().map(|file| {
            file.finish();
            file.path().to_owned()
        });
        let shared = self.metadata.shared.clone();
        let prefs = shared
            .data()
            .prefs
            .after_restore(doc.playback.lyrics_delay_ms);
        let saved = prefs.clone();
        let staged_dir = dir.to_owned();
        let state_path = state_file.clone();
        let cancel = self.cancel_backup.clone();
        let result =
            lib.replace_backup(doc.core, matches, journal::marker(&id), move |m, lists| {
                let next = doc.playback.remap(state, m, lists);
                journal::stage(&staged_dir, id, state_path.as_deref(), &next, &saved)?;
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(LibraryError::Closed);
                }
                Ok(next)
            });
        let next = match result {
            Ok(next) => next,
            Err(error) => {
                if let Err(cleanup) = journal::recover(&lib, state_file.as_deref()) {
                    tracing::warn!(%cleanup,"failed restore cleanup deferred");
                }
                return Err(library_error(error));
            }
        };
        journal::finish(&lib, state_file.as_deref(), report);
        report.host = Some(doc.host);
        // Retire the old session without recording a final play into the
        // replacement history or saving the old queue over the new one.
        self.engine.stop();
        self.playback.instances.clear();
        self.retire_session();
        self.playback.state = PlayState::Stopped;
        self.output.output_fallback = None;
        self.limits.sleep_deadline = None;
        self.limits.stop_after_current = None;
        self.limits.playback_deadline.set(None);
        self.install_state(next, 0, false);
        self.engine.set_volume(self.master_volume());
        self.reset_metadata_after_restore(prefs);
        self.baseline_loudness();
        // Use the closed-output paused selection path. No decoder or
        // device is opened until Resume. Keep a stopped resume point if a
        // provider lost access since the scan.
        if let Some((entry, ms)) = self.playback.resume_at {
            self.playback.state = PlayState::Paused;
            if self.prepare_entry(entry, ms, false, true).is_err() {
                self.playback.state = PlayState::Stopped;
            }
        }
        if self.playback.state == PlayState::Stopped {
            self.emit_state();
            self.emit_position();
        }
        self.emit(Event::LibraryChanged);
        self.emit(Event::PlaylistsChanged { playlists: vec![] });
        self.emit(Event::HistoryChanged);
        self.emit(Event::ActionsChanged);
        Ok(())
    }
}
