use std::fs;

use rusqlite::Connection;

use super::artist::*;
use super::{artist_store::digest, artist_tags};
use crate::db::writer::now_ms;
use crate::tests::{UI, fixture, meta, record, upsert};
use crate::{ArtistListSource, ArtistView, Library, TrackId, normalize};

const PHOTO: &[u8] = include_bytes!("../../../../test-data/metadata/artist-photo.png");
const ALPHA: &str = "01234567-89ab-4cde-8123-456789abcdef";
const BETA: &str = "02468ace-1357-4bdf-8123-456789abcdef";

fn tagged(title: &str, artist: &str, album: &str, id: &str) -> crate::tags::read::TrackMeta {
    let mut m = meta(title, artist, album);
    m.artists = Some(crate::person::ArtistList::new(
        [artist],
        ArtistListSource::ArtistValues,
    ));
    m.artist_mbids = artist_tags::pair(artist_tags::TRACK, &[artist.into()], &[id]);
    m
}

fn asset(author: &str, id: &str) -> ArtistAsset {
    ArtistAsset {
        provider: "theaudiodb".into(),
        remote_id: id.into(),
        revision: "v1".into(),
        artist_mbid: ALPHA.into(),
        qid: "Q42".into(),
        file_title: format!("File:{id}.png"),
        attribution: Attribution {
            title: id.into(),
            author: author.into(),
            credit: format!("Photo by {author}"),
            source_url: "https://example.org/photo".into(),
            license: "CC BY 4.0".into(),
            version: Some("4.0".into()),
            jurisdiction: None,
            license_url: Some("https://creativecommons.org/licenses/by/4.0/".into()),
            pd_basis: None,
            notices: Vec::new(),
            changes: vec!["Scaled".into()],
        },
    }
}

fn photo(lib: &Library, view: ArtistView, name: &str, now: i64) -> ArtistPhotoRef {
    let page = lib.artist_image_page(view, name, &[], now, true).unwrap();
    let Some(ArtistImageRef::Photo(photo)) = page.image else {
        panic!("{page:?}")
    };
    *photo
}

#[test]
fn evidence_keeps_distinct_views_and_only_available_matching_roles() {
    let f = fixture();
    let other = f._dir.path().join("other");
    fs::create_dir(&other).unwrap();
    let other = f.lib.add_root(&other, UI).unwrap().value;
    let mut compilation = tagged("A", "ＡＢＣ", "Sampler", ALPHA);
    compilation.compilation = true;
    let mut explicit = tagged("B", "Guest", "Album", BETA);
    explicit.album_artist = Some("ABC".into());
    explicit.artist_mbids.extend(artist_tags::pair(
        artist_tags::ALBUM,
        &["ABC".into()],
        &[BETA],
    ));
    upsert(
        &f.lib,
        vec![
            record(f.root, "1.flac", compilation),
            record(f.root, "2.flac", explicit),
            record(f.root, "3.flac", tagged("G", "ｶﾞ", "A", ALPHA)),
            record(f.root, "4.flac", tagged("K", "カ", "B", BETA)),
            record(f.root, "5.flac", tagged("Trad", "周杰倫", "A", ALPHA)),
            record(f.root, "6.flac", tagged("Simp", "周杰伦", "B", BETA)),
            record(f.root, "7.flac", tagged("Joint", "A feat. B", "B", ALPHA)),
            record(
                f.root,
                "8.flac",
                tagged("Unknown", "Unknown Artist", "B", ALPHA),
            ),
        ],
    );
    upsert(
        &f.lib,
        vec![record(
            other,
            "conflict.flac",
            tagged("C", "abc", "Corroboration", BETA),
        )],
    );
    let person = |name| f.lib.artist_evidence(ArtistView::Person, name).unwrap();
    let group = |name| f.lib.artist_evidence(ArtistView::AlbumGroup, name).unwrap();
    assert!(person("abc").key.starts_with("person:v1:"));
    assert!(group("ABC").key.starts_with("group:v1:"));
    assert_ne!(person("abc").key, group("ABC").key);
    assert_eq!(person(" ABC ").mbids.len(), 2);
    assert!(!person("abc").automatic_lookup);
    assert_eq!(person("abc").album_titles, ["Corroboration"]);
    assert_eq!(group("ABC").mbids.keys().next().unwrap(), BETA);
    assert_eq!(group("ABC").album_titles, ["Album", "Corroboration"]);
    assert!(!group("Various Artists").automatic_lookup);
    assert!(!person("A feat. B").automatic_lookup);
    assert!(!person("unknown artist").automatic_lookup);
    assert_eq!(person("ガ").key, person("ｶﾞ").key);
    assert_ne!(person("ガ").key, person("カ").key);
    assert_ne!(person("周杰倫").key, person("周杰伦").key);

    f.lib.release_root(other).unwrap();
    let unconflicted = person("abc");
    assert_eq!(unconflicted.mbids.keys().next().unwrap(), ALPHA);
    assert_eq!(unconflicted.member_tracks.len(), 1);
    assert!(unconflicted.automatic_lookup);
    assert!(unconflicted.album_titles.is_empty());
}

#[test]
fn shared_photo_bytes_keep_per_asset_credits_and_gc_keeps_pins() {
    let f = fixture();
    upsert(
        &f.lib,
        vec![
            record(f.root, "a.flac", tagged("One", "Artist", "First", ALPHA)),
            record(f.root, "b.flac", tagged("Two", "Artist", "First", ALPHA)),
        ],
    );
    let now = now_ms();
    for (view, author, id) in [
        (ArtistView::Person, "First author", "first"),
        (ArtistView::AlbumGroup, "Second author", "second"),
    ] {
        let evidence = f.lib.artist_evidence(view, "Artist").unwrap();
        assert!(
            f.lib
                .store_artist_photo(
                    view,
                    "Artist",
                    &evidence,
                    true,
                    asset(author, id),
                    PHOTO,
                    now
                )
                .unwrap()
        );
    }
    let dir = f._dir.path().join("db/artist-images");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);
    let first = photo(&f.lib, ArtistView::Person, "Artist", now);
    let second = photo(&f.lib, ArtistView::AlbumGroup, "Artist", now);
    assert_eq!(first.content_hash, second.content_hash);
    assert_ne!(
        first.asset.attribution.author,
        second.asset.attribution.author
    );
    assert_eq!((first.width, first.height), (300, 100));
    for (edge, expected) in [(0, 128), (129, 256), (260, 300), (1500, 300)] {
        let bytes = f.lib.read_artist_photo(&first, edge).unwrap().unwrap();
        assert_eq!(bytes.mime, "image/png");
        let decoded = image::load_from_memory(&bytes.data).unwrap().to_rgba8();
        assert_eq!(decoded.width(), expected);
        assert!(decoded.height().abs_diff(expected / 3) <= 1);
        assert_eq!(decoded.get_pixel(0, 0).0[3], 130);
    }
    assert!(
        f.lib
            .set_artist_choice(ArtistView::Person, "Artist", 1, ArtistChoice::Never, &[])
            .unwrap()
            .is_some()
    );
    assert_eq!(
        photo(&f.lib, ArtistView::AlbumGroup, "Artist", now)
            .asset
            .attribution
            .author,
        "Second author"
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);

    let entry = dir.join(format!("{}-128.png", first.content_hash));
    let mut corrupt = fs::read(&entry).unwrap();
    let index = corrupt.len() / 2;
    corrupt[index] ^= 0x80;
    fs::write(entry, corrupt).unwrap();
    assert!(f.lib.read_artist_photo(&second, 128).unwrap().is_none());
    let miss = f
        .lib
        .artist_image_page(ArtistView::AlbumGroup, "Artist", &[], now, true)
        .unwrap();
    assert!(miss.image.is_none());
    assert!(!miss.needs_choice);
    assert!(matches!(miss.choice, ArtistChoice::Pin { .. }));
    assert!(!f.lib.clear_metadata_cache().unwrap());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    assert!(matches!(
        f.lib
            .artist_image_page(ArtistView::AlbumGroup, "Artist", &[], now, true)
            .unwrap()
            .choice,
        ArtistChoice::Pin { .. }
    ));
}

#[test]
fn artist_photo_limits_and_clear_reject_obsolete_publications() {
    let f = fixture();
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "a.flac",
            tagged("One", "Artist", "First", ALPHA),
        )],
    );
    let view = ArtistView::Person;
    let evidence = f.lib.artist_evidence(view, "Artist").unwrap();
    let now = now_ms();
    for (bytes, code) in [
        (vec![0; 4 * 1024 * 1024 + 1], "image_too_large"),
        (b"\x89PNG\r\n\x1a\n".to_vec(), "invalid_image"),
    ] {
        assert_eq!(
            f.lib
                .store_artist_photo(
                    view,
                    "Artist",
                    &evidence,
                    false,
                    asset("A", "a"),
                    &bytes,
                    now
                )
                .unwrap_err()
                .code(),
            code
        );
    }
    assert!(!f.lib.clear_metadata_cache().unwrap());
    assert!(
        !f.lib
            .store_artist_photo(
                view,
                "Artist",
                &evidence,
                false,
                asset("A", "a"),
                PHOTO,
                now
            )
            .unwrap()
    );
    let fresh = f.lib.artist_evidence(view, "Artist").unwrap();
    assert!(
        f.lib
            .store_artist_photo(view, "Artist", &fresh, false, asset("A", "a"), PHOTO, now)
            .unwrap()
    );
    let pinned = photo(&f.lib, view, "Artist", now);
    assert_eq!(pinned.content_hash, digest(PHOTO));

    // Changing evidence invalidates only the automatic match.
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "b.flac",
            tagged("Other", "Artist", "Second", BETA),
        )],
    );
    assert!(
        f.lib
            .artist_image_page(view, "Artist", &[], now, true)
            .unwrap()
            .image
            .is_none()
    );
    let fresh = f.lib.artist_evidence(view, "Artist").unwrap();
    assert!(
        f.lib
            .store_artist_photo(view, "Artist", &fresh, true, asset("A", "a"), PHOTO, now)
            .unwrap()
    );
    f.lib.set_artist_image_cache_limit(1);
    let page = f
        .lib
        .artist_image_page(view, "Artist", &[], now, true)
        .unwrap();
    assert!(matches!(page.image, Some(ArtistImageRef::Photo(_))));
    assert!(matches!(page.choice, ArtistChoice::Pin { .. }));
}

#[test]
fn legacy_tag_refresh_only_queues_known_tags_or_the_explicit_root() {
    let f = fixture();
    upsert(
        &f.lib,
        vec![
            record(f.root, "tagged", meta("One", "Artist", "First")),
            record(f.root, "lost", meta("Two", "Artist", "First")),
        ],
    );
    let path = f._dir.path().join("db/library.sqlite");
    let sql = Connection::open(&path).unwrap();
    sql.execute("DELETE FROM meta WHERE key='artist_mbid_backfill_v1'", [])
        .unwrap();
    sql.execute(
        "INSERT INTO track_tags VALUES(?1,'MUSICBRAINZ_ARTISTID',?2,?3)",
        rusqlite::params![TrackId(1).0, ALPHA, normalize(ALPHA)],
    )
    .unwrap();
    let lib = Library::open(&path).unwrap();
    let pending = || {
        sql.query_row("SELECT count(*) FROM tracks WHERE tags_pending", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(pending(), 1);
    assert_eq!(lib.queue_artist_evidence_refresh(f.root).unwrap(), 1);
    assert_eq!(pending(), 2);
}

#[test]
fn cue_cuts_drop_whole_file_artist_ids_and_keep_unchanged_album_evidence() {
    let mut base = tagged("Disc", "Original", "Album", ALPHA);
    base.album_artist = Some("Album Artist".into());
    base.artist_mbids.extend(artist_tags::pair(
        artist_tags::ALBUM,
        &["Album Artist".into()],
        &[BETA],
    ));
    let mut cut = crate::cue::Cut {
        file: 0,
        number: 2,
        start: 75,
        end: Some(150),
        tags: vec![("ARTIST".into(), "CUE performer".into())],
    };
    let projected = crate::cue::cue_meta(&base, &cut, None);
    assert_eq!(
        projected.artists.unwrap().source,
        ArtistListSource::CuePerformer
    );
    assert_eq!(projected.artist_mbids.len(), 1);
    assert_eq!(projected.artist_mbids[0].role, artist_tags::ALBUM);
    assert_eq!(projected.artist_mbids[0].mbid, BETA);
    cut.tags
        .push(("ALBUMARTIST".into(), "CUE album artist".into()));
    assert!(
        crate::cue::cue_meta(&base, &cut, None)
            .artist_mbids
            .is_empty()
    );
}

#[test]
fn artist_photo_decoder_rejects_animation_and_oversize_and_applies_exif() {
    use crate::cover::thumbnail::prepare_artist_photo;
    use image::{ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder};

    // PNG acTL declares two frames, before IDAT.
    let mut apng = PHOTO[..33].to_vec();
    apng.extend_from_slice(b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\xf3\x8d\x93\x70");
    apng.extend_from_slice(&PHOTO[33..]);
    assert_eq!(
        prepare_artist_photo(&apng).unwrap_err().code(),
        "invalid_image"
    );
    // Validated IHDR header with width 8193, above the 8192 limit.
    let mut wide = PHOTO[..8].to_vec();
    wide.extend_from_slice(b"\0\0\0\x0dIHDR\0\0\x20\x01\0\0\0\x64\x08\x06\0\0\0\xc1\xb0\xd5\xb7");
    wide.extend_from_slice(&PHOTO[33..]);
    assert_eq!(
        prepare_artist_photo(&wide).unwrap_err().code(),
        "image_too_large"
    );

    let mut jpeg = Vec::new();
    JpegEncoder::new(&mut jpeg)
        .write_image(&[180; 60 * 20 * 3], 60, 20, ExtendedColorType::Rgb8)
        .unwrap();
    let mut oriented = jpeg[..2].to_vec();
    // Little-endian TIFF IFD with orientation 6 (90° clockwise).
    oriented.extend_from_slice(
        b"\xff\xe1\0\x22Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0",
    );
    oriented.extend_from_slice(&jpeg[2..]);
    let (dimensions, variants) = prepare_artist_photo(&oriented).unwrap();
    assert_eq!(dimensions, (20, 60));
    let decoded = image::load_from_memory(&variants[0].data).unwrap();
    assert_eq!((decoded.width(), decoded.height()), dimensions);
}

#[test]
fn measures_artist_reference_with_five_thousand_tracks() {
    let f = fixture();
    upsert(
        &f.lib,
        (0..5000)
            .map(|i| {
                record(
                    f.root,
                    &format!("{i}.flac"),
                    meta("Track", "Large Artist", &format!("Album {}", i % 30)),
                )
            })
            .collect(),
    );
    let view = ArtistView::Person;
    let name = "Large Artist";
    let evidence = f.lib.artist_evidence(view, name).unwrap();
    assert_eq!(evidence.member_tracks.len(), 5000);
    let now = now_ms();
    for state in ["not_found", "needs_choice"] {
        f.lib
            .finish_artist_source(
                view,
                name,
                &evidence,
                now,
                "musicbrainz",
                Some(state),
                None,
                ArtistPublication::default(),
            )
            .unwrap();
        for detail in [false, true] {
            let start = std::time::Instant::now();
            for _ in 0..30 {
                let page = if detail {
                    f.lib.artist_image_page(view, name, &[], now, true)
                } else {
                    f.lib.artist_image_reference(view, name, &[], now, true)
                }
                .unwrap();
                assert_eq!(page.lookup_state.as_deref(), Some(state));
            }
            eprintln!(
                "{state} detail={detail}: {:.2} ms/read",
                start.elapsed().as_secs_f64() * 1000.0 / 30.0
            );
        }
    }
}

#[test]
fn failed_tag_refresh_unblocks_artist_lookup_and_ignores_the_unverified_id() {
    let f = fixture();
    let file = f._dir.path().join("music/track.flac");
    fs::write(
        &file,
        include_bytes!("../../../engine/tests/fixtures/sine44_a.flac"),
    )
    .unwrap();
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "track.flac",
            tagged("Song", "Artist", "Distinct Album", ALPHA),
        )],
    );
    assert_eq!(f.lib.queue_artist_evidence_refresh(f.root).unwrap(), 1);
    let evidence = || f.lib.artist_evidence(ArtistView::Person, "Artist").unwrap();
    assert!(evidence().tags_pending);
    assert!(!evidence().automatic_lookup);
    *f.lib.inner().hooks.fail_audio_read.lock().unwrap() =
        Some(crate::storage_access::comparable(&file));
    let scan = || {
        let crate::ScanStart::Started(scan) = f.lib.scan(|_| {}).unwrap() else {
            panic!("scan starts")
        };
        scan.wait().unwrap();
    };
    scan();
    let current = evidence();
    assert!(!current.tags_pending);
    assert!(current.automatic_lookup);
    assert!(
        current.mbids.is_empty(),
        "the previous ID was never revalidated"
    );
    let sql = Connection::open(f._dir.path().join("db/library.sqlite")).unwrap();
    let state = || {
        sql.query_row("SELECT tags_pending FROM tracks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(state(), 2);
    *f.lib.inner().hooks.fail_audio_read.lock().unwrap() = None;
    scan();
    assert_eq!(state(), 0, "a later scan still retries the failed read");
}

#[test]
fn pinning_a_photo_rejects_the_previous_automatic_person_and_accepts_the_pinned_one() {
    let f = fixture();
    let view = ArtistView::Person;
    let name = "Artist";
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "track.flac",
            meta("Song", name, "Distinct Album"),
        )],
    );
    let evidence = || f.lib.artist_evidence(view, name).unwrap();
    let now = now_ms();
    let mut prior = asset("B", "old");
    prior.artist_mbid = BETA.into();
    assert!(
        f.lib
            .store_artist_photo(view, name, &evidence(), true, prior, PHOTO, now)
            .unwrap()
    );
    f.lib
        .set_artist_choice(
            view,
            name,
            evidence().choice_revision,
            ArtistChoice::Review,
            &[],
        )
        .unwrap();
    assert!(f.lib.artist_was_rejected(name, BETA).unwrap());
    f.lib
        .set_artist_choice(
            view,
            name,
            evidence().choice_revision,
            ArtistChoice::Auto,
            &[],
        )
        .unwrap();
    assert!(
        f.lib
            .store_artist_photo(
                view,
                name,
                &evidence(),
                false,
                asset("A", "other"),
                PHOTO,
                now
            )
            .unwrap()
    );

    let other = f.lib.artist_evidence(ArtistView::AlbumGroup, name).unwrap();
    let migrated = other.clone();
    f.lib.inner.writer.run(move |conn| {
        conn.execute(
            "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,fetched_at_ms,last_used_at_ms,expires_at_ms)
             VALUES('artist_photo_binding',?1,'musicbrainz',?2,'1',1,'ready',?3,?4,?4,?5)",
            rusqlite::params![migrated.key, migrated.display_hash, ALPHA, now, i64::MAX],
        )?;
        Ok(())
    }).unwrap();
    assert_eq!(
        f.lib
            .legacy_artist_photo_binding(&other)
            .unwrap()
            .as_deref(),
        Some(ALPHA)
    );

    let mut chosen = asset("B", "chosen");
    chosen.artist_mbid = BETA.into();
    assert!(
        f.lib
            .store_artist_photo(view, name, &evidence(), true, chosen, PHOTO, now)
            .unwrap()
    );
    assert!(f.lib.artist_was_rejected(name, ALPHA).unwrap());
    assert!(!f.lib.artist_was_rejected(name, BETA).unwrap());
    assert!(f.lib.legacy_artist_photo_binding(&other).unwrap().is_none());
}

#[test]
fn photo_backlog_covers_5000_groups_using_local_indexed_evidence() {
    let f = fixture();
    let rows = (0..5_000)
        .rev()
        .map(|n| {
            let artist = format!("Invented artist {n:04}");
            record(
                f.root,
                &format!("{n}.flac"),
                tagged("Song", &artist, "Studio album", ALPHA),
            )
        })
        .collect();
    upsert(&f.lib, rows);
    let active = [artist_page_key(
        ArtistView::AlbumGroup,
        "Invented artist 0001",
    )]
    .into_iter()
    .collect();
    let started = std::time::Instant::now();
    let report = f
        .lib
        .artist_photo_backlog(ArtistView::AlbumGroup, now_ms(), 2, 0, 0, &active)
        .unwrap();
    eprintln!("5,000 artist groups projected in {:?}", started.elapsed());
    assert_eq!(report.total, 5_000);
    assert_eq!(report.remaining, 5_000);
    assert_eq!(
        report.next,
        ["Invented artist 0000", "Invented artist 0002"]
    );
    let view = ArtistView::AlbumGroup;
    let first = "Invented artist 0000";
    let evidence = f.lib.artist_evidence(view, first).unwrap();
    let now = now_ms();
    assert!(
        f.lib
            .store_artist_photo(
                view,
                first,
                &evidence,
                false,
                asset("A", "first"),
                PHOTO,
                now
            )
            .unwrap()
    );
    let bindings = (1..5_000)
        .map(|n| {
            let name = format!("Invented artist {n:04}");
            let evidence = f.lib.artist_evidence(view, &name).unwrap();
            (evidence.key, evidence.display_hash)
        })
        .collect::<Vec<_>>();
    f.lib.inner.writer.run(move |conn| {
        let tx = conn.transaction()?;
        let first = artist_page_key(view, first);
        for (key, display) in bindings {
            tx.execute(
                "INSERT INTO metadata_cache(kind, subject, provider, input_hash, provider_version, match_version, status, remote_id, format, asset_hash, fetched_at_ms, last_used_at_ms, expires_at_ms)
                SELECT kind, ?1, provider, ?2, provider_version, match_version, status, remote_id, format, asset_hash, fetched_at_ms, last_used_at_ms, expires_at_ms
                FROM metadata_cache WHERE kind='artist_image' AND subject=?3",
                rusqlite::params![key, display, first],
            )?;
        }
        tx.commit()?;
        Ok(())
    }).unwrap();
    let started = std::time::Instant::now();
    let report = f
        .lib
        .artist_photo_backlog(ArtistView::AlbumGroup, now, 2, 0, 0, &active)
        .unwrap();
    eprintln!(
        "5,000 artist groups with photos projected in {:?}",
        started.elapsed()
    );
    assert_eq!(report.total, 5_000);
    assert_eq!(report.with_picture, 5_000);
    assert_eq!(
        report.remaining
            + report.needs_choice
            + report.nothing_found
            + report.failed
            + report.excluded,
        0
    );
}

fn jpeg_fixture(edge: u32, seed: u8) -> Vec<u8> {
    let source = image::RgbImage::from_fn(edge, edge, |x, y| {
        let grain = ((x.wrapping_mul(79) ^ y.wrapping_mul(137)) % 29) as u8;
        image::Rgb([
            (x / 4) as u8 + grain,
            (y / 5) as u8 + grain,
            seed.wrapping_add(((x + y) / 8) as u8),
        ])
    });
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 91)
        .encode_image(&source)
        .unwrap();
    bytes
}

#[test]
fn photo_quota_stops_background_and_foreground_marks_evictions() {
    let f = fixture();
    let view = ArtistView::AlbumGroup;
    let names = [
        "Artist A", "Artist B", "Artist C", "Artist D", "Artist E", "Artist F",
    ];
    upsert(
        &f.lib,
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                record(
                    f.root,
                    &format!("{i}.flac"),
                    tagged("Song", name, "Private album", ALPHA),
                )
            })
            .collect(),
    );
    let now = now_ms();
    let publish = |i: u8, name, mode| {
        let evidence = f.lib.artist_evidence(view, name).unwrap();
        f.lib.publish_artist_photo(
            view,
            name,
            &evidence,
            mode,
            asset("A", &format!("file-{i}")),
            &jpeg_fixture(40, i * 31),
            now,
            None,
        )
    };
    let dir = f._dir.path().join("db/artist-images");
    let bytes = || {
        fs::read_dir(&dir)
            .unwrap()
            .map(|p| p.unwrap().metadata().unwrap().len())
            .sum::<u64>()
    };
    let get = || {
        f.lib
            .artist_photo_backlog(ArtistView::AlbumGroup, now, 10, 0, 0, &Default::default())
            .unwrap()
    };
    assert_eq!(get().remaining, 6);
    assert!(publish(0, names[0], ArtistPhotoMode::Pin).unwrap());
    assert_eq!(get().remaining, 5);
    assert!(publish(1, names[1], ArtistPhotoMode::Background).unwrap());
    assert_eq!(get().remaining, 4);
    assert!(publish(2, names[2], ArtistPhotoMode::Background).unwrap());
    f.lib.set_artist_image_cache_limit(bytes());
    assert_eq!(get().remaining, 3);
    assert_eq!(get().next, names[3..]);
    assert_eq!(
        publish(3, names[3], ArtistPhotoMode::Background)
            .unwrap_err()
            .code(),
        "storage_full"
    );
    assert!(f.lib.artist_image_storage_full());
    assert_eq!(get().remaining, 3);
    assert_eq!(get().with_picture, 3);

    // Touch C last, so the page lookup is allowed to displace B.
    let recent = photo(&f.lib, view, names[2], now);
    assert!(f.lib.read_artist_photo(&recent, 128).unwrap().is_some());
    assert!(publish(3, names[3], ArtistPhotoMode::Auto).unwrap());
    let after = get();
    assert_eq!(after.remaining, 2);
    assert_eq!(after.next, names[4..]);
    assert!(after.excluded >= 1);
    let pin = photo(&f.lib, view, names[0], now);
    assert!(f.lib.read_artist_photo(&pin, 128).unwrap().is_some());
    let evicted = f.lib.artist_evidence(view, names[1]).unwrap();
    assert!(f.lib.artist_was_evicted(&evicted, now).unwrap());
    assert!(
        !f.lib
            .artist_was_evicted(&evicted, now + 31 * 86_400_000)
            .unwrap()
    );
    assert!(publish(1, names[1], ArtistPhotoMode::Auto).unwrap());
    assert!(!f.lib.artist_was_evicted(&evicted, now).unwrap());
    assert!(get().remaining <= after.remaining);
}

#[test]
fn measures_a_700_pixel_artist_bundle_without_duplicate_buckets() {
    let f = fixture();
    let view = ArtistView::AlbumGroup;
    let name = "Invented portrait";
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "picture.flac",
            tagged("Song", name, "Album", ALPHA),
        )],
    );
    let input = jpeg_fixture(700, 37);
    let evidence = f.lib.artist_evidence(view, name).unwrap();
    let now = now_ms();
    assert!(
        f.lib
            .store_artist_photo(
                view,
                name,
                &evidence,
                false,
                asset("A", "photo"),
                &input,
                now
            )
            .unwrap()
    );
    let dir = f._dir.path().join("db/artist-images");
    let files = fs::read_dir(&dir)
        .unwrap()
        .map(|f| f.unwrap())
        .collect::<Vec<_>>();
    let bytes = files
        .iter()
        .map(|f| f.metadata().unwrap().len())
        .sum::<u64>();
    eprintln!(
        "700 px JPEG: input {} bytes, cache {} bytes ({} files)",
        input.len(),
        bytes,
        files.len()
    );
    assert_eq!(files.len(), 5);
    // Exercise the same source below the 512 bucket and check a shared file
    // provides the exact output promised for both larger requests.
    let small = jpeg_fixture(400, 37);
    assert!(
        f.lib
            .store_artist_photo(
                view,
                name,
                &evidence,
                false,
                asset("A", "small"),
                &small,
                now
            )
            .unwrap()
    );
    let reference = photo(&f.lib, view, name, now);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 4);
    assert_eq!(
        f.lib
            .read_artist_photo(&reference, 512)
            .unwrap()
            .unwrap()
            .data,
        f.lib
            .read_artist_photo(&reference, 1024)
            .unwrap()
            .unwrap()
            .data
    );
}

#[test]
fn progressive_jpeg_coefficient_planes_are_bounded_before_decode() {
    fn progressive(edge: u16) -> Vec<u8> {
        let [hi, lo] = edge.to_be_bytes();
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        bytes.extend([1; 64]); // Single quantization table
        bytes.extend([0xff, 0xc2, 0, 11, 8, hi, lo, hi, lo, 1, 1, 0x11, 0]);
        for table in [0, 0x10] {
            bytes.extend([0xff, 0xc4, 0, 20, table, 1]);
            bytes.extend([0; 16]); // One length-1 code for a zero coefficient.
        }
        bytes.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 0, 0, 0x7f]); // DC
        bytes.extend([0xff, 0xda, 0, 8, 1, 1, 0, 1, 63, 0, 0x7f]); // AC
        bytes.extend([0xff, 0xd9]);
        bytes
    }
    let (dimensions, _) =
        crate::cover::thumbnail::prepare_custom_artist_image(&progressive(8)).unwrap();
    assert_eq!(dimensions, (8, 8));
    let large = Library::prepare_custom_artist_image(&progressive(7_000));
    assert_eq!(large.err().unwrap().code(), "image_too_large");
}

#[test]
fn old_wall_clock_deadlines_are_rebased_once_with_their_own_limits() {
    const DAY: i64 = 86_400_000;
    let f = fixture();
    let view = ArtistView::AlbumGroup;
    upsert(
        &f.lib,
        ["False Negative", "False Failure", "False Retry"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                record(
                    f.root,
                    &format!("{i}.flac"),
                    tagged("One", name, "Private album", ALPHA),
                )
            })
            .collect(),
    );
    let now = now_ms();
    let wrong = now + 90 * DAY;
    let for_name = |name| f.lib.artist_evidence(view, name).unwrap();
    f.lib
        .finish_artist_source(
            view,
            "False Negative",
            &for_name("False Negative"),
            wrong,
            "theaudiodb",
            Some("not_found"),
            None,
            ArtistPublication::default(),
        )
        .unwrap();
    f.lib
        .record_artist_attempt(&for_name("False Failure"), "musicbrainz", wrong, false)
        .unwrap();
    f.lib
        .record_artist_attempt(&for_name("False Retry"), "musicbrainz", wrong, true)
        .unwrap();
    f.lib
        .set_metadata_backoff("musicbrainz".into(), 1, wrong)
        .unwrap();
    assert_eq!(
        f.lib.capped_artist_backoff("musicbrainz", now).unwrap().1,
        now + 18 * 60_000
    );
    assert_eq!(
        f.lib
            .capped_artist_backoff("musicbrainz", now + DAY)
            .unwrap()
            .1,
        now + 18 * 60_000
    );
    let shown = f
        .lib
        .artist_image_page(view, "False Negative", &[], now, true)
        .unwrap();
    assert_eq!(shown.lookup_state.as_deref(), Some("not_found"));
    assert_eq!(
        f.lib
            .inner
            .pool
            .read(|conn| Ok(conn.query_row(
                "SELECT count(*) FROM metadata_cache WHERE fetched_at_ms=?1",
                [wrong],
                |row| row.get::<_, u32>(0)
            )?))
            .unwrap(),
        3,
        "reading one page must not correct the whole cache"
    );
    let at = |time| {
        f.lib.cap_artist_cache_times(time).unwrap();
        f.lib
            .artist_photo_backlog(ArtistView::AlbumGroup, time, 10, 0, 0, &Default::default())
            .unwrap()
    };
    let batch = at(now);
    assert_eq!(
        (batch.nothing_found, batch.failed, batch.remaining),
        (1, 1, 1)
    );
    assert!(batch.next.is_empty());
    assert_eq!(at(now + 2_001).next, ["False Retry"]);
    assert_eq!(at(now + DAY + 1).next, ["False Failure", "False Retry"]);
    assert_eq!(at(now + 30 * DAY + 1).remaining, 3);
}

#[test]
fn startup_repairs_an_asset_with_no_remaining_files() {
    let f = fixture();
    let db = f._dir.path().join("db/library.sqlite");
    let store = f._dir.path().join("db/artist-images");
    let name = "Missing bundle";
    let view = ArtistView::AlbumGroup;
    let now = now_ms();
    upsert(
        &f.lib,
        vec![record(
            f.root,
            "track.flac",
            tagged("Song", name, "Private album", ALPHA),
        )],
    );
    let evidence = f.lib.artist_evidence(view, name).unwrap();
    f.lib
        .store_artist_photo(
            view,
            name,
            &evidence,
            false,
            asset("A", "photo"),
            PHOTO,
            now,
        )
        .unwrap();
    assert_eq!(
        f.lib
            .artist_photo_backlog(ArtistView::AlbumGroup, now, 10, 0, 0, &Default::default())
            .unwrap()
            .with_picture,
        1
    );
    drop(f.lib);
    fs::remove_dir_all(store).unwrap();
    let lib = Library::open(&db).unwrap();
    let batch = lib
        .artist_photo_backlog(ArtistView::AlbumGroup, now, 10, 0, 0, &Default::default())
        .unwrap();
    assert_eq!(batch.with_picture, 0);
    assert_eq!(batch.next, [name]);
    let sql = Connection::open(db).unwrap();
    for query in [
        "SELECT count(*) FROM artist_assets",
        "SELECT count(*) FROM metadata_cache WHERE kind='artist_image'",
    ] {
        assert_eq!(sql.query_row(query, [], |r| r.get::<_, u32>(0)).unwrap(), 0);
    }
}

#[test]
fn a_full_device_is_told_apart_from_other_write_failures() {
    use crate::LibraryError;
    let f = fixture();
    let full = f
        .lib
        .inner
        .writer
        .run(|conn| {
            let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            let limit = |pages: i64| {
                conn.query_row(&format!("PRAGMA max_page_count={pages}"), [], |row| {
                    row.get::<_, i64>(0)
                })
            };
            limit(pages)?;
            let result = conn.execute(
                "INSERT INTO metadata_backoff VALUES(hex(zeroblob(2000000)),0,0)",
                [],
            );
            limit(i64::from(u32::MAX) - 1)?;
            result?;
            Ok(())
        })
        .unwrap_err();
    assert!(full.is_device_full(), "{full}");
    let io = |kind: std::io::ErrorKind| LibraryError::Io(kind.into());
    assert!(io(std::io::ErrorKind::StorageFull).is_device_full());
    assert!(!io(std::io::ErrorKind::PermissionDenied).is_device_full());
}

// A library that has been open for a while has planner statistics. They once made
// SQLite pick a plan for the stored results that returned none of them, so "find
// pictures for all artists" asked for the same artists again and again.
#[test]
fn stored_lookup_results_are_found_with_planner_statistics() {
    let f = fixture();
    let view = ArtistView::AlbumGroup;
    let names: Vec<_> = (0..90).map(|n| format!("Invented artist {n:02}")).collect();
    upsert(
        &f.lib,
        names
            .iter()
            .enumerate()
            .map(|(n, artist)| {
                record(
                    f.root,
                    &format!("{n}.flac"),
                    tagged("Song", artist, &format!("Studio album {n}"), ALPHA),
                )
            })
            .collect(),
    );
    let now = now_ms();
    for (n, name) in names.iter().enumerate().take(80) {
        let evidence = f.lib.artist_evidence(view, name).unwrap();
        if n < 60 {
            let state = if n < 50 { "not_found" } else { "needs_choice" };
            let source = if n % 2 == 0 {
                "musicbrainz"
            } else {
                "theaudiodb"
            };
            f.lib
                .finish_artist_source(
                    view,
                    name,
                    &evidence,
                    now,
                    source,
                    Some(state),
                    None,
                    ArtistPublication::default(),
                )
                .unwrap();
        } else {
            f.lib
                .record_artist_attempt(&evidence, "theaudiodb", now, false)
                .unwrap();
        }
    }
    let counts = |lib: &Library| {
        let report = lib
            .artist_photo_backlog(
                ArtistView::AlbumGroup,
                now,
                100,
                0,
                100,
                &Default::default(),
            )
            .unwrap();
        (
            report.nothing_found,
            report.needs_choice,
            report.failed,
            report.remaining,
            report.next.len(),
        )
    };
    assert_eq!(counts(&f.lib), (50, 10, 20, 10, 10));
    let path = f._dir.path().join("db/library.sqlite");
    // The plan also needs several other kinds of rows, as a used library has them.
    let sql = Connection::open(&path).unwrap();
    for kind in [
        "artist_binding",
        "artist_identity",
        "artist_image",
        "artist_rejected",
        "artist_retry",
        "lyrics",
    ] {
        for n in 0..9 {
            sql.execute(
                "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
                 VALUES(?1,?2,'musicbrainz','other','1',1,'ready',?3,?3,?3)",
                rusqlite::params![kind, format!("other {n}"), now + 86_400_000],
            )
            .unwrap();
        }
    }
    sql.execute_batch("ANALYZE").unwrap();
    // A connection reads the statistics when it opens.
    let reopened = Library::open(&path).unwrap();
    assert_eq!(counts(&reopened), (50, 10, 20, 10, 10));
}

#[test]
fn choices_made_for_album_groups_carry_over_to_people_of_the_same_name_once() {
    let crate::tests::Fixture { lib, root, _dir } = fixture();
    let names = ["Alice", "Bob", "Carol/Dave", "Erin"];
    let rows = names
        .into_iter()
        .map(|name| {
            record(
                root,
                &format!("{name}.flac"),
                meta("Song", name, &format!("{name} Album")),
            )
        })
        .collect();
    upsert(&lib, rows);
    let (group, person) = (ArtistView::AlbumGroup, ArtistView::Person);
    let album = lib
        .albums_by_artist("Bob", crate::AlbumSort::Artist, crate::Page::new(0, 10))
        .unwrap()
        .items[0]
        .key
        .clone();
    for (view, name, choice) in [
        (group, "Alice", ArtistChoice::Never),
        (group, "Bob", ArtistChoice::Never),
        (group, "Carol/Dave", ArtistChoice::Review),
        (group, "Erin", ArtistChoice::Never),
        (person, "Erin", ArtistChoice::Review),
    ] {
        let revision = lib
            .artist_image_page(view, name, &[], now_ms(), false)
            .unwrap()
            .choice_revision;
        lib.set_artist_choice(view, name, revision, choice, &[])
            .unwrap();
    }
    // A picture pinned on a group page, as a TheAudioDB pin leaves it, and an album
    // cover (whose real choice needs a cover file), in a library from before the copy.
    let pinned = artist_page_key(group, "Alice");
    let covered = (artist_page_key(group, "Bob"), album.0.clone());
    lib.inner
        .writer
        .run(move |conn| {
            conn.execute(
                "UPDATE metadata_choice SET mode='pin',provider='theaudiodb',remote_id='1:thumb',
                 artist_mbid=?2,file_title='thumb',pinned_version='v1' WHERE subject=?1",
                rusqlite::params![pinned, ALPHA],
            )?;
            conn.execute(
                "UPDATE metadata_choice SET mode='album_cover',album_key=?2 WHERE subject=?1",
                rusqlite::params![covered.0, covered.1],
            )?;
            conn.execute("DELETE FROM meta WHERE key='artist_person_choices_v1'", [])?;
            Ok(())
        })
        .unwrap();
    let page = |lib: &Library, view, name: &str| {
        lib.artist_image_page(view, name, &[], now_ms(), false)
            .unwrap()
    };
    let choice = |lib: &Library, view, name: &str| page(lib, view, name).choice;
    let before = names.map(|name| choice(&lib, group, name));
    let path = _dir.path().join("db/library.sqlite");
    drop(lib);

    let lib = Library::open(&path).unwrap();
    assert!(matches!(
        choice(&lib, person, "Alice"),
        ArtistChoice::Pin { revision: Some(ref v), .. } if v == "v1"
    ));
    assert_eq!(
        choice(&lib, person, "Bob"),
        ArtistChoice::AlbumCover {
            album: album.clone()
        }
    );
    assert_eq!(choice(&lib, person, "Erin"), ArtistChoice::Review);
    // A joined credit names no person; its choice is not guessed onto Carol or Dave.
    assert_eq!(choice(&lib, person, "Carol"), ArtistChoice::Auto);
    assert_eq!(choice(&lib, person, "Dave"), ArtistChoice::Auto);
    assert_eq!(names.map(|name| choice(&lib, group, name)), before);

    // A later change on the person page stays, also when the copy runs again.
    let revision = page(&lib, person, "Alice").choice_revision;
    lib.set_artist_choice(person, "Alice", revision, ArtistChoice::Auto, &[])
        .unwrap();
    lib.inner
        .writer
        .run(|conn| {
            conn.execute("DELETE FROM meta WHERE key='artist_person_choices_v1'", [])?;
            Ok(())
        })
        .unwrap();
    drop(lib);
    let lib = Library::open(&path).unwrap();
    assert_eq!(choice(&lib, person, "Alice"), ArtistChoice::Auto);
    assert_eq!(
        choice(&lib, person, "Bob"),
        ArtistChoice::AlbumCover { album }
    );
}

#[test]
fn automatic_results_of_album_groups_show_on_people_at_once_and_offline() {
    let crate::tests::Fixture { lib, root, _dir } = fixture();
    let names = ["Alice", "Bob", "Carol"];
    let rows = names
        .into_iter()
        .map(|name| {
            record(
                root,
                &format!("{name}.flac"),
                meta("Song", name, &format!("{name} Album")),
            )
        })
        .collect();
    upsert(&lib, rows);
    let (group, person) = (ArtistView::AlbumGroup, ArtistView::Person);
    let now = now_ms();
    // A picture checked 40 days ago: older than an adoption would accept.
    let old = now - 40 * 86_400_000;
    let evidence = lib.artist_evidence(group, "Alice").unwrap();
    assert!(
        lib.store_artist_photo(
            group,
            "Alice",
            &evidence,
            false,
            asset("A", "alice"),
            PHOTO,
            old
        )
        .unwrap()
    );
    for (name, state) in [("Bob", "not_found"), ("Carol", "needs_choice")] {
        let evidence = lib.artist_evidence(group, name).unwrap();
        lib.finish_artist_source(
            group,
            name,
            &evidence,
            now,
            "musicbrainz",
            Some(state),
            None,
            ArtistPublication::default(),
        )
        .unwrap();
    }
    let before = photo(&lib, group, "Alice", now);
    lib.inner
        .writer
        .run(|conn| {
            conn.execute("DELETE FROM meta WHERE key LIKE 'artist_person_%'", [])?;
            Ok(())
        })
        .unwrap();
    let path = _dir.path().join("db/library.sqlite");
    drop(lib);

    let lib = Library::open(&path).unwrap();
    let carried = photo(&lib, person, "Alice", now);
    assert_eq!(carried.content_hash, before.content_hash);
    assert_eq!(carried.checked_at_ms, old);
    assert_eq!(
        lib.artist_photo_state(person, "Alice", now).unwrap(),
        ArtistPhotoState::WithPicture
    );
    let bob = lib.artist_evidence(person, "Bob").unwrap();
    assert_eq!(
        lib.artist_negative(&bob, "musicbrainz", now)
            .unwrap()
            .as_deref(),
        Some("not_found")
    );
    assert_eq!(
        lib.artist_photo_state(person, "Carol", now).unwrap(),
        ArtistPhotoState::NeedsChoice
    );
    assert_eq!(photo(&lib, group, "Alice", now), before);
}

#[test]
fn a_failed_carry_leaves_the_library_usable_and_runs_again_on_the_next_open() {
    let crate::tests::Fixture { lib, root, _dir } = fixture();
    upsert(
        &lib,
        vec![record(root, "a.flac", meta("Song", "Alice", "Album"))],
    );
    let revision = lib
        .artist_image_page(ArtistView::AlbumGroup, "Alice", &[], now_ms(), false)
        .unwrap()
        .choice_revision;
    lib.set_artist_choice(
        ArtistView::AlbumGroup,
        "Alice",
        revision,
        ArtistChoice::Never,
        &[],
    )
    .unwrap();
    lib.inner
        .writer
        .run(|conn| {
            conn.execute("DELETE FROM meta WHERE key LIKE 'artist_person_%'", [])?;
            Ok(())
        })
        .unwrap();
    let path = _dir.path().join("db/library.sqlite");
    drop(lib);
    let choice = |lib: &Library| {
        lib.artist_image_page(ArtistView::Person, "Alice", &[], now_ms(), false)
            .unwrap()
            .choice
    };

    crate::metadata::artist::FAIL_PERSON_CARRY.with(|fail| fail.set(true));
    let lib = Library::open(&path);
    crate::metadata::artist::FAIL_PERSON_CARRY.with(|fail| fail.set(false));
    let lib = lib.unwrap();
    assert_eq!(choice(&lib), ArtistChoice::Auto);
    drop(lib);
    let lib = Library::open(&path).unwrap();
    assert_eq!(choice(&lib), ArtistChoice::Never);
}

/// Opening a library of about 1000 artists and 20,000 tracks, the first time after
/// the move to people and once that is done. Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn opening_a_large_library_carries_pages_quickly() {
    let crate::tests::Fixture { lib, root, _dir } = fixture();
    let rows = (0..20_000)
        .map(|n| {
            let artist = format!("Invented artist {:04}", n % 1000);
            record(
                root,
                &format!("{n}.flac"),
                meta("Song", &artist, &format!("Album {}", n % 2000)),
            )
        })
        .collect();
    upsert(&lib, rows);
    let path = _dir.path().join("db/library.sqlite");
    let unmark = |lib: &Library| {
        lib.inner
            .writer
            .run(|conn| {
                conn.execute("DELETE FROM meta WHERE key LIKE 'artist_person_%'", [])?;
                Ok(())
            })
            .unwrap();
    };
    let open = |label: &str| {
        let started = std::time::Instant::now();
        let lib = Library::open(&path).unwrap();
        eprintln!("{label}: {:?}", started.elapsed());
        lib
    };
    drop(lib);
    let lib = open("open, already carried");
    unmark(&lib);
    drop(lib);
    let lib = open("first open, no lookup results");
    // Every album-group page with a lookup result, as after a search for all artists.
    let now = now_ms();
    for n in 0..1000 {
        let name = format!("Invented artist {n:04}");
        let evidence = lib.artist_evidence(ArtistView::AlbumGroup, &name).unwrap();
        lib.finish_artist_source(
            ArtistView::AlbumGroup,
            &name,
            &evidence,
            now,
            "musicbrainz",
            Some("not_found"),
            None,
            ArtistPublication::default(),
        )
        .unwrap();
    }
    unmark(&lib);
    drop(lib);
    open("first open, 1000 lookup results");
}

#[test]
fn automatic_photos_carry_over_also_when_the_music_is_away_at_that_open() {
    let crate::tests::Fixture { lib, root, _dir } = fixture();
    upsert(
        &lib,
        vec![record(root, "a.flac", meta("Song", "Alice", "Album"))],
    );
    let (group, person) = (ArtistView::AlbumGroup, ArtistView::Person);
    let now = now_ms();
    let evidence = lib.artist_evidence(group, "Alice").unwrap();
    assert!(
        lib.store_artist_photo(
            group,
            "Alice",
            &evidence,
            false,
            asset("A", "alice"),
            PHOTO,
            now
        )
        .unwrap()
    );
    let before = photo(&lib, group, "Alice", now);
    // The SD card was out at the last scan, so the first open after the update finds
    // no available track; the card is back at the next scan.
    lib.inner
        .writer
        .run(|conn| {
            conn.execute("DELETE FROM meta WHERE key LIKE 'artist_person_%'", [])?;
            conn.execute("UPDATE tracks SET available=0", [])?;
            Ok(())
        })
        .unwrap();
    let path = _dir.path().join("db/library.sqlite");
    drop(lib);
    drop(Library::open(&path).unwrap());
    let lib = Library::open(&path).unwrap();
    lib.inner
        .writer
        .run(|conn| {
            conn.execute("UPDATE tracks SET available=1", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        photo(&lib, person, "Alice", now).content_hash,
        before.content_hash
    );
}
