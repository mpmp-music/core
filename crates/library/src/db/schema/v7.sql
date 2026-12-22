-- User intent survives cache eviction, unavailable tracks and removed roots.
CREATE TABLE metadata_choice (
    kind TEXT NOT NULL, subject TEXT NOT NULL, mode TEXT NOT NULL,
    provider TEXT, remote_id TEXT, artist_mbid TEXT, qid TEXT, file_title TEXT,
    pinned_version TEXT, custom_hash TEXT, album_key TEXT, anchor_track INTEGER,
    revision INTEGER NOT NULL,
    PRIMARY KEY(kind, subject)
) WITHOUT ROWID;

CREATE TABLE lyrics_offsets (
    track_id INTEGER PRIMARY KEY,
    delay_ms INTEGER NOT NULL CHECK(delay_ms BETWEEN -10000 AND 10000)
);

CREATE TABLE metadata_cache (
    kind TEXT NOT NULL, subject TEXT NOT NULL, provider TEXT NOT NULL,
    input_hash TEXT NOT NULL, provider_version TEXT NOT NULL, match_version INTEGER NOT NULL,
    status TEXT NOT NULL, remote_id TEXT, score INTEGER, format TEXT, asset_hash TEXT,
    fetched_at_ms INTEGER NOT NULL, last_used_at_ms INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY(kind, subject, provider, input_hash)
) WITHOUT ROWID;
CREATE INDEX metadata_expiry ON metadata_cache(expires_at_ms);
CREATE INDEX metadata_assets ON metadata_cache(asset_hash, last_used_at_ms);

CREATE TABLE metadata_backoff (
    service TEXT PRIMARY KEY, failures INTEGER NOT NULL, retry_at_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE track_artist_mbids (
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    role TEXT NOT NULL, ordinal INTEGER NOT NULL, artist_key TEXT NOT NULL, mbid TEXT NOT NULL,
    PRIMARY KEY(track_id, role, ordinal)
) WITHOUT ROWID;

CREATE TABLE artist_assets (
    provider TEXT NOT NULL, remote_id TEXT NOT NULL, revision TEXT NOT NULL,
    artist_mbid TEXT NOT NULL, qid TEXT NOT NULL, file_title TEXT NOT NULL,
    content_hash TEXT NOT NULL, credit_json TEXT NOT NULL, checked_at_ms INTEGER NOT NULL,
    PRIMARY KEY(provider, remote_id, revision)
) WITHOUT ROWID;
