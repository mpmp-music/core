use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mpmp_library::metadata::artist::{
    ArtistChoice, ArtistImagePage, ArtistImageRef, PreparedArtistImage, artist_page_key,
};
use mpmp_library::{AlbumKey, CoverArt, Library};
use sha2::{Digest, Sha256};

use super::{Shared, error, library_error, token};
use crate::contract::*;

const MAX_REFERENCES: usize = 4096;
const MAX_FAILURES: usize = 256;
const STAGED_LIFETIME: Duration = Duration::from_secs(300);
const RETRY_COVER: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Issued {
    view: ArtistView,
    name: String,
    touched: u64,
    cover_only: bool,
}

#[derive(Default)]
struct State {
    refs: HashMap<String, Issued>,
    tick: u64,
    failed: VecDeque<FailedCover>,
    photo_epoch: u64,
}

struct FailedCover {
    key: String,
    stamp: String,
    track: TrackId,
    until: Instant,
}

struct Staged {
    token: String,
    key: String,
    expires: Instant,
    image: PreparedArtistImage,
}

pub(crate) struct ArtistImages {
    secret: String,
    state: Mutex<State>,
    staged: Mutex<Vec<Staged>>,
}

impl ArtistImages {
    pub(super) fn new() -> Self {
        Self {
            secret: token(),
            state: Mutex::default(),
            staged: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn choice_revision(&self, key: &str, revision: i64) -> String {
        self.hash(&[b"choice", key.as_bytes(), &revision.to_le_bytes()])
    }

    fn hash(&self, fields: &[&[u8]]) -> String {
        let mut h = Sha256::new();
        h.update(self.secret.as_bytes());
        for field in fields {
            h.update((field.len() as u64).to_le_bytes());
            h.update(field);
        }
        format!("{:x}", h.finalize())
    }

    fn image_revision(
        &self,
        page: &ArtistImagePage,
        image: &ArtistImageRef,
        cover_only: bool,
    ) -> String {
        let choice = page.choice_revision.to_le_bytes();
        match image {
            ArtistImageRef::Cover(cover) => self.hash(&[
                if cover_only { b"album-cover" } else { b"cover" },
                page.key.as_bytes(),
                &choice,
                cover.stamp.as_bytes(),
                cover.album.as_str().as_bytes(),
                cover.title.as_bytes(),
                &page.cover_root_version.to_le_bytes(),
            ]),
            ArtistImageRef::Custom { hash, .. } => {
                self.hash(&[b"custom", page.key.as_bytes(), &choice, hash.as_bytes()])
            }
            ArtistImageRef::Photo(photo) => self.hash(&[
                b"photo",
                page.key.as_bytes(),
                &choice,
                photo.asset.provider.as_bytes(),
                photo.asset.remote_id.as_bytes(),
                photo.asset.revision.as_bytes(),
                photo.content_hash.as_bytes(),
                &self.state().photo_epoch.to_le_bytes(),
            ]),
        }
    }

    fn page(
        &self,
        lib: &Library,
        view: ArtistView,
        name: &str,
        now: i64,
        photos: bool,
        field: &str,
    ) -> Result<ArtistImagePage, ContractError> {
        let view = validate(view, name, field)?;
        let key = artist_page_key(view, name);
        let failed = self.failed_for(&key);
        lib.artist_image_reference(view, name, &failed, now, photos)
            .map_err(library_error)
    }

    fn failed_for(&self, key: &str) -> Vec<String> {
        let at = Instant::now();
        let mut state = self.state();
        state.failed.retain(|failure| failure.until > at);
        state
            .failed
            .iter()
            .filter(|failure| failure.key == key)
            .map(|failure| failure.stamp.clone())
            .collect()
    }

    fn project(
        &self,
        page: ArtistImagePage,
        view: ArtistView,
        name: String,
        status: MetadataStatus,
        cover_only: bool,
    ) -> QueryResult {
        let image = page.image.as_ref().map(|reference| {
            let revision = self.image_revision(&page, reference, cover_only);
            let mut state = self.state();
            state.tick += 1;
            let tick = state.tick;
            if state.refs.len() >= MAX_REFERENCES && !state.refs.contains_key(&revision) {
                state.refs.retain(|_, entry| {
                    entry.touched > tick.saturating_sub((MAX_REFERENCES / 2) as u64)
                });
            }
            state.refs.insert(
                revision.clone(),
                Issued {
                    view,
                    name,
                    touched: tick,
                    cover_only,
                },
            );
            match reference {
                ArtistImageRef::Cover(cover) => ArtistImage::AlbumCover {
                    album_key: cover.album.0.clone(),
                    album_title: cover.title.clone(),
                    art_track: TrackId(cover.track.0),
                    cover_revision: cover.cover_revision.clone(),
                    revision,
                },
                ArtistImageRef::Custom { width, height, .. } => ArtistImage::Custom {
                    revision,
                    width: *width,
                    height: *height,
                },
                ArtistImageRef::Photo(photo) => ArtistImage::Photo {
                    revision,
                    width: photo.width,
                    height: photo.height,
                    provider: photo.asset.provider.clone(),
                    attribution: attribution(&photo.asset.attribution),
                },
            }
        });
        QueryResult::ArtistImage { image, status }
    }

    fn status(&self, page: &ArtistImagePage) -> MetadataStatus {
        let mode = match page.choice {
            ArtistChoice::Auto => MetadataMode::Auto,
            ArtistChoice::Custom { .. } => MetadataMode::Custom,
            ArtistChoice::Never => MetadataMode::Never,
            ArtistChoice::Review => MetadataMode::Review,
            ArtistChoice::Pin { .. } => MetadataMode::Pin,
            ArtistChoice::AlbumCover { .. } => MetadataMode::AlbumCover,
        };
        let photo = match &page.image {
            Some(ArtistImageRef::Photo(photo)) => Some(photo),
            _ => None,
        };
        MetadataStatus {
            local_plain: false,
            mode,
            revision: self.choice_revision(&page.key, page.choice_revision),
            state: if mode == MetadataMode::Never {
                MetadataState::Blocked
            } else if page.lookup_state.as_deref() == Some("not_found") {
                MetadataState::NotFound
            } else if page.needs_choice || page.lookup_state.as_deref() == Some("needs_choice") {
                MetadataState::NeedsChoice
            } else if photo.is_some()
                || matches!(page.image, Some(ArtistImageRef::Custom { .. }))
                || mode == MetadataMode::AlbumCover
            {
                MetadataState::Ready
            } else {
                MetadataState::Idle
            },
            job: None,
            stage: None,
            provider: photo.map(|p| p.asset.provider.clone()),
            updated_at_ms: photo.map(|p| p.checked_at_ms),
            retry_at_ms: None,
            error: None,
        }
    }

    pub(crate) fn retry_covers(&self, tracks: &[TrackId]) {
        self.state()
            .failed
            .retain(|failure| !tracks.contains(&failure.track));
    }

    pub(crate) fn revoke_photos(&self) {
        self.state().photo_epoch += 1;
    }
}

pub(crate) fn validate(
    view: ArtistView,
    name: &str,
    field: &str,
) -> Result<mpmp_library::ArtistView, ContractError> {
    if name.len() > MAX_ARTIST_NAME_BYTES {
        return Err(error(ErrorCode::OutOfRange).with_field(format!("{field}name")));
    }
    match view {
        ArtistView::Person => Ok(mpmp_library::ArtistView::Person),
        ArtistView::AlbumGroup => Ok(mpmp_library::ArtistView::AlbumGroup),
        ArtistView::Unknown => {
            Err(ContractError::unknown_variant("artist view").with_field(format!("{field}view")))
        }
    }
}

pub(super) fn attribution(a: &mpmp_library::metadata::artist::Attribution) -> Attribution {
    Attribution {
        title: a.title.clone(),
        author: a.author.clone(),
        credit: a.credit.clone(),
        source_url: a.source_url.clone(),
        license: a.license.clone(),
        version: a.version.clone(),
        jurisdiction: a.jurisdiction.clone(),
        license_url: a.license_url.clone(),
        pd_basis: a.pd_basis.clone(),
        notices: a.notices.clone(),
        changes: a.changes.clone(),
    }
}

impl Shared {
    pub(crate) fn query_artist_backlog(
        &self,
        library: &Library,
        query: Query,
    ) -> Result<QueryResult, ContractError> {
        let now = self.clock.unix_ms();
        // Reading goes on if this fails; the lookups would not.
        let capped = library.cap_artist_cache_times(now).map_err(library_error);
        #[cfg(feature = "online-metadata")]
        let (blocked, active) = if self.online {
            (
                self.artist_batch_block(library, now),
                self.active_artist_targets(),
            )
        } else {
            (Some(error(ErrorCode::NotImplemented)), Default::default())
        };
        #[cfg(not(feature = "online-metadata"))]
        let (blocked, active) = (Some(error(ErrorCode::NotImplemented)), Default::default());
        let blocked = blocked.or(capped.err());
        let (limit, offset, choice_limit, view) = match query {
            Query::ArtistPhotoBacklog { limit, view } => (
                if blocked.is_none() { limit.min(100) } else { 0 },
                0,
                0,
                view,
            ),
            Query::ArtistPhotoChoices {
                offset,
                limit,
                view,
            } => (0, offset, limit.min(100), view),
            _ => unreachable!("artist backlog queries"),
        };
        let view = validate(view, "", "")?;
        let (report, blocked) =
            match library.artist_photo_backlog(view, now, limit, offset, choice_limit, &active) {
                Ok(report) => (report, blocked),
                Err(e) if matches!(query, Query::ArtistPhotoBacklog { .. }) => {
                    (Default::default(), Some(library_error(e)))
                }
                Err(e) => return Err(library_error(e)),
            };
        Ok(if matches!(query, Query::ArtistPhotoChoices { .. }) {
            QueryResult::ArtistPhotoChoices {
                total: report.needs_choice,
                names: report.choices,
            }
        } else {
            QueryResult::ArtistPhotoBacklog {
                total: report.total,
                with_picture: report.with_picture,
                remaining: report.remaining,
                needs_choice: report.needs_choice,
                nothing_found: report.nothing_found,
                failed: report.failed,
                excluded: report.excluded,
                next: report.next,
                blocked,
            }
        })
    }

    pub(crate) fn stage_metadata_file(
        &self,
        lib: &Library,
        target: MetadataTarget,
        bytes: &[u8],
    ) -> Result<String, ContractError> {
        let MetadataTarget::ArtistImage { view, name } = target else {
            return Err(error(ErrorCode::InvalidRequest).with_field("target"));
        };
        let view = validate(view, &name, "target.")?;
        let key = lib.artist_evidence(view, &name).map_err(library_error)?.key;
        let mut staged = self
            .artist_images
            .staged
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        staged.retain(|entry| entry.expires > self.clock.now());
        if staged.len() >= 4 && !staged.iter().any(|entry| entry.key == key) {
            return Err(error(ErrorCode::JobBusy));
        }
        let image = Library::prepare_custom_artist_image(bytes).map_err(library_error)?;
        let token = token();
        staged.retain(|entry| entry.key != key);
        staged.push(Staged {
            token: token.clone(),
            key,
            expires: self.clock.now() + STAGED_LIFETIME,
            image,
        });
        Ok(token)
    }

    pub(crate) fn artist_choice(
        &self,
        lib: &Library,
        view: ArtistView,
        name: &str,
        expected: &str,
        next: MetadataChoice,
    ) -> Result<Option<(String, MetadataState)>, ContractError> {
        let image = &self.artist_images;
        if next == MetadataChoice::Unknown {
            return Err(
                ContractError::unknown_variant("artist image choice").with_field("command.choice")
            );
        }
        let library_view = validate(view, name, "command.target.")?;
        let photos = self.photos_visible();
        let page = image.page(
            lib,
            view,
            name,
            self.clock.unix_ms(),
            photos,
            "command.target.",
        )?;
        #[cfg(feature = "online-metadata")]
        let current =
            self.artist_choice_revision_matches(&page.key, page.choice_revision, expected);
        #[cfg(not(feature = "online-metadata"))]
        let current = expected == image.choice_revision(&page.key, page.choice_revision);
        if !current {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        if let MetadataChoice::Custom { token } = next {
            let staged = {
                let mut staged = image.staged.lock().unwrap_or_else(|e| e.into_inner());
                staged.retain(|entry| entry.expires > self.clock.now());
                let index = staged
                    .iter()
                    .position(|entry| entry.key == page.key && entry.token == token)
                    .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))?;
                staged.swap_remove(index)
            };
            let revision = lib
                .set_custom_artist_image(library_view, name, page.choice_revision, staged.image)
                .map_err(library_error)?;
            return Ok(revision.map(|revision| {
                (
                    image.choice_revision(&page.key, revision),
                    MetadataState::Ready,
                )
            }));
        }
        let (next, state) = match next {
            MetadataChoice::Auto => (ArtistChoice::Auto, MetadataState::Idle),
            MetadataChoice::Never => (ArtistChoice::Never, MetadataState::Blocked),
            MetadataChoice::Review if self.online => {
                (ArtistChoice::Review, MetadataState::NeedsChoice)
            }
            MetadataChoice::AlbumCover { album_key } => (
                ArtistChoice::AlbumCover {
                    album: AlbumKey(album_key),
                },
                MetadataState::Ready,
            ),
            _ => {
                return Err(ContractError::unknown_variant("artist image choice")
                    .with_field("command.choice"));
            }
        };
        let revision = lib
            .set_artist_choice(
                library_view,
                name,
                page.choice_revision,
                next,
                &image.failed_for(&page.key),
            )
            .map_err(library_error)?;
        Ok(revision.map(|revision| (image.choice_revision(&page.key, revision), state)))
    }

    pub(super) fn photos_visible(&self) -> bool {
        self.data().photos_visible()
    }

    pub(crate) fn artist_image_bytes(
        &self,
        lib: &Library,
        revision: &str,
        max_edge: u32,
    ) -> Result<Option<CoverArt>, ContractError> {
        let images = &self.artist_images;
        let Some(Issued {
            view,
            name,
            cover_only,
            ..
        }) = images.state().refs.get(revision).cloned()
        else {
            #[cfg(feature = "online-metadata")]
            return self.artist_preview(lib, revision);
            #[cfg(not(feature = "online-metadata"))]
            return Ok(None);
        };
        let current = || -> Result<Option<ArtistImagePage>, ContractError> {
            let page = if cover_only {
                let library_view = validate(view, &name, "")?;
                let key = artist_page_key(library_view, &name);
                lib.artist_album_cover_reference(
                    library_view,
                    &name,
                    &images.failed_for(&key),
                    self.clock.unix_ms(),
                )
                .map_err(library_error)
            } else {
                images.page(
                    lib,
                    view,
                    &name,
                    self.clock.unix_ms(),
                    self.photos_visible(),
                    "",
                )
            };
            match page {
                Ok(page)
                    if page.image.as_ref().is_some_and(|image| {
                        images.image_revision(&page, image, cover_only) == revision
                    }) =>
                {
                    Ok(Some(page))
                }
                Ok(_) => Ok(None),
                Err(e) if e.code == ErrorCode::ArtistNotFound => Ok(None),
                Err(e) => Err(e),
            }
        };
        let Some(page) = current()? else {
            return Ok(None);
        };
        let image = match page.image.expect("revision names an image") {
            ArtistImageRef::Cover(cover) => {
                let Some(_lease) = lib.cover_lease(cover.track).map_err(library_error)? else {
                    return Ok(None);
                };
                match lib.artist_cover_thumbnail(cover.track, max_edge) {
                    Ok(Some(art)) if current()?.is_some() => return Ok(Some(art)),
                    Ok(Some(_)) => return Ok(None),
                    Err(e) if e.is_damaged() => return Err(library_error(e)),
                    Err(mpmp_library::LibraryError::RootReleased(_)) => return Ok(None),
                    _ => {
                        let mut state = images.state();
                        if !state
                            .failed
                            .iter()
                            .any(|f| f.key == page.key && f.stamp == cover.stamp)
                        {
                            if state.failed.len() >= MAX_FAILURES {
                                state.failed.pop_front();
                            }
                            state.failed.push_back(FailedCover {
                                key: page.key,
                                stamp: cover.stamp,
                                track: TrackId(cover.track.0),
                                until: Instant::now() + RETRY_COVER,
                            });
                        }
                        None
                    }
                }
            }
            ArtistImageRef::Custom { hash, .. } => lib
                .read_custom_artist_image(&hash, max_edge)
                .map_err(library_error)?,
            ArtistImageRef::Photo(photo) => lib
                .read_artist_photo(&photo, max_edge)
                .map_err(library_error)?,
        };
        Ok(if image.is_some() && current()?.is_some() {
            image
        } else {
            None
        })
    }

    pub(crate) fn artist_album_cover(
        &self,
        lib: &Library,
        view: ArtistView,
        name: String,
    ) -> Result<QueryResult, ContractError> {
        let library_view = validate(view, &name, "")?;
        let key = artist_page_key(library_view, &name);
        let page = lib
            .artist_album_cover_reference(
                library_view,
                &name,
                &self.artist_images.failed_for(&key),
                self.clock.unix_ms(),
            )
            .map_err(library_error)?;
        let status = self.artist_images.status(&page);
        Ok(self.artist_images.project(page, view, name, status, true))
    }

    pub(super) fn query_artist(
        &self,
        lib: &Library,
        view: ArtistView,
        name: String,
        status_only: bool,
    ) -> Result<QueryResult, ContractError> {
        let photos = self.photos_visible();
        let now = self.clock.unix_ms();
        let page = if status_only {
            let library_view = validate(view, &name, "target.")?;
            let key = artist_page_key(library_view, &name);
            lib.artist_image_page(
                library_view,
                &name,
                &self.artist_images.failed_for(&key),
                now,
                photos,
            )
            .map_err(library_error)?
        } else {
            self.artist_images.page(lib, view, &name, now, photos, "")?
        };
        let status = self.artist_images.status(&page);
        #[cfg(feature = "online-metadata")]
        let status = {
            let mut status = status;
            self.artist_status_overlay(&page.key, page.choice_revision, &mut status);
            status
        };
        let mut status = status;
        if page.custom_missing
            && let ArtistChoice::Custom { hash } = &page.choice
            && lib
                .mark_custom_artist_image_missing(hash)
                .map_err(library_error)?
        {
            status.error = Some(error(ErrorCode::FileMissing));
        }
        Ok(if status_only {
            QueryResult::MetadataStatus { status }
        } else {
            self.artist_images.project(page, view, name, status, false)
        })
    }
}
