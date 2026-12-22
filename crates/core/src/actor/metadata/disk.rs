use super::*;
use crate::metadata::{LocalRead, Preferences, entry_state, library_error, valid_search_fields};
use mpmp_library::metadata::Choice;
use mpmp_storage::LyricsCheck;

// A blocked document provider must not monopolize the settings worker.
fn preflight(
    lib: &mpmp_library::Library,
    input: &Input,
    reader: &Sender<LocalRead>,
) -> Result<Option<mpmp_library::Lyrics>, ContractError> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let lib = lib.clone();
    let id = input.id();
    let check = input.check.clone();
    let started = Instant::now();
    reader
        .try_send(Box::new(move || {
            let result = lib.checked_lyrics_with(id, &check);
            let _ = tx.send(result);
        }))
        .map_err(|_| error(ErrorCode::Io))?;
    loop {
        if !input.check.current() {
            return Err(error(ErrorCode::Cancelled));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(local) => return local.map_err(library_error),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
                if started.elapsed() < Duration::from_secs(15) => {}
            Err(_) => {
                input.check.cancel();
                return Err(error(ErrorCode::Io));
            }
        }
    }
}

// Serialized command I/O. The actor owns the queue, policy, cancellation and
// receipts. The blocking thread owns slow catalog, SAF, preference and cache work.
type WorkItem = Box<dyn FnOnce() + Send>;
pub(crate) type DiskResult = Result<Effect, ContractError>;
pub(crate) enum Effect {
    Unchanged,
    Settings(Preferences, Result<(), ContractError>),
    ArtistKeyChanged,
    Offset(Input),
    Choice(Input, bool),
    #[cfg(feature = "online-metadata")]
    ArtistLookup(Box<crate::metadata::artist_online::Work>),
    ArtistChoice(MetadataTarget, String, MetadataState),
    Cleared(bool),
    Lookup(Input, MetadataAction),
    #[cfg(feature = "online-metadata")]
    Join(JobId),
}
pub(super) struct Disk {
    actor: Sender<Msg>,
    pub(super) reader: Sender<LocalRead>,
    send: Option<Sender<WorkItem>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Disk {
    pub(super) fn submit(
        &self,
        shared: Arc<Shared>,
        lib: mpmp_library::Library,
        command: Command,
        manual: bool,
        check: LyricsCheck,
    ) -> Result<(), ContractError> {
        let reader = self.reader.clone();
        let actor = self.actor.clone();
        self.send
            .as_ref()
            .expect("disk worker is live")
            .send(Box::new(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    prepare(&shared, &lib, command, manual, check, &reader)
                }))
                .unwrap_or_else(|_| Err(error(ErrorCode::Io)));
                let _ = actor.send(Msg::MetadataDisk(Box::new(result)));
            }))
            .map_err(|_| error(ErrorCode::Io))
    }

    #[cfg(feature = "online-metadata")]
    pub(super) fn finish_artist(
        &self,
        shared: Arc<Shared>,
        lib: mpmp_library::Library,
        task: Arc<ArtistTask>,
        output: crate::metadata::artist_online::Output,
    ) -> Result<(), ContractError> {
        use crate::metadata::artist_online::{Input, Update};
        let actor = self.actor.clone();
        self.send
            .as_ref()
            .expect("disk worker is live")
            .send(Box::new(move || {
                let input = &task.work.input;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Input::load(&shared, &lib, input.view, input.name.clone())
                        .map(|current| (output, current))
                }))
                .unwrap_or_else(|_| Err(error(ErrorCode::Io)));
                let _ = actor.send(Msg::ArtistMetadata(Update::Done(task.id, Box::new(result))));
            }))
            .map_err(|_| error(ErrorCode::Io))
    }

    pub(super) fn new(actor: Sender<Msg>, shared: &Arc<Shared>) -> std::io::Result<Self> {
        let (reader, reads) = crossbeam_channel::bounded::<LocalRead>(1);
        // A bounded pool shared by page preflight and job reads. Never
        // put SAF on the runtime threads used for caching and publishing.
        for _ in 0..crate::metadata::READERS {
            let shared = shared.clone();
            let reads = reads.clone();
            std::thread::Builder::new()
                .name("lyrics-read".into())
                .spawn(move || {
                    while let Ok(read) = reads.recv() {
                        use std::sync::atomic::Ordering;
                        shared.busy_readers.fetch_add(1, Ordering::Relaxed);
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
                        shared.busy_readers.fetch_sub(1, Ordering::Relaxed);
                    }
                })?;
        }
        let (send, receive) = crossbeam_channel::unbounded::<WorkItem>();
        let thread = std::thread::Builder::new()
            .name("metadata-disk".into())
            .spawn(move || {
                while let Ok(work) = receive.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
                }
            })?;
        Ok(Self {
            actor,
            reader,
            send: Some(send),
            thread: Some(thread),
        })
    }
}
impl Drop for Disk {
    fn drop(&mut self) {
        self.send.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn prepare(
    shared: &Shared,
    lib: &mpmp_library::Library,
    command: Command,
    manual: bool,
    check: LyricsCheck,
    reader: &Sender<LocalRead>,
) -> DiskResult {
    let mut prefs = shared.data().prefs.clone();
    match command {
        Command::SetMetadataNetwork {
            enabled,
            allow_metered,
        } => {
            prefs.network_enabled = enabled;
            prefs.allow_metered = allow_metered;
        }
        Command::SetMetadataProvider { provider, enabled } => match provider.as_str() {
            ID => prefs.lrclib = enabled,
            crate::metadata::AUDIO_DB if shared.online => {
                prefs.theaudiodb = enabled;
                prefs.artist_source_replaced &= !enabled;
            }
            _ => return Err(error(ErrorCode::NotImplemented)),
        },
        Command::DismissArtistSourceNotice => prefs.artist_source_replaced = false,
        command @ (Command::SetTheaudiodbKey { .. } | Command::ClearTheaudiodbKey) => {
            let key = match command {
                Command::SetTheaudiodbKey { key } => Some(key.0),
                _ => None,
            };
            if shared.set_artist_key(key)? {
                lib.clear_audiodb_backoff().map_err(library_error)?;
                return Ok(Effect::ArtistKeyChanged);
            }
            return Ok(Effect::Unchanged);
        }
        Command::SetLyricsOffset { track, delay_ms } => {
            if delay_ms.is_some_and(|n| !(-10000..=10000).contains(&n)) {
                return Err(error(ErrorCode::OutOfRange).with_field("command.delay_ms"));
            }
            if let Some(track) = track {
                let input = Input::load(lib, track)?;
                return if lib
                    .set_lyrics_delay(input.id(), delay_ms)
                    .map_err(library_error)?
                {
                    Ok(Effect::Offset(input))
                } else {
                    Ok(Effect::Unchanged)
                };
            }
            prefs.lyrics_delay_ms = delay_ms.unwrap_or_default();
        }
        Command::ClearMetadataCache => {
            return lib
                .clear_metadata_cache()
                .map(Effect::Cleared)
                .map_err(library_error);
        }
        Command::LookupMetadata {
            target: MetadataTarget::ArtistImage { view, name },
            action,
        } => {
            crate::metadata::artist::validate(view, &name, "command.target.")?;
            if action == MetadataAction::Unknown {
                return Err(
                    ContractError::unknown_variant("metadata action").with_field("command.action")
                );
            }
            if matches!(
                action,
                MetadataAction::Search {
                    terms: Some(MetadataTerms::Unknown),
                    ..
                }
            ) {
                return Err(ContractError::unknown_variant("metadata terms")
                    .with_field("command.action.terms"));
            }
            #[cfg(feature = "online-metadata")]
            return Ok(shared
                .plan_artist(lib, view, name, action)?
                .map_or(Effect::Unchanged, |work| {
                    Effect::ArtistLookup(Box::new(work))
                }));
            #[cfg(not(feature = "online-metadata"))]
            {
                let _ = (view, name, action);
                return Err(error(ErrorCode::NotImplemented));
            }
        }
        Command::LookupMetadata { target, action } => {
            let track = target_id(target)?;
            let search = match &action {
                MetadataAction::Ensure => false,
                MetadataAction::Search { provider, terms } => {
                    if provider != ID {
                        return Err(error(ErrorCode::NotImplemented));
                    }
                    match terms {
                        Some(MetadataTerms::Lyrics {
                            title,
                            artist,
                            album,
                        }) if !valid_search_fields(title, artist, album.as_deref()) => {
                            return Err(
                                error(ErrorCode::OutOfRange).with_field("command.action.terms")
                            );
                        }
                        Some(MetadataTerms::Unknown | MetadataTerms::Artist { .. }) => {
                            return Err(ContractError::unknown_variant("metadata terms")
                                .with_field("command.action.terms"));
                        }
                        _ => {}
                    }
                    true
                }
                _ => {
                    return Err(ContractError::unknown_variant("metadata action")
                        .with_field("command.action"));
                }
            };
            let mut input = Input::load(lib, track)?;
            input.check = check;
            if !input.accessible(lib) {
                return Err(error(ErrorCode::RootReleased));
            }
            if input.choice.never {
                return Err(error(ErrorCode::MetadataDisabled));
            }
            // Use the status for this exact track and stamp. Explicit searches
            // remain available while repeated playback waits for a retry.
            if !search {
                let status = shared.status(&input);
                if status.error.is_some_and(|e| e.code == ErrorCode::Io)
                    && status
                        .retry_at_ms
                        .is_some_and(|until| until > shared.clock.unix_ms())
                {
                    return Ok(Effect::Unchanged);
                }
            }
            // An old automatic candidate list for a song without lyrics
            // must not suppress a new plain-text upgrade on playback.
            let auto_candidates = !manual
                && shared.data().views.get(&track).is_some_and(|v| {
                    input.matches(v)
                        && !v.manual_search
                        && v.expires > shared.clock.unix_ms()
                        && !v.candidates.is_empty()
                });
            if (manual || auto_candidates) && !search {
                // Capture the job before validating implicit terms. The active
                // search may use explicit terms on a filename-only track.
                #[cfg(feature = "online-metadata")]
                if let Some(job) = shared.status(&input).job {
                    return Ok(Effect::Join(job));
                }
                if input.choice.pinned.is_none() {
                    let started = Instant::now();
                    let local = preflight(lib, &input, reader);
                    tracing::debug!(
                        stage = "local",
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "metadata preflight"
                    );
                    let local = local?;
                    if !input.bind_local(local.as_ref()) {
                        return Ok(Effect::Unchanged);
                    }
                    if local.is_none() {
                        input.check.confirmed_absent(shared.clock.now());
                    }
                }
                if let Some((e, _)) = shared.cached(lib, &input, shared.clock.unix_ms())?
                    && entry_state(&e).is_some()
                {
                    #[cfg(feature = "online-metadata")]
                    let refresh = shared.online
                        && crate::metadata::lyrics_refresh(&input, &e).is_some()
                        && shared.data().allowed().is_ok();
                    #[cfg(not(feature = "online-metadata"))]
                    let refresh = false;
                    if !refresh {
                        return Ok(Effect::Unchanged);
                    }
                }
            }
            shared.data().allowed()?;
            if !input.valid()
                && !(input.choice.pinned.is_some() && !search
                    || matches!(action, MetadataAction::Search { terms: Some(_), .. }))
            {
                return Err(error(ErrorCode::InvalidRequest).with_field("command.action.terms"));
            }

            return Ok(Effect::Lookup(input, action));
        }
        #[cfg(feature = "online-metadata")]
        Command::SetMetadataChoice {
            target: MetadataTarget::ArtistImage { view, name },
            expected_revision,
            choice: MetadataChoice::Pin { candidate_id },
        } => {
            use crate::metadata::artist_online::PinPlan;
            return Ok(
                match shared.plan_artist_pin(
                    lib,
                    view,
                    name.clone(),
                    &expected_revision,
                    &candidate_id,
                )? {
                    PinPlan::Download(work) => Effect::ArtistLookup(work),
                    PinPlan::Committed(Some(revision)) => Effect::ArtistChoice(
                        MetadataTarget::ArtistImage { view, name },
                        revision,
                        MetadataState::NeedsChoice,
                    ),
                    PinPlan::Committed(None) => Effect::Unchanged,
                },
            );
        }
        Command::SetMetadataChoice {
            target: MetadataTarget::ArtistImage { view, name },
            expected_revision,
            choice,
        } => {
            return Ok(shared
                .artist_choice(lib, view, &name, &expected_revision, choice)?
                .map_or(Effect::Unchanged, |(revision, state)| {
                    Effect::ArtistChoice(
                        MetadataTarget::ArtistImage { view, name },
                        revision,
                        state,
                    )
                }));
        }
        Command::SetMetadataChoice {
            target,
            expected_revision,
            choice,
        } => {
            let track = target_id(target)?;
            if choice == MetadataChoice::Unknown {
                return Err(ContractError::unknown_variant("choice").with_field("command.choice"));
            }
            let input = Input::load(lib, track)?;
            let status = shared.status(&input);
            let stale = || error(ErrorCode::MetadataCandidateStale);
            if status.revision != expected_revision {
                return Err(stale());
            }
            let now = shared.clock.unix_ms();
            let mut next = Choice::default();
            let mut entry = None;
            match choice {
                MetadataChoice::Never => {
                    if input.choice.never {
                        return Ok(Effect::Unchanged);
                    }
                    next.never = true;
                }
                MetadataChoice::Auto => {
                    let has_view = shared.data().views.get(&track).is_some_and(|v| {
                        input.matches(v) && (!v.candidates.is_empty() || v.status.error.is_some())
                    });
                    if input.mode() == MetadataMode::Auto
                        && status.job.is_none()
                        && !has_view
                        && !lib
                            .has_lyrics_cache(input.id(), false, now)
                            .map_err(library_error)?
                    {
                        return Ok(Effect::Unchanged);
                    }
                }
                MetadataChoice::Pin { candidate_id } => {
                    if input.choice.never {
                        return Err(error(ErrorCode::MetadataDisabled));
                    }
                    let mut pinned = shared.candidate(&input, &candidate_id, now)?;
                    let remote_id = pinned.remote_id.as_deref().ok_or_else(stale)?;
                    pinned.key = Input::pin_key(remote_id);
                    next.pinned = pinned.remote_id.clone();
                    entry = Some(pinned);
                }
                _ => return Err(ContractError::unknown_variant("metadata choice")),
            }

            if !lib
                .publish_lyrics(
                    input.id(),
                    input.stamp.ok_or_else(stale)?,
                    Some(next),
                    entry,
                    now,
                )
                .map_err(library_error)?
            {
                return Err(stale());
            }

            return Ok(Effect::Choice(Input::load(lib, track)?, status.local_plain));
        }
        _ => unreachable!(),
    }
    {
        let d = shared.data();
        if d.prefs == prefs && !d.dirty {
            return Ok(Effect::Unchanged);
        }
    }
    let result = shared.save(&prefs);
    Ok(Effect::Settings(prefs, result))
}
