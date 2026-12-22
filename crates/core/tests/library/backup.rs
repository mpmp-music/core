use super::*;
use mpmp_library::{ArtistView, Library};
use rusqlite::Connection;
use serde_json::{Value as Json, json};
use std::fs;

fn ok(core: &CoreHandle, cmd: Command) -> Receipt {
    match execute(core, cmd, Origin::Ui) {
        CommandResult::Ok(r) => r,
        other => panic!("{other:?}"),
    }
}
fn preview(core: &CoreHandle, path: &str) -> BackupReport {
    *ok(core, Command::InspectBackup { path: path.into() })
        .backup
        .unwrap()
}
fn restore(path: &str, token: String) -> Command {
    Command::RestoreBackup {
        path: path.into(),
        expected: token,
        host: json!({"appearance":{"mode":"LIGHT"}}),
    }
}
fn run_restore(core: &CoreHandle, path: &str) -> BackupReport {
    let report = *ok(core, restore(path, preview(core, path).token.unwrap()))
        .backup
        .unwrap();
    ok(
        core,
        Command::AcknowledgeRestore {
            safety_id: report.safety_id.clone().unwrap(),
        },
    );
    report
}
fn export(core: &CoreHandle, path: &str) -> BackupReport {
    *ok(
        core,
        Command::ExportBackup {
            path: path.into(),
            host: json!({"appearance":{"mode":"DARK"}}),
        },
    )
    .backup
    .unwrap()
}
fn read(path: &str) -> Json {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn write(path: &str, value: &Json) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap()
}

fn populate(c: &Connection) {
    c.execute_batch("INSERT INTO track_user(track_id,rating,loved) SELECT id,track_no,1 FROM tracks;
        INSERT INTO playlists(name,name_norm,kind,created_at,updated_at) VALUES('Mix','mix','manual',1,2);
        INSERT INTO playlist_items(playlist_id,position,track_id) SELECT 1,3-track_no,id FROM tracks;
        INSERT INTO play_events(track_id,started_at,played_ms,ended_reason,origin) SELECT id,42,1234,'completed','ui' FROM tracks;
        INSERT INTO track_stats SELECT id,1,0,42,42 FROM tracks;
        INSERT INTO lyrics_offsets SELECT id,300 FROM tracks;
        INSERT INTO metadata_choice(kind,subject,mode,revision) SELECT 'lyrics',CAST(id AS TEXT),'never',1 FROM tracks;
        INSERT INTO album_settings(album_key,work_grouping) SELECT DISTINCT album_key,'off' FROM tracks;
        INSERT INTO track_loudness(track_id,version,integrated_lufs,sample_peak,measured_at,statistics)
        SELECT id,json_array(size,mtime_ms,cue_sheet,cue_number,cue_start,cue_end,cue_size,cue_mtime_ms,rel_path,root_id,sample_rate,channels),
        -17.5,0.8,100,CAST(X'5231323801'||zeroblob(4200)||X'0100000000000000'||zeroblob(3792) \
        AS BLOB) FROM tracks;").unwrap();
}

#[test]
fn round_trip_safety_copy_key_and_online_consent() {
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let music = dir.path().join("music");
    make_album(&music);
    let db = dir.path().join("library.db");
    let lib = Arc::new(Library::open(&db).unwrap());
    lib.add_root(&music, mpmp_library::ActionMeta::new("ui"))
        .unwrap();
    let mpmp_library::ScanStart::Started(scan) = lib.scan(|_| {}).unwrap() else {
        panic!()
    };
    scan.wait().unwrap();
    let c = Connection::open(db).unwrap();
    populate(&c);
    let img = Library::prepare_custom_artist_image(include_bytes!(
        "../../../../test-data/metadata/artist-square.png"
    ))
    .unwrap();
    lib.set_custom_artist_image(ArtistView::Person, "Test Artist", 0, img)
        .unwrap();
    let track: i64 = c
        .query_row("SELECT id FROM tracks WHERE track_no=2", [], |r| r.get(0))
        .unwrap();
    let state = dir.path().join("state.json");
    write(
        state.to_str().unwrap(),
        &json!({"version":1,"queue":{"entries":[{"id":7,"track":track}],"current_index":0,
            "position_ms":123,"shuffle":true,"repeat":"all"}}),
    );
    let core = CoreHandle::start(
        Box::new(support::null_output()),
        Arc::new(FileResolver),
        lib.clone(),
        CoreConfig {
            state_file: Some(state),
            automatic_loudness_scan: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    ok(
        &core,
        Command::SetTheaudiodbKey {
            key: MetadataApiKey("DontExportThisKey".into()),
        },
    );
    ok(
        &core,
        Command::SetMetadataNetwork {
            enabled: true,
            allow_metered: true,
        },
    );
    ok(
        &core,
        Command::SetMetadataProvider {
            provider: "lrclib".into(),
            enabled: true,
        },
    );
    ok(
        &core,
        Command::SetLyricsOffset {
            track: None,
            delay_ms: Some(-500),
        },
    );
    ok(&core, Command::SetVolume { volume: 0.35 });
    ok(
        &core,
        Command::SetReplayGain {
            mode: Some(ReplayGainMode::Album),
            preamp_db: Some(-1.5),
            fallback_preamp_db: Some(-2.0),
            prevent_clipping: Some(false),
        },
    );
    ok(
        &core,
        Command::CreatePlaylist {
            name: "Smart".into(),
            kind: PlaylistKind::Smart {
                query: TrackQuery::default(),
                max_tracks: Some(15),
            },
        },
    );
    let report = export(&core, &path);
    for (name, n) in [
        ("plays", 3),
        ("loved", 3),
        ("ratings", 3),
        ("playlists", 2),
        ("smart", 1),
        ("pictures", 1),
        ("choices", 4),
        ("offsets", 3),
        ("albums", 1),
        ("loudness", 3),
        ("queue", 1),
    ] {
        assert_eq!(report.counts[name], n, "{name}");
    }
    let secret = b"DontExportThisKey";
    assert!(
        !fs::read(&path)
            .unwrap()
            .windows(secret.len())
            .any(|b| b == secret)
    );
    let bytes = fs::read_to_string(&path).unwrap();
    for secret in [
        "DontExportThisKey",
        "credential",
        "network_enabled",
        "output",
        "check_state",
    ] {
        assert!(!bytes.contains(secret), "{secret}")
    }
    ok(
        &core,
        Command::SetTheaudiodbKey {
            key: MetadataApiKey("KeepThisOne".into()),
        },
    );
    let credential = dir.path().join("metadata-credential.json");
    let before = fs::read(&credential).unwrap();
    ok(&core, Command::SetVolume { volume: 0.7 });
    c.execute_batch(
        "DELETE FROM track_user; DELETE FROM play_events; DELETE FROM track_stats;
        DELETE FROM metadata_choice; DELETE FROM lyrics_offsets; DELETE FROM album_settings;
        DELETE FROM track_loudness; DELETE FROM playlist_items; DELETE FROM playlists;",
    )
    .unwrap();
    // A deferred foreign key fails only at COMMIT, after the private JSON
    // files have been staged. Recovery must discard them and preserve SQL.
    let settings = dir.path().join("metadata-settings.json");
    let online = fs::read(&settings).unwrap();
    c.execute_batch(
        "CREATE TABLE fail_commit (id INTEGER REFERENCES tracks(id) DEFERRABLE \
        INITIALLY DEFERRED);
        CREATE TRIGGER reject_restore AFTER INSERT ON track_user BEGIN INSERT INTO fail_commit \
        VALUES(-1); END;",
    )
    .unwrap();
    error(execute(
        &core,
        restore(&path, preview(&core, &path).token.unwrap()),
        Origin::Ui,
    ));
    assert_eq!(fs::read(&settings).unwrap(), online);
    assert_eq!(
        c.query_row("SELECT count(*) FROM track_user", [], |r| r
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    assert_eq!(lib.backup_directory().read_dir().unwrap().count(), 0);
    c.execute_batch("DROP TRIGGER reject_restore; DROP TABLE fail_commit;")
        .unwrap();
    let report = run_restore(&core, &path);
    assert_eq!(report.host.unwrap()["appearance"]["mode"], "DARK");
    assert_eq!(report.matched, 3);
    assert_eq!(report.matched_loudness, 3);
    assert_eq!(fs::read(&credential).unwrap(), before);
    let prefs = read(dir.path().join("metadata-settings.json").to_str().unwrap());
    for key in ["network_enabled", "allow_metered", "lrclib", "theaudiodb"] {
        assert_eq!(prefs[key], false)
    }
    assert_eq!(prefs["lyrics_delay_ms"], -500);
    let QueryResult::Snapshot { snapshot } = core.query(Query::Snapshot) else {
        panic!()
    };
    assert_eq!(snapshot.state, PlayState::Paused);
    assert_eq!(snapshot.audio.volume, 0.35);
    assert!(snapshot.shuffle);
    assert_eq!(snapshot.repeat, RepeatMode::All);
    assert_eq!(snapshot.position.unwrap().position_ms, 123);
    assert_eq!(
        c.query_row("SELECT count(*) FROM album_loudness", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    let other = dir.path().join("again.mpmpbackup").display().to_string();
    export(&core, &other);
    let mut first = read(&path);
    let mut second = read(&other);
    assert_eq!(first["playback"], second["playback"]);
    for doc in [&mut first, &mut second] {
        for playlist in doc["core"]["playlists"].as_array_mut().unwrap() {
            playlist.as_object_mut().unwrap().remove("id");
        }
    }
    assert_eq!(first["core"], second["core"]);
    let undo = run_restore(&core, &format!("safety:{}", report.safety_id.unwrap()));
    assert_eq!(undo.host.unwrap()["appearance"]["mode"], "LIGHT");
    assert_eq!(
        c.query_row("SELECT count(*) FROM track_user", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    // The redo safety copy keeps files even after the live custom store was pruned.
    let id = undo.safety_id.unwrap();
    let folder = lib.backup_directory().join(&id);
    let safety = read(folder.join("backup.mpmpbackup").to_str().unwrap());
    let pic = &safety["core"]["pictures"][0];
    assert_eq!(pic["variants"], json!(["", "", "", ""]));
    assert!(
        folder
            .join(format!("{}.json", pic["id"].as_str().unwrap()))
            .is_file()
    );
    run_restore(&core, &format!("safety:{id}"));
    assert_eq!(export(&core, &other).counts["pictures"], 1);
    for _ in 0..2 {
        run_restore(&core, &path);
    }
    assert_eq!(fs::read_dir(lib.backup_directory()).unwrap().count(), 3);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn renamed_folder_fallback_ambiguity_missing_and_loudness() {
    let (dir, core, _, _, ids) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut foreign = read(&path);
    foreign["core"]["library_id"] = json!("another_device");
    write(&path, &foreign);
    let mut doc = read(&path);
    for t in doc["core"]["tracks"].as_array_mut().unwrap() {
        t["folder"] = json!("Previous device");
        if t["track"] == 2 {
            t["relative_path"] = json!("old/2.flac");
            t["duration_ms"] = json!(t["duration_ms"].as_u64().unwrap() + 2000);
        }
        if t["track"] == 3 {
            t["relative_path"] = json!("old/3.flac");
            t["title"] = json!("Missing");
        }
    }
    write(&path, &doc);
    let p = preview(&core, &path);
    assert_eq!(
        (p.matched, p.unmatched, p.skipped_plays, p.matched_loudness),
        (2, 1, 1, 1)
    );
    let result = run_restore(&core, &path);
    assert_eq!(result.missing[0].relative_path, "old/3.flac");
    assert_eq!(ratings(&core, &ids), [Some(1), Some(2), None]);
    assert_eq!(
        db.query_row(
            "SELECT group_concat(track_no) FROM (SELECT track_no FROM \
            playlist_items JOIN tracks ON tracks.id=track_id ORDER BY \
            position)",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "2,1"
    );
    db.execute_batch(
        "UPDATE tracks SET title='Second',duration_ms=(SELECT duration_ms FROM \
        tracks WHERE track_no=2) WHERE track_no=3",
    )
    .unwrap();
    let result = run_restore(&core, &path);
    assert_eq!(result.unmatched, 2);
    assert_eq!(ratings(&core, &ids), [Some(1), None, None]);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn stale_preview_and_mid_transaction_abort_do_not_replace_data() {
    let (dir, core, _, _, ids) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let token = preview(&core, &path).token.unwrap();
    let mut doc = read(&path);
    doc["future"] = json!(true);
    write(&path, &doc);
    assert_eq!(
        error(execute(&core, restore(&path, token), Origin::Ui)).message,
        "backup_changed"
    );
    db.execute_batch(
        "UPDATE track_user SET rating=4; CREATE TRIGGER abort_restore BEFORE \
        INSERT ON play_events BEGIN SELECT RAISE(ABORT,'test failure'); END;",
    )
    .unwrap();
    let token = preview(&core, &path).token.unwrap();
    error(execute(&core, restore(&path, token), Origin::Ui));
    assert_eq!(ratings(&core, &ids), [Some(4); 3]);
    for table in [
        "playlist_items",
        "play_events",
        "track_stats",
        "lyrics_offsets",
        "track_loudness",
    ] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            3
        );
    }
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn ui_only_and_untrusted_files() {
    let (dir, core, _, _, _) = scanned();
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    let inspect = Command::InspectBackup { path: path.clone() };
    for cmd in [
        inspect.clone(),
        restore(&path, "bad".into()),
        Command::AcknowledgeRestore {
            safety_id: "bad".into(),
        },
        Command::ExportBackup {
            path: path.clone(),
            host: json!({}),
        },
    ] {
        for origin in [
            Origin::agent("android:test"),
            Origin::Remote {
                device: "tablet".into(),
            },
            Origin::System,
            Origin::MediaControls,
        ] {
            assert_eq!(
                error(execute(&core, cmd.clone(), origin)).code,
                ErrorCode::OriginNotAllowed
            );
        }
    }
    export(&core, &path);
    let mut doc = read(&path);
    doc["playback"]["volume"] = json!(4);
    for (bad, reason) in [
        (doc, "invalid_backup"),
        (json!({"format":"other","version":1}), "invalid_backup"),
        (json!({"format":"mpmp-backup","version":2}), "newer_backup"),
    ] {
        write(&path, &bad);
        assert_eq!(
            error(execute(&core, inspect.clone(), Origin::Ui)).message,
            reason
        );
    }
    fs::File::create(&path)
        .unwrap()
        .set_len((128 << 20) + 1)
        .unwrap();
    assert_eq!(
        error(execute(&core, inspect.clone(), Origin::Ui)).message,
        "backup_too_large"
    );
    fs::File::create(path).unwrap().set_len(193 << 20).unwrap();
    assert_eq!(
        error(execute(&core, inspect, Origin::Ui)).message,
        "backup_too_large"
    );
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn different_ids_duplicate_paths_and_empty_library() {
    let (dir, core, _, _, ids) = scanned();
    ok(
        &core,
        Command::SetLoved {
            tracks: ids.clone(),
            loved: true,
        },
    );
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut foreign = read(&path);
    foreign["core"]["library_id"] = json!("another_device");
    write(&path, &foreign);
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    db.execute_batch("UPDATE tracks SET available=0").unwrap();
    assert_eq!(
        error(execute(
            &core,
            Command::InspectBackup { path: path.clone() },
            Origin::Ui
        ))
        .message,
        "empty_library"
    );
    db.execute_batch("INSERT INTO roots(path,added_at) VALUES('/other/music',1),('/tablet/tunes',1);
        INSERT INTO tracks(root_id,rel_path,size,mtime_ms,title,artist,album,album_key,duration_ms,added_at,updated_at)
        SELECT r.id,t.rel_path,t.size,t.mtime_ms,t.title,t.artist,t.album,t.album_key,t.duration_ms,1,1
        FROM tracks t CROSS JOIN roots r WHERE r.path IN ('/other/music',\
        '/tablet/tunes')").unwrap();
    let result = run_restore(&core, &path);
    assert_eq!(result.matched, 3);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM track_user u JOIN tracks t ON u.track_id=t.id \
            JOIN roots r ON t.root_id=r.id
        WHERE r.path='/other/music' AND u.loved",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        3
    );
    db.execute(
        "UPDATE roots SET path='/tablet/moved' WHERE path='/other/music'",
        [],
    )
    .unwrap();
    let result = run_restore(&core, &path);
    assert_eq!((result.matched, result.unmatched), (0, 3));
    assert_eq!(
        db.query_row("SELECT count(*) FROM track_user", [], |r| r
            .get::<_, u32>(0))
            .unwrap(),
        0
    );
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
#[ignore = "large backup workload"]
fn twenty_thousand_tracks_and_a_hundred_thousand_plays() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    db.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
        INSERT INTO tracks(root_id,rel_path,size,mtime_ms,title,artist,album,album_key,added_at,updated_at,duration_ms,codec,sample_rate,channels)
        SELECT (SELECT min(id) FROM roots),'file/'||i||'.flac',100,1,'Song '||i,'artist','album '||i,'album '||i,1,1,300000,'flac',44100,2 FROM n;
        INSERT INTO track_loudness(track_id,version,integrated_lufs,sample_peak,measured_at,statistics)
        SELECT id,json_array(size,mtime_ms,cue_sheet,cue_number,cue_start,cue_end,cue_size,cue_mtime_ms,rel_path,root_id,sample_rate,channels),
        -17.5,0.8,100,CAST(X'5231323801'||zeroblob(4200)||X'0100000000000000'||zeroblob(3792) AS BLOB) FROM tracks WHERE rel_path LIKE 'file/%';
        INSERT INTO track_user(track_id,loved) SELECT id,1 FROM tracks WHERE rel_path LIKE 'file/%';
        INSERT INTO play_events(track_id,started_at,played_ms,ended_reason,origin)
        SELECT track_id,42,1234,'completed','ui' FROM track_user CROSS JOIN (VALUES(1),(2),(3),\
        (4),(5));").unwrap();
    let path = dir.path().join("large.mpmpbackup").display().to_string();
    let now = Instant::now();
    export(&core, &path);
    eprintln!("Export {:?}", now.elapsed());
    let now = Instant::now();
    let token = preview(&core, &path).token.unwrap();
    eprintln!("Preview {:?}", now.elapsed());
    let now = Instant::now();
    let result = ok(&core, restore(&path, token)).backup.unwrap();
    eprintln!("Restore {:?}", now.elapsed());
    assert_eq!((result.matched, result.counts["plays"]), (20000, 100000));
    assert_eq!(result.matched_loudness, 20000);
    assert_eq!(count(&db, "album_loudness"), 20000);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn photo_and_lyrics_pins_use_local_subjects_without_cached_assets() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    db.execute_batch("INSERT INTO metadata_choice(kind,subject,mode,revision,provider,remote_id,\
        artist_mbid)
        SELECT 'artist_image',key,'pin',1,'theaudiodb','123','12345678-1234-1234-1234-123456789abc' FROM person_artists;
        INSERT INTO metadata_choice(kind,subject,mode,revision,provider,remote_id)
        SELECT 'lyrics',CAST(id AS TEXT),'pin',1,'lrclib','37' FROM tracks LIMIT 1;").unwrap();
    let path = dir.path().join("pins.mpmpbackup").display().to_string();
    let report = export(&core, &path);
    let mut foreign = read(&path);
    foreign["core"]["library_id"] = json!("another_device");
    write(&path, &foreign);
    assert_eq!(report.counts["pictures"], 0);
    assert_eq!(report.counts["choices"], 2);
    let doc = read(&path);
    assert!(
        doc["core"]["choices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "person" && c["subject"] == "test artist")
    );
    db.execute_batch(
        "BEGIN; PRAGMA defer_foreign_keys=ON;
        DELETE FROM metadata_choice;
        UPDATE person_artists SET key='new-person-key';
        UPDATE track_artists SET artist_key='new-person-key';
        COMMIT;",
    )
    .unwrap();
    assert_eq!(run_restore(&core, &path).skipped_choices, 0);
    assert_eq!(
        db.query_row(
            "SELECT subject FROM metadata_choice WHERE provider='theaudiodb'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "new-person-key"
    );
    assert_eq!(
        db.query_row(
            "SELECT remote_id FROM metadata_choice WHERE kind='lyrics'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "37"
    );
    db.execute(
        "UPDATE metadata_choice SET mode='never',provider=NULL,remote_id=NULL,\
        artist_mbid=NULL WHERE kind='artist_image'",
        [],
    )
    .unwrap();
    export(&core, &path);
    db.execute("DELETE FROM metadata_choice", []).unwrap();
    run_restore(&core, &path);
    assert_eq!(
        db.query_row(
            "SELECT mode FROM metadata_choice WHERE kind='artist_image'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "never"
    );
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn every_audio_attribute_is_required_for_measurements() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("audio.mpmpbackup").display().to_string();
    export(&core, &path);
    let original = read(&path);
    for field in ["size", "duration_ms", "codec", "sample_rate", "channels"] {
        let mut doc = original.clone();
        let value = &mut doc["core"]["tracks"][0][field];
        *value = if field == "codec" {
            json!("other")
        } else {
            json!(value.as_u64().unwrap() + 1)
        };
        write(&path, &doc);
        let report = run_restore(&core, &path);
        assert_eq!((report.matched, report.matched_loudness), (3, 2), "{field}");
        assert_eq!(
            db.query_row("SELECT count(*) FROM track_loudness", [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM album_loudness", [], |r| r
                .get::<_, u32>(0))
                .unwrap(),
            0
        );
    }
    assert!(core.shutdown_and_wait(TIMEOUT));
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn same_library_undo_preserves_unavailable_ids_decisions_cache_and_file_actions() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    let path = dir.path().join("empty.mpmpbackup").display().to_string();
    export(&core, &path);
    populate(&db);
    db.execute_batch("UPDATE roots SET removed=1,forced_encoding='gbk';
        UPDATE tracks SET available=0;
        INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
        VALUES ('artist_rejected','test artist','mb_commons','12345678-1234-1234-1234-123456789abc','1',1,'rejected',0,0,9999999999999),
        ('lyrics','1','lrclib','hash','1',1,'found',0,0,9999999999999);
        INSERT INTO actions(at_ms,origin,kind,summary,target_count)
        SELECT 1,'ui',value,'fixture',1 FROM \
        json_each('[\"tag_edit\",\"cover_edit\",\"root_remove\",\"playlist_create\",\"set_loved\",\
        \"set_rating\",\"clear_history\"]');").unwrap();
    db.execute_batch(
        "INSERT INTO playlists(id,name,name_norm,kind,created_at,updated_at,deleted_at)
        VALUES(900,'trashed','trashed','manual',1,1,2);
        INSERT INTO play_events(track_id,context,started_at,played_ms,ended_reason,origin)
        VALUES((SELECT min(id) FROM tracks),'{\"type\":\"playlist\",\"id\":900}',77,1,'completed','ui');",
    )
    .unwrap();
    let report = ok(&core, restore(&path, preview(&core, &path).token.unwrap()))
        .backup
        .unwrap();
    let QueryResult::SafetyBackups {
        copies,
        pending: Some(pending),
    } = core.query(Query::SafetyBackups)
    else {
        panic!()
    };
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].counts["rejections"], 1);
    assert_eq!(copies[0].counts["encodings"], 1);
    assert_eq!(copies[0].report.safety_id, report.safety_id);
    assert_eq!(pending.host["appearance"]["mode"], "DARK");
    assert_eq!(count(&db, "actions WHERE summary='fixture'"), 3);
    assert_eq!(count(&db, "metadata_cache WHERE kind='lyrics'"), 1);
    assert_eq!(count(&db, "metadata_cache WHERE kind='artist_rejected'"), 0);
    assert_eq!(count(&db, "track_user"), 0);
    assert_eq!(
        error(execute(
            &core,
            restore(&path, preview(&core, &path).token.unwrap()),
            Origin::Ui
        ))
        .message,
        "host_pending"
    );
    ok(
        &core,
        Command::AcknowledgeRestore {
            safety_id: pending.safety_id,
        },
    );
    let undo = run_restore(&core, &format!("safety:{}", copies[0].id));
    assert_eq!((undo.matched, undo.unmatched), (3, 0));
    assert_eq!(count(&db, "playlist_items WHERE playlist_id=1"), 3);
    // A play from a playlist in the trash keeps its source.
    assert_eq!(
        count(
            &db,
            "play_events WHERE started_at=77 AND json_extract(context,'$.id')=900"
        ),
        1
    );
    assert_eq!(count(&db, "track_user WHERE loved"), 3);
    assert_eq!(count(&db, "metadata_cache WHERE kind='artist_rejected'"), 1);
    assert_eq!(
        count(&db, "roots WHERE forced_encoding='gbk' AND removed"),
        1
    );
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn host_secrets_are_rejected_recursively() {
    let (dir, core, _, _, _) = scanned();
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    for field in ["apiKEY", "accessToken", "sEcRet", "credentials", "PassWord"] {
        error(execute(
            &core,
            Command::ExportBackup {
                path: path.clone(),
                host: json!({"appearance":[{(field):"dont save"}]}),
            },
            Origin::Ui,
        ));
        assert!(!std::path::Path::new(&path).exists());
    }
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn missing_photo_and_bad_stored_row_are_reported_without_aborting() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    db.execute_batch(
        "INSERT INTO metadata_choice(kind,subject,mode,revision,custom_hash)
        SELECT 'artist_image',key,'custom',1,printf('%064x',123) FROM person_artists;
        UPDATE play_events SET played_ms=-1 WHERE track_id=(SELECT min(id) FROM tracks);",
    )
    .unwrap();
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    let report = export(&core, &path);
    assert_eq!(report.warnings["missing_photos"], 1);
    assert_eq!(report.warnings["invalid_rows"], 1);
    assert_eq!(report.counts["plays"], 2);
    let restored = run_restore(&core, &path);
    assert_eq!(restored.warnings["local_photos"], 1);
    assert_eq!(restored.warnings["local_rows"], 1);
    assert_eq!(count(&db, "play_events"), 2);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn cue_segments_and_duration_guard_path_matches_before_tag_fallback() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    db.execute_batch(
        "UPDATE tracks SET cue_sheet='disc.cue',cue_number=1,cue_start=75,\
        cue_end=300 WHERE track_no=1",
    )
    .unwrap();
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    doc["core"]["library_id"] = json!("foreign");
    let tracks = doc["core"]["tracks"].as_array_mut().unwrap();
    tracks.sort_by_key(|t| t["track"].as_u64());
    assert_eq!(tracks[0]["sheet"], "disc.cue");
    tracks[0]["title"] = json!("Different title");
    tracks[0]["cue_start"] = json!(150);
    tracks[1]["duration_ms"] = json!(tracks[1]["duration_ms"].as_u64().unwrap() + 2001);
    tracks[2]["sheet"] = json!("other.cue");
    tracks[2]["cue"] = json!(1);
    // Track 3 can still use tags. Track 2's generic path is unsafe.
    write(&path, &doc);
    assert_eq!(preview(&core, &path).matched, 2);
    for (field, wrong) in [
        ("cue_start", json!(151)),
        ("cue_end", json!(376)),
        ("sheet", json!("different.cue")),
    ] {
        let mut bad = doc.clone();
        bad["core"]["tracks"][0][field] = wrong;
        write(&path, &bad);
        assert_eq!(preview(&core, &path).matched, 1, "{field}");
    }
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn foreign_folder_predicates_and_album_collisions_are_decided_in_preview() {
    use mpmp_library::{CompareOp, Field, Filter, TextOp, Value};
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    let data = &mut doc["core"];
    data["library_id"] = json!("foreign");
    data["encodings"] = json!([[42, "gbk"], [43, "gbk"]]);
    let dest = data["tracks"][0]["relative_path"].clone();
    for song in data["tracks"].as_array_mut().unwrap() {
        song["root_id"] = json!(42);
    }
    data["tracks"][0]["relative_path"] = json!("old/changed.flac");
    data["tracks"][0]["album_key"] = json!("other");
    data["albums"]
        .as_array_mut()
        .unwrap()
        .push(json!(["other", "on"]));
    for (id, name, root, text) in [
        (2, "Map", 42, "old/changed.flac"),
        (3, "Missing", 43, "old/changed.flac"),
        (4, "Provider", 42, "content://key"),
    ] {
        let filter = Filter::And {
            all: vec![
                Filter::Compare {
                    field: Field::Root,
                    op: CompareOp::Eq,
                    value: Value::Int(root),
                },
                Filter::Text {
                    field: Field::Path,
                    op: TextOp::Equals,
                    text: text.into(),
                },
            ],
        };
        let query = json!({"v":1,"query":{"filter":filter}}).to_string();
        data["playlists"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":id,"name":name,"query":query,"items":[],"created":1,"updated":1}));
    }
    write(&path, &doc);
    let query_context = |root| {
        json!({"type":"query",
        "query":{"filter":Filter::Compare{field:Field::Root,op:CompareOp::Eq,
            value:Value::Int(root)},"sort":[]}})
    };
    doc["playback"]["tracks"] = json!([doc["core"]["tracks"][0]["id"]]);
    doc["playback"]["context"] = query_context(43);
    write(&path, &doc);
    assert_eq!(preview(&core, &path).warnings["queue_query"], 1);
    doc["playback"]["context"] = query_context(42);
    write(&path, &doc);
    let p = preview(&core, &path);
    assert!(!p.warnings.contains_key("queue_query"));
    assert_eq!(p.warnings["albums"], 2);
    assert_eq!(p.warnings["encodings"], 1);
    assert_eq!(p.skipped_playlists.len(), 2);
    assert_eq!(p.skipped_playlists[0].name, "Missing");
    assert_eq!(p.skipped_playlists[1].reason, "path");
    let restored = run_restore(&core, &path);
    assert_eq!(restored.warnings, p.warnings);
    let check = dir.path().join("mapped.mpmpbackup").display().to_string();
    export(&core, &check);
    assert_eq!(
        read(&check)["playback"]["context"]["query"]["filter"]["value"],
        json!(Value::Int(1))
    );
    assert_eq!(count(&db, "album_settings"), 0);
    assert_eq!(count(&db, "playlists WHERE kind='smart'"), 1);
    assert_eq!(count(&db, "roots WHERE forced_encoding='gbk'"), 1);
    let raw: String = db
        .query_row(
            "SELECT query_json FROM playlists WHERE name='Map'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let q: Json = serde_json::from_str(&raw).unwrap();
    let actual: &Json = &q["query"]["filter"]["all"];
    assert_eq!(actual[0]["value"], json!(Value::Int(1)));
    assert_eq!(actual[1]["text"], dest);
    doc["core"]["albums"][1][1] = json!("off");
    write(&path, &doc);
    assert!(!preview(&core, &path).warnings.contains_key("albums"));
    run_restore(&core, &path);
    assert_eq!(count(&db, "album_settings WHERE work_grouping='off'"), 1);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn queue_skips_unmatched_selection_and_clamps_position_and_counts() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("test.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    doc["core"]["library_id"] = json!("foreign");
    let tracks = &doc["core"]["tracks"];
    let queue = json!([tracks[0]["id"], tracks[1]["id"], tracks[2]["id"]]);
    let duration = tracks[1]["duration_ms"].as_u64().unwrap();
    doc["playback"]["tracks"] = queue;
    doc["playback"]["current_index"] = json!(0);
    doc["playback"]["position_ms"] = json!(10000000000u64);
    doc["core"]["tracks"][0]["duration_ms"] = json!(10000000000u64);
    doc["core"]["stats"][1][1] = json!(u64::MAX);
    write(&path, &doc);
    assert_eq!(run_restore(&core, &path).unmatched, 1);
    let QueryResult::Snapshot { snapshot } = core.query(Query::Snapshot) else {
        panic!()
    };
    assert_eq!(snapshot.state, PlayState::Paused);
    assert_eq!(snapshot.position.unwrap().position_ms, 0);
    assert_eq!(count(&db, "track_stats WHERE play_count=2147483647"), 1);
    doc["playback"]["current_index"] = json!(1);
    write(&path, &doc);
    run_restore(&core, &path);
    export(&core, &path);
    let q = read(&path);
    assert_eq!(q["playback"]["current_index"], 0);
    assert!(q["playback"]["position_ms"].as_u64().unwrap() <= duration);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn explicit_loudness_requests_and_user_pause_travel_without_power_overrides() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    db.execute_batch(
        "INSERT INTO loudness_queue(track_id,sequence,origin) SELECT id,4-track_no,\
        'user' FROM tracks;
        INSERT OR REPLACE INTO loudness_lane VALUES(1,'user',1)",
    )
    .unwrap();
    let path = dir.path().join("manual.mpmpbackup").display().to_string();
    assert_eq!(export(&core, &path).counts["manual_loudness"], 3);
    db.execute_batch("DELETE FROM loudness_queue; DELETE FROM loudness_lane")
        .unwrap();
    run_restore(&core, &path);
    let order: String = db
        .query_row(
            "SELECT group_concat(track_no,'') FROM (SELECT track_no FROM \
            tracks JOIN loudness_queue q ON q.track_id=tracks.id WHERE origin='user' ORDER BY \
            sequence)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(order, "321");
    assert_eq!(
        count(
            &db,
            "loudness_lane WHERE pause_reason='user' AND saver_override=0"
        ),
        1
    );
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn report_bounds_the_missing_list_but_counts_all_unmatched_tracks_and_plays() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("missing.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    let data = &mut doc["core"];
    data["library_id"] = json!("foreign");
    let mut track = data["tracks"][0].clone();
    track["duration_ms"] = json!(100000000);
    let mut play = data["history"][0].clone();
    for id in 100..1105 {
        track["id"] = json!(id);
        play["track"] = json!(id);
        data["tracks"].as_array_mut().unwrap().push(track.clone());
        data["history"].as_array_mut().unwrap().push(play.clone());
    }
    write(&path, &doc);
    let report = run_restore(&core, &path);
    assert_eq!(
        (report.unmatched, report.skipped_plays, report.missing.len()),
        (1005, 1005, 1000)
    );
    assert_eq!(count(&db, "play_events"), 3);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn same_library_playlist_ids_are_trusted_only_when_known_and_live() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    db.execute_batch(
        "UPDATE playlists SET revision=17;
        INSERT INTO playlists(name,name_norm,kind,created_at,updated_at,deleted_at) \
        VALUES('Trash','trash','manual',1,1,2);",
    )
    .unwrap();
    let path = dir.path().join("lists.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    for (id, name) in [(2, "Recovered"), (i64::MAX, "Extreme")] {
        let mut p = doc["core"]["playlists"][0].clone();
        p["id"] = json!(id);
        p["name"] = json!(name);
        doc["core"]["playlists"].as_array_mut().unwrap().push(p);
    }
    write(&path, &doc);
    run_restore(&core, &path);
    assert_eq!(count(&db, "playlists WHERE id=1 AND revision=18"), 1);
    assert_eq!(
        count(
            &db,
            "playlists WHERE id=2 AND deleted_at=2 AND name='Trash'"
        ),
        1
    );
    assert_eq!(
        count(&db, "playlists WHERE id IN (3,4) AND deleted_at IS NULL"),
        2
    );
    db.execute_batch(
        "INSERT INTO playlists(name,name_norm,kind,created_at,updated_at) \
        VALUES('Next','next','manual',2,2)",
    )
    .unwrap();
    assert_eq!(db.last_insert_rowid(), 5);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn merged_source_folders_do_not_change_target_encodings_or_import_filters() {
    use mpmp_library::{CompareOp, Field, Filter, Value};
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    populate(&db);
    let path = dir.path().join("merged.mpmpbackup").display().to_string();
    export(&core, &path);
    let mut doc = read(&path);
    doc["core"]["library_id"] = json!("foreign");
    doc["core"]["encodings"] = json!([[42, "gbk"], [43, "gbk"]]);
    for (i, t) in doc["core"]["tracks"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        t["root_id"] = json!(if i == 0 { 42 } else { 43 });
    }
    for (id, root, op) in [(2, 42, CompareOp::Eq), (3, 43, CompareOp::Ne)] {
        let query = json!({"filter":Filter::Compare{field:Field::Root,op,value:Value::Int(root)},
            "sort":[]});
        doc["playback"]["context"] = json!({"type":"query","query":query});
        doc["core"]["playlists"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "name":format!("Root {root}"),"id":id,"created":1,"updated":1,"items":[],
                "query":json!({"v":1,"query":query}).to_string()
            }));
    }
    db.execute_batch("INSERT INTO roots(path,added_at) VALUES('/unrelated',1);
        INSERT INTO tracks(root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at) VALUES(2,'other.flac',12,123,'other',1,1);
        UPDATE roots SET forced_encoding='shift_jis'").unwrap();
    write(&path, &doc);
    let p = preview(&core, &path);
    assert_eq!(p.warnings["queue_query"], 1);
    assert_eq!(p.warnings["encodings"], 2);
    assert_eq!(
        p.skipped_playlists
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        ["Root 42", "Root 43"]
    );
    let restored = run_restore(&core, &path);
    assert_eq!(restored.skipped_playlists, p.skipped_playlists);
    assert_eq!(count(&db, "roots WHERE forced_encoding='shift_jis'"), 2);
    assert_eq!(count(&db, "tracks WHERE mtime_ms=-1"), 0);
    // A mapped source with automatic encoding may clear only its own root.
    doc["core"]["encodings"] = json!([]);
    for t in doc["core"]["tracks"].as_array_mut().unwrap() {
        t["root_id"] = json!(42);
    }
    write(&path, &doc);
    run_restore(&core, &path);
    assert_eq!(
        count(&db, "roots WHERE id=1 AND forced_encoding IS NULL"),
        1
    );
    assert_eq!(
        count(&db, "roots WHERE id=2 AND forced_encoding='shift_jis'"),
        1
    );
    assert_eq!(count(&db, "tracks WHERE root_id=2 AND mtime_ms=123"), 1);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn post_commit_rename_failure_is_success_with_host_visible_and_new_edits_win() {
    let dir = mpmp_test_support::TempDir::new().unwrap();
    let music = dir.path().join("music");
    make_album(&music);
    let db = dir.path().join("library.db");
    let lib = Arc::new(Library::open(&db).unwrap());
    lib.add_root(&music, mpmp_library::ActionMeta::new("ui"))
        .unwrap();
    let mpmp_library::ScanStart::Started(scan) = lib.scan(|_| {}).unwrap() else {
        panic!()
    };
    scan.wait().unwrap();
    let c = Connection::open(&db).unwrap();
    populate(&c);
    let state = dir.path().join("state.json");
    let prefs = dir.path().join("metadata-settings.json");
    let start = |lib: Arc<Library>| {
        CoreHandle::start(
            Box::new(support::null_output()),
            Arc::new(FileResolver),
            lib,
            CoreConfig {
                state_file: Some(state.clone()),
                automatic_loudness_scan: Some(false),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let core = start(lib.clone());
    let path = dir.path().join("new.mpmpbackup").display().to_string();
    export(&core, &path);
    c.execute_batch("DELETE FROM track_user").unwrap();
    // Only the second publication fails. Both stages and the SQL commit succeed.
    fs::create_dir(&prefs).unwrap();
    let report = ok(&core, restore(&path, preview(&core, &path).token.unwrap()))
        .backup
        .unwrap();
    assert_eq!(report.warnings["finishing"], 1);
    assert_eq!(count(&c, "track_user"), 3);
    let QueryResult::SafetyBackups {
        pending: Some(p),
        copies,
    } = core.query(Query::PendingRestore)
    else {
        panic!()
    };
    assert!(copies.is_empty());
    assert_eq!(p.host["appearance"]["mode"], "DARK");
    let undo = Command::InspectBackup {
        path: format!("safety:{}", p.safety_id),
    };
    assert_eq!(
        error(execute(&core, undo, Origin::Ui)).message,
        "restore_finishing"
    );
    ok(
        &core,
        Command::AcknowledgeRestore {
            safety_id: p.safety_id,
        },
    );
    assert!(
        lib.backup_directory()
            .join(".transaction/commit.json")
            .is_file()
    );
    fs::remove_dir(&prefs).unwrap();
    ok(
        &core,
        Command::SetLyricsOffset {
            track: None,
            delay_ms: Some(781),
        },
    );
    ok(&core, Command::SetVolume { volume: 0.23 });
    assert!(core.shutdown_and_wait(TIMEOUT));
    drop(core);
    drop(lib);
    let core = start(Arc::new(Library::open(&db).unwrap()));
    assert_eq!(read(prefs.to_str().unwrap())["lyrics_delay_ms"], 781);
    let QueryResult::Snapshot { snapshot } = core.query(Query::Snapshot) else {
        panic!()
    };
    assert_eq!(snapshot.audio.volume, 0.23);
    let QueryResult::SafetyBackups { copies, pending } = core.query(Query::SafetyBackups) else {
        panic!()
    };
    assert!(pending.is_none());
    assert_eq!(copies.len(), 1);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn refused_restore_preserves_paused_session_and_success_records_it_only_in_undo() {
    let (dir, core, _, audio, ids) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    let path = dir.path().join("empty.mpmpbackup").display().to_string();
    export(&core, &path);
    let entry = ok(
        &core,
        Command::Play {
            context: PlayContext::Tracks { tracks: ids },
            start: 0,
            start_track: None,
        },
    )
    .created_entries[0];
    let position = |state| {
        let QueryResult::Snapshot { snapshot } = core.query(Query::Snapshot) else {
            panic!()
        };
        assert_eq!(snapshot.state, state);
        assert_eq!(snapshot.current.unwrap().entry, entry);
        snapshot.position.unwrap().position_ms
    };
    let deadline = Instant::now() + TIMEOUT;
    loop {
        audio.render_f32(256);
        ok(&core, Command::SetMuted { muted: false });
        if position(PlayState::Playing) >= 50 {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        error(execute(&core, restore(&path, "stale".into()), Origin::Ui)).message,
        "backup_changed"
    );
    let paused = position(PlayState::Paused);
    assert!(paused >= 50);
    let token = preview(&core, &path).token.unwrap();
    // A failure preparing the safety copy must leave this play open too.
    let backups = dir.path().join("restore-backups");
    fs::write(&backups, b"blocked").unwrap();
    error(execute(&core, restore(&path, token), Origin::Ui));
    fs::remove_file(backups).unwrap();
    assert_eq!(position(PlayState::Paused), paused);
    assert_eq!(count(&db, "play_events"), 0);
    let report = run_restore(&core, &path);
    assert_eq!(count(&db, "play_events"), 0);
    let undo = format!("safety:{}", report.safety_id.unwrap());
    assert_eq!(preview(&core, &undo).counts["plays"], 1);
    run_restore(&core, &undo);
    assert_eq!(count(&db, "play_events WHERE ended_reason='stopped'"), 1);
    assert!(core.shutdown_and_wait(TIMEOUT));
}

#[test]
fn safety_copy_round_trips_more_than_the_export_history_limit() {
    let (dir, core, _, _, _) = scanned();
    let db = Connection::open(dir.path().join("library.db")).unwrap();
    let path = dir.path().join("empty.mpmpbackup").display().to_string();
    export(&core, &path);
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<500001)
        INSERT INTO play_events(track_id,started_at,played_ms,ended_reason,origin)
        SELECT (SELECT min(id) FROM tracks),i,1234,'completed','ui' FROM n",
    )
    .unwrap();
    let report = run_restore(&core, &path);
    assert!(!report.warnings.contains_key("local_limited_rows"));
    assert_eq!(count(&db, "play_events"), 0);
    let undo = format!("safety:{}", report.safety_id.unwrap());
    let restored = run_restore(&core, &undo);
    assert_eq!(restored.counts["plays"], 500001);
    assert_eq!(count(&db, "play_events"), 500001);
    assert_eq!(count(&db, "play_events WHERE started_at IN (1,500001)"), 2);
    assert!(core.shutdown_and_wait(TIMEOUT));
}
