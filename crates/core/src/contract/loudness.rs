use super::*;

/// Gain data available for the track's scanned version.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GainData {
    /// Complete current measurement statistics, including measured silence.
    Measured,
    /// Measurement of this file version failed. Existing tags remain usable for playback.
    Failed,
    /// Both track and album ReplayGain tags are present.
    Tags,
    /// No complete gain data. Partial progress alone counts as none.
    #[default]
    None,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

/// Selects the full list for a loudness check, independently of paging.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessList {
    /// The current queue, including unavailable rows.
    Queue,
    /// The main library tracks list.
    Library,
    /// Album, playlist, search, explicit tracks or a track query. Use an artist filter
    /// in a track query for an artist view. Playlist start and revision are ignored.
    Context { context: PlayContext },
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessPolicy {
    Smart,
    #[default]
    OnImport,
    Off,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DevicePower {
    Saver,
    #[default]
    Normal,
    Charging,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DeviceThermal {
    #[default]
    Normal,
    Severe,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessScope {
    AllPending,
    /// Retry all still-failed, available file versions in one transaction.
    RetryFailed,
    Album {
        album: String,
    },
    Tracks {
        tracks: Vec<TrackId>,
    },
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessSystemPause {
    PowerSaver,
    LowBattery,
    Thermal,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessPauseReason {
    User,
    System {
        reason: LoudnessSystemPause,
    },
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessLaneState {
    Running,
    Waiting,
    Paused,
    #[default]
    Idle,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessWait {
    Playback,
    Checkpoint,
    Rescan,
    Retry,
    Decoder,
    Access,
    /// Decode-only fallback for a value this build does not know. Clients never send it.
    #[serde(other)]
    Unknown,
}

/// Last verified failure for the current file version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoudnessFailure {
    pub track: TrackId,
    pub code: ErrorCode,
    /// Sanitised engine diagnostic, up to 200 UTF-8 bytes. Older records have none.
    #[serde(default)]
    pub detail: Option<String>,
    /// Unix milliseconds, unknown for older records.
    #[serde(default)]
    pub failed_at_ms: Option<i64>,
    /// Queued or running in the unpaused manual lane. Still counted in failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retrying: bool,
}

/// Status of the user-visible lane. Remaining includes the active track.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LoudnessQueueStatus {
    pub state: LoudnessLaneState,
    pub reason: Option<LoudnessPauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<LoudnessWait>,
    /// Next scheduled check for a waiting queue, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_at_ms: Option<u64>,
    /// Entries deferred after transient errors in this batch. Cleared on a new batch or Clear.
    #[serde(default)]
    pub deferred: u64,
    pub remaining: u64,
    /// Entries processed, including failures and cache hits. On natural completion
    /// the final event reports done == total. An empty queue query or clear returns zero.
    pub done: u64,
    /// Sum of done and remaining.
    pub total: u64,
    pub current_track: Option<TrackId>,
    pub fraction: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoudnessPartialInfo {
    pub measured_frames: u64,
    /// Null when the source provides no reliable frame count.
    pub total_frames: Option<u64>,
}
