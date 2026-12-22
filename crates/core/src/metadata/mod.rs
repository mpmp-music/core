//! Local playback projections and consent. Only the worker can invoke a provider.
use crate::{
    catalog::{Catalog, lyrics_info, track_info, track_not_found},
    contract::*,
};
use mpmp_library::{
    Library,
    metadata::{CacheEntry, Choice, Stamp},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, atomic::AtomicUsize},
    time::Instant,
};

pub(crate) mod artist;
#[cfg(feature = "online-metadata")]
pub(crate) mod artist_online;
#[cfg(feature = "online-metadata")]
mod artist_provider;
mod cover;
#[cfg(feature = "online-metadata")]
mod credit;
#[cfg(feature = "online-metadata")]
mod http;
#[cfg(feature = "online-metadata")]
mod lrclib;
#[cfg(feature = "online-metadata")]
mod lyricsfile;
#[cfg(feature = "online-metadata")]
mod matching;
mod plain;
mod playback;
#[cfg(feature = "online-metadata")]
pub mod provider;
#[cfg(feature = "online-metadata")]
mod theaudiodb;
#[cfg(feature = "online-metadata")]
pub(crate) mod worker;
#[cfg(feature = "online-metadata")]
use std::time::Duration;

// ICU 78.2, see NOTICE. Each section is a sorted sequence of input/output
// pairs for single BMP Han characters. No phrase or context substitutions.
type Map = HashMap<char, char>;
static HAN: LazyLock<(Map, Map)> = LazyLock::new(|| {
    let data = include_str!("han.txt").replace('\r', "");
    let (to_simple, to_traditional) = data.split_once("\n\n").unwrap();
    let pairs = |text: &str| {
        let mut chars = text.chars().filter(|c| !c.is_whitespace());
        std::iter::from_fn(|| Some((chars.next()?, chars.next()?))).collect()
    };
    (pairs(to_simple), pairs(to_traditional))
});

pub(crate) const READERS: usize = 2;
pub(crate) type LocalRead = Box<dyn FnOnce() + Send>;

pub(crate) const AUDIO_DB: &str = "theaudiodb";
pub(crate) const ID: &str = "lrclib";
const VERSION: &str = "1.0.0";
// Keep the input hash stable so adopted r47 lyrics remain available offline.
const R47_MATCH: i64 = 2;
const R48_MATCH: i64 = 3; // Also used by r49.
const MATCH: i64 = 4;
#[cfg(feature = "online-metadata")]
const DAY: i64 = 86_400_000;
pub(crate) type Result<T, E = ContractError> = std::result::Result<T, E>;

// Use the same definition for candidate excerpts, script and timing coverage.
fn sung(text: &str) -> bool {
    let s = text.trim();
    if s.is_empty() || (s.starts_with('[') && s.ends_with(']')) {
        return false;
    }
    !s.split_once([':', '：']).is_some_and(|(key, _)| {
        matches!(
            key.trim(),
            "词" | "詞"
                | "曲"
                | "作词"
                | "作詞"
                | "作曲"
                | "编曲"
                | "編曲"
                | "演唱"
                | "歌手"
                | "作词人"
                | "作曲人"
                | "制作人"
                | "製作人"
                | "作詞者"
                | "作曲者"
        ) || [
            "lyrics",
            "lyrics by",
            "music by",
            "written by",
            "composer",
            "artist",
        ]
        .iter()
        .any(|label| key.trim().eq_ignore_ascii_case(label))
    })
}

// Provider bodies retain their original markers in the cache. Apply this
// before ranking and on every read, including in builds without networking.
fn classify_timing(mut lyrics: mpmp_library::Lyrics) -> mpmp_library::Lyrics {
    use mpmp_library::LyricsFormat;
    if lyrics.format == LyricsFormat::EnhancedLrc {
        let mut total = 0;
        let mut timed = 0;
        for line in &mut lyrics.lines {
            if line.words.len() == 1 {
                line.words.clear();
            }
            if sung(&line.text) {
                total += 1;
                timed += usize::from(!line.words.is_empty());
            }
        }
        if timed * 2 <= total {
            lyrics.format = LyricsFormat::Lrc;
        }
    }
    lyrics
}

fn parse_lyrics(raw: &str) -> Option<mpmp_library::Lyrics> {
    mpmp_library::metadata::parse_lyrics(raw).map(classify_timing)
}

pub trait Clock: Send + Sync {
    fn unix_ms(&self) -> i64;
    fn now(&self) -> Instant {
        Instant::now()
    }
    #[cfg(feature = "online-metadata")]
    fn sleep(&self, duration: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}
struct SystemClock;
impl Clock for SystemClock {
    fn unix_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }
}

#[derive(Clone, Default)]
pub struct Options {
    pub clock: Option<Arc<dyn Clock>>,
    /// No implicit transport. Offline builds cannot install one.
    #[cfg(feature = "online-metadata")]
    pub transport: Option<Arc<dyn provider::Transport>>,
}

#[cfg(feature = "online-metadata")]
impl Options {
    /// Install the built-in transport. No client or connection is created until
    /// the first request that passes the worker's consent and network gates.
    pub fn lrclib(app_version: &'static str) -> Self {
        Self {
            clock: None,
            transport: Some(Arc::new(http::Http::new(app_version))),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Preferences {
    version: u32,
    pub network_enabled: bool,
    pub allow_metered: bool,
    pub lrclib: bool,
    #[serde(default)]
    pub theaudiodb: bool,
    pub lyrics_delay_ms: i32,
    /// The switch of the former picture source. It never counts as consent for another
    /// source; it only tells the user that theirs is gone, until they have seen it.
    #[serde(default, alias = "mb_commons")]
    pub artist_source_replaced: bool,
}
impl Preferences {
    /// Consent never travels with a backup. Keep the local legacy-source notice.
    pub(crate) fn after_restore(&self, lyrics_delay_ms: i32) -> Self {
        Self {
            lyrics_delay_ms,
            artist_source_replaced: self.artist_source_replaced,
            ..Self::default()
        }
    }
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: 1,
            network_enabled: false,
            allow_metered: false,
            lrclib: false,
            theaudiodb: false,
            lyrics_delay_ms: 0,
            artist_source_replaced: false,
        }
    }
}

pub(crate) fn error(code: ErrorCode) -> ContractError {
    let mut err = ContractError::new(code.kind(), code, code.as_str());
    if matches!(
        code,
        ErrorCode::ProviderBadResponse
            | ErrorCode::ProviderRateLimited
            | ErrorCode::ProviderTimeout
            | ErrorCode::ProviderUnavailable
    ) {
        err.details.provider = Some(ID.into());
    }
    err.details.retryable = matches!(
        code,
        ErrorCode::MetadataOffline
            | ErrorCode::MetadataMetered
            | ErrorCode::ProviderTimeout
            | ErrorCode::ProviderRateLimited
            | ErrorCode::ProviderUnavailable
            | ErrorCode::JobBusy
    );
    err
}
// Never include a path, provider exception, SQL or a response body in metadata
// diagnostics. This covers receipts, query results, job history and events.
pub(crate) fn library_error(e: mpmp_library::LibraryError) -> ContractError {
    if e.is_device_full() {
        return error(ErrorCode::DeviceStorageFull);
    }
    let code = ErrorCode::parse(e.code());
    error(if code == ErrorCode::Unknown {
        ErrorCode::Io
    } else {
        code
    })
}

pub(crate) fn store(catalog: &dyn Catalog) -> Result<&Library> {
    catalog
        .metadata_store()
        .ok_or_else(|| error(ErrorCode::NotImplemented))
}
pub(crate) fn token() -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).expect("system random source");
    format!("{:032x}", u128::from_le_bytes(bytes))
}

pub(crate) struct Candidate {
    pub public: MetadataCandidate,
    pub entry: CacheEntry,
}
pub(crate) struct View {
    pub status: MetadataStatus,
    pub stamp: Option<Stamp>,
    pub key: String,
    pub candidates: Vec<Candidate>,
    pub manual_search: bool,
    pub expires: i64,
    pub transient: Option<CacheEntry>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ArtistCredential {
    key: Option<String>,
    check: MetadataKeyCheck,
}

pub(crate) fn valid_api_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) struct Data {
    credential: ArtistCredential,
    pub prefs: Preferences,
    pub network: MetadataNetworkState,
    pub views: HashMap<TrackId, View>,
    pub pin_local: std::collections::VecDeque<(TrackId, Stamp, bool)>,
    pub dirty: bool,
    pub generation: u64,
    #[cfg(feature = "online-metadata")]
    pub artist_generation: u64,
    #[cfg(feature = "online-metadata")]
    pub artist_key_generation: u64,
}
impl Data {
    pub fn allowed(&self) -> Result<()> {
        if !self.prefs.network_enabled || !self.prefs.lrclib {
            return Err(error(ErrorCode::MetadataDisabled));
        }
        self.network_allowed()
    }

    #[cfg(feature = "online-metadata")]
    pub(crate) fn artist_allowed(&self) -> Result<()> {
        if self.audiodb_key().is_none() {
            if self.photos_visible() && self.credential.check == MetadataKeyCheck::Rejected {
                return Err(error(ErrorCode::MetadataKeyRejected));
            }
            return Err(error(ErrorCode::MetadataDisabled));
        }
        self.network_allowed()
    }

    pub(crate) fn photos_visible(&self) -> bool {
        self.prefs.network_enabled && self.prefs.theaudiodb && self.credential.key.is_some()
    }

    #[cfg(feature = "online-metadata")]
    pub(crate) fn audiodb_key(&self) -> Option<&str> {
        (self.photos_visible() && self.credential.check != MetadataKeyCheck::Rejected)
            .then_some(self.credential.key.as_deref())
            .flatten()
    }

    fn network_allowed(&self) -> Result<()> {
        match self.network {
            MetadataNetworkState::Unmetered | MetadataNetworkState::Unclassified => Ok(()),
            MetadataNetworkState::Metered if self.prefs.allow_metered => Ok(()),
            MetadataNetworkState::Metered => Err(error(ErrorCode::MetadataMetered)),
            _ => Err(error(ErrorCode::MetadataOffline)),
        }
    }
}

pub(crate) struct Shared {
    pub(crate) artist_images: artist::ArtistImages,
    #[cfg(feature = "online-metadata")]
    artist_views: Mutex<artist_online::Views>,
    pub busy_readers: AtomicUsize,
    pub clock: Arc<dyn Clock>,
    pub online: bool,
    path: Option<PathBuf>,
    credential_path: Option<PathBuf>,
    data: Mutex<Data>,
}
impl Shared {
    pub fn new(path: Option<&std::path::Path>, options: &Options) -> Arc<Self> {
        let path = path.map(|p| p.with_file_name("metadata-settings.json"));
        let prefs = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<Preferences>(&bytes).ok())
            .filter(|p| p.version == 1 && (-10000..=10000).contains(&p.lyrics_delay_ms))
            .unwrap_or_default();
        let credential_path = path
            .as_ref()
            .map(|p| p.with_file_name("metadata-credential.json"));
        let credential = credential_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice::<ArtistCredential>(&bytes).ok())
            .filter(|value| value.key.as_deref().is_none_or(valid_api_key))
            .unwrap_or_default();
        #[cfg(feature = "online-metadata")]
        let online = options.transport.is_some();
        #[cfg(not(feature = "online-metadata"))]
        let online = false;
        Arc::new(Self {
            artist_images: artist::ArtistImages::new(),
            #[cfg(feature = "online-metadata")]
            artist_views: Mutex::default(),
            busy_readers: AtomicUsize::default(),
            path,
            credential_path,
            clock: options
                .clock
                .clone()
                .unwrap_or_else(|| Arc::new(SystemClock)),
            online,
            data: Mutex::new(Data {
                credential,
                prefs,
                network: MetadataNetworkState::Unavailable,
                views: HashMap::new(),
                pin_local: Default::default(),
                dirty: false,
                generation: 0,
                #[cfg(feature = "online-metadata")]
                artist_generation: 0,
                #[cfg(feature = "online-metadata")]
                artist_key_generation: 0,
            }),
        })
    }
    pub fn data(&self) -> std::sync::MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn save(&self, prefs: &Preferences) -> Result<()> {
        Self::save_private(self.path.as_deref(), prefs)
    }

    fn save_private(path: Option<&std::path::Path>, value: &impl Serialize) -> Result<()> {
        let Some(path) = path else {
            return Ok(());
        };
        let write = || -> std::io::Result<()> {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            std::fs::create_dir_all(parent)?;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer(&mut file, value)?;
            file.as_file().sync_all()?;
            if path.ends_with("metadata-settings.json") {
                let tmp = file.into_temp_path();
                crate::actor::backup::save_newer(&tmp, path, true)?;
            } else {
                file.persist(path)?;
            }
            Ok(())
        };
        write().map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            ) {
                return error(ErrorCode::DeviceStorageFull);
            }
            ContractError::failed(
                ErrorCode::Io,
                "Could not save metadata preferences. Retry before restarting.",
            )
            .retryable()
        })
    }

    pub(crate) fn set_artist_key(&self, key: Option<String>) -> Result<bool> {
        let key = key.map(|value| value.trim().to_owned());
        if key.as_deref().is_some_and(|key| !valid_api_key(key)) {
            return Err(error(ErrorCode::OutOfRange).with_field("command.key"));
        }
        let mut data = self.data();
        if data.credential.key.is_none() && key.is_none() {
            return Ok(false);
        }
        let credential = ArtistCredential {
            key,
            check: MetadataKeyCheck::Unknown,
        };
        Self::save_private(self.credential_path.as_deref(), &credential)?;
        data.credential = credential;
        #[cfg(feature = "online-metadata")]
        {
            data.artist_generation = data.artist_generation.wrapping_add(1);
            data.artist_key_generation = data.artist_key_generation.wrapping_add(1);
        }
        Ok(true)
    }

    #[cfg(feature = "online-metadata")]
    pub(crate) fn record_artist_key_check(&self, generation: u64, check: MetadataKeyCheck) -> bool {
        let mut data = self.data();
        if data.artist_generation != generation || data.credential.check == check {
            return false;
        }
        data.credential.check = check;
        let _ = Self::save_private(self.credential_path.as_deref(), &data.credential);
        true
    }

    pub fn query(
        &self,
        catalog: &dyn Catalog,
        query: Query,
        actor: &crossbeam_channel::Sender<crate::actor::Msg>,
    ) -> Result<QueryResult> {
        let lib = store(catalog)?;
        let track = match query {
            q @ (Query::ArtistPhotoBacklog { .. } | Query::ArtistPhotoChoices { .. }) => {
                return self.query_artist_backlog(lib, q);
            }
            Query::ArtistImage { view, name } => return self.query_artist(lib, view, name, false),
            Query::MetadataStatus {
                target: MetadataTarget::ArtistImage { view, name },
            } => {
                return self.query_artist(lib, view, name, true);
            }
            Query::MetadataCandidates {
                target: MetadataTarget::ArtistImage { view, name },
            } => {
                #[cfg(feature = "online-metadata")]
                if self.online {
                    return self.artist_candidates(lib, view, name);
                }
                let QueryResult::MetadataStatus { status } =
                    self.query_artist(lib, view, name, true)?
                else {
                    unreachable!("artist status query returns metadata status");
                };
                return Ok(QueryResult::MetadataCandidates {
                    revision: status.revision,
                    expires_at_ms: None,
                    candidates: Vec::new(),
                });
            }
            Query::MetadataSettings => {
                let d = self.data();
                let p = &d.prefs;
                #[cfg(not(feature = "online-metadata"))]
                let providers = vec![];
                #[cfg(feature = "online-metadata")]
                let mut providers = vec![];
                #[cfg(feature = "online-metadata")]
                if self.online {
                    use provider::Provider;
                    let info = lrclib::Lrclib.info();
                    providers.push(MetadataProvider {
                        id: info.id.into(),
                        version: info.version.into(),
                        capabilities: info.capabilities,
                        needs_network: info.needs_network,
                        enabled: p.lrclib,
                        priority: 0,
                        has_key: None,
                        key_check: None,
                    });
                    let info = artist_provider::ArtistProvider.info();
                    providers.push(MetadataProvider {
                        id: info.id.into(),
                        version: info.version.into(),
                        capabilities: info.capabilities,
                        needs_network: info.needs_network,
                        enabled: p.theaudiodb,
                        priority: 0,
                        has_key: Some(d.credential.key.is_some()),
                        key_check: Some(d.credential.check),
                    });
                }
                return Ok(QueryResult::MetadataSettings {
                    network_enabled: p.network_enabled,
                    allow_metered: p.allow_metered,
                    lyrics_delay_ms: p.lyrics_delay_ms,
                    network_state: d.network,
                    providers,
                    artist_source_replaced: self.online && p.artist_source_replaced,
                });
            }
            Query::PlaybackLyrics { track }
            | Query::MetadataStatus {
                target: MetadataTarget::Lyrics { track },
            }
            | Query::MetadataCandidates {
                target: MetadataTarget::Lyrics { track },
            }
            | Query::MetadataCandidatePreview {
                target: MetadataTarget::Lyrics { track },
                ..
            } => track,
            _ => return Err(ContractError::unknown_variant("metadata target").with_field("target")),
        };
        let mut input = Input::load(lib, track)?;
        let now = self.clock.unix_ms();
        if let Query::MetadataCandidatePreview { candidate_id, .. } = query {
            let entry = self.candidate(&input, &candidate_id, now)?;
            let lines = entry
                .raw
                .as_deref()
                .and_then(parse_lyrics)
                .map(|l| {
                    let mut lines = Vec::new();
                    for line in l.lines {
                        let start_ms = line.start_ms.map(|t| t.min(MAX_SAFE_INTEGER));
                        lines.push(MetadataPreviewLine {
                            start_ms,
                            text: line.text,
                        });
                        if let Some(translation) = line.translation {
                            lines.extend(translation.lines().map(|text| MetadataPreviewLine {
                                start_ms,
                                text: text.to_owned(),
                            }));
                        }
                    }
                    lines
                })
                .unwrap_or_default();
            return Ok(QueryResult::MetadataCandidatePreview { lines });
        }
        let mut status = self.status(&input);
        if matches!(query, Query::MetadataCandidates { .. }) {
            let mut d = self.data();
            let view = d.views.get_mut(&track).filter(|v| input.matches(v));
            let (expires_at_ms, candidates) = match view {
                Some(v) if v.expires > now && !v.candidates.is_empty() => (
                    Some(v.expires),
                    v.candidates.iter().map(|c| c.public.clone()).collect(),
                ),
                Some(v) => {
                    v.candidates.clear();
                    (None, vec![])
                }
                None => (None, vec![]),
            };
            return Ok(QueryResult::MetadataCandidates {
                revision: status.revision,
                expires_at_ms,
                candidates,
            });
        }
        let playback = matches!(query, Query::PlaybackLyrics { .. });
        // An explicit choice survives tag edits. A valid pin can also
        // be displayed without opening the audio document.
        let pin = input.choice.pinned.is_some();
        let mut cached = if pin {
            self.cached(lib, &input, now)?
        } else {
            None
        };
        let auto = input.mode() == MetadataMode::Auto;
        // A best-effort display read may skip an unreadable sidecar. Before
        // displaying any automatic body, establish what is really local.
        // No strict probe for ordinary uncached playback or a valid pin.
        let transient = self
            .data()
            .views
            .get(&track)
            .is_some_and(|v| v.transient.is_some());
        let verify = auto
            && (transient
                || lib
                    .has_lyrics_cache(input.id(), true, now)
                    .map_err(library_error)?);
        let display_local = || catalog.lyrics(track).map_err(|e| error(e.code));
        let showing_pin = cached
            .as_ref()
            .is_some_and(|(entry, _)| entry_state(entry) == Some(MetadataState::Ready));
        let local = if showing_pin {
            None
        } else if verify {
            match lib.checked_lyrics(input.id()) {
                Ok(l) => {
                    if input.bind_local(l.as_ref()) {
                        cached = self
                            .display_cache(lib, &input, now)?
                            .filter(|(e, _)| input.plain.is_none() || e.status == "lyrics");
                    }
                    l.map(lyrics_info)
                }
                Err(_) => display_local()?,
            }
        } else {
            let local = display_local()?;
            if auto && local.is_none() {
                // A concurrent positive publish needs a verified read on
                // the next invalidation. Only recover negative status here.
                cached = self
                    .cached(lib, &input, now)?
                    .filter(|(e, _)| entry_state(e) != Some(MetadataState::Ready));
            }
            local
        };
        let mut instrumental = false;
        let mut lyrics = local.map(|l| playback::project(l, &input.track, false));
        if showing_pin {
            if let Some(plain) = self.pinned_local(&input) {
                status.local_plain = plain;
            }
        } else {
            status.local_plain = lyrics
                .as_ref()
                .is_some_and(|l| l.format == LyricsFormat::Plain);
        }
        let mut current = if lyrics.is_some() {
            Some(MetadataState::Ready)
        } else {
            None
        };
        if let Some((entry, disk)) = cached {
            current = entry_state(&entry).or(current);
            if let Some(l) = entry.raw.as_deref().and_then(parse_lyrics) {
                lyrics = Some(playback::project(lyrics_info(l), &input.track, disk));
            }
            instrumental = entry.status == "instrumental";
            if instrumental {
                lyrics = None;
            }
            if status.updated_at_ms.is_none() {
                status.updated_at_ms = Some(entry.fetched_at_ms);
                status.provider = Some(ID.into());
            }
        }
        if status.job.is_none()
            && !matches!(
                status.state,
                MetadataState::Cancelled | MetadataState::Failed
            )
        {
            let d = self.data();
            if !d.views.get(&track).is_some_and(|v| {
                input.matches(v)
                    && v.expires > now
                    && (v.manual_search
                        || !status.local_plain
                        || (!v.candidates.is_empty() && cover::note(&input.track.title).is_some()))
            }) {
                if lyrics
                    .as_ref()
                    .is_some_and(|l| l.source != LyricsSource::Provider)
                {
                    status.provider = None;
                }
                status.state = current.unwrap_or_else(|| {
                    if input.choice.never
                        || !self.online
                        || d.allowed().is_err()
                        || (!pin && !input.valid())
                    {
                        MetadataState::Blocked
                    } else {
                        MetadataState::Idle
                    }
                });
            }
        }
        if showing_pin && !status.local_plain && self.pinned_local(&input).is_none() {
            let _ = actor.send(crate::actor::Msg::CheckPinnedLocal(Box::new(input.clone())));
        }
        if !playback {
            return Ok(QueryResult::MetadataStatus { status });
        }
        let track_delay_ms = input.choice.delay_ms;
        let effective_delay_ms = track_delay_ms.unwrap_or(self.data().prefs.lyrics_delay_ms);
        if let Some(l) = &mut lyrics {
            playback::delay(l, effective_delay_ms, input.track.duration_ms);
        }
        Ok(QueryResult::PlaybackLyrics {
            lyrics,
            instrumental,
            track_delay_ms,
            effective_delay_ms,
            status,
        })
    }

    // Preview and pin both resolve exactly the snapshot the user was shown.
    pub fn candidate(&self, input: &Input, id: &str, now: i64) -> Result<CacheEntry> {
        self.data()
            .views
            .get(&input.track.id)
            .filter(|v| input.matches(v) && v.expires > now)
            .and_then(|v| {
                v.candidates.iter().find(|c| {
                    matches!(&c.public, MetadataCandidate::Lyrics { candidate_id, provider, .. }
                    if candidate_id == id && provider == ID)
                })
            })
            .map(|c| c.entry.clone())
            .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))
    }

    fn display_cache(
        &self,
        lib: &Library,
        input: &Input,
        now: i64,
    ) -> Result<Option<(CacheEntry, bool)>> {
        let mut cached = self.cached(lib, input, now)?;
        // Display only. The worker must never refresh an old joint credit
        // by ID or use its result when planning a new lookup.
        if cached.is_none()
            && input.plain.is_none()
            && let Some(key) = &input.r47_key
        {
            cached = lib
                .cached_lyrics(input.id(), ID, key, now)
                .map_err(library_error)?
                .filter(|e| {
                    e.version == VERSION
                        && e.match_version == R47_MATCH
                        && e.status == "lyrics"
                        && e.raw.is_some()
                })
                .map(|e| (e, true));
        }
        Ok(cached)
    }

    pub fn cached(
        &self,
        lib: &Library,
        input: &Input,
        now: i64,
    ) -> Result<Option<(CacheEntry, bool)>> {
        let key = input.cache_key();
        let mut cached = self.cached_for_key(lib, input, &key, now)?;
        if cached.is_none() && input.choice.pinned.is_none() {
            for legacy in &input.legacy_artist_keys {
                let legacy = input.key_with_plain(legacy);
                cached = self
                    .cached_for_key(lib, input, &legacy, now)?
                    .filter(|(entry, _)| {
                        matches!(entry.status.as_str(), "lyrics" | "instrumental")
                    });
                if cached.is_some() {
                    break;
                }
            }
        }
        let Some(plain) = &input.plain else {
            return Ok(cached);
        };
        if cached
            .as_ref()
            .is_some_and(|(e, _)| e.status == "not_found")
        {
            return Ok(cached);
        }
        // r50 automatic bodies used the bare track key. Their original
        // metadata gates still apply, but they never checked the local text.
        // Never seed an upgrade from an old miss, plain body or stale ID.
        let candidate = match cached {
            Some(hit) => Some(hit),
            None => self.cached_for_key(lib, input, &input.key, now)?,
        };
        Ok(candidate.filter(|(e, _)| {
            e.match_version == MATCH
                && e.status == "lyrics"
                && e.score.is_some_and(|s| s >= 90)
                && e.raw
                    .as_deref()
                    .and_then(parse_lyrics)
                    .is_some_and(|l| plain.accepts(&l))
        }))
    }

    fn cached_for_key(
        &self,
        lib: &Library,
        input: &Input,
        key: &str,
        now: i64,
    ) -> Result<Option<(CacheEntry, bool)>> {
        if let Some(e) = self
            .data()
            .views
            .get(&input.track.id)
            .filter(|v| input.matches(v))
            .and_then(|v| v.transient.as_ref())
            .filter(|e| e.key == key && e.expires_at_ms > now)
        {
            return Ok(Some((e.clone(), false)));
        }
        Ok(lib
            .cached_lyrics(input.id(), ID, key, now)
            .map_err(library_error)?
            .filter(|e| {
                e.version == VERSION
                    && (matches!(e.match_version, R48_MATCH | MATCH)
                        || (e.match_version == R47_MATCH
                            && matches!(e.status.as_str(), "lyrics" | "instrumental")))
            })
            .map(|e| (e, true)))
    }
    pub fn pinned_local(&self, input: &Input) -> Option<bool> {
        let stamp = input.stamp?;
        self.data()
            .pin_local
            .iter()
            .find_map(|&(track, checked, plain)| {
                (track == input.track.id && checked == stamp).then_some(plain)
            })
    }

    pub fn status(&self, input: &Input) -> MetadataStatus {
        if let Some(v) = self
            .data()
            .views
            .get(&input.track.id)
            .filter(|v| input.matches(v))
        {
            return v.status.clone();
        }
        MetadataStatus {
            local_plain: false,
            revision: input.revision(),
            mode: input.mode(),
            job: None,
            stage: None,
            provider: None,
            state: MetadataState::Idle,
            updated_at_ms: None,
            retry_at_ms: None,
            error: None,
        }
    }
}
#[cfg(feature = "online-metadata")]
pub(crate) enum Refresh {
    Search,
    ById(u64),
}

#[cfg(feature = "online-metadata")]
pub(crate) fn lyrics_refresh(input: &Input, e: &CacheEntry) -> Option<Refresh> {
    if !matches!(e.match_version, R47_MATCH | R48_MATCH) || e.status != "lyrics" {
        return None;
    }
    let id = e.remote_id.as_deref()?.parse().ok()?;
    let old = parse_lyrics(e.raw.as_deref()?)?;
    if old.format == mpmp_library::LyricsFormat::Plain {
        return (input.choice.pinned.is_none() && input.valid()).then_some(Refresh::Search);
    }
    (e.match_version == R47_MATCH && old.lines.iter().all(|l| l.words.is_empty()))
        .then_some(Refresh::ById(id))
}

pub(crate) fn entry_state(entry: &CacheEntry) -> Option<MetadataState> {
    match entry.status.as_str() {
        "instrumental" => Some(MetadataState::Ready),
        "lyrics" if entry.raw.is_some() => Some(MetadataState::Ready),
        "not_found" => Some(MetadataState::NotFound),
        "needs_choice" => Some(MetadataState::NeedsChoice),
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct Input {
    plain: Option<Arc<plain::Plain>>,
    pub check: mpmp_storage::LyricsCheck,
    pub track: TrackInfo,
    pub choice: Choice,
    pub stamp: Option<Stamp>,
    pub key: String,
    r47_key: Option<String>,
    legacy_artist_keys: Vec<String>,
    #[cfg(feature = "online-metadata")]
    recording: Option<String>,
}
fn valid_field(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
pub(crate) fn valid_search_fields(title: &str, artist: &str, album: Option<&str>) -> bool {
    valid_field(title)
        && artist.len() <= 512
        && !artist.chars().any(char::is_control)
        && album.is_none_or(|s| s.len() <= 512 && !s.chars().any(char::is_control))
}
fn valid_fields(title: &str, artist: &str, album: Option<&str>) -> bool {
    !artist.trim().is_empty() && valid_search_fields(title, artist, album)
}
fn joint_members(track: &TrackInfo) -> Vec<&str> {
    if track.artists_source == Some(ArtistListSource::CuePerformer) {
        return Vec::new();
    }
    let mut names: Vec<_> = track
        .tags
        .get("ARTISTS")
        .into_iter()
        .flatten()
        .flat_map(|v| v.split('\0'))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    if names.len() < 2 {
        names = track.artists.iter().map(|a| a.name.as_str()).collect();
    }
    if names.len() < 2 {
        names.clear();
    }
    names
}

// Keep the credited order and punctuation. ARTISTS contains people, not
// necessarily the actual credit (e.g. "A feat. B"). It can disprove a
// truncated credit but must not silently replace the ARTIST field.
fn full_credit(track: &TrackInfo) -> Option<String> {
    let display = track.artist.as_deref()?.trim();
    if track.artists_source == Some(ArtistListSource::CuePerformer) {
        return Some(display.into());
    }
    let raw: Vec<_> = track
        .tags
        .get("ARTIST")
        .into_iter()
        .flatten()
        .flat_map(|v| v.split('\0'))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let credit = if raw.len() > 1 {
        raw.join(" & ")
    } else if track.artists_source == Some(ArtistListSource::ArtistValues)
        && track.artists_complete
        && track.artists.len() > 1
    {
        track
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(" & ")
    } else {
        display.to_owned()
    };
    let mut people: Vec<_> = track
        .artists
        .iter()
        .map(|a| mpmp_library::normalize(&a.name))
        .collect();
    if !track.artists_complete {
        // Old scans may still be awaiting the person-index backfill.
        people.extend(
            track
                .tags
                .get("ARTISTS")
                .into_iter()
                .flatten()
                .flat_map(|s| s.split('\0'))
                .filter(|s| !s.trim().is_empty())
                .map(mpmp_library::normalize),
        );
        people.sort_unstable();
        people.dedup();
    }
    if people.len() > 1 {
        let norm = mpmp_library::normalize(&credit);
        // An individual name may contain a second name as a substring.
        // In that case equality with the first artist is still insufficient.
        if people
            .iter()
            .any(|name| name == &norm || !norm.contains(name))
        {
            return None;
        }
    }
    Some(credit)
}

impl Input {
    pub fn load(lib: &Library, track: TrackId) -> Result<Self> {
        let id = mpmp_library::TrackId(track.0);
        let keys = [
            "TRACKID",
            "RELEASETRACKID",
            "ALBUMID",
            "RELEASEGROUPID",
            "ARTISTID",
            "ALBUMARTISTID",
            "WORKID",
        ]
        .map(|k| format!("MUSICBRAINZ_{k}"));
        let stamp = lib.metadata_stamp(id).map_err(library_error)?;
        let mut tags = keys.to_vec();
        tags.extend(["ARTIST".into(), "ARTISTS".into()]);
        let rows = lib.track_rows(&[id], &tags).map_err(library_error)?;
        let mut track = track_info(rows.first().ok_or_else(|| track_not_found(track))?);
        track.artist = full_credit(&track);
        let choice = lib.lyrics_choice(id).map_err(library_error)?;
        if lib.metadata_stamp(id).map_err(library_error)? != stamp {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        let ids: Vec<Vec<_>> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                let mut ids = track
                    .tags
                    .get(k)
                    .into_iter()
                    .flatten()
                    .filter_map(|s| uuid(s))
                    .collect::<Vec<_>>();
                let mut seen = std::collections::HashSet::new();
                ids.retain(|id| seen.insert(id.clone()));
                if (i < 4 && ids.len() != 1) || (i < 2 && track.cue.is_some()) {
                    ids.clear();
                }
                ids
            })
            .collect();
        let build_key = |ids: &[Vec<String>]| {
            let hash = serde_json::to_vec(&(
                R47_MATCH,
                VERSION,
                mpmp_library::normalize(&track.title),
                track.title_from_file,
                track.artist.as_deref().map(mpmp_library::normalize),
                track.album.as_deref().map(mpmp_library::normalize),
                track.duration_ms,
                ids,
                track.cue.as_ref().map(|c| (c.start_ms, c.end_ms)),
            ))
            .unwrap();
            // An explicit joint declaration can change an ambiguous display
            // credit without changing its spelling. Keep ordinary r47 keys.
            let mut digest = Sha256::new();
            digest.update(hash);
            let members = joint_members(&track);
            let explicit = !members.is_empty() && track.tags.contains_key("ARTISTS");
            let cover = cover::note(&track.title);
            let r47_key =
                (explicit && cover.is_none()).then(|| format!("{:x}", digest.clone().finalize()));
            if explicit {
                digest.update(
                    serde_json::to_vec(
                        &members
                            .iter()
                            .map(|n| mpmp_library::normalize(n))
                            .collect::<Vec<_>>(),
                    )
                    .unwrap(),
                );
            } else if !members.is_empty()
                && track
                    .artist
                    .as_deref()
                    .is_some_and(|s| !s.contains(['&', '/', '、', ',']))
            {
                digest.update(b"joint");
            }
            if let Some(note) = cover {
                digest.update(b"cover/v1");
                digest.update(serde_json::to_vec(&(note.title, note.original)).unwrap());
                if track
                    .album
                    .as_deref()
                    .is_some_and(|album| cover::album_word(&mpmp_library::normalize(album)))
                {
                    digest.update(b"cover-album/v1");
                }
            }
            (format!("{:x}", digest.finalize()), r47_key)
        };
        let (key, r47_key) = build_key(&ids);
        // Earlier ID3v2.3 reads discarded slash-joined artist UUID fields.
        // Try those keys only for positive cached results, without dropping
        // any of the other identity or track data from the key.
        let mut legacy_artist_keys = Vec::new();
        for mask in 1..=3 {
            if (mask & 1 == 0 || ids[4].len() > 1) && (mask & 2 == 0 || ids[5].len() > 1) {
                let mut legacy = ids.clone();
                for (i, slot) in legacy[4..=5].iter_mut().enumerate() {
                    if mask & (1 << i) != 0 {
                        slot.clear();
                    }
                }
                legacy_artist_keys.push(build_key(&legacy).0);
            }
        }
        Ok(Self {
            plain: None,
            check: Default::default(),
            track,
            choice,
            stamp,
            key,
            r47_key,
            legacy_artist_keys,
            #[cfg(feature = "online-metadata")]
            recording: ids[0].first().cloned(),
        })
    }
    pub fn id(&self) -> mpmp_library::TrackId {
        mpmp_library::TrackId(self.track.id.0)
    }
    pub fn pin_key(remote_id: &str) -> String {
        format!("{:x}", Sha256::digest(format!("pin/{ID}/{remote_id}")))
    }
    #[cfg(feature = "online-metadata")]
    pub fn upgrading(&self) -> bool {
        self.plain.is_some()
    }

    /// False means the local copy should be kept without an automatic lookup.
    pub fn bind_local(&mut self, local: Option<&mpmp_library::Lyrics>) -> bool {
        self.plain = local
            .and_then(|l| plain::Plain::from_local(l, &self.track))
            .map(Arc::new);
        local.is_none() || self.plain.is_some()
    }

    #[cfg(feature = "online-metadata")]
    fn requirement(&self) -> mpmp_library::metadata::LocalRequirement {
        use mpmp_library::metadata::LocalRequirement;
        if self.choice.pinned.is_some() {
            LocalRequirement::Any
        } else if let Some(p) = &self.plain {
            LocalRequirement::Unchanged(p.fingerprint)
        } else {
            LocalRequirement::Absent
        }
    }

    pub fn cache_key(&self) -> String {
        if self.plain.is_some() {
            return self.key_with_plain(&self.key);
        }
        self.choice
            .pinned
            .as_deref()
            .map(Self::pin_key)
            .unwrap_or_else(|| self.key_with_plain(&self.key))
    }
    fn key_with_plain(&self, key: &str) -> String {
        if let Some(p) = &self.plain {
            let hash = Sha256::new()
                .chain_update(b"plain/v1")
                .chain_update(key)
                .chain_update(p.fingerprint);
            format!("{:x}", hash.finalize())
        } else {
            key.to_owned()
        }
    }
    pub fn mode(&self) -> MetadataMode {
        if self.choice.never {
            MetadataMode::Never
        } else if self.choice.pinned.is_some() {
            MetadataMode::Pin
        } else {
            MetadataMode::Auto
        }
    }
    pub fn valid(&self) -> bool {
        !self.track.title_from_file
            && valid_fields(
                &self.track.title,
                self.track.artist.as_deref().unwrap_or(""),
                self.track.album.as_deref(),
            )
    }
    pub fn revision(&self) -> String {
        format!("{}-{}-{}", self.track.id.0, self.choice.revision, self.key)
    }
    pub fn matches(&self, v: &View) -> bool {
        v.key == self.key && self.stamp == v.stamp
    }
    pub fn accessible(&self, lib: &Library) -> bool {
        self.stamp.is_some()
            && !lib.root_released(mpmp_library::RootId(self.track.root.0))
            && lib.metadata_stamp(self.id()).is_ok_and(|s| s == self.stamp)
    }
}

fn uuid(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
        && s.bytes().any(|b| b != b'0' && b != b'-'))
    .then(|| s.to_ascii_lowercase())
}
