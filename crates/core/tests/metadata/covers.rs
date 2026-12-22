use super::*;

const BARE: &str = "病名は愛だった";
const TITLE: &str = "病名は愛だった（Cover 鏡音リン ／ 鏡音レン）";
const SINGER: &str = "三无MarBlue";
const ORIGINAL: &str = "鏡音リン ／ 鏡音レン";
const CREDIT: &str = "Neru feat. 鏡音リン, 鏡音レン";
const PLAIN: &str = "朝の窓に紙の舟\n遠くに小さな灯";
const SYNCED: &str = "[00:01]朝の窓に紙の舟\n[00:04]遠くに小さな灯";

fn set_track(f: &Fixture, title: &str) {
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute(
        "UPDATE tracks SET title=?1, artist=?2, duration_ms=232000 WHERE id=1",
        [title, SINGER],
    )
    .unwrap();
}

fn hit(title: &str, artist: &str, seconds: u32) -> V {
    json!({
        "id": 723, "trackName": title, "artistName": artist,
        "duration": seconds, "instrumental": false, "syncedLyrics": SYNCED,
    })
}

fn ensure(c: &CoreHandle) -> V {
    finish(c, &ok(c, lookup(1, false))["job"])["outcome"]["report"]["state"].clone()
}

fn searches(f: &Fixture) -> Vec<(String, String)> {
    f.http
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| match request {
            Endpoint::Search {
                track_name,
                artist_name,
            } => (track_name.clone(), artist_name.clone()),
            other => panic!("unexpected {}", other.path()),
        })
        .collect()
}

#[test]
fn explicit_originals_use_the_bare_title_and_every_credited_singer() {
    for (title, credit, remote_credit) in [
        (TITLE.to_owned(), ORIGINAL, CREDIT),
        (
            format!("{BARE}(Cover: 鏡音リン / 鏡音レン)"),
            "鏡音リン / 鏡音レン",
            CREDIT,
        ),
        (format!("{BARE}［原唱：{ORIGINAL}］"), ORIGINAL, CREDIT),
        (format!("{BARE} [原唱 {ORIGINAL}]"), ORIGINAL, CREDIT),
        (format!("{BARE} — 翻自 {ORIGINAL}"), ORIGINAL, CREDIT),
        (format!("{BARE} - 翻唱 {ORIGINAL}"), ORIGINAL, CREDIT),
        (
            format!("{BARE}（原唱：{ORIGINAL} ／ Amber）"),
            "鏡音リン ／ 鏡音レン ／ Amber",
            "Amber feat. 鏡音レン, 鏡音リン, Studio Elm",
        ),
    ] {
        let f = Fixture::new();
        set_track(&f, &title);
        let c = f.core();
        enable(&c);
        f.http.empty_searches(1);
        f.http
            .search_row(&hit(BARE, remote_credit, 234).to_string());
        assert_eq!(ensure(&c), "ready", "{title}");
        assert_eq!(playback(&c)["lyrics"]["source"], "provider");
        assert_eq!(
            searches(&f),
            [(BARE.into(), credit.into()), (BARE.into(), String::new())]
        );
    }
}

#[test]
fn cover_hits_with_insufficient_evidence_stay_as_candidates() {
    for (local, remote, artist, seconds, count) in [
        (
            TITLE.to_owned(),
            BARE.to_owned(),
            "Neru feat. 鏡音リン",
            232,
            3,
        ),
        (TITLE.to_owned(), BARE.to_owned(), CREDIT, 240, 3),
        (TITLE.to_owned(), format!("{BARE} (Live)"), CREDIT, 232, 3),
        (
            TITLE.to_owned(),
            format!("{BARE} (Cover by Amber)"),
            CREDIT,
            232,
            3,
        ),
        (
            format!("{BARE} (Live) (原唱 {ORIGINAL})"),
            format!("{BARE} (Live)"),
            CREDIT,
            232,
            3,
        ),
        (
            format!("{BARE} (Cover by {CREDIT})"),
            BARE.to_owned(),
            CREDIT,
            232,
            2,
        ),
        (
            format!("{BARE} ({CREDIT} cover)"),
            BARE.to_owned(),
            CREDIT,
            232,
            2,
        ),
        (
            format!("{BARE} 【歌ってみた】"),
            BARE.to_owned(),
            CREDIT,
            232,
            2,
        ),
        (format!("{BARE} - カバー"), BARE.to_owned(), CREDIT, 232, 2),
        (format!("{BARE} (Cover)"), BARE.to_owned(), CREDIT, 232, 2),
    ] {
        let f = Fixture::new();
        set_track(&f, &local);
        let c = f.core();
        enable(&c);
        f.http
            .search_row(&hit(&remote, artist, seconds).to_string());
        f.http.empty_searches(count - 1);
        assert_eq!(ensure(&c), "needs_choice", "{local} / {remote}");
        assert!(playback(&c)["lyrics"].is_null());
        assert_eq!(candidates(&c)["candidates"].as_array().unwrap().len(), 1);
        let requests = searches(&f);
        assert_eq!(requests.len(), count);
        assert_eq!(requests[count - 2].1, "");
        assert_eq!(requests[count - 1], (local, SINGER.into()));
    }
}

#[test]
fn cover_singers_own_entry_is_a_fallback_candidate() {
    let f = Fixture::new();
    set_track(&f, TITLE);
    let c = f.core();
    enable(&c);
    f.http.empty_searches(2);
    f.http.search_row(&hit(TITLE, SINGER, 232).to_string());
    assert_eq!(ensure(&c), "needs_choice");
    assert_eq!(candidates(&c)["candidates"][0]["artist"], SINGER);
    assert_eq!(
        searches(&f),
        [
            (BARE.into(), ORIGINAL.into()),
            (BARE.into(), String::new()),
            (TITLE.into(), SINGER.into()),
        ]
    );
}

#[test]
fn cover_search_stays_within_four_requests_including_retry() {
    let f = Fixture::new();
    set_track(&f, TITLE);
    let c = f.core();
    enable(&c);
    f.http.push(429, "", Some("1".into()));
    f.http.empty_searches(3);
    assert_eq!(ensure(&c), "not_found");
    assert_eq!(
        searches(&f),
        [
            (BARE.into(), ORIGINAL.into()),
            (BARE.into(), ORIGINAL.into()),
            (BARE.into(), String::new()),
            (TITLE.into(), SINGER.into()),
        ]
    );
}

#[test]
fn cover_in_a_real_title_preserves_the_ordinary_lookup() {
    for title in ["Cover Me", "Undercover", "Cover Girl"] {
        let f = Fixture::new();
        set_track(&f, title);
        let c = f.core();
        enable(&c);
        f.http.search_row(&hit(title, SINGER, 232).to_string());
        assert_eq!(ensure(&c), "ready");
        assert_eq!(searches(&f), [(title.into(), SINGER.into())]);
    }
}

#[test]
fn cover_upgrade_requires_the_local_words_to_match() {
    for (words, state, source) in [
        (PLAIN, "ready", "provider"),
        (
            "A different verse in the local copy",
            "needs_choice",
            "file",
        ),
    ] {
        let f = Fixture::new();
        set_track(&f, TITLE);
        f.sidecar(words);
        let c = f.core();
        enable(&c);
        f.http.search_row(&hit(BARE, CREDIT, 232).to_string());
        f.http.empty_searches(2);
        assert_eq!(ensure(&c), state);
        assert_eq!(playback(&c)["lyrics"]["source"], source);
        assert_eq!(playback(&c)["status"]["local_plain"], true);
        assert_eq!(playback(&c)["status"]["state"], state);
        assert_eq!(f.http.count(), if state == "ready" { 1 } else { 3 });
    }
}

#[test]
fn title_only_manual_search_sends_one_request_and_never_adopts() {
    for with_hit in [true, false] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        if with_hit {
            f.http.search_row(&hit(BARE, CREDIT, 232).to_string());
        } else {
            f.http.empty_searches(1);
        }
        let job = ok(
            &c,
            json!({
                "type":"lookup_metadata", "target":{"type":"lyrics","track":3},
                "action":{"type":"search","provider":"lrclib","terms":{
                    "type":"lyrics","title":"Paper (2020 Remaster)","artist":"  ","album":"Fold"
                }},
            }),
        );
        let state = finish(&c, &job["job"])["outcome"]["report"]["state"].clone();
        assert_eq!(
            state,
            if with_hit {
                "needs_choice"
            } else {
                "not_found"
            }
        );
        assert_eq!(
            searches(&f),
            [("Paper (2020 Remaster)".into(), String::new())]
        );
        assert!(q(&c, json!({"type":"playback_lyrics","track":3}))["lyrics"].is_null());
    }
}

#[test]
fn pre_cover_misses_do_not_block_covers_or_invalidate_other_songs() {
    use mpmp_library::{Library, TrackId, metadata::CacheEntry};
    use sha2::{Digest, Sha256};

    let f = Fixture::new();
    set_track(&f, TITLE);
    let lib = Library::open(&f.dir.path().join("library.db")).unwrap();
    for (id, title, artist, duration) in [
        (TrackId(1), TITLE, SINGER, 232_000u64),
        (TrackId(2), "Paper Wheel", "Blue Desk & Amber", 182_400),
    ] {
        let old_input = json!([
            2,
            "1.0.0",
            mpmp_library::normalize(title),
            false,
            mpmp_library::normalize(artist),
            "fold",
            duration,
            [[], [], [], [], [], [], []],
            null
        ]);
        let now = f.clock.unix_ms();
        let entry = CacheEntry {
            key: format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&old_input).unwrap())
            ),
            provider: "lrclib".into(),
            version: "1.0.0".into(),
            match_version: 4,
            status: "not_found".into(),
            remote_id: None,
            score: None,
            format: None,
            raw: None,
            fetched_at_ms: now,
            expires_at_ms: now + 7 * DAY,
        };
        assert!(
            lib.publish_lyrics(
                id,
                lib.metadata_stamp(id).unwrap().unwrap(),
                None,
                Some(entry),
                now
            )
            .unwrap()
        );
    }
    drop(lib);
    let c = f.core();
    enable(&c);
    assert!(ok(&c, lookup(2, false))["job"].is_null());
    f.http.search_row(&hit(BARE, CREDIT, 232).to_string());
    assert_eq!(ensure(&c), "ready");
    assert_eq!(f.http.count(), 1);
}

#[test]
fn other_versions_of_a_cover_include_the_active_copy_and_all_three_searches() {
    let f = Fixture::new();
    set_track(&f, TITLE);
    let c = f.core();
    enable(&c);
    let original = hit(BARE, CREDIT, 232);
    f.http.search_row(&original.to_string());
    assert_eq!(ensure(&c), "ready");

    let mut alternate = hit(BARE, ORIGINAL, 232);
    alternate["id"] = 724.into();
    alternate["syncedLyrics"] = "[00:02]窓に手紙を置く\n[00:04]白い雲が流れる".into();
    let mut cover = hit(TITLE, SINGER, 232);
    cover["id"] = 725.into();
    cover["syncedLyrics"] = "[00:03]白い舟を浮かべる\n[00:05]窓の灯を数える".into();
    f.http.search_row(&original.to_string());
    f.http
        .push(200, &json!([original, alternate]).to_string(), None);
    f.http.search_row(&cover.to_string());

    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice");
    assert_eq!(job["outcome"]["report"]["candidate_count"], 3);
    let batch = candidates(&c);
    let rows = batch["candidates"].as_array().unwrap();
    let active = rows.iter().find(|row| row["artist"] == CREDIT).unwrap();
    assert_eq!(active["in_use"], true);
    assert_eq!(active["reasons"], json!(["manual_search"]));
    assert_eq!(
        rows.iter().find(|row| row["artist"] == ORIGINAL).unwrap()["reasons"],
        json!(["manual_search"])
    );
    assert!(rows.iter().any(|row| row["artist"] == SINGER));
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    assert_eq!(
        searches(&f),
        [
            (BARE.into(), ORIGINAL.into()),
            (BARE.into(), ORIGINAL.into()),
            (BARE.into(), String::new()),
            (TITLE.into(), SINGER.into()),
        ]
    );
}

#[test]
fn manual_candidate_labels_use_the_entered_title_artist_and_album() {
    let cases = [
        (
            TITLE,
            BARE,
            ORIGINAL,
            "Cover Album",
            CREDIT,
            json!(["manual_search"]),
        ),
        (
            TITLE,
            BARE,
            "",
            "Cover Album",
            CREDIT,
            json!(["manual_search"]),
        ),
        (
            TITLE,
            "A new title",
            "Amber",
            "Live at Dawn",
            "Amber",
            json!(["manual_search"]),
        ),
        (
            "An unrelated album track",
            "A new title",
            "Amber",
            "Live at Dawn",
            "Amber",
            json!(["manual_search"]),
        ),
        (
            "An unrelated album track",
            "A new title",
            "",
            "Live at Dawn",
            "Amber",
            json!(["manual_search"]),
        ),
        (
            TITLE,
            BARE,
            "Amber",
            "Cover Album",
            CREDIT,
            json!(["artist_mismatch", "manual_search"]),
        ),
    ];
    for (local, title, artist, album, remote_artist, reasons) in cases {
        let f = Fixture::new();
        set_track(&f, local);
        let c = f.core();
        enable(&c);
        let mut row = hit(title, remote_artist, 232);
        if album == "Live at Dawn" {
            row["albumName"] = album.into();
        }
        f.http.search_row(&row.to_string());
        let mut search = lookup(1, true);
        search["action"]["terms"] =
            json!({"type":"lyrics", "title":title, "artist":artist, "album":album});
        assert_eq!(
            finish(&c, &ok(&c, search)["job"])["outcome"]["report"]["state"],
            "needs_choice"
        );
        assert_eq!(candidates(&c)["candidates"][0]["reasons"], reasons);
        assert!(playback(&c)["lyrics"].is_null());
        assert_eq!(searches(&f), [(title.into(), artist.into())]);
    }
}

#[test]
fn a_cover_album_word_is_redundant_only_on_a_track_with_a_cover_note() {
    for (title, album, artist, state) in [
        (TITLE, "Cover Album", CREDIT, "ready"),
        (TITLE, "翻唱合集", CREDIT, "ready"),
        (TITLE, "カバー集", CREDIT, "ready"),
        (TITLE, "Cover Album (Live)", CREDIT, "needs_choice"),
        (TITLE, "翻唱合集 · 伴奏", CREDIT, "needs_choice"),
        (TITLE, "カバー集 (Remix)", CREDIT, "needs_choice"),
        (BARE, "Cover Album", SINGER, "needs_choice"),
    ] {
        let f = Fixture::new();
        set_track(&f, title);
        let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
        db.execute("UPDATE tracks SET album=?1 WHERE id=1", [album])
            .unwrap();
        let c = f.core();
        enable(&c);
        f.http.search_row(&hit(BARE, artist, 232).to_string());
        f.http.empty_searches(2);
        assert_eq!(ensure(&c), state, "{title} / {album}");
        if state == "ready" {
            assert_eq!(f.http.count(), 1);
            assert_eq!(playback(&c)["lyrics"]["source"], "provider");
        } else {
            assert!(
                candidates(&c)["candidates"][0]["reasons"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("album_conflict")),
                "{title} / {album}"
            );
        }
    }
}
