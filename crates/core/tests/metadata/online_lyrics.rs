use super::*;

const WORDS: &str = "version: '1.0'
metadata:
  title: Paper Wheel
  artist: 'Blue Desk & Amber'
  album: Fold
  duration_ms: 182400
  instrumental: false
  language: ja
lines:
- text: 朝の窓
  start_ms: 751
  end_ms: 1840
  words:
  - text: 朝の
    start_ms: 751
  - text: 窓
    start_ms: 1213
- text: 'It''s a wheel'
  start_ms: 2020
  end_ms: 4030
  words:
  - text: 'It''s '
    start_ms: 2020
  - text: 'a '
    start_ms: 2500
  - text: wheel
    start_ms: 3020
plain: |-
  朝の窓
  It's a wheel
";

fn record() -> V {
    let mut row: V = serde_json::from_str(GET).unwrap();
    row["hasWordSync"] = true.into();
    row["lyricsfile"] = WORDS.into();
    row["syncedLyrics"] = "[00:00.75]朝の窓\n[00:02.02]It's a wheel".into();
    row
}

fn preview(c: &CoreHandle, track: i64, id: &V) -> V {
    q(
        c,
        json!({"type":"metadata_candidate_preview",
        "target":{"type":"lyrics","track":track},"candidate_id":id}),
    )
}

#[test]
fn preview_reads_the_snapshot_only_and_expires_with_it() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut long = record();
    long["id"] = 74.into();
    long["hasWordSync"] = false.into();
    long["syncedLyrics"] = format!(
        "[00:00]作词：一\n[00:01]{}\n[00:02]二\n[00:03]三\n[00:04]四",
        "灯".repeat(160)
    )
    .into();
    f.http.push(200, &json!([record(), long]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    net(&c, "offline");
    let batch = candidates(&c);
    let hit = &batch["candidates"][0];
    assert_eq!(hit["script"], "mixed");
    assert_eq!(hit["word_synced"], true);
    assert_eq!(hit["line_count"], 2);
    assert_eq!(hit["excerpt"], json!(["朝の窓", "It's a wheel"]));
    let id = &hit["candidate_id"];
    let result = preview(&c, 1, id);
    assert_eq!(
        result["lines"],
        json!([
            {"start_ms":751,"text":"朝の窓"}, {"start_ms":2020,"text":"It's a wheel"}
        ])
    );
    assert_eq!(
        preview(&c, 2, id)["error"]["code"],
        "metadata_candidate_stale"
    );
    let other = &batch["candidates"][1];
    assert_eq!(other["script"], "han");
    assert_eq!(other["word_synced"], false);
    assert_eq!(other["excerpt"], json!(["灯".repeat(80), "二", "三"]));
    let full = preview(&c, 1, &other["candidate_id"]);
    assert_eq!(full["lines"][1]["text"], "灯".repeat(160));
    assert_eq!(full["lines"][4]["text"], "四");
    f.clock.0.fetch_add(600_000, Ordering::Relaxed);
    assert_eq!(
        preview(&c, 1, id)["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(f.http.count(), 1);
    assert!(!f.dir.path().join("lyrics/cache").exists());
}

#[test]
fn native_script_beats_timed_romaji_and_word_offsets_survive_offline_restart() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut roman = record();
    roman["id"] = 11.into();
    roman["duration"] = 182.4.into();
    roman["lyricsfile"] = WORDS
        .replace("朝の", "asa no ")
        .replace('窓', "mado")
        .replace("- text: asa no \n", "- text: 'asa no '\n")
        .into();
    let mut native = record();
    native["albumName"] = "New compilation".into();
    native["lyricsfile"] = WORDS
        .replace("plain: |-", "- text: 風の声\n  start_ms: 4100\nplain: |-")
        .into();
    f.http.push(200, &json!([roman, native]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    ok(
        &c,
        json!({"type":"set_lyrics_offset","track":1,"delay_ms":300}),
    );
    let before = playback(&c)["lyrics"].clone();
    assert_eq!(before["format"], "enhanced_lrc", "{before}");
    let line = &before["lines"][0];
    assert_eq!(line["start_ms"], 1051);
    assert_eq!(line["end_ms"], 2140);
    assert_eq!(before["lines"][1]["end_ms"], 4330);
    assert!(before["lines"][2].get("end_ms").is_none());
    assert_eq!(
        line["words"],
        json!([
            {"start_ms":1051,"text":"朝の"}, {"start_ms":1513,"text":"窓"}
        ])
    );
    assert_eq!(before["lines"][1]["words"][0]["text"], "It's ");
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "offline");
    assert_eq!(before, playback(&c)["lyrics"]);
    assert_eq!(f.http.count(), 1);
}

#[test]
fn malformed_or_unexpected_yaml_falls_back_to_synced_per_row() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let invalid = [
        WORDS.replace("朝の窓", "&name 朝の窓"),
        WORDS.replace("朝の窓", "*name"),
        WORDS.replace("朝の窓", "!!str 朝の窓"),
        WORDS.replace("  words:", "  words: [[[[]]]]"),
        WORDS.replace("start_ms: 1213", "start_ms: 2"),
        WORDS.replace("start_ms: 1213", "start_ms: 2301"),
        WORDS.replace("start_ms: 1213", "start_ms: -2"),
        WORDS.replace("start_ms: 1213", "start_ms: 9999999999999999999999"),
        WORDS.replace("朝の窓", "Different line"),
        WORDS.replace("窓", "<00:01>"),
        WORDS.replace("  words:", "  words:\n    nested:"),
        WORDS.replace("  words:", "  words: !bad"),
        WORDS.replace("version: '1.0'", "version: '9.0'"),
        WORDS.replace("lines:", "lines: []\nlines:"),
        WORDS.replace("  start_ms: 751", "  unexpected: 751"),
        WORDS.replace("  - text: wheel", "  - text: 'wheel"),
        format!("{WORDS}  {}", "x".repeat(1 << 20)),
    ];
    let rows = invalid
        .into_iter()
        .enumerate()
        .map(|(i, yaml)| {
            let mut r = record();
            r["id"] = (i + 1).into();
            r["albumName"] = format!("Collection {i}").into();
            r["syncedLyrics"] = format!("[00:01]Dawn at gate {i}").into();
            r["lyricsfile"] = yaml.into();
            r
        })
        .collect::<Vec<_>>();
    f.http.push(200, &json!(rows).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let hits = batch["candidates"].as_array().unwrap();
    assert_eq!(hits.len(), rows.len());
    assert!(
        hits.iter()
            .all(|h| h["format"] == "lrc" && h["word_synced"] == false)
    );
}

#[test]
fn r47_joint_lyrics_are_display_only_and_never_seed_an_id_lookup() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let old = playback(&c)["lyrics"].clone();
    assert_eq!(old["cached"], true);
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);

    // r47 hashed the display credit without the separate ARTISTS declaration.
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute_batch(
        "UPDATE metadata_cache SET match_version=2;
         INSERT INTO track_tags(track_id,key,value,value_norm)
         VALUES(1,'ARTISTS','Blue Desk','blue desk'),(1,'ARTISTS','Amber','amber');",
    )
    .unwrap();
    let c = f.core();
    net(&c, "offline");
    assert_eq!(playback(&c)["lyrics"], old);
    assert_eq!(f.http.count(), 1);
    net(&c, "unmetered");
    f.http
        .search_row(&GET.replace("Blue Desk & Amber", "Blue Desk"));
    f.http.empty_searches(3);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(matches!(
        f.http.requests.lock().unwrap()[1],
        Endpoint::Search { .. }
    ));
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice");
}

#[test]
fn r47_lyrics_remain_readable_and_refresh_by_id_at_most_once() {
    for (status, response, format, partial) in [
        (200, record(), "enhanced_lrc", false),
        (200, with_pieces(&[2, 1, 1]), "lrc", true),
        (404, V::Null, "lrc", false),
    ] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.http.search_row(GET);
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        c.shutdown_with_result(Duration::from_secs(5)).unwrap();
        drop(c);
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE metadata_cache SET match_version=2", [])
            .unwrap();
        let c = f.core();
        net(&c, "offline");
        assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        assert_eq!(f.http.count(), 1);
        net(&c, "unmetered");
        f.http.push(status, &response.to_string(), None);
        ok(
            &c,
            json!({"type":"play","context":{"type":"tracks","tracks":[1]}}),
        );
        playing_barrier(&c);
        ELAPSED.fetch_add(1000, Ordering::Relaxed);
        wait(|| f.http.count() == 2 && playback(&c)["status"]["job"].is_null());
        assert!(matches!(
            f.http.requests.lock().unwrap()[1],
            Endpoint::ById(73)
        ));
        c.shutdown_with_result(Duration::from_secs(5)).unwrap();
        drop(c);
        let c = f.core();
        net(&c, "unmetered");
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        let lyrics = &playback(&c)["lyrics"];
        assert_eq!(lyrics["format"], format);
        if partial {
            assert_eq!(lyrics["lines"][0]["words"].as_array().unwrap().len(), 2);
            assert!(lyrics["lines"][1].get("words").is_none());
        }
        assert_eq!(f.http.count(), 2);
    }
}

#[test]
fn search_stops_on_matching_alias_and_never_adopts_a_solo_credit() {
    for (credit, expected) in [
        ("林俊杰 (JJ Lin)", "ready"),
        ("林俊杰/孙燕姿", "needs_choice"),
    ] {
        let f = Fixture::new();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute(
            "UPDATE tracks SET title='风声', artist=?1 WHERE id=1",
            [credit],
        )
        .unwrap();
        let c = f.core();
        enable(&c);
        let mut r = record();
        r["trackName"] = "風聲".into();
        r["artistName"] = "林俊傑".into();
        f.http.empty_searches(2);
        f.http.push(200, &json!([r]).to_string(), None);
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(job["outcome"]["report"]["state"], expected, "{job}");
        assert!(matches!(f.http.requests.lock().unwrap().as_slice(),
            [Endpoint::Search{artist_name:b,..},
             Endpoint::Search{artist_name:c,..}, Endpoint::Search{artist_name:d,track_name:t}]
            if b==credit && c=="林俊杰" && d=="林俊傑" && t=="風聲"));
    }
}

#[test]
fn retries_consume_automatic_slots_and_only_manual_search_can_omit_the_artist() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.push(429, "", Some("1".into()));
    f.http.empty_searches(3);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(f.http.count(), 4);
    f.http.empty_searches(3);
    f.http.push(200, SEARCH, None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    assert!(
        requests[..7]
            .iter()
            .all(|r| !matches!(r, Endpoint::Search {artist_name,..} if artist_name.is_empty()))
    );
    assert!(
        matches!(&requests[7], Endpoint::Search{artist_name,track_name}
        if artist_name.is_empty() && track_name=="Paper Wheel")
    );
}

fn with_pieces(counts: &[usize]) -> V {
    use std::fmt::Write;
    let mut yaml = String::from("lines:\n");
    for (i, &pieces) in counts.iter().enumerate() {
        let start = 1000 * (i + 1);
        let text = if pieces == 0 {
            "桥".into()
        } else {
            "灯".repeat(pieces)
        };
        writeln!(yaml, "- text: {text}\n  start_ms: {start}").unwrap();
        if pieces > 0 {
            yaml.push_str("  words:\n");
            for j in 0..pieces {
                writeln!(yaml, "  - text: 灯\n    start_ms: {}", start + j * 100).unwrap();
            }
        }
    }
    let mut row = record();
    row["lyricsfile"] = yaml.into();
    row
}

#[test]
fn only_a_majority_of_multi_piece_lines_earns_word_timing_and_preference() {
    // Match the observed piece/line ratios with invented text. The same
    // total concentrated on a minority must not confer word timing.
    for (pieces, lines, multi, timed) in [
        (259, 35, 35, true),
        (84, 39, 30, true),
        (47, 37, 10, false),
        (68, 56, 12, false),
        (84, 39, 15, false),
        (5, 5, 0, false),
    ] {
        let mut counts = vec![1; lines];
        for i in 0..pieces - lines {
            counts[i % multi] += 1;
        }
        let mut row = with_pieces(&counts);
        // Keep both in the same duration step to isolate timing coverage.
        row["duration"] = 183.4.into();
        let mut rival = record();
        rival["id"] = 74.into();
        rival["duration"] = 182.4.into();
        rival["hasWordSync"] = false.into();
        rival["syncedLyrics"] = "[00:01]窗外绽开一朵云".into();
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        let response = json!([row, rival]).to_string();
        f.http.push(200, &response, None);
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        let result = &playback(&c)["lyrics"];
        assert_eq!(
            result["lines"].as_array().unwrap().len(),
            if timed { lines } else { 1 }
        );
        if timed && multi < lines {
            assert!(result["lines"][multi].get("words").is_none());
        }
        f.http.push(200, &response, None);
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        let batch = candidates(&c);
        let item = batch["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["line_count"] == lines)
            .unwrap();
        assert_eq!(item["word_synced"], timed);
        assert_eq!(item["format"], if timed { "enhanced_lrc" } else { "lrc" });
    }
}

#[test]
fn partial_timing_survives_cache_and_offset_even_at_exactly_half_coverage() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(&with_pieces(&[2, 1, 0, 3]).to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    ok(
        &c,
        json!({"type":"set_lyrics_offset","track":1,"delay_ms":100}),
    );
    let before = playback(&c)["lyrics"].clone();
    assert_eq!(before["format"], "lrc");
    let lines = &before["lines"];
    assert_eq!(lines[0]["words"][1]["start_ms"], 1200);
    assert_eq!(lines[1], json!({"start_ms":2100,"text":"灯"}));
    assert_eq!(lines[2], json!({"start_ms":3100,"text":"桥"}));
    assert_eq!(lines[3]["words"].as_array().unwrap().len(), 3);
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "offline");
    assert_eq!(before, playback(&c)["lyrics"]);
    assert_eq!(f.http.count(), 1);
}

#[test]
fn explicit_artists_turn_adjacent_names_into_a_joint_credit() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute_batch(
        "UPDATE tracks SET artist='林俊杰 JJ Lin' WHERE id=1;
        INSERT INTO track_tags(track_id,key,value,value_norm)
        VALUES(1,'ARTISTS','林俊杰','林俊杰'),(1,'ARTISTS','JJ Lin','jj lin');",
    )
    .unwrap();
    let c = f.core();
    enable(&c);
    f.http
        .search_row(&GET.replace("Blue Desk & Amber", "林俊杰"));
    f.http.empty_searches(3);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
    assert!(
        candidates(&c)["candidates"][0]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("artist_mismatch"))
    );
}

#[test]
fn three_explicit_people_cannot_collapse_to_a_duet() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute_batch(
        "UPDATE tracks SET artist='甲 Alice & 乙' WHERE id=1;
        INSERT INTO track_tags(track_id,key,value,value_norm)
        VALUES(1,'ARTISTS','甲','甲'),(1,'ARTISTS','Alice','alice'),(1,'ARTISTS','乙','乙');",
    )
    .unwrap();
    let c = f.core();
    enable(&c);
    f.http
        .search_row(&GET.replace("Blue Desk & Amber", "甲 & 乙"));
    f.http.empty_searches(3);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
    assert!(
        candidates(&c)["candidates"][0]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("artist_mismatch"))
    );
}

#[test]
fn pin_refresh_only_enriches_identical_text_and_preserves_expiry_on_conflict() {
    for changed in [true, false] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        let mut old = record();
        old["hasWordSync"] = false.into();
        f.http.push(200, &json!([old]).to_string(), None);
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        let batch = candidates(&c);
        let pin = json!({"type":"pin","candidate_id":batch["candidates"][0]["candidate_id"]});
        assert_eq!(choose(&c, &batch, pin)["type"], "ok");
        let before = playback(&c)["lyrics"].clone();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE metadata_cache SET match_version=2", [])
            .unwrap();
        let expiry = || {
            db.query_row("SELECT expires_at_ms FROM metadata_cache", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        let original_expiry = expiry();
        f.clock.0.fetch_add(1234, Ordering::Relaxed);
        let mut next = record();
        if changed {
            next["lyricsfile"] = WORDS.replace("朝の", "雨の").into();
        }
        f.http.push(200, &next.to_string(), None);
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        let after = playback(&c);
        assert_eq!(after["status"]["mode"], "pin");
        if changed {
            assert_eq!(after["lyrics"], before);
            assert_eq!(expiry(), original_expiry);
        } else {
            assert_eq!(after["lyrics"]["format"], "enhanced_lrc");
        }
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        assert_eq!(f.http.count(), 2);
    }
}

#[test]
fn expiry_during_lane_wait_replans_without_sending_the_old_automatic_id() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute(
        "UPDATE metadata_cache SET match_version=2, expires_at_ms=?1",
        [f.clock.unix_ms() + 100],
    )
    .unwrap();
    f.http.search_row(&record().to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(matches!(
        f.http.requests.lock().unwrap().as_slice(),
        [Endpoint::Search { .. }, Endpoint::Search { .. }]
    ));
    assert_eq!(playback(&c)["lyrics"]["format"], "enhanced_lrc");
}

#[test]
fn legacy_enhanced_lrc_with_only_singletons_still_gets_one_upgrade() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut old: V = serde_json::from_str(GET).unwrap();
    old["syncedLyrics"] = "[00:01]<00:01>Morning\n[00:02]<00:02>Night".into();
    f.http.search_row(&old.to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute(
        "UPDATE metadata_cache SET match_version=2, format='enhanced_lrc'",
        [],
    )
    .unwrap();
    f.http.push(200, &record().to_string(), None);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["format"], "enhanced_lrc");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert!(matches!(
        f.http.requests.lock().unwrap().as_slice(),
        [Endpoint::Search { .. }, Endpoint::ById(73)]
    ));
}

#[test]
fn preview_keeps_parallel_translations_and_clamps_unsafe_offsets() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut first: V = serde_json::from_str(GET).unwrap();
    first["syncedLyrics"] =
        "[offset:-9223372036854775808]\n[00:01]Paper boats\n[00:01]纸船\n[00:01]小舟".into();
    let mut second = first.clone();
    second["id"] = 74.into();
    second["syncedLyrics"] = "[00:01]Paper boats\n[00:01]纸做的船".into();
    f.http.push(200, &json!([first, second]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let lines = |i: usize| preview(&c, 1, &batch["candidates"][i]["candidate_id"])["lines"].clone();
    assert_eq!(
        lines(0),
        json!([
            {"start_ms":9007199254740991u64,"text":"Paper boats"},
            {"start_ms":9007199254740991u64,"text":"纸船"},
            {"start_ms":9007199254740991u64,"text":"小舟"}
        ])
    );
    assert_eq!(lines(1)[1]["text"], "纸做的船");
    assert_eq!(f.http.count(), 1);
}

#[test]
fn malformed_yaml_cannot_bypass_limits_through_synced_or_plain_lrc() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut first = record();
    first["lyricsfile"] = "lines: !bad".into();
    let stamps: String = (0..256).map(|i| format!("[{i:02}:01]")).collect();
    let bomb = format!("{stamps}{}", "<00:01>x".repeat(256));
    first["syncedLyrics"] = bomb.clone().into();
    first["plainLyrics"] = "Safe verse".into();
    let mut second = first.clone();
    second["id"] = 74.into();
    second["plainLyrics"] = bomb.into();
    f.http.push(200, &json!([first, second]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    assert_eq!(batch["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(batch["candidates"][0]["excerpt"], json!(["Safe verse"]));
}

#[test]
fn empty_exact_search_retries_short_title_once_and_keeps_artist_credit() {
    for (note, state) in [
        (" (Remastered 2020)", "ready"),
        (" (2019)", "needs_choice"),
        (" [Archive Edition]", "needs_choice"),
        (" (feat. Elm)", "needs_choice"),
    ] {
        let f = Fixture::new();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        let title = format!("Paper Wheel{note}");
        db.execute("UPDATE tracks SET title=?1 WHERE id=1", [&title])
            .unwrap();
        let c = f.core();
        enable(&c);
        f.http.empty_searches(3);
        f.http.push(200, &json!([record()]).to_string(), None);
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(job["outcome"]["report"]["state"], state, "{job}");
        let requests = f.http.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(
            requests[..3]
                .iter()
                .all(|r| matches!(r, Endpoint::Search{track_name,..} if track_name==&title))
        );
        assert!(
            matches!(&requests[3],Endpoint::Search{track_name, artist_name}
            if track_name=="Paper Wheel" && artist_name=="Blue Desk & Amber")
        );
        if state == "needs_choice" {
            assert_eq!(
                candidates(&c)["candidates"][0]["reasons"],
                json!(["title_mismatch"])
            );
        }
    }
}

#[test]
fn merged_row_marks_the_active_or_pinned_copy_even_when_another_id_wins() {
    for pin in [false, true] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        let mut old = record();
        old["hasWordSync"] = false.into();
        old["duration"] = 182.4.into();
        if pin {
            f.http.push(200, &json!([old]).to_string(), None);
            finish(&c, &ok(&c, lookup(1, true))["job"]);
            let batch = candidates(&c);
            assert_eq!(
                choose(
                    &c,
                    &batch,
                    json!({"type":"pin","candidate_id":batch["candidates"][0]["candidate_id"]})
                )["type"],
                "ok"
            );
        } else {
            f.http.search_row(&old.to_string());
            finish(&c, &ok(&c, lookup(1, false))["job"]);
        }
        let mut better = record();
        better["id"] = 74.into();
        better["duration"] = 183.4.into();
        let mut late = old.clone();
        late["id"] = 75.into();
        late["syncedLyrics"] = "[00:04]朝の窓\n[00:06]It's a wheel".into();
        f.http
            .push(200, &json!([old, better, late]).to_string(), None);
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        let batch = candidates(&c);
        let rows = batch["candidates"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{batch}");
        assert_eq!(rows[0]["merged_count"], 2);
        assert_eq!(rows[0]["word_synced"], true);
        assert_eq!(rows[0]["in_use"], true);
        assert_eq!(rows[1]["in_use"], false);
        assert!(rows[1].get("merged_count").is_none());
    }
}

#[test]
fn nonempty_exact_search_preserves_alias_attempts_and_merges_across_batches() {
    let f = Fixture::new();
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let title = "Paper Wheel (2020 Remaster)";
    db.execute("UPDATE tracks SET title=?1 WHERE id=1", [title])
        .unwrap();
    let c = f.core();
    enable(&c);
    let mut row = record();
    row["artistName"] = "Blue Desk".into();
    row["hasWordSync"] = false.into();
    for ids in [&[1, 2][..], &[2, 3], &[4]] {
        let rows: Vec<_> = ids
            .iter()
            .map(|id| {
                row["id"] = (*id).into();
                row.clone()
            })
            .collect();
        f.http.push(200, &json!(rows).to_string(), None);
    }
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let batch = candidates(&c);
    assert_eq!(batch["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(batch["candidates"][0]["merged_count"], 4);
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[..].iter().all(|request| {
        matches!(request, Endpoint::Search { track_name, .. } if track_name == title)
    }));
}

#[test]
fn short_title_manual_search_counts_retries_towards_four_requests() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.push(429, "", Some("1".into()));
    f.http.empty_searches(4);
    let mut request = lookup(1, true);
    request["action"]["terms"] = json!({
        "type":"lyrics", "title":"Paper Wheel (2020 Remaster)", "artist":"Blue Desk & Amber"
    });
    let job = finish(&c, &ok(&c, request)["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "not_found");
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(matches!(&requests[2], Endpoint::Search {track_name, ..} if track_name=="Paper Wheel"));
}

#[test]
fn r48_line_cache_lasts_until_expiry_then_full_search_prefers_word_timing() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute("UPDATE metadata_cache SET match_version=3", [])
        .unwrap();
    let expires: i64 = db
        .query_row(
            "SELECT expires_at_ms FROM metadata_cache WHERE subject='1' AND match_version=3",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let c = f.core();
    net(&c, "unmetered");
    f.clock.0.store(expires - 1, Ordering::Relaxed);
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    assert_eq!(f.http.count(), 1);
    f.clock.0.store(expires, Ordering::Relaxed);
    let mut line = record();
    line["id"] = 1.into();
    line["hasWordSync"] = false.into();
    let mut rows = vec![line; 19];
    rows.push(record());
    f.http.push(200, &json!(rows).to_string(), None);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["format"], "enhanced_lrc");
    assert!(matches!(
        f.http.requests.lock().unwrap().as_slice(),
        [Endpoint::Search { .. }, Endpoint::Search { .. }]
    ));
}

#[test]
fn manual_merge_previews_and_pins_the_word_copy_from_another_album() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut plain = record();
    plain["id"] = 1.into();
    plain["hasWordSync"] = false.into();
    plain["syncedLyrics"] = V::Null;
    plain["plainLyrics"] = "朝の窓\nIt's a wheel".into();
    let mut line = plain.clone();
    line["id"] = 2.into();
    line["syncedLyrics"] = "[00:01]朝の窓\n[00:02]It's a wheel".into();
    let mut words = record();
    words["albumName"] = "Amber Nights".into();
    f.http
        .push(200, &json!([plain, line, words]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let row = &batch["candidates"][0];
    assert_eq!(row["merged_count"], 3);
    assert_eq!(row["album"], "Amber Nights");
    assert_eq!(row["word_synced"], true);
    assert_eq!(
        preview(&c, 1, &row["candidate_id"])["lines"][0]["start_ms"],
        751
    );
    let pin = json!({"type":"pin","candidate_id":row["candidate_id"]});
    assert_eq!(choose(&c, &batch, pin)["type"], "ok");
    assert_eq!(
        playback(&c)["lyrics"]["lines"][0]["words"][1]["start_ms"],
        1213
    );
    assert_eq!(f.http.count(), 1);
}

#[test]
fn year_prefix_can_retrieve_a_candidate_but_cannot_authorize_it() {
    for manual in [false, true] {
        let f = Fixture::new();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute(
            "UPDATE tracks SET title='Paper Wheel 2020 Remaster' WHERE id=1",
            [],
        )
        .unwrap();
        let c = f.core();
        enable(&c);
        f.http.empty_searches(if manual { 2 } else { 3 });
        let mut row = record();
        row["trackName"] = "Paper Wheel 2020".into();
        f.http.search_row(&row.to_string());
        let job = finish(&c, &ok(&c, lookup(1, manual))["job"]);
        assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
        assert!(
            candidates(&c)["candidates"][0]["reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("title_mismatch"))
        );
        let requests = f.http.requests.lock().unwrap();
        assert!(requests.len() <= 4);
        assert!(matches!(&requests[requests.len()-2..], [
            Endpoint::Search { track_name: a, .. }, Endpoint::Search { track_name: b, .. }
        ] if a == "Paper Wheel" && b == "Paper Wheel 2020"));
    }
}

fn plain_record() -> V {
    let mut row: V = serde_json::from_str(GET).unwrap();
    row["syncedLyrics"] = V::Null;
    row["duration"] = 182.4.into();
    row["id"] = 1.into();
    row
}

#[test]
fn failed_plain_refresh_keeps_the_cached_text_and_does_not_retry_after_restart() {
    for expected in ["provider_timeout", "provider_unavailable"] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.http.search_row(&plain_record().to_string());
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE metadata_cache SET match_version=3", [])
            .unwrap();
        let old = playback(&c)["lyrics"].clone();
        assert_eq!(old["format"], "plain");
        if expected == "provider_timeout" {
            *f.http.on_send.lock().unwrap() = Some(Box::new(|| {
                ELAPSED.fetch_add(20_001, Ordering::Relaxed);
            }));
            f.http.search_row(&record().to_string());
        } else {
            f.http.push(500, "", None);
        }
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(job["outcome"]["error"]["code"], expected, "{job}");
        assert_eq!(playback(&c)["lyrics"], old);
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        c.shutdown_with_result(Duration::from_secs(5)).unwrap();
        drop(c);
        // A service cooldown must not be what prevents another request.
        f.clock.0.fetch_add(DAY, Ordering::Relaxed);
        let c = f.core();
        net(&c, "unmetered");
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        assert_eq!(playback(&c)["lyrics"], old);
        assert_eq!(f.http.count(), 2);
    }
}

#[test]
fn active_plain_copy_marks_the_word_result_in_use_across_duration_steps() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut plain = plain_record();
    plain["plainLyrics"] = "朝の窓\nIt's a wheel".into();
    f.http.search_row(&plain.to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["format"], "plain");
    let mut words = record();
    words["duration"] = 184.4.into(); // 2 s off, versus an exact plain copy.
    f.http.push(200, &json!([plain, words]).to_string(), None);
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let rows = batch["candidates"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{batch}");
    assert_eq!(rows[0]["merged_count"], 2);
    assert_eq!(rows[0]["word_synced"], true);
    assert_eq!(rows[0]["in_use"], true);
    assert_eq!(playback(&c)["lyrics"]["format"], "plain");
}

#[test]
fn old_auto_plain_searches_once_on_allowed_play_and_only_upgrades_to_eligible_timing() {
    for (version, response, expected) in [
        (2, json!([plain_record(), record()]), "enhanced_lrc"),
        (3, json!([serde_json::from_str::<V>(GET).unwrap()]), "lrc"),
        (3, json!([]), "plain"),
        (
            3,
            json!([{"id":2,"trackName":"Paper Wheel","artistName":"Other","instrumental":false,
                "duration":182.4,"syncedLyrics":"[00:01]wrong"}]),
            "plain",
        ),
    ] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.http.search_row(&plain_record().to_string());
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE metadata_cache SET match_version=?1", [version])
            .unwrap();
        net(&c, "offline");
        let old = playback(&c)["lyrics"].clone();
        assert_eq!(old["format"], "plain");
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        net(&c, "unmetered");
        assert_eq!(f.http.count(), 1);
        f.http.push(200, &response.to_string(), None);
        ok(
            &c,
            json!({"type":"play","context":{"type":"tracks","tracks":[1]}}),
        );
        playing_barrier(&c);
        ELAPSED.fetch_add(1000, Ordering::Relaxed);
        wait(|| f.http.count() == 2 && playback(&c)["status"]["job"].is_null());
        assert!(matches!(
            f.http.requests.lock().unwrap()[1],
            Endpoint::Search { .. }
        ));
        assert_eq!(playback(&c)["lyrics"]["format"], expected);
        if expected == "plain" {
            assert_eq!(playback(&c)["lyrics"], old);
        }
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        assert_eq!(f.http.count(), 2);
    }
}

#[test]
fn lrclib_null_album_is_absent() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut row = plain_record();
    row["albumName"] = "null".into();
    f.http.search_row(&row.to_string());
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    assert_eq!(batch["candidates"].as_array().unwrap().len(), 1);
    assert!(batch["candidates"][0]["album"].is_null());
}

#[test]
fn old_pinned_plain_is_untouched() {
    for version in [2, 3] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.http.search_row(&plain_record().to_string());
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        let batch = candidates(&c);
        let pin = json!({"type":"pin","candidate_id":batch["candidates"][0]["candidate_id"]});
        assert_eq!(choose(&c, &batch, pin)["type"], "ok");
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE metadata_cache SET match_version=?1", [version])
            .unwrap();
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
        assert_eq!(playback(&c)["lyrics"]["format"], "plain");
        assert_eq!(f.http.count(), 1);
    }
}

#[test]
fn kokia_r49_plain_on_replay_and_restore_auto_both_rerank_across_albums() {
    for restore in [false, true] {
        let f = Fixture::new();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute(
            "UPDATE tracks SET title='ありがとう・・・', artist='KOKIA' WHERE id=1",
            [],
        )
        .unwrap();
        let c = f.core();
        enable(&c);
        let plain = json!({"id":1,"trackName":"ありがとう・・・","artistName":"KOKIA",
            "albumName":"Fold","instrumental":false,"duration":182.4,"plainLyrics":"青い机に星を描く"});
        let mut line = plain.clone();
        line["id"] = 2.into();
        line["trackName"] = "ありがとう･･･".into();
        line["syncedLyrics"] = "[00:01]小さな紙の舟".into();
        let mut word = record();
        word["trackName"] = "ありがとう…".into();
        word["artistName"] = "KOKIA".into();
        word["albumName"] = "Another Sky".into();
        word["duration"] = 182.4.into();
        word["lyricsfile"] = "lines:
- text: 星の切手
  start_ms: 1000
  words:
  - text: 星の
    start_ms: 1000
  - text: 切手
    start_ms: 1500"
            .into();
        word["syncedLyrics"] = "[00:01]星の切手".into();
        word["plainLyrics"] = "星の切手".into();
        f.http.search_row(&plain.to_string());
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        c.shutdown_with_result(Duration::from_secs(5)).unwrap();
        drop(c);
        db.execute("UPDATE metadata_cache SET match_version=3", [])
            .unwrap();
        let c = f.core();
        net(&c, "unmetered");
        assert_eq!(playback(&c)["lyrics"]["format"], "plain");
        let batch = json!([plain, line, word]).to_string();
        if restore {
            // Consume the playback lookup while only the plain copy is available.
            f.http.search_row(&plain.to_string());
        } else {
            f.http.push(200, &batch, None);
        }
        ok(
            &c,
            json!({"type":"play","context":{"type":"tracks","tracks":[1]}}),
        );
        playing_barrier(&c);
        ELAPSED.fetch_add(1000, Ordering::Relaxed);
        wait(|| f.http.count() == 2 && playback(&c)["status"]["job"].is_null());
        if restore {
            assert_eq!(playback(&c)["lyrics"]["format"], "plain");
            f.http.push(200, &batch, None);
            assert_eq!(
                choose(&c, &candidates(&c), json!({"type":"auto"}))["type"],
                "ok"
            );
            wait(|| f.http.count() == 3 && playback(&c)["status"]["job"].is_null());
        }
        let lyrics = &playback(&c)["lyrics"];
        assert_eq!(lyrics["format"], "enhanced_lrc", "{lyrics}");
        assert_eq!(lyrics["lines"][0]["words"][1]["start_ms"], 1500);
        assert!(f.http.requests.lock().unwrap().iter().all(
            |r| matches!(r, Endpoint::Search { track_name, .. } if track_name == "ありがとう・・・")
        ));
        assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    }
}

#[test]
fn local_upgrade_uses_the_matching_line_copy_and_caches_only_that_form() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.sidecar("Little boats on the water\nA lighthouse on the hill");
    let mut hit = record();
    hit["syncedLyrics"] =
        "[00:02]Little boats on the water\n[00:05]A lighthouse on the hill".into();
    f.http.search_row(&hit.to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    assert_eq!(f.http.count(), 1);
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "offline");
    let p = playback(&c);
    assert_eq!(p["lyrics"]["cached"], true);
    assert_eq!(p["lyrics"]["lines"][0]["start_ms"], 2000);
    assert_eq!(p["lyrics"]["format"], "lrc");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    net(&c, "unmetered");
    f.clock.0.fetch_add(31 * DAY, Ordering::Relaxed);
    f.http.search_row(&hit.to_string());
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    assert_eq!(f.http.count(), 2);
}

#[test]
fn matching_words_outrank_a_fallback_and_without_local_text_words_still_win() {
    for local in [true, false] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        let mut alternative = with_pieces(&[2, 2]);
        alternative["id"] = 1.into();
        let mut rows = vec![alternative];
        if local {
            f.sidecar("朝の窓\nIt's a wheel");
            let mut matching = record();
            matching["id"] = 99.into();
            rows.push(matching);
        }
        f.http.push(200, &json!(rows).to_string(), None);
        finish(&c, &ok(&c, lookup(1, false))["job"]);
        let p = playback(&c);
        assert_eq!(p["lyrics"]["format"], "enhanced_lrc");
        assert_eq!(
            p["lyrics"]["lines"][0]["start_ms"],
            if local { 751 } else { 1000 }
        );
    }
}

#[test]
fn pin_keeps_the_local_plain_fact_from_manual_search() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.sidecar("Some other words from a local file");
    f.http.search_row(&record().to_string());
    finish(&c, &ok(&c, lookup(1, true))["job"]);
    let batch = candidates(&c);
    let id = &batch["candidates"][0]["candidate_id"];
    assert_eq!(
        choose(&c, &batch, json!({"type":"pin","candidate_id":id}))["type"],
        "ok"
    );
    let pinned = playback(&c);
    assert_eq!(pinned["lyrics"]["source"], "provider");
    assert_eq!(pinned["status"]["local_plain"], true);
    drop(c);
    let c = f.core();
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    let pinned = playback(&c);
    assert_eq!(pinned["lyrics"]["source"], "provider");
    wait(|| {
        events.try_iter().any(|e| {
            matches!(
                e.event,
                Event::MetadataChanged {
                    target: mpmp_core::contract::MetadataTarget::Lyrics {
                        track: mpmp_core::contract::TrackId(1)
                    },
                    ..
                }
            )
        })
    });
    assert_eq!(playback(&c)["status"]["local_plain"], true);
    assert_eq!(f.http.count(), 1);
    net(&c, "offline");
    ok(&c, json!({"type":"clear_metadata_cache"}));
    let local = playback(&c);
    assert_eq!(local["status"]["mode"], "pin");
    assert_eq!(local["lyrics"]["source"], "file");
    assert_eq!(local["status"]["local_plain"], true);
}
