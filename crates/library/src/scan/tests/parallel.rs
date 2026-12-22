use std::fs;

use crate::tests::{UI, storage::RecordingStorage};
use crate::{Library, OpenOptions, Track};

use super::*;

const WAIT: Duration = Duration::from_secs(5);

fn audio_fixture(path: &Path) {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_full.flac");
    fs::copy(source, path).unwrap();
}

fn open(
    db: &Path,
    music: &Path,
    workers: usize,
    delay: Duration,
) -> (Library, RootId, Arc<RecordingStorage>) {
    let backend = Arc::new(RecordingStorage::for_scan(workers, delay));
    let lib = Library::open_with(db, OpenOptions::with_storage(backend.backends())).unwrap();
    let root = lib.add_root(music, UI).unwrap().value;
    (lib, root, backend)
}

fn start(lib: &Library) -> ScanHandle {
    let ScanStart::Started(job) = lib.scan(|_| {}).unwrap() else {
        panic!("expected a new scan");
    };
    job
}

#[test]
fn parallel_scan_matches_serial_rows_ids_and_errors_with_cue_folders() {
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("music");
    for dir in ["album-a", "album-b", "singles"] {
        fs::create_dir_all(music.join(dir)).unwrap();
        audio_fixture(&music.join(dir).join("a.flac"));
        audio_fixture(&music.join(dir).join("z.flac"));
    }
    for dir in ["album-a", "album-b"] {
        fs::write(
            music.join(dir).join("album.cue"),
            concat!(
                "FILE a.flac WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\n",
                "TRACK 02 AUDIO\nINDEX 01 00:00:01\n",
                "FILE z.flac WAVE\nTRACK 03 AUDIO\nINDEX 01 00:00:00\n",
                "TRACK 04 AUDIO\nINDEX 01 00:00:01\n",
            ),
        )
        .unwrap();
    }
    for name in ["m-broken.flac", "n-broken.flac"] {
        fs::write(music.join("singles").join(name), b"broken").unwrap();
    }
    let scan = |workers| {
        let (lib, _, backend) = open(
            &temp.path().join(format!("{workers}.sqlite")),
            &music,
            workers,
            Duration::ZERO,
        );
        if workers > 1 {
            let (later_started, later_seen) = crossbeam_channel::bounded(1);
            *lib.inner.hooks.scan_audio_opened.lock().unwrap() = Some(Arc::new(move |_, path| {
                if path == "singles/a.flac" {
                    later_seen.recv_timeout(WAIT).unwrap();
                } else if path == "singles/z.flac" {
                    later_started.send(()).unwrap();
                }
            }));
        }
        let report = start(&lib).wait().unwrap();
        assert_eq!((report.added, report.scanned, report.errors), (10, 8, 2));
        assert!(report.first_errors[0].path.ends_with("m-broken.flac"));
        assert!(report.first_errors[1].path.ends_with("n-broken.flac"));
        let ids = lib.track_ids(&Default::default(), 100).unwrap();
        let tracks = lib.tracks(&ids).unwrap();
        assert_eq!(tracks.iter().filter(|t| t.cue.is_some()).count(), 8);
        backend.calls.lock().unwrap().clear();
        let unchanged = start(&lib).wait().unwrap();
        assert_eq!((unchanged.added, unchanged.updated), (0, 0));
        assert!(
            backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(op, path)| *op == "open_regular" && is_audio(path))
                .all(|(_, path)| path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains("broken"))
        );
        let rows_in_write_order: Vec<Track> = lib
            .tracks(
                &lib.inner
                    .pool
                    .read(|conn| {
                        Ok(conn
                            .prepare("SELECT id FROM tracks ORDER BY id")?
                            .query_map([], |row| row.get(0).map(TrackId))?
                            .collect::<rusqlite::Result<Vec<_>>>()?)
                    })
                    .unwrap(),
            )
            .unwrap();
        let normalize = |mut rows: Vec<Track>| {
            for row in &mut rows {
                assert!(row.added_at > 0);
                assert_eq!(row.updated_at, row.added_at);
                row.added_at = 0;
                row.updated_at = 0;
            }
            rows
        };
        let tracks = normalize(tracks);
        let rows_in_write_order = normalize(rows_in_write_order);
        (ids, tracks, rows_in_write_order, report.first_errors)
    };

    assert_eq!(scan(1), scan(6));
}

#[test]
fn parallel_scan_resolves_embedded_and_folder_covers() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::tag::Tag;

    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("music");
    fs::create_dir_all(music.join("embedded")).unwrap();
    fs::create_dir_all(music.join("folder")).unwrap();

    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(256, 256)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let png = png.into_inner();

    let art_path = music.join("embedded/cover_track.flac");
    audio_fixture(&art_path);
    let mut tagged = lofty::read_from_path(&art_path).unwrap();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
    }
    tagged.primary_tag_mut().unwrap().push_picture(
        Picture::unchecked(png.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Png)
            .build(),
    );
    tagged
        .save_to_path(&art_path, WriteOptions::default())
        .unwrap();

    audio_fixture(&music.join("folder/plain.flac"));
    let folder_cover = b"\xff\xd8\xff\xd9";
    fs::write(music.join("folder/cover.jpg"), folder_cover).unwrap();

    let (lib, _, _) = open(&temp.path().join("db.sqlite"), &music, 6, Duration::ZERO);
    let report = start(&lib).wait().unwrap();
    assert_eq!((report.added, report.scanned, report.errors), (2, 2, 0));

    let tracks = lib
        .tracks(&lib.track_ids(&Default::default(), 10).unwrap())
        .unwrap();
    let embedded = tracks
        .iter()
        .find(|t| t.rel_path == "embedded/cover_track.flac")
        .unwrap();
    assert!(embedded.has_embedded_art);
    assert_eq!(embedded.cover_revision, None);
    let cover = lib.cover_art(embedded.id).unwrap().unwrap();
    assert_eq!(cover.mime, "image/png");
    assert_eq!(cover.data, png);
    let thumb = lib.cover_thumbnail(embedded.id, 128).unwrap().unwrap();
    assert!(!thumb.data.is_empty());

    let folder = tracks
        .iter()
        .find(|t| t.rel_path == "folder/plain.flac")
        .unwrap();
    assert!(!folder.has_embedded_art);
    assert!(folder.has_folder_art);
    let folder_art = lib.cover_art(folder.id).unwrap().unwrap();
    assert_eq!(folder_art.mime, "image/jpeg");
    assert_eq!(folder_art.data, folder_cover);
}

#[test]
fn parallel_scan_cancel_and_root_release_drain_open_descriptors() {
    for release_root in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let music = temp.path().join("music");
        fs::create_dir(&music).unwrap();
        let old = music.join("old.flac");
        audio_fixture(&old);
        let (lib, root, backend) = open(&temp.path().join("db.sqlite"), &music, 6, Duration::ZERO);
        assert_eq!(start(&lib).wait().unwrap().added, 1);
        let known = lib.track_ids(&Default::default(), 100).unwrap()[0];
        fs::remove_file(&old).unwrap();
        for n in 0..24 {
            audio_fixture(&music.join(format!("{n:02}.flac")));
        }
        backend.calls.lock().unwrap().clear();
        let (opened, ready) = crossbeam_channel::bounded(6);
        let (resume, proceed) = crossbeam_channel::bounded::<()>(0);
        *lib.inner.hooks.scan_audio_opened.lock().unwrap() = Some(Arc::new(move |_, _| {
            opened.send(()).unwrap();
            let _ = proceed.recv_timeout(WAIT);
        }));
        let job = start(&lib);
        for _ in 0..6 {
            ready.recv_timeout(WAIT).unwrap();
        }
        if release_root {
            assert!(lib.suspend_root(root).unwrap());
        } else {
            job.cancel();
        }
        assert!(!lib.wait_root_idle(root, Duration::ZERO).unwrap());
        #[cfg(target_os = "linux")]
        assert_eq!(open_fds(&music), 6);
        drop(resume);
        let report = job.wait().unwrap();
        assert_eq!(report.cancelled, !release_root);
        assert_eq!((report.added, report.removed, report.errors), (0, 0, 0));
        assert!(lib.wait_root_idle(root, Duration::ZERO).unwrap());
        #[cfg(target_os = "linux")]
        assert_eq!(open_fds(&music), 0);
        assert!(lib.track(known).unwrap().unwrap().available);
        let calls = backend.calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(op, path)| *op == "open_regular" && is_audio(path))
                .count(),
            6
        );
    }
}

#[cfg(target_os = "linux")]
fn open_fds(music: &Path) -> usize {
    let music = music.canonicalize().unwrap();
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.path().read_link().ok())
        .filter(|path| path.starts_with(&music))
        .count()
}

#[test]
fn first_scan_with_saf_open_latency() {
    const TRACKS: u64 = 48;
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("music");
    fs::create_dir(&music).unwrap();
    for n in 0..TRACKS {
        audio_fixture(&music.join(format!("{n:02}.flac")));
    }
    let measure = |workers| {
        let (lib, _, backend) = open(
            &temp.path().join(format!("{workers}.sqlite")),
            &music,
            workers,
            Duration::from_millis(30),
        );
        let start_at = Instant::now();
        let report = start(&lib).wait().unwrap();
        assert_eq!(
            (report.scanned, report.added, report.errors),
            (TRACKS, TRACKS, 0)
        );
        let elapsed = start_at.elapsed();
        let ids = lib.track_ids(&Default::default(), 100).unwrap();
        let mut tracks = lib.tracks(&ids).unwrap();
        for track in &mut tracks {
            track.added_at = 0;
            track.updated_at = 0;
        }
        (elapsed, backend.max_concurrent_opens(), ids, tracks)
    };
    let (serial, serial_max_open, serial_ids, serial_tracks) = measure(1);
    let (parallel, parallel_max_open, parallel_ids, parallel_tracks) = measure(6);
    eprintln!(
        "48 files, 30 ms/open: serial {serial:.3?}, 6 workers {parallel:.3?} ({:.2}x), max_open {parallel_max_open}",
        serial.as_secs_f64() / parallel.as_secs_f64()
    );
    assert_eq!(serial_max_open, 1);
    assert!((2..=6).contains(&parallel_max_open));
    assert_eq!(parallel_ids, serial_ids);
    assert_eq!(parallel_tracks, serial_tracks);
}
