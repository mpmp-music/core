-- A failed measurement belongs to one source version, never to the path alone.
-- Playback keeps its file tags. Explicit retries discard failed checkpoints.
CREATE TABLE track_loudness_failure (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    code TEXT NOT NULL
);

CREATE TRIGGER loudness_failure_version AFTER UPDATE OF size,mtime_ms,cue_sheet,
    cue_number,cue_start,cue_end,cue_size,cue_mtime_ms,rel_path,root_id,sample_rate,channels ON tracks
WHEN NEW.mtime_ms != -1
BEGIN
    DELETE FROM track_loudness_failure WHERE track_id=NEW.id
      AND version IS NOT json_array(NEW.size,NEW.mtime_ms,NEW.cue_sheet,NEW.cue_number,NEW.cue_start,
        NEW.cue_end,NEW.cue_size,NEW.cue_mtime_ms,NEW.rel_path,NEW.root_id,NEW.sample_rate,NEW.channels);
END;

CREATE TRIGGER loudness_failure_completed AFTER INSERT ON track_loudness
WHEN length(NEW.statistics)=8005
BEGIN
    DELETE FROM track_loudness_failure WHERE track_id=NEW.track_id;
END;

-- All list probes and track rows use the same classification. No statistics
-- BLOBs need to be read when browsing a list.
CREATE VIEW track_scan_state AS
SELECT g.track_id, CASE WHEN f.track_id IS NULL THEN g.state ELSE 'failed' END AS state
FROM track_gain_data g LEFT JOIN track_loudness_failure f ON f.track_id=g.track_id;

-- Transient attempts belong to this queue entry, never to the media.
-- Clear, consumption and track removal all delete the associated budget.
CREATE TABLE loudness_queue_retry (
    track_id INTEGER NOT NULL REFERENCES loudness_queue(track_id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 1 AND 5),
    retry_at_ms INTEGER NOT NULL,
    rescan INTEGER NOT NULL,
    awaiting_metadata INTEGER NOT NULL,
    PRIMARY KEY(track_id,version)
) WITHOUT ROWID;

-- A stable automatic conflict may request only one scoped directory scan.
CREATE TABLE loudness_auto_rescan (
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    requested_ms INTEGER NOT NULL,
    PRIMARY KEY(track_id,version)
) WITHOUT ROWID;

CREATE INDEX loudness_auto_rescan_time ON loudness_auto_rescan(requested_ms);
