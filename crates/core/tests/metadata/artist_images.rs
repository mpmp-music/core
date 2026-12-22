use super::*;
use lofty::{config::WriteOptions, ogg::tag::VorbisComments, tag::TagExt};
use mpmp_library::{
    ArtistView, Library,
    metadata::artist::{ArtistAsset, Attribution},
};

const PHOTO: &[u8] = include_bytes!("../../../../test-data/metadata/artist-photo.png");
pub(super) const MBID: &str = "12345678-9abc-4def-8123-456789abcdef";

fn tagged(f: &Fixture, song: u32, name: &str, album: &str, valid_cover: bool) {
    tag_song(f, song, name, album, valid_cover, Some(MBID));
}

pub(super) fn tag_song(
    f: &Fixture,
    song: u32,
    name: &str,
    album: &str,
    valid_cover: bool,
    mbid: Option<&str>,
) {
    tag_song_with_year(f, song, name, album, valid_cover, mbid, None);
}

pub(super) fn tag_song_with_year(
    f: &Fixture,
    song: u32,
    name: &str,
    album: &str,
    valid_cover: bool,
    mbid: Option<&str>,
    year: Option<i32>,
) {
    let dir = f.dir.path().join("music").join(song.to_string());
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("song.flac");
    let source = f
        .dir
        .path()
        .join("music")
        .join(format!("private{song}.flac"));
    if source.exists() {
        fs::rename(source, &path).unwrap();
    }
    let mut tag = VorbisComments::new();
    for (key, value) in [("ARTIST", name), ("ALBUM", album), ("TITLE", "Test song")] {
        tag.insert(key.into(), value.into());
    }
    if let Some(id) = mbid {
        tag.insert("MUSICBRAINZ_ARTISTID".into(), id.into());
    }
    if let Some(year) = year {
        tag.insert("DATE".into(), year.to_string());
    }
    tag.save_to_path(&path, WriteOptions::default()).unwrap();
    fs::write(
        dir.join("cover.png"),
        if valid_cover { PHOTO } else { b"bad cover" },
    )
    .unwrap();
}

pub(super) fn library(f: &Fixture) -> Library {
    let lib = Library::open(&f.dir.path().join("library.db")).unwrap();
    scan(&lib);
    lib
}

pub(super) fn scan(lib: &Library) {
    let mpmp_library::ScanStart::Started(scan) = lib.scan(|_| {}).unwrap() else {
        panic!("scan starts");
    };
    let report = scan.wait().unwrap();
    assert_eq!(report.errors, 0, "{report:?}");
}

fn query(core: &CoreHandle, view: &str, name: &str) -> V {
    serde_json::from_str(
        &core.query_json(&json!({"type":"artist_image","view":view,"name":name}).to_string()),
    )
    .unwrap()
}

fn choice(name: &str, page: &V, value: V) -> V {
    json!({"type":"set_metadata_choice","target":{"type":"artist_image","view":"person",
        "name":name},
           "expected_revision":page["status"]["revision"], "choice":value})
}

fn binary(core: &CoreHandle, page: &V, edge: u32) -> Option<mpmp_core::catalog::CoverArt> {
    core.artist_image(page["image"]["revision"].as_str().unwrap(), edge)
        .unwrap()
}

#[test]
fn local_reference_is_stable_and_advances_past_bad_covers() {
    let f = Fixture::new();
    tagged(&f, 1, "ＡＢＣ", "A bad cover", false);
    tagged(&f, 2, "abc", "B readable", true);
    tagged(&f, 3, "Other", "C", true);
    let lib = library(&f);
    let c = f.core();
    let first = query(&c, "person", "ABC");
    assert_eq!(first["image"]["album_title"], "A bad cover", "{first}");
    assert!(binary(&c, &first, 128).is_none());
    let second = query(&c, "person", "ＡＢＣ");
    assert_eq!(second["image"]["album_title"], "B readable");
    assert!(binary(&c, &second, 128).is_some());
    let groups = query(&c, "album_group", "abc");
    assert_ne!(groups["image"]["revision"], second["image"]["revision"]);
    assert_ne!(groups["status"]["revision"], second["status"]["revision"]);
    let unknown = query(&c, "person", "nobody");
    assert_eq!(unknown["error"]["code"], "artist_not_found");

    tagged(&f, 3, "Other", "Edited", true);
    scan(&lib);
    assert_eq!(query(&c, "person", "abc"), second);
    let old_core_query: V = serde_json::from_str(
        &c.query_json(&json!({"type":"artist_cover","view":"person","name":"abc"}).to_string()),
    )
    .unwrap();
    assert_eq!(old_core_query["album"], first["image"]["album_key"]);
    assert!(f.http.requests.lock().unwrap().is_empty());
}

#[test]
fn fixed_cover_writes_conflict_and_recover_with_the_anchor() {
    let f = Fixture::new();
    tagged(&f, 1, "abc", "Main", true);
    tagged(&f, 2, "abc", "Secondary", true);
    tagged(&f, 3, "Other", "Unrelated", true);
    let lib = library(&f);
    let c = f.core();
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    let before = query(&c, "person", "abc");
    let fixed = json!({"type":"album_cover",
        "album_key":mpmp_library::AlbumKey::new("abc","Secondary").as_str()});
    let invalid = choice(
        "abc",
        &before,
        json!({"type":"album_cover",
            "album_key":mpmp_library::AlbumKey::new("Other","Unrelated").as_str()}),
    );
    assert_eq!(
        cmd(&c, invalid)["error"]["code"],
        "metadata_candidate_stale"
    );
    let missing = choice(
        "abc",
        &before,
        json!({"type":"album_cover","album_key":"missing"}),
    );
    assert_eq!(cmd(&c, missing)["error"]["code"], "album_not_found");
    assert_eq!(query(&c, "person", "abc"), before);
    assert_eq!(
        ok(&c, choice("abc", &before, fixed.clone()))["changed"],
        true
    );
    let pinned = query(&c, "person", "abc");
    assert_eq!(pinned["status"]["mode"], "album_cover");
    assert_eq!(pinned["image"]["album_title"], "Secondary");
    assert!(binary(&c, &before, 128).is_none());
    assert_eq!(
        cmd(&c, choice("abc", &before, json!({"type":"never"})))["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(ok(&c, choice("abc", &pinned, fixed))["changed"], false);
    let has_event = events.try_iter().any(|env| {
        matches!(env.event, Event::MetadataChanged { revision, job: None, .. }
            if revision == pinned["status"]["revision"].as_str().unwrap())
    });
    assert!(has_event);

    tagged(&f, 2, "abc", "New key", true);
    scan(&lib);
    let recovered = query(&c, "person", "abc");
    assert_eq!(recovered["image"]["album_title"], "New key", "{recovered}");
    assert_eq!(
        recovered["status"]["revision"],
        pinned["status"]["revision"]
    );
    assert!(binary(&c, &pinned, 128).is_none());

    fs::remove_file(f.dir.path().join("music/2/cover.png")).unwrap();
    scan(&lib);
    let fallback = query(&c, "person", "abc");
    assert_eq!(fallback["image"]["album_title"], "Main");
    assert_eq!(fallback["status"]["state"], "ready");
    fs::write(f.dir.path().join("music/2/cover.png"), PHOTO).unwrap();
    scan(&lib);
    assert_eq!(
        query(&c, "person", "abc")["image"]["album_title"],
        "New key"
    );
    assert_eq!(
        ok(&c, json!({"type":"clear_metadata_cache"}))["changed"],
        false
    );
    assert_eq!(query(&c, "person", "abc")["status"]["mode"], "album_cover");
    assert!(f.http.requests.lock().unwrap().is_empty());
}

fn asset() -> ArtistAsset {
    ArtistAsset {
        provider: "theaudiodb".into(),
        remote_id: "photo-1".into(),
        revision: "asset-1".into(),
        artist_mbid: MBID.into(),
        qid: "Q42".into(),
        file_title: "File:Gradient.png".into(),
        attribution: Attribution {
            title: "Gradient".into(),
            author: "Fixture creator".into(),
            credit: "Fixture credit".into(),
            source_url: "https://example.org/gradient".into(),
            license: "CC BY 4.0".into(),
            version: Some("4.0".into()),
            jurisdiction: None,
            license_url: Some("https://creativecommons.org/licenses/by/4.0/".into()),
            pd_basis: None,
            notices: vec![],
            changes: vec!["Scaled".into()],
        },
    }
}

#[test]
fn stored_photos_serve_locally_and_old_references_are_revoked() {
    let f = Fixture::new();
    for song in 1..=3 {
        tagged(&f, song, "abc", "Album", true);
    }
    let lib = library(&f);
    let evidence = lib.artist_evidence(ArtistView::Person, "abc").unwrap();
    assert_eq!(
        evidence
            .mbids
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [MBID]
    );
    assert!(
        lib.store_artist_photo(
            ArtistView::Person,
            "abc",
            &evidence,
            true,
            asset(),
            PHOTO,
            f.clock.unix_ms()
        )
        .unwrap()
    );
    let c = f.core();
    assert_eq!(query(&c, "person", "abc")["image"]["type"], "photo");
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    ok(
        &c,
        json!({"type":"set_metadata_provider","provider":"theaudiodb","enabled":true}),
    );
    ok(
        &c,
        json!({"type":"set_theaudiodb_key","key":"invented_artist_fixture"}),
    );
    let shown = query(&c, "person", "abc");
    assert_eq!(shown["image"]["type"], "photo", "{shown}");
    assert_eq!(shown["image"]["width"], 300);
    assert_eq!(shown["image"]["height"], 100);
    assert_eq!(shown["image"]["attribution"]["author"], "Fixture creator");
    assert_eq!(binary(&c, &shown, 128).unwrap().mime, "image/png");
    assert!(!binary(&c, &shown, 250).unwrap().data.is_empty());
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":false,"allow_metered":false}),
    );
    assert!(binary(&c, &shown, 128).is_none());
    let offline = query(&c, "person", "abc");
    assert_eq!(offline["image"]["type"], "photo");
    assert!(binary(&c, &offline, 128).is_some());
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    let again = query(&c, "person", "abc");
    assert_ne!(again["image"]["revision"], shown["image"]["revision"]);
    assert!(binary(&c, &shown, 128).is_none());
    assert_eq!(
        ok(&c, json!({"type":"clear_metadata_cache"}))["changed"],
        true
    );
    assert!(binary(&c, &again, 128).is_none());
    let fallback = query(&c, "person", "abc");
    assert_eq!(fallback["image"]["type"], "album_cover");
    assert_eq!(fallback["status"]["mode"], "pin");
    assert_eq!(fallback["status"]["state"], "idle");
    assert!(f.http.requests.lock().unwrap().is_empty());
}

#[test]
fn own_picture_is_target_bound_replaced_and_readable_after_offline_restart() {
    use mpmp_core::contract::MetadataTarget;

    let f = Fixture::new();
    tagged(&f, 1, "Invented Amber", "Main", true);
    tagged(&f, 2, "Invented Purple", "Elsewhere", true);
    library(&f);
    let c = f.core();
    let name = "Invented Amber";
    let target = MetadataTarget::ArtistImage {
        view: mpmp_core::contract::ArtistView::Person,
        name: name.into(),
    };
    let other = "Invented Purple";
    assert!(
        c.stage_metadata_file(
            MetadataTarget::Lyrics {
                track: mpmp_core::contract::TrackId(1)
            },
            PHOTO
        )
        .is_err()
    );
    assert!(
        c.stage_metadata_file(target.clone(), b"broken file")
            .is_err()
    );
    let first = c.stage_metadata_file(target.clone(), PHOTO).unwrap();
    let select = json!({"type":"custom","token":first});
    let wrong = cmd(
        &c,
        choice(other, &query(&c, "person", other), select.clone()),
    );
    assert_eq!(wrong["error"]["code"], "metadata_candidate_stale");
    ok(&c, choice(name, &query(&c, "person", name), select.clone()));
    let old = query(&c, "person", name);
    assert_eq!(old["image"]["type"], "custom");
    assert_eq!(old["status"]["mode"], "custom");
    let stale = cmd(&c, choice(name, &old, select));
    assert_eq!(stale["error"]["code"], "metadata_candidate_stale");
    assert!(binary(&c, &old, 128).is_some());
    let store = f.dir.path().join("artist-images/custom");
    let file_names = || {
        fs::read_dir(&store)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let old_files = file_names();

    let square = include_bytes!("../../../../test-data/metadata/artist-square.png");
    let second = c.stage_metadata_file(target.clone(), square).unwrap();
    ok(
        &c,
        choice(name, &old, json!({"type":"custom","token":second})),
    );
    let chosen = query(&c, "person", name);
    assert_ne!(chosen["image"]["revision"], old["image"]["revision"]);
    assert!(binary(&c, &old, 128).is_none());
    assert!(old_files.is_disjoint(&file_names()));
    ok(&c, json!({"type":"clear_metadata_cache"}));
    assert_eq!(query(&c, "person", name), chosen);
    assert!(binary(&c, &chosen, 1024).is_some());
    drop(c);

    let c = f.core();
    let after = query(&c, "person", name);
    assert_eq!(after["image"]["type"], "custom");
    assert!(binary(&c, &after, 1024).is_some());
    assert_eq!(f.http.count(), 0);
    ok(&c, choice(name, &after, json!({"type":"auto"})));
    assert_eq!(query(&c, "person", name)["image"]["type"], "album_cover");
    assert!(file_names().is_empty());

    let replaced = c.stage_metadata_file(target.clone(), PHOTO).unwrap();
    for _ in 0..5 {
        c.stage_metadata_file(target.clone(), PHOTO).unwrap();
    }
    let stale = cmd(
        &c,
        choice(
            name,
            &query(&c, "person", name),
            json!({"type":"custom","token":replaced}),
        ),
    );
    assert_eq!(stale["error"]["code"], "metadata_candidate_stale");
    let expired = c.stage_metadata_file(target, PHOTO).unwrap();
    ELAPSED.fetch_add(301_000, Ordering::Relaxed);
    let stale = cmd(
        &c,
        choice(
            name,
            &query(&c, "person", name),
            json!({"type":"custom","token":expired}),
        ),
    );
    assert_eq!(stale["error"]["code"], "metadata_candidate_stale");
}

#[test]
fn damaged_custom_image_falls_back_and_reports_missing_once_across_restart() {
    let f = Fixture::new();
    let name = "Invented Amber";
    tagged(&f, 1, name, "Private album", true);
    library(&f);
    let c = f.core();
    let target = mpmp_core::contract::MetadataTarget::ArtistImage {
        view: mpmp_core::contract::ArtistView::Person,
        name: name.into(),
    };
    let token = c.stage_metadata_file(target, PHOTO).unwrap();
    ok(
        &c,
        choice(
            name,
            &query(&c, "person", name),
            json!({"type":"custom","token":token}),
        ),
    );
    let chosen = query(&c, "person", name);
    let variant = fs::read_dir(f.dir.path().join("artist-images/custom"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_str().unwrap().ends_with("-128.png"))
        .unwrap();
    fs::write(variant, b"still present but broken").unwrap();
    assert!(binary(&c, &chosen, 128).is_none());
    let missing = query(&c, "person", name);
    assert_eq!(missing["image"]["type"], "album_cover");
    assert_eq!(missing["status"]["error"]["code"], "file_missing");
    assert_eq!(query(&c, "person", name)["status"]["error"], V::Null);
    drop(c);
    assert_eq!(query(&f.core(), "person", name)["status"]["error"], V::Null);
}
