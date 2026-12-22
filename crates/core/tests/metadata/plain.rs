use super::*;

const TEXT: &str = "I stitch a cloud to my sleeve\nSilver keys asleep in the rain";
fn row() -> V {
    let mut row: V = serde_json::from_str(GET).unwrap();
    row["plainLyrics"] = TEXT.into();
    row["syncedLyrics"] =
        "[00:01]I stitch a cloud to my sleeve\n[00:04]Silver keys asleep in the rain".into();
    row
}
fn ensure(c: &CoreHandle) {
    let job = finish(c, &ok(c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
    assert_eq!(job["outcome"]["report"]["candidate_count"], 0);
}
fn remove(f: &Fixture) {
    fs::remove_file(f.dir.path().join("music/private1.lrc")).unwrap();
}

#[test]
fn upgrade_is_cached_offline_local_query_and_file_are_untouched() {
    let f = Fixture::new();
    f.sidecar(TEXT);
    let c = f.core();
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_disabled"
    );
    enable(&c);
    net(&c, "metered");
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_metered"
    );
    net(&c, "unmetered");
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    f.http.search_row(&row().to_string());
    ensure(&c);
    assert!(events.try_iter().any(|e| matches!(
        e.event,
        Event::MetadataChanged {
            state: mpmp_core::contract::MetadataState::Ready,
            job: Some(_),
            ..
        }
    )));
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(playback(&c)["status"]["local_plain"], true);
    assert_eq!(
        q(&c, json!({"type":"lyrics","track":1}))["lyrics"]["raw"],
        TEXT
    );
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":false,"allow_metered":false}),
    );
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "offline");
    let p = playback(&c);
    assert_eq!(p["lyrics"]["cached"], true);
    assert_eq!(p["lyrics"]["source"], "provider");
    assert_eq!(p["lyrics"]["lines"][1]["start_ms"], 4000);
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    f.sidecar(&format!("{TEXT}!"));
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    remove(&f);
    assert!(playback(&c)["lyrics"].is_null());
    f.sidecar(TEXT);
    ok(&c, json!({"type":"clear_metadata_cache"}));
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    assert_eq!(
        fs::read_to_string(f.dir.path().join("music/private1.lrc")).unwrap(),
        TEXT
    );
    assert_eq!(f.http.count(), 1);
}

#[test]
fn only_eligible_same_timed_hits_stop_the_plan_and_no_lyrics_leave_the_device() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.sidecar(&format!("[Verse]\nLyrics by: HiddenWriter\n{TEXT}"));
    let mut plain = row();
    plain["syncedLyrics"] = V::Null;
    let instrumental = json!({"id":85,"trackName":"Paper Wheel","artistName":"Blue Desk & Amber",
        "duration":182.4,"instrumental":true});
    let mut wrong = vec![plain, instrumental, serde_json::from_str(GET).unwrap()];
    for (field, value) in [
        ("trackName", json!("Blue Wheel")),
        ("artistName", json!("Amber")),
        ("albumName", json!("Fold (Live)")),
        ("duration", json!(184.401)),
    ] {
        let mut bad = row();
        bad[field] = value;
        wrong.push(bad);
    }
    wrong.resize(20, wrong[0].clone());
    f.http.push(200, &json!(wrong).to_string(), None);
    f.http.empty_searches(2);
    f.http.push(200, &row().to_string(), None);
    ensure(&c);
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for req in requests.iter() {
        match req {
            Endpoint::Search {
                track_name,
                artist_name,
            } => {
                assert_eq!(track_name, "Paper Wheel");
                assert!(matches!(
                    artist_name.as_str(),
                    "Blue Desk & Amber" | "Blue Desk" | "Amber"
                ));
            }
            Endpoint::Get {
                track_name,
                artist_name,
                album_name,
                duration,
            } => {
                assert_eq!(track_name, "Paper Wheel");
                assert_eq!(artist_name, "Blue Desk & Amber");
                assert!(album_name.is_none());
                assert_eq!(*duration, Some(182));
            }
            _ => panic!("automatic lyrics plan should search"),
        }
    }
}

#[test]
fn mismatches_end_quietly_negative_survives_restart_and_edit_reopens_search() {
    let f = Fixture::new();
    f.sidecar(TEXT);
    let c = f.core();
    enable(&c);
    for _ in 0..3 {
        f.http.search_row(GET);
    }
    ensure(&c);
    let p = playback(&c);
    assert_eq!(p["lyrics"]["source"], "file");
    assert_eq!(p["status"]["state"], "ready");
    assert!(p["status"]["error"].is_null());
    assert_eq!(candidates(&c)["candidates"], json!([]));
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "unmetered");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert_eq!(f.http.count(), 3);
    f.sidecar(&TEXT.to_uppercase());
    let mut close = row();
    close["duration"] = 182.4.into();
    close["id"] = 91.into();
    close["syncedLyrics"] = close["syncedLyrics"]
        .as_str()
        .unwrap()
        .replace("00:01", "00:03")
        .into();
    f.http.push(200, &json!([row(), close]).to_string(), None);
    ensure(&c);
    assert_eq!(playback(&c)["lyrics"]["lines"][0]["start_ms"], 3000);
    assert_eq!(f.http.count(), 4);
    f.sidecar("[00:05]My own clock");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
}

#[test]
fn original_cache_is_rechecked_against_new_plain_and_manual_pin_and_never_still_work() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(&row().to_string());
    ensure(&c);
    f.sidecar(TEXT);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    f.sidecar("My pencil draws a circle.");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    f.http.empty_searches(3);
    ensure(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let id = &batch["candidates"][0]["candidate_id"];
    assert_eq!(
        choose(&c, &batch, json!({"type":"pin","candidate_id":id}))["type"],
        "ok"
    );
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(
        choose(&c, &candidates(&c), json!({"type":"never"}))["type"],
        "ok"
    );
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_disabled"
    );
    assert_eq!(
        choose(&c, &candidates(&c), json!({"type":"auto"}))["type"],
        "ok"
    );
    f.sidecar(TEXT);
    f.http.search_row(&row().to_string());
    ensure(&c);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(f.http.count(), 6);
}

#[test]
fn local_changes_in_flight_discard_positive_and_negative_decisions() {
    for (after, hit) in [
        (Some("A new song"), true),
        (Some("[00:05]A new song"), true),
        (None, true),
        (Some("A new song"), false),
    ] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.sidecar(TEXT);
        let path = f.dir.path().join("music/private1.lrc");
        *f.http.on_send.lock().unwrap() = Some(Box::new(move || match after {
            Some(text) => fs::write(path, text).unwrap(),
            None => fs::remove_file(path).unwrap(),
        }));
        if hit {
            f.http.search_row(&row().to_string());
        } else {
            f.http.empty_searches(1);
        }
        ensure(&c);
        assert_ne!(playback(&c)["lyrics"]["source"], "provider");
        assert_eq!(f.http.count(), 1);
        f.sidecar(TEXT);
        f.http.search_row(&row().to_string());
        ensure(&c);
        assert_eq!(f.http.count(), 2);
    }
}

#[test]
fn plain_remains_visible_during_lookup_skip_and_cancel() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.sidecar(TEXT);
    f.http.replies.lock().unwrap().push_back(None);
    ok(
        &c,
        json!({"type":"play","context":{"type":"tracks","tracks":[1,2]}}),
    );
    playing_barrier(&c);
    assert_eq!(f.http.count(), 0);
    ELAPSED.fetch_add(1000, Ordering::Relaxed);
    wait(|| f.http.count() == 1);
    let p = playback(&c);
    assert_eq!(p["lyrics"]["source"], "file");
    assert_eq!(p["lyrics"]["format"], "plain");
    let status = q(
        &c,
        json!({"type":"metadata_status","target":{"type":"lyrics","track":1}}),
    );
    assert_eq!(status["status"]["local_plain"], true);
    assert_eq!(status["status"]["state"], "running");
    ok(&c, json!({"type":"next"}));
    assert_eq!(finish(&c, &p["status"]["job"])["state"], "cancelled");
    f.http.replies.lock().unwrap().push_back(None);
    let id = ok(&c, lookup(1, false))["job"].clone();
    wait(|| f.http.count() == 2);
    ok(&c, json!({"type":"cancel_metadata","job":id}));
    assert_eq!(finish(&c, &id)["state"], "cancelled");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
}

#[test]
fn local_instrumentals_and_timed_copies_never_request() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    for text in [
        "[Instrumental]",
        "Instrumental",
        "纯音乐，请欣赏",
        "[00:05]Clear blue ink",
    ] {
        f.sidecar(text);
        assert_eq!(ok(&c, lookup(1, false))["changed"], false, "{text}");
    }
    assert_eq!(f.http.count(), 0);
}

#[test]
fn old_plain_instrumental_and_weak_decisions_do_not_preempt_an_upgrade() {
    for old in ["plain", "instrumental", "weak"] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        let mut previous = row();
        match old {
            "plain" => previous["syncedLyrics"] = V::Null,
            "instrumental" => {
                previous["instrumental"] = true.into();
                previous["syncedLyrics"] = V::Null;
                previous["plainLyrics"] = V::Null;
            }
            _ => previous["duration"] = 185.into(),
        }
        f.http.search_row(&previous.to_string());
        if old == "weak" {
            f.http.empty_searches(2);
        }
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        let before = f.http.count();
        f.sidecar(TEXT);
        let p = playback(&c);
        assert_eq!(p["lyrics"]["source"], "file", "{old}: {p}");
        assert_eq!(p["instrumental"], false);
        assert_eq!(p["status"]["state"], "ready");
        f.http.search_row(&row().to_string());
        ensure(&c);
        assert_eq!(f.http.count(), before + 1);
        assert_eq!(playback(&c)["lyrics"]["source"], "provider");
        f.http.search_row(&row().to_string());
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        assert_eq!(candidates(&c)["candidates"][0]["in_use"], true);
    }
}

#[test]
fn slash_joined_artist_ids_can_still_read_the_old_cached_lyrics_offline() {
    let f = Fixture::new();
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let a = "12345678-9abc-4def-8123-456789abcdef";
    let b = "f2345678-9abc-4def-8123-456789abcdef";
    let joined = format!("{a} / {b}");
    sql.execute(
        "INSERT INTO track_tags VALUES(1,'MUSICBRAINZ_ARTISTID',?1,?1)",
        [&joined],
    )
    .unwrap();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    assert_eq!(
        finish(&c, &ok(&c, lookup(1, false))["job"])["state"],
        "completed"
    );
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    net(&c, "offline");
    sql.execute(
        "DELETE FROM track_tags WHERE track_id=1 AND key='MUSICBRAINZ_ARTISTID'",
        [],
    )
    .unwrap();
    for id in [a, b] {
        sql.execute(
            "INSERT INTO track_tags VALUES(1,'MUSICBRAINZ_ARTISTID',?1,?1)",
            [id],
        )
        .unwrap();
    }
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(f.http.count(), 1);
}
