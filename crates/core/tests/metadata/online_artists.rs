use super::*;
use artist_images::{MBID, library, scan, tag_song};

const PHOTO: &[u8] = include_bytes!("../../../../test-data/metadata/artist-square.png");
const NAME: &str = "A & B";

fn target(view: &str, name: &str) -> V {
    json!({"type":"artist_image","view":view,"name":name})
}

fn page(c: &CoreHandle, view: &str, name: &str) -> V {
    q(c, target(view, name))
}

fn action(c: &CoreHandle, view: &str, name: &str, action: V) -> V {
    cmd(
        c,
        json!({"type":"lookup_metadata","target":target(view,name),"action":action}),
    )
}

fn enable_artist(c: &CoreHandle) {
    assert_eq!(set_audio_key(c, INVENTED_CREDENTIAL)["type"], "ok");
    ok(
        c,
        json!({"type":"set_metadata_provider","provider":"theaudiodb","enabled":true}),
    );
    ok(
        c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    net(c, "unmetered");
}

fn artist(id: &str, name: &str) -> V {
    json!({
        "id":id, "name":name,"type":"Group","area":{"name":"France"},
        "life-span":{"begin":"1991"}, "disambiguation":"duo"
    })
}

fn push_json(http: &MockHttp, body: V) {
    http.push(200, &body.to_string(), None);
}

fn push_photo(http: &MockHttp) {
    http.replies.lock().unwrap().push_back(Some(Response {
        status: 200,
        content_type: "application/octet-stream".into(),
        retry_after: None,
        chunks: vec![PHOTO.to_vec()],
    }));
}

fn run(c: &CoreHandle, view: &str, name: &str, request: V) -> V {
    let receipt = action(c, view, name, request);
    assert_eq!(receipt["type"], "ok", "{receipt}");
    finish(c, &receipt["job"])
}

#[test]
fn two_album_pages_ambiguity_and_manual_person_image_preview_and_pin() {
    let f = Fixture::new();
    let other = "f2345678-9abc-4def-8123-456789abcdef";
    for song in 1..=3 {
        tag_song(&f, song, NAME, "離別 (Deluxe Edition)", true, None);
    }
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let people = json!({"count":2,"artists":[artist(MBID,NAME),artist(other,NAME)]});
    push_json(&f.http, people.clone());
    push_json(
        &f.http,
        json!({"release-group-count":101,"release-groups":[{"title":"Greatest Hits"}]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"离别 [2011 Remaster]"}]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":101,"release-groups":[{"title":"离别"}]}),
    );
    assert_eq!(
        run(&c, "person", NAME, json!({"type":"ensure"}))["state"],
        "completed"
    );
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "needs_choice");
    assert!(matches!(&f.http.requests.lock().unwrap()[..],
        [Endpoint::MbSearch(name), Endpoint::MbReleaseGroups{offset:0,..},
            Endpoint::MbReleaseGroups{offset:0,..}, Endpoint::MbReleaseGroups{offset:100,..}]
        if name == NAME));
    push_json(&f.http, people);
    run(
        &c,
        "person",
        NAME,
        json!({"type":"search","provider":"theaudiodb","terms":{"type":"artist","name":NAME}}),
    );
    let candidate_query = json!({"type":"metadata_candidates","target":target("person",NAME)});
    let people = q(&c, candidate_query.clone());
    assert_eq!(people["candidates"][0]["kind"], "Group");
    assert_eq!(
        people["candidates"][0]["matched_albums"],
        json!(["離別 (Deluxe Edition)"])
    );
    let person = &people["candidates"][0]["candidate_id"];
    let pin = |revision: &V, id: &V| {
        json!({"type":"set_metadata_choice","target":target("person",NAME),
        "expected_revision":revision,"choice":{"type":"pin","candidate_id":id}})
    };
    ok(&c, pin(&people["revision"], person));
    assert_eq!(page(&c, "person", NAME)["status"]["mode"], "pin");
    let selected_id = people["candidates"][0]["mbid"].as_str().unwrap();
    assert_eq!(selected_id, MBID);
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    run(
        &c,
        "person",
        NAME,
        json!({"type":"images","candidate_id":null}),
    );
    let images = q(&c, candidate_query.clone());
    assert_eq!(images["candidates"][0]["type"], "image", "{images}");
    let candidate = &images["candidates"][0]["candidate_id"];
    push_photo(&f.http);
    run(
        &c,
        "person",
        NAME,
        json!({"type":"preview","candidate_id":candidate}),
    );
    let preview = q(&c, candidate_query);
    let revision = preview["candidates"][0]["preview_revision"]
        .as_str()
        .unwrap();
    assert!(c.artist_image(revision, 256).unwrap().is_some());
    push_photo(&f.http);
    let receipt = ok(&c, pin(&preview["revision"], candidate));
    assert_eq!(finish(&c, &receipt["job"])["state"], "completed");
    let pinned = page(&c, "person", NAME);
    assert_eq!(pinned["image"]["type"], "photo", "{pinned}");
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let path: String = sql
        .query_row(
            "SELECT file_title FROM metadata_choice WHERE kind='artist_image' AND mode='pin'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(path, "/images/media/artist/thumb/invented.jpg");
    let count = f.http.count();
    let pinned_bytes = c
        .artist_image(pinned["image"]["revision"].as_str().unwrap(), 256)
        .unwrap()
        .unwrap()
        .data;
    f.clock.0.fetch_add(31 * DAY, Ordering::Relaxed);
    assert_eq!(
        action(&c, "person", NAME, json!({"type":"ensure"}))["changed"],
        false
    );
    set_source(&c, "theaudiodb", false);
    let offline = page(&c, "person", NAME);
    assert_eq!(
        offline["image"]["attribution"],
        pinned["image"]["attribution"]
    );
    assert_eq!(
        c.artist_image(offline["image"]["revision"].as_str().unwrap(), 256)
            .unwrap()
            .unwrap()
            .data,
        pinned_bytes
    );
    assert_eq!(f.http.count(), count);

    ok(
        &c,
        json!({"type":"set_metadata_choice","target":target("person",NAME),
        "expected_revision":offline["status"]["revision"],"choice":{"type":"review"}}),
    );
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
}

#[test]
fn delayed_artist_request_does_not_block_lyrics_and_cancel_stops_the_artist_pipeline() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Album", true, Some(MBID));
    let _lib = library(&f);
    let c = f.core();
    enable(&c);
    enable_artist(&c);
    f.http.replies.lock().unwrap().push_back(None);
    let pending = action(&c, "person", NAME, json!({"type":"ensure"}));
    wait(|| f.http.count() == 1);
    f.http.search_row(GET);
    let lyric = ok(
        &c,
        json!({"type":"lookup_metadata","target":{"type":"lyrics","track":2},
        "action":{"type":"search","provider":"lrclib","terms":{"type":"lyrics",
            "title":"Paper Wheel","artist":"Blue Desk & Amber"}}}),
    );
    assert_eq!(finish(&c, &lyric["job"])["state"], "completed");
    ok(
        &c,
        json!({"type":"play","context":{"type":"tracks","tracks":[2,3]}}),
    );
    playing_barrier(&c);
    ok(&c, json!({"type":"next"}));
    assert_eq!(
        q(&c, json!({"type":"job","job":pending["job"]}))["job"]["state"],
        "running"
    );
    ok(&c, json!({"type":"cancel_metadata","job":pending["job"]}));
    assert_eq!(finish(&c, &pending["job"])["state"], "cancelled");
    assert_eq!(f.http.count(), 2);

    ok(&c, json!({"type":"stop"}));
    f.http.replies.lock().unwrap().push_back(None);
    let pending = action(&c, "person", NAME, json!({"type":"ensure"}));
    wait(|| f.http.count() == 3);
    ok(&c, json!({"type":"release_root","root":1}));
    assert_eq!(finish(&c, &pending["job"])["state"], "cancelled");
    assert_eq!(f.http.count(), 3);
}

#[test]
fn corroborated_exact_alias_reuses_the_identity_and_photo_across_views() {
    let f = Fixture::new();
    let alias = "Other name of the duo";
    tag_song(&f, 1, NAME, "Distinct Album", true, None);
    tag_song(&f, 2, alias, "Distinct Album", true, None);
    tag_song(&f, 3, NAME, "Distinct Album", true, None);
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let mut details = artist(MBID, NAME);
    details["aliases"] = json!([{"name":alias}]);
    push_json(&f.http, json!({"count":1,"artists":[details.clone()]}));
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Distinct Album"}]}),
    );
    push_json(&f.http, details);
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    let ensure = json!({"type":"ensure"});
    assert_eq!(
        run(&c, "person", NAME, ensure.clone())["state"],
        "completed"
    );
    assert_eq!(
        run(&c, "album_group", alias, ensure.clone())["state"],
        "completed"
    );
    assert_eq!(page(&c, "album_group", alias)["image"]["type"], "photo");
    assert_eq!(f.http.count(), 5);

    tag_song(
        &f,
        3,
        NAME,
        "Distinct Album",
        true,
        Some("f2345678-9abc-4def-8123-456789abcdef"),
    );
    scan(&lib);
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
    assert_eq!(page(&c, "album_group", alias)["image"]["type"], "photo");
    assert_eq!(f.http.count(), 5);
}

#[test]
fn incomplete_search_and_one_namesakes_weak_title_do_not_bind() {
    let f = Fixture::new();
    let other = "f2345678-9abc-4def-8123-456789abcdef";
    for song in 1..=3 {
        tag_song(&f, song, NAME, "Distinct Concert", true, None);
    }
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let request = json!({"type":"ensure"});
    push_json(&f.http, json!({"count":101,"artists":[artist(MBID,NAME)]}));
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Distinct Concert"}]}),
    );
    run(&c, "person", NAME, request.clone());
    assert_eq!(f.http.count(), 2);
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "needs_choice");
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", NAME)}),
    );
    assert_eq!(
        rows["candidates"][0]["matched_albums"],
        json!(["Distinct Concert"])
    );

    tag_song(&f, 3, NAME, "Other Local Music", true, None);
    scan(&lib);
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(MBID,NAME),artist(other,NAME)]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Distinct Concert"}]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Another Recording"}]}),
    );
    run(&c, "person", NAME, request);
    assert_eq!(f.http.count(), 5);
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
}

#[test]
fn pending_tags_block_ensure_and_a_merged_identity_is_remembered() {
    let f = Fixture::new();
    let canonical = "f2345678-9abc-4def-8123-456789abcdef";
    for song in 1..=3 {
        tag_song(&f, song, NAME, "A distinctive album", true, Some(MBID));
    }
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    sql.execute("UPDATE tracks SET tags_pending=1", []).unwrap();
    let ensure = json!({"type":"ensure"});
    assert_eq!(action(&c, "person", NAME, ensure.clone())["changed"], false);
    assert_eq!(f.http.count(), 0);
    assert_eq!(
        q(
            &c,
            json!({"type":"metadata_status","target":target("person",NAME)})
        )["status"]["state"],
        "idle"
    );
    sql.execute("UPDATE tracks SET tags_pending=0", []).unwrap();
    push_json(&f.http, artist(canonical, NAME));
    push_json(&f.http, audiodb_artist(canonical));
    push_photo(&f.http);
    assert_eq!(
        run(&c, "person", NAME, ensure.clone())["state"],
        "completed"
    );
    assert_eq!(
        lib.artist_canonical_id(MBID).unwrap().as_deref(),
        Some(canonical)
    );
    assert_eq!(run(&c, "album_group", NAME, ensure)["state"], "completed");
    assert_eq!(f.http.count(), 3);
    let photo = page(&c, "person", NAME);
    let cover = c
        .artist_album_cover(mpmp_core::contract::ArtistView::Person, NAME.into())
        .unwrap();
    let cover = serde_json::to_value(cover).unwrap();
    assert_eq!(cover["image"]["type"], "album_cover");
    assert!(
        c.artist_image(cover["image"]["revision"].as_str().unwrap(), 128)
            .unwrap()
            .is_some()
    );
    ok(
        &c,
        json!({"type":"set_metadata_choice","target":target("person",NAME),
        "expected_revision":photo["status"]["revision"],"choice":{"type":"review"}}),
    );
    assert_eq!(
        page(&c, "album_group", NAME)["image"]["type"],
        "album_cover"
    );
}

#[test]
fn fixed_cover_allows_search_and_keeps_people_when_they_have_no_images() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Album", true, None);
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let state = page(&c, "person", NAME);
    ok(
        &c,
        json!({"type":"set_metadata_choice","target":target("person",NAME),
        "expected_revision":state["status"]["revision"],
        "choice":{"type":"album_cover","album_key":state["image"]["album_key"]}}),
    );
    assert_eq!(
        action(&c, "person", NAME, json!({"type":"ensure"}))["changed"],
        false
    );
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
    push_groups(&f.http, &[]);
    run(
        &c,
        "person",
        NAME,
        json!({"type":"search","provider":"theaudiodb"}),
    );
    let candidates = json!({"type":"metadata_candidates","target":target("person",NAME)});
    let original = q(&c, candidates.clone());
    let id = &original["candidates"][0]["candidate_id"];
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, json!({"artists":null}));
    run(
        &c,
        "person",
        NAME,
        json!({"type":"images","candidate_id":id}),
    );
    let current = q(&c, candidates);
    assert_eq!(current["candidates"], original["candidates"]);
    assert_eq!(page(&c, "person", NAME)["status"]["mode"], "album_cover");
    ok(
        &c,
        json!({"type":"set_metadata_choice","target":target("person",NAME),
        "expected_revision":current["revision"],"choice":{"type":"pin","candidate_id":id}}),
    );
    assert_eq!(page(&c, "person", NAME)["status"]["mode"], "pin");
}

struct BusyBrainz {
    clock: Arc<FakeClock>,
    starts: Mutex<Vec<Instant>>,
}

impl Transport for BusyBrainz {
    fn get<'a>(
        &'a self,
        request: Endpoint,
        _: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response> {
        Box::pin(async move {
            if matches!(
                request,
                Endpoint::MbSearch(_) | Endpoint::MbArtist(_) | Endpoint::MbReleaseGroups { .. }
            ) {
                let mut starts = self.starts.lock().unwrap();
                // Three consecutive busy answers followed by six successes.
                let busy = starts.len() % 9 < 3;
                starts.push(self.clock.now());
                if busy {
                    return Ok(Response {
                        status: if starts.len().is_multiple_of(2) {
                            429
                        } else {
                            503
                        },
                        retry_after: Some("1".into()),
                        content_type: "text/plain".into(),
                        chunks: vec![],
                    });
                }
            }
            let uuid = |index: u32| format!("12345678-9abc-4def-8123-{index:012}");
            let json_response = match request {
                Endpoint::MbSearch(name) => {
                    let index = name.strip_prefix("Busy Artist ").unwrap().parse().unwrap();
                    json!({"count": 101, "artists": [
                        artist(&uuid(index), &name),
                        artist(&uuid(1000), "An inexact result"),
                        artist(&uuid(1001), "Another inexact result")
                    ]})
                }
                Endpoint::MbReleaseGroups { offset: 0, .. } => {
                    json!({"release-group-count":1,"release-groups":[
                        {"title":"Distinct Studio Album","first-release-date":"2002-09-15"}
                    ]})
                }
                Endpoint::MbArtist(id) => {
                    let index: u32 = id.rsplit_once('-').unwrap().1.parse().unwrap();
                    artist(&id, &format!("Busy Artist {index}"))
                }
                Endpoint::AudioDbArtist { mbid, .. } => audiodb_artist(&mbid),
                Endpoint::AudioDbMedia(_) => {
                    return Ok(Response {
                        status: 200,
                        retry_after: None,
                        content_type: "image/png".into(),
                        chunks: vec![PHOTO.to_vec()],
                    });
                }
                other => panic!("unexpected endpoint {}", other.path()),
            };
            Ok(Response {
                status: 200,
                retry_after: None,
                content_type: "application/json".into(),
                chunks: vec![serde_json::to_vec(&json_response).unwrap()],
            })
        })
    }
}

#[test]
fn bursts_of_musicbrainz_busy_responses_keep_the_service_paced_for_100_artists() {
    let f = Fixture::new();
    for index in 1..=100 {
        if index > 3 {
            fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../engine/tests/fixtures/sine44_a.flac"),
                f.dir
                    .path()
                    .join("music")
                    .join(format!("private{index}.flac")),
            )
            .unwrap();
        }
        artist_images::tag_song_with_year(
            &f,
            index,
            &format!("Busy Artist {index}"),
            "Distinct Studio Album",
            true,
            None,
            Some(2002),
        );
    }
    let lib = library(&f);
    let server = Arc::new(BusyBrainz {
        clock: f.clock.clone(),
        starts: Mutex::default(),
    });
    let c = f.core_with_transport(f.dir.path(), server.clone());
    enable_artist(&c);
    for index in 1..=100 {
        let name = format!("Busy Artist {index}");
        let done = run(&c, "person", &name, json!({"type":"ensure"}));
        assert_eq!(done["state"], "completed", "{name}: {done}");
        assert_eq!(
            page(&c, "person", &name)["image"]["type"],
            "photo",
            "{name}"
        );
    }
    let starts = server.starts.lock().unwrap();
    assert_eq!(
        starts.len(),
        450,
        "300 useful responses and 150 busy responses"
    );
    assert!(
        starts
            .windows(2)
            .all(|pair| pair[1] - pair[0] >= Duration::from_millis(1100))
    );
    assert_eq!(lib.metadata_backoff("musicbrainz").unwrap(), (0, 0));
}

#[test]
fn exhausted_musicbrainz_short_retries_leave_a_retryable_job_and_resume() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Concert", true, None);
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
    for _ in 0..6 {
        f.http.push(503, "busy", Some("1".into()));
    }
    let ensure = json!({"type":"ensure"});
    let done = run(&c, "person", NAME, ensure.clone());
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(
        done["outcome"]["error"]["code"], "provider_rate_limited",
        "{done}"
    );
    assert_eq!(done["outcome"]["error"]["details"]["retryable"], true);
    assert!(
        done["outcome"]["error"]["details"]["retry_at_ms"]
            .as_i64()
            .unwrap()
            >= f.clock.unix_ms() + 5000
    );
    assert_eq!(lib.metadata_backoff("musicbrainz").unwrap().0, 1);
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Distinct Concert"}]}),
    );
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(run(&c, "person", NAME, ensure)["state"], "completed");
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "photo");
    assert_eq!(
        f.http.count(),
        11,
        "second job resumes without another search"
    );
    assert_eq!(lib.metadata_backoff("musicbrainz").unwrap(), (0, 0));
}

#[test]
fn two_albums_can_bind_an_incomplete_search_with_more_than_eight_namesakes() {
    let f = Fixture::new();
    artist_images::tag_song_with_year(&f, 1, NAME, "Bright Water", true, None, Some(1998));
    tag_song(&f, 2, NAME, "Night Echoes (Deluxe Edition)", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let mut hits = vec![artist(MBID, NAME)];
    for n in 1..=8 {
        hits.push(artist(&format!("12345678-9abc-4def-8123-{n:012}"), NAME));
    }
    push_json(&f.http, json!({"count":2000,"artists":hits}));
    push_json(
        &f.http,
        json!({"release-group-count":2,"release-groups":[
            {"title":"Bright Water","first-release-date":"1999-01-01"},
            {"title":"Night Echoes"}
        ]}),
    );
    for _ in 1..8 {
        push_json(
            &f.http,
            json!({"release-group-count":200,"release-groups":[
                {"title":"Unrelated Release"}
            ]}),
        );
    }
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(
        run(&c, "person", NAME, json!({"type":"ensure"}))["state"],
        "completed"
    );
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "photo");
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 12);
    assert!(
        requests[1..9]
            .iter()
            .all(|request| matches!(request, Endpoint::MbReleaseGroups { offset: 0, .. }))
    );
}

#[test]
fn an_exact_alias_in_the_ranked_tail_prevents_a_single_year_binding() {
    let f = Fixture::new();
    artist_images::tag_song_with_year(
        &f,
        1,
        NAME,
        "Bright Water (Deluxe Edition)",
        true,
        None,
        Some(1998),
    );
    tag_song(&f, 2, NAME, "Night Echoes", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let other = "f2345678-9abc-4def-8123-456789abcdef";
    let mut alias = artist(other, "Another Artist");
    alias["aliases"] = json!([{"name": NAME}]);
    push_json(
        &f.http,
        json!({"count":101,"artists":[artist(MBID, NAME), alias]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[
            {"title":"Bright Water","first-release-date":"1999-01-01"}
        ]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":0,"release-groups":[]}),
    );
    assert_eq!(
        run(&c, "person", NAME, json!({"type":"ensure"}))["state"],
        "completed"
    );
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "needs_choice");
    assert_eq!(f.http.count(), 3);
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", NAME)}),
    );
    assert_eq!(
        rows["candidates"][0]["matched_albums"],
        json!(["Bright Water (Deluxe Edition)"])
    );
    assert!(rows["candidates"][1].get("matched_albums").is_none());
}

fn check_independent_titles() {
    for (titles, timed, expected) in [
        (["Vol. 1", "Vol. 2"], false, false),
        (["Orchard, Vol. 1", "Orchard, Vol. 2"], false, false),
        (["Stories Part I", "Stories Part II"], false, false),
        (["Stay", "Stay (Remixes)"], false, false),
        (["浪漫と算盤 LDN ver.", "浪漫と算盤 TYO ver."], false, false),
        (["Stay Live", "Stay EP"], false, false),
        (["21", "25"], false, false),
        (["+", "×"], false, false),
        (["21", "25"], true, true),
        (["×", "÷"], true, true),
        (["Ten Springs", "Other Rivers"], false, true),
    ] {
        let f = Fixture::new();
        for (i, title) in titles.iter().enumerate() {
            artist_images::tag_song_with_year(
                &f,
                i as u32 + 1,
                NAME,
                title,
                true,
                None,
                timed.then_some(2011 + i as i32 * 4),
            );
        }
        let lib = library(&f);
        let c = f.core();
        enable_artist(&c);
        push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
        if titles != ["Vol. 1", "Vol. 2"] && (timed || !matches!(titles, ["21", "25"] | ["+", "×"]))
        {
            push_json(
                &f.http,
                json!({"release-group-count":2,"release-groups":[
                    {"title":titles[0],"first-release-date":"2011-01-01"},
                    {"title":titles[1],"first-release-date":"2015-01-01"},
                ]}),
            );
        }
        if expected {
            push_json(&f.http, artist(MBID, NAME));
            push_json(&f.http, audiodb_artist(MBID));
            push_photo(&f.http);
        }
        assert_eq!(
            run(&c, "person", NAME, json!({"type":"ensure"}))["state"],
            "completed",
            "{titles:?}"
        );
        assert_eq!(
            page(&c, "person", NAME)["image"]["type"] == "photo",
            expected,
            "{titles:?}"
        );
        assert!(f.http.replies.lock().unwrap().is_empty(), "{titles:?}");
        if !expected {
            assert!(
                lib.read_artist_identity(MBID, f.clock.unix_ms())
                    .unwrap()
                    .is_none(),
                "{titles:?}"
            );
        }
    }
}

#[test]
fn corroboration_counts_independent_works_and_requires_years_for_bare_titles() {
    check_independent_titles();
}

#[test]
fn a_malformed_search_row_preserves_candidates_without_weak_binding() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Concert", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let other = "f2345678-9abc-4def-8123-456789abcdef";
    push_json(
        &f.http,
        json!({"count":3,"artists":[
            artist(MBID, NAME), artist(other, &"a".repeat(513)), artist(other, "Bad name\n")
        ]}),
    );
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Distinct Concert"}]}),
    );
    assert_eq!(
        run(&c, "person", NAME, json!({"type":"ensure"}))["state"],
        "completed"
    );
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", NAME)}),
    );
    assert_eq!(rows["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(rows["candidates"][0]["mbid"], MBID);
    assert_eq!(
        rows["candidates"][0]["matched_albums"],
        json!(["Distinct Concert"])
    );
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "needs_choice");
    assert_eq!(f.http.count(), 2);
}

fn choose_artist(c: &CoreHandle, choice: V) {
    let current = page(c, "person", NAME);
    ok(
        c,
        json!({"type":"set_metadata_choice","target":target("person", NAME),
        "expected_revision":current["status"]["revision"],"choice":choice}),
    );
}

fn search_and_pin_person(c: &CoreHandle, http: &MockHttp, mbid: &str) {
    push_json(http, json!({"count":1,"artists":[artist(mbid,NAME)]}));
    push_groups(http, &[]);
    run(
        c,
        "person",
        NAME,
        json!({"type":"search","provider":"theaudiodb",
        "terms":{"type":"artist","name":NAME}}),
    );
    let rows = q(
        c,
        json!({"type":"metadata_candidates","target":target("person", NAME)}),
    );
    choose_artist(
        c,
        json!({"type":"pin","candidate_id":rows["candidates"][0]["candidate_id"]}),
    );
}

fn queue_tagged_artist_photo(http: &MockHttp) {
    push_json(http, artist(MBID, NAME));
    push_json(http, audiodb_artist(MBID));
    push_photo(http);
}

#[test]
fn manually_replacing_an_automatic_person_rejects_the_previous_identity() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Concert", true, Some(MBID));
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    queue_tagged_artist_photo(&f.http);
    run(&c, "person", NAME, ensure.clone());
    run(&c, "album_group", NAME, ensure.clone());
    assert_eq!(page(&c, "album_group", NAME)["image"]["type"], "photo");

    search_and_pin_person(&c, &f.http, "f2345678-9abc-4def-8123-456789abcdef");
    assert!(lib.artist_was_rejected(NAME, MBID).unwrap());
    assert_eq!(
        page(&c, "album_group", NAME)["image"]["type"],
        "album_cover"
    );
    choose_artist(&c, json!({"type":"auto"}));
    run(&c, "person", NAME, ensure);
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "needs_choice");
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
}

#[test]
fn pinning_a_rejected_tagged_person_allows_that_person_after_restoring_auto() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Concert", true, Some(MBID));
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    queue_tagged_artist_photo(&f.http);
    run(&c, "person", NAME, ensure.clone());
    choose_artist(&c, json!({"type":"review"}));
    assert!(lib.artist_was_rejected(NAME, MBID).unwrap());

    search_and_pin_person(&c, &f.http, MBID);
    assert!(!lib.artist_was_rejected(NAME, MBID).unwrap());
    choose_artist(&c, json!({"type":"auto"}));
    // The verified tag identity is reused, while the cleared photo is fetched again.
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    let done = run(&c, "person", NAME, ensure);
    assert_eq!(done["state"], "completed", "{done}");
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "photo");
}

fn push_groups(http: &MockHttp, titles: &[&str]) {
    let groups = titles
        .iter()
        .map(|title| json!({"title":title}))
        .collect::<Vec<_>>();
    push_json(
        http,
        json!({"release-group-count":groups.len(),"release-groups":groups}),
    );
}

#[test]
fn browsing_candidates_leaves_the_pages_automatic_status_intact() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Concert", true, Some(MBID));
    library(&f);
    let c = f.core();
    enable_artist(&c);
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, json!({"artists":null}));
    run(&c, "person", NAME, json!({"type":"ensure"}));
    let candidates_query = json!({"type":"metadata_candidates","target":target("person",NAME)});
    let assert_not_found = || {
        let detail = q(
            &c,
            json!({"type":"metadata_status","target":target("person",NAME)}),
        );
        assert_eq!(detail["status"]["state"], "not_found");
        assert_eq!(detail["status"]["stage"], V::Null);
        assert_eq!(detail["status"]["job"], V::Null);
        let page = page(&c, "person", NAME);
        assert_eq!(page["status"]["state"], "not_found");
        assert_eq!(page["image"]["type"], "album_cover");
        assert_eq!(detail["status"]["revision"], page["status"]["revision"]);
        assert_eq!(
            detail["status"]["revision"],
            q(&c, candidates_query.clone())["revision"]
        );
    };
    assert_not_found();

    push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
    push_groups(&f.http, &["Distinct Concert"]);
    let job = run(
        &c,
        "person",
        NAME,
        json!({"type":"search","provider":"theaudiodb"}),
    );
    assert_eq!(job["outcome"]["report"]["state"], "needs_choice", "{job}");
    assert_not_found();
    let person = q(&c, candidates_query.clone())["candidates"][0]["candidate_id"].clone();

    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    run(
        &c,
        "person",
        NAME,
        json!({"type":"images","candidate_id":person}),
    );
    assert_not_found();
    let candidates = q(&c, candidates_query.clone());
    assert_eq!(candidates["candidates"][0]["candidate_id"], person);
    let image = &candidates["candidates"][1]["candidate_id"];
    push_photo(&f.http);
    run(
        &c,
        "person",
        NAME,
        json!({"type":"preview","candidate_id":image}),
    );
    assert_not_found();
    assert!(q(&c, candidates_query)["candidates"][1]["preview_revision"].is_string());
}

struct HoldReleaseGroups {
    http: Arc<MockHttp>,
    mbid: String,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl Transport for HoldReleaseGroups {
    fn get<'a>(
        &'a self,
        request: Endpoint,
        cancelled: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response> {
        Box::pin(async move {
            if matches!(&request, Endpoint::MbReleaseGroups { mbid, .. } if mbid == &self.mbid) {
                let ready = self.release.lock().unwrap().take();
                if let Some(ready) = ready {
                    ready.await.unwrap();
                }
            }
            self.http.get(request, cancelled).await
        })
    }
}

#[test]
fn manual_search_shows_ranked_people_then_updates_evidence_without_changing_ids() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private Concert", true, None);
    library(&f);
    let (release, ready) = tokio::sync::oneshot::channel();
    let ids = (1..=7)
        .map(|i| format!("12345678-9abc-4def-8123-{i:012}"))
        .collect::<Vec<_>>();
    let c = f.core_with_transport(
        f.dir.path(),
        Arc::new(HoldReleaseGroups {
            http: f.http.clone(),
            mbid: ids[0].clone(),
            release: Mutex::new(Some(ready)),
        }),
    );
    enable_artist(&c);
    let typed = "Different searched name";
    let search = |name| {
        json!({"type":"search","provider":"theaudiodb","terms":{"type":"artist",
        "name":name}})
    };
    // Seed evidence for a later-ranked person. The second search must publish it before waiting on the first person.
    push_json(
        &f.http,
        json!({"count":1,"artists":[artist(&ids[1],typed)]}),
    );
    push_groups(&f.http, &["Private Concert"]);
    run(&c, "person", NAME, search(typed));
    let mut ranked = ids[..6]
        .iter()
        .map(|id| artist(id, typed))
        .collect::<Vec<_>>();
    ranked.push(artist(&ids[6], "Fuzzy Person"));
    push_json(&f.http, json!({"count":7,"artists":ranked}));
    push_json(
        &f.http,
        json!({"release-group-count":150,"release-groups":[{"title":"Private Concert"}]}),
    );
    for _ in 0..3 {
        push_groups(&f.http, &[]);
    }
    let receipt = action(&c, "person", NAME, search(typed));
    let query = json!({"type":"metadata_candidates","target":target("person",NAME)});
    wait(|| {
        q(&c, query.clone())["candidates"]
            .as_array()
            .is_some_and(|rows| rows.len() == 7)
    });
    let partial = q(&c, query.clone());
    let partial_page = page(&c, "person", NAME);
    assert_eq!(partial_page["status"]["state"], "running");
    assert_eq!(partial_page["status"]["job"], receipt["job"]);
    assert_eq!(partial["revision"], partial_page["status"]["revision"]);
    assert!(partial["candidates"][0].get("matched_albums").is_none());
    assert_eq!(
        partial["candidates"][1]["matched_albums"],
        json!(["Private Concert"])
    );
    release.send(()).unwrap();
    let job = finish(&c, &receipt["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 7);
    let complete = q(&c, query);
    assert_eq!(complete["revision"], partial["revision"]);
    for i in 0..7 {
        assert_eq!(
            complete["candidates"][i]["candidate_id"],
            partial["candidates"][i]["candidate_id"]
        );
    }
    assert_eq!(
        complete["candidates"][0]["matched_albums"],
        json!(["Private Concert"])
    );
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "idle");
    let requests = f.http.requests.lock().unwrap();
    let checked = requests
        .iter()
        .filter_map(|req| match req {
            Endpoint::MbReleaseGroups { mbid, offset: 0 } => Some(mbid.as_str()),
            Endpoint::MbSearch(name) if name == typed => None,
            _ => panic!("unexpected outbound request"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        checked,
        [ids[1].as_str(), &ids[0], &ids[2], &ids[3], &ids[4]]
    );
}

#[test]
fn manual_search_keeps_candidates_when_album_checks_exceed_the_extra_budget() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private Concert", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
    f.http.push(503, "busy", Some("12".into()));
    let job = run(
        &c,
        "person",
        NAME,
        json!({"type":"search","provider":"theaudiodb"}),
    );
    assert_eq!(job["state"], "completed", "{job}");
    assert_eq!(job["outcome"]["report"]["candidate_count"], 1);
    assert_eq!(f.http.count(), 2);
    assert_eq!(page(&c, "person", NAME)["status"]["state"], "idle");
}

const INVENTED_CREDENTIAL: &str = "invented_fixture_6a37fz";
const SECOND_MBID: &str = "76543210-abcd-4abc-8123-456789012345";

fn set_source(core: &CoreHandle, provider: &str, enabled: bool) {
    ok(
        core,
        json!({"type":"set_metadata_provider","provider":provider,"enabled":enabled}),
    );
}

fn set_audio_key(core: &CoreHandle, key: &str) -> V {
    cmd(core, json!({"type":"set_theaudiodb_key","key":key}))
}

fn audiodb_artist(id: &str) -> V {
    json!({"artists":[{"idArtist":"12345","strArtist":"Invented stage name",
        "strMusicBrainzID":id,
        "strArtistThumb":"https://r2.theaudiodb.com/images/media/artist/thumb/invented.jpg",
        "strArtistWideThumb":
            "https://r2.theaudiodb.com/images/media/artist/widethumb/invented.png/medium",
        "strArtistFanart":"https://r2.theaudiodb.com/images/media/artist/fanart/invented.png/small",
        "strArtistLogo":"https://r2.theaudiodb.com/images/media/artist/logo/invented.png"
    }]})
}

fn audio_settings(core: &CoreHandle) -> V {
    q(core, json!({"type":"metadata_settings"}))["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "theaudiodb")
        .unwrap()
        .clone()
}

#[test]
fn rejected_key_is_private_and_suppressed_until_changed() {
    use mpmp_core::contract::{Command, MetadataApiKey, Request};
    #[derive(Clone, Default)]
    struct Recording(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Recording {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Recording::default();
    let writer = log.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    library(&f);
    let c = f.core();
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    set_source(&c, "theaudiodb", true);
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    net(&c, "unmetered");
    let ensure = json!({"type":"ensure"});
    let format_error = set_audio_key(&c, &format!("{INVENTED_CREDENTIAL}/bad"));
    assert_eq!(format_error["error"]["code"], "out_of_range");
    let command = Command::SetTheaudiodbKey {
        key: MetadataApiKey(INVENTED_CREDENTIAL.into()),
    };
    let denied = c.execute(Request::new(1, command.clone()), Origin::System);
    let saved = set_audio_key(&c, INVENTED_CREDENTIAL);
    assert_eq!(saved["changed"], true);
    push_json(&f.http, artist(MBID, NAME));
    f.http.push(
        404,
        &json!({"Message": INVENTED_CREDENTIAL}).to_string(),
        None,
    );
    let failed = run(&c, "person", NAME, ensure.clone());
    assert_eq!(failed["outcome"]["error"]["code"], "metadata_key_rejected");
    assert_eq!(audio_settings(&c)["key_check"], "rejected");
    let repeat = action(&c, "person", NAME, ensure.clone());
    assert_eq!(repeat["error"]["code"], "metadata_key_rejected");
    assert_eq!(f.http.count(), 2);
    let traces: Vec<_> = f
        .http
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(Endpoint::path)
        .collect();
    let projections = json!([
        format!("{command:?}"),
        command,
        denied,
        saved,
        format_error,
        failed,
        repeat,
        traces,
        q(&c, json!({"type":"snapshot"})),
        q(&c, json!({"type":"metadata_settings"})),
        q(&c, json!({"type":"jobs","limit":20})),
        page(&c, "person", NAME),
        events.try_iter().collect::<Vec<_>>()
    ]);
    assert!(!projections.to_string().contains(INVENTED_CREDENTIAL));

    drop(c);
    let c = f.core();
    net(&c, "unmetered");
    assert_eq!(audio_settings(&c)["key_check"], "rejected");
    assert_eq!(
        action(&c, "person", NAME, ensure.clone())["error"]["code"],
        "metadata_key_rejected"
    );
    assert_eq!(f.http.count(), 2);
    assert_eq!(set_audio_key(&c, INVENTED_CREDENTIAL)["changed"], true);
    assert_eq!(audio_settings(&c)["key_check"], "unknown");
    f.http.push(200, r#"{"artists":null}"#, None);
    assert_eq!(
        run(&c, "person", NAME, ensure.clone())["outcome"]["report"]["state"],
        "not_found"
    );
    assert_eq!(action(&c, "person", NAME, ensure)["changed"], false);
    assert_eq!(f.http.count(), 3);
    ok(&c, json!({"type":"clear_theaudiodb_key"}));
    assert_eq!(audio_settings(&c)["has_key"], false);
    assert!(!String::from_utf8_lossy(&log.0.lock().unwrap()).contains(INVENTED_CREDENTIAL));
}

fn backlog(c: &CoreHandle) -> V {
    let report = q(c, json!({"type":"artist_photo_backlog","limit":10}));
    let sum: u64 = [
        "with_picture",
        "remaining",
        "needs_choice",
        "nothing_found",
        "failed",
        "excluded",
    ]
    .iter()
    .map(|field| report[*field].as_u64().unwrap())
    .sum();
    assert_eq!(report["total"], sum);
    report
}

fn choices(c: &CoreHandle) -> V {
    let rows = q(c, json!({"type":"artist_photo_choices","limit":10}));
    assert_eq!(rows["total"], backlog(c)["needs_choice"]);
    rows["names"].clone()
}

fn candidates_of(c: &CoreHandle, name: &str) -> V {
    q(
        c,
        json!({"type":"metadata_candidates","target":target("album_group", name)}),
    )
}

/// Settle who `name` is on the page that the backlog counts, without a picture.
fn pin_person(c: &CoreHandle, http: &MockHttp, name: &str, mbid: &str) {
    push_json(http, json!({"count":1,"artists":[artist(mbid, name)]}));
    push_groups(http, &[]);
    run(
        c,
        "album_group",
        name,
        json!({"type":"search","provider":"theaudiodb"}),
    );
    pin_first_candidate(c, name);
}

fn pin_first_candidate(c: &CoreHandle, name: &str) {
    let rows = candidates_of(c, name);
    ok(
        c,
        json!({"type":"set_metadata_choice","target":target("album_group", name),
        "expected_revision":rows["revision"],
        "choice":{"type":"pin","candidate_id":rows["candidates"][0]["candidate_id"]}}),
    );
}

#[test]
fn none_of_them_is_an_answer_and_leaves_the_list_of_choices() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(MBID,NAME),artist(SECOND_MBID,NAME)]}),
    );
    push_groups(&f.http, &[]);
    push_groups(&f.http, &[]);
    let done = run(&c, "album_group", NAME, json!({"type":"ensure_background"}));
    assert_eq!(done["outcome"]["report"]["state"], "needs_choice", "{done}");
    assert_eq!(choices(&c), json!([NAME]));
    let rows = candidates_of(&c, NAME);
    ok(
        &c,
        json!({"type":"set_metadata_choice","target":target("album_group",NAME),
        "expected_revision":rows["revision"],"choice":{"type":"review"}}),
    );
    assert_eq!(choices(&c), json!([]));
    assert_eq!(backlog(&c)["excluded"], 1);
    assert_eq!(
        action(&c, "album_group", NAME, json!({"type":"ensure_background"}))["changed"],
        false
    );
}

#[test]
fn a_settled_person_without_a_picture_is_looked_up_in_the_background() {
    let f = Fixture::new();
    let people = [
        ("A Settled", MBID),
        ("B Settled", SECOND_MBID),
        ("C Settled", "f2345678-9abc-4def-8123-456789abcdef"),
    ];
    for (n, (name, _)) in people.iter().enumerate() {
        tag_song(&f, n as u32 + 1, name, "Private album", true, None);
    }
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let background = json!({"type":"ensure_background"});
    // The question for the first one is open when the user answers it.
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(MBID,people[0].0),artist(SECOND_MBID,people[0].0)]}),
    );
    push_groups(&f.http, &[]);
    push_groups(&f.http, &[]);
    run(&c, "album_group", people[0].0, background.clone());
    assert_eq!(choices(&c), json!([people[0].0]));
    pin_first_candidate(&c, people[0].0);
    for (name, id) in &people[1..] {
        pin_person(&c, &f.http, name, id);
    }
    drop(c);

    let c = f.core();
    net(&c, "unmetered");
    let batch = backlog(&c);
    assert_eq!(batch["remaining"], 3, "{batch}");
    assert_eq!(batch["next"], json!(people.map(|(name, _)| name)));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    let done = run(&c, "album_group", people[0].0, background.clone());
    assert_eq!(done["outcome"]["report"]["state"], "ready", "{done}");
    push_json(&f.http, json!({"artists":null}));
    run(&c, "album_group", people[1].0, background.clone());
    push_json(&f.http, json!({"unexpected":true}));
    run(&c, "album_group", people[2].0, background.clone());
    let batch = backlog(&c);
    for field in ["with_picture", "nothing_found", "failed"] {
        assert_eq!(batch[field], 1, "{field}: {batch}");
    }
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    for (name, id) in people {
        assert_eq!(page(&c, "album_group", name)["status"]["mode"], "pin");
        let key = mpmp_library::metadata::artist::artist_page_key(
            mpmp_library::ArtistView::AlbumGroup,
            name,
        );
        let chosen: String = sql
            .query_row(
                "SELECT artist_mbid FROM metadata_choice WHERE subject=?1",
                [key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(chosen, id);
        assert_eq!(
            action(&c, "album_group", name, background.clone())["changed"],
            false
        );
    }
}

#[test]
fn the_backlog_offers_exactly_the_artists_that_a_background_lookup_accepts() {
    let f = Fixture::new();
    let names = ["A Settled", "B Automatic", "C Automatic"];
    for (n, name) in names.iter().enumerate() {
        tag_song(&f, n as u32 + 1, name, "Private album", true, None);
    }
    library(&f);
    let c = f.core();
    enable_artist(&c);
    pin_person(&c, &f.http, names[0], MBID);
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let background = json!({"type":"ensure_background"});
    for (change, undo) in [
        (
            "UPDATE tracks SET tags_pending=1 WHERE artist<>'C Automatic'",
            "UPDATE tracks SET tags_pending=0",
        ),
        (
            "UPDATE tracks SET available=0 WHERE artist<>'C Automatic'",
            "UPDATE tracks SET available=1",
        ),
    ] {
        sql.execute(change, []).unwrap();
        let batch = backlog(&c);
        assert_eq!(batch["next"], json!(["C Automatic"]), "{change}: {batch}");
        assert_eq!(batch["excluded"], 2, "{change}: {batch}");
        for name in &names[..2] {
            let receipt = action(&c, "album_group", name, background.clone());
            assert_eq!(receipt["changed"], false, "{change}: {receipt}");
            assert!(receipt["job"].is_null());
        }
        sql.execute(undo, []).unwrap();
        assert_eq!(backlog(&c)["next"], json!(names));
    }
    for name in names {
        f.http.replies.lock().unwrap().push_back(None);
        let receipt = action(&c, "album_group", name, background.clone());
        ok(&c, json!({"type":"cancel_metadata","job":receipt["job"]}));
    }
}

#[test]
fn counts_stay_real_while_the_search_cannot_run() {
    let f = Fixture::new();
    for (n, name) in MATRIX_NAMES.iter().enumerate() {
        let id = matrix_id(n);
        tag_song(&f, n as u32 + 1, name, "Private album", true, Some(&id));
    }
    library(&f);
    let c = f.core();
    let blocked = |code: &str| {
        let batch = backlog(&c);
        assert_eq!(batch["blocked"]["code"], code, "{batch}");
        assert_eq!(batch["remaining"], 2, "{batch}");
        assert_eq!(batch["with_picture"], 1, "{batch}");
        assert_eq!(batch["next"], json!([]));
    };
    assert_eq!(backlog(&c)["remaining"], 3);
    assert_eq!(backlog(&c)["blocked"]["code"], "metadata_disabled");
    enable_artist(&c);
    push_json(&f.http, artist(&matrix_id(0), MATRIX_NAMES[0]));
    push_json(&f.http, audiodb_artist(&matrix_id(0)));
    push_photo(&f.http);
    run(
        &c,
        "album_group",
        MATRIX_NAMES[0],
        json!({"type":"ensure_background"}),
    );
    set_source(&c, "theaudiodb", false);
    blocked("metadata_disabled");
    set_source(&c, "theaudiodb", true);
    let main = |enabled: bool| {
        json!({"type":"set_metadata_network","enabled":enabled,
        "allow_metered":false})
    };
    ok(&c, main(false));
    blocked("metadata_disabled");
    ok(&c, main(true));
    push_json(&f.http, artist(&matrix_id(1), MATRIX_NAMES[1]));
    f.http.push(404, "", None);
    run(
        &c,
        "album_group",
        MATRIX_NAMES[1],
        json!({"type":"ensure_background"}),
    );
    blocked("metadata_key_rejected");
    ok(&c, json!({"type":"clear_theaudiodb_key"}));
    blocked("metadata_disabled");

    // Only the clock check needs to write.
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    enable_artist(&c);
    sql.execute_batch(
        "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
         VALUES('artist_retry','nobody','musicbrainz','x','1',1,'retry',9000000000000,0,9000000000001);
         CREATE TRIGGER no_clock BEFORE UPDATE ON metadata_cache BEGIN SELECT RAISE(ABORT,'no write'); END;",
    )
    .unwrap();
    blocked("db");
    sql.execute_batch("DROP TRIGGER no_clock; ALTER TABLE artists RENAME TO lost_artists;")
        .unwrap();
    let batch = q(&c, json!({"type":"artist_photo_backlog","limit":10}));
    assert_eq!(batch["blocked"]["code"], "db", "{batch}");
}

#[test]
fn a_wait_named_by_the_server_outlasts_our_own_limit_but_not_a_day() {
    const MINUTE: i64 = 60_000;
    for (seconds, expected) in [(5 * 3600, 5 * 60 * MINUTE), (72 * 3600, DAY)] {
        for source in ["musicbrainz", "theaudiodb"] {
            let f = Fixture::new();
            tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
            library(&f);
            let c = f.core();
            enable_artist(&c);
            if source == "theaudiodb" {
                push_json(&f.http, artist(MBID, NAME));
            }
            f.http.push(429, "", Some(seconds.to_string()));
            let start = f.clock.unix_ms();
            let done = run(&c, "album_group", NAME, json!({"type":"ensure_background"}));
            let retry = done["outcome"]["error"]["details"]["retry_at_ms"]
                .as_i64()
                .unwrap();
            assert!(retry >= start + expected, "{done}");
            assert!(retry <= f.clock.unix_ms() + DAY, "{done}");
            assert!(
                backlog(&c)["blocked"]["details"]["retry_at_ms"]
                    .as_i64()
                    .unwrap()
                    >= start + expected
            );
            let pass = |ms: i64| {
                ELAPSED.fetch_add(ms as u64, Ordering::Relaxed);
                f.clock.0.fetch_add(ms, Ordering::Relaxed);
            };
            pass(expected - 2 * MINUTE);
            let batch = backlog(&c);
            assert_eq!(batch["blocked"]["code"], "provider_rate_limited");
            assert_eq!(batch["blocked"]["details"]["provider"], source);
            drop(c);
            let c = f.core();
            net(&c, "unmetered");
            assert_eq!(backlog(&c)["blocked"]["code"], "provider_rate_limited");
            pass(expected / 5 + 3 * MINUTE);
            assert_eq!(backlog(&c)["next"], json!([NAME]));
        }
    }
}

#[test]
fn startup_corrects_lookup_times_from_a_clock_that_was_ahead() {
    let f = Fixture::new();
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let now = f.clock.unix_ms();
    sql.execute(
        "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
         VALUES('artist_lookup','someone','theaudiodb','x','1',5,'not_found',?1,?1,?2)",
        [now + 365 * DAY, now + 395 * DAY],
    )
    .unwrap();
    let _core = f.core();
    let until: i64 = sql
        .query_row(
            "SELECT expires_at_ms FROM metadata_cache WHERE subject='someone'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(until, now + 30 * DAY);
}

#[test]
fn a_replaced_source_is_reported_until_it_is_dismissed_or_the_new_one_is_enabled() {
    let replaced = |c: &CoreHandle| {
        q(c, json!({"type":"metadata_settings"}))["artist_source_replaced"] == true
    };
    let dismiss = json!({"type":"dismiss_artist_source_notice"});
    let enable = json!({"type":"set_metadata_provider","provider":"theaudiodb","enabled":true});
    for (was_on, answer) in [(true, &dismiss), (true, &enable), (false, &dismiss)] {
        let f = Fixture::new();
        fs::write(
            f.dir.path().join("metadata-settings.json"),
            json!({"version":1,"network_enabled":true,"allow_metered":false,"lyrics_delay_ms":0,
                "lrclib":true,"mb_commons":was_on})
            .to_string(),
        )
        .unwrap();
        let c = f.core();
        assert_eq!(replaced(&c), was_on);
        // Saving other settings does not lose the notice.
        ok(
            &c,
            json!({"type":"set_lyrics_offset","track":null,"delay_ms":10}),
        );
        set_source(&c, "theaudiodb", false);
        drop(c);
        let c = f.core();
        assert_eq!(replaced(&c), was_on);
        assert_eq!(ok(&c, answer.clone())["changed"], was_on);
        assert!(!replaced(&c));
        drop(c);
        let c = f.core();
        assert!(!replaced(&c));
        assert_eq!(
            q(&c, json!({"type":"metadata_settings"}))["lyrics_delay_ms"],
            10
        );
    }
}

#[test]
fn old_consent_does_not_authorize_requests_and_switches_restore_an_automatic_photo() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    library(&f);
    fs::write(f.dir.path().join("metadata-settings.json"),
        r#"{"version":1,"network_enabled":true,"allow_metered":false,"lyrics_delay_ms":0,"lrclib":false,"mb_commons":true}"#,
    ).unwrap();
    let c = f.core();
    net(&c, "unmetered");
    let ensure = json!({"type":"ensure"});
    assert_eq!(audio_settings(&c)["enabled"], false);
    assert_eq!(
        q(&c, json!({"type":"metadata_settings"}))["providers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    set_source(&c, "theaudiodb", true);
    assert_eq!(audio_settings(&c)["has_key"], false);
    assert_eq!(
        action(&c, "person", NAME, ensure.clone())["error"]["code"],
        "metadata_disabled"
    );
    assert_eq!(f.http.count(), 0);
    assert_eq!(
        set_audio_key(&c, &format!("  {INVENTED_CREDENTIAL}  "))["type"],
        "ok"
    );
    queue_tagged_artist_photo(&f.http);
    assert_eq!(
        run(&c, "person", NAME, ensure.clone())["outcome"]["report"]["state"],
        "ready"
    );
    let image = page(&c, "person", NAME)["image"].clone();
    assert_eq!(image["attribution"]["license"], "unknown");
    assert_eq!(image["attribution"]["author"], "");
    assert_eq!(
        image["attribution"]["source_url"],
        "https://www.theaudiodb.com/artist/12345"
    );
    assert!(matches!(&f.http.requests.lock().unwrap()[..],
        [Endpoint::MbArtist(id), Endpoint::AudioDbArtist { mbid, .. }, Endpoint::AudioDbMedia(_)]
            if id == MBID && mbid == MBID));
    set_source(&c, "theaudiodb", false);
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
    set_source(&c, "theaudiodb", true);
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "photo");
    for enabled in [false, true] {
        ok(
            &c,
            json!({"type":"set_metadata_network","enabled":enabled,"allow_metered":false}),
        );
        assert_eq!(
            page(&c, "person", NAME)["image"]["type"],
            if enabled { "photo" } else { "album_cover" }
        );
    }
    assert_eq!(action(&c, "person", NAME, ensure)["changed"], false);
    assert_eq!(f.http.count(), 3);
}

#[test]
fn null_wrong_and_duplicate_rows_are_quiet_thirty_day_misses() {
    let f = Fixture::new();
    for (n, name) in [(1, NAME), (2, "Invented Violet"), (3, "Invented Umber")] {
        tag_song(&f, n, name, "Private album", true, Some(MBID));
    }
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let background = json!({"type":"ensure_background"});
    let row = audiodb_artist(MBID)["artists"][0].clone();
    for (n, (name, body)) in [
        (NAME, json!({"artists":null})),
        ("Invented Violet", audiodb_artist(SECOND_MBID)),
        ("Invented Umber", json!({"artists":[row.clone(), row]})),
    ]
    .into_iter()
    .enumerate()
    {
        push_json(&f.http, artist(MBID, name));
        push_json(&f.http, body);
        let done = run(&c, "album_group", name, background.clone());
        assert_eq!(done["outcome"]["report"]["state"], "not_found", "{done}");
        assert_eq!(
            page(&c, "album_group", name)["image"]["type"],
            "album_cover"
        );
        assert_eq!(backlog(&c)["remaining"], 2 - n);
        assert_eq!(backlog(&c)["nothing_found"], n + 1);
    }
    f.clock.0.fetch_add(29 * DAY, Ordering::Relaxed);
    assert_eq!(backlog(&c)["remaining"], 0);
    f.clock.0.fetch_add(2 * DAY, Ordering::Relaxed);
    assert_eq!(backlog(&c)["remaining"], 3);
    assert_eq!(f.http.count(), 6);
}

#[test]
fn backlog_distinguishes_artist_failures_from_service_blocks() {
    let f = Fixture::new();
    let artists = [
        (NAME, MBID),
        ("Invented Violet", SECOND_MBID),
        ("Invented Umber", "f2345678-9abc-4def-8123-456789abcdef"),
    ];
    for (n, (name, id)) in artists.iter().enumerate() {
        tag_song(&f, n as u32 + 1, name, "Private album", true, Some(id));
    }
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let background = json!({"type":"ensure_background"});
    assert_eq!(
        backlog(&c)["next"],
        json!([NAME, "Invented Umber", "Invented Violet"])
    );
    push_json(&f.http, artist(MBID, NAME));
    f.http.push(503, "", None);
    f.http.push(503, "", None);
    let done = run(&c, "album_group", NAME, background.clone());
    assert_eq!(
        done["outcome"]["error"]["code"], "provider_unavailable",
        "{done}"
    );
    assert_eq!(backlog(&c)["failed"], 1);
    assert_eq!(backlog(&c)["remaining"], 2);
    assert!(backlog(&c)["blocked"].is_null());
    f.http.push(503, "", None);
    f.http.push(503, "", None);
    let retry = run(&c, "album_group", NAME, json!({"type":"ensure"}));
    assert_eq!(retry["outcome"]["error"]["code"], "provider_unavailable");
    assert_eq!(lib.metadata_backoff("theaudiodb").unwrap(), (0, 0));
    f.clock.0.fetch_add(DAY, Ordering::Relaxed);
    assert_eq!(backlog(&c)["failed"], 1);
    for (name, id) in artists.into_iter().skip(1) {
        push_json(&f.http, artist(id, name));
        f.http.push(503, "", None);
        f.http.push(503, "", None);
        let done = run(&c, "album_group", name, background.clone());
        assert_eq!(
            done["outcome"]["error"]["code"], "provider_unavailable",
            "{done}"
        );
    }
    let blocked = backlog(&c);
    assert_eq!(blocked["blocked"]["code"], "provider_rate_limited");
    assert_eq!(blocked["next"], json!([]));
    let before = f.http.count();
    let done = run(&c, "album_group", NAME, json!({"type":"ensure"}));
    assert_eq!(done["outcome"]["error"]["code"], "provider_rate_limited");
    assert_eq!(f.http.count(), before);
}

#[test]
fn service_blocks_pause_the_backlog_and_resaving_the_same_key_resumes_it() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let background = json!({"type":"ensure_background"});
    push_json(&f.http, artist(MBID, NAME));
    for (code, minimum) in [(429, 60_000), (403, 900_000)] {
        f.http.push(code, "", Some("3".into()));
        let done = run(&c, "album_group", NAME, background.clone());
        let error = &done["outcome"]["error"];
        assert_eq!(error["code"], "provider_rate_limited");
        assert!(error["details"]["retry_at_ms"].as_i64().unwrap() >= f.clock.unix_ms() + minimum);
        assert_eq!(backlog(&c)["next"], json!([]));
        assert_eq!(set_audio_key(&c, INVENTED_CREDENTIAL)["changed"], true);
        assert_eq!(audio_settings(&c)["key_check"], "unknown");
        assert_eq!(backlog(&c)["next"], json!([NAME]));
    }
    for (state, code) in [
        ("metered", "metadata_metered"),
        ("offline", "metadata_offline"),
    ] {
        net(&c, state);
        assert_eq!(backlog(&c)["blocked"]["code"], code);
    }
    net(&c, "unmetered");
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(
        run(&c, "album_group", NAME, background)["outcome"]["report"]["state"],
        "ready"
    );
    assert_eq!(backlog(&c)["with_picture"], 1);
}

#[test]
fn an_artist_page_joins_a_background_job_and_the_host_can_cancel_and_resume() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    tag_song(&f, 2, "Unsettled", "Second album", true, None);
    tag_song(&f, 3, "Private Band", "Third album", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    for (name, mode) in [("Unsettled", "review"), ("Private Band", "never")] {
        let revision = page(&c, "album_group", name)["status"]["revision"].clone();
        ok(
            &c,
            json!({"type":"set_metadata_choice","target":target("album_group",name),
            "expected_revision":revision,"choice":{"type":mode}}),
        );
    }
    assert_eq!(backlog(&c)["needs_choice"], 0);
    assert_eq!(backlog(&c)["excluded"], 2);
    assert_eq!(choices(&c), json!([]));
    f.http.replies.lock().unwrap().push_back(None);
    let background = json!({"type":"ensure_background"});
    let job = action(&c, "album_group", NAME, background.clone())["job"].clone();
    wait(|| f.http.count() == 1);
    assert_eq!(
        action(&c, "album_group", NAME, json!({"type":"ensure"}))["job"],
        job
    );
    ok(&c, json!({"type":"cancel_metadata","job":job}));
    assert_eq!(finish(&c, &job)["outcome"]["type"], "cancelled");
    assert_eq!(backlog(&c)["next"], json!([]));
    f.clock.0.fetch_add(2_001, Ordering::Relaxed);
    assert_eq!(backlog(&c)["next"], json!([NAME]));
    queue_tagged_artist_photo(&f.http);
    assert_eq!(
        run(&c, "album_group", NAME, background)["outcome"]["report"]["state"],
        "ready"
    );
    assert_eq!(backlog(&c)["remaining"], 0);
}

#[test]
fn background_yields_to_lyrics_and_a_fresh_candidate_list_for_the_same_artist() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    let lib = library(&f);
    let track = lib
        .artist_evidence(mpmp_library::ArtistView::AlbumGroup, NAME)
        .unwrap()
        .member_tracks[0]
        .0;
    let c = f.core();
    enable(&c);
    enable_artist(&c);
    let release = Arc::new(tokio::sync::Notify::new());
    *f.http.hold_reply.lock().unwrap() = Some(release.clone());
    push_json(&f.http, artist(MBID, NAME));
    let job = action(&c, "album_group", NAME, json!({"type":"ensure_background"}))["job"].clone();
    wait(|| f.http.count() == 1);
    f.http.replies.lock().unwrap().push_back(None);
    let lyrics = ok(&c, lookup(track, true))["job"].clone();
    wait(|| f.http.count() == 2);
    assert!(matches!(
        f.http.requests.lock().unwrap()[1],
        Endpoint::Search { .. }
    ));
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID,NAME)]}));
    push_groups(&f.http, &["Private album"]);
    let manual = action(
        &c,
        "album_group",
        NAME,
        json!({"type":"search","provider":"theaudiodb"}),
    )["job"]
        .clone();
    assert_ne!(manual, job);
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    release.notify_one();
    assert_eq!(finish(&c, &manual)["state"], "completed");
    let query = json!({"type":"metadata_candidates","target":target("album_group",NAME)});
    let candidate = q(&c, query.clone())["candidates"][0]["candidate_id"].clone();
    assert!(candidate.is_string());
    assert_eq!(f.http.count(), 4);
    ok(&c, json!({"type":"cancel_metadata","job":lyrics}));
    assert_eq!(finish(&c, &job)["outcome"]["report"]["state"], "ready");
    assert_eq!(q(&c, query)["candidates"][0]["candidate_id"], candidate);
    assert_eq!(f.http.count(), 6);
}

#[test]
fn r54_automatic_photos_are_cleaned_up_and_pinned_bytes_keep_their_credit() {
    let f = Fixture::new();
    let pinned_name = "Invented Violet";
    tag_song(&f, 1, NAME, "Private album", true, None);
    tag_song(&f, 2, pinned_name, "Other album", true, None);
    let lib = library(&f);
    let view = mpmp_library::ArtistView::Person;
    for (name, id, pin, bytes) in [
        (NAME, "old-auto", false, PHOTO),
        (
            pinned_name,
            "old-pin",
            true,
            include_bytes!("../../../../test-data/metadata/artist-photo.png").as_slice(),
        ),
    ] {
        let evidence = lib.artist_evidence(view, name).unwrap();
        let asset = mpmp_library::metadata::artist::ArtistAsset {
            provider: "theaudiodb".into(),
            remote_id: id.into(),
            revision: "v1".into(),
            artist_mbid: MBID.into(),
            qid: "Q42".into(),
            file_title: format!("File:{id}.png"),
            attribution: mpmp_library::metadata::artist::Attribution {
                title: id.into(),
                author: "Invented photographer".into(),
                credit: "Original credit".into(),
                source_url: "https://commons.wikimedia.org/wiki/File:Invented.png".into(),
                license: "CC BY 4.0".into(),
                version: Some("4.0".into()),
                jurisdiction: None,
                license_url: Some("https://creativecommons.org/licenses/by/4.0/".into()),
                pd_basis: None,
                notices: vec![],
                changes: vec![],
            },
        };
        assert!(
            lib.store_artist_photo(view, name, &evidence, pin, asset, bytes, f.clock.unix_ms())
                .unwrap()
        );
    }
    drop(lib);
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    sql.execute_batch(
        "UPDATE artist_assets SET provider='mb_commons';
        UPDATE metadata_choice SET provider='mb_commons' WHERE kind='artist_image';
        UPDATE metadata_cache SET provider='mb_commons' WHERE kind='artist_image';",
    )
    .unwrap();
    drop(sql);

    // Reconstruct r54's separate 1024 bucket and old manifest shape for the pin.
    let dir = f.dir.path().join("artist-images");
    let manifests = || {
        fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().path())
            .filter(|file| file.extension().is_some_and(|ext| ext == "json"))
            .collect::<Vec<_>>()
    };
    assert_eq!(manifests().len(), 2);
    for manifest in manifests() {
        let hash = manifest.file_stem().unwrap().to_str().unwrap();
        let mut data: V = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        let duplicate = &mut data["variants"][3];
        let variant = duplicate.as_object_mut().unwrap();
        let bucket = variant.remove("bucket").unwrap().as_u64().unwrap();
        let ext = if variant["png"] == true { "png" } else { "jpg" };
        fs::copy(
            dir.join(format!("{hash}-{bucket}.{ext}")),
            dir.join(format!("{hash}-1024.{ext}")),
        )
        .unwrap();
        fs::write(manifest, serde_json::to_vec(&data).unwrap()).unwrap();
    }

    let c = f.core();
    assert_eq!(manifests().len(), 1);
    assert_eq!(page(&c, "person", NAME)["image"]["type"], "album_cover");
    let pinned = page(&c, "person", pinned_name);
    assert_eq!(pinned["image"]["provider"], "mb_commons");
    assert_eq!(
        pinned["image"]["attribution"]["author"],
        "Invented photographer"
    );
    assert_eq!(pinned["image"]["attribution"]["license"], "CC BY 4.0");
    assert!(
        c.artist_image(pinned["image"]["revision"].as_str().unwrap(), 1024)
            .unwrap()
            .is_some()
    );
    assert_eq!(f.http.count(), 0);

    enable_artist(&c);
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(
        run(&c, "person", NAME, json!({"type":"ensure"}))["outcome"]["report"]["state"],
        "ready"
    );
    assert_eq!(f.http.count(), 2);
    let cleared = ok(&c, json!({"type":"clear_metadata_cache"}));
    assert_eq!(cleared["changed"], true);
    let retained = page(&c, "person", pinned_name);
    assert_eq!(
        retained["image"]["attribution"],
        pinned["image"]["attribution"]
    );
    assert!(
        c.artist_image(retained["image"]["revision"].as_str().unwrap(), 1024)
            .unwrap()
            .is_some()
    );

    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let old_hash: String = sql
        .query_row(
            "SELECT content_hash FROM artist_assets WHERE provider='mb_commons'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    fs::remove_file(dir.join(format!("{old_hash}.json"))).unwrap();
    assert_eq!(
        page(&c, "person", pinned_name)["image"]["type"],
        "album_cover"
    );
    let selected: Option<String> = sql
        .query_row(
            "SELECT remote_id FROM metadata_choice WHERE kind='artist_image' AND mode='pin'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(selected.is_none());
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(
        run(&c, "person", pinned_name, json!({"type":"ensure"}))["outcome"]["report"]["state"],
        "ready"
    );
    assert_eq!(
        page(&c, "person", pinned_name)["image"]["provider"],
        "theaudiodb"
    );
    assert_eq!(page(&c, "person", pinned_name)["status"]["mode"], "pin");
    assert_eq!(f.http.count(), 4);
}

#[test]
fn full_picture_storage_ends_the_background_run_with_an_explicit_block() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    let lib = library(&f);
    lib.set_artist_image_cache_limit(1);
    let c = CoreHandle::start(
        Box::new(null_output()),
        Arc::new(FileResolver),
        Arc::new(lib),
        CoreConfig {
            startup_scan_by_host: true,
            automatic_loudness_scan: Some(false),
            state_file: Some(f.dir.path().join("queue.json")),
            metadata: Options {
                transport: Some(f.http.clone()),
                clock: Some(f.clock.clone()),
            },
            ..Default::default()
        },
    )
    .unwrap();
    enable_artist(&c);
    assert_eq!(backlog(&c)["remaining"], 1);
    queue_tagged_artist_photo(&f.http);
    let done = run(&c, "album_group", NAME, json!({"type":"ensure_background"}));
    assert_eq!(done["outcome"]["error"]["code"], "storage_full", "{done}");
    let paused = backlog(&c);
    assert_eq!(paused["blocked"]["code"], "storage_full");
    assert_eq!(paused["next"], json!([]));
    assert_eq!(paused["remaining"], 1);
    assert_eq!(f.http.count(), 3);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatrixStage {
    Search,
    Groups1,
    Groups2,
    Details,
    Redirect,
    Api,
    Download,
    Decode,
    Store,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatrixFault {
    Timeout,
    Status(u16),
    Malformed,
    WrongId,
    Placeholder,
    Oversized,
    Undecodable,
    Io,
    Full,
    Db,
    Stale,
}

const MATRIX_NAMES: [&str; 3] = ["A Matrix", "B Matrix", "C Matrix"];

struct MatrixTransport {
    stage: MatrixStage,
    fault: MatrixFault,
    calls: AtomicU64,
    for_first: std::sync::atomic::AtomicBool,
}

fn matrix_id(n: usize) -> String {
    format!("12345678-9abc-4def-8123-{n:012}")
}

impl Transport for MatrixTransport {
    fn get<'a>(
        &'a self,
        request: Endpoint,
        _: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response> {
        use mpmp_core::metadata::provider::ProviderError;
        Box::pin(async move {
            use MatrixStage::*;
            self.calls.fetch_add(1, Ordering::Relaxed);
            if let Endpoint::MbSearch(name) = &request {
                self.for_first
                    .store(name == MATRIX_NAMES[0], Ordering::Relaxed);
            }
            let first = self.for_first.load(Ordering::Relaxed);
            let mut response = match &request {
                Endpoint::MbSearch(name) => {
                    let n = MATRIX_NAMES.iter().position(|label| label == name).unwrap();
                    (
                        Search,
                        json!({"count":1,"artists":[artist(&matrix_id(n), name)]}),
                    )
                }
                Endpoint::MbReleaseGroups { offset, .. } => {
                    if *offset == 0 && first && self.stage == Groups2 {
                        (
                            Groups1,
                            json!({"release-group-count":101,
                                "release-groups":[{"title":"Another album"}]}),
                        )
                    } else {
                        (
                            if *offset == 0 { Groups1 } else { Groups2 },
                            json!({"release-group-count":1,
                                "release-groups":[{"title":"Distinct Matrix Album"}]}),
                        )
                    }
                }
                Endpoint::MbArtist(id) => {
                    let n: usize = id.rsplit_once('-').unwrap().1.parse().unwrap();
                    if first && self.stage == Redirect && n == 0 {
                        return Ok(Response {
                            status: 301,
                            content_type: String::new(),
                            retry_after: None,
                            chunks: vec![matrix_id(10).into_bytes()],
                        });
                    }
                    (
                        if n == 10 { Redirect } else { Details },
                        artist(id, MATRIX_NAMES[n % 10]),
                    )
                }
                Endpoint::AudioDbArtist { mbid, .. } => {
                    let mut row = audiodb_artist(mbid);
                    row["artists"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("strArtistWideThumb");
                    (Api, row)
                }
                Endpoint::AudioDbMedia(_) => (Download, V::Null),
                endpoint => panic!("unexpected {}", endpoint.path()),
            };
            let mut status = 200;
            let mut bytes = if response.0 == Download {
                PHOTO.to_vec()
            } else {
                response.1.to_string().into_bytes()
            };
            if first && (response.0 == self.stage || response.0 == Download && self.stage == Decode)
            {
                match self.fault {
                    MatrixFault::Timeout => return Err(ProviderError::Timeout),
                    MatrixFault::Status(code) => {
                        status = code;
                        bytes.clear();
                    }
                    MatrixFault::Malformed => bytes = b"{".to_vec(),
                    MatrixFault::Oversized => bytes = vec![0; request.body_limit() + 1],
                    MatrixFault::WrongId => {
                        if response.0 == Api {
                            response.1["artists"][0]["strMusicBrainzID"] = json!(SECOND_MBID);
                        } else {
                            response.1["id"] = json!(SECOND_MBID);
                            response.1["name"] = json!("Another person");
                        }
                        bytes = response.1.to_string().into_bytes();
                    }
                    MatrixFault::Placeholder => {
                        response.1["name"] = json!("Various Artists");
                        bytes = response.1.to_string().into_bytes();
                    }
                    MatrixFault::Undecodable => bytes = b"\x89PNG\r\n\x1a\n".to_vec(),
                    MatrixFault::Io | MatrixFault::Full | MatrixFault::Db | MatrixFault::Stale => {}
                }
            }
            Ok(Response {
                status,
                content_type: "application/json".into(),
                retry_after: None,
                chunks: vec![bytes],
            })
        })
    }
}

fn assert_matrix_ends(stage: MatrixStage, fault: MatrixFault) {
    let f = Fixture::new();
    for (n, name) in MATRIX_NAMES.iter().enumerate() {
        tag_song(&f, n as u32 + 1, name, "Distinct Matrix Album", true, None);
    }
    let lib = library(&f);
    let server = Arc::new(MatrixTransport {
        stage,
        fault,
        calls: AtomicU64::new(0),
        for_first: Default::default(),
    });
    let store = f.dir.path().join("artist-images");
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    match fault {
        MatrixFault::Io => fs::write(&store, "not a directory").unwrap(),
        MatrixFault::Full => lib.set_artist_image_cache_limit(1),
        MatrixFault::Db => sql
            .execute_batch(
                "CREATE TRIGGER broken_photo BEFORE INSERT ON \
                artist_assets BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END;",
            )
            .unwrap(),
        MatrixFault::Stale => sql
            .execute_batch(
                "CREATE TRIGGER stale_photo BEFORE INSERT ON \
                artist_assets
          WHEN NEW.artist_mbid='12345678-9abc-4def-8123-000000000000' BEGIN SELECT \
                RAISE(IGNORE); END;",
            )
            .unwrap(),
        _ => {}
    }
    let c = CoreHandle::start(
        Box::new(null_output()),
        Arc::new(FileResolver),
        Arc::new(lib),
        CoreConfig {
            startup_scan_by_host: true,
            automatic_loudness_scan: Some(false),
            state_file: Some(f.dir.path().join("queue.json")),
            metadata: Options {
                transport: Some(server.clone()),
                clock: Some(f.clock.clone()),
            },
            ..Default::default()
        },
    )
    .unwrap();
    enable_artist(&c);
    let mut previous = 4;
    for _ in 0..=3 {
        let batch = backlog(&c);
        if !batch["blocked"].is_null() {
            assert_eq!(batch["next"], json!([]), "{stage:?} {fault:?}: {batch}");
            let expected = match (stage, fault) {
                (MatrixStage::Api, MatrixFault::Status(404)) => "metadata_key_rejected",
                (_, MatrixFault::Status(429))
                | (MatrixStage::Api, MatrixFault::Status(400 | 403 | 410)) => {
                    "provider_rate_limited"
                }
                (_, MatrixFault::Io) => "io",
                (_, MatrixFault::Db) => "db",
                (_, MatrixFault::Full) => "storage_full",
                _ => panic!("surprising block {stage:?} {fault:?}: {batch}"),
            };
            assert_eq!(
                batch["blocked"]["code"], expected,
                "{stage:?} {fault:?}: {batch}"
            );
            assert!(server.calls.load(Ordering::Relaxed) <= 8);
            return;
        }
        let remaining = batch["remaining"].as_u64().unwrap();
        assert!(remaining < previous, "{stage:?} {fault:?}: {batch}");
        previous = remaining;
        if remaining == 0 {
            let quiet = stage == MatrixStage::Download
                && matches!(
                    fault,
                    MatrixFault::Status(404 | 410)
                        | MatrixFault::Malformed
                        | MatrixFault::Oversized
                )
                || stage == MatrixStage::Decode
                || stage == MatrixStage::Api && fault == MatrixFault::WrongId;
            assert_eq!(
                batch[if quiet { "nothing_found" } else { "failed" }],
                1,
                "{stage:?} {fault:?}: {batch}"
            );
            assert_eq!(batch["with_picture"], 2, "{stage:?} {fault:?}: {batch}");
            assert!(
                server.calls.load(Ordering::Relaxed) <= 17,
                "{stage:?} {fault:?}"
            );
            return;
        }
        let name = batch["next"][0].as_str().unwrap();
        run(&c, "album_group", name, json!({"type":"ensure_background"}));
    }
    panic!("did not finish {stage:?} {fault:?}");
}

#[test]
fn three_artist_background_runs_end_for_every_applicable_stage_and_fault() {
    use MatrixFault::*;
    use MatrixStage::*;
    for stage in [Search, Groups1, Groups2, Details, Redirect, Api, Download] {
        for fault in [
            Timeout,
            Status(503),
            Status(429),
            Status(403),
            Status(404),
            Status(410),
            Status(400),
            Malformed,
            Oversized,
        ] {
            assert_matrix_ends(stage, fault);
        }
    }
    for stage in [Details, Redirect, Api] {
        assert_matrix_ends(stage, WrongId);
    }
    for stage in [Details, Redirect] {
        assert_matrix_ends(stage, Placeholder);
    }
    assert_matrix_ends(Decode, Undecodable);
    for fault in [Io, Full, Db, Stale] {
        assert_matrix_ends(Store, fault);
    }
}

#[test]
fn three_cancellations_with_the_same_evidence_become_one_artist_failure() {
    let f = Fixture::new();
    for (n, name) in MATRIX_NAMES.iter().enumerate() {
        tag_song(&f, n as u32 + 1, name, "Private album", true, Some(MBID));
    }
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let background = json!({"type":"ensure_background"});
    let name = MATRIX_NAMES[0];
    for attempt in 1..=3 {
        f.http.replies.lock().unwrap().push_back(None);
        let receipt = action(&c, "album_group", name, background.clone());
        assert_eq!(receipt["type"], "ok", "{receipt}");
        let job = &receipt["job"];
        wait(|| f.http.count() == attempt);
        ok(&c, json!({"type":"cancel_metadata","job":job}));
        let done = finish(&c, job);
        assert_eq!(
            done["outcome"]["type"],
            if attempt < 3 { "cancelled" } else { "failed" }
        );
        let batch = backlog(&c);
        assert_eq!(batch["remaining"], if attempt < 3 { 3 } else { 2 });
        assert_eq!(batch["next"], json!(&MATRIX_NAMES[1..]));
        assert_eq!(batch["failed"], u32::from(attempt == 3));
        f.clock.0.fetch_add(2_001, Ordering::Relaxed);
    }
    assert_eq!(backlog(&c)["next"], json!(&MATRIX_NAMES[1..]));
}

#[test]
fn stale_publication_after_evidence_changes_gets_a_short_retry() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Original Album", true, Some(MBID));
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let reply = Arc::new(tokio::sync::Notify::new());
    *f.http.hold_reply.lock().unwrap() = Some(reply.clone());
    push_json(&f.http, artist(MBID, NAME));
    let job = action(&c, "album_group", NAME, json!({"type":"ensure_background"}))["job"].clone();
    wait(|| f.http.count() == 1);
    tag_song(&f, 1, NAME, "Replacement Album", true, Some(MBID));
    scan(&lib);
    push_json(&f.http, json!({"artists":null}));
    reply.notify_one();
    assert_eq!(
        finish(&c, &job)["outcome"]["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(backlog(&c)["remaining"], 1);
    assert_eq!(backlog(&c)["next"], json!([]));
    assert_eq!(backlog(&c)["failed"], 0);
    f.clock.0.fetch_add(2_001, Ordering::Relaxed);
    assert_eq!(backlog(&c)["next"], json!([NAME]));
}

#[test]
fn a_missing_square_falls_back_to_the_wide_thumb_and_refresh_keeps_the_photo() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    library(&f);
    let c = f.core();
    enable_artist(&c);
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    f.http.push(404, "", None);
    f.http.replies.lock().unwrap().push_back(Some(Response {
        status: 200,
        content_type: "image/png".into(),
        retry_after: None,
        chunks: vec![include_bytes!("../../../../test-data/metadata/artist-rect.png").to_vec()],
    }));
    let ensure = json!({"type":"ensure"});
    assert_eq!(
        run(&c, "album_group", NAME, ensure.clone())["outcome"]["report"]["state"],
        "ready"
    );
    let photo = page(&c, "album_group", NAME)["image"].clone();
    assert_eq!(photo["width"], 400);
    assert_eq!(photo["height"], 250);
    assert_eq!(f.http.count(), 4);
    assert!(backlog(&c)["blocked"].is_null());

    // A held photo survives all authoritative API misses for the same person.
    let row = audiodb_artist(MBID)["artists"][0].clone();
    for response in [
        json!({"artists":null}),
        json!({"artists":[row.clone(), row]}),
        audiodb_artist(SECOND_MBID),
    ] {
        f.clock.0.fetch_add(31 * DAY, Ordering::Relaxed);
        push_json(&f.http, response);
        assert_eq!(
            run(&c, "album_group", NAME, ensure.clone())["outcome"]["report"]["state"],
            "ready"
        );
        assert_eq!(page(&c, "album_group", NAME)["image"], photo);
        assert_eq!(
            action(&c, "album_group", NAME, ensure.clone())["changed"],
            false
        );
    }
    assert_eq!(f.http.count(), 7);
}

fn offered_pictures(c: &CoreHandle, http: &MockHttp) -> V {
    push_json(http, artist(MBID, NAME));
    push_json(http, audiodb_artist(MBID));
    run(
        c,
        "album_group",
        NAME,
        json!({"type":"images","candidate_id":null}),
    );
    candidates_of(c, NAME)
}

#[test]
fn a_person_has_one_picture_and_fanart_is_never_offered() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    pin_person(&c, &f.http, NAME, MBID);
    let ensure = json!({"type":"ensure"});
    for (title, wide) in [("12345 Artist thumb", false), ("12345 Wide thumb", true)] {
        let rows = offered_pictures(&c, &f.http);
        assert_eq!(rows["candidates"].as_array().unwrap().len(), 1, "{rows}");
        assert_eq!(rows["candidates"][0]["title"], title);
        assert_eq!(rows["candidates"][0]["wide"] == true, wide);
        f.http.push(404, "", None);
        run(
            &c,
            "album_group",
            NAME,
            json!({"type":"preview","candidate_id":rows["candidates"][0]["candidate_id"]}),
        );
    }
    assert_eq!(offered_pictures(&c, &f.http)["candidates"], json!([]));
    push_json(&f.http, audiodb_artist(MBID));
    let done = run(&c, "album_group", NAME, ensure);
    assert_eq!(done["outcome"]["report"]["state"], "not_found", "{done}");
}

#[test]
fn an_unusable_square_gives_way_to_the_wide_thumb() {
    let square = |bytes: &[u8]| Response {
        status: 200,
        content_type: "image/png".into(),
        retry_after: None,
        chunks: vec![bytes.to_vec()],
    };
    for bytes in [
        b"not a picture".to_vec(),
        b"\x89PNG\r\n\x1a\n".to_vec(),
        vec![0; (4 << 20) + 1],
        include_bytes!("../../../../test-data/metadata/artist-photo.png").to_vec(),
    ] {
        for pinned in [false, true] {
            let f = Fixture::new();
            tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
            library(&f);
            let c = f.core();
            enable_artist(&c);
            if pinned {
                pin_person(&c, &f.http, NAME, MBID);
            } else {
                push_json(&f.http, artist(MBID, NAME));
            }
            push_json(&f.http, audiodb_artist(MBID));
            f.http.replies.lock().unwrap().extend([
                Some(square(&bytes)),
                Some(square(include_bytes!(
                    "../../../../test-data/metadata/artist-rect.png"
                ))),
            ]);
            let done = run(&c, "album_group", NAME, json!({"type":"ensure_background"}));
            assert_eq!(done["outcome"]["report"]["state"], "ready", "{done}");
            assert_eq!(page(&c, "album_group", NAME)["image"]["width"], 400);
        }
    }
}

#[test]
fn a_pinned_fanart_stays_until_its_bytes_are_lost_and_then_the_normal_picture_takes_over() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    pin_person(&c, &f.http, NAME, MBID);
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    run(&c, "album_group", NAME, json!({"type":"ensure"}));
    // As r56 stored a fanart that the user chose.
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    sql.execute_batch(
        "UPDATE artist_assets SET remote_id=replace(remote_id,'/thumb/','/fanart/'),
             file_title=replace(file_title,'/thumb/','/fanart/');
         UPDATE metadata_choice SET remote_id=replace(remote_id,'/thumb/','/fanart/'),
             file_title=replace(file_title,'/thumb/','/fanart/') WHERE kind='artist_image';",
    )
    .unwrap();
    let chosen = || -> (String, String) {
        sql.query_row(
            "SELECT artist_mbid,file_title FROM metadata_choice WHERE kind='artist_image'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    assert!(chosen().1.contains("/fanart/"));
    drop(c);
    let c = f.core();
    net(&c, "unmetered");
    let kept = page(&c, "album_group", NAME);
    assert_eq!(kept["image"]["attribution"]["credit"], "TheAudioDB");
    assert_eq!(backlog(&c)["with_picture"], 1);

    ok(&c, json!({"type":"clear_metadata_cache"}));
    assert_eq!(page(&c, "album_group", NAME)["status"]["mode"], "pin");
    assert_eq!(backlog(&c)["next"], json!([NAME]));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    let done = run(&c, "album_group", NAME, json!({"type":"ensure_background"}));
    assert_eq!(done["outcome"]["report"]["state"], "ready", "{done}");
    assert_eq!(
        chosen(),
        (
            MBID.into(),
            "/images/media/artist/thumb/invented.jpg".into()
        )
    );
    assert_eq!(backlog(&c)["with_picture"], 1);
}

#[test]
fn dead_picture_preview_leaves_service_available() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Private album", true, Some(MBID));
    let lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    queue_tagged_artist_photo(&f.http);
    run(&c, "person", NAME, json!({"type":"ensure"}));
    push_json(&f.http, artist(MBID, NAME));
    push_json(&f.http, audiodb_artist(MBID));
    run(
        &c,
        "person",
        NAME,
        json!({"type":"images","candidate_id":null}),
    );
    let candidates = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person",NAME)}),
    );
    let id = candidates["candidates"][0]["candidate_id"].clone();
    assert!(id.is_string());
    for code in [403, 400, 404] {
        f.http.push(code, "", None);
        let job = run(
            &c,
            "person",
            NAME,
            json!({"type":"preview","candidate_id":id}),
        );
        assert_eq!(job["outcome"]["type"], "failed");
        assert!(backlog(&c)["blocked"].is_null());
        assert_eq!(lib.metadata_backoff("theaudiodb_media").unwrap(), (0, 0));
    }
    let count = f.http.count();
    let result = run(
        &c,
        "person",
        NAME,
        json!({"type":"preview","candidate_id":id}),
    );
    assert_eq!(
        result["outcome"]["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(f.http.count(), count);
    assert!(backlog(&c)["blocked"].is_null());
}

#[test]
fn forbidden_release_groups_and_picture_downloads_block_after_three_artists() {
    for source in ["musicbrainz", "theaudiodb"] {
        let f = Fixture::new();
        for (n, name) in MATRIX_NAMES.iter().enumerate() {
            tag_song(&f, n as u32 + 1, name, "Distinct Matrix Album", true, None);
        }
        library(&f);
        let c = f.core();
        enable_artist(&c);
        for (n, name) in MATRIX_NAMES.iter().enumerate() {
            assert_eq!(backlog(&c)["next"][0], *name);
            let id = matrix_id(n);
            push_json(&f.http, json!({"count":1,"artists":[artist(&id, name)]}));
            if source == "theaudiodb" {
                push_groups(&f.http, &["Distinct Matrix Album"]);
                push_json(&f.http, artist(&id, name));
                push_json(&f.http, audiodb_artist(&id));
            }
            f.http.push(403, "", None);
            let done = run(&c, "album_group", name, json!({"type":"ensure_background"}));
            let error = &done["outcome"]["error"];
            assert_eq!(error["details"]["provider"], source);
            if n < 2 {
                assert_eq!(backlog(&c)["failed"], n + 1);
            } else {
                assert!(error["details"]["retry_at_ms"].as_i64().unwrap() > f.clock.unix_ms());
            }
        }
        assert_eq!(backlog(&c)["blocked"]["details"]["provider"], source);
        assert_eq!(backlog(&c)["next"], json!([]));
        assert_eq!(f.http.count(), if source == "musicbrainz" { 6 } else { 15 });
    }
}

fn searched(http: &MockHttp) -> Vec<String> {
    http.requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match request {
            Endpoint::MbSearch(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_bracketed_name_is_searched_by_its_parts_until_one_matches() {
    const BTS: &str = "BTS（防弹少年团）";
    const MIREN: &str = "Miren（Mira） (Live)";
    const VOICED: &str = "某某（CV：悠木碧）";
    let (first, second) = (
        "f2345678-9abc-4def-8123-456789abcdef",
        "e2345678-9abc-4def-8123-456789abcdef",
    );
    let f = Fixture::new();
    tag_song(&f, 1, BTS, "Map of the Soul", true, None);
    tag_song(&f, 2, MIREN, "Mountain Lights", true, None);
    tag_song(&f, 3, VOICED, "Third Album", true, None);
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    let nobody = json!({"count":0,"artists":[]});

    push_json(&f.http, nobody.clone());
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID, "BTS")]}));
    push_json(
        &f.http,
        json!({"release-group-count":1,"release-groups":[{"title":"Map of the Soul"}]}),
    );
    push_json(&f.http, artist(MBID, "BTS"));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(run(&c, "person", BTS, ensure.clone())["state"], "completed");
    assert_eq!(page(&c, "person", BTS)["image"]["type"], "photo");
    assert_eq!(searched(&f.http), [BTS, "BTS"]);
    // The identity found by a part holds for the whole name without asking again.
    let asked = f.http.count();
    assert_eq!(
        run(&c, "album_group", BTS, ensure.clone())["state"],
        "completed"
    );
    assert_eq!(page(&c, "album_group", BTS)["image"]["type"], "photo");
    assert_eq!(f.http.count(), asked);
    // Turned down, the same person comes back as a candidate that names the part.
    for choice in [json!({"type":"review"}), json!({"type":"auto"})] {
        let current = page(&c, "person", BTS);
        ok(
            &c,
            json!({"type":"set_metadata_choice","target":target("person", BTS),
            "expected_revision":current["status"]["revision"],"choice":choice}),
        );
    }
    run(&c, "person", BTS, ensure.clone());
    assert_eq!(page(&c, "person", BTS)["status"]["state"], "needs_choice");
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", BTS)}),
    );
    assert_eq!(rows["candidates"][0]["mbid"], MBID, "{rows}");
    assert_eq!(rows["candidates"][0]["matched_name"], "BTS", "{rows}");
    assert_eq!(f.http.count(), asked);

    // Two people of the outside part's name and no album to tell them apart: the
    // choice says which part they were found by. The lookup stops there, and "Live"
    // is never searched.
    push_json(&f.http, nobody.clone());
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(first, "Miren"), artist(second, "Miren")]}),
    );
    push_groups(&f.http, &["Another Recording"]);
    push_groups(&f.http, &["Yet Another Recording"]);
    run(&c, "person", MIREN, ensure.clone());
    assert_eq!(page(&c, "person", MIREN)["status"]["state"], "needs_choice");
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", MIREN)}),
    );
    let rows = rows["candidates"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["matched_name"], "Miren", "{row}");
        assert!(row["score"].as_u64().unwrap() >= 65, "{row}");
    }
    assert_eq!(searched(&f.http)[2..], [MIREN, "Miren"]);
    assert_eq!(f.http.count(), asked + 4);

    // A role inside the brackets is not a name of the artist.
    push_json(&f.http, nobody.clone());
    push_json(&f.http, nobody);
    run(&c, "person", VOICED, ensure);
    assert_eq!(page(&c, "person", VOICED)["status"]["state"], "not_found");
    assert_eq!(searched(&f.http)[4..], [VOICED, "某某"]);
}

#[test]
fn a_name_inside_brackets_only_offers_candidates() {
    const WHOLE: &str = "Sunny (Day)";
    const MEMBER: &str = "某成员（TFBOYS）";
    let (first, second) = (
        "f2345678-9abc-4def-8123-456789abcdef",
        "e2345678-9abc-4def-8123-456789abcdef",
    );
    let f = Fixture::new();
    for (song, name) in [WHOLE, MEMBER].into_iter().enumerate() {
        tag_song(&f, song as u32 + 1, name, "Distinct Album", true, None);
    }
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    let nobody = json!({"count":0,"artists":[]});
    let candidates = |name: &str| {
        q(
            &c,
            json!({"type":"metadata_candidates","target":target("person", name)}),
        )["candidates"]
            .clone()
    };

    // The whole name has exact hits: no part is searched.
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(first, WHOLE), artist(second, WHOLE)]}),
    );
    push_groups(&f.http, &["Another Recording"]);
    push_groups(&f.http, &["Yet Another Recording"]);
    run(&c, "person", WHOLE, ensure.clone());
    assert_eq!(searched(&f.http), [WHOLE]);
    assert!(candidates(WHOLE)[0].get("matched_name").is_none());

    // A name inside the brackets may be somebody else, such as the member's group:
    // its people are offered without checking albums and never bound.
    push_json(&f.http, nobody.clone());
    push_json(&f.http, nobody.clone());
    push_json(
        &f.http,
        json!({"count":1,"artists":[artist(MBID, "TFBOYS")]}),
    );
    let asked = f.http.count() + 3;
    run(&c, "person", MEMBER, ensure.clone());
    assert_eq!(f.http.count(), asked);
    assert_eq!(
        page(&c, "person", MEMBER)["status"]["state"],
        "needs_choice"
    );
    assert_eq!(page(&c, "person", MEMBER)["image"]["type"], "album_cover");
    assert_eq!(candidates(MEMBER)[0]["matched_name"], "TFBOYS");
    assert_eq!(searched(&f.http)[1..], [MEMBER, "某成员", "TFBOYS"]);
}

#[test]
fn the_outside_part_is_always_searched_and_parts_are_few() {
    const HOTDOG: &str = "MC HotDog（热狗）";
    const MANY: &str = "Ann（Bea）（Cid）（Dot）";
    let (first, second) = (
        "f2345678-9abc-4def-8123-456789abcdef",
        "e2345678-9abc-4def-8123-456789abcdef",
    );
    let f = Fixture::new();
    for (song, name) in [HOTDOG, MANY].into_iter().enumerate() {
        tag_song(&f, song as u32 + 1, name, "Distinct Album", true, None);
    }
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    let nobody = json!({"count":0,"artists":[]});

    // A role word starts the real name outside the brackets.
    push_json(&f.http, nobody.clone());
    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(first, "MC HotDog"), artist(second, "MC HotDog")]}),
    );
    push_groups(&f.http, &["Another Recording"]);
    push_groups(&f.http, &["Yet Another Recording"]);
    run(&c, "person", HOTDOG, ensure.clone());
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", HOTDOG)}),
    );
    assert_eq!(rows["candidates"][0]["matched_name"], "MC HotDog");
    assert_eq!(searched(&f.http)[..], [HOTDOG, "MC HotDog"]);

    // The outside and at most two parts inside.
    for _ in 0..4 {
        push_json(&f.http, nobody.clone());
    }
    run(&c, "person", MANY, ensure);
    assert_eq!(page(&c, "person", MANY)["status"]["state"], "not_found");
    assert_eq!(searched(&f.http)[2..], [MANY, "Ann", "Bea", "Cid"]);
}

#[test]
fn a_tagged_person_holds_for_a_bracketed_name_and_comes_back_named_when_turned_down() {
    const BTS: &str = "BTS（防弹少年团）";
    let f = Fixture::new();
    tag_song(&f, 1, BTS, "Map of the Soul", true, Some(MBID));
    let _lib = library(&f);
    let c = f.core();
    enable_artist(&c);
    let ensure = json!({"type":"ensure"});
    push_json(&f.http, artist(MBID, "BTS"));
    push_json(&f.http, audiodb_artist(MBID));
    push_photo(&f.http);
    assert_eq!(run(&c, "person", BTS, ensure.clone())["state"], "completed");
    assert_eq!(page(&c, "person", BTS)["image"]["type"], "photo");
    let asked = f.http.count();
    for choice in [json!({"type":"review"}), json!({"type":"auto"})] {
        let current = page(&c, "person", BTS);
        ok(
            &c,
            json!({"type":"set_metadata_choice","target":target("person", BTS),
            "expected_revision":current["status"]["revision"],"choice":choice}),
        );
    }
    run(&c, "person", BTS, ensure);
    assert_eq!(f.http.count(), asked);
    assert_eq!(page(&c, "person", BTS)["status"]["state"], "needs_choice");
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", BTS)}),
    );
    assert_eq!(rows["candidates"][0]["mbid"], MBID, "{rows}");
    assert_eq!(rows["candidates"][0]["matched_name"], "BTS", "{rows}");
}

#[test]
fn the_backlog_counts_people_when_asked_for_the_person_view() {
    let f = Fixture::new();
    for (song, name) in [(1, "Alice/Bob"), (2, "Bob"), (3, "Carol")] {
        tag_song(&f, song, name, "Private album", true, None);
    }
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let people = |query: V| {
        let mut query = query;
        query["view"] = json!("person");
        q(&c, query)
    };
    let batch = people(json!({"type":"artist_photo_backlog","limit":10}));
    assert_eq!(batch["total"], 3, "{batch}");
    assert_eq!(batch["next"], json!(["Bob", "Alice", "Carol"]));
    // Without a view the backlog stays the one of album groups.
    let groups = backlog(&c);
    assert_eq!(groups["next"], json!(["Alice/Bob", "Bob", "Carol"]));

    push_json(
        &f.http,
        json!({"count":2,"artists":[artist(MBID,"Alice"),artist(SECOND_MBID,"Alice")]}),
    );
    push_groups(&f.http, &[]);
    push_groups(&f.http, &[]);
    let done = run(&c, "person", "Alice", json!({"type":"ensure_background"}));
    assert_eq!(done["outcome"]["report"]["state"], "needs_choice", "{done}");
    let rows = people(json!({"type":"artist_photo_choices","limit":10}));
    assert_eq!(
        rows,
        json!({"type":"artist_photo_choices","total":1,"names":["Alice"]})
    );
    assert_eq!(choices(&c), json!([]));
    assert_eq!(
        people(json!({"type":"artist_photo_backlog","limit":10}))["next"],
        json!(["Bob", "Carol"])
    );
}

#[test]
fn after_the_move_to_people_an_old_automatic_photo_shows_offline_without_requests() {
    let f = Fixture::new();
    tag_song(&f, 1, NAME, "Distinct Album", true, Some(MBID));
    library(&f);
    let c = f.core();
    enable_artist(&c);
    queue_tagged_artist_photo(&f.http);
    run(&c, "album_group", NAME, json!({"type":"ensure"}));
    assert_eq!(page(&c, "album_group", NAME)["image"]["type"], "photo");
    drop(c);
    // The library as the previous version left it, opened 40 days later and offline.
    let sql = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    sql.execute("DELETE FROM meta WHERE key LIKE 'artist_person_%'", [])
        .unwrap();
    sql.execute(
        "DELETE FROM metadata_cache WHERE subject LIKE 'person:%'",
        [],
    )
    .unwrap();
    drop(sql);
    f.clock.0.fetch_add(40 * DAY, Ordering::Relaxed);
    let asked = f.http.count();
    let c = f.core();
    net(&c, "offline");
    let shown = page(&c, "person", NAME);
    assert_eq!(shown["image"]["type"], "photo", "{shown}");
    assert_eq!(f.http.count(), asked);
}

#[test]
fn a_manual_search_tries_the_parts_of_a_bracketed_name_and_a_plain_name_once() {
    const BTS: &str = "BTS（防弹少年团）";
    let f = Fixture::new();
    tag_song(&f, 1, BTS, "Live", true, None);
    tag_song(&f, 2, "Adele", "Live", true, None);
    library(&f);
    let c = f.core();
    enable_artist(&c);
    let search = json!({"type":"search","provider":"theaudiodb"});
    push_json(&f.http, json!({"count":0,"artists":[]}));
    push_json(&f.http, json!({"count":1,"artists":[artist(MBID, "BTS")]}));
    run(&c, "person", BTS, search.clone());
    assert_eq!(searched(&f.http), [BTS, "BTS"]);
    let rows = q(
        &c,
        json!({"type":"metadata_candidates","target":target("person", BTS)}),
    );
    assert_eq!(rows["candidates"][0]["mbid"], MBID, "{rows}");
    assert_eq!(rows["candidates"][0]["matched_name"], "BTS", "{rows}");

    let asked = f.http.count();
    push_json(&f.http, json!({"count":0,"artists":[]}));
    run(&c, "person", "Adele", search);
    assert_eq!(f.http.count(), asked + 1);
    assert_eq!(searched(&f.http)[2..], ["Adele"]);
}
