CREATE TABLE track_loudness_partial (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    version TEXT NOT NULL,
    range_start INTEGER,
    range_end INTEGER,
    next_frame INTEGER NOT NULL CHECK(next_frame > 0),
    total_frames INTEGER CHECK(total_frames > 0),
    state BLOB NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE loudness_queue (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL,
    origin TEXT NOT NULL CHECK(origin IN ('user', 'import'))
);

CREATE INDEX loudness_queue_order ON loudness_queue(sequence, track_id);
CREATE INDEX loudness_recent_tracks ON tracks(added_at DESC, id DESC) WHERE available=1 AND hidden=0;
CREATE INDEX loudness_frequent_tracks ON track_stats(play_count DESC, last_played_at DESC, track_id) WHERE play_count>=2;

CREATE TABLE loudness_lane (
    id INTEGER PRIMARY KEY CHECK(id=1),
    pause_reason TEXT CHECK(pause_reason IN ('user', 'power_saver', 'low_battery', 'thermal')),
    saver_override INTEGER NOT NULL CHECK(saver_override IN (0, 1))
);

-- Changes are staged until core handles the scan outcome. This also covers a scan
-- interrupted after it committed some tracks, or before core could receive its outcome.
CREATE TABLE loudness_import (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE
);

CREATE TRIGGER loudness_partial_version AFTER UPDATE OF size, mtime_ms, cue_sheet,
    cue_number, cue_start, cue_end, cue_size, cue_mtime_ms, rel_path, root_id, sample_rate, channels ON tracks
WHEN NEW.mtime_ms IS NOT -1 AND (OLD.size IS NOT NEW.size OR OLD.mtime_ms IS NOT NEW.mtime_ms
 OR OLD.cue_sheet IS NOT NEW.cue_sheet OR OLD.cue_number IS NOT NEW.cue_number
 OR OLD.cue_start IS NOT NEW.cue_start OR OLD.cue_end IS NOT NEW.cue_end
 OR OLD.cue_size IS NOT NEW.cue_size OR OLD.cue_mtime_ms IS NOT NEW.cue_mtime_ms
 OR OLD.rel_path IS NOT NEW.rel_path OR OLD.root_id IS NOT NEW.root_id
 OR OLD.sample_rate IS NOT NEW.sample_rate OR OLD.channels IS NOT NEW.channels)
BEGIN
 DELETE FROM track_loudness_partial WHERE track_id=OLD.id
  AND version IS NOT json_array(NEW.size,NEW.mtime_ms,NEW.cue_sheet,NEW.cue_number,NEW.cue_start,NEW.cue_end,NEW.cue_size,NEW.cue_mtime_ms,NEW.rel_path,NEW.root_id,NEW.sample_rate,NEW.channels);
 INSERT INTO loudness_import SELECT NEW.id WHERE NEW.available=1 AND NEW.hidden=0 ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER loudness_import_insert AFTER INSERT ON tracks
WHEN NEW.available=1 AND NEW.hidden=0
BEGIN
 INSERT INTO loudness_import VALUES(NEW.id);
END;

CREATE TRIGGER loudness_import_restore AFTER UPDATE OF available, hidden ON tracks
WHEN NEW.available=1 AND NEW.hidden=0 AND (OLD.available IS NOT 1 OR OLD.hidden IS NOT 0)
BEGIN
 INSERT INTO loudness_import VALUES(NEW.id) ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER loudness_partial_removed AFTER UPDATE OF available, hidden ON tracks
WHEN NEW.available IS NOT 1 OR NEW.hidden IS NOT 0
BEGIN
 DELETE FROM track_loudness_partial WHERE track_id=OLD.id;
 DELETE FROM loudness_queue WHERE track_id=OLD.id;
 DELETE FROM loudness_import WHERE track_id=OLD.id;
END;

CREATE TRIGGER loudness_root_removed AFTER UPDATE OF removed ON roots
WHEN OLD.removed IS NOT 1 AND NEW.removed=1
BEGIN
 DELETE FROM track_loudness_partial WHERE track_id IN (SELECT id FROM tracks WHERE root_id=OLD.id);
 DELETE FROM loudness_queue WHERE track_id IN (SELECT id FROM tracks WHERE root_id=OLD.id);
 DELETE FROM loudness_import WHERE track_id IN (SELECT id FROM tracks WHERE root_id=OLD.id);
END;

CREATE TRIGGER loudness_root_restored AFTER UPDATE OF removed ON roots
WHEN OLD.removed=1 AND NEW.removed=0
BEGIN
 INSERT OR IGNORE INTO loudness_import SELECT id FROM tracks WHERE root_id=NEW.id AND available=1 AND hidden=0;
END;

CREATE TRIGGER loudness_partial_completed AFTER INSERT ON track_loudness
WHEN length(NEW.statistics)=8005
BEGIN
 DELETE FROM track_loudness_partial WHERE track_id=NEW.track_id;
END;
