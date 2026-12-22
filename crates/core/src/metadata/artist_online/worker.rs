use super::*;
use crate::metadata::{
    artist_provider::{ArtistProvider, endpoint},
    http,
    provider::{
        self, ArtistHit, Endpoint, Found, Lookup, LookupContext, Provider, ProviderError, Reply,
    },
};
use mpmp_library::metadata::{ARTIST_BACKOFF_LIMIT_MS, SERVER_WAIT_LIMIT_MS};
use std::sync::OnceLock;

pub(crate) struct Worker {
    send: Option<tokio::sync::mpsc::UnboundedSender<Arc<Task>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub fn start(
        shared: Arc<Shared>,
        library: Library,
        transport: Arc<dyn Transport>,
        actor: crossbeam_channel::Sender<Msg>,
    ) -> std::io::Result<Self> {
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel::<Arc<Task>>();
        let runner = Arc::new(Runner {
            checked: Default::default(),
            searches: Default::default(),
            shared,
            library,
            transport,
            actor,
        });
        let handle = std::thread::Builder::new()
            .name("artist-metadata".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .max_blocking_threads(2)
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    while let Some(task) = receive.recv().await {
                        if task.cancelled.load(Ordering::Acquire) {
                            continue;
                        }
                        let runner = runner.clone();
                        let job = task.id;
                        let notify = runner.clone();
                        let work = tokio::spawn(async move {
                            task.start();
                            http::lookup_scope(async {
                                runner.wait_for_turn(&task).await?;
                                let result = runner.resolve(&task).await;
                                if result.is_ok() {
                                    runner.wait_for_turn(&task).await?;
                                }
                                result
                            })
                            .await
                        });
                        tokio::spawn(async move {
                            let result = work.await.unwrap_or_else(|_| {
                                Err(artist_error(ErrorCode::ProviderUnavailable))
                            });
                            notify.send(Update::Solved(job, Box::new(result)));
                        });
                    }
                });
                runtime.shutdown_background();
            })?;
        Ok(Self {
            send: Some(send),
            handle: Some(handle),
        })
    }

    pub fn submit(&self, task: Arc<Task>) -> bool {
        self.send
            .as_ref()
            .is_some_and(|sender| sender.send(task).is_ok())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.send.take();
        if let Some(thread) = self.handle.take() {
            let _ = thread.join();
        }
    }
}

pub(super) struct Runner {
    pub shared: Arc<Shared>,
    pub library: Library,
    actor: crossbeam_channel::Sender<Msg>,
    transport: Arc<dyn Transport>,
    checked: std::sync::Mutex<VecDeque<CheckedPage>>,
    searches: std::sync::Mutex<VecDeque<CheckedSearch>>,
}

type ReleasePage = (Vec<(String, Option<i32>)>, bool);
struct CheckedPage {
    generation: u64,
    input: String,
    id: String,
    offset: u32,
    expires: i64,
    groups: ReleasePage,
}

struct CheckedSearch {
    generation: u64,
    input: String,
    name: String,
    expires: i64,
    hits: Vec<Option<ArtistHit>>,
    truncated: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Service {
    MusicBrainz = 0,
    AudioDb = 1,
    AudioDbMedia = 2,
}

impl Service {
    fn for_request(endpoint: &Endpoint) -> Self {
        match endpoint {
            Endpoint::MbSearch(_) | Endpoint::MbArtist(_) | Endpoint::MbReleaseGroups { .. } => {
                Self::MusicBrainz
            }
            Endpoint::AudioDbArtist { .. } => Self::AudioDb,
            Endpoint::AudioDbMedia(_) => Self::AudioDbMedia,
            _ => unreachable!("artist worker endpoint"),
        }
    }

    fn is_audio(self) -> bool {
        matches!(self, Self::AudioDb | Self::AudioDbMedia)
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::MusicBrainz => "musicbrainz",
            Self::AudioDb => "theaudiodb",
            Self::AudioDbMedia => "theaudiodb_media",
        }
    }

    pub(super) fn provider(self) -> &'static str {
        if self.is_audio() { AUDIO_DB } else { IDENTITY }
    }

    pub(super) fn mark(self, task: &Task) {
        task.service.store(self as u8, Ordering::Release);
        task.outage.store(0, Ordering::Release);
    }

    pub(super) fn from_task(task: &Task) -> Self {
        match task.service.load(Ordering::Acquire) {
            0 => Self::MusicBrainz,
            1 => Self::AudioDb,
            2 => Self::AudioDbMedia,
            _ => unreachable!("artist service"),
        }
    }

    fn lane(self) -> &'static tokio::sync::Mutex<Lane> {
        static LANES: OnceLock<[tokio::sync::Mutex<Lane>; 3]> = OnceLock::new();
        &LANES.get_or_init(|| std::array::from_fn(|_| tokio::sync::Mutex::default()))[self as usize]
    }
}

#[derive(Default)]
struct Lane {
    next: Option<Instant>,
    media_starts: VecDeque<Instant>,
}

impl Lane {
    fn wait(&mut self, now: Instant) -> Duration {
        let window = Duration::from_secs(10);
        self.media_starts
            .retain(|start| now.saturating_duration_since(*start) < window);
        let gap = self
            .next
            .map_or(Duration::ZERO, |due| due.saturating_duration_since(now));
        if self.media_starts.len() >= 5 {
            gap.max((self.media_starts[0] + window).saturating_duration_since(now))
        } else {
            gap
        }
    }

    fn finish(&mut self, service: Service, start: Instant, now: Instant) {
        self.next = Some(match service {
            Service::MusicBrainz => start + Duration::from_millis(1100),
            Service::AudioDb => start + Duration::from_millis(2100),
            Service::AudioDbMedia => {
                self.media_starts.push_back(start);
                now + Duration::from_secs(2)
            }
        });
    }
}

struct Authorized<'a> {
    runner: &'a Runner,
    task: &'a Task,
    started: &'a OnceLock<Instant>,
}

impl Transport for Authorized<'_> {
    fn get<'b>(
        &'b self,
        request: Endpoint,
        cancelled: &'b AtomicBool,
    ) -> Reply<'b, provider::Response> {
        Box::pin(async move {
            use ProviderError::{Cancelled, Timeout};
            self.runner.transport.prepare()?;
            let mut future = None;
            std::future::poll_fn(|cx| {
                let data = self.runner.authorized(self.task).map_err(|error| {
                    if error.code == ErrorCode::ProviderTimeout {
                        Timeout
                    } else {
                        Cancelled
                    }
                })?;
                match &request {
                    Endpoint::AudioDbArtist { key, .. }
                        if data.audiodb_key() != Some(key.0.as_str()) =>
                    {
                        return std::task::Poll::Ready(Err(Cancelled));
                    }
                    Endpoint::AudioDbMedia(_) if data.audiodb_key().is_none() => {
                        return std::task::Poll::Ready(Err(Cancelled));
                    }
                    _ => {}
                }
                let future = future.get_or_insert_with(|| {
                    let _ = self.started.set(self.runner.shared.clock.now());
                    self.runner.transport.get(request.clone(), cancelled)
                });
                future.as_mut().poll(cx)
            })
            .await
        })
    }
}

impl Runner {
    pub(super) fn send(&self, update: Update) {
        let _ = self.actor.send(Msg::ArtistMetadata(update));
    }
    pub(super) fn stage(&self, task: &Task, stage: MetadataStage) {
        self.send(Update::Progress(task.id, stage));
    }

    pub(super) async fn wait_for_turn(&self, task: &Task) -> Result<()> {
        loop {
            let changed = task.pause_changed.notified();
            self.gate(task)?;
            if !task.paused() {
                return Ok(());
            }
            tokio::select! {
                _ = task.signal.notified() => return Err(error(ErrorCode::Cancelled)),
                _ = changed => {}
            }
        }
    }

    fn authorized(&self, task: &Task) -> Result<std::sync::MutexGuard<'_, super::super::Data>> {
        let data = self.shared.data();
        if task.cancelled.load(Ordering::Acquire) || data.artist_generation != task.generation {
            return Err(error(ErrorCode::Cancelled));
        }
        data.artist_allowed()?;
        if self.shared.clock.now() >= task.deadline() {
            return Err(artist_error(ErrorCode::ProviderTimeout));
        }
        Ok(data)
    }

    pub(super) fn gate(&self, task: &Task) -> Result<()> {
        self.authorized(task).map(drop)
    }

    async fn interruptible<T>(
        &self,
        task: &Task,
        deadline: Instant,
        future: impl Future<Output = T>,
    ) -> Result<T> {
        let left = deadline.saturating_duration_since(self.shared.clock.now());
        if left.is_zero() {
            return Err(artist_error(ErrorCode::ProviderTimeout));
        }
        tokio::select! {
            biased;
            _ = task.signal.notified() => Err(error(ErrorCode::Cancelled)),
            _ = tokio::time::sleep(left) => Err(artist_error(ErrorCode::ProviderTimeout)),
            value = future => Ok(value),
        }
    }

    pub(super) async fn search_hits(
        &self,
        task: &Task,
        name: &str,
    ) -> Result<(Vec<Option<ArtistHit>>, bool)> {
        self.gate(task)?;
        let ensure = matches!(task.work.action, Action::Ensure);
        let now = self.shared.clock.unix_ms();
        let input = &task.work.input.evidence.input_hash;
        if ensure {
            let searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(search) = searches.iter().find(|search| {
                search.generation == task.generation
                    && search.input == *input
                    && search.name == name
                    && search.expires > now
            }) {
                return Ok((search.hits.clone(), search.truncated));
            }
        }
        let Found::Artists { hits, truncated } = self
            .fetch(
                task,
                Lookup::SearchArtists(name.into()),
                MetadataStage::Identity,
            )
            .await?
        else {
            return Err(artist_error(ErrorCode::ProviderBadResponse));
        };
        if ensure {
            let mut searches = self.searches.lock().unwrap_or_else(|e| e.into_inner());
            searches.retain(|search| search.expires > now);
            if searches.len() >= 8 {
                searches.pop_front();
            }
            searches.push_back(CheckedSearch {
                generation: task.generation,
                input: input.clone(),
                name: name.into(),
                expires: now + PAGE_TTL,
                hits: hits.clone(),
                truncated,
            });
        }
        Ok((hits, truncated))
    }

    fn deferred(&self, code: ErrorCode, wait: Duration) -> ContractError {
        let mut err = artist_error(code);
        err.details.retry_at_ms = Some(
            self.shared
                .clock
                .unix_ms()
                .saturating_add_unsigned(wait.as_millis() as u64)
                .min(MAX_SAFE_INTEGER as i64),
        );
        err
    }

    pub(super) fn checked_release_page(
        &self,
        task: &Task,
        id: &str,
        offset: u32,
    ) -> Option<ReleasePage> {
        let now = self.shared.clock.unix_ms();
        let pages = self.checked.lock().unwrap_or_else(|e| e.into_inner());
        pages
            .iter()
            .find(|p| {
                p.generation == task.generation
                    && p.input == task.work.input.evidence.input_hash
                    && p.id == id
                    && p.offset == offset
                    && p.expires > now
            })
            .map(|p| p.groups.clone())
    }

    pub(super) async fn cached_release_groups(
        &self,
        task: &Task,
        id: &str,
        offset: u32,
        deadline: Instant,
    ) -> Result<ReleasePage> {
        self.gate(task)?;
        if let Some(page) = self.checked_release_page(task, id, offset) {
            return Ok(page);
        }
        let now = self.shared.clock.unix_ms();
        let Found::ReleaseGroups { titles, more } = self
            .fetch_until(
                task,
                Lookup::ReleaseGroups {
                    mbid: id.to_owned(),
                    offset,
                },
                MetadataStage::Identity,
                deadline,
            )
            .await?
        else {
            return Err(artist_error(ErrorCode::ProviderBadResponse));
        };
        let groups = (titles, more);
        let mut pages = self.checked.lock().unwrap_or_else(|e| e.into_inner());
        if pages.len() >= 32 {
            pages.pop_front();
        }
        pages.push_back(CheckedPage {
            generation: task.generation,
            input: task.work.input.evidence.input_hash.clone(),
            id: id.into(),
            offset,
            expires: now + PAGE_TTL,
            groups: groups.clone(),
        });
        Ok(groups)
    }

    pub(super) async fn fetch(
        &self,
        task: &Task,
        lookup: Lookup,
        stage: MetadataStage,
    ) -> Result<Found> {
        self.fetch_until(task, lookup, stage, task.deadline()).await
    }

    async fn fetch_until(
        &self,
        task: &Task,
        lookup: Lookup,
        stage: MetadataStage,
        deadline: Instant,
    ) -> Result<Found> {
        let endpoint =
            endpoint(&lookup).map_err(|_| artist_error(ErrorCode::ProviderBadResponse))?;
        let service = Service::for_request(&endpoint);
        service.mark(task);
        self.fetch_request(task, lookup, stage, service, deadline)
            .await
            .map_err(|mut err| {
                if err.code != ErrorCode::Cancelled {
                    err.details.provider = Some(service.provider().into());
                }
                err
            })
    }

    async fn fetch_request(
        &self,
        task: &Task,
        lookup: Lookup,
        stage: MetadataStage,
        service: Service,
        original_deadline: Instant,
    ) -> Result<Found> {
        use ProviderError::*;
        self.stage(task, stage);
        let key = service.key();
        let clock = &self.shared.clock;
        let mut ordinary_retry = false;
        for attempt in 0..=5 {
            let (mut lane, mut failures, deadline) = loop {
                self.wait_for_turn(task).await?;
                let deadline = if task.work.background {
                    task.deadline()
                } else {
                    original_deadline
                };

                let mut lane = self
                    .interruptible(task, deadline, service.lane().lock())
                    .await?;
                if task.paused() {
                    drop(lane);
                    continue;
                }
                let (failures, retry_at) = self
                    .library
                    .capped_artist_backoff(key, clock.unix_ms())
                    .map_err(library_error)?;
                let due = if service.is_audio() {
                    let other = if matches!(service, Service::AudioDb) {
                        "theaudiodb_media"
                    } else {
                        AUDIO_DB
                    };
                    retry_at.max(
                        self.library
                            .capped_artist_backoff(other, clock.unix_ms())
                            .map_err(library_error)?
                            .1,
                    )
                } else {
                    retry_at
                };
                let delay_ms = due.saturating_sub(clock.unix_ms()).max(0) as u64;
                let wait = lane.wait(clock.now()).max(Duration::from_millis(delay_ms));
                if wait.is_zero() {
                    break (lane, failures, deadline);
                }
                drop(lane);
                if (task.background() || service.is_audio()) && delay_ms > 0
                    || wait >= deadline.saturating_duration_since(clock.now())
                {
                    return Err(self.deferred(ErrorCode::ProviderRateLimited, wait));
                }
                self.interruptible(task, deadline, clock.sleep(wait))
                    .await?;
            };
            self.gate(task)?;
            let started = OnceLock::new();
            let transport = Authorized {
                runner: self,
                task,
                started: &started,
            };
            let mut budget = mpmp_library::metadata::LyricsBudget::default();
            let cx = LookupContext {
                deadline,
                cancelled: &task.cancelled,
                transport: &transport,
                clock: clock.as_ref(),
                lyrics_budget: &mut budget,
            };
            let response = self
                .interruptible(
                    task,
                    deadline,
                    tokio::time::timeout(
                        provider::REQUEST_TIMEOUT,
                        ArtistProvider.lookup(cx, lookup.clone()),
                    ),
                )
                .await;
            if let Some(&start) = started.get() {
                lane.finish(service, start, clock.now());
            }
            let response = response?.unwrap_or(Err(Timeout));
            self.gate(task)?;
            let mut named_by_server = false;
            let (code, server_delay) = match response {
                Ok(found) => {
                    if matches!(service, Service::AudioDb)
                        && self
                            .shared
                            .record_artist_key_check(task.generation, MetadataKeyCheck::Ok)
                    {
                        self.send(Update::Settings);
                    }
                    if failures != 0 {
                        self.library
                            .set_metadata_backoff(key.into(), 0, 0)
                            .map_err(library_error)?;
                    }
                    return Ok(found);
                }
                Err(KeyRejected) => {
                    if self
                        .shared
                        .record_artist_key_check(task.generation, MetadataKeyCheck::Rejected)
                    {
                        self.send(Update::Settings);
                    }
                    return Err(error(ErrorCode::MetadataKeyRejected));
                }
                Err(Gone) => return Err(artist_error(ErrorCode::MetadataCandidateStale)),
                Err(Cancelled) => return Err(error(ErrorCode::Cancelled)),
                Err(Rejected) => return Err(artist_error(ErrorCode::ProviderUnavailable)),
                Err(ClientBackoff) if matches!(service, Service::AudioDb) => {
                    (ErrorCode::ProviderRateLimited, Some(15 * 60_000))
                }
                Err(ClientBackoff) => {
                    task.outage.store(2, Ordering::Release);
                    return Err(artist_error(ErrorCode::ProviderUnavailable));
                }
                Err(failure @ (Transport | Timeout)) => {
                    let code = if failure == Timeout {
                        ErrorCode::ProviderTimeout
                    } else {
                        ErrorCode::ProviderUnavailable
                    };
                    if !ordinary_retry && failure != Timeout {
                        ordinary_retry = true;
                        drop(lane);
                        continue;
                    }
                    task.outage.store(1, Ordering::Release);
                    return Err(artist_error(code));
                }
                Err(RateLimited { retry_after_ms }) => {
                    named_by_server = retry_after_ms.is_some();
                    (
                        ErrorCode::ProviderRateLimited,
                        if service.is_audio() {
                            Some(retry_after_ms.unwrap_or_default().max(60_000))
                        } else {
                            retry_after_ms
                        },
                    )
                }
                Err(TooLarge) if matches!(lookup, Lookup::Image(_)) => {
                    return Err(error(ErrorCode::ImageTooLarge));
                }
                Err(TooLarge | BadResponse) => {
                    return Err(artist_error(ErrorCode::ProviderBadResponse));
                }
            };
            let short_busy = matches!(service, Service::MusicBrainz)
                && server_delay.is_some_and(|delay| delay <= 5_000);
            if short_busy && attempt < 5 {
                let cooldown = Duration::from_millis(server_delay.unwrap_or_default());
                let now = clock.now();
                lane.next = Some(lane.next.unwrap_or(now).max(now + cooldown));
                let base = cooldown.max(Duration::from_millis(1100));
                let jitter = Duration::from_millis(fastrand::u64(0..=base.as_millis() as u64 / 5));
                let wait = lane.wait(now) + jitter;
                drop(lane);
                if wait >= deadline.saturating_duration_since(now) {
                    return Err(self.deferred(code, wait));
                }
                self.interruptible(task, deadline, clock.sleep(wait))
                    .await?;
                continue;
            }

            let exponential = (5000u64 << failures.min(8)).min(900_000);
            let base = if short_busy {
                exponential.max(server_delay.unwrap_or_default())
            } else {
                server_delay.unwrap_or(exponential)
            };
            named_by_server &= !short_busy;
            let limit = if named_by_server {
                SERVER_WAIT_LIMIT_MS
            } else {
                ARTIST_BACKOFF_LIMIT_MS
            } as u64;
            let base = base.min(limit);
            let jittered = base.saturating_add(fastrand::u64(0..=base / 5)).min(limit);
            let delay = if server_delay.is_none() || short_busy {
                jittered.min(900_000)
            } else {
                jittered
            };
            failures = failures.saturating_add(1);
            let retry_at = clock
                .unix_ms()
                .saturating_add_unsigned(delay)
                .min(MAX_SAFE_INTEGER as i64);
            if named_by_server {
                self.library.set_artist_server_wait(key, failures, retry_at)
            } else {
                self.library
                    .set_metadata_backoff(key.into(), failures, retry_at)
            }
            .map_err(library_error)?;
            if task.background() || attempt == 5 || ordinary_retry || service.is_audio() {
                let mut err = artist_error(code);
                err.details.retry_at_ms = Some(retry_at);
                return Err(err);
            }
            let wait = Duration::from_millis(delay);
            if wait >= deadline.saturating_duration_since(clock.now()) {
                return Err(self.deferred(code, wait));
            }
            ordinary_retry = true;
        }
        unreachable!("bounded retry returns on its final attempt")
    }
}
