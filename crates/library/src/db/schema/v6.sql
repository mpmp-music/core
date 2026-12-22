-- Existing failures stay visible until a new outcome replaces them. Only
-- decode errors from the old analyser qualify for automatic remeasurement.
ALTER TABLE track_loudness_failure ADD COLUMN detail TEXT;
ALTER TABLE track_loudness_failure ADD COLUMN failed_at_ms INTEGER;
ALTER TABLE track_loudness_failure ADD COLUMN analyser_version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE track_loudness ADD COLUMN analysis_incomplete INTEGER NOT NULL DEFAULT 0;

-- A queued retry refers to the previous failure. A new failure clears the
-- marker in the same transaction, even if its code and timestamp match.
ALTER TABLE loudness_queue ADD COLUMN retry_version TEXT;
