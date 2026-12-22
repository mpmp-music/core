use super::*;

impl Actor {
    pub(super) fn on_engine(&mut self, event: EngineEvent) {
        self.reduce_engine(event, true);
        self.announce_queue();
    }

    /// Frozen batches commit history and transitions without issuing output commands.
    /// Return the accepted terminal entry for recovery on another stream.
    pub(super) fn reduce_engine(
        &mut self,
        event: EngineEvent,
        allow_output: bool,
    ) -> Option<EntryId> {
        match event {
            EngineEvent::TrackStarted { entry, signal_path } => {
                // Resume authorizes playback before a legitimate start arrives.
                // A report alone can never grant a stopped session playback rights.
                if self.playback.state == PlayState::Stopped {
                    return None;
                }
                let instance = entry.0;
                // Play numbers increase across explicit selections, including
                // replay of the same queue entry. A queued start cannot move
                // playback backwards. Rendered frames remain in the heard log.
                if instance < self.playback.play_floor {
                    return None;
                }
                let heard = self.playback.instances.get(&instance).cloned()?;
                let announced = self.playback.instances.get_mut(&instance)?;
                announced.start_announced = true;
                announced.deferred_start = false;
                if heard.ended.is_some() {
                    // A late start commits rendered audio, never recovery authority.
                    if !heard.start_announced {
                        self.log_track_start_gain(instance, &heard);
                        let path =
                            self.with_gain_stages(convert_signal_path(&signal_path), heard.gain);
                        self.emit(Event::TrackStarted {
                            entry: heard.entry,
                            track: Box::new(heard.track),
                            signal_path: Some(Box::new(path)),
                        });
                    }
                    return None;
                }
                let same = self
                    .playback
                    .playing
                    .as_ref()
                    .is_some_and(|p| p.instance == instance);
                if !same {
                    if !heard.failed_tail {
                        self.playback.failed_next.clear();
                    }
                    self.playback.seek_hint.set(None);
                    // A gapless transition: the previous instance played to its end.
                    if let Some(previous) = self.playback.playing.take() {
                        self.finish_instance(previous, EndReason::Completed, None);
                    }
                    self.playback.playing = Some(Playing::new(instance));
                    if self.playback.pending_next == Some(instance) {
                        self.playback.pending_next = None;
                    }
                }
                let announce_start = !heard.start_announced;
                if announce_start
                    && heard.deferred_start
                    && let Some(playing) = &mut self.playback.playing
                {
                    playing.started_at_ms = unix_ms();
                }
                let mut signal_path = convert_signal_path(&signal_path);
                signal_path.output_latency = self.output_latency_info();
                if let Some(playing) = &mut self.playback.playing {
                    playing.signal_path = Some(signal_path.clone());
                }
                self.playback.queue.set_current(Some(heard.entry));
                self.playback.state = if !allow_output && self.playback.state == PlayState::Paused
                    || self.engine.is_paused()
                {
                    PlayState::Paused
                } else {
                    PlayState::Playing
                };
                self.persistence.dirty = true;
                if allow_output {
                    self.forget_old_instances(instance);
                    self.refresh_next();
                }
                let signal_path = self.with_gain_stages(signal_path, heard.gain);
                if announce_start {
                    self.log_track_start_gain(instance, &heard);
                    self.emit(Event::TrackStarted {
                        entry: heard.entry,
                        track: Box::new(heard.track),
                        signal_path: Some(Box::new(signal_path)),
                    });
                }
                self.emit_state();
                self.emit_position();
            }
            EngineEvent::NextAlreadyStarted { request, entry } => {
                if allow_output && request == self.engine.latest_request() {
                    // The worker has committed this boundary, even if the
                    // device delay still puts the audible cursor before it.
                    // A normal start will schedule from its new queue
                    // position. Replacing a failed tail can already continue
                    // gaplessly with the successor selected past the failure.
                    let current = self.playback.playing.as_ref().map(|p| p.instance);
                    if current == Some(entry.0)
                        || self.playback.instances.get(&entry.0).is_some_and(|i| {
                            i.failed_tail
                                && self.playback.queue.upcoming() == Some(i.entry)
                                && self
                                    .playback
                                    .pending_next
                                    .is_none_or(|id| self.playback.instances[&id].entry != i.entry)
                        })
                    {
                        let track = self
                            .playback
                            .pending_next
                            .and_then(|id| self.playback.instances.get(&id))
                            .map(|i| i.output_track.clone());
                        self.engine.set_next_after(entry, track);
                    } else {
                        // A previous replacement may already be queued behind
                        // this play. Withdraw it before waiting for its start.
                        self.playback.pending_next = None;
                        self.engine.set_next_after(entry, None);
                    }
                }
            }
            EngineEvent::NoAudio { entry } => {
                return self.decoder_failed(
                    entry.0,
                    ErrorCode::DecodeError,
                    "no playable audio".into(),
                    false,
                    allow_output,
                );
            }
            EngineEvent::TrackFailed {
                entry,
                kind,
                reason,
                has_audio,
            } => {
                return self.decoder_failed(
                    entry.0,
                    engine_failure_code(kind),
                    reason,
                    has_audio,
                    allow_output,
                );
            }
            EngineEvent::EndOfQueue { request } => {
                let playing = self.playback.playing.as_ref()?;
                if request != self.engine.drain_epoch() {
                    return None;
                }
                if self.limits.stop_after_current == Some(playing.instance) {
                    if self.playback.instances[&playing.instance].failed_tail {
                        self.reach_stop_limit(
                            PlaybackLimitReason::CurrentFailed,
                            EndReason::Failed,
                        );
                    } else {
                        self.reach_stop_limit(
                            PlaybackLimitReason::EndOfCurrent,
                            EndReason::Completed,
                        );
                    }
                    return None;
                }
                let completed = self.current_entry();
                self.finish_playing(EndReason::Completed, &Origin::System);
                self.retire_session();
                self.playback.state = PlayState::Stopped;
                self.playback.resume_at = None;
                self.persistence.dirty = true;
                self.save_now();
                self.emit_state();
                return completed;
            }
        }
        None
    }

    fn decoder_failed(
        &mut self,
        instance: u64,
        code: ErrorCode,
        reason: String,
        has_audio: bool,
        allow_output: bool,
    ) -> Option<EntryId> {
        let failed = self.playback.instances.get_mut(&instance)?;
        if failed.ended.is_some() || failed.failed_tail {
            return None;
        }
        let entry = failed.entry;
        if self
            .playback
            .playing
            .as_ref()
            .is_some_and(|p| p.instance == instance)
        {
            if !has_audio || !allow_output {
                return self.fail_current(code, reason, allow_output);
            }
            // The ring can fill before the decoder reaches the bad packet.
            // Preserve the same valid tail whichever notification arrived first.
            failed.failed_tail = true;
            if !self.playback.failed_next.contains(&entry) {
                self.playback.failed_next.push(entry);
            }
            self.emit(Event::TrackFailed {
                entry,
                code,
                message: reason,
                upcoming: false,
            });
            self.refresh_next();
            return None;
        }
        let pending = self.playback.pending_next == Some(instance);
        if !pending && !has_audio {
            return None;
        }
        failed.failed_tail = has_audio;
        if !has_audio {
            failed.ended = Some(EndReason::Failed);
        }
        if pending {
            self.playback.pending_next = None;
        }
        self.next_failed(entry, code, reason);
        if pending && allow_output {
            self.refresh_next();
        }
        None
    }

    pub(super) fn fail_current(
        &mut self,
        code: ErrorCode,
        message: String,
        allow_output: bool,
    ) -> Option<EntryId> {
        let playing = self.playback.playing.as_ref()?;
        let entry = self.playback.instances.get(&playing.instance)?.entry;
        let limited = self.limits.stop_after_current == Some(playing.instance);
        let remaining = self.playback.instances[&playing.instance]
            .failure_budget
            .saturating_sub(1);
        let deferred_start = self.playback.instances[&playing.instance].deferred_start;
        tracing::warn!("queue entry {} failed in the engine: {message}", entry.0);
        self.emit(Event::TrackFailed {
            entry,
            code,
            message,
            upcoming: false,
        });
        if limited {
            self.reach_stop_limit(PlaybackLimitReason::CurrentFailed, EndReason::Failed);
            return None;
        }
        self.finish_playing(EndReason::Failed, &Origin::System);
        self.output.output_at = None;
        if !allow_output {
            return Some(entry);
        }
        match self
            .playback
            .queue
            .upcoming()
            .filter(|&e| e != entry && remaining > 0)
        {
            Some(next) => {
                self.play_or_skip_with_budget(
                    next,
                    0,
                    &Origin::System,
                    true,
                    remaining,
                    deferred_start,
                );
            }
            None => {
                if self.engine.is_active() {
                    self.finish_transport(EndReason::Skipped, false, &Origin::System);
                } else {
                    self.stop_engine();
                }
            }
        }
        None
    }

    pub(super) fn forget_old_instances(&mut self, keep_from: u64) {
        self.settle_failed_tails(keep_from);
        let pending = self.playback.pending_next;
        self.playback
            .instances
            .retain(|&id, _| id >= keep_from || Some(id) == pending);
    }

    pub(super) fn on_tick(&mut self) -> bool {
        self.reap_retired_decodes();
        let before = self.publication.seq;
        self.poll_output();
        let latency = self.output_latency_info();
        if let Some(path) = self
            .playback
            .playing
            .as_mut()
            .and_then(|p| p.signal_path.as_mut())
            && path.output_latency != latency
        {
            path.output_latency = latency;
            self.emit_state();
        }
        if self.workers.awaiting_startup_scan
            && self
                .scans
                .jobs
                .values()
                .any(|job| job.started.elapsed() >= AUTOMATIC_SCAN_WAIT)
        {
            self.baseline_loudness();
        }
        if !self.confirmations.held.is_empty() {
            self.expire_confirmations();
        }
        self.expire_grants();
        if self.playback.state == PlayState::Playing
            && let Some(position) = self.position()
        {
            self.emit(Event::Position { position });
        }
        self.resync_lagging();
        if (self.persistence.dirty && self.persistence.last_save.elapsed() >= SAVE_EVERY)
            || (self.playback.state == PlayState::Playing
                && self.engine.is_active()
                && self.persistence.last_save.elapsed() >= SAVE_POSITION_EVERY)
        {
            self.save_now();
        }
        self.publication.seq != before
    }

    /// Audio of `instance` actually played out so far (play counts use time
    /// heard, not where playback ended). Read when the instance ends; audio still
    /// fading out after a skip adds a few ms that are not counted.
    pub(super) fn heard_ms(&self, instance: u64) -> u64 {
        self.engine
            .heard(mpmp_engine::EntryId(instance))
            .map_or(0, |h| h.as_duration().as_millis() as u64)
    }
}
