//! A provider may only request one of these operations. No paths, tags or URLs cross
//! the transport boundary. Implementations never see the database or choose winners.
use super::*;
use std::pin::Pin;

pub type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, ProviderError>> + Send + 'a>>;

#[derive(Clone, PartialEq, Eq)]
pub struct LyricsRequest {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
}

pub struct ProviderInfo {
    pub id: &'static str,
    pub version: &'static str,
    pub api: u16,
    pub capabilities: Vec<MetadataCapability>,
    pub needs_network: bool,
}

#[derive(Clone)]
pub enum Lookup {
    Lyrics(LyricsRequest),
    SearchLyrics(LyricsRequest),
    LyricsById(u64),
    SearchArtists(String),
    ArtistById(String),
    ReleaseGroups {
        mbid: String,
        offset: u32,
    },
    Image(MediaPath),
    AudioDb {
        mbid: String,
        alias: Option<String>,
        key: MetadataApiKey,
    },
}
pub struct LyricsHit {
    pub id: u64,
    pub track: LyricsRequest,
    pub recording: Option<String>,
    /// None is a verified instrumental, never a parse failure.
    pub lyrics: Option<mpmp_library::Lyrics>,
    /// Same record's alternate timing, only needed for local text comparison.
    pub synced_fallback: Option<String>,
}
pub enum Found {
    Lyrics {
        hits: Vec<LyricsHit>,
        /// The server filled the page, including any unusable rows.
        full_page: bool,
    },
    Artists {
        hits: Vec<Option<ArtistHit>>,
        truncated: bool,
    },
    Artist(ArtistHit),
    ArtistRedirect(String),
    ReleaseGroups {
        titles: Vec<(String, Option<i32>)>,
        more: bool,
    },
    Images(Vec<ImageHit>),
    Image(Vec<u8>),
    ImageMissing,
}
#[derive(Clone, Debug)]
pub struct ArtistHit {
    pub mbid: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub kind: Option<String>,
    pub area: Option<String>,
    pub years: Option<String>,
    pub disambiguation: String,
}

/// Created only from a vetted TheAudioDB response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPath {
    pub(super) path: String,
}

impl MediaPath {
    pub fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Clone, Debug)]
pub struct ImageHit {
    pub title: String,
    pub preferred: bool,
    pub width: u32,
    pub height: u32,
    pub revision: String,
    pub attribution: mpmp_library::metadata::artist::Attribution,
    pub download: Option<MediaPath>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Gone,
    Cancelled,
    Timeout,
    RateLimited { retry_after_ms: Option<u64> },
    Transport,
    BadResponse,
    TooLarge,
    Rejected,
    KeyRejected,
    ClientBackoff,
}
pub trait Provider: Send + Sync {
    fn info(&self) -> ProviderInfo;
    fn lookup<'a>(&'a self, cx: LookupContext<'a>, request: Lookup) -> Reply<'a, Found>;
}

#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    Get {
        track_name: String,
        artist_name: String,
        album_name: Option<String>,
        duration: Option<u64>,
    },
    Search {
        track_name: String,
        artist_name: String,
    },
    ById(u64),
    MbSearch(String),
    MbArtist(String),
    MbReleaseGroups {
        mbid: String,
        offset: u32,
    },
    AudioDbArtist {
        mbid: String,
        key: MetadataApiKey,
    },
    AudioDbMedia(MediaPath),
}
impl Endpoint {
    pub fn path(&self) -> String {
        match self {
            Self::Get { .. } => "/api/get".into(),
            Self::Search { .. } => "/api/search".into(),
            Self::ById(id) => format!("/api/get/{id}"),
            Self::MbSearch(_) => "/ws/2/artist/".into(),
            Self::MbArtist(id) => format!("/ws/2/artist/{id}"),
            Self::MbReleaseGroups { .. } => "/ws/2/release-group".into(),
            Self::AudioDbMedia(path) => path.path.clone(),
            Self::AudioDbArtist { .. } => "/api/v1/json/[redacted]/artist-mb.php".into(),
        }
    }
    pub(super) fn is_image(&self) -> bool {
        matches!(self, Self::AudioDbMedia(_))
    }

    pub fn body_limit(&self) -> usize {
        if self.is_image() {
            4 << 20
        } else if matches!(self, Self::Search { .. }) {
            8 << 20
        } else {
            2 << 20
        }
    }
}
pub const ORIGIN: &str = "https://lrclib.net";
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn is_json(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/json")
}

/// Decoded bytes. The live transport enforces the limit while streaming and
/// hands over one bounded buffer. Test transports may supply multiple chunks.
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub retry_after: Option<String>,
    pub chunks: Vec<Vec<u8>>,
}
pub trait Transport: Send + Sync {
    /// Local setup only. Must not resolve hosts or do I/O. The scheduler
    /// reauthorizes after preparation, before get and each future poll.
    fn prepare(&self) -> Result<(), ProviderError> {
        Ok(())
    }

    fn get<'a>(
        &'a self,
        request: Endpoint,
        cancelled: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response>;
}

pub struct LookupContext<'a> {
    pub deadline: Instant,
    pub cancelled: &'a std::sync::atomic::AtomicBool,
    pub transport: &'a dyn Transport,
    pub clock: &'a dyn Clock,
    pub lyrics_budget: &'a mut mpmp_library::metadata::LyricsBudget,
}
