-- Materialize the state used by track pages and list probes. The source view
-- checks the same file version and tag fields as the loudness scheduler.
CREATE TABLE track_gain_data (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK(state IN ('none', 'tags', 'measured')),
    available INTEGER NOT NULL CHECK(available IN (0, 1))
);

CREATE INDEX track_gain_data_missing ON track_gain_data(track_id) WHERE state='none';

CREATE VIEW current_track_gain_data AS
SELECT t.id AS track_id,
       CASE
         WHEN length(l.statistics)=8005 AND substr(l.statistics,1,5)=X'5231323801' THEN 'measured'
         WHEN t.rg_track_gain IS NOT NULL AND t.rg_album_gain IS NOT NULL THEN 'tags'
         ELSE 'none'
       END AS state,
       t.available AS available
FROM tracks t LEFT JOIN track_loudness l
 ON l.track_id=t.id AND l.version=json_array(t.size,t.mtime_ms,t.cue_sheet,t.cue_number,t.cue_start,
    t.cue_end,t.cue_size,t.cue_mtime_ms,t.rel_path,t.root_id,t.sample_rate,t.channels);

CREATE TABLE loudness_list_counts (
    id INTEGER PRIMARY KEY CHECK(id=1),
    missing INTEGER NOT NULL CHECK(missing >= 0)
);

INSERT INTO track_gain_data SELECT track_id, state, available FROM current_track_gain_data;
INSERT INTO loudness_list_counts SELECT 1, count(*) FROM track_gain_data WHERE available=1 AND state='none';

CREATE TRIGGER loudness_list_count_insert AFTER INSERT ON track_gain_data
WHEN NEW.available=1 AND NEW.state='none'
BEGIN
    UPDATE loudness_list_counts SET missing=missing+1 WHERE id=1;
END;

CREATE TRIGGER loudness_list_count_update AFTER UPDATE ON track_gain_data
WHEN (OLD.available=1 AND OLD.state='none') != (NEW.available=1 AND NEW.state='none')
BEGIN
    UPDATE loudness_list_counts
    SET missing=missing+(NEW.available=1 AND NEW.state='none')-(OLD.available=1 AND OLD.state='none')
    WHERE id=1;
END;

CREATE TRIGGER loudness_list_count_delete AFTER DELETE ON track_gain_data
WHEN OLD.available=1 AND OLD.state='none'
BEGIN
    UPDATE loudness_list_counts SET missing=missing-1 WHERE id=1;
END;

-- Every write path refreshes from the same classification, including trigger
-- driven version invalidation and tag jobs that carry measurements forward.
CREATE VIEW refresh_track_gain_data AS SELECT track_id FROM track_gain_data WHERE 0;

CREATE TRIGGER refresh_track_gain_data_insert INSTEAD OF INSERT ON refresh_track_gain_data
BEGIN
    INSERT INTO track_gain_data(track_id,state,available)
    SELECT track_id,state,available FROM current_track_gain_data WHERE track_id=NEW.track_id
    ON CONFLICT(track_id) DO UPDATE SET state=excluded.state, available=excluded.available
    WHERE state != excluded.state OR available != excluded.available;
END;

CREATE TRIGGER track_gain_data_track_insert AFTER INSERT ON tracks
BEGIN
    INSERT INTO refresh_track_gain_data VALUES(NEW.id);
END;

CREATE TRIGGER track_gain_data_track_update AFTER UPDATE OF size,mtime_ms,cue_sheet,
    cue_number,cue_start,cue_end,cue_size,cue_mtime_ms,rel_path,root_id,sample_rate,channels,
    rg_track_gain,rg_album_gain,available ON tracks
BEGIN
    INSERT INTO refresh_track_gain_data VALUES(NEW.id);
END;

CREATE TRIGGER track_gain_data_loudness_insert AFTER INSERT ON track_loudness
BEGIN
    INSERT INTO refresh_track_gain_data VALUES(NEW.track_id);
END;

CREATE TRIGGER track_gain_data_loudness_update AFTER UPDATE ON track_loudness
BEGIN
    INSERT INTO refresh_track_gain_data VALUES(NEW.track_id);
END;

CREATE TRIGGER track_gain_data_loudness_delete AFTER DELETE ON track_loudness
BEGIN
    INSERT INTO refresh_track_gain_data VALUES(OLD.track_id);
END;
