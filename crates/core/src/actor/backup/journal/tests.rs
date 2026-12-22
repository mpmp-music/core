use super::*;
use mpmp_test_support::TempDir;

#[test]
fn recovery_at_each_durable_boundary_is_idempotent() {
    // Leave exactly the files a killed process would have left. Reopen
    // SQLite before recovery so the decision is read from durable storage.
    for step in 0..=8 {
        let home = TempDir::new().unwrap();
        let db = home.path().join("library.db");
        let lib = Library::open(&db).unwrap();
        let dir = lib.backup_directory();
        let txn = dir.join(TXN);
        let id = format!("{:048x}", 123);
        let state = home.path().join("state.json");
        let prefs = home.path().join("metadata-settings.json");
        fs::write(&state, "old").unwrap();
        fs::write(&prefs, "old").unwrap();
        fs::create_dir_all(&txn).unwrap();
        fs::write(txn.join(FILE), "safety").unwrap();
        if step >= 1 {
            write(
                &txn.join(HOST),
                &PendingRestore {
                    safety_id: id.clone(),
                    host: serde_json::json!({"theme":"dark"}),
                },
            )
            .unwrap();
            write(
                &txn.join(SUMMARY),
                &SafetyCopy {
                    id: id.clone(),
                    created_at: 1,
                    counts: Default::default(),
                    report: BackupReport::default(),
                },
            )
            .unwrap();
            fs::write(state.with_file_name(STATE), "partial").unwrap();
        }
        if step >= 2 {
            stage(
                dir,
                id.clone(),
                Some(&state),
                &SavedState::default(),
                &crate::metadata::Preferences::default(),
            )
            .unwrap();
        }
        if step >= 2 {
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute(
                "INSERT INTO playlists(name,name_norm,kind,created_at,updated_at) \
                VALUES('New','new','manual',1,1)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('last_restore',?)",
                [marker(&id)],
            )
            .unwrap();
            if step >= 3 {
                tx.commit().unwrap();
            }
        }
        if step >= 4 {
            publish(&state.with_file_name(STATE), &state).unwrap();
        }
        if step >= 5 {
            publish(&state.with_file_name(PREFS), &prefs).unwrap();
        }
        if step >= 6 {
            fs::rename(&txn, dir.join(&id)).unwrap();
        }
        if step >= 7 {
            fs::write(&state, "later edit").unwrap();
        }
        if step >= 8 {
            acknowledge(&lib, &id).unwrap();
        }
        drop(lib);
        let lib = Library::open(&db).unwrap();
        let dir = lib.backup_directory();
        for _ in 0..2 {
            recover(&lib, Some(&state)).unwrap();
            assert!(
                !txn.exists()
                    && !state.with_file_name(STATE).exists()
                    && !state.with_file_name(PREFS).exists()
            );
            let replaced: bool = rusqlite::Connection::open(&db)
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlists WHERE name='New')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(replaced, step >= 3);
            assert_eq!(dir.join(&id).join(FILE).exists(), replaced);
            let host = pending(dir).unwrap();
            assert_eq!(host.is_some(), (3..8).contains(&step));
            if let Some(p) = host {
                assert_eq!(p.host["theme"], "dark");
            }
            if step < 3 {
                assert_eq!(fs::read(&state).unwrap(), b"old");
                assert_eq!(fs::read(&prefs).unwrap(), b"old");
            } else {
                if step >= 7 {
                    assert_eq!(fs::read(&state).unwrap(), b"later edit");
                } else {
                    read::<serde_json::Value>(&state).unwrap();
                }
                assert!(
                    !read::<crate::metadata::Preferences>(&prefs)
                        .unwrap()
                        .network_enabled
                );
            }
        }
    }
}

#[test]
fn prune_enforces_byte_budget_and_count_newest_first() {
    let home = TempDir::new().unwrap();
    let dir = home.path();
    for i in 1..=4 {
        let d = dir.join(format!("{i:048x}"));
        fs::create_dir(&d).unwrap();
        fs::File::create(d.join(FILE))
            .unwrap()
            .set_len(90 << 20)
            .unwrap();
        fs::write(d.join(SUMMARY), "{}").unwrap();
    }
    prune(dir).unwrap();
    assert_eq!(
        directories(dir).unwrap(),
        [format!("{:048x}", 4), format!("{:048x}", 3)]
    );
    // The last undo remains available even if it alone exceeds retention.
    let latest = format!("{:048x}", 4);
    fs::File::create(dir.join(&latest).join("photo.jpg"))
        .unwrap()
        .set_len(MAX_BYTES)
        .unwrap();
    prune(dir).unwrap();
    assert_eq!(directories(dir).unwrap(), [latest]);
}

#[test]
fn failed_worker_handover_discards_uncommitted_staging() {
    let home = TempDir::new().unwrap();
    let txn = home.path().join(TXN);
    fs::create_dir(&txn).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    drop(rx);
    drop(tx.send(Staging(Some(home.path().to_owned()))));
    assert!(!txn.exists());
}

#[test]
fn housekeeping_failure_defers_cleanup_but_never_fails_restore_or_startup() {
    let home = TempDir::new().unwrap();
    let lib = Library::open(&home.path().join("library.db")).unwrap();
    let dir = lib.backup_directory();
    let txn = dir.join(TXN);
    let id = format!("{:048x}", 1);
    fs::create_dir_all(&txn).unwrap();
    fs::write(dir.join(".pruning"), "not a directory").unwrap();
    let mut report = BackupReport {
        safety_id: Some(id.clone()),
        ..Default::default()
    };
    write(
        &txn.join(SUMMARY),
        &SafetyCopy {
            id: id.clone(),
            created_at: 1,
            counts: Default::default(),
            report: report.clone(),
        },
    )
    .unwrap();
    write(
        &txn.join(HOST),
        &PendingRestore {
            safety_id: id.clone(),
            host: serde_json::json!({}),
        },
    )
    .unwrap();
    finish(&lib, None, &mut report);
    assert_eq!(report.warnings["finishing"], 1);
    recover(&lib, None).unwrap();
    let copy: SafetyCopy = read(&dir.join(&id).join(SUMMARY)).unwrap();
    assert_eq!(copy.report.warnings["finishing"], 1);
    let blocked = dir.join(&id).join("commit.json");
    fs::create_dir(&blocked).unwrap();
    assert!(!acknowledge(&lib, &id).unwrap());
    assert_eq!(active(&lib).unwrap().unwrap().safety_id, id);
    fs::remove_dir(blocked).unwrap();
    assert!(acknowledge(&lib, &id).unwrap());
    assert!(active(&lib).unwrap().is_none());
}
