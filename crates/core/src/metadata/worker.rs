use super::{
    matching::{Ranked, rank},
    provider::{Found, Lookup, LookupContext, LyricsRequest, Provider, ProviderError},
    *,
};
use crate::actor::Msg;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

pub(crate) struct Task {
    pub job: JobId,
    pub input: Input,
    pub action: MetadataAction,
    pub deadline: Instant,
    local_time: Mutex<LocalTime>,
    queued_at: Instant,
    generation: u64,
    cancelled: AtomicBool,
    signal: Notify,
}
// Queueing and network retries still share the original 20 s deadline.
// Pause it only during bounded sidecar/tag reads, never during an HTTP wait.
const LOCAL_LIMIT: Duration = Duration::from_secs(15);
#[derive(Default)]
struct LocalTime {
    spent: Duration,
    since: Option<Instant>,
}
impl LocalTime {
    fn deadline(&self, network: Instant, now: Instant) -> Instant {
        network + self.elapsed(now).min(LOCAL_LIMIT)
    }
    fn elapsed(&self, now: Instant) -> Duration {
        self.spent
            + self
                .since
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }
}
#[test]
fn local_wait_pauses_only_the_network_deadline_and_has_a_separate_bound() {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(20);
    let mut time = LocalTime {
        spent: Duration::ZERO,
        since: Some(start + Duration::from_secs(2)),
    };
    let done = start + Duration::from_secs(8);
    assert_eq!(
        time.deadline(deadline, done) - done,
        Duration::from_secs(18)
    );
    time.spent = time.elapsed(done);
    time.since = None;
    assert_eq!(
        time.deadline(deadline, done + Duration::from_secs(14)) - done,
        Duration::from_secs(18)
    );
    time.since = Some(done);
    assert_eq!(
        time.deadline(deadline, done + Duration::from_secs(30)),
        deadline + LOCAL_LIMIT
    );
}

impl Task {
    pub fn reading_local(&self) -> bool {
        self.local_time.lock().unwrap().since.is_some()
    }
    fn deadline(&self, now: Instant) -> Instant {
        self.local_time.lock().unwrap().deadline(self.deadline, now)
    }
    async fn timeout(&self, clock: &dyn Clock) {
        loop {
            let now = clock.now();
            let wait = self.deadline(now).saturating_duration_since(now);
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
            // System clocks advance during sleep. An injected test clock
            // can stand still, so don't loop indefinitely in that case.
            if clock.now() == now {
                return;
            }
        }
    }

    pub fn new(job: JobId, input: Input, action: MetadataAction, shared: &Shared) -> Self {
        let queued_at = shared.clock.now();
        Self {
            job,
            input,
            action,
            queued_at,
            deadline: queued_at + Duration::from_secs(20),
            local_time: Mutex::default(),
            generation: shared.data().generation,
            cancelled: AtomicBool::new(false),
            signal: Notify::new(),
        }
    }
    // Revocation and the synchronous hand-off to HTTP use the same lock.
    // The view's job and stamp identify this target and its choice revision.
    fn authorized<'a>(&self, shared: &'a Shared) -> Result<std::sync::MutexGuard<'a, Data>> {
        let data = shared.data();
        if !self.input.check.current()
            || self.cancelled.load(Ordering::Acquire)
            || self.generation != data.generation
            || self.input.choice.never
            || !data.views.get(&self.input.track.id).is_some_and(|v| {
                v.status.job == Some(self.job)
                    && self.input.matches(v)
                    && v.status.mode == self.input.mode()
            })
        {
            return Err(error(ErrorCode::Cancelled));
        }
        data.allowed()?;
        let now = shared.clock.now();
        if now >= self.deadline(now) {
            return Err(error(ErrorCode::ProviderTimeout));
        }
        Ok(data)
    }

    pub fn cancel(&self, shared: &Shared) {
        let _guard = shared.data();
        self.input.check.cancel();
        self.cancelled.store(true, Ordering::Release);
        self.signal.notify_one();
    }
}

pub(crate) struct Output {
    pub local_plain: Option<bool>,
    pub state: MetadataState,
    pub entry: Option<CacheEntry>,
    pub candidates: Vec<Candidate>,
}
impl Output {
    fn state(state: MetadataState) -> Self {
        Self {
            state,
            local_plain: None,
            entry: None,
            candidates: vec![],
        }
    }
}
pub(crate) enum Update {
    Progress(JobId, MetadataStage),
    Done(JobId, Box<Result<Output>>),
}

pub(crate) struct Worker {
    send: Option<crossbeam_channel::Sender<Arc<Task>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.send.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
impl Worker {
    pub fn start(
        shared: Arc<Shared>,
        lib: Library,
        transport: Arc<dyn provider::Transport>,
        actor: crossbeam_channel::Sender<Msg>,
        reader: crossbeam_channel::Sender<LocalRead>,
    ) -> std::io::Result<Self> {
        let (send, recv) = crossbeam_channel::unbounded::<Arc<Task>>();
        let handle = std::thread::Builder::new()
            .name("metadata".into())
            .spawn(move || {
                let mut runner = Runner {
                    shared,
                    lib,
                    actor,
                    transport,
                    reader,
                    provider: lrclib::Lrclib,
                };
                while let Ok(task) = recv.recv() {
                    if task.cancelled.load(Ordering::Acquire) {
                        continue;
                    }
                    timing("queue", runner.shared.clock.as_ref(), task.queued_at);
                    let result = runner.lookup(&task);
                    runner.send(Update::Done(task.job, Box::new(result)));
                }
            })?;
        Ok(Self {
            send: Some(send),
            handle: Some(handle),
        })
    }
    pub fn submit(&self, t: Arc<Task>) -> bool {
        self.send.as_ref().is_some_and(|s| s.send(t).is_ok())
    }
}

fn timing(stage: &'static str, clock: &dyn Clock, since: Instant) {
    tracing::debug!(
        stage,
        elapsed_ms = clock.now().saturating_duration_since(since).as_millis() as u64,
        "metadata lookup"
    );
}

struct Runner {
    reader: crossbeam_channel::Sender<LocalRead>,
    shared: Arc<Shared>,
    lib: Library,
    actor: crossbeam_channel::Sender<Msg>,
    transport: Arc<dyn provider::Transport>,
    provider: lrclib::Lrclib,
}
// The process owns the cooldown, even if a particular database is read-only
// or a second core has a different library. Each service serializes separately.
#[derive(Default)]
struct Lane {
    next: Option<Instant>,
    starts: VecDeque<Instant>,
    failures: u32,
    retry_at: i64,
}
const PER_MINUTE: usize = 30;
const GAP: Duration = Duration::from_millis(250);
const WINDOW: Duration = Duration::from_secs(60);

impl Lane {
    fn wait(&mut self, now: Instant) -> Duration {
        while self
            .starts
            .front()
            .is_some_and(|&s| now.saturating_duration_since(s) >= WINDOW)
        {
            self.starts.pop_front();
        }
        let gap = self
            .next
            .map_or(Duration::ZERO, |due| due.saturating_duration_since(now));
        if self.starts.len() >= PER_MINUTE {
            gap.max((self.starts[0] + WINDOW).saturating_duration_since(now))
        } else {
            gap
        }
    }
}

struct Budget {
    remaining: u8,
    lyrics: mpmp_library::metadata::LyricsBudget,
    retry: bool,
}

enum Fetch {
    Hits {
        hits: Vec<provider::LyricsHit>,
        full_page: bool,
    },
    Local,
    RecheckCache,
}

type Service = Arc<tokio::sync::Mutex<Lane>>;
fn service(id: &'static str) -> Service {
    static SERVICES: std::sync::OnceLock<Mutex<HashMap<&'static str, Service>>> =
        std::sync::OnceLock::new();
    SERVICES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(id)
        .or_default()
        .clone()
}

/// Every provider request, including searches and retries, goes through this
/// adapter. No lock is kept over a yield, preparation hook, or disk operation.
struct Authorized<'a> {
    runner: &'a Runner,
    task: &'a Task,
    submitted: &'a OnceLock<Instant>,
}
impl provider::Transport for Authorized<'_> {
    fn get<'a>(
        &'a self,
        request: provider::Endpoint,
        cancelled: &'a AtomicBool,
    ) -> provider::Reply<'a, provider::Response> {
        Box::pin(async move {
            use provider::ProviderError::{Cancelled, Timeout};
            let shared = &self.runner.shared;
            let check = || {
                self.task.authorized(shared).map_err(|e| {
                    if e.code == ErrorCode::ProviderTimeout {
                        Timeout
                    } else {
                        Cancelled
                    }
                })
            };
            drop(check()?);
            self.runner.transport.prepare()?;
            if !self.task.input.accessible(&self.runner.lib) {
                return Err(Cancelled);
            }
            let mut submission = Some(request);
            let mut response = None;
            std::future::poll_fn(|cx| {
                let _permit = check()?;
                // An eager transport submits in get(), reqwest in its first
                // poll. Keep both in the same critical section.
                if let Some(request) = submission.take() {
                    let _ = self.submitted.set(shared.clock.now());
                    response = Some(self.runner.transport.get(request, cancelled));
                }
                response.as_mut().unwrap().as_mut().poll(cx)
            })
            .await
        })
    }
}

struct Slot<'a> {
    lane: &'a mut Lane,
    clock: &'a dyn Clock,
    submitted: OnceLock<Instant>,
}
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(&start) = self.submitted.get() {
            self.lane.starts.push_back(start);
            self.lane.next = Some(self.clock.now() + GAP);
            timing("request", self.clock, start);
        }
    }
}

impl Runner {
    fn lookup(&mut self, task: &Arc<Task>) -> Result<Output> {
        // A current-thread runtime stops polling hyper as soon as block_on
        // returns. Tear down its connection tasks before reporting completion
        // or waiting on the queue, including on cancellation and revocation.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .max_blocking_threads(2)
            .build()
            .map_err(|_| error(ErrorCode::ProviderUnavailable))?;
        let clock = self.shared.clock.clone();
        let result = rt.block_on(http::lookup_scope(async {
            tokio::select! {
                biased;
                _ = task.signal.notified() => Err(error(ErrorCode::Cancelled)),
                _ = task.timeout(clock.as_ref()) => {
                    task.input.check.cancel();
                    Err(error(ErrorCode::ProviderTimeout))
                },
                result = self.complete(task) => result,
            }
        }));
        // Drop async tasks now, without waiting on a blocking resolver.
        rt.shutdown_background();
        result
    }

    fn send(&self, u: Update) {
        let _ = self.actor.send(Msg::Metadata(u));
    }
    fn gate(&self, t: &Task) -> Result<()> {
        if t.cancelled.load(Ordering::Acquire) || !t.input.accessible(&self.lib) {
            return Err(error(ErrorCode::Cancelled));
        }
        t.authorized(&self.shared).map(drop)
    }
    async fn local(&self, t: &Task) -> Result<Option<mpmp_library::Lyrics>> {
        let lib = self.lib.clone();
        let id = t.input.id();
        let start = self.shared.clock.now();
        let check = t.input.check.clone();
        let remaining = {
            let mut local = t.local_time.lock().unwrap();
            local.since = Some(start);
            LOCAL_LIMIT.saturating_sub(local.spent)
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = tokio::time::timeout(remaining, async {
            self.reader
                .try_send(Box::new(move || {
                    let _ = tx.send(lib.checked_lyrics_with(id, &check));
                }))
                .map_err(|_| error(ErrorCode::Io))?;
            rx.await
                .map_err(|_| error(ErrorCode::Io))?
                .map_err(library_error)
        })
        .await;
        let spent = {
            let mut local = t.local_time.lock().unwrap();
            local.spent = local.elapsed(self.shared.clock.now());
            local.since = None;
            local.spent
        };
        timing("local", self.shared.clock.as_ref(), start);
        if spent >= LOCAL_LIMIT || result.is_err() {
            t.input.check.cancel();
            // The final verification may time out after an HTTP request. This is
            // a problem with this file, not a rate limit on the lyrics provider.
            let mut err = error(ErrorCode::Io);
            err.details.retry_at_ms = Some(
                self.shared
                    .clock
                    .unix_ms()
                    .saturating_add(300_000)
                    .min(MAX_SAFE_INTEGER as i64),
            );
            return Err(err);
        }
        let lyrics = result.unwrap()?;
        if lyrics.is_none() {
            t.input.check.confirmed_absent(self.shared.clock.now());
        }
        self.gate(t)?;
        Ok(lyrics)
    }
    // Only the actor publishes events. Staging, the final local evidence
    // check, conditional DB commit and cache maintenance stay off that thread.
    async fn complete(&mut self, task: &Arc<Task>) -> Result<Output> {
        let mut input = task.input.clone();
        let mut output = self.run(task, &mut input).await?;
        let expected = input.requirement();
        // Verify even a legacy word-timing upgrade. No database or cache lock
        // spans this read. The guard checks cancellation and listing validity
        // again inside the transaction.
        if output.entry.is_some()
            && task.input.choice.pinned.is_none()
            && !expected.satisfied(self.local(task).await?.as_ref())
        {
            return Ok(Output::state(MetadataState::Ready));
        }
        let lib = self.lib.clone();
        let shared = self.shared.clone();
        let t = task.clone();
        let start = shared.clock.now();
        let result = tokio::task::spawn_blocking(move || {
            let input = &t.input;
            let current = Input::load(&lib, input.track.id)?;
            if current.key != input.key || !input.accessible(&lib) {
                return Err(error(ErrorCode::Cancelled));
            }
            drop(t.authorized(&shared)?);
            if let Some(entry) = output.entry.take() {
                let check_task = t.clone();
                let check_shared = shared.clone();
                let guard = mpmp_library::metadata::PublicationGuard {
                    local: expected,
                    current: Box::new(move || check_task.authorized(&check_shared).is_ok()),
                };
                match lib.publish_checked(
                    input.id(),
                    input.stamp.unwrap(),
                    None,
                    Some(entry.clone()),
                    shared.clock.unix_ms(),
                    Some(guard),
                ) {
                    Ok(true) => {}
                    Ok(false) => return Err(error(ErrorCode::Cancelled)),
                    Err(mpmp_library::LibraryError::Io(_)) => {
                        // A storage failure may still leave a usable session-only result.
                        output.entry = Some(entry);
                    }
                    Err(e) => return Err(library_error(e)),
                }
            }
            if !input.accessible(&lib) {
                return Err(error(ErrorCode::Cancelled));
            }
            drop(t.authorized(&shared)?);
            Ok(output)
        })
        .await;
        timing("publish", self.shared.clock.as_ref(), start);
        let output = result.map_err(|_| error(ErrorCode::Io))??;
        if output.entry.is_some()
            && task.input.choice.pinned.is_none()
            && !task.input.check.fresh(self.shared.clock.now())
            && !expected.satisfied(self.local(task).await?.as_ref())
        {
            return Ok(Output::state(MetadataState::Ready));
        }
        Ok(output)
    }
    async fn run(&mut self, t: &Task, input: &mut Input) -> Result<Output> {
        self.gate(t)?;
        let search = matches!(t.action, MetadataAction::Search { .. });
        let auto = !search && input.choice.pinned.is_none();
        // Both readers can still be inside cancelled SAF opens. A live
        // cache can settle playback without queuing a third read behind
        // them. Display still requires verified evidence and no I/O is sent.
        if auto
            && self.shared.busy_readers.load(Ordering::Relaxed) == READERS
            && self
                .shared
                .cached(&self.lib, input, self.shared.clock.unix_ms())?
                .is_some_and(|(entry, _)| entry_state(&entry) == Some(MetadataState::Ready))
        {
            return Ok(Output::state(MetadataState::Ready));
        }
        let mut display_cache = true;
        let mut local_plain = input.plain.as_ref().map(|_| true);
        // A page ensure already has a snapshot. Background playback needs
        // the same evidence before it can choose a cache key or a plan.
        if !auto || (input.plain.is_none() && !input.check.fresh(self.shared.clock.now())) {
            let local = self.local(t).await?;
            local_plain = Some(
                local
                    .as_ref()
                    .is_some_and(|l| l.format == mpmp_library::LyricsFormat::Plain),
            );
            if input.choice.pinned.is_none() {
                display_cache = input.bind_local(local.as_ref());
                if auto && !display_cache {
                    return Ok(Output::state(MetadataState::Ready));
                }
            }
        }
        let pinned = input.choice.pinned.as_deref().filter(|_| !search);
        let mut by_id = pinned
            .map(str::parse::<u64>)
            .transpose()
            .map_err(|_| error(ErrorCode::ProviderBadResponse))?;
        let upgrade = input.plain.as_deref().filter(|_| auto);
        let mut budget = Budget {
            remaining: if search { 5 } else { 4 },
            lyrics: Default::default(),
            retry: true,
        };
        let a = &input.track;
        let explicit = match &t.action {
            MetadataAction::Search {
                terms:
                    Some(MetadataTerms::Lyrics {
                        title,
                        artist,
                        album,
                    }),
                ..
            } => Some(LyricsRequest {
                title: title.trim().into(),
                artist: artist.trim().into(),
                album: album
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                duration_ms: None,
            }),
            _ => None,
        };
        let cover = explicit.is_none().then(|| cover::note(&a.title)).flatten();
        // Implicit terms require proven title provenance here as well as at admission.
        let terms = || -> Result<LyricsRequest> {
            if let Some(terms) = &explicit {
                return Ok(terms.clone());
            }
            if !input.valid() {
                return Err(error(ErrorCode::InvalidRequest));
            }
            Ok(LyricsRequest {
                title: a.title.trim().into(),
                artist: a.artist.as_deref().unwrap_or("").trim().into(),
                album: a
                    .album
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                duration_ms: a.duration_ms,
            })
        };
        if !search {
            loop {
                self.gate(t)?;
                let shared = self.shared.clone();
                let lib = self.lib.clone();
                let lookup = input.clone();
                let cached = tokio::task::spawn_blocking(move || {
                    shared.cached(&lib, &lookup, shared.clock.unix_ms())
                })
                .await
                .map_err(|_| error(ErrorCode::Io))??;
                let Some((e, _)) = cached else { break };
                if let Some(refresh) = lyrics_refresh(input, &e) {
                    let request = match refresh {
                        Refresh::Search => Lookup::SearchLyrics(terms()?),
                        Refresh::ById(id) => Lookup::LyricsById(id),
                    };
                    let hits = match self.fetch(t, input, request, &mut budget, Some(&e)).await? {
                        // The claim is conditional on the body still being live.
                        // A sweep or concurrent writer can change the next plan.
                        Fetch::RecheckCache => continue,
                        Fetch::Local => return Ok(Output::state(MetadataState::Ready)),
                        Fetch::Hits { hits, .. } => hits,
                    };
                    let (ranked, accept) = rank(input, hits, pinned.is_some());
                    let mut output = Output::state(MetadataState::Ready);
                    if let Some(r) = ranked.first()
                        && let Some(l) = &r.hit.lyrics
                        && match refresh {
                            Refresh::Search => l.format != mpmp_library::LyricsFormat::Plain,
                            Refresh::ById(_) => l.lines.iter().any(|line| !line.words.is_empty()),
                        }
                        && (if pinned.is_some() {
                            same_pinned_text(&e, l)
                        } else {
                            accept
                        })
                    {
                        output.entry = Some(adopted(input, r, self.shared.clock.unix_ms()));
                    }
                    return Ok(output);
                }
                if let Some(state) = entry_state(&e) {
                    if upgrade.is_some() {
                        return Ok(Output::state(MetadataState::Ready));
                    }
                    return Ok(Output::state(state));
                }
                by_id = by_id.or_else(|| e.remote_id?.parse().ok());
                break;
            }
        }
        self.send(Update::Progress(t.job, MetadataStage::Lyrics));
        let mut plan = VecDeque::new();
        let mut exact = None;
        let mut short = Vec::new();
        if let Some(id) = by_id {
            plan.push_back(Lookup::LyricsById(id));
        } else {
            let full = terms()?;
            if let Some(note) = &cover {
                let bare = LyricsRequest {
                    title: note.title.into(),
                    artist: String::new(),
                    album: None,
                    duration_ms: None,
                };
                if let Some(original) = note.original {
                    plan.push_back(Lookup::SearchLyrics(LyricsRequest {
                        artist: original.into(),
                        ..bare.clone()
                    }));
                }
                plan.push_back(Lookup::SearchLyrics(bare));
                plan.push_back(Lookup::SearchLyrics(full));
            } else {
                if !search && lrclib::duration_seconds(full.duration_ms).is_some() {
                    exact = Some(Lookup::Lyrics(full.clone()));
                }
                if !search || !full.artist.is_empty() {
                    short.extend(matching::search_titles(&full.title).map(|title| {
                        Lookup::SearchLyrics(LyricsRequest {
                            title: title.into(),
                            ..full.clone()
                        })
                    }));
                }
                plan.extend(
                    credit::searches(full, search)
                        .into_iter()
                        .map(Lookup::SearchLyrics),
                );
            }
        }
        let mut ranked: Vec<Ranked> = vec![];
        let mut no_hits = true;
        while let Some(request) = plan.pop_front() {
            if budget.remaining == 0 {
                // A retry consumed the last slot. Don't cache an incomplete miss.
                no_hits = false;
                break;
            }
            let (hits, full_page) = match self.fetch(t, input, request, &mut budget, None).await? {
                Fetch::Hits { hits, full_page } => (hits, full_page),
                Fetch::Local => return Ok(Output::state(MetadataState::Ready)),
                Fetch::RecheckCache => {
                    unreachable!("only a conditional refresh can lose its claim")
                }
            };
            no_hits &= hits.is_empty();
            // Only an empty first search enables the shorter titles.
            let alternatives = std::mem::take(&mut short);
            if hits.is_empty() && !alternatives.is_empty() {
                if search {
                    // Preserve manual title-only search within four requests.
                    budget.remaining -= 1;
                    let title_only = plan.pop_back();
                    plan.truncate(2usize.saturating_sub(alternatives.len()));
                    for request in alternatives.into_iter().rev() {
                        plan.push_front(request);
                    }
                    plan.extend(title_only);
                } else {
                    plan.truncate(usize::from(budget.remaining).saturating_sub(alternatives.len()));
                    plan.extend(alternatives);
                }
            }
            ranked.extend(hits.into_iter().filter_map(|hit| {
                Ranked::rank(
                    input,
                    hit,
                    pinned.is_some() || search,
                    explicit.as_ref(),
                    upgrade.map(|plain| (plain, &mut budget.lyrics)),
                )
            }));
            // A credible instrumental/lyrics conflict is terminal too. The
            // lowest ID from get cannot resolve it. finish asks the user.
            // The implicit cover search also looks for alternate recordings.
            if ((pinned.is_some() || (search && cover.is_none())) && !ranked.is_empty())
                || ranked.iter().any(|r| r.eligible)
            {
                break;
            }
            if full_page && let Some(request) = exact.take() {
                plan.push_back(request);
            }
            // Even after a retry, reserve the final slot for an exact lookup
            // if a full search page may have hidden the right recording.
            if budget.remaining == 1 && matches!(plan.back(), Some(Lookup::Lyrics(_))) {
                plan.drain(..plan.len() - 1);
            }
        }
        let (ranked, auto) = matching::finish(input, ranked);
        let accept = auto || (pinned.is_some() && !ranked.is_empty());
        self.gate(t)?;
        self.send(Update::Progress(t.job, MetadataStage::Save));
        let now = self.shared.clock.unix_ms();
        let cover_candidates = !ranked.is_empty() && !search && pinned.is_none() && cover.is_some();
        let state = if accept || (upgrade.is_some() && !cover_candidates) {
            MetadataState::Ready
        } else if ranked.is_empty() {
            MetadataState::NotFound
        } else {
            MetadataState::NeedsChoice
        };
        let entry = if search || (upgrade.is_none() && !no_hits && ranked.is_empty()) {
            None
        } else if accept {
            Some(adopted(input, &ranked[0], now))
        } else {
            let empty = ranked.is_empty();
            Some(CacheEntry {
                key: input.cache_key(),
                provider: ID.into(),
                version: VERSION.into(),
                match_version: MATCH,
                status: if empty { "not_found" } else { "needs_choice" }.into(),
                remote_id: None,
                score: None,
                format: None,
                raw: None,
                fetched_at_ms: now,
                expires_at_ms: now + if empty { 7 * DAY } else { DAY },
            })
        };
        // Capture the active ID with the snapshot. Listing or previewing a
        // candidate must not reopen the audio file or read the cache body.
        let active = if let Some(id) = &input.choice.pinned {
            id.parse().ok()
        } else if search && !ranked.is_empty() && display_cache && !input.choice.never {
            let shared = self.shared.clone();
            let lib = self.lib.clone();
            let lookup = input.clone();
            tokio::task::spawn_blocking(move || shared.display_cache(&lib, &lookup, now))
                .await
                .map_err(|_| error(ErrorCode::Io))??
                .and_then(|(entry, _)| entry.remote_id?.parse().ok())
        } else {
            None
        };
        let candidates = if accept {
            vec![]
        } else {
            ranked
                .into_iter()
                .map(|r| {
                    let entry = adopted(input, &r, now);
                    let b = r.hit.track;
                    let lines = r
                        .hit
                        .lyrics
                        .as_ref()
                        .map_or(&[][..], |l| l.lines.as_slice());
                    let line_count = lines.len() as u32;
                    let excerpt = excerpt(lines);
                    let public = MetadataCandidate::Lyrics {
                        candidate_id: token(),
                        provider: ID.into(),
                        score: r.score,
                        reasons: r.reasons,
                        title: b.title,
                        artist: b.artist,
                        album: b.album,
                        duration_ms: b.duration_ms,
                        script: r.script,
                        word_synced: entry.format.as_deref() == Some("enhanced_lrc"),
                        merged_count: (r.ids.len() > 1).then_some(r.ids.len() as u16),
                        in_use: active.is_some_and(|id| r.ids.contains(&id)),
                        line_count,
                        excerpt,
                        format: r.hit.lyrics.map(|l| lyrics_info(l).format),
                        instrumental: entry.status == "instrumental",
                    };
                    Candidate { public, entry }
                })
                .collect()
        };
        Ok(Output {
            local_plain,
            state,
            entry,
            candidates,
        })
    }

    async fn fetch(
        &self,
        t: &Task,
        input: &Input,
        lookup: Lookup,
        budget: &mut Budget,
        refresh: Option<&CacheEntry>,
    ) -> Result<Fetch> {
        let clock = self.shared.clock.as_ref();
        let auto = matches!(t.action, MetadataAction::Ensure) && t.input.choice.pinned.is_none();
        loop {
            if auto {
                t.input.check.renew_if_stale();
            }
            self.gate(t)?;
            let service = service(ID);
            let mut lane = service.lock().await;
            let (stored_failures, stored_until) =
                self.lib.metadata_backoff(ID).map_err(library_error)?;
            lane.failures = lane.failures.max(stored_failures);
            lane.retry_at = lane.retry_at.max(stored_until);
            let (failures, until) = (lane.failures, lane.retry_at);
            let now = clock.now();
            let wait = Duration::from_millis(until.saturating_sub(clock.unix_ms()).max(0) as u64)
                .max(lane.wait(now));
            if wait >= t.deadline(now).saturating_duration_since(now) {
                let mut err = error(ErrorCode::ProviderRateLimited);
                err.details.retry_at_ms = Some(
                    until
                        .max(clock.unix_ms().saturating_add(wait.as_millis() as i64))
                        .min(MAX_SAFE_INTEGER as i64),
                );
                return Err(err);
            }
            if !wait.is_zero() {
                clock.sleep(wait).await;
                timing("rate_wait", clock, now);
            }
            if auto {
                t.input.check.renew_if_stale();
            }
            self.gate(t)?;
            if auto
                && !t.input.check.fresh(clock.now())
                && !input.requirement().satisfied(self.local(t).await?.as_ref())
            {
                return Ok(Fetch::Local);
            }
            self.gate(t)?;
            if let Some(entry) = refresh {
                let clock = self.shared.clock.clone();
                if !self
                    .lib
                    .claim_lyrics_refresh(t.input.id(), entry, MATCH, move || clock.unix_ms())
                    .map_err(library_error)?
                {
                    return Ok(Fetch::RecheckCache);
                }
                budget.retry = false;
            }
            budget.remaining -= 1;
            let slot = Slot {
                lane: &mut lane,
                clock,
                submitted: OnceLock::new(),
            };
            let cx = LookupContext {
                deadline: t.deadline(clock.now()),
                cancelled: &t.cancelled,
                transport: &Authorized {
                    runner: self,
                    task: t,
                    submitted: &slot.submitted,
                },
                clock,
                lyrics_budget: &mut budget.lyrics,
            };
            let result = tokio::time::timeout(
                provider::REQUEST_TIMEOUT,
                self.provider.lookup(cx, lookup.clone()),
            )
            .await
            .unwrap_or(Err(ProviderError::Timeout));
            drop(slot);
            let (code, delay) = match result {
                Ok(Found::Lyrics { hits, full_page }) => {
                    self.gate(t)?;
                    if failures > 0 {
                        lane.failures = 0;
                        lane.retry_at = 0;
                        self.lib
                            .set_metadata_backoff(ID.into(), 0, 0)
                            .map_err(library_error)?;
                    }
                    return Ok(Fetch::Hits { hits, full_page });
                }
                Err(ProviderError::RateLimited { retry_after_ms }) => {
                    (ErrorCode::ProviderRateLimited, retry_after_ms)
                }
                Err(ProviderError::Transport) => (ErrorCode::ProviderUnavailable, None),
                Err(ProviderError::Timeout) => (ErrorCode::ProviderTimeout, None),
                Err(ProviderError::Cancelled) => return Err(error(ErrorCode::Cancelled)),
                Err(ProviderError::Gone) => return Err(error(ErrorCode::MetadataCandidateStale)),
                Err(
                    ProviderError::Rejected
                    | ProviderError::KeyRejected
                    | ProviderError::ClientBackoff,
                ) => {
                    return Err(error(ErrorCode::ProviderUnavailable));
                }
                Ok(_) | Err(_) => return Err(error(ErrorCode::ProviderBadResponse)),
            };
            let base = delay.unwrap_or_else(|| (5000u64 << failures.min(8)).min(900_000));
            let mut ms = base.saturating_add(fastrand::u64(0..=base / 5));
            if delay.is_none() {
                ms = ms.min(900_000);
            }
            let due = clock
                .unix_ms()
                .saturating_add_unsigned(ms)
                .min(MAX_SAFE_INTEGER as i64);
            lane.failures = failures.saturating_add(1);
            lane.retry_at = due;
            let saved = self.lib.set_metadata_backoff(ID.into(), lane.failures, due);
            self.gate(t)?;
            saved.map_err(library_error)?;
            if !budget.retry
                || budget.remaining == 0
                || Duration::from_millis(ms)
                    >= t.deadline(clock.now())
                        .saturating_duration_since(clock.now())
            {
                let mut e = error(code);
                e.details.retry_at_ms = Some(due);
                return Err(e);
            }
            budget.retry = false;
        }
    }
}
// A provider ID can be edited in place. Only enrich a live pin when every
// line and translation remains exactly what the user selected.
fn same_pinned_text(entry: &CacheEntry, next: &mpmp_library::Lyrics) -> bool {
    entry
        .raw
        .as_deref()
        .and_then(parse_lyrics)
        .is_some_and(|old| {
            old.lines
                .iter()
                .map(|l| (&l.text, &l.translation))
                .eq(next.lines.iter().map(|l| (&l.text, &l.translation)))
        })
}

fn excerpt(lines: &[mpmp_library::LyricsLine]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.text.trim())
        .filter(|s| sung(s))
        .take(3)
        .map(|s| s.chars().take(80).collect())
        .collect()
}

fn adopted(input: &Input, r: &Ranked, now: i64) -> CacheEntry {
    let l = r.hit.lyrics.as_ref();
    CacheEntry {
        key: input.cache_key(),
        provider: ID.into(),
        version: VERSION.into(),
        match_version: MATCH,
        status: if l.is_none() {
            "instrumental"
        } else {
            "lyrics"
        }
        .into(),
        remote_id: Some(r.hit.id.to_string()),
        score: Some(r.score),
        format: l.map(|l| {
            serde_json::to_value(l.format)
                .unwrap()
                .as_str()
                .unwrap()
                .into()
        }),
        raw: l.map(|l| l.raw.clone()),
        fetched_at_ms: now,
        expires_at_ms: now + 30 * DAY,
    }
}
