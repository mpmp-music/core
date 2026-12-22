use super::*;
use crate::{AlbumSort, ArtistView, Field, Filter, Page, Section, SortKey, TrackQuery};

fn assert_sections(sections: Vec<Section>, keys: impl IntoIterator<Item = Option<String>>) {
    let mut expected = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut previous = None;
    let mut missing = false;
    for (offset, key) in keys.into_iter().enumerate() {
        match key {
            Some(key) => {
                assert!(!missing, "{key} follows a missing key");
                if previous.as_ref() != Some(&key) {
                    assert!(seen.insert(key.clone()), "bucket {key} is split");
                    expected.push(Section {
                        key: key.clone(),
                        offset: offset as u64,
                    });
                    previous = Some(key);
                }
            }
            None => missing = true,
        }
    }
    assert_eq!(sections, expected);
}

#[test]
fn section_offsets_agree_with_every_alphabetic_list_order() {
    let f = fixture();
    let mut kana = meta("東京", "The Beatles", "東京");
    kana.title_sort = Some("とうきょう".into());
    kana.album_sort = Some("とうきょう".into());
    let mut same_album = meta("Untitled movement", "The Beatles", "東京");
    same_album.artist_sort = Some("C Friends".into());
    upsert(
        &f.lib,
        [
            ("digit.flac", meta("01 Song", "03 Artist", "02 Album")),
            ("symbol.flac", meta("…★★", "★★", "★★")),
            ("a.flac", meta("Alpha", "A Mei", "Alpha")),
            ("aa.flac", meta("Amazing", "An Wen", "Amazing")),
            ("z.flac", meta("中華", "中華", "中華")),
            ("kana.flac", kana),
            ("same.flac", same_album),
            ("missing.flac", meta("Missing tags", "", "")),
        ]
        .into_iter()
        .map(|(path, meta)| record(f.root, path, meta))
        .collect(),
    );
    let page = Page::new(0, 100);
    for sort in [
        AlbumSort::Title,
        AlbumSort::TitleDesc,
        AlbumSort::Artist,
        AlbumSort::ArtistDesc,
    ] {
        let sections = f.lib.album_sections(sort).unwrap();
        assert_eq!(
            sections.first().unwrap().key == "#",
            matches!(sort, AlbumSort::Title | AlbumSort::Artist)
        );
        assert_sections(
            sections,
            f.lib
                .albums(sort, page)
                .unwrap()
                .items
                .into_iter()
                .map(|album| album.index_key),
        );
    }
    for field in [Field::Title, Field::Artist] {
        for descending in [false, true] {
            for filter in [
                Filter::All,
                Filter::Not {
                    filter: Box::new(Filter::Missing {
                        field: Field::Artist,
                    }),
                },
            ] {
                let query = TrackQuery {
                    filter,
                    sort: vec![SortKey {
                        field: field.clone(),
                        descending,
                    }],
                };
                let sections = f.lib.track_sections(&query).unwrap();
                assert_eq!(sections.first().unwrap().key == "#", !descending);
                assert_eq!(sections.last().unwrap().key == "#", descending);
                let tracks = f.lib.tracks_query(&query, page, &[]).unwrap().0;
                assert_sections(sections, tracks.into_iter().map(|row| row.track.index_key));
            }
        }
    }
    for (view, artists) in [
        (ArtistView::AlbumGroup, f.lib.artists(page).unwrap()),
        (ArtistView::Person, f.lib.person_artists(page).unwrap().0),
    ] {
        assert_sections(
            f.lib.artist_sections(view).unwrap(),
            artists.items.into_iter().map(|a| a.index_key),
        );
    }
    for sort in [
        AlbumSort::Year,
        AlbumSort::YearDesc,
        AlbumSort::OldestAdded,
        AlbumSort::RecentlyAdded,
    ] {
        assert!(f.lib.album_sections(sort).unwrap().is_empty());
        assert!(
            f.lib
                .albums(sort, page)
                .unwrap()
                .items
                .iter()
                .all(|album| album.index_key.is_none())
        );
    }
}

#[test]
fn migration_backfills_stored_keys_and_rereads_unchanged_tags_once_without_changing_loudness() {
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, TextInformationFrame};
    use lofty::tag::TagExt;
    use rusqlite::{Connection, params};
    use std::{fs, path::Path, time::UNIX_EPOCH};
    let temp = mpmp_test_support::TempDir::new().unwrap();
    let file = temp.path().join("music/track.mp3");
    fs::create_dir(file.parent().unwrap()).unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.mp3");
    fs::copy(fixture, &file).unwrap();
    let mut tags = Id3v2Tag::new();
    for (key, value) in [("TIT2", "東京"), ("TSOT", "とうきょう"), ("TCOM", "作曲家")] {
        tags.insert(Frame::Text(TextInformationFrame::new(
            FrameId::Valid(key.into()),
            lofty::TextEncoding::UTF8,
            value,
        )));
    }
    tags.save_to_path(&file, WriteOptions::default()).unwrap();
    let meta = fs::metadata(&file).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let db = temp.path().join("library.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(&crate::db::schema::v1()).unwrap();
    conn.pragma_update(None, "application_id", crate::db::schema::APPLICATION_ID)
        .unwrap();
    conn.pragma_update(None, "user_version", 1).unwrap();
    conn.execute(
        "INSERT INTO roots(id,path,added_at) VALUES(1,?1,1)",
        [file.parent().unwrap().to_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,title,title_norm,rel_path_norm,album_key,added_at,updated_at,artists_parser_version,artists_source)
         VALUES(1,1,'track.mp3',?1,?2,'東京','東京','track.mp3',char(31),1,1,?3,'none')",
        params![meta.len() as i64, mtime, crate::person::PARSER_VERSION],
    ).unwrap();
    conn.execute(
        "INSERT INTO track_loudness VALUES(1,'old-version',-15.5,0.8,9,x'000102ff')",
        [],
    )
    .unwrap();
    drop(conn);
    let lib = crate::Library::open(&db).unwrap();
    let id = crate::TrackId(1);
    let track = lib.track(id).unwrap().unwrap();
    assert_eq!(track.index_key.as_deref(), Some("D"));
    assert_eq!(track.composer, None);
    let read = |lib: &crate::Library| {
        lib.inner()
            .pool
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT t.tags_pending, t.mtime_ms, l.integrated_lufs, \
                    hex(l.statistics), t.updated_at
            FROM tracks t JOIN track_loudness l ON l.track_id=t.id WHERE t.id=1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, bool>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, f64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    },
                )?)
            })
            .unwrap()
    };
    assert_eq!(read(&lib), (true, mtime, -15.5, "000102FF".into(), 1));
    let scan = || {
        let crate::ScanStart::Started(scan) = lib.scan(|_| {}).unwrap() else {
            panic!("scan already running")
        };
        scan.wait().unwrap()
    };
    scan();
    let track = lib.track(id).unwrap().unwrap();
    assert_eq!(track.index_key.as_deref(), Some("T"));
    assert_eq!(track.composer.as_deref(), Some("作曲家"));
    assert_eq!(read(&lib), (false, mtime, -15.5, "000102FF".into(), 1));
    // Replace the read hook after the first scan to prove the second scan skips the file.
    let opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = opens.clone();
    *lib.inner().hooks.scan_audio_opened.lock().unwrap() =
        Some(std::sync::Arc::new(move |_, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
    scan();
    assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn work_metadata_and_album_setting_recompute_on_scan_edits_and_undo() {
    let f = fixture();
    let mut first = meta("Suite: I. First", "Composer", "Album");
    first.track_no = Some(1);
    let mut second = meta("Suite: II. Second", "Composer", "Album");
    second.track_no = Some(2);
    first.genre = Some("Classical".into());
    let other = meta("Suite: III. Third", "Composer", "Another Album");
    upsert(
        &f.lib,
        vec![
            record(f.root, "one.flac", first.clone()),
            record(f.root, "two.flac", second.clone()),
            record(f.root, "other.flac", other),
        ],
    );
    let key = crate::AlbumKey::new("Composer", "Album");
    let album = || f.lib.album(&key).unwrap().unwrap();
    let initial = album();
    assert!(initial.summary.works);
    assert_eq!(initial.tracks[0].title.as_deref(), Some("Suite: I. First"));
    assert_eq!(initial.tracks[0].movement.as_deref(), Some("I. First"));
    assert_eq!(initial.tracks[1].work.as_deref(), Some("Suite"));
    assert!(
        !f.lib
            .album(&crate::AlbumKey::new("Composer", "Another Album"))
            .unwrap()
            .unwrap()
            .summary
            .works
    );

    let action = f
        .lib
        .set_album_work_grouping(&key, crate::WorkGrouping::Off, UI)
        .unwrap()
        .action
        .unwrap();
    let disabled = album();
    assert_eq!(disabled.summary.work_grouping, crate::WorkGrouping::Off);
    assert!(!disabled.summary.works);
    assert!(disabled.tracks.iter().all(|track| track.work.is_none()));
    f.lib.undo_action(action, UI).unwrap();
    assert!(album().summary.works);
    second.title = Some("Other piece".into());
    upsert(&f.lib, vec![record(f.root, "two.flac", second)]);
    assert!(!album().summary.works);
}

#[test]
fn pending_cue_tags_reuse_stored_cuts_and_read_each_source_once() {
    use lofty::{config::WriteOptions, tag::TagExt};
    use std::{
        fs,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    let f = fixture();
    let music = f._dir.path().join("music");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.flac");
    let external = music.join("external.flac");
    let embedded = music.join("embedded.flac");
    fs::copy(&source, &external).unwrap();
    fs::copy(source, &embedded).unwrap();
    let sheet = |name| {
        format!(
            "PERFORMER \"Composer\"\nTITLE \"{name}\"\nFILE \"{name}.flac\" WAVE\n\
         TRACK 01 AUDIO\n  TITLE \"Suite: I. First\"\n  INDEX 01 00:00:00\n\
         TRACK 02 AUDIO\n  TITLE \"Suite: II. Second\"\n  INDEX 01 00:00:30\n"
        )
    };
    let mut tag = lofty::ogg::tag::VorbisComments::new();
    tag.insert("CUESHEET".into(), sheet("embedded"));
    tag.insert("COMPOSER".into(), "Composer".into());
    tag.save_to_path(&embedded, WriteOptions::default())
        .unwrap();

    let scan = || {
        let crate::ScanStart::Started(scan) = f.lib.scan(|_| {}).unwrap() else {
            panic!("scan already running");
        };
        scan.wait().unwrap()
    };
    scan();
    fs::write(music.join("external.cue"), sheet("external")).unwrap();
    scan();
    let tracks = || {
        f.lib
            .tracks_query(&TrackQuery::default(), Page::new(0, 100), &[])
            .unwrap()
            .0
    };
    let before = tracks();
    assert_eq!(before.len(), 4);
    assert!(before.iter().all(|row| row.track.cue.is_some()));
    f.lib
        .inner()
        .writer
        .run(|conn| {
            conn.execute("UPDATE tracks SET tags_pending=1, composer=NULL", [])?;
            Ok(())
        })
        .unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let opens = reads.clone();
    *f.lib.inner().hooks.scan_audio_opened.lock().unwrap() = Some(Arc::new(move |_, _| {
        opens.fetch_add(1, Ordering::Relaxed);
    }));
    let report = scan();
    assert_eq!((report.added, report.updated, report.removed), (0, 0, 0));
    assert_eq!(before, tracks());
    assert_eq!(reads.swap(0, Ordering::Relaxed), 2);
    let pending = f
        .lib
        .inner()
        .pool
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM tracks WHERE tags_pending",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(pending, 0);
    scan();
    assert_eq!(reads.load(Ordering::Relaxed), 0);
}
