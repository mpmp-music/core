use super::*;
#[cfg(feature = "online-metadata")]
use crate::metadata::worker::{Output, Task, Update, Worker};
use crate::{
    contract::*,
    metadata::{ID, Input, Options, Shared, View, error, store, token},
};
#[cfg(feature = "online-metadata")]
mod artist;
#[cfg(feature = "online-metadata")]
use crate::metadata::artist_online::{Task as ArtistTask, Worker as ArtistWorker};
mod disk;
pub(crate) use disk::DiskResult;
use disk::{Disk, Effect};

struct Pending {
    answer: Answer,
    changed: bool,
    choice_revision: Option<String>,
    generation: u64,
    #[cfg(feature = "online-metadata")]
    artist_generation: u64,
}

pub(crate) struct MetadataJobs {
    pub shared: Arc<Shared>,
    disk: Option<Disk>,
    pending: VecDeque<Pending>,
    selected: Option<TrackId>,
    pin_probes: std::collections::HashSet<TrackId>,
    checking: Option<(TrackId, mpmp_storage::LyricsCheck)>,
    auto: Option<(EntryId, TrackId, Instant, bool)>,
    playing: Option<(EntryId, TrackId, Instant, bool)>,
    resume_at: Option<Instant>,
    #[cfg(feature = "online-metadata")]
    worker: Option<Worker>,
    #[cfg(feature = "online-metadata")]
    artist_worker: Option<ArtistWorker>,
    #[cfg(feature = "online-metadata")]
    artist_queue: VecDeque<(Arc<ArtistTask>, Origin)>,
    #[cfg(feature = "online-metadata")]
    queue: VecDeque<(Arc<Task>, Option<Origin>)>,
}
impl MetadataJobs {
    pub fn new(
        shared: Arc<Shared>,
        options: Options,
        catalog: &dyn Catalog,
        tx: Sender<Msg>,
    ) -> std::io::Result<Self> {
        if let Some(library) = catalog.metadata_store()
            && let Err(error) = library.cap_artist_cache_times(shared.clock.unix_ms())
        {
            tracing::debug!(%error, "artist cache times were not checked");
        }
        let disk = catalog
            .metadata_store()
            .map(|_| Disk::new(tx.clone(), &shared))
            .transpose()?;
        #[cfg(feature = "online-metadata")]
        let artist_worker = match (catalog.metadata_store(), options.transport.clone()) {
            (Some(lib), Some(transport)) => Some(ArtistWorker::start(
                shared.clone(),
                lib.clone(),
                transport,
                tx.clone(),
            )?),
            _ => None,
        };
        #[cfg(feature = "online-metadata")]
        let worker = match (catalog.metadata_store(), options.transport) {
            (Some(lib), Some(transport)) => Some(Worker::start(
                shared.clone(),
                lib.clone(),
                transport,
                tx,
                disk.as_ref().unwrap().reader.clone(),
            )?),
            _ => None,
        };
        #[cfg(not(feature = "online-metadata"))]
        let _ = (options, catalog, tx);
        Ok(Self {
            shared,
            disk,
            pending: VecDeque::new(),
            selected: None,
            pin_probes: Default::default(),
            checking: None,
            auto: None,
            playing: None,
            resume_at: None,
            #[cfg(feature = "online-metadata")]
            worker,
            #[cfg(feature = "online-metadata")]
            artist_worker,
            #[cfg(feature = "online-metadata")]
            artist_queue: VecDeque::new(),
            #[cfg(feature = "online-metadata")]
            queue: VecDeque::new(),
        })
    }
    pub(super) fn waiting(&mut self) -> impl Iterator<Item = &mut Answer> {
        self.pending.iter_mut().map(|p| &mut p.answer)
    }

    // Permission changes don't restart playback. Keep the original start
    // time so a stable track is due immediately and a new one still waits.
    fn rearm_playing(&mut self) {
        if let Some((_, _, _, done)) = &mut self.playing {
            *done = false;
        }
    }

    pub fn stop(&mut self) {
        self.pending.clear();
        if let Some((_, check)) = self.checking.take() {
            check.cancel();
        }
        #[cfg(feature = "online-metadata")]
        for (t, _) in self.queue.drain(..) {
            t.cancel(&self.shared);
        }
        #[cfg(feature = "online-metadata")]
        for (t, _) in self.artist_queue.drain(..) {
            t.cancel(&self.shared);
        }
    }
}
impl Drop for MetadataJobs {
    fn drop(&mut self) {
        self.stop();
    }
}

fn target_id(t: MetadataTarget) -> Result<TrackId, ContractError> {
    match t {
        MetadataTarget::Lyrics { track } => Ok(track),
        _ => Err(ContractError::unknown_variant("metadata target").with_field("command.target")),
    }
}

impl Actor {
    pub(super) fn reset_metadata_after_restore(&mut self, prefs: crate::metadata::Preferences) {
        let shared = self.metadata.shared.clone();
        let mut d = shared.data();
        d.prefs = prefs;
        d.dirty = false;
        d.views.clear();
        d.pin_local.clear();
        d.generation = d.generation.wrapping_add(1);
        #[cfg(feature = "online-metadata")]
        {
            d.artist_generation = d.artist_generation.wrapping_add(1);
        }
        drop(d);
        self.metadata.playing = None;
        self.metadata.auto = None;
        self.metadata.selected = None;
        self.cancel_matching(|_, _| true);
        shared.artist_images.revoke_photos();
        #[cfg(feature = "online-metadata")]
        {
            shared.artist_views().clear();
            self.cancel_artist_jobs(|_| true);
        }
        self.emit(Event::MetadataSettingsChanged);
    }
    // These two operations never queue behind filesystem work.
    pub(super) fn metadata_command(
        &mut self,
        cmd: Command,
        origin: &Origin,
    ) -> Result<bool, ContractError> {
        let shared = self.metadata.shared.clone();
        store(self.catalog.as_ref())?;
        match cmd {
            Command::SetMetadataNetworkState { state } => {
                if state == MetadataNetworkState::Unknown {
                    return Err(
                        ContractError::unknown_variant("network state").with_field("command.state")
                    );
                }
                let mut d = shared.data();
                if d.network == state {
                    return Ok(false);
                }
                let was_allowed = d.allowed().is_ok();
                d.network = state;
                let enabled = d.allowed().is_ok();
                if !enabled {
                    d.generation = d.generation.wrapping_add(1);
                }
                #[cfg(feature = "online-metadata")]
                let revoke_artists = if d.artist_allowed().is_err() {
                    d.artist_generation = d.artist_generation.wrapping_add(1);
                    true
                } else {
                    false
                };
                drop(d);
                #[cfg(feature = "online-metadata")]
                if revoke_artists {
                    self.cancel_artist_jobs(|_| true);
                }
                if !enabled {
                    self.cancel_matching(|_, _| true);
                } else if !was_allowed {
                    self.metadata.rearm_playing();
                    // Coalesce flapping device connectivity for this entry.
                    // Initial playback and explicit searches have no such delay.
                    if self.metadata.playing.is_some() {
                        self.metadata.resume_at = Some(shared.clock.now() + Duration::from_secs(2));
                    }
                }
                self.emit_as(Some(origin.clone()), Event::MetadataSettingsChanged);
                Ok(true)
            }
            Command::CancelMetadata { job } => {
                let changed = self.cancel_matching(|_, j| j == job);
                #[cfg(feature = "online-metadata")]
                let changed = self.cancel_artist_jobs(|t| t.id == job) || changed;
                Ok(changed)
            }
            _ => Err(error(ErrorCode::NotImplemented)),
        }
    }

    pub(super) fn schedule_metadata(&mut self, mut answer: Answer) {
        let shared = self.metadata.shared.clone();
        if matches!(answer.command, Command::LookupMetadata { .. })
            && self.metadata.pending.len() >= 32
        {
            self.reply(answer, Err(error(ErrorCode::JobBusy)), true);
            return;
        }
        let mut changed = false;
        let mut choice_revision = None;
        match &mut answer.command {
            Command::SetMetadataNetwork {
                enabled,
                allow_metered,
            } if !*enabled || (!*allow_metered && shared.data().prefs.allow_metered) => {
                let mut d = shared.data();
                changed = (d.prefs.network_enabled && !*enabled)
                    || (d.prefs.allow_metered && !*allow_metered);
                if !*enabled && d.prefs.network_enabled {
                    shared.artist_images.revoke_photos();
                }
                d.prefs.network_enabled &= *enabled;
                d.prefs.allow_metered &= *allow_metered;
                d.dirty |= changed;
                // Removing metered access does not revoke a current
                // unmetered request. A later network change checks it again.
                let revoke = !*enabled || d.allowed().is_err();
                if revoke {
                    d.generation = d.generation.wrapping_add(1);
                }
                #[cfg(feature = "online-metadata")]
                let revoke_artists = if d.artist_allowed().is_err() {
                    d.artist_generation = d.artist_generation.wrapping_add(1);
                    true
                } else {
                    false
                };
                drop(d);
                #[cfg(feature = "online-metadata")]
                if revoke_artists {
                    self.cancel_artist_jobs(|_| true);
                    if !*enabled {
                        shared.artist_views().clear();
                    }
                }
                if revoke {
                    self.cancel_matching(|_, _| true);
                }
            }
            Command::SetMetadataProvider {
                provider,
                enabled: false,
            } if provider == ID => {
                let mut d = shared.data();
                changed = d.prefs.lrclib;
                d.prefs.lrclib = false;
                d.dirty |= changed;
                d.generation = d.generation.wrapping_add(1);
                drop(d);
                self.cancel_matching(|_, _| true);
            }
            #[cfg(feature = "online-metadata")]
            Command::SetMetadataProvider {
                provider,
                enabled: false,
            } if provider == crate::metadata::AUDIO_DB => {
                let mut d = shared.data();
                changed = d.prefs.theaudiodb;
                d.prefs.theaudiodb = false;
                d.dirty |= changed;
                d.artist_generation = d.artist_generation.wrapping_add(1);
                drop(d);
                shared.artist_images.revoke_photos();
                self.cancel_artist_jobs(|_| true);
                shared.artist_views().clear();
            }
            Command::SetMetadataChoice {
                target: MetadataTarget::Lyrics { track },
                expected_revision,
                ..
            } => {
                // Invalidate the current job before the new mode can commit.
                // Keep the original command intact for idempotent retries.
                let current = shared
                    .data()
                    .views
                    .get(track)
                    .is_some_and(|v| v.status.revision == *expected_revision);
                if current && self.cancel_matching(|id, _| id == *track) {
                    choice_revision = shared
                        .data()
                        .views
                        .get(track)
                        .map(|v| v.status.revision.clone());
                }
            }
            Command::ClearMetadataCache => {
                {
                    let mut d = shared.data();
                    d.generation = d.generation.wrapping_add(1);
                    #[cfg(feature = "online-metadata")]
                    {
                        d.artist_generation = d.artist_generation.wrapping_add(1);
                    }
                }
                #[cfg(feature = "online-metadata")]
                {
                    changed |= self.cancel_artist_jobs(|_| true);
                }
                #[cfg(feature = "online-metadata")]
                shared.artist_views().clear();
                changed |= self.cancel_matching(|_, _| true);
                changed |= !std::mem::take(&mut shared.data().views).is_empty();
                if let Some((_, _, _, done)) = &mut self.metadata.playing {
                    changed |= !*done;
                    *done = true;
                }
            }
            _ => {}
        }
        let idle = self.metadata.pending.is_empty();
        let generation = shared.data().generation;
        #[cfg(feature = "online-metadata")]
        let artist_generation = shared.data().artist_generation;
        self.metadata.pending.push_back(Pending {
            answer,
            changed,
            choice_revision,
            generation,
            #[cfg(feature = "online-metadata")]
            artist_generation,
        });
        if idle {
            self.start_metadata_disk();
        }
    }

    fn start_metadata_disk(&mut self) {
        let Some(pending) = self.metadata.pending.front() else {
            return;
        };
        let mut command = pending.answer.command.clone();
        if let (
            Command::SetMetadataChoice {
                expected_revision, ..
            },
            Some(revision),
        ) = (&mut command, &pending.choice_revision)
        {
            expected_revision.clone_from(revision);
        }
        self.submit_disk(command, true);
    }

    fn submit_disk(&mut self, command: Command, manual: bool) {
        let check = mpmp_storage::LyricsCheck::default();
        if manual
            && let Command::LookupMetadata {
                target: MetadataTarget::Lyrics { track },
                action: MetadataAction::Ensure,
            } = &command
        {
            self.metadata.checking = Some((*track, check.clone()));
        }
        let shared = self.metadata.shared.clone();
        let result = store(self.catalog.as_ref()).and_then(|lib| {
            self.metadata
                .disk
                .as_ref()
                .ok_or_else(|| error(ErrorCode::NotImplemented))?
                .submit(shared, lib.clone(), command, manual, check)
        });
        if let Err(e) = result {
            let _ = self.tx.send(Msg::MetadataDisk(Box::new(Err(e))));
        }
    }

    pub(super) fn metadata_disk_done(&mut self, result: DiskResult) {
        if let Some(auto) = self.metadata.auto.take() {
            // lookup checks pending revocations. An unrelated settings
            // write during preflight must not consume this one-shot demand.
            if self.metadata.playing == Some(auto)
                && let Ok(Effect::Lookup(input, action)) = result
            {
                let _ = self.lookup(input, action, None, &mut Receipt::default());
            }
            return;
        }
        self.metadata.checking = None;
        let Some(Pending {
            answer,
            changed,
            generation,
            #[cfg(feature = "online-metadata")]
            artist_generation,
            ..
        }) = self.metadata.pending.pop_front()
        else {
            return;
        };
        let origin = answer.origin.clone();
        let mut receipt = Receipt {
            queue_revision: self.playback.queue.revision(),
            ..Default::default()
        };
        if matches!(answer.command, Command::ClearMetadataCache) {
            self.metadata.shared.artist_images.revoke_photos();
            // SQL references and views can already be gone when unlink fails.
            self.emit_as(Some(origin.clone()), Event::MetadataSettingsChanged);
        }
        let result = result.and_then(|effect| {
            let shared = self.metadata.shared.clone();
            receipt.changed = match effect {
                Effect::Unchanged => changed,
                #[cfg(feature = "online-metadata")]
                Effect::Join(job) => {
                    // A job that finished during preflight needs no further work.
                    if let Some((_, owner)) =
                        self.metadata.queue.iter_mut().find(|(t, _)| t.job == job)
                    {
                        owner.get_or_insert(origin);
                        receipt.job = Some(job);
                    }
                    false
                }
                #[cfg(feature = "online-metadata")]
                Effect::ArtistLookup(work) => {
                    if shared.data().artist_generation != artist_generation {
                        return Err(error(ErrorCode::Cancelled));
                    }
                    self.enqueue_artist(*work, origin, &mut receipt)?
                }
                Effect::ArtistKeyChanged => {
                    #[cfg(feature = "online-metadata")]
                    {
                        self.cancel_artist_jobs(|_| true);
                        shared.artist_views().clear();
                    }
                    shared.artist_images.revoke_photos();
                    self.emit_as(Some(origin), Event::MetadataSettingsChanged);
                    true
                }
                Effect::Cleared(removed) => removed || changed,
                Effect::Lookup(input, action) => {
                    if shared.data().generation != generation {
                        return Err(error(ErrorCode::Cancelled));
                    }
                    self.lookup(input, action, Some(origin), &mut receipt)?
                }
                Effect::Settings(prefs, saved) => {
                    let mut d = shared.data();
                    let before = d.allowed().is_ok();
                    if saved.is_ok() {
                        d.prefs = prefs.clone();
                        // A completed save may predate a queued revocation.
                        // Never re-grant the withdrawn permissions in between.
                        for pending in &self.metadata.pending {
                            match &pending.answer.command {
                                Command::SetMetadataNetwork {
                                    enabled,
                                    allow_metered,
                                } => {
                                    d.prefs.network_enabled &= *enabled;
                                    d.prefs.allow_metered &= *allow_metered;
                                }
                                Command::SetMetadataProvider {
                                    provider,
                                    enabled: false,
                                } if provider == ID => d.prefs.lrclib = false,
                                Command::SetMetadataProvider {
                                    provider,
                                    enabled: false,
                                } if provider == crate::metadata::AUDIO_DB => {
                                    d.prefs.theaudiodb = false
                                }
                                _ => {}
                            }
                        }
                        d.dirty = d.prefs != prefs;
                    }
                    if !before && d.allowed().is_ok() {
                        self.metadata.rearm_playing();
                    }
                    drop(d);
                    if saved.is_ok() || changed {
                        self.emit_as(Some(origin), Event::MetadataSettingsChanged);
                    }
                    saved?;
                    true
                }
                Effect::Offset(input) => {
                    let mut status = shared.status(&input);
                    status.revision = token();
                    self.set_status(&input, status, Some(origin), false, None);
                    true
                }
                Effect::ArtistChoice(target, revision, state) => {
                    #[cfg(feature = "online-metadata")]
                    {
                        if let MetadataTarget::ArtistImage { view, name } = &target
                            && let Ok(view) = crate::metadata::artist::validate(*view, name, "")
                        {
                            let key = mpmp_library::metadata::artist::artist_page_key(view, name);
                            let other = match view {
                                mpmp_library::ArtistView::Person => {
                                    mpmp_library::ArtistView::AlbumGroup
                                }
                                mpmp_library::ArtistView::AlbumGroup => {
                                    mpmp_library::ArtistView::Person
                                }
                            };
                            let other =
                                mpmp_library::metadata::artist::artist_page_key(other, name);
                            let both = matches!(
                                &answer.command,
                                Command::SetMetadataChoice {
                                    choice: MetadataChoice::Review | MetadataChoice::Auto,
                                    ..
                                }
                            );
                            self.cancel_artist_jobs(|t| {
                                t.work.input.evidence.key == key
                                    || both && t.work.input.evidence.key == other
                            });
                            let mut views = shared.artist_views();
                            views.remove(&key);
                            if both {
                                views.remove(&other);
                            }
                        }
                    }
                    self.emit_as(
                        Some(origin),
                        Event::MetadataChanged {
                            target,
                            revision,
                            state,
                            job: None,
                            stage: None,
                        },
                    );
                    true
                }
                Effect::Choice(input, local_plain) => {
                    // Restoring auto clears the track's cached choice. Its
                    // one-shot playback lookup may already have run.
                    if input.mode() == MetadataMode::Auto
                        && self
                            .metadata
                            .playing
                            .is_some_and(|(_, track, _, _)| track == input.track.id)
                    {
                        self.metadata.rearm_playing();
                    }
                    shared.data().views.remove(&input.track.id);
                    let mut status = shared.status(&input);
                    // Preserve the search's local observation across the new choice revision.
                    status.local_plain = local_plain;
                    status.state = if input.choice.pinned.is_some() {
                        MetadataState::Ready
                    } else if input.choice.never {
                        MetadataState::Blocked
                    } else {
                        MetadataState::Idle
                    };
                    status.provider = input.choice.pinned.is_some().then(|| ID.into());
                    self.set_status(&input, status, Some(origin), true, None);
                    true
                }
            };
            Ok(receipt)
        });
        self.reply(answer, result, true);
        self.start_metadata_disk();
    }
    pub(super) fn check_pinned_local(&mut self, input: Input) {
        let track = input.track.id;
        if self.metadata.pin_probes.contains(&track)
            || self.metadata.shared.pinned_local(&input).is_some()
        {
            return;
        }
        let (Some(disk), Some(lib)) = (&self.metadata.disk, self.catalog.metadata_store()) else {
            return;
        };
        let lib = lib.clone();
        let tx = self.tx.clone();
        if disk
            .reader
            .try_send(Box::new(move || {
                let plain = lib
                    .checked_lyrics(input.id())
                    .ok()
                    .filter(|_| lib.metadata_stamp(input.id()).ok().flatten() == input.stamp)
                    .map(|local| {
                        local.is_some_and(|lyrics| {
                            lyrics.format == mpmp_library::LyricsFormat::Plain
                        })
                    });
                let _ = tx.send(Msg::PinnedLocal(Box::new(input), plain));
            }))
            .is_ok()
        {
            self.metadata.pin_probes.insert(track);
        }
    }

    pub(super) fn pinned_local(&mut self, input: Input, plain: Option<bool>) {
        let track = input.track.id;
        self.metadata.pin_probes.remove(&track);
        let Some(plain) = plain else { return };
        let Some(stamp) = input.stamp else { return };
        let shared = self.metadata.shared.clone();
        let mut data = shared.data();
        if data.pin_local.len() >= 32 {
            data.pin_local.pop_front();
        }
        data.pin_local.push_back((track, stamp, plain));
        drop(data);
        let status = shared.status(&input);
        if plain && !status.local_plain {
            self.emit_as(
                None,
                Event::MetadataChanged {
                    target: MetadataTarget::Lyrics { track },
                    revision: status.revision,
                    state: if status.state == MetadataState::Idle {
                        MetadataState::Ready
                    } else {
                        status.state
                    },
                    job: status.job,
                    stage: status.stage,
                },
            );
        }
    }

    fn set_status(
        &mut self,
        input: &Input,
        status: MetadataStatus,
        origin: Option<Origin>,
        reset: bool,
        finished: Option<JobId>,
    ) {
        let track = input.track.id;
        let mut d = self.metadata.shared.data();
        if reset || d.views.get(&track).is_some_and(|v| !input.matches(v)) {
            d.views.remove(&track);
        }
        if d.views.len() >= 32
            && !d.views.contains_key(&track)
            && let Some(old) = d
                .views
                .iter()
                .filter(|(_, v)| v.status.job.is_none())
                .min_by_key(|(_, v)| {
                    let live = !v.candidates.is_empty()
                        && v.expires > self.metadata.shared.clock.unix_ms();
                    (live, v.status.updated_at_ms)
                })
                .map(|(&id, _)| id)
        {
            d.views.remove(&old);
        }
        let view = d.views.entry(track).or_insert_with(|| View {
            status: status.clone(),
            stamp: input.stamp,
            key: input.key.clone(),
            candidates: vec![],
            manual_search: false,
            expires: 0,
            transient: None,
        });
        view.status = status.clone();
        view.status.updated_at_ms = Some(self.metadata.shared.clock.unix_ms());
        drop(d);
        self.emit_as(
            origin,
            Event::MetadataChanged {
                target: MetadataTarget::Lyrics { track },
                revision: status.revision,
                state: status.state,
                // Terminal events identify the receipt they settle. The
                // queryable status only points to an active job.
                job: status.job.or(finished),
                stage: status.stage,
            },
        );
    }

    fn lookup(
        &mut self,
        input: Input,
        action: MetadataAction,
        origin: Option<Origin>,
        r: &mut Receipt,
    ) -> Result<bool, ContractError> {
        self.metadata.shared.data().allowed()?;
        if self
            .metadata
            .pending
            .iter()
            .any(|p| match &p.answer.command {
                Command::ClearMetadataCache
                | Command::SetMetadataNetwork { enabled: false, .. }
                | Command::SetMetadataProvider { enabled: false, .. } => true,
                Command::SetMetadataChoice {
                    target: MetadataTarget::Lyrics { track },
                    ..
                } => *track == input.track.id,
                _ => false,
            })
        {
            return Err(error(ErrorCode::Cancelled));
        }
        #[cfg(feature = "online-metadata")]
        {
            self.enqueue_metadata(input, action, origin, r)
        }
        #[cfg(not(feature = "online-metadata"))]
        {
            let _ = (r, input, action, origin);
            Err(error(ErrorCode::NotImplemented))
        }
    }

    pub(super) fn check_metadata(&mut self) {
        if !self.metadata.shared.online {
            return;
        }
        #[cfg(feature = "online-metadata")]
        {
            self.expire_queued_metadata();
            self.expire_artist_jobs();
        }
        // A paused track can also have a page ensure waiting on SAF.
        let selected = self.current_track().map(|t| t.id);
        let previous = std::mem::replace(&mut self.metadata.selected, selected);
        if let Some(track) = previous.filter(|&t| Some(t) != selected) {
            if let Some((id, check)) = &self.metadata.checking
                && *id == track
            {
                check.cancel();
            }
            #[cfg(feature = "online-metadata")]
            if let Some((task, _)) = self.metadata.queue.front()
                && task.input.track.id == track
                && matches!(task.action, MetadataAction::Ensure)
                && task.reading_local()
            {
                let job = task.job;
                self.cancel_matching(|_, j| j == job);
            }
        }
        let current = if self.playback.state == PlayState::Playing {
            self.playback.queue.current().zip(selected)
        } else {
            None
        };
        let now = self.metadata.shared.clock.now();
        if self.metadata.playing.map(|(entry, id, _, _)| (entry, id)) != current {
            #[cfg(feature = "online-metadata")]
            if let Some((_, track, _, _)) = self.metadata.playing {
                let jobs: Vec<_> = self
                    .metadata
                    .queue
                    .iter()
                    .filter(|(t, o)| o.is_none() && t.input.track.id == track)
                    .map(|(t, _)| t.job)
                    .collect();
                self.cancel_matching(|_, j| jobs.contains(&j));
            }
            self.metadata.playing = current.map(|(e, id)| (e, id, now, false));
            self.metadata.resume_at = None;
        }
        if let Some((_, track, since, done)) = &mut self.metadata.playing
            && !*done
            && self.metadata.pending.is_empty()
            && self.metadata.auto.is_none()
            && self.metadata.resume_at.is_none_or(|due| now >= due)
            && now.saturating_duration_since(*since) >= Duration::from_secs(1)
        {
            *done = true;
            let track = *track;
            if self.metadata.shared.data().allowed().is_ok() {
                self.metadata.auto = self.metadata.playing;
                self.submit_disk(
                    Command::LookupMetadata {
                        target: MetadataTarget::Lyrics { track },
                        action: MetadataAction::Ensure,
                    },
                    false,
                );
            }
        }
    }

    pub(in crate::actor) fn cancel_root_metadata(&mut self, root: RootId) {
        #[cfg(feature = "online-metadata")]
        {
            let jobs: Vec<_> = self
                .metadata
                .queue
                .iter()
                .filter(|(t, _)| t.input.track.root == root)
                .map(|(t, _)| t.job)
                .collect();
            self.cancel_matching(|_, j| jobs.contains(&j));
            let shared = self.metadata.shared.clone();
            {
                let mut data = shared.data();
                data.artist_generation = data.artist_generation.wrapping_add(1);
            }
            // Artist evidence can span roots, including in requests still in preflight.
            self.cancel_artist_jobs(|_| true);
            shared.artist_views().clear();
        }
        #[cfg(not(feature = "online-metadata"))]
        let _ = root;
    }
    #[cfg(not(feature = "online-metadata"))]
    fn cancel_matching(&mut self, _: impl Fn(TrackId, JobId) -> bool) -> bool {
        false
    }
}

#[cfg(feature = "online-metadata")]
impl Actor {
    fn enqueue_metadata(
        &mut self,
        input: Input,
        action: MetadataAction,
        origin: Option<Origin>,
        receipt: &mut Receipt,
    ) -> Result<bool, ContractError> {
        if self.metadata.worker.is_none() {
            return Err(error(ErrorCode::NotImplemented));
        }
        let track = input.track.id;
        if matches!(action, MetadataAction::Ensure) {
            // A visible lyrics page supplies the demand immediately. Consume
            // this entry's timer as well, even if the request finishes early.
            if let Some((_, playing, _, done)) = &mut self.metadata.playing
                && *playing == track
            {
                *done = true;
            }
            let shared = &self.metadata.shared;
            if shared.data().views.get(&track).is_some_and(|v| {
                input.matches(v)
                    && v.expires > shared.clock.unix_ms()
                    && !v.candidates.is_empty()
                    && (v.manual_search || !input.upgrading())
            }) {
                return Ok(false);
            }
        }
        let queue = &mut self.metadata.queue;
        if let Some(index) = queue.iter().position(|(t, _)| t.input.track.id == track) {
            let (task, owner) = &mut queue[index];
            if matches!(action, MetadataAction::Ensure)
                && matches!(task.action, MetadataAction::Search { .. })
            {
                receipt.job = Some(task.job);
                return Ok(false);
            }
            if task.action == action
                && input.key == task.input.key
                && input.stamp == task.input.stamp
            {
                if owner.is_none() {
                    *owner = origin;
                }
                receipt.job = Some(task.job);
                return Ok(false);
            }
            if origin.is_none() {
                return Ok(false);
            }
            // Replacement is one target transition. Finish the old job for
            // its owner without publishing a spurious settled target between
            // the two searches.
            let (old, owner) = queue.remove(index).unwrap();
            old.cancel(&self.metadata.shared);
            self.emit_as(
                owner,
                Event::JobFinished {
                    job: old.job,
                    kind: JobKind::Metadata,
                    outcome: JobOutcome::Cancelled,
                },
            );
            if index == 0 {
                self.run_front();
            }
        }
        if self.metadata.queue.len() >= 32 {
            let auto = self
                .metadata
                .queue
                .iter()
                .skip(1)
                .rfind(|(_, o)| o.is_none())
                .map(|(t, _)| t.job);
            let Some(job) = auto else {
                return Err(error(ErrorCode::JobBusy));
            };
            self.cancel_matching(|_, j| j == job);
        }
        let job = self.new_job();
        receipt.job = Some(job);
        let task = Arc::new(Task::new(job, input, action, &self.metadata.shared));
        let mut status = self.metadata.shared.status(&task.input);
        status.state = MetadataState::Queued;
        status.job = Some(job);
        status.stage = None;
        status.revision = token();
        status.provider = Some(ID.into());
        status.error = None;
        status.retry_at_ms = None;
        let queue = &mut self.metadata.queue;
        let idx = if origin.is_some() {
            queue
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, (_, o))| o.is_none())
                .map_or(queue.len(), |(i, _)| i)
        } else {
            queue.len()
        };
        queue.insert(idx, (task.clone(), origin.clone()));
        self.set_status(&task.input, status, origin.clone(), true, None);
        self.emit_as(
            origin,
            Event::JobProgress {
                job,
                kind: JobKind::Metadata,
                done: 0,
                total: Some(1),
            },
        );
        if idx == 0 {
            self.run_front();
        }
        Ok(true)
    }
    fn expire_queued_metadata(&mut self) {
        let now = self.metadata.shared.clock.now();
        // The worker watches the running task. A queued task has the same
        // deadline even while an earlier request is waiting for its retry.
        let mut i = 1;
        while i < self.metadata.queue.len() {
            if self.metadata.queue[i].0.deadline <= now {
                let (task, origin) = self.metadata.queue.remove(i).unwrap();
                self.finish_metadata(&task, origin, Err(error(ErrorCode::ProviderTimeout)));
            } else {
                i += 1;
            }
        }
    }

    fn run_front(&mut self) {
        self.preempt_background_artist();
        if let Some((t, _)) = self.metadata.queue.front() {
            let job = t.job;
            if self.metadata.worker.as_ref().unwrap().submit(t.clone()) {
                self.metadata_update(Update::Progress(job, MetadataStage::Local));
            } else {
                self.metadata_update(Update::Done(
                    job,
                    Box::new(Err(error(ErrorCode::ProviderUnavailable))),
                ));
            }
        } else {
            self.run_artist_front();
        }
    }

    fn cancel_matching(&mut self, matches: impl Fn(TrackId, JobId) -> bool) -> bool {
        let mut removed = vec![];
        let first = self.metadata.queue.front().map(|(t, _)| t.job);
        self.metadata.queue.retain(|(task, o)| {
            if !matches(task.input.track.id, task.job) {
                return true;
            }
            task.cancel(&self.metadata.shared);
            removed.push((task.clone(), o.clone()));
            false
        });
        let changed = !removed.is_empty();
        for (t, o) in removed {
            self.finish_metadata(&t, o, Err(error(ErrorCode::Cancelled)));
        }
        if first != self.metadata.queue.front().map(|(t, _)| t.job) {
            self.run_front();
        }
        changed
    }

    pub(super) fn metadata_update(&mut self, update: Update) {
        let Some((task, origin)) = self.metadata.queue.front().cloned() else {
            return;
        };
        match update {
            Update::Progress(job, stage) if task.job == job => {
                let mut status = self.metadata.shared.status(&task.input);
                status.stage = Some(stage);
                status.state = MetadataState::Running;
                self.set_status(&task.input, status, origin, false, None);
            }
            Update::Done(job, result) if task.job == job => {
                self.metadata.queue.pop_front();
                self.finish_metadata(&task, origin, *result);
                self.run_front();
            }
            _ => {}
        }
    }

    fn finish_metadata(
        &mut self,
        t: &Task,
        origin: Option<Origin>,
        result: Result<Output, ContractError>,
    ) {
        let input = &t.input;
        let shared = self.metadata.shared.clone();
        let now = shared.clock.unix_ms();
        let mut transient = None;
        let result = result.map(|mut output| {
            transient = output.entry.take();
            output
        });
        let mut status = shared.status(input);
        status.stage = None;
        status.job = None;
        status.revision = token();
        let mut candidates = vec![];
        let outcome = match result {
            Ok(output) => {
                if let Some(plain) = output.local_plain {
                    status.local_plain = plain;
                }
                status.state = output.state;
                candidates = output.candidates;
                JobOutcome::Completed {
                    report: JobReport::Metadata {
                        state: status.state,
                        candidate_count: candidates.len() as u32,
                    },
                }
            }
            Err(e) if e.code == ErrorCode::Cancelled => {
                status.state = MetadataState::Cancelled;
                JobOutcome::Cancelled
            }
            Err(error) => {
                status.state = MetadataState::Failed;
                status.retry_at_ms = error.details.retry_at_ms;
                status.error = Some(error.clone());
                JobOutcome::Failed { error }
            }
        };
        if let Some(v) = shared.data().views.get_mut(&input.track.id) {
            v.expires = if matches!(
                status.state,
                MetadataState::NeedsChoice | MetadataState::NotFound
            ) {
                now + 600_000
            } else {
                0
            };
            v.manual_search = matches!(t.action, MetadataAction::Search { .. });
            v.candidates = candidates;
            v.transient = transient;
        }
        self.set_status(input, status, origin.clone(), false, Some(t.job));
        if matches!(outcome, JobOutcome::Completed { .. }) {
            self.emit_as(
                origin.clone(),
                Event::JobProgress {
                    job: t.job,
                    kind: JobKind::Metadata,
                    done: 1,
                    total: Some(1),
                },
            );
        }
        self.emit_as(
            origin,
            Event::JobFinished {
                job: t.job,
                kind: JobKind::Metadata,
                outcome,
            },
        );
    }
}
