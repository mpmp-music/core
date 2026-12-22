DROP INDEX albums_title;
CREATE INDEX albums_title ON albums (title_sort IS NULL, title_sort, album_key);
CREATE INDEX albums_title_desc ON albums (title_sort IS NULL, title_sort DESC, album_key);
CREATE INDEX albums_artist_sort ON albums
    (artist_sort IS NULL, artist_sort, title_sort IS NULL, title_sort, album_key);
CREATE INDEX albums_artist_sort_desc ON albums
    (artist_sort IS NULL, artist_sort DESC, title_sort IS NULL, title_sort, album_key);
CREATE INDEX artists_sort ON artists (artist_sort IS NULL, artist_sort, artist_norm);
CREATE INDEX tracks_title_sort ON tracks (title_sort IS NULL, title_sort, id) WHERE available = 1;
CREATE INDEX tracks_artist_sort ON tracks (artist_sort IS NULL, artist_sort, id) WHERE available = 1;

CREATE TRIGGER tracks_dirty_update AFTER UPDATE OF
    available, album_key, album, album_group_artist, group_artist_norm, year,
    disc_no, track_no, rel_path, duration_ms, has_embedded_art, has_folder_art,
    title, genre_norm, title_sort, artist_sort, album_sort, album_artist_sort,
    sort_tag_mask, composer, tagged_work, tagged_movement, id3_work, show_movement
ON tracks BEGIN
    INSERT INTO dirty_albums VALUES (old.album_key);
    INSERT INTO dirty_albums SELECT new.album_key WHERE new.album_key <> old.album_key;
    INSERT INTO dirty_artists SELECT old.group_artist_norm WHERE old.group_artist_norm <> '';
    INSERT INTO dirty_artists SELECT new.group_artist_norm
        WHERE new.group_artist_norm <> '' AND new.group_artist_norm <> old.group_artist_norm;
END;

