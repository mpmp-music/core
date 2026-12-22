use super::*;
use crate::ArtistView::{AlbumGroup, Person};
use crate::tests::{UI, fixture, id_of, meta, record, upsert};

#[test]
fn participation_and_album_wide_art_are_independent() {
    let f = fixture();
    let mut rows = Vec::new();
    for i in 0..12 {
        let title = format!("Guest{i}");
        let mut m = meta(&title, "Other", "Compilation");
        m.compilation = true;
        m.year = Some(2026);
        if i == 0 {
            m.tags = ["周　Ａ", "周 A", "Other"]
                .map(|s| ("ARTISTS".into(), s.into()))
                .to_vec();
        }
        m.has_embedded_art = i == 6;
        let mut row = record(f.root, &title, m);
        row.has_folder_art = i == 1 || i == 3;
        rows.push(row);
    }
    for title in ["First", "Second"] {
        let mut m = meta(title, "周 A", "Solo");
        m.has_embedded_art = title == "First";
        rows.push(record(f.root, title, m));
    }
    upsert(&f.lib, rows);
    let id = |title| id_of(&f.lib, title);
    let solo = AlbumKey::new("周 A", "Solo");
    let hits = AlbumKey::new(crate::VARIOUS_ARTISTS, "Compilation");
    let mut failed = vec![];
    for (album, title) in [
        (&solo, "First"),
        (&hits, "Guest6"),
        (&hits, "Guest1"),
        (&hits, "Guest3"),
    ] {
        let chosen = f.lib.artist_cover(Person, " 周　ａ ", &failed).unwrap();
        assert_eq!(chosen, Some((album.clone(), id(title))));
        failed.push(id(title));
    }
    assert_eq!(f.lib.artist_cover(Person, "周 A", &failed).unwrap(), None);
    assert_eq!(
        f.lib
            .artist_cover(AlbumGroup, "周 Ａ", &failed[..1])
            .unwrap(),
        None
    );
    assert_eq!(
        f.lib
            .artist_cover(AlbumGroup, "VARIOUS ARTISTS", &[])
            .unwrap(),
        Some((hits, id("Guest6")))
    );
}

#[test]
fn ties_use_year_normalized_title_then_binary_album_key() {
    let f = fixture();
    let ordered = [
        ("Z", "Recent", Some(2024)),
        ("A", "Écho", Some(2023)),
        ("B", "echo", Some(2023)),
        ("A", "Foxtrot", Some(2023)),
        ("A", "", Some(2023)),
        ("A", "Alpha", None),
    ];
    let rows = ordered
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &(group, album, year))| {
            let title = format!("Song{i}");
            let mut m = meta(&title, "Artist", album);
            m.album_artist = Some(group.into());
            m.year = year;
            m.has_embedded_art = true;
            record(f.root, &title, m)
        })
        .collect();
    upsert(&f.lib, rows);
    let mut failed = vec![];
    for (group, album, _) in ordered {
        let (key, track) = f
            .lib
            .artist_cover(Person, "Artist", &failed)
            .unwrap()
            .unwrap();
        assert_eq!(key, AlbumKey::new(group, album));
        failed.push(track);
    }
}

#[test]
fn unavailable_hidden_and_blocked_tracks_neither_count_nor_supply_art() {
    let f = fixture();
    let other = f._dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let root = f.lib.add_root(&other, UI).unwrap().value;
    let song = |root, title, album| {
        let mut m = meta(title, "Artist", album);
        m.has_embedded_art = title != "Plain";
        record(root, title, m)
    };
    upsert(&f.lib, vec![song(f.root, "Plain", "A")]);
    assert_eq!(f.lib.artist_cover(Person, "Artist", &[]).unwrap(), None);
    upsert(
        &f.lib,
        vec![
            song(f.root, "Hidden", "A"),
            song(f.root, "Missing", "A"),
            song(f.root, "Live", "B"),
            song(f.root, "Second", "B"),
        ],
    );
    upsert(
        &f.lib,
        vec![song(root, "Away", "A"), song(root, "More", "A")],
    );
    let db = Connection::open(f._dir.path().join("db/library.sqlite")).unwrap();
    db.execute_batch(
        "UPDATE tracks SET hidden=1 WHERE title='Hidden';
                      UPDATE tracks SET available=0 WHERE title='Missing';",
    )
    .unwrap();
    let check = |title| {
        for view in [Person, AlbumGroup] {
            let choice = f.lib.artist_cover(view, "Artist", &[]).unwrap().unwrap();
            assert_eq!(choice.1, id_of(&f.lib, title));
        }
    };
    check("Away");
    f.lib.release_root(root).unwrap();
    check("Live");
    let failed = [id_of(&f.lib, "Live"), id_of(&f.lib, "Second")];
    assert_eq!(
        f.lib.artist_cover(AlbumGroup, "Artist", &failed).unwrap(),
        None
    );
    f.lib.resume_root(root).unwrap();
    check("Away");
    db.execute("UPDATE roots SET removed=1 WHERE id=?1", [root.0])
        .unwrap();
    check("Live");
}

#[test]
fn plans_seek_into_twenty_thousand_tracks() {
    let f = fixture();
    let db = Connection::open(f._dir.path().join("db/library.sqlite")).unwrap();
    db.execute_batch(
        "BEGIN;
         WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<19999)
         INSERT INTO tracks(root_id,rel_path,size,mtime_ms,album_key,group_artist_norm,has_folder_art,added_at,updated_at)
         SELECT 1,i,0,0,'artist'||(i/100)||char(31)||(i/10),'artist'||(i/100),1,0,0 FROM n;
         INSERT INTO albums(album_key,title,track_count,disc_count,duration_ms,art_track,added_at,title_norm,artist_norm)
         SELECT album_key,'',count(*),1,0,min(id),0,'',group_artist_norm FROM tracks GROUP BY album_key;
         INSERT INTO person_artists SELECT DISTINCT group_artist_norm,group_artist_norm FROM tracks;
         INSERT INTO track_artists(track_id,artist_key,ordinal,name) SELECT id,group_artist_norm,0,group_artist_norm FROM tracks;
         COMMIT;"
    ).unwrap();
    for analyzed in [false, true] {
        if analyzed {
            db.execute_batch("ANALYZE").unwrap();
        }
        for view in [Person, AlbumGroup] {
            let sql = artist_cover_sql(view);
            let args = rusqlite::params!["artist100", "[]", "[]", Option::<String>::None, "[]"];
            let plan = db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(args, |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            eprintln!("{view:?} analyzed={analyzed}: {plan:#?}");
            for step in plan {
                if step.starts_with("SCAN ") {
                    assert!(
                        step.starts_with("SCAN credits") || step.contains("json_each"),
                        "{step}"
                    );
                }
            }
            assert!(db.query_row(&sql, args, |r| r.get::<_, i64>(1)).unwrap() > 0);
        }
    }
}
