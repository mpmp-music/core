//! Online metadata consent, local projections and short-lived choices.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataTarget {
    Lyrics {
        track: TrackId,
    },
    ArtistImage {
        view: ArtistView,
        name: String,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataTerms {
    Lyrics {
        title: String,
        artist: String,
        #[serde(default)]
        album: Option<String>,
    },
    Artist {
        name: String,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataAction {
    Ensure,
    EnsureBackground,
    Search {
        provider: String,
        #[serde(default)]
        terms: Option<MetadataTerms>,
    },
    Images {
        candidate_id: Option<String>,
    },
    Preview {
        candidate_id: String,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataChoice {
    Auto,
    Never,
    Pin {
        candidate_id: String,
    },
    AlbumCover {
        album_key: String,
    },
    Review,
    Custom {
        token: String,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

/// Script of the sung text. Unknown also covers instrumental and unclassified text.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LyricsScript {
    Han,
    Kana,
    Hangul,
    Latin,
    Mixed,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetadataPreviewLine {
    pub start_ms: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataCandidate {
    Lyrics {
        candidate_id: String,
        provider: String,
        score: u8,
        reasons: Vec<String>,
        title: String,
        artist: String,
        album: Option<String>,
        duration_ms: Option<u64>,
        format: Option<LyricsFormat>,
        instrumental: bool,
        #[serde(default)]
        script: LyricsScript,
        #[serde(default)]
        word_synced: bool,
        /// Number of distinct records represented, including this one. Omitted for a singleton.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        merged_count: Option<u16>,
        /// The pinned or active provider record belongs to this group.
        #[serde(default)]
        in_use: bool,
        #[serde(default)]
        line_count: u32,
        /// Up to three nonblank lines, each limited to 80 Unicode scalar values.
        #[serde(default)]
        excerpt: Vec<String>,
    },
    Person {
        candidate_id: String,
        provider: String,
        score: u8,
        reasons: Vec<String>,
        mbid: String,
        name: String,
        aliases: Vec<String>,
        kind: Option<String>,
        area: Option<String>,
        years: Option<String>,
        disambiguation: String,
        /// Up to three matching local album titles, with year matches first.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        matched_albums: Vec<String>,
        /// The first part of a bracketed artist name that is this person's name or an
        /// alias: "BTS" for "BTS（防弹少年团）". Omitted when that is the whole name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_name: Option<String>,
    },
    Image {
        candidate_id: String,
        provider: String,
        score: u8,
        reasons: Vec<String>,
        mbid: String,
        title: String,
        width: u32,
        height: u32,
        attribution: Attribution,
        preview_revision: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wide: bool,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataNetworkState {
    Unavailable,
    Offline,
    Metered,
    Unmetered,
    Unclassified,
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataState {
    Idle,
    Blocked,
    Queued,
    Running,
    Ready,
    NeedsChoice,
    NotFound,
    Failed,
    Cancelled,
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataMode {
    Auto,
    Pin,
    Never,
    Review,
    AlbumCover,
    Custom,
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataStage {
    Local,
    Lyrics,
    Identity,
    Theaudiodb,
    Download,
    Save,
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataCapability {
    Lyrics,
    ArtistImages,
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetadataProvider {
    pub id: String,
    pub version: String,
    pub capabilities: Vec<MetadataCapability>,
    pub needs_network: bool,
    pub enabled: bool,
    pub priority: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_key: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_check: Option<MetadataKeyCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PlaybackLyrics {
    pub source: LyricsSource,
    pub provider: Option<String>,
    pub cached: bool,
    pub format: LyricsFormat,
    pub lines: Vec<LyricsLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MetadataStatus {
    /// A local plain copy is available, including while automatic timing is in use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_plain: bool,
    pub mode: MetadataMode,
    pub revision: String,
    pub state: MetadataState,
    pub job: Option<JobId>,
    pub stage: Option<MetadataStage>,
    pub provider: Option<String>,
    pub updated_at_ms: Option<i64>,
    pub retry_at_ms: Option<i64>,
    pub error: Option<ContractError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Attribution {
    pub title: String,
    pub author: String,
    pub credit: String,
    pub source_url: String,
    pub license: String,
    pub version: Option<String>,
    pub jurisdiction: Option<String>,
    pub license_url: Option<String>,
    pub pd_basis: Option<String>,
    pub notices: Vec<String>,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)]
pub enum ArtistImage {
    AlbumCover {
        album_key: String,
        album_title: String,
        art_track: TrackId,
        cover_revision: Option<String>,
        revision: String,
    },
    Custom {
        revision: String,
        width: u32,
        height: u32,
    },
    Photo {
        revision: String,
        width: u32,
        height: u32,
        provider: String,
        attribution: Attribution,
    },
    /// Decode-only fallback for a value this build does not know; never send it.
    #[serde(other)]
    Unknown,
}

/// Last provider credential check. Unknown means the current value is unchecked.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MetadataKeyCheck {
    Ok,
    Rejected,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Input-only credential. Command serialization and debug output redact it.
#[derive(Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(extend("writeOnly" = true))]
pub struct MetadataApiKey(pub String);

impl std::fmt::Debug for MetadataApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Serialize for MetadataApiKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("")
    }
}
