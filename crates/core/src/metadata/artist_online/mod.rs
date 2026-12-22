use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use mpmp_library::metadata::artist::{
    ArtistAsset, ArtistChoice, ArtistEvidence, ArtistPhotoRef, ArtistPhotoState, ArtistPublication,
};
use mpmp_library::{CoverArt, Library};
use tokio::sync::Notify;

use super::AUDIO_DB;
use super::artist::{attribution, validate};
const IDENTITY: &str = "musicbrainz";
use super::provider::{ArtistHit, ImageHit, Transport};
use super::{Result, Shared, error, library_error, token, valid_field};
use crate::actor::Msg;
use crate::contract::*;

mod accounting;
mod resolve;
mod worker;
pub(crate) use worker::Worker;

const PERSON_LIMIT: usize = 15;
const PAGE_TTL: i64 = 10 * 60 * 1000;
const FRESH: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Clone)]
pub(crate) struct Input {
    pub view: ArtistView,
    pub library_view: mpmp_library::ArtistView,
    pub name: String,
    pub evidence: ArtistEvidence,
    pub choice: ArtistChoice,
    pub photo: Option<ArtistPhotoRef>,
}

impl Input {
    pub(crate) fn load(
        shared: &Shared,
        library: &Library,
        view: ArtistView,
        name: String,
    ) -> Result<Self> {
        let library_view = validate(view, &name, "command.target.")?;
        let page = library
            .artist_image_page(
                library_view,
                &name,
                &[],
                shared.clock.unix_ms(),
                shared.photos_visible(),
            )
            .map_err(library_error)?;
        let evidence = library
            .artist_evidence(library_view, &name)
            .map_err(library_error)?;
        if evidence.choice_revision != page.choice_revision {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        let photo = match page.image {
            Some(mpmp_library::metadata::artist::ArtistImageRef::Photo(photo)) => Some(*photo),
            _ => None,
        };
        Ok(Self {
            view,
            library_view,
            name,
            evidence,
            photo,
            choice: page.choice,
        })
    }

    pub(crate) fn target(&self) -> MetadataTarget {
        MetadataTarget::ArtistImage {
            view: self.view,
            name: self.name.clone(),
        }
    }

    fn key(&self) -> &str {
        &self.evidence.key
    }

    fn matches(&self, view: &View) -> bool {
        self.evidence.input_hash == view.input_hash && self.evidence.choice_revision == view.choice
    }

    fn pinned_id(&self) -> Option<&str> {
        match &self.choice {
            ArtistChoice::Pin { artist_mbid, .. } => Some(artist_mbid),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Action {
    Ensure,
    Search(String),
    Images(Person),
    PinnedImages,
    Preview {
        id: String,
        image: Image,
        expires: i64,
    },
    Pin(Image),
}

impl Action {
    fn browsing(&self) -> bool {
        matches!(
            self,
            Self::Search(_) | Self::Images(_) | Self::PinnedImages | Self::Preview { .. }
        )
    }
}

#[derive(Clone)]
pub(crate) struct Person {
    pub hit: ArtistHit,
    pub requested_mbid: Option<String>,
    pub score: u8,
    pub corroborated: bool,
    pub matched_albums: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct Image {
    pub person: Person,
    pub hit: ImageHit,
}
impl Image {
    fn identity(&self) -> &str {
        if let Some(path) = &self.hit.download {
            return path.path();
        }
        &self.hit.title
    }

    fn asset(&self) -> ArtistAsset {
        let identity = self.identity();
        ArtistAsset {
            provider: AUDIO_DB.into(),
            remote_id: format!("{}:{identity}", self.person.hit.mbid),
            revision: self.hit.revision.clone(),
            artist_mbid: self.person.hit.mbid.clone(),
            qid: String::new(),
            file_title: identity.into(),
            attribution: self.hit.attribution.clone(),
        }
    }
}

#[derive(Clone)]
enum Candidate {
    Person(Box<Person>),
    Image(Box<Image>),
}

#[derive(Clone)]
struct Row {
    id: String,
    candidate: Candidate,
    preview: Option<String>,
}

impl Row {
    fn public(&self, name: &str) -> MetadataCandidate {
        let provider = AUDIO_DB.into();
        let candidate_id = self.id.clone();
        let reasons = |person: &Person| {
            let mut list = Vec::new();
            if person.score == 100 {
                list.push("tag_mbid".into());
            }
            if person.corroborated {
                list.push("album_match".into());
            }
            list
        };
        match &self.candidate {
            Candidate::Person(person) => {
                let hit = &person.hit;
                MetadataCandidate::Person {
                    candidate_id,
                    provider,
                    score: person.score,
                    reasons: reasons(person),
                    mbid: hit.mbid.clone(),
                    name: hit.name.clone(),
                    aliases: hit.aliases.clone(),
                    kind: hit.kind.clone(),
                    area: hit.area.clone(),
                    years: hit.years.clone(),
                    disambiguation: hit.disambiguation.clone(),
                    matched_albums: person.matched_albums.clone(),
                    matched_name: resolve::matched_name(name, hit),
                }
            }
            Candidate::Image(image) => MetadataCandidate::Image {
                candidate_id,
                provider: AUDIO_DB.into(),
                score: image.person.score,
                reasons: reasons(&image.person),
                mbid: image.person.hit.mbid.clone(),
                title: image.hit.title.clone(),
                width: image.hit.width,
                height: image.hit.height,
                attribution: attribution(&image.hit.attribution),
                preview_revision: self.preview.clone(),
                wide: !image.hit.preferred,
            },
        }
    }
}

struct View {
    status: MetadataStatus,
    choice: i64,
    input_hash: String,
    rows: Vec<Row>,
    expires: i64,
    page_failure: Option<MetadataStatus>,
}

struct Preview {
    revision: String,
    key: String,
    view: ArtistView,
    name: String,
    choice: i64,
    input_hash: String,
    expires: i64,
    art: CoverArt,
}

#[derive(Default)]
pub(crate) struct Views {
    pages: HashMap<String, View>,
    previews: VecDeque<Preview>,
    batch: accounting::Batch,
}

impl Views {
    fn set(&mut self, input: &Input, status: MetadataStatus, reset: bool) {
        let key = input.key();
        if self.pages.len() >= 32
            && !self.pages.contains_key(key)
            && let Some(old) = self
                .pages
                .iter()
                .filter(|(_, v)| v.status.job.is_none())
                .min_by_key(|(_, v)| v.status.updated_at_ms)
                .map(|(key, _)| key.clone())
        {
            self.remove(&old);
        }
        if self.pages.get(key).is_some_and(|view| !input.matches(view)) {
            self.remove(key);
        }
        if reset {
            if let Some(view) = self.pages.get_mut(key) {
                view.rows.clear();
                view.expires = 0;
            }
            self.previews.retain(|p| p.key != key);
        }
        self.pages
            .entry(key.to_owned())
            .and_modify(|v| v.status = status.clone())
            .or_insert_with(|| View {
                status,
                choice: input.evidence.choice_revision,
                input_hash: input.evidence.input_hash.clone(),
                rows: Vec::new(),
                expires: 0,
                page_failure: None,
            });
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.pages.remove(key);
        self.previews.retain(|p| p.key != key);
    }

    pub(crate) fn clear(&mut self) {
        self.pages.clear();
        self.previews.clear();
        self.batch = accounting::Batch::default();
    }
}

pub(crate) struct Work {
    pub background: bool,
    pub input: Input,
    pub action: Action,
}

pub(crate) struct Task {
    pub id: JobId,
    pub work: Work,
    pub queued_until: Instant,
    clock: Arc<dyn super::Clock>,
    budget: std::sync::Mutex<TaskBudget>,
    pause_changed: Notify,
    pub started: AtomicBool,
    background: AtomicBool,
    generation: u64,
    cancelled: AtomicBool,
    signal: Notify,
    permit: ArtistPublication,
    service: AtomicU8,
    outage: AtomicU8,
}

#[derive(Default)]
struct TaskBudget {
    started: Option<Instant>,
    paused: Option<Instant>,
    excluded: Duration,
}

impl Task {
    pub(crate) fn new(id: JobId, work: Work, shared: &Shared) -> Self {
        Self {
            id,
            background: AtomicBool::new(work.background),
            work,
            queued_until: shared.clock.now() + Duration::from_secs(300),
            clock: shared.clock.clone(),
            budget: Default::default(),
            pause_changed: Notify::new(),
            generation: shared.data().artist_generation,
            started: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            signal: Notify::new(),
            permit: ArtistPublication::default(),
            service: AtomicU8::new(0),
            outage: AtomicU8::new(0),
        }
    }

    pub(crate) fn background(&self) -> bool {
        self.background.load(Ordering::Acquire)
    }

    pub(crate) fn promote(&self) {
        self.background.store(false, Ordering::Release);
    }

    fn budget(&self) -> std::sync::MutexGuard<'_, TaskBudget> {
        self.budget.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn start(&self) {
        self.budget().started = Some(self.clock.now());
    }

    fn paused(&self) -> bool {
        self.budget().paused.is_some()
    }

    pub(crate) fn pause(&self, paused: bool) {
        let now = self.clock.now();
        let mut budget = self.budget();
        match (paused, budget.paused) {
            (true, None) => budget.paused = Some(now),
            (false, Some(at)) => {
                budget.paused = None;
                budget.excluded += now.saturating_duration_since(at);
            }
            _ => return,
        }
        self.pause_changed.notify_one();
    }

    fn deadline(&self) -> Instant {
        let budget = self.budget();
        let paused = budget.paused.map_or(Duration::ZERO, |at| {
            self.clock.now().saturating_duration_since(at)
        });
        budget.started.expect("started") + Duration::from_secs(90) + budget.excluded + paused
    }

    pub(crate) fn cancel(&self, shared: &Shared) {
        self.permit.cancel();
        let _d = shared.data();
        self.cancelled.store(true, Ordering::Release);
        self.signal.notify_one();
    }
}

pub(crate) struct Output {
    pub state: MetadataState,
    rows: Option<Vec<Candidate>>,
    preview: Option<(String, CoverArt)>,
    pinned_asset: Option<(&'static str, String, String)>,
}
impl Output {
    fn state(state: MetadataState) -> Self {
        Self {
            state,
            rows: None,
            preview: None,
            pinned_asset: None,
        }
    }
    fn rows(rows: Vec<Candidate>) -> Self {
        Self {
            state: if rows.is_empty() {
                MetadataState::NotFound
            } else if rows.iter().any(|row| matches!(row, Candidate::Person(_))) {
                MetadataState::NeedsChoice
            } else {
                MetadataState::Ready
            },
            rows: Some(rows),
            preview: None,
            pinned_asset: None,
        }
    }
}

pub(crate) enum SearchUpdate {
    People(Vec<Person>),
    Albums { mbid: String, titles: Vec<String> },
}

pub(crate) enum Update {
    Settings,
    Search(JobId, SearchUpdate),
    Progress(JobId, MetadataStage),
    Solved(JobId, Box<Result<Output>>),
    Done(JobId, Box<Result<(Output, Input)>>),
}

impl Shared {
    pub(crate) fn artist_views(&self) -> std::sync::MutexGuard<'_, Views> {
        self.artist_views.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn active_artist_targets(&self) -> std::collections::HashSet<String> {
        self.artist_views()
            .pages
            .iter()
            .filter(|(_, view)| view.status.job.is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(crate) fn plan_artist(
        &self,
        library: &Library,
        view: ArtistView,
        name: String,
        action: MetadataAction,
    ) -> Result<Option<Work>> {
        if !self.online {
            return Err(error(ErrorCode::NotImplemented));
        }
        let input = Input::load(self, library, view, name)?;
        if matches!(input.choice, ArtistChoice::Never) {
            return if matches!(
                action,
                MetadataAction::Ensure | MetadataAction::EnsureBackground
            ) {
                Ok(None)
            } else {
                Err(artist_error(ErrorCode::MetadataDisabled))
            };
        }
        let now = self.clock.unix_ms();
        let background = action == MetadataAction::EnsureBackground;
        library.cap_artist_cache_times(now).map_err(library_error)?;
        let action = match action {
            MetadataAction::EnsureBackground => {
                if let Some(error) = self.artist_batch_block(library, now) {
                    return Err(error);
                }
                let state = library
                    .artist_photo_state(input.library_view, &input.name, now)
                    .map_err(library_error)?;
                if state != ArtistPhotoState::Remaining {
                    return Ok(None);
                }
                Action::Ensure
            }
            MetadataAction::Ensure => {
                if !input.evidence.allows_lookup(&input.choice)
                    || input.photo.as_ref().is_some_and(|photo| {
                        input.pinned_id().is_some()
                            || photo.checked_at_ms > now.saturating_sub(FRESH)
                    })
                {
                    return Ok(None);
                }
                self.data().artist_allowed()?;
                for source in [IDENTITY, AUDIO_DB] {
                    if library
                        .artist_negative(&input.evidence, source, now)
                        .map_err(library_error)?
                        .is_some()
                    {
                        return Ok(None);
                    }
                }
                Action::Ensure
            }
            MetadataAction::Search { provider, terms } if provider == AUDIO_DB => {
                let name = match terms {
                    Some(MetadataTerms::Artist { name }) => name,
                    None => input.name.clone(),
                    _ => {
                        return Err(
                            error(ErrorCode::InvalidRequest).with_field("command.action.terms")
                        );
                    }
                };
                if !valid_field(name.trim()) {
                    return Err(
                        error(ErrorCode::OutOfRange).with_field("command.action.terms.name")
                    );
                }
                Action::Search(name.trim().to_owned())
            }
            MetadataAction::Images {
                candidate_id: Some(id),
            } => match self.artist_candidate(&input, &id, None)?.candidate {
                Candidate::Person(person) => Action::Images(*person),
                _ => return Err(error(ErrorCode::MetadataCandidateStale)),
            },
            MetadataAction::Images { candidate_id: None }
                if input.pinned_id().is_some() || input.photo.is_some() =>
            {
                Action::PinnedImages
            }
            MetadataAction::Preview { candidate_id } => {
                let row = self.artist_candidate(&input, &candidate_id, None)?;
                if row.preview.as_ref().is_some_and(|rev| {
                    self.artist_views()
                        .previews
                        .iter()
                        .any(|p| p.revision == *rev && p.expires > now)
                }) {
                    return Ok(None);
                }
                let Candidate::Image(image) = row.candidate else {
                    return Err(error(ErrorCode::MetadataCandidateStale));
                };
                let expires = self
                    .artist_views()
                    .pages
                    .get(input.key())
                    .filter(|view| {
                        input.matches(view) && view.rows.iter().any(|row| row.id == candidate_id)
                    })
                    .map(|view| view.expires)
                    .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))?;
                Action::Preview {
                    id: candidate_id,
                    image: *image,
                    expires,
                }
            }
            _ => return Err(error(ErrorCode::InvalidRequest).with_field("command.action")),
        };
        self.data().artist_allowed()?;
        Ok(Some(Work {
            input,
            action,
            background,
        }))
    }

    fn artist_candidate(&self, input: &Input, id: &str, expected: Option<&str>) -> Result<Row> {
        let state = self.artist_views();
        state
            .pages
            .get(input.key())
            .filter(|v| {
                input.matches(v)
                    && v.expires > self.clock.unix_ms()
                    && expected.is_none_or(|rev| rev == v.status.revision)
            })
            .and_then(|v| v.rows.iter().find(|r| r.id == id))
            .cloned()
            .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))
    }

    pub(crate) fn plan_artist_pin(
        &self,
        library: &Library,
        view: ArtistView,
        name: String,
        expected: &str,
        id: &str,
    ) -> Result<PinPlan> {
        validate(view, &name, "command.target.")?;
        if !self.online {
            return Err(error(ErrorCode::NotImplemented));
        }
        let input = Input::load(self, library, view, name)?;
        if matches!(input.choice, ArtistChoice::Never) {
            return Err(artist_error(ErrorCode::MetadataDisabled));
        }
        let candidate = self.artist_candidate(&input, id, Some(expected))?.candidate;
        match candidate {
            Candidate::Image(image) => {
                self.data().artist_allowed()?;
                Ok(PinPlan::Download(Box::new(Work {
                    input,
                    action: Action::Pin(*image),
                    background: false,
                })))
            }
            Candidate::Person(person) => {
                let next = ArtistChoice::Pin {
                    provider: AUDIO_DB.into(),
                    artist_mbid: person.hit.mbid,
                    qid: None,
                    remote_id: None,
                    file_title: None,
                    revision: None,
                };
                let updated = library
                    .set_artist_choice(
                        input.library_view,
                        &input.name,
                        input.evidence.choice_revision,
                        next,
                        &[],
                    )
                    .map_err(library_error)?;
                Ok(PinPlan::Committed(updated.map(|revision| {
                    self.artist_images.choice_revision(input.key(), revision)
                })))
            }
        }
    }

    pub(crate) fn artist_candidates(
        &self,
        library: &Library,
        view: ArtistView,
        name: String,
    ) -> Result<QueryResult> {
        let input = Input::load(self, library, view, name)?;
        let views = self.artist_views();
        let current = views.pages.get(input.key()).filter(|v| input.matches(v));
        let live = current.filter(|v| v.expires > self.clock.unix_ms());
        Ok(QueryResult::MetadataCandidates {
            revision: current
                .map(|v| v.status.revision.clone())
                .unwrap_or_else(|| {
                    self.artist_images
                        .choice_revision(input.key(), input.evidence.choice_revision)
                }),
            expires_at_ms: live.filter(|v| !v.rows.is_empty()).map(|v| v.expires),
            candidates: if self.photos_visible() {
                live.map(|v| v.rows.iter().map(|row| row.public(&input.name)).collect())
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
        })
    }

    pub(crate) fn artist_status_overlay(&self, key: &str, choice: i64, base: &mut MetadataStatus) {
        if !self.photos_visible() {
            return;
        }
        if let Some(view) = self
            .artist_views()
            .pages
            .get(key)
            .filter(|v| v.choice == choice)
        {
            if let Some(status) = view
                .status
                .job
                .is_some()
                .then_some(&view.status)
                .or(view.page_failure.as_ref())
            {
                let mode = base.mode;
                let checked = base.updated_at_ms;
                *base = status.clone();
                base.mode = mode;
                base.updated_at_ms = checked.or(status.updated_at_ms);
            }
            base.revision.clone_from(&view.status.revision);
        }
    }

    pub(crate) fn artist_choice_revision_matches(
        &self,
        key: &str,
        choice: i64,
        expected: &str,
    ) -> bool {
        let visible = self.photos_visible();
        let views = self.artist_views();
        views
            .pages
            .get(key)
            .filter(|v| visible && v.choice == choice)
            .map_or_else(
                || self.artist_images.choice_revision(key, choice) == expected,
                |v| v.status.revision == expected,
            )
    }

    pub(crate) fn artist_preview(
        &self,
        library: &Library,
        revision: &str,
    ) -> Result<Option<CoverArt>> {
        if !self.photos_visible() {
            return Ok(None);
        }
        let position = |v: &Views| {
            v.previews
                .iter()
                .position(|p| p.revision == revision && p.expires > self.clock.unix_ms())
        };
        let Some((view, name, choice, input_hash)) = ({
            let views = self.artist_views();
            position(&views).map(|i| {
                let p = &views.previews[i];
                (p.view, p.name.clone(), p.choice, p.input_hash.clone())
            })
        }) else {
            return Ok(None);
        };
        let Ok(input) = Input::load(self, library, view, name) else {
            return Ok(None);
        };
        if input.evidence.choice_revision != choice
            || input.evidence.input_hash != input_hash
            || !self.photos_visible()
        {
            return Ok(None);
        }
        let views = self.artist_views();
        Ok(position(&views).map(|i| views.previews[i].art.clone()))
    }
}

pub(crate) enum PinPlan {
    Download(Box<Work>),
    Committed(Option<String>),
}

impl Shared {
    pub(crate) fn artist_job_status(
        &self,
        task: &Task,
        stage: Option<MetadataStage>,
    ) -> MetadataStatus {
        let input = &task.work.input;
        let job = task.id;
        MetadataStatus {
            local_plain: false,
            mode: match input.choice {
                ArtistChoice::Review => MetadataMode::Review,
                ArtistChoice::Pin { .. } => MetadataMode::Pin,
                ArtistChoice::Custom { .. } => MetadataMode::Custom,
                ArtistChoice::AlbumCover { .. } => MetadataMode::AlbumCover,
                _ => MetadataMode::Auto,
            },
            revision: self
                .artist_views()
                .pages
                .get(input.key())
                .filter(|v| v.status.job == Some(job) || task.work.background && input.matches(v))
                .map_or_else(token, |v| v.status.revision.clone()),
            state: if stage.is_some() {
                MetadataState::Running
            } else {
                MetadataState::Queued
            },
            job: Some(job),
            stage,
            provider: Some(AUDIO_DB.into()),
            updated_at_ms: Some(self.clock.unix_ms()),
            retry_at_ms: None,
            error: None,
        }
    }

    pub(crate) fn set_artist_job_status(&self, input: &Input, status: MetadataStatus, reset: bool) {
        self.artist_views().set(input, status, reset);
    }

    pub(crate) fn artist_search_update(
        &self,
        task: &Task,
        update: SearchUpdate,
    ) -> Option<MetadataStatus> {
        let input = &task.work.input;
        let mut views = self.artist_views();
        let view = views
            .pages
            .get_mut(input.key())
            .filter(|v| input.matches(v) && v.status.job == Some(task.id))?;
        match update {
            SearchUpdate::People(people) => {
                view.rows = people
                    .into_iter()
                    .take(PERSON_LIMIT)
                    .map(|person| Row {
                        id: token(),
                        candidate: Candidate::Person(Box::new(person)),
                        preview: None,
                    })
                    .collect();
                view.expires = self.clock.unix_ms() + PAGE_TTL;
            }
            SearchUpdate::Albums { mbid, titles } => {
                let person = view
                    .rows
                    .iter_mut()
                    .find_map(|row| match &mut row.candidate {
                        Candidate::Person(person) if person.hit.mbid == mbid => Some(person),
                        _ => None,
                    })?;
                person.matched_albums = titles;
            }
        }
        Some(view.status.clone())
    }

    pub(crate) fn artist_job_failed(&self, task: &Task, status: MetadataStatus) {
        let input = &task.work.input;
        let mut views = self.artist_views();
        views.set(input, status.clone(), false);
        if !task.work.action.browsing()
            && matches!(status.state, MetadataState::Failed | MetadataState::Blocked)
            && let Some(view) = views.pages.get_mut(input.key())
        {
            view.page_failure = Some(status);
        }
    }

    pub(crate) fn artist_job_finished(
        &self,
        work: &Work,
        current: Input,
        status: &mut MetadataStatus,
        output: Output,
    ) -> Result<u32> {
        let input = &work.input;
        let committed_pin = match (&output.pinned_asset, &current.choice) {
            (
                Some((source, id, revision)),
                ArtistChoice::Pin {
                    provider,
                    remote_id,
                    revision: selected,
                    ..
                },
            ) => {
                provider == source
                    && remote_id.as_ref() == Some(id)
                    && selected.as_ref() == Some(revision)
            }
            _ => false,
        };
        if current.evidence.input_hash != input.evidence.input_hash
            || current.evidence.choice_revision != input.evidence.choice_revision && !committed_pin
        {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        if work.background && output.state == MetadataState::Ready && current.photo.is_none() {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        status.mode = match current.choice {
            ArtistChoice::Pin { .. } => MetadataMode::Pin,
            ArtistChoice::Review => MetadataMode::Review,
            ArtistChoice::Never => MetadataMode::Never,
            ArtistChoice::AlbumCover { .. } => MetadataMode::AlbumCover,
            ArtistChoice::Auto => MetadataMode::Auto,
            ArtistChoice::Custom { .. } => MetadataMode::Custom,
        };
        status.state = output.state;
        if let Some(photo) = &current.photo {
            status.provider = Some(photo.asset.provider.clone());
        }
        let mut views = self.artist_views();
        if work.background
            && views.pages.get(current.key()).is_some_and(|view| {
                current.matches(view)
                    && !view.rows.is_empty()
                    && view.expires > self.clock.unix_ms()
            })
        {
            views.set(&current, status.clone(), false);
            return Ok(0);
        }
        let keep_people = matches!(work.action, Action::Images(_) | Action::PinnedImages);
        views.set(
            &current,
            status.clone(),
            output.rows.is_some() && !keep_people,
        );
        if !work.action.browsing()
            && let Some(view) = views.pages.get_mut(current.key())
        {
            view.page_failure = None;
        }
        if let Some(rows) = output.rows {
            let view = views
                .pages
                .get_mut(current.key())
                .expect("artist view was inserted");
            view.rows
                .retain(|row| keep_people && matches!(row.candidate, Candidate::Person(_)));
            let limit = (if matches!(work.action, Action::Ensure)
                && rows.iter().all(|row| matches!(row, Candidate::Person(_)))
            {
                PERSON_LIMIT
            } else {
                20usize
            })
            .saturating_sub(view.rows.len());
            view.rows
                .extend(rows.into_iter().take(limit).map(|candidate| Row {
                    id: token(),
                    candidate,
                    preview: None,
                }));
            view.expires = self.clock.unix_ms() + PAGE_TTL;
        }
        if let Some((id, art)) = output.preview {
            let view = views
                .pages
                .get_mut(current.key())
                .expect("artist view was inserted");
            let expires = view.expires;
            if expires > self.clock.unix_ms()
                && let Some(row) = view.rows.iter_mut().find(|row| row.id == id)
            {
                let revision = token();
                row.preview = Some(revision.clone());
                if views.previews.len() == 16 {
                    views.previews.pop_front();
                }
                views.previews.push_back(Preview {
                    revision,
                    key: current.key().into(),
                    view: current.view,
                    name: current.name.clone(),
                    choice: current.evidence.choice_revision,
                    input_hash: current.evidence.input_hash.clone(),
                    expires,
                    art,
                });
            }
        }
        Ok(views.pages[current.key()].rows.len() as u32)
    }
}

fn artist_error(code: ErrorCode) -> ContractError {
    let mut err = error(code);
    if matches!(
        code,
        ErrorCode::ProviderTimeout
            | ErrorCode::ProviderRateLimited
            | ErrorCode::ProviderUnavailable
            | ErrorCode::ProviderBadResponse
    ) {
        err.details.provider = Some(AUDIO_DB.into());
    }
    err
}
