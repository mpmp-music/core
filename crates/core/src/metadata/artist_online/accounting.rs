use super::worker::Service;
use super::*;
use mpmp_library::metadata::SERVER_WAIT_LIMIT_MS;

#[derive(Default)]
pub(super) struct Batch {
    blocked: Option<(ContractError, Instant)>,
    outages: HashMap<&'static str, std::collections::HashSet<String>>,
}

enum Disposition {
    Block,
    Retry,
    Fail,
}

fn disposition(error: &ContractError) -> Disposition {
    use ErrorCode::*;
    match error.code {
        MetadataDisabled | MetadataOffline | MetadataMetered | MetadataKeyRejected
        | ProviderRateLimited | StorageFull | DeviceStorageFull | Db | Io | WriterStopped
        | LibraryDamaged | CorruptData | SchemaTooNew | CoreStopped => Disposition::Block,
        ProviderTimeout | ProviderUnavailable if error.details.retry_at_ms.is_some() => {
            Disposition::Block
        }
        Cancelled | RootReleased | ArtistNotFound | FileChanged | RescanNeeded
        | LocationChanged | JobBusy => Disposition::Retry,
        ProviderTimeout
        | ProviderUnavailable
        | MetadataCandidateStale
        | ProviderBadResponse
        | InvalidImage
        | ImageTooLarge
        | CoverEditUnsupported
        | CoverRecoveryRequired
        | CoverRecoveryNotFound
        | CoverRecoveryChanged
        | QueueConflict
        | PlaylistConflict
        | EntryNotCurrent
        | ActionConflict
        | JobNotFound
        | EntryNotFound
        | TrackNotFound
        | PlaylistNotFound
        | ItemNotFound
        | RootNotFound
        | AlbumNotFound
        | ConfirmationNotFound
        | NothingToUndo
        | EmptyContext
        | ActionNotFound
        | FileNotFound
        | AgentNotFound
        | GrantNotFound
        | InvalidJson
        | InvalidRequest
        | InvalidQuery
        | OutOfRange
        | NothingPlaying
        | NotADirectory
        | RootOverlaps
        | PathNotUnicode
        | PlaylistKindMismatch
        | NotInTrash
        | PlaylistInTrash
        | AlreadyUndone
        | BlankName
        | NotAnM3u
        | NotARegularFile
        | UnknownEncoding
        | AlreadyExists
        | IdempotencyKeyReused
        | NotGrantable
        | InvalidAgentName
        | InvalidLocation
        | LocationNotNormal
        | InvalidTag
        | UndoTooLarge
        | NotUndoable
        | SessionEnded
        | OriginNotAllowed
        | PathNotAllowed
        | ConfirmationRejected
        | ConfirmationExpired
        | PermissionDenied
        | UnknownCommand
        | UnknownQuery
        | UnknownField
        | UnknownVariant
        | NotImplemented
        | NeedsConfirmation
        | ScanPanicked
        | FileMissing
        | FileInUse
        | CueTrack
        | WriteFailed
        | FileReadOnly
        | TrackUnavailable
        | OpenFailed
        | UnsupportedFormat
        | DecodeError
        | OutputFailed
        | OutputSettingsConflict
        | OutputDeviceNotFound
        | OutputDeviceUnavailable
        | OutputModeUnsupported
        | OutputFormatUnsupported
        | ExclusiveUnavailable
        | PermissionsUnavailable
        | Unknown => Disposition::Fail,
    }
}

impl Shared {
    pub(crate) fn artist_batch_block(&self, library: &Library, now: i64) -> Option<ContractError> {
        if let Err(error) = self.data().artist_allowed() {
            return Some(error);
        }
        let stored = self.artist_views().batch.blocked.clone();
        if let Some((mut error, deadline)) = stored
            && let Some(until) = error.details.retry_at_ms
            && until > now
            && deadline > self.clock.now()
        {
            let remaining = deadline.saturating_duration_since(self.clock.now());
            error.details.retry_at_ms =
                Some(until.min(now.saturating_add_unsigned(remaining.as_millis() as u64)));
            return Some(error);
        }
        if library.artist_image_storage_full() {
            return Some(error(ErrorCode::StorageFull));
        }
        let mut latest = None;
        for service in [IDENTITY, AUDIO_DB, "theaudiodb_media"] {
            match library.capped_artist_backoff(service, now) {
                Ok((_, until))
                    if until > now
                        && latest.as_ref().is_none_or(|e: &ContractError| {
                            e.details.retry_at_ms < Some(until)
                        }) =>
                {
                    let mut e = artist_error(ErrorCode::ProviderRateLimited);
                    e.details.retry_at_ms = Some(until);
                    e.details.provider = Some(
                        if service == IDENTITY {
                            IDENTITY
                        } else {
                            AUDIO_DB
                        }
                        .into(),
                    );
                    latest = Some(e);
                }
                Ok(_) => {}
                Err(e) => return Some(library_error(e)),
            }
        }
        latest
    }

    /// The only terminal accounting path for an ensure, including actor-side
    /// cancellations and failures while publishing or rereading the result.
    pub(crate) fn account_artist_completion(
        &self,
        library: &Library,
        task: &Task,
        result: Result<u32>,
    ) -> (Result<u32>, bool) {
        let Action::Ensure = task.work.action else {
            return (result, false);
        };
        let background = task.work.background;
        let service = Service::from_task(task);
        let mut failure = match result {
            Ok(_) => {
                let mut views = self.artist_views();
                views.batch.outages.remove(service.key());
                if service.provider() == AUDIO_DB {
                    views.batch.outages.remove(IDENTITY);
                }
                return (result, false);
            }
            Err(error) => error,
        };
        let now = self.clock.unix_ms();
        let allowed = self.data().artist_allowed();
        if let Err(blocked) = allowed {
            if background {
                return (Err(blocked), true);
            }
            return (Err(failure), false);
        }
        let is_blocked = matches!(disposition(&failure), Disposition::Block);
        if is_blocked {
            return if background {
                self.block_artist_batch(failure, now)
            } else {
                (Err(failure), false)
            };
        }
        failure.details.provider = Some(service.provider().into());

        let outage = task.outage.load(Ordering::Acquire);
        if outage != 0
            && matches!(
                failure.code,
                ErrorCode::ProviderUnavailable | ErrorCode::ProviderTimeout
            )
        {
            let streak_ended = {
                let mut views = self.artist_views();
                let artists = views.batch.outages.entry(service.key()).or_default();
                artists.insert(mpmp_library::normalize(&task.work.input.name));
                if artists.len() >= 3 {
                    artists.clear();
                    true
                } else {
                    false
                }
            };
            if streak_ended {
                let until = now.saturating_add(if outage == 2 { 15 * 60_000 } else { 60_000 });
                if let Err(e) = library.set_metadata_backoff(service.key().into(), 1, until) {
                    return self.block_artist_batch(library_error(e), now);
                }
                failure.details.retry_at_ms = Some(until);
                return (Err(failure), background);
            }
        } else {
            self.artist_views().batch.outages.remove(service.key());
        }

        let input = &task.work.input;
        let evidence = match library.artist_evidence(input.library_view, &input.name) {
            Ok(evidence) => evidence,
            Err(e) => {
                let e = library_error(e);
                return if e.code == ErrorCode::ArtistNotFound {
                    (Err(failure), false)
                } else {
                    self.block_artist_batch(e, now)
                };
            }
        };
        let changed = evidence.input_hash != input.evidence.input_hash
            || evidence.choice_revision != input.evidence.choice_revision;
        let retry = changed || matches!(disposition(&failure), Disposition::Retry);
        if !background && retry {
            return (Err(failure), false);
        }
        match library.record_artist_attempt(&evidence, service.provider(), now, retry) {
            Ok(exhausted) => {
                if exhausted && failure.code == ErrorCode::Cancelled {
                    failure = artist_error(ErrorCode::ProviderUnavailable);
                    failure.details.provider = Some(service.provider().into());
                }
                (Err(failure), false)
            }
            Err(e) => self.block_artist_batch(library_error(e), now),
        }
    }

    fn block_artist_batch(&self, mut failure: ContractError, now: i64) -> (Result<u32>, bool) {
        if matches!(
            failure.code,
            ErrorCode::Io
                | ErrorCode::DeviceStorageFull
                | ErrorCode::Db
                | ErrorCode::WriterStopped
                | ErrorCode::LibraryDamaged
                | ErrorCode::CorruptData
                | ErrorCode::SchemaTooNew
                | ErrorCode::CoreStopped
        ) {
            failure
                .details
                .retry_at_ms
                .get_or_insert(now.saturating_add(60_000));
        }
        if let Some(until) = failure.details.retry_at_ms {
            let wait = until.saturating_sub(now).max(0) as u64;
            let deadline =
                self.clock.now() + Duration::from_millis(wait.min(SERVER_WAIT_LIMIT_MS as u64));
            self.artist_views().batch.blocked = Some((failure.clone(), deadline));
        }
        (Err(failure), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_device_blocks_the_search_with_its_own_reason() {
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        let failure = library_error(full.into());
        assert_eq!(failure.code, ErrorCode::DeviceStorageFull);
        let shared = Shared::new(None, &Default::default());
        let (Err(failure), true) = shared.block_artist_batch(failure, 1_000) else {
            panic!("a full device holds for every artist");
        };
        assert_eq!(failure.details.retry_at_ms, Some(61_000));
        assert!(matches!(disposition(&failure), Disposition::Block));
    }
}
