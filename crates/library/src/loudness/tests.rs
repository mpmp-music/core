use super::*;
use crate::db::writer::ScanBatch;
use crate::tests::{fixture, id_of, meta, record, upsert, write};

fn pair() -> (crate::tests::Fixture, TrackId, TrackId) {
    let f = fixture();
    let mut m = meta("One", "Artist", "Album");
    m.replay_gain.track_gain_db = Some(-2.0);
    m.replay_gain.track_peak = Some(0.8);
    m.replay_gain.album_gain_db = Some(-3.0);
    m.replay_gain.album_peak = Some(0.9);
    upsert(
        &f.lib,
        vec![
            record(f.root, "one.flac", m),
            record(f.root, "two.flac", meta("Two", "Artist", "Album")),
        ],
    );
    let one = id_of(&f.lib, "One");
    let two = id_of(&f.lib, "Two");
    (f, one, two)
}
fn update(lib: &Library, track: TrackId, lufs: Option<f64>) -> LoudnessUpdate {
    LoudnessUpdate {
        analysis_incomplete: false,
        statistics: None,
        track,
        version: lib.loudness_source(track).unwrap().unwrap().version,
        integrated_lufs: lufs,
        sample_peak: 0.5,
    }
}
fn album(lib: &Library, track: TrackId) -> AlbumLoudnessUpdate {
    let key = lib.track(track).unwrap().unwrap().album_key;
    AlbumLoudnessUpdate {
        members: lib.loudness_members(&key).unwrap(),
        album: key,
        integrated_lufs: -12.0,
        sample_peak: 0.6,
    }
}
#[test]
fn persists_overrides_tags_and_clear_restores_them_without_journal() {
    let (f, one, two) = pair();
    let before = f
        .lib
        .actions(
            None,
            crate::Page {
                offset: 0,
                limit: 100,
            },
        )
        .unwrap();
    let committed = f
        .lib
        .store_loudness(
            vec![update(&f.lib, one, Some(-10.0)), update(&f.lib, two, None)],
            vec![album(&f.lib, one)],
        )
        .unwrap();
    assert_eq!(committed.tracks, vec![one, two]);
    assert_eq!(committed.album_count, 1);
    let rg = f.lib.track(one).unwrap().unwrap().replay_gain;
    assert_eq!(rg.track_gain_db, Some(-8.0));
    assert_eq!(rg.album_gain_db, Some(-6.0));
    assert_eq!(rg.album_peak, Some(0.6));
    assert_eq!(
        f.lib
            .actions(
                None,
                crate::Page {
                    offset: 0,
                    limit: 100
                }
            )
            .unwrap(),
        before
    );
    let db = f._dir.path().join("db/library.sqlite");
    let reopened = Library::open(&db).unwrap();
    assert_eq!(
        reopened.loudness(one).unwrap(),
        f.lib.loudness(one).unwrap()
    );
    let affected = f.lib.clear_loudness(&[one]).unwrap();
    assert_eq!(affected, vec![one, two]);
    let rg = f.lib.track(one).unwrap().unwrap().replay_gain;
    assert_eq!(rg.track_gain_db, Some(-2.0));
    assert_eq!(rg.album_gain_db, Some(-3.0));
    assert!(f.lib.loudness(one).unwrap().is_none());
    assert!(f.lib.loudness(two).unwrap().unwrap().album_lufs.is_none());
}
#[test]
fn stale_versions_partial_albums_and_rescans_cannot_publish_old_values() {
    let (f, one, two) = pair();
    let a = album(&f.lib, one);
    let saved = f
        .lib
        .store_loudness(vec![update(&f.lib, one, Some(-10.0))], vec![a.clone()])
        .unwrap();
    assert_eq!(saved.album_count, 0);
    let old = update(&f.lib, one, Some(-11.0));
    let mut changed = record(f.root, "one.flac", meta("One", "Artist", "Album"));
    changed.mtime_ms = 2;
    upsert(&f.lib, vec![changed]);
    assert!(f.lib.loudness(one).unwrap().is_none());
    let saved = f
        .lib
        .store_loudness(vec![old, update(&f.lib, two, Some(-15.0))], vec![a])
        .unwrap();
    assert_eq!(saved.tracks, vec![two]);
    assert_eq!(saved.album_count, 0);
    let saved = f
        .lib
        .store_loudness(
            vec![
                update(&f.lib, one, Some(-11.0)),
                update(&f.lib, two, Some(-15.0)),
            ],
            vec![album(&f.lib, one)],
        )
        .unwrap();
    assert_eq!(saved.album_count, 1);
    write(
        &f.lib,
        f.root,
        ScanBatch {
            unavailable: vec![two],
            ..ScanBatch::default()
        },
    );
    assert!(f.lib.loudness(one).unwrap().unwrap().album_lufs.is_none());
    // Member changes invalidate albums but retain valid track measurements.
    assert!(f.lib.loudness(one).unwrap().is_some());
    assert!(
        f.lib
            .store_loudness(
                vec![update(&f.lib, one, Some(-11.0))],
                vec![album(&f.lib, one)]
            )
            .unwrap()
            .album_count
            == 1
    );
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "three.flac",
            meta("Three", "Artist", "Album"),
        )],
    );
    assert!(f.lib.loudness(one).unwrap().unwrap().album_lufs.is_none());
}
#[test]
fn finite_data_unknown_albums_and_metadata_only_changes() {
    let (f, one, _) = pair();
    for lufs in [f64::INFINITY, f64::NAN] {
        assert!(
            f.lib
                .store_loudness(vec![update(&f.lib, one, Some(lufs))], vec![])
                .is_err()
        );
    }
    f.lib
        .store_loudness(vec![update(&f.lib, one, Some(-11.0))], vec![])
        .unwrap();
    // Rescanning unchanged file versions preserves its derived measurement.
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "one.flac",
            meta("Renamed", "Artist", "Album"),
        )],
    );
    assert!(f.lib.loudness(one).unwrap().is_some());
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "unknown.flac",
            meta("Unknown", "Artist", ""),
        )],
    );
    let id = id_of(&f.lib, "Unknown");
    assert_eq!(
        f.lib
            .store_loudness(
                vec![update(&f.lib, id, Some(-12.0))],
                vec![album(&f.lib, id)]
            )
            .unwrap()
            .album_count,
        0
    );
}
#[test]
fn rereading_a_root_keeps_unchanged_measurements_and_silence_keeps_its_own_peak() {
    let (f, one, two) = pair();
    let both = |lib: &Library| {
        lib.store_loudness(
            vec![update(lib, one, Some(-10.0)), update(lib, two, Some(-12.0))],
            vec![album(lib, one)],
        )
        .unwrap()
    };
    assert_eq!(both(&f.lib).album_count, 1);
    let rows = |two_mtime: i64| {
        let mut changed = record(f.root, "two.flac", meta("Two", "Artist", "Album"));
        changed.mtime_ms = two_mtime;
        let mut tagged = meta("One", "Artist", "Album");
        tagged.replay_gain.track_gain_db = Some(-2.0);
        tagged.replay_gain.track_peak = Some(0.8);
        vec![record(f.root, "one.flac", tagged), changed]
    };
    // A new forced encoding marks every file to be read again (`mtime_ms = -1`); the
    // scan that finds the stamps measured keeps the measurements and the album's.
    f.lib.set_root_encoding(f.root, Some("gbk")).unwrap();
    assert!(f.lib.loudness(one).unwrap().unwrap().album_lufs.is_some());
    upsert(&f.lib, rows(1));
    assert!(f.lib.loudness(one).unwrap().unwrap().album_lufs.is_some());
    assert!(f.lib.loudness(two).unwrap().is_some());
    // One that changed meanwhile loses its measurement, and the album its aggregate.
    f.lib.set_root_encoding(f.root, None).unwrap();
    upsert(&f.lib, rows(5));
    assert!(f.lib.loudness(two).unwrap().is_none());
    let kept = f.lib.loudness(one).unwrap().unwrap();
    assert_eq!(kept.integrated_lufs, Some(-10.0));
    assert!(kept.album_lufs.is_none());
    // Silence measured: no track gain, and the measured peak with it, not the tags'
    // gain (-2 dB) paired with a measured peak.
    f.lib
        .store_loudness(vec![update(&f.lib, one, None)], vec![])
        .unwrap();
    let rg = f.lib.track(one).unwrap().unwrap().replay_gain;
    assert_eq!((rg.track_gain_db, rg.track_peak), (None, Some(0.5)));
    f.lib.clear_loudness(&[one]).unwrap();
    let rg = f.lib.track(one).unwrap().unwrap().replay_gain;
    assert_eq!((rg.track_gain_db, rg.track_peak), (Some(-2.0), Some(0.8)));
}
#[test]
fn automatic_pages_and_album_publication_are_not_limited_to_1000_tracks() {
    let f = fixture();
    let records = (0..1025)
        .map(|i| {
            record(
                f.root,
                &format!("{i}.flac"),
                meta(&format!("Track {i}"), "Artist", "Large album"),
            )
        })
        .collect();
    upsert(&f.lib, records);
    let mut after = 0;
    let mut count = 0;
    let mut album_key = None;
    loop {
        let page = f.lib.automatic_loudness_tracks(after, 128).unwrap();
        if page.is_empty() {
            break;
        }
        assert!(page.iter().all(|t| !t.measured && t.album_pending));
        let ids: Vec<_> = page.iter().map(|t| t.track).collect();
        assert!(ids.len() <= 128);
        after = ids.last().unwrap().0;
        let updates = ids
            .iter()
            .map(|&id| {
                let mut u = update(&f.lib, id, Some(-9.95));
                let mut stats = b"R128\x01".to_vec();
                stats.resize(8005, 0);
                stats[5 + 600 * 8..5 + 601 * 8].copy_from_slice(&1u64.to_le_bytes());
                u.statistics = Some(stats);
                u
            })
            .collect();
        count += f
            .lib
            .store_automatic_loudness(updates)
            .unwrap()
            .tracks
            .len();
        album_key = Some(f.lib.track(ids[0]).unwrap().unwrap().album_key);
    }
    assert_eq!(count, 1025);
    let key = album_key.unwrap();
    let members = f.lib.pending_album_loudness(&key).unwrap();
    assert_eq!(members.len(), 1025);
    let update = AlbumLoudnessUpdate {
        album: key.clone(),
        members: members.into_iter().map(|(id, v, _)| (id, v)).collect(),
        integrated_lufs: -9.95,
        sample_peak: 0.5,
    };
    assert!(f.lib.store_automatic_album_loudness(update).unwrap());
    assert!(f.lib.pending_album_loudness(&key).unwrap().is_empty());
    let id = f.lib.loudness_members(&key).unwrap()[0].0;
    assert_eq!(f.lib.loudness(id).unwrap().unwrap().album_lufs, Some(-9.95));
}

#[test]
fn checkpoint_version_root_and_completion_are_atomic() {
    let (f, one, _) = pair();
    let path = f._dir.path().join("db/library.sqlite");
    let conn = rusqlite::Connection::open(path).unwrap();
    let source = f.lib.loudness_source(one).unwrap().unwrap();
    let mut partial = LoudnessPartial {
        version: source.version.clone(),
        range_start: None,
        range_end: None,
        next_frame: 500,
        total_frames: Some(1000),
        state: vec![1, 2, 3],
    };
    assert!(f.lib.store_loudness_partial(one, partial.clone()).unwrap());
    assert_eq!(
        f.lib.loudness_partial(one).unwrap().unwrap().next_frame,
        500
    );
    partial.next_frame = 200;
    assert!(!f.lib.store_loudness_partial(one, partial.clone()).unwrap());
    f.lib
        .discard_loudness_partial(one, partial.clone())
        .unwrap();
    assert_eq!(
        f.lib.loudness_partial(one).unwrap().unwrap().next_frame,
        500
    );
    conn.execute("UPDATE tracks SET mtime_ms=-1 WHERE id=?1", [one.0])
        .unwrap();
    assert!(f.lib.loudness_partial(one).unwrap().is_none());
    conn.execute(
        "UPDATE tracks SET mtime_ms=?1 WHERE id=?2",
        params![source.audio.mtime_ms, one.0],
    )
    .unwrap();
    assert!(f.lib.loudness_partial(one).unwrap().is_some());
    conn.execute("UPDATE tracks SET size=size+1 WHERE id=?1", [one.0])
        .unwrap();
    assert!(f.lib.loudness_partial(one).unwrap().is_none());
    assert!(!f.lib.store_loudness_partial(one, partial.clone()).unwrap());
    partial.version = f.lib.loudness_source(one).unwrap().unwrap().version;
    assert!(f.lib.store_loudness_partial(one, partial.clone()).unwrap());
    f.lib
        .store_automatic_loudness(vec![LoudnessUpdate {
            analysis_incomplete: false,
            track: one,
            version: partial.version.clone(),
            integrated_lufs: None,
            sample_peak: 0.0,
            statistics: Some(vec![0; STATISTICS_BYTES as usize]),
        }])
        .unwrap();
    assert!(f.lib.loudness_partial(one).unwrap().is_none());
    assert!(!f.lib.store_loudness_partial(one, partial.clone()).unwrap());
    conn.execute("DELETE FROM track_loudness WHERE track_id=?1", [one.0])
        .unwrap();
    assert!(f.lib.store_loudness_partial(one, partial).unwrap());
    conn.execute("UPDATE roots SET removed=1", []).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM track_loudness_partial", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn candidates_are_bounded_versioned_and_exclude_tags_only_in_bulk_scopes() {
    let (f, tagged, plain) = pair();
    let source = f.lib.loudness_source(plain).unwrap().unwrap();
    let pending = |scope: LoudnessCandidates<'_>, limit, tags, deferred: &str| {
        f.lib
            .loudness_candidates(scope, limit, None, tags, deferred)
            .unwrap()
    };
    assert_eq!(
        pending(LoudnessCandidates::Album(&source.album), 1, true, "[]"),
        vec![plain]
    );
    assert_eq!(
        pending(LoudnessCandidates::Recent, 2, true, "[]"),
        vec![plain]
    );
    assert_eq!(pending(LoudnessCandidates::Recent, 2, false, "[]").len(), 2);
    let conn = rusqlite::Connection::open(f._dir.path().join("db/library.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO track_stats (track_id,play_count,last_played_at) VALUES(?1,2,10),(?2,5,20)",
        params![plain.0, tagged.0],
    )
    .unwrap();
    assert_eq!(
        pending(LoudnessCandidates::Frequent, 2, false, "[]"),
        vec![tagged, plain]
    );
    let deferred = serde_json::json!([[plain.0, source.version]]).to_string();
    assert!(pending(LoudnessCandidates::Frequent, 2, true, &deferred).is_empty());
    assert_eq!(
        pending(
            LoudnessCandidates::Frequent,
            2,
            true,
            r#"[[2,"old-version"]]"#
        ),
        vec![plain]
    );
    for (track, next_frame) in [(tagged, 100), (plain, 800)] {
        let version = f.lib.loudness_source(track).unwrap().unwrap().version;
        assert!(
            f.lib
                .store_loudness_partial(
                    track,
                    LoudnessPartial {
                        version,
                        range_start: None,
                        range_end: None,
                        next_frame,
                        total_frames: Some(1000),
                        state: vec![1],
                    }
                )
                .unwrap()
        );
    }
    assert_eq!(
        pending(LoudnessCandidates::Partial, 2, false, "[]"),
        vec![plain, tagged]
    );
    assert_eq!(
        pending(LoudnessCandidates::Queue(&[tagged, plain]), 1, true, "[]"),
        vec![plain]
    );

    let manual = LoudnessCandidates::Manual {
        include_import: true,
    };
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Import, vec![], true)
        .unwrap();
    assert_eq!(pending(manual, 2, false, "[]"), vec![plain]);
    f.lib.clear_loudness_lane().unwrap();
    f.lib
        .enqueue_loudness(LoudnessEnqueue::AllPending, vec![], true)
        .unwrap();
    assert_eq!(pending(manual, 2, false, "[]"), vec![plain]);
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Tracks(vec![tagged]), vec![], true)
        .unwrap();
    assert_eq!(pending(manual, 2, false, "[]"), vec![tagged, plain]);
    f.lib.clear_loudness_lane().unwrap();
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Album(source.album), vec![], true)
        .unwrap();
    assert_eq!(pending(manual, 2, false, "[]").len(), 2);
}

#[test]
fn gain_data_checks_thousands_of_tracks_and_respects_list_membership() {
    use crate::{ActionMeta, Field, Filter, GainData, PlaylistKind, SortKey, TrackQuery};
    use std::time::Instant;

    let f = fixture();
    let lib = &f.lib;
    let root = f.root;
    let ui = ActionMeta::new("ui");
    assert!(!lib.library_loudness_needed().unwrap());
    lib.inner().writer.run_data(move |conn| {
        // Most lists have complete tags, one track has only a track gain.
        conn.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
             INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at,rg_track_gain,rg_album_gain,year)
             SELECT i,?1,printf('%05d.flac',i),1024,17,'album',i,i,-2,CASE WHEN i!=5000 THEN -3 END,2024 FROM n",
            [root.0],
        )?;
        crate::db::schema::refresh_aggregates(conn)?;
        crate::db::schema::optimize(conn)?;
        Ok(())
    }).unwrap();
    let missing = TrackId(5000);
    let tagged = TrackId(1);
    let album = AlbumKey("album".into());
    let query = TrackQuery {
        sort: vec![SortKey {
            field: Field::AddedAt,
            descending: false,
        }],
        ..Default::default()
    };
    let manual = lib
        .create_playlist("manual", PlaylistKind::Manual, ui)
        .unwrap()
        .value;
    lib.add_to_playlist(manual, &[tagged, missing], None, None, ui)
        .unwrap();
    let smart = lib
        .create_playlist(
            "limited",
            PlaylistKind::Smart {
                query: query.clone(),
                max_tracks: Some(4999),
            },
            ui,
        )
        .unwrap()
        .value;
    let run = |label: &str, expected: bool, check: &dyn Fn() -> bool| {
        assert_eq!(check(), expected);
        let start = Instant::now();
        for _ in 0..50 {
            assert_eq!(check(), expected);
        }
        eprintln!(
            "{label}: {:?} per probe (5000 tracks, 50 warm calls)",
            start.elapsed() / 50
        );
    };
    run("whole library, missing", true, &|| {
        lib.library_loudness_needed().unwrap()
    });
    run("album, missing", true, &|| {
        lib.album_loudness_needed(&album).unwrap().unwrap()
    });
    run("smart query, missing", true, &|| {
        lib.query_loudness_needed(&query).unwrap()
    });
    run("limited smart playlist, complete", false, &|| {
        lib.playlist_loudness_needed(smart).unwrap()
    });
    assert!(lib.playlist_loudness_needed(manual).unwrap());
    assert!(lib.tracks_loudness_needed(&[tagged, missing]).unwrap());
    assert!(!lib.tracks_loudness_needed(&[tagged]).unwrap());
    assert!(lib.tracks_loudness_needed(&[TrackId(9999)]).unwrap());
    assert!(
        !lib.query_loudness_needed(&TrackQuery {
            filter: Filter::ArtistPerson {
                name: "absent".into()
            },
            ..Default::default()
        })
        .unwrap()
    );

    let states = || {
        lib.track_rows(&[tagged, missing], &[])
            .unwrap()
            .into_iter()
            .map(|row| row.gain_data)
            .collect::<Vec<_>>()
    };
    assert_eq!(states(), [GainData::Tags, GainData::None]);
    let mut silent = update(lib, missing, None);
    lib.store_loudness_partial(
        missing,
        LoudnessPartial {
            version: silent.version.clone(),
            range_start: None,
            range_end: None,
            next_frame: 42,
            total_frames: None,
            state: vec![1],
        },
    )
    .unwrap();
    assert_eq!(states(), [GainData::Tags, GainData::None]);
    let mut statistics = b"R128\x01".to_vec();
    statistics.resize(STATISTICS_BYTES as usize, 0);
    silent.statistics = Some(statistics.clone());
    let mut from_tags = update(lib, tagged, None);
    from_tags.statistics = Some(statistics);
    lib.store_automatic_loudness(vec![silent, from_tags])
        .unwrap();
    assert_eq!(states(), [GainData::Measured, GainData::Measured]);
    run("whole library, complete", false, &|| {
        lib.library_loudness_needed().unwrap()
    });
    run("album, complete", false, &|| {
        lib.album_loudness_needed(&album).unwrap().unwrap()
    });
    lib.inner()
        .pool
        .read(|conn| {
            let sql = crate::track_query::loudness_probe_sql("", "t.available=1");
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
                .query_map([], |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            eprintln!("complete library probe: {plan:?}");
            assert!(
                plan.iter()
                    .any(|step| step.contains("track_gain_data_missing")),
                "{plan:?}"
            );
            Ok(())
        })
        .unwrap();
    run("smart query, complete", false, &|| {
        lib.query_loudness_needed(&query).unwrap()
    });
    assert!(!lib.playlist_loudness_needed(manual).unwrap());

    lib.inner()
        .writer
        .run_data(|conn| {
            conn.execute("UPDATE tracks SET mtime_ms=18 WHERE id IN (1,5000)", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(states(), [GainData::Tags, GainData::None]);
    assert!(lib.library_loudness_needed().unwrap());
    lib.inner()
        .writer
        .run_data(|conn| {
            conn.execute("UPDATE tracks SET rg_album_gain=-3 WHERE id=5000", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(states(), [GainData::Tags, GainData::Tags]);
    assert!(!lib.library_loudness_needed().unwrap());
    lib.inner()
        .writer
        .run_data(|conn| {
            conn.execute(
                "UPDATE tracks SET rg_track_gain=NULL, available=0 WHERE id=5000",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(states(), [GainData::Tags, GainData::None]);
    assert!(!lib.library_loudness_needed().unwrap());
    assert!(lib.playlist_loudness_needed(manual).unwrap());
}

#[test]
fn failed_version_survives_restart_excludes_checkpoints_and_is_retried_only_on_request_or_change() {
    let (f, tagged, plain) = pair();
    let lib = &f.lib;
    let source = lib.loudness_source(plain).unwrap().unwrap();
    let version = source.version;
    lib.store_loudness_partial(
        plain,
        LoudnessPartial {
            version: version.clone(),
            range_start: None,
            range_end: None,
            next_frame: 500,
            total_frames: Some(1000),
            state: vec![1],
        },
    )
    .unwrap();
    lib.enqueue_loudness(LoudnessEnqueue::AllPending, vec![], true)
        .unwrap();
    assert!(
        lib.store_loudness_failure(plain, version.clone(), "decode_error".into())
            .unwrap()
    );
    // Simulate exit after the failure write, before the scheduler consumes it.
    let db = f._dir.path().join("db/library.sqlite");
    drop(f.lib);
    let lib = Library::open(&db).unwrap();
    assert_eq!(lib.reconcile_loudness_lane(None).unwrap(), Some(1));
    assert_eq!(lib.loudness_lane().unwrap().remaining, 0);
    let mut counts = lib.loudness_counts().unwrap();
    let failure = counts.failures.pop().unwrap();
    assert_eq!(failure.track, plain);
    assert_eq!(failure.code, "decode_error");
    assert!(failure.failed_at_ms.is_some());
    assert_eq!(
        counts,
        LoudnessCounts {
            tagged: 1,
            failed: 1,
            ..Default::default()
        }
    );
    assert!(lib.loudness(plain).unwrap().is_none());
    assert_eq!(
        lib.track_rows(&[plain], &[]).unwrap()[0].gain_data,
        crate::GainData::Failed
    );
    assert!(!lib.library_loudness_needed().unwrap());
    assert!(!lib.album_loudness_needed(&source.album).unwrap().unwrap());
    assert!(!lib.tracks_loudness_needed(&[plain, tagged]).unwrap());
    assert!(
        !lib.query_loudness_needed(&crate::TrackQuery::default())
            .unwrap()
    );
    assert!(!lib.search_loudness_needed("Two").unwrap());
    for scope in [
        LoudnessCandidates::Partial,
        LoudnessCandidates::Recent,
        LoudnessCandidates::Queue(&[plain]),
    ] {
        assert!(
            lib.loudness_candidates(scope, 2, None, true, "[]")
                .unwrap()
                .is_empty()
        );
    }
    for scope in [LoudnessEnqueue::Import, LoudnessEnqueue::AllPending] {
        assert!(!lib.enqueue_loudness(scope, vec![], true).unwrap());
    }
    let retry = lib
        .enqueue_loudness_with_consent(LoudnessEnqueue::Tracks(vec![plain]), vec![], true, None)
        .unwrap();
    assert!(retry.changed);
    assert_eq!(retry.retried, [plain]);
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.failed, counts.partial, counts.pending), (1, 0, 0));
    assert!(counts.failures[0].retrying);
    assert!(lib.loudness_partial(plain).unwrap().is_none());
    assert!(!lib.library_loudness_needed().unwrap());
    assert!(
        lib.store_loudness_failure(plain, version.clone(), "unsupported_format".into())
            .unwrap()
    );
    lib.clear_loudness_lane().unwrap();
    assert_eq!(lib.loudness_counts().unwrap().failed, 1);
    let mut changed = record(f.root, "two.flac", meta("Two", "Artist", "Album"));
    changed.mtime_ms += 1;
    upsert(&lib, vec![changed]);
    assert!(
        !lib.store_loudness_failure(plain, version, "decode_error".into())
            .unwrap()
    );
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.failed, counts.partial, counts.pending), (0, 0, 1));
    assert!(lib.library_loudness_needed().unwrap());
    assert!(
        lib.enqueue_loudness(LoudnessEnqueue::Import, vec![], true)
            .unwrap()
    );
}

#[test]
fn failed_tagged_track_does_not_hide_another_pending_track() {
    let (f, tagged, plain) = pair();
    let lib = &f.lib;
    let source = lib.loudness_source(tagged).unwrap().unwrap();
    let ui = crate::ActionMeta::new("ui");
    let list = lib
        .create_playlist("album", crate::PlaylistKind::Manual, ui)
        .unwrap()
        .value;
    lib.add_to_playlist(list, &[tagged, plain], None, None, ui)
        .unwrap();
    for (track, needed) in [(tagged, true), (plain, false)] {
        let version = lib.loudness_source(track).unwrap().unwrap().version;
        assert!(
            lib.store_loudness_failure(track, version, "decode_error".into())
                .unwrap()
        );
        assert_eq!(lib.library_loudness_needed().unwrap(), needed);
        assert_eq!(lib.playlist_loudness_needed(list).unwrap(), needed);
    }
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.failed, counts.tagged, counts.pending), (2, 0, 0));
    assert!(
        lib.enqueue_loudness(LoudnessEnqueue::Album(source.album), vec![], true)
            .unwrap()
    );
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.failed, counts.tagged, counts.pending), (2, 0, 0));
    assert!(counts.failures.iter().all(|f| f.retrying));
    assert_eq!(lib.loudness_lane().unwrap().remaining, 2);
}

#[test]
fn complete_measurement_wins_over_failure_in_either_order() {
    let (f, _, plain) = pair();
    let lib = &f.lib;
    let mut silent = update(lib, plain, None);
    let version = silent.version.clone();
    for code in [
        "open_failed",
        "io",
        "permission_denied",
        "file_missing",
        "file_changed",
    ] {
        assert!(
            !lib.store_loudness_failure(plain, version.clone(), code.into())
                .unwrap()
        );
    }
    let fail = || {
        lib.store_loudness_failure(plain, version.clone(), "unsupported_format".into())
            .unwrap()
    };
    assert!(fail());
    let mut stats = b"R128\x01".to_vec();
    stats.resize(STATISTICS_BYTES as usize, 0);
    silent.statistics = Some(stats);
    lib.store_automatic_loudness(vec![silent]).unwrap();
    assert!(!fail());
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.measured, counts.failed, counts.pending), (1, 0, 0));
    assert!(!lib.library_loudness_needed().unwrap());
}

#[test]
fn retry_failed_uses_all_current_versions_beyond_the_display_limit() {
    let f = fixture();
    let root = f.root;
    let lib = &f.lib;
    lib.inner()
        .writer
        .run_data(move |conn| {
            conn.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1003)
             INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
             SELECT i,?1,printf('%05d.flac',i),1024,17,'album',i,i FROM n",
                [root.0],
            )?;
            conn.execute(
                &format!(
                    "INSERT INTO track_loudness_failure(track_id,version,code,analyser_version)
            SELECT t.id,{VERSION},'decode_error',{ANALYSER_VERSION} FROM tracks t"
                ),
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let counts = lib.loudness_counts().unwrap();
    assert_eq!((counts.failed, counts.failures.len()), (1003, 1000));
    // Both changes happen after the display snapshot.
    lib.inner()
        .writer
        .run_data(|conn| {
            conn.execute("UPDATE tracks SET mtime_ms=18 WHERE id=1", [])?;
            conn.execute("UPDATE tracks SET available=0 WHERE id=2", [])?;
            Ok(())
        })
        .unwrap();
    let mut retried = lib
        .enqueue_loudness_with_consent(LoudnessEnqueue::RetryFailed, vec![], true, None)
        .unwrap()
        .retried;
    retried.sort();
    assert_eq!(retried, (3..=1003).map(TrackId).collect::<Vec<_>>());
    assert_eq!(lib.loudness_lane().unwrap().remaining, 1001);
    let status = lib.loudness_counts().unwrap();
    assert_eq!((status.failed, status.outside_queue), (1001, 1));
    assert!(
        !lib.enqueue_loudness(LoudnessEnqueue::RetryFailed, vec![], true)
            .unwrap()
    );
}

#[test]
fn outside_queue_matches_batch_policy_with_tagged_partial_retry_and_clear() {
    let (f, tagged, plain) = pair();
    let lib = &f.lib;
    let version = lib.loudness_source(tagged).unwrap().unwrap().version;
    let checkpoint = LoudnessPartial {
        version: version.clone(),
        range_start: None,
        range_end: None,
        next_frame: 42,
        total_frames: Some(100),
        state: vec![1],
    };
    lib.store_loudness_partial(tagged, checkpoint.clone())
        .unwrap();
    lib.store_loudness_failure(tagged, version, "decode_error".into())
        .unwrap();
    lib.enqueue_loudness(LoudnessEnqueue::RetryFailed, vec![], true)
        .unwrap();
    assert!(lib.loudness_partial(tagged).unwrap().is_none());
    // A fresh attempt can be interrupted again before Clear.
    lib.store_loudness_partial(tagged, checkpoint).unwrap();
    let status = lib.loudness_counts_for(true).unwrap();
    assert_eq!(
        (
            status.partial,
            status.pending,
            status.batch_pending,
            status.outside_queue
        ),
        (0, 1, 1, 1)
    );
    assert_eq!(status.failed, 1);
    assert_eq!(lib.loudness_lane().unwrap().remaining, 1);
    lib.clear_loudness_lane().unwrap();
    let status = lib.loudness_counts_for(true).unwrap();
    assert_eq!((status.batch_pending, status.outside_queue), (1, 1));
    assert_eq!(lib.loudness_counts_for(false).unwrap().outside_queue, 1);
    lib.enqueue_loudness(LoudnessEnqueue::AllPending, vec![], true)
        .unwrap();
    assert_eq!(lib.loudness_counts_for(true).unwrap().outside_queue, 0);
    assert_eq!(
        lib.loudness_candidates(
            LoudnessCandidates::Manual {
                include_import: true
            },
            2,
            None,
            false,
            "[]"
        )
        .unwrap(),
        [plain]
    );
}

#[test]
fn transient_budget_only_consumes_the_current_version_and_preserves_resume_data() {
    let (f, one, two) = pair();
    let lib = &f.lib;
    let enqueue = || {
        lib.enqueue_loudness(LoudnessEnqueue::Tracks(vec![one, two]), vec![], false)
            .unwrap()
    };
    assert!(enqueue());
    let version = update(lib, two, None).version;
    let partial = LoudnessPartial {
        version: version.clone(),
        range_start: None,
        range_end: None,
        next_frame: 10,
        total_frames: None,
        state: vec![1],
    };
    assert!(lib.store_loudness_partial(two, partial).unwrap());
    // Another writer wins after selection. Neither a stale attempt nor a
    // completed version can be charged to the transient counter.
    let mut measured = update(lib, one, None);
    let mut stats = b"R128\x01".to_vec();
    stats.resize(STATISTICS_BYTES as usize, 0);
    measured.statistics = Some(stats);
    let old = measured.version.clone();
    lib.store_automatic_loudness(vec![measured]).unwrap();
    let (lane, finished) = lib
        .settle_loudness_lane(None, vec![(one, old), (two, "stale".into())])
        .unwrap();
    assert_eq!(finished, None);
    assert_eq!((lane.remaining, lane.done, lane.deferred), (1, 1, 0));
    for expected in [2, 1] {
        let (lane, finished) = lib
            .settle_loudness_lane(None, vec![(two, version.clone())])
            .unwrap();
        assert_eq!(finished, Some(expected));
        assert_eq!((lane.remaining, lane.done, lane.deferred), (0, 0, 1));
        assert_eq!(lib.loudness_counts().unwrap().failed, 0);
        assert!(lib.loudness_partial(two).unwrap().is_some());
        assert!(enqueue());
        assert_eq!(lib.loudness_lane().unwrap().deferred, 0);
    }
    lib.settle_loudness_lane(None, vec![(two, version)])
        .unwrap();
    assert!(lib.clear_loudness_lane().unwrap());
    assert_eq!(lib.loudness_lane().unwrap().deferred, 0);
}

#[test]
fn reopen_restores_early_provider_failures_without_losing_verified_failures() {
    let (f, tagged, plain) = pair();
    let db = f._dir.path().join("db/library.sqlite");
    let version = update(&f.lib, plain, None).version;
    assert!(
        f.lib
            .store_loudness_failure(
                tagged,
                update(&f.lib, tagged, None).version,
                "corrupt_data".into()
            )
            .unwrap()
    );
    drop(f.lib);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO track_loudness_failure(track_id,version,code) VALUES(?1,?2,'rescan_needed')",
        params![plain.0, version],
    )
    .unwrap();
    drop(conn);
    let lib = Library::open(&db).unwrap();
    let (counts, lane) = lib.loudness_status_for(true).unwrap();
    assert_eq!(counts.failures.len(), 1);
    assert_eq!(counts.failures[0].track, tagged);
    assert_eq!(counts.failures[0].code, "corrupt_data");
    assert_eq!(
        (counts.pending, counts.outside_queue, lane.remaining),
        (1, 1, 0)
    );
    assert!(lib.library_loudness_needed().unwrap());
}

#[test]
fn retry_budget_and_automatic_scan_reservations_survive_reopen() {
    let (f, one, two) = pair();
    let version = f.lib.loudness_source(one).unwrap().unwrap().version;
    let second = f.lib.loudness_source(two).unwrap().unwrap().version;
    let budget = LoudnessRetry {
        attempts: 4,
        retry_at_ms: 10_000,
        rescan: true,
        awaiting_metadata: false,
    };
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Tracks(vec![one]), vec![], false)
        .unwrap();
    f.lib
        .save_loudness_retries(vec![(one, version.clone(), budget)])
        .unwrap();
    assert!(
        f.lib
            .reserve_loudness_rescan(one, version.clone(), 100, 0, 1)
            .unwrap()
    );
    f.lib.close().unwrap();
    drop(f.lib);
    let lib = Library::open(&f._dir.path().join("db/library.sqlite")).unwrap();
    assert_eq!(lib.loudness_queue_entries().unwrap()[0].retry, Some(budget));
    assert!(
        !lib.reserve_loudness_rescan(two, second.clone(), 150, 50, 1)
            .unwrap()
    );
    assert!(
        !lib.reserve_loudness_rescan(one, version.clone(), 200, 100, 1)
            .unwrap()
    );
    assert!(
        lib.reserve_loudness_rescan(two, second, 200, 100, 1)
            .unwrap()
    );
    lib.clear_loudness_lane().unwrap();
    lib.enqueue_loudness(LoudnessEnqueue::Tracks(vec![one]), vec![], false)
        .unwrap();
    lib.save_loudness_retries(vec![(one, "stale".into(), budget)])
        .unwrap();
    assert_eq!(lib.loudness_queue_entries().unwrap()[0].retry, None);
    assert_eq!(lib.loudness_counts().unwrap().failed, 0);
}

#[test]
fn released_root_rejects_late_budget_writes_and_expiry_until_resume() {
    let (f, id, _) = pair();
    let version = update(&f.lib, id, None).version;
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Tracks(vec![id]), vec![], false)
        .unwrap();
    let retry = LoudnessRetry {
        attempts: 4,
        retry_at_ms: 12345,
        rescan: false,
        awaiting_metadata: false,
    };
    f.lib
        .save_loudness_retries(vec![(id, version.clone(), retry)])
        .unwrap();
    // The writer receives both requests after the release barrier.
    f.lib.release_root(f.root).unwrap();
    let last = LoudnessRetry {
        attempts: 5,
        ..retry
    };
    assert_eq!(
        f.lib
            .save_loudness_retries(vec![(id, version.clone(), last)])
            .unwrap(),
        [id]
    );
    let (lane, completed) = f
        .lib
        .settle_loudness_lane(Some(id), vec![(id, version.clone())])
        .unwrap();
    assert_eq!((lane.remaining, lane.deferred, completed), (1, 0, None));
    f.lib.resume_root(f.root).unwrap();
    assert_eq!(
        f.lib.loudness_queue_entries().unwrap()[0].retry,
        Some(retry)
    );
    assert!(
        f.lib
            .save_loudness_retries(vec![(id, version.clone(), last)])
            .unwrap()
            .is_empty()
    );
    let (lane, completed) = f
        .lib
        .settle_loudness_lane(Some(id), vec![(id, version)])
        .unwrap();
    assert_eq!((lane.remaining, lane.deferred, completed), (0, 1, Some(1)));
}

#[test]
fn grant_loss_preserves_every_version_of_the_queued_retry_budget() {
    let (f, one, two) = pair();
    let db = f._dir.path().join("db/library.sqlite");
    let conn = Connection::open(&db).unwrap();
    let budget = LoudnessRetry {
        attempts: 4,
        retry_at_ms: 12345,
        rescan: true,
        awaiting_metadata: false,
    };
    f.lib
        .enqueue_loudness(LoudnessEnqueue::Tracks(vec![two, one]), vec![], false)
        .unwrap();
    let version = update(&f.lib, one, None).version;
    f.lib
        .save_loudness_retries(vec![(one, version.clone(), budget)])
        .unwrap();
    conn.execute(
        "INSERT INTO loudness_queue_retry VALUES(?1,'earlier',2,9876,0,1)",
        [one.0],
    )
    .unwrap();
    f.lib.release_root(f.root).unwrap();
    assert_eq!(f.lib.mark_root_unavailable(f.root).unwrap(), 2);
    assert_eq!(f.lib.mark_root_unavailable(f.root).unwrap(), 0);
    let entries = f.lib.loudness_queue_entries().unwrap();
    assert_eq!(
        entries.iter().map(|e| e.track).collect::<Vec<_>>(),
        [two, one]
    );
    assert!(entries.iter().all(|e| e.released && !e.ready));
    assert_eq!(entries[0].retry, None);
    assert_eq!(entries[1].version, version);
    assert_eq!(entries[1].retry, Some(budget));
    let earlier = conn
        .query_row(
            "SELECT attempts,retry_at_ms,rescan,awaiting_metadata
        FROM loudness_queue_retry WHERE track_id=?1 AND version='earlier'",
            [one.0],
            |r| {
                Ok((
                    r.get::<_, u32>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(earlier, (2, 9876, false, true));
    assert_eq!(f.lib.loudness_lane().unwrap().deferred, 0);
    f.lib.clear_loudness_lane().unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM loudness_queue_retry", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn failure_details_are_single_line_bounded_utf8_without_paths_or_uris() {
    let (f, _, plain) = pair();
    let lib = &f.lib;
    let version = lib.loudness_source(plain).unwrap().unwrap().version;
    let store = |detail: &str| {
        assert!(
            lib.store_loudness_failure_with_detail(
                plain,
                version.clone(),
                "decode_error".into(),
                detail.to_owned(),
            )
            .unwrap()
        );
        lib.loudness_counts()
            .unwrap()
            .failures
            .remove(0)
            .detail
            .unwrap()
    };
    for detail in [
        "reading /private/music album/song.mp3",
        r"reading C:\Users\Private Folder\demo.flac",
        "decode error: content://media/external/secret",
        "file:private",
        "bad track.wav",
    ] {
        assert_eq!(store(detail), "decode_error");
    }
    assert_eq!(
        store("decode error: \n bad\t\0frame"),
        "decode error: bad frame"
    );
    assert_eq!(store(&"音".repeat(90)), "音".repeat(66));
}
