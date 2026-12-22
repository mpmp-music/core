use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use super::*;

const SLOW_FILE_LIMIT: usize = 10;

#[derive(Default)]
pub(super) struct ScanTiming {
    pub(super) enumeration: Duration,
    pub(super) open: Duration,
    pub(super) parse: Duration,
    pub(super) db: Duration,
    pub(super) files_read: u64,
    pub(super) tag_read_bytes: u64,
    pub(super) files_with_pictures: u64,
    picture_bytes_skipped: u64,
    picture_fallback_files: u64,
    pub(super) audio_workers: usize,
    slowest: SlowFiles,
}

#[derive(Default)]
pub(super) struct AudioTiming {
    pub(super) open: Duration,
    pub(super) parse: Duration,
    pub(super) bytes: u64,
    pub(super) picture_bytes_skipped: u64,
    pub(super) attempted_open: bool,
    pub(super) attempted_read: bool,
    pub(super) has_picture: bool,
}

impl ScanTiming {
    pub(super) fn record_file(&mut self, root: RootId, file: &Found, sample: AudioTiming) {
        self.open += sample.open;
        self.parse += sample.parse;
        self.files_read += u64::from(sample.attempted_read);
        self.tag_read_bytes += sample.bytes;
        self.files_with_pictures += u64::from(sample.has_picture);
        self.picture_fallback_files +=
            u64::from(sample.has_picture && sample.picture_bytes_skipped == 0);
        self.picture_bytes_skipped += sample.picture_bytes_skipped;
        if sample.attempted_open {
            self.slowest.insert(SlowFile {
                root,
                path: file.display().into(),
                open: sample.open,
                parse: sample.parse,
                size: file.size,
                picture_bytes_skipped: sample.picture_bytes_skipped,
            });
        }
    }

    pub(super) fn merge_audio(&mut self, other: Self) {
        self.open += other.open;
        self.parse += other.parse;
        self.files_read += other.files_read;
        self.tag_read_bytes += other.tag_read_bytes;
        self.files_with_pictures += other.files_with_pictures;
        self.picture_fallback_files += other.picture_fallback_files;
        self.picture_bytes_skipped += other.picture_bytes_skipped;
        for file in other.slowest.0 {
            self.slowest.insert(file);
        }
    }

    pub(super) fn log(
        &self,
        wall: Duration,
        id: ScanId,
        status: &str,
        passes: u32,
        coalesced: u32,
        progress: ScanProgress,
    ) {
        tracing::info!(
            scan = id.0,
            status,
            passes,
            coalesced,
            wall_ms = %format_args!("{:.3}", ms(wall)),
            enum_ms = %format_args!("{:.3}", ms(self.enumeration)),
            audio_workers = self.audio_workers,
            open_ms = %format_args!("{:.3}", ms(self.open)),
            parse_ms = %format_args!("{:.3}", ms(self.parse)),
            db_ms = %format_args!("{:.3}", ms(self.db)),
            audio_files_read = self.files_read,
            tag_read_bytes = self.tag_read_bytes,
            files_with_pictures = self.files_with_pictures,
            picture_fallback_files = self.picture_fallback_files,
            picture_bytes_skipped = self.picture_bytes_skipped,
            ?progress,
            slowest = %self.slowest,
            "library scan summary"
        );
    }
}

#[derive(Default)]
struct SlowFiles(Vec<SlowFile>);

impl SlowFiles {
    fn insert(&mut self, file: SlowFile) {
        let total = file.open + file.parse;
        let position = self.0.partition_point(|old| old.open + old.parse >= total);
        if position < SLOW_FILE_LIMIT {
            if self.0.len() == SLOW_FILE_LIMIT {
                self.0.pop();
            }
            self.0.insert(position, file);
        }
    }
}

struct SlowFile {
    root: RootId,
    path: Box<str>,
    open: Duration,
    parse: Duration,
    size: u64,
    picture_bytes_skipped: u64,
}

impl fmt::Display for SlowFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (index, file) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str(", ")?;
            }
            write!(f, "r{}:", file.root.0)?;
            write_path(f, &file.path)?;
            write!(
                f,
                "(open={:.3}ms parse={:.3}ms size={}B pic_skipped={}B)",
                ms(file.open),
                ms(file.parse),
                file.size,
                file.picture_bytes_skipped,
            )?;
        }
        f.write_str("]")
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn write_path(f: &mut fmt::Formatter<'_>, path: &str) -> fmt::Result {
    // Android diagnostics retain 2 KiB per event. Bound escaped paths and keep the filename.
    let mut remaining = 80_usize;
    let mut start = path.len();
    for (index, ch) in path.char_indices().rev() {
        let bytes = ch.escape_debug().map(char::len_utf8).sum::<usize>();
        let Some(left) = remaining.checked_sub(bytes) else {
            break;
        };
        remaining = left;
        start = index;
    }
    f.write_char('"')?;
    if start != 0 {
        f.write_char('…')?;
    }
    for ch in path[start..].chars().flat_map(char::escape_debug) {
        f.write_char(ch)?;
    }
    f.write_char('"')
}

/// Accumulates a call's elapsed time even if an audio reader unwinds.
pub(super) fn measure<T>(elapsed: &mut Duration, call: impl FnOnce() -> T) -> T {
    struct Timer<'a>(&'a mut Duration, Instant);
    impl Drop for Timer<'_> {
        fn drop(&mut self) {
            *self.0 += self.1.elapsed();
        }
    }
    let _timer = Timer(elapsed, Instant::now());
    call()
}

pub(super) fn open_regular(inner: &Inner, elapsed: &mut Duration, path: &Path) -> io::Result<File> {
    measure(elapsed, || inner.storage.files.open_regular(path, false))
        .map(|opened| opened.file)
        .map_err(io::Error::other)
}

/// Counts physical bytes returned to the scan tag probe and parser, including rereads.
pub(super) struct CountingReader<'a> {
    pub(super) file: File,
    pub(super) bytes: &'a mut u64,
    pub(super) check: &'a dyn Fn() -> io::Result<()>,
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (self.check)()?;
        let read = self.file.read(buf)?;
        *self.bytes += read as u64;
        Ok(read)
    }
}

impl Seek for CountingReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        (self.check)()?;
        self.file.seek(pos)
    }
}
