use std::io::{self, Cursor, Write};
use std::sync::Mutex;

use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::Tag;

use super::*;

#[derive(Default)]
struct Capture(Mutex<Vec<u8>>);

impl Write for &Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn scan_logs_one_timing_summary_on_finish_and_cancel() {
    let fixture = crate::tests::fixture();
    let lib = &fixture.lib;
    let root = lib.roots().unwrap().remove(0);
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_full.flac");
    let plain_size = std::fs::copy(&source, root.path.join("plain.flac")).unwrap();
    let art = root.path.join("art.flac");
    std::fs::copy(source, &art).unwrap();
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(256, 256)
        .write_to(&mut png, image::ImageFormat::Bmp)
        .unwrap();
    let png = png.into_inner();
    let picture_bytes = png.len() as u64;
    let mut tagged = lofty::read_from_path(&art).unwrap();
    if tagged.primary_tag().is_none() {
        tagged.insert_tag(Tag::new(tagged.primary_tag_type()));
    }
    tagged.primary_tag_mut().unwrap().push_picture(
        Picture::unchecked(png.clone())
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Bmp)
            .build(),
    );
    tagged.save_to_path(&art, WriteOptions::default()).unwrap();
    let art_size = art.metadata().unwrap().len();

    let logs = Arc::new(Capture::default());
    // With only one dispatcher, tracing registers a new callsite against the current
    // thread's default. Other tests can reach the summary first with logging disabled.
    let _unscoped = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(logs.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        for expected_added in [2, 0] {
            let ScanStart::Started(job) = lib.scan(|_| {}).unwrap() else {
                panic!("expected a new scan");
            };
            let report = job.wait().unwrap();
            assert_eq!((report.added, report.errors), (expected_added, 0));
        }

        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(0);
        let ScanStart::Started(job) = lib
            .scan(move |_| {
                if entered_tx.try_send(()).is_ok() {
                    let _ = release_rx.recv();
                }
            })
            .unwrap()
        else {
            panic!("expected a new scan");
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        job.cancel();
        release_tx.send(()).unwrap();
        assert!(job.wait().unwrap().cancelled);
    });

    let track = lib
        .tracks(&lib.track_ids(&Default::default(), 10).unwrap())
        .unwrap()
        .into_iter()
        .find(|track| track.has_embedded_art)
        .expect("indexed embedded cover");
    assert_eq!(track.cover_revision, None);
    assert_eq!(lib.cover_art(track.id).unwrap().unwrap().data, png);

    let logs = logs.0.lock().unwrap();
    let logs = std::str::from_utf8(&logs).unwrap();
    let lines: Vec<_> = logs
        .lines()
        .filter(|line| line.contains("library scan summary"))
        .collect();
    let [first, unchanged, cancelled] = lines.as_slice() else {
        panic!("expected one summary per scan: {logs}");
    };
    let field = |line: &str, key: &str| {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("missing {key}: {line}"))
            .parse::<f64>()
            .unwrap()
    };
    assert!(first.contains("status=\"finished\""), "{first}");
    assert_eq!(field(first, "audio_files_read"), 2.0);
    assert_eq!(field(first, "files_with_pictures"), 1.0);
    assert_eq!(field(first, "picture_bytes_skipped"), picture_bytes as f64);
    assert!(field(first, "tag_read_bytes") < picture_bytes as f64);
    assert_eq!(field(first, "picture_fallback_files"), 0.0);
    assert!((1.0..=2.0).contains(&field(first, "audio_workers")));
    let wall = field(first, "wall_ms");
    for key in ["enum_ms", "db_ms"] {
        let time = field(first, key);
        assert!(time > 0.0 && time <= wall, "{first}");
    }
    for key in ["open_ms", "parse_ms"] {
        assert!(field(first, key) > 0.0, "{first}");
    }
    assert!(first.contains("\"art.flac\"(open="), "{first}");
    assert!(
        first.contains(&format!(" size={art_size}B pic_skipped={picture_bytes}B)")),
        "{first}"
    );
    assert!(first.contains("\"plain.flac\"(open="), "{first}");
    assert!(
        first.contains(&format!(" size={plain_size}B pic_skipped=0B)")),
        "{first}"
    );

    assert!(unchanged.contains("status=\"finished\""), "{unchanged}");
    assert!(cancelled.contains("status=\"cancelled\""), "{cancelled}");
    for line in [unchanged, cancelled] {
        assert_eq!(field(line, "audio_workers"), 0.0);
        assert_eq!(field(line, "audio_files_read"), 0.0);
        assert_eq!(field(line, "tag_read_bytes"), 0.0);
        assert!(line.contains("slowest=[]"), "{line}");
    }
}
