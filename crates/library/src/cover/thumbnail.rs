//! Cover thumbnails (docs/design/media-resources.md): a cover is decoded, shrunk to
//! one of a few sizes and kept in a disk cache next to the database, keyed by the SHA-256
//! of the original image, so the tracks of an album that embed one picture share one file.
//!
//! The image bytes are untrusted: decoding is bounded in dimensions and memory and runs
//! under `catch_unwind`. Whenever no thumbnail can or need be made, the caller gets the
//! original back.

use std::fs::{self, OpenOptions};
use std::io::{self, Cursor};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, Limits};
use sha2::{Digest, Sha256};

use crate::TrackId;
use crate::cover::{self, CoverArt, sniff_mime};
use crate::db::reads::CoverLocation;

/// Default upper bound of the cache's total size.
pub const DEFAULT_COVER_CACHE_BYTES: u64 = 512 * 1024 * 1024;

/// Longest edges (pixels) a thumbnail can have; a request is rounded up to one of them.
pub(crate) const BUCKETS: [u32; 4] = [128, 256, 512, 1024];

/// JPEG quality of generated thumbnails.
const JPEG_QUALITY: u8 = 85;

/// Largest width and height of an original that is decoded.
const MAX_DIMENSION: u32 = 16384;

/// Largest allocation a decoder may make for an original.
const MAX_ALLOC: u64 = 256 * 1024 * 1024;

/// Prefix of in-flight files in the cache folder; they are not cache entries.
const TEMP_PREFIX: &str = ".tmp-";

/// Age after which a temp file found by the first scan is a leftover of a crash.
const STALE_TEMP: Duration = Duration::from_secs(3600);

/// The smallest bucket that holds `max_edge` pixels; `None` above the largest (the original
/// is served then). 0 counts as the smallest bucket.
fn bucket_for(max_edge: u32) -> Option<u32> {
    BUCKETS.into_iter().find(|&bucket| max_edge <= bucket)
}

/// The formats that are decoded, by header; anything else is served as it is.
fn is_decodable(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp" | "image/bmp"
    )
}

/// Lower-case hex of the first 16 bytes of the SHA-256 of `data`.
fn cache_key(data: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(data)[..16]
        .iter()
        .fold(String::with_capacity(32), |mut key, byte| {
            let _ = write!(key, "{byte:02x}");
            key
        })
}

fn mime_of(png: bool) -> &'static str {
    if png { "image/png" } else { "image/jpeg" }
}

/// What making a thumbnail came to.
enum Made {
    /// The original is no larger than the bucket: serve it unchanged.
    Original,
    Thumbnail {
        data: Vec<u8>,
        png: bool,
    },
}

/// The thumbnail folder and its size accounting.
pub(crate) struct ThumbnailCache {
    dir: PathBuf,
    /// Upper bound of the total size of the cache files, in bytes.
    cap: AtomicU64,
    /// Total size of the cache files: `None` until the first scan of the folder (made by the
    /// first thing that adds a file), then kept up to date by adding and evicting.
    total: Mutex<Option<u64>>,
    /// Makes temp file names unique within this process.
    next_temp: AtomicU64,
    sources: SourceIndex,
}

mod sources;
pub(crate) use sources::ProviderCoverVersions;
use sources::{Reference, SourceIndex};

impl ThumbnailCache {
    pub(crate) fn new(dir: PathBuf) -> Self {
        ThumbnailCache {
            sources: SourceIndex::new(dir.join("sources")),
            dir,
            cap: AtomicU64::new(DEFAULT_COVER_CACHE_BYTES),
            total: Mutex::new(None),
            next_temp: AtomicU64::new(0),
        }
    }

    /// Sets the size the cache is kept under; files are only evicted when one is added.
    pub(crate) fn set_cap(&self, bytes: u64) {
        self.cap.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn store_provider_versions(&self, root: &Path, versions: ProviderCoverVersions) {
        self.sources.store_provider_versions(root, versions);
    }

    pub(crate) fn read(
        &self,
        storage: &dyn mpmp_storage::LibraryStorage,
        id: TrackId,
        location: &CoverLocation,
        path: &Path,
        max_edge: u32,
    ) -> io::Result<Option<CoverArt>> {
        let Some(bucket) = bucket_for(max_edge) else {
            return cover::read_cover_in(storage, path);
        };
        let provider = storage.media_uri(path).ok().flatten().is_some();
        // Provider metadata comes from the scan; local paths can be stat'ed without opening.
        let track_stamp = || {
            let local = if provider {
                None
            } else {
                Some(local_stamp(path)?)
            };
            if provider && location.mtime_ms < 0 {
                return None;
            }
            version_key((
                path,
                location.size,
                location.mtime_ms,
                location.metadata_revision,
                &location.cover_revision,
                local,
            ))
        };
        let track = track_stamp();
        let folder_version = |candidate: &cover::FolderCandidate| {
            if provider {
                let key = candidate.path.file_name()?.to_str()?;
                let stamp = self.sources.provider_version(&location.root_path, key)?;
                version_key((&candidate.path, stamp))
            } else {
                version_key((&candidate.path, local_stamp(&candidate.path)?))
            }
        };
        let reference = self
            .sources
            .reference(id)
            .filter(|reference| Some(&reference.track) == track.as_ref());
        if let Some(reference) = &reference
            && reference.folder.is_none()
            && let Some(image) = self.lookup(&reference.image_key, bucket)
        {
            touch(&self.sources.reference_path(id));
            return Ok(Some(image));
        }

        // Resolve the provider's sibling list once, following the same selection as cover_art.
        let siblings = storage.sibling_files(path)?;
        let from_provider = siblings.is_some();
        let provider_storage = from_provider.then_some(storage);
        let folder_candidate = || match &siblings {
            Some(siblings) => Ok(cover::provider_candidate(siblings)),
            None => path
                .parent()
                .map(cover::local_candidate)
                .transpose()
                .map(Option::flatten),
        };
        // A failed folder probe must not prevent a successful embedded read.
        let mut candidate = None;
        if let Some(reference) = reference
            .as_ref()
            .filter(|reference| reference.folder.is_some())
        {
            let selected = folder_candidate();
            let stamp = selected
                .as_ref()
                .ok()
                .and_then(|c| c.as_ref())
                .and_then(folder_version);
            if stamp == reference.folder
                && let Some(image) = self.lookup(&reference.image_key, bucket)
            {
                touch(&self.sources.reference_path(id));
                return Ok(Some(image));
            }
            candidate = Some(selected);
        }
        let embedded = cover::try_embedded(path, || {
            if from_provider {
                cover::embedded_in(storage, path)
            } else {
                cover::embedded_cover(path)
            }
        });
        let (original, folder, cacheable) = match embedded {
            Ok(Some(image)) => (image, None, true),
            other => {
                let selected = match candidate {
                    Some(result) => result?,
                    None => folder_candidate()?,
                };
                let Some(candidate) = selected else {
                    return Ok(None);
                };
                let stamp = folder_version(&candidate);
                let Some(image) = candidate.read(provider_storage)? else {
                    return Ok(None);
                };
                let cacheable =
                    other.is_ok() && stamp.is_some() && stamp == folder_version(&candidate);
                (image, stamp, cacheable)
            }
        };
        let (image, key) = self.make_thumbnail(original, max_edge);
        if cacheable
            && let (Some(track), Some(image_key)) = (track, key)
            && Some(&track) == track_stamp().as_ref()
        {
            let newest = Reference {
                track,
                folder,
                image_key,
            };
            if reference.as_ref() != Some(&newest)
                && let Err(err) = self.store_reference(id, bucket, &newest, &image)
            {
                tracing::debug!(%err, "cover source not cached");
            }
        }
        Ok(Some(image))
    }

    /// The thumbnail of `original` for a longest edge of `max_edge` pixels (rounded up to a
    /// bucket), from the cache or made now. The original itself when it is above the
    /// largest bucket, not larger than the bucket, not a decodable format, or fails to
    /// decode. Blocks on the calling thread while decoding.
    #[cfg(all(test, feature = "desktop-fs"))]
    fn thumbnail(&self, original: CoverArt, max_edge: u32) -> CoverArt {
        self.make_thumbnail(original, max_edge).0
    }

    fn make_thumbnail(&self, original: CoverArt, max_edge: u32) -> (CoverArt, Option<String>) {
        let Some(bucket) = bucket_for(max_edge) else {
            return (original, None);
        };
        let mime = sniff_mime(&original.data);
        if !is_decodable(mime) {
            tracing::debug!(mime, "cover is not a format to make thumbnails of");
            return (original, None);
        }
        let key = cache_key(&original.data);
        if let Some(cached) = self.lookup(&key, bucket) {
            return (cached, Some(key));
        }
        let made = panic::catch_unwind(AssertUnwindSafe(|| make(&original.data, bucket)))
            .unwrap_or_else(|_| Err("image decoder panicked".to_owned()));
        match made {
            Ok(Made::Original) => (original, None),
            Ok(Made::Thumbnail { data, png }) => {
                let saved = match self.store(&key, bucket, png, &data) {
                    Ok(()) => Some(key),
                    Err(err) => {
                        tracing::debug!(
                            %err, dir = %self.dir.display(), "cover thumbnail not cached"
                        );
                        None
                    }
                };
                (
                    CoverArt {
                        mime: mime_of(png).to_owned(),
                        data,
                    },
                    saved,
                )
            }
            Err(err) => {
                tracing::debug!(%err, "no cover thumbnail, serving the original");
                (original, None)
            }
        }
    }

    fn entry_path(&self, key: &str, bucket: u32, png: bool) -> PathBuf {
        let ext = if png { "png" } else { "jpg" };
        self.dir.join(format!("{key}-{bucket}.{ext}"))
    }

    /// The cached thumbnail, if there is one; marks it as used now.
    fn lookup(&self, key: &str, bucket: u32) -> Option<CoverArt> {
        [false, true].into_iter().find_map(|png| {
            let path = self.entry_path(key, bucket, png);
            let data = crate::cover::bounded_image(&path).ok()??;
            // These files are generated by our encoders. Ignore an empty or incomplete
            // cache entry before it can hide an otherwise readable original.
            let complete = if png {
                data.starts_with(b"\x89PNG\r\n\x1a\n")
                    && data.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82")
            } else {
                data.starts_with(&[0xff, 0xd8, 0xff]) && data.ends_with(&[0xff, 0xd9])
            };
            if !complete {
                tracing::warn!(path = %path.display(), "incomplete cover thumbnail cache entry");
                return None;
            }
            touch(&path);
            Some(CoverArt {
                mime: mime_of(png).to_owned(),
                data,
            })
        })
    }

    /// Writes a new cache file (through a temp file and a rename, so a reader never sees a
    /// partial one and two writers of the same entry do no harm) and keeps the cache under
    /// its cap.
    fn store(&self, key: &str, bucket: u32, png: bool, data: &[u8]) -> io::Result<()> {
        let path = self.entry_path(key, bucket, png);
        self.store_entry(&path, data, None)
    }

    fn store_reference(
        &self,
        id: TrackId,
        bucket: u32,
        reference: &Reference,
        image: &CoverArt,
    ) -> io::Result<()> {
        let path = self.sources.reference_path(id);
        let image_path = self.entry_path(&reference.image_key, bucket, image.mime == "image/png");
        self.store_entry(&path, &serde_json::to_vec(reference)?, Some(&image_path))
    }

    fn store_entry(
        &self,
        path: &Path,
        data: &[u8],
        protected_image: Option<&Path>,
    ) -> io::Result<()> {
        fs::create_dir_all(path.parent().expect("cache entry in cache folder"))?;
        let temp = self.dir.join(format!(
            "{TEMP_PREFIX}{}-{}",
            std::process::id(),
            self.next_temp.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(err) = fs::write(&temp, data) {
            let _ = fs::remove_file(&temp);
            return Err(err);
        }
        let mut total = self.total.lock().unwrap_or_else(PoisonError::into_inner);
        let cap = self.cap.load(Ordering::Relaxed);
        let added = cache_bytes(path, data.len() as u64);
        if let Some(image) = protected_image
            && fs::metadata(image).map_or(true, |m| m.len().saturating_add(added) > cap)
        {
            let _ = fs::remove_file(&temp);
            return Ok(());
        }
        // Scanned before the rename, so that the new file is not counted twice.
        let mut size = total.unwrap_or_else(|| scan(&self.dir).1);
        let replaced = fs::metadata(path).map_or(0, |m| cache_bytes(path, m.len()));
        let renamed = fs::rename(&temp, path);
        if renamed.is_err() {
            let _ = fs::remove_file(&temp);
        } else {
            size = size.saturating_sub(replaced) + added;
        }
        *total = Some(if size > cap {
            evict(&self.dir, protected_image.unwrap_or(path), cap - cap / 10)
        } else {
            size
        });
        renamed
    }
}

fn touch(path: &Path) {
    let touched = OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()));
    if let Err(err) = touched {
        tracing::debug!(%err, path = %path.display(), "cover cache entry not touched");
    }
}

fn cache_bytes(path: &Path, len: u64) -> u64 {
    // Each small link occupies a separate file. Allow a block for it in the budget.
    if path.extension().is_some_and(|ext| ext == "json") {
        len.max(4096)
    } else {
        len
    }
}

fn local_stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some((metadata.len(), metadata.modified().ok()?))
}

fn version_key(value: impl serde::Serialize) -> Option<String> {
    serde_json::to_vec(&value).ok().map(|data| cache_key(&data))
}

/// Decodes `data` under limits and shrinks it to fit `bucket` pixels on its longest edge.
fn make(data: &[u8], bucket: u32) -> Result<Made, String> {
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOC);
    decoder.set_limits(limits).map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    if width.max(height) <= bucket {
        return Ok(Made::Original);
    }
    // The thumbnail has no EXIF block, so the rotation the original asks for is applied.
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    let image = image.resize(bucket, bucket, FilterType::Lanczos3);
    let (out, png) = encode_thumbnail(&image)?;
    Ok(Made::Thumbnail { data: out, png })
}

fn encode_thumbnail(image: &DynamicImage) -> Result<(Vec<u8>, bool), String> {
    let (width, height) = (image.width(), image.height());
    // GIFs and PNGs with an alpha channel but no transparent pixel are common, and JPEG
    // is a fraction of the size.
    let png = image.color().has_alpha() && image.to_rgba8().pixels().any(|p| p.0[3] != u8::MAX);
    let mut out = Vec::new();
    if png {
        PngEncoder::new(&mut out).write_image(
            image.to_rgba8().as_raw(),
            width,
            height,
            ExtendedColorType::Rgba8,
        )
    } else {
        JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).write_image(
            image.to_rgb8().as_raw(),
            width,
            height,
            ExtendedColorType::Rgb8,
        )
    }
    .map_err(|e| e.to_string())?;
    Ok((out, png))
}

/// The artist projection advances to the next cover if the legacy thumbnail
/// reader returns an undecodable original.
pub(crate) fn decodable_cover(art: &CoverArt) -> bool {
    panic::catch_unwind(AssertUnwindSafe(|| {
        let Ok(mut reader) = ImageReader::new(Cursor::new(&art.data)).with_guessed_format() else {
            return false;
        };
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_DIMENSION);
        limits.max_image_height = Some(MAX_DIMENSION);
        limits.max_alloc = Some(MAX_ALLOC);
        reader.limits(limits);
        reader.decode().is_ok()
    }))
    .unwrap_or(false)
}

mod custom_png;

/// Artist photos always get validated and re-encoded, including below the first bucket.
pub(crate) fn prepare_artist_photo(data: &[u8]) -> crate::Result<((u32, u32), [CoverArt; 4])> {
    prepare_artist_image(data, false)
}

pub(crate) fn prepare_custom_artist_image(
    data: &[u8],
) -> crate::Result<((u32, u32), [CoverArt; 4])> {
    prepare_artist_image(data, true)
}

fn prepare_artist_image(data: &[u8], custom: bool) -> crate::Result<((u32, u32), [CoverArt; 4])> {
    use crate::LibraryError::CoverInput;
    use image::codecs::{png::PngDecoder, webp::WebPDecoder};

    if data.len() > (if custom { 20 } else { 4 }) * 1024 * 1024 {
        return Err(CoverInput("image_too_large"));
    }
    const INVALID: crate::LibraryError = CoverInput("invalid_image");
    panic::catch_unwind(AssertUnwindSafe(|| {
        let reader = ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .map_err(|_| INVALID)?;
        let mut limits = Limits::default();
        let max_dimension = if custom { 32768 } else { 8192 };
        limits.max_image_width = Some(max_dimension);
        limits.max_image_height = Some(max_dimension);
        limits.max_alloc = Some(128 * 1024 * 1024);
        let streamed = if custom && reader.format() == Some(image::ImageFormat::Png) {
            custom_png::decode_large(data, max_dimension)?
        } else {
            None
        };
        let image = if let Some(image) = streamed {
            image
        } else {
            let mut decoder: Box<dyn ImageDecoder> = match reader.format() {
                Some(image::ImageFormat::Jpeg) => Box::new(
                    image::codecs::jpeg::JpegDecoder::new(Cursor::new(data))
                        .map_err(|_| INVALID)?,
                ),
                Some(image::ImageFormat::Png) => {
                    let decoder = PngDecoder::with_limits(Cursor::new(data), limits.clone())
                        .map_err(artist_decode_error)?;
                    if decoder.is_apng().map_err(|_| INVALID)? {
                        return Err(INVALID);
                    }
                    Box::new(decoder)
                }
                Some(image::ImageFormat::WebP) => {
                    let decoder = WebPDecoder::new(Cursor::new(data)).map_err(|_| INVALID)?;
                    if decoder.has_animation() {
                        return Err(INVALID);
                    }
                    Box::new(decoder)
                }
                _ => return Err(INVALID),
            };
            let (width, height) = decoder.dimensions();
            let pixels = if custom { 50_000_000 } else { 16_000_000 };
            if width.max(height) > max_dimension || u64::from(width) * u64::from(height) > pixels {
                return Err(CoverInput("image_too_large"));
            }
            if reader.format() == Some(image::ImageFormat::Jpeg) {
                let coefficients = jpeg_coefficient_budget(data, width, height)?;
                limits.reserve(coefficients).map_err(artist_decode_error)?;
            }
            limits
                .reserve(decoder.total_bytes())
                .map_err(artist_decode_error)?;
            decoder.set_limits(limits).map_err(artist_decode_error)?;
            let orientation = decoder.orientation().map_err(|_| INVALID)?;
            let mut image = DynamicImage::from_decoder(decoder).map_err(artist_decode_error)?;
            if custom && image.width().max(image.height()) > 1024 {
                // Full-frame decoders need a pixel buffer. Shrink before rotation
                // so a transpose cannot allocate a second full-size image.
                image = image.thumbnail(1024, 1024);
            }
            image.apply_orientation(orientation);
            image
        };
        let mut images = Vec::with_capacity(BUCKETS.len());
        // Resize directly from the oriented image at each size.
        for bucket in BUCKETS {
            let scaled;
            let source = if image.width().max(image.height()) <= bucket {
                &image
            } else {
                scaled = image.resize(bucket, bucket, FilterType::Lanczos3);
                &scaled
            };
            let (data, png) = encode_thumbnail(source).map_err(|_| INVALID)?;
            images.push(CoverArt {
                mime: mime_of(png).into(),
                data,
            });
        }
        Ok((
            (image.width(), image.height()),
            images.try_into().map_err(|_| INVALID)?,
        ))
    }))
    .unwrap_or(Err(INVALID))
}

/// zune's progressive decoder allocates full coefficient planes outside the
/// image crate's pixel-buffer limit. Budget for padded blocks at the maximum
/// per-component sampling, including scans that start with one component.
fn jpeg_coefficient_budget(data: &[u8], width: u32, height: u32) -> crate::Result<u64> {
    const INVALID: crate::LibraryError = crate::LibraryError::CoverInput("invalid_image");
    let mut rest = data.strip_prefix(&[0xff, 0xd8]).ok_or(INVALID)?;
    while let Some(markers) = rest.strip_prefix(&[0xff]) {
        let markers = &markers[markers.iter().take_while(|&&byte| byte == 0xff).count()..];
        let (&kind, segment) = markers.split_first().ok_or(INVALID)?;
        let size =
            u16::from_be_bytes(segment.get(..2).ok_or(INVALID)?.try_into().unwrap()) as usize;
        let payload = segment.get(2..size).ok_or(INVALID)?;
        match kind {
            0xc0 | 0xc1 => return Ok(0),
            0xc2 => {
                let count = usize::from(*payload.get(5).ok_or(INVALID)?);
                if !(1..=4).contains(&count) || payload.len() != 6 + count * 3 {
                    return Err(INVALID);
                }
                let mut sampling = 0;
                for comp in payload[6..].as_chunks::<3>().0 {
                    let (h, v) = (comp[1] >> 4, comp[1] & 15);
                    if ![1, 2, 4].contains(&h) || ![1, 2, 4].contains(&v) {
                        return Err(INVALID);
                    }
                    sampling += u64::from(h) * u64::from(v);
                }
                let padded = |edge: u32| u64::from(edge.next_multiple_of(32));
                let planes = 2 * sampling * padded(width) * padded(height);
                // The decoder also keeps a few MCU rows for IDCT, upsampling,
                // and colour conversion. Include those and its small tables.
                let scratch = 512 * padded(width) + (1 << 20);
                return Ok(planes + scratch);
            }
            0xd9 | 0xda => break,
            _ => rest = &segment[size..],
        }
    }
    Err(INVALID)
}

fn artist_decode_error(error: image::ImageError) -> crate::LibraryError {
    let code = match error {
        image::ImageError::Limits(_) => "image_too_large",
        _ => "invalid_image",
    };
    crate::LibraryError::CoverInput(code)
}

/// A cache entry on disk.
struct Entry {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

/// The cache files in `dir` and their total size; removes temp files left by a crash.
fn scan(dir: &Path) -> (Vec<Entry>, u64) {
    let mut entries = Vec::new();
    scan_entries(dir, &mut entries, |name| {
        name.ends_with(".jpg") || name.ends_with(".png")
    });
    scan_entries(&dir.join("sources"), &mut entries, |name| {
        name.starts_with("track-") && name.ends_with(".json")
    });
    let total = entries.iter().map(|e| e.len).sum();
    (entries, total)
}

fn scan_entries(dir: &Path, entries: &mut Vec<Entry>, cache_entry: impl Fn(&str) -> bool) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for item in read.flatten() {
        let Ok(meta) = item.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(TEMP_PREFIX) {
            let age = SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default();
            if age > STALE_TEMP {
                let _ = fs::remove_file(item.path());
            }
        } else if cache_entry(&name) {
            let path = item.path();
            entries.push(Entry {
                len: cache_bytes(&path, meta.len()),
                path,
                modified,
            });
        }
    }
}

/// Deletes the least recently used cache files in `dir` (never `keep`) until their total
/// size is at most `target`; returns the total size left.
fn evict(dir: &Path, keep: &Path, target: u64) -> u64 {
    let (mut entries, mut total) = scan(dir);
    entries.sort_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    for entry in entries.iter().filter(|e| e.path != keep) {
        if total <= target {
            break;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => total -= entry.len,
            Err(err) if err.kind() == io::ErrorKind::NotFound => total -= entry.len,
            Err(err) => {
                tracing::debug!(%err, path = %entry.path.display(), "cover thumbnail not evicted");
            }
        }
    }
    total
}

#[cfg(all(test, feature = "desktop-fs"))]
mod tests;
