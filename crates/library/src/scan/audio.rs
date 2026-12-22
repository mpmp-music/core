use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;
use std::thread;

use crossbeam_channel::{Receiver, Sender, bounded};

use super::timing::CountingReader;
use super::*;

type AudioResult = std::result::Result<TrackMeta, TagError>;
/// The file and whether its audio properties need reading.
type AudioRead<'a> = (&'a Found, bool);
type Job<'a> = (AudioRead<'a>, Sender<AudioResult>);

struct Reader<'a> {
    inner: &'a Inner,
    root: &'a Root,
    cancel: &'a AtomicBool,
    forced: Option<&'static Encoding>,
    stop: AtomicBool,
    timing: Mutex<ScanTiming>,
}

impl Reader<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
            || self.cancel.load(Ordering::Relaxed)
            || self.inner.file_access.released(self.root.id)
    }

    fn check(&self) -> io::Result<()> {
        if self.stopped() {
            // Read::read_exact retries Interrupted.
            return Err(io::Error::other("audio read stopped"));
        }
        Ok(())
    }

    fn read(&self, (found, properties): AudioRead<'_>) -> AudioResult {
        self.check()?;
        let _access = self
            .inner
            .file_access
            .acquire(self.root.id)
            .ok_or_else(|| io::Error::other("scan root released"))?;
        let path = self.root.path.join(&found.rel_path);
        let mut sample = super::timing::AudioTiming::default();
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            #[cfg(all(test, feature = "desktop-fs"))]
            {
                let panic = self
                    .inner
                    .hooks
                    .panic_audio_reader
                    .lock()
                    .unwrap()
                    .as_deref()
                    == Some(&path);
                assert!(!panic, "injected audio reader panic");
                if self.inner.hooks.fail_audio_read.lock().unwrap().as_deref() == Some(&path) {
                    return Err(TagError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "temporary reader failure",
                    )));
                }
            }
            self.check()?;
            sample.attempted_open = true;
            let file = open_regular(self.inner, &mut sample.open, &path)?;
            self.check()?;
            #[cfg(all(test, feature = "desktop-fs"))]
            {
                let hook = self.inner.hooks.scan_audio_opened.lock().unwrap().clone();
                if let Some(hook) = hook {
                    hook(self.root.id, &found.rel_path);
                }
            }
            sample.attempted_read = true;
            let meta = measure(&mut sample.parse, || {
                crate::tags::read::read_scan_track(
                    CountingReader {
                        file,
                        bytes: &mut sample.bytes,
                        check: &|| self.check(),
                    },
                    self.forced,
                    &mut sample.picture_bytes_skipped,
                    properties,
                )
            })?;
            sample.has_picture = meta.has_embedded_art;
            Ok(meta)
        }))
        .unwrap_or(Err(TagError::Panicked));
        self.timing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_file(self.root.id, found, sample);
        result
    }
}

pub(super) struct AudioReads<'a> {
    reader: &'a Reader<'a>,
    remaining: std::slice::Iter<'a, AudioRead<'a>>,
    queue: Option<Sender<Job<'a>>>,
    pending: VecDeque<(&'a Found, Receiver<AudioResult>)>,
}

impl<'a> AudioReads<'a> {
    fn enqueue(&mut self) -> Result<()> {
        if let Some(&read) = self.remaining.next() {
            let (tx, rx) = bounded(1);
            self.queue
                .as_ref()
                .unwrap()
                .send((read, tx))
                .map_err(|_| LibraryError::ScanPanicked)?;
            self.pending.push_back((read.0, rx));
        }
        Ok(())
    }

    pub(super) fn read(&mut self, scanner: &Scanner<'_>, file: &Found) -> Result<AudioResult> {
        let root = self.reader.root.id;
        scanner.check_root(root)?;
        let result = if self.queue.is_some() {
            let (queued, rx) = self.pending.pop_front().expect("scheduled audio read");
            assert_eq!(queued.rel_path, file.rel_path);
            let result = rx.recv().map_err(|_| LibraryError::ScanPanicked)?;
            scanner.check_root(root)?;
            self.enqueue()?;
            result
        } else {
            let queued = *self.remaining.next().expect("scheduled serial audio read");
            assert_eq!(queued.0.rel_path, file.rel_path);
            self.reader.read(queued)
        };
        scanner.check_root(root)?;
        Ok(result)
    }
}

impl Drop for AudioReads<'_> {
    fn drop(&mut self) {
        self.reader.stop.store(true, Ordering::Relaxed);
    }
}

impl Scanner<'_> {
    pub(super) fn with_audio_reads<T>(
        &mut self,
        root: &Root,
        forced: Option<&'static Encoding>,
        files: &[AudioRead<'_>],
        consume: impl FnOnce(&mut Self, &mut AudioReads<'_>) -> Result<T>,
    ) -> Result<T> {
        let reader = Reader {
            inner: self.inner,
            root,
            cancel: self.cancel,
            forced,
            stop: AtomicBool::new(false),
            timing: Mutex::default(),
        };
        let workers = self
            .inner
            .storage
            .files
            .scan_workers()
            .get()
            .min(files.len());
        self.timing.audio_workers = self.timing.audio_workers.max(workers);
        let result = thread::scope(|scope| {
            let mut reads = AudioReads {
                reader: &reader,
                remaining: files.iter(),
                queue: None,
                pending: VecDeque::new(),
            };
            if workers > 1 {
                let (tx, rx) = bounded::<Job<'_>>(workers);
                reads.queue = Some(tx);
                for _ in 0..workers {
                    let rx = rx.clone();
                    let reader = &reader;
                    thread::Builder::new()
                        .name("library-scan-audio".into())
                        .spawn_scoped(scope, move || {
                            for (file, reply) in rx {
                                let _ = reply.send(reader.read(file));
                            }
                        })?;
                    reads.enqueue()?;
                }
            }
            consume(self, &mut reads)
        });
        // Include speculative reads and partially completed reads when cancellation
        // or root release prevents their results from reaching the writer.
        self.timing.merge_audio(reader.timing.into_inner().unwrap());
        result
    }
}
