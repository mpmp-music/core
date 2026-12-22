DROP TRIGGER tracks_dirty_update;
ALTER TABLE tracks ADD COLUMN title_sort BLOB;
ALTER TABLE tracks ADD COLUMN artist_sort BLOB;
ALTER TABLE tracks ADD COLUMN album_sort BLOB;
ALTER TABLE tracks ADD COLUMN album_artist_sort BLOB;
ALTER TABLE tracks ADD COLUMN sort_tag_mask INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tracks ADD COLUMN tags_pending INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tracks ADD COLUMN composer TEXT;
ALTER TABLE tracks ADD COLUMN tagged_work TEXT;
ALTER TABLE tracks ADD COLUMN tagged_movement TEXT;
ALTER TABLE tracks ADD COLUMN id3_work TEXT;
ALTER TABLE tracks ADD COLUMN show_movement INTEGER NOT NULL DEFAULT 0;
ALTER TABLE tracks ADD COLUMN work TEXT;
ALTER TABLE tracks ADD COLUMN movement TEXT;
ALTER TABLE tracks ADD COLUMN work_source TEXT CHECK (work_source IN ('tag', 'inferred'));

ALTER TABLE albums ADD COLUMN title_sort BLOB;
ALTER TABLE albums ADD COLUMN artist_sort BLOB;
ALTER TABLE albums ADD COLUMN works INTEGER NOT NULL DEFAULT 0;
ALTER TABLE artists ADD COLUMN artist_sort BLOB;
ALTER TABLE track_artists ADD COLUMN name_sort BLOB;

CREATE TABLE album_settings (
    id INTEGER PRIMARY KEY,
    album_key TEXT NOT NULL UNIQUE,
    version INTEGER NOT NULL DEFAULT 0,
    work_grouping TEXT NOT NULL CHECK (work_grouping IN ('auto', 'on', 'off'))
);
