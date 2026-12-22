use super::*;

const BATCH: &str = include_str!("../../../../test-data/metadata/search-20.json");

#[test]
fn malformed_line_or_word_timestamps_fall_back_per_result() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
    rows.truncate(5);
    for (i, row) in rows.iter_mut().take(3).enumerate() {
        row["plainLyrics"] = format!("Ink on page {i}").into();
    }
    rows[0]["syncedLyrics"] = json!("[00:99]Misplaced minute");
    rows[1]["syncedLyrics"] = json!("[00:02]Fold <00:60.00>the corner");
    rows[2]["syncedLyrics"] = json!("[00:02]A turn\n[00:03.1234]A tear");
    rows[3]["syncedLyrics"] = json!("[01:60]No fallback");
    rows[3]["plainLyrics"] = V::Null;
    rows[4]["syncedLyrics"] = json!("[offset:+10]\n[125:59.999]A long day");
    f.http.push(200, &json!(rows).to_string(), None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 4, "{job}");
    let batch = candidates(&c);
    let hits = batch["candidates"].as_array().unwrap();
    assert_eq!(hits.iter().filter(|h| h["format"] == "plain").count(), 3);
    assert!(
        hits.iter()
            .any(|h| h["album"] == "Fold 5" && h["format"] == "lrc")
    );
    assert!(!hits.iter().any(|h| h["album"] == "Fold 4"));
    f.sidecar("[00:99]Original local interpretation");
    assert_eq!(playback(&c)["lyrics"]["lines"][0]["start_ms"], 99000);
}

#[test]
fn search_keeps_good_siblings_and_ignores_extra_fields() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
    assert_eq!(rows.len(), 20);
    // Approximate the redacted lengths (1890 plain, ~2540 synced and
    // ~6600 YAML characters per complete item) without a huge fixture.
    for (i, row) in rows.iter_mut().enumerate() {
        if row["syncedLyrics"].is_string() {
            // Distinct texts keep every valid fallback observable after merging.
            row["syncedLyrics"] =
                format!("[00:00]Turn {i}\n{}", row["syncedLyrics"].as_str().unwrap()).into();
            for field in ["plainLyrics", "syncedLyrics", "lyricsfile"] {
                row[field] = row[field].as_str().unwrap().repeat(54).into();
            }
        }
    }
    let body = serde_json::to_string(&rows).unwrap();
    assert!((210_000..250_000).contains(&body.len()));
    f.http.push(200, &body, None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 19, "{job}");
    let batch = candidates(&c);
    let hits = batch["candidates"].as_array().unwrap();
    assert_eq!(hits.len(), 19);
    assert!(
        hits.iter()
            .all(|h| h["format"] == "lrc" && h["album"] != "Fold 13")
    );
    assert!(!batch.to_string().contains("lyricsfile"));

    // A one-character lyric can also be legitimate. Never filter by length.
    rows[12]["plainLyrics"] = json!("风");
    f.http
        .push(200, &serde_json::to_string(&rows).unwrap(), None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 20, "{job}");

    let mut get = rows.remove(0);
    get["duration"] = json!(182.475);
    get["albumName"] = json!("Fold");
    get["name"] = json!("Ignored alias");
    f.http.search_row(&get.to_string());
    let job = finish(&c, &ok(&c, lookup(2, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
    assert_eq!(f.http.count(), 3);
}

#[test]
fn broken_search_rows_never_create_a_negative_cache_entry() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
    for body in [
        json!([rows[12], null, {"id":"bad"}]).to_string(),
        serde_json::to_string(&vec![&rows[0]; 21]).unwrap(),
        format!("[{},", rows[0]),
    ] {
        f.http.push(200, &body, None);
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(
            job["outcome"]["error"]["code"], "provider_bad_response",
            "{job}"
        );
    }
    f.http.search_row(GET);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
    f.http
        .push(200, &json!([null, {"id":"bad"}, rows[0]]).to_string(), None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 1, "{job}");
}

#[test]
fn old_cached_invalid_time_is_refetched_by_id_and_falls_back_to_plain() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let old = "[00:99]A lost tick";
    let digest = format!("{:x}", Sha256::digest(old.as_bytes()));
    fs::write(
        f.dir
            .path()
            .join("lyrics/cache")
            .join(format!("{digest}.txt")),
        old,
    )
    .unwrap();
    let conn = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    assert_eq!(
        conn.execute(
            "UPDATE metadata_cache SET asset_hash=?1 WHERE subject='1'",
            [digest]
        )
        .unwrap(),
        1
    );
    assert!(playback(&c)["lyrics"].is_null());
    f.http.push(200, &GET.replace("00:01.00", "00:99.00"), None);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
    assert!(matches!(
        f.http.requests.lock().unwrap()[1],
        Endpoint::ById(73)
    ));
    assert_eq!(playback(&c)["lyrics"]["format"], "plain");
}

#[test]
fn search_rows_share_the_expanded_line_budget() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    // Each upload is tiny on the wire, but expands to 4096 lines before
    // equal timestamps are merged. A fifth such item exceeds the batch cap.
    let stamps: String = (0..256).map(|i| format!("[{i:02}:01]")).collect();
    let rows = (1..=5)
        .map(|id| {
            let mut row: V = serde_json::from_str(GET).unwrap();
            row["id"] = id.into();
            row["syncedLyrics"] = format!("{stamps}Cloud {id}\n").repeat(16).into();
            row["plainLyrics"] = V::Null;
            row
        })
        .collect::<Vec<_>>();
    f.http.push(200, &json!(rows).to_string(), None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 4, "{job}");
}

#[test]
fn full_raw_page_reserves_duration_get_even_with_a_broken_row_and_a_retry() {
    for retry in [false, true] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        if retry {
            f.http.push(429, "", Some("1".into()));
        }
        // Twenty records, one malformed, all others outside the duration gate.
        f.http.push(200, BATCH, None);
        f.http.empty_searches(if retry { 1 } else { 2 });
        f.http
            .push(200, &GET.replace("Fold", "Another Album"), None);
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
        let requests = f.http.requests.lock().unwrap();
        assert!(matches!(requests.as_slice(), [
            Endpoint::Search { track_name: t, artist_name: a },
            Endpoint::Search { .. }, Endpoint::Search { .. },
            Endpoint::Get { track_name, artist_name, album_name: None, duration: Some(182) }
        ] if t == "Paper Wheel" && a == "Blue Desk & Amber"
            && t == track_name && a == artist_name));
    }
}

#[test]
fn exact_miss_keeps_weak_candidates_and_search_404_is_not_a_negative_hit() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.push(404, "", None);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["error"]["code"], "provider_unavailable");
    f.http.empty_searches(1);
    let mut rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
    rows[0]["duration"] = 185.into();
    f.http.push(200, &json!(rows).to_string(), None);
    f.http.empty_searches(1);
    f.http.push(404, "", None);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
    assert_eq!(job["outcome"]["report"]["candidate_count"], 1);
    assert!(matches!(
        f.http.requests.lock().unwrap().last(),
        Some(Endpoint::Get { .. })
    ));
}

#[test]
fn no_exact_lookup_for_short_page_missing_duration_or_manual_search() {
    for (size, duration, manual) in [(19, 182400, false), (20, 0, false), (20, 182400, true)] {
        let f = Fixture::new();
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE tracks SET duration_ms=?1 WHERE id=1", [duration])
            .unwrap();
        let c = f.core();
        enable(&c);
        let mut rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
        rows.truncate(size);
        f.http.push(200, &json!(rows).to_string(), None);
        f.http.empty_searches(2);
        let job = finish(&c, &ok(&c, lookup(1, manual))["job"]);
        assert_eq!(job["state"], "completed", "{job}");
        let requests = f.http.requests.lock().unwrap();
        assert_eq!(requests.len(), if manual { 1 } else { 3 });
        assert!(
            requests
                .iter()
                .all(|r| matches!(r, Endpoint::Search { .. }))
        );
    }
}

#[test]
fn full_page_with_credible_instrumental_and_lyrics_requires_choice_immediately() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let mut rows: Vec<V> = serde_json::from_str(BATCH).unwrap();
    rows[0] = serde_json::from_str(GET).unwrap();
    rows[1] = json!({"id":1, "trackName":"Paper Wheel", "artistName":"Blue Desk & Amber",
                     "duration":182.4, "instrumental":true});
    f.http.push(200, &json!(rows).to_string(), None);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
    let batch = candidates(&c);
    let candidates = batch["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["reasons"], json!(["ambiguous"]));
    assert_ne!(candidates[0]["instrumental"], candidates[1]["instrumental"]);
    assert_eq!(f.http.count(), 1);
}
