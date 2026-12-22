use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::CoverArt;
use crate::cover::thumbnail::BUCKETS;

pub const DEFAULT_ARTIST_IMAGE_CACHE_BYTES: u64 = 512 << 20;
const MAX_VARIANT_BYTES: u64 = 5 << 20;
const TEMP_AGE: Duration = Duration::from_secs(3600);

pub(super) fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Serialize, Deserialize)]
struct Variant {
    hash: String,
    png: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bucket: Option<u32>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    width: u32,
    height: u32,
    variants: [Variant; 4],
}

pub(crate) struct ArtistImageStore {
    dir: PathBuf,
    cap: AtomicU64,
    epoch: AtomicU64,
    used: AtomicU64,
    pinned_used: AtomicU64,
    blocked_size: AtomicU64,
    lock: Mutex<()>,
}

impl ArtistImageStore {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cap: AtomicU64::new(DEFAULT_ARTIST_IMAGE_CACHE_BYTES),
            epoch: AtomicU64::new(0),
            used: AtomicU64::new(0),
            pinned_used: AtomicU64::new(0),
            blocked_size: AtomicU64::new(0),
            lock: Mutex::new(()),
        }
    }

    pub(crate) fn custom(dir: PathBuf) -> Self {
        let store = Self::new(dir);
        store.set_limit(u64::MAX);
        // No custom image writers exist yet during library startup.
        if let Ok(files) = fs::read_dir(&store.dir) {
            for file in files.flatten() {
                if file.file_name().to_string_lossy().starts_with(".tmp-") {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
        store
    }

    pub(super) fn sync_directory(&self) -> io::Result<()> {
        #[cfg(unix)]
        for path in self.dir.ancestors().take(3) {
            File::open(if path.as_os_str().is_empty() {
                Path::new(".")
            } else {
                path
            })?
            .sync_all()?;
        }
        Ok(())
    }
    pub(super) fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_limit(&self, bytes: u64) {
        self.cap.store(bytes, Ordering::Relaxed);
        self.blocked_size.store(0, Ordering::Relaxed);
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn clear_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn storage_full(&self) -> bool {
        let needed = self.blocked_size.load(Ordering::Relaxed);
        needed > 0
            && self.used.load(Ordering::Relaxed).saturating_add(needed)
                > self.cap.load(Ordering::Relaxed)
    }

    fn manifest_path(&self, hash: &str) -> PathBuf {
        self.dir.join(format!("{hash}.json"))
    }

    fn variant_path(&self, hash: &str, bucket: u32, png: bool) -> PathBuf {
        self.dir.join(format!(
            "{hash}-{bucket}.{}",
            if png { "png" } else { "jpg" }
        ))
    }

    fn manifest(&self, hash: &str) -> Option<Manifest> {
        if !valid_hash(hash) {
            return None;
        }
        let bytes = read_bounded(&self.manifest_path(hash), 2048)?;
        let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
        (manifest.width > 0
            && manifest.height > 0
            && manifest.width.max(manifest.height) <= 8192
            && manifest.variants.iter().enumerate().all(|(i, v)| {
                valid_hash(&v.hash) && v.bucket.is_none_or(|bucket| BUCKETS[..i].contains(&bucket))
            }))
        .then_some(manifest)
    }

    // Backups encode all four buckets even when they share one disk file.
    pub(super) fn backup_size(&self, hash: &str) -> Option<u64> {
        let manifest = self.manifest(hash)?;
        let mut size = 0;
        for (bucket, variant) in BUCKETS.into_iter().zip(&manifest.variants) {
            let path = self.variant_path(hash, variant.bucket.unwrap_or(bucket), variant.png);
            let len = fs::metadata(path).ok()?.len();
            if !(1..=MAX_VARIANT_BYTES).contains(&len) {
                return None;
            }
            size += len;
        }
        Some(size)
    }

    pub(super) fn dimensions(&self, hash: &str) -> Option<(u32, u32)> {
        let manifest = self.manifest(hash)?;
        // This is the list projection. Validate bytes only on the binary read.
        for (bucket, variant) in BUCKETS.into_iter().zip(&manifest.variants) {
            let meta = fs::metadata(self.variant_path(
                hash,
                variant.bucket.unwrap_or(bucket),
                variant.png,
            ))
            .ok()?;
            if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_VARIANT_BYTES {
                return None;
            }
        }
        Some((manifest.width, manifest.height))
    }

    // Call while holding the store lock. This prevents a read/eviction race and
    // serializes the filesystem commit with the subsequent SQLite publication.
    pub(super) fn write(
        &self,
        hash: &str,
        dimensions: (u32, u32),
        images: &[CoverArt; 4],
        populate_automatically: Option<bool>,
    ) -> io::Result<bool> {
        if self.dimensions(hash).is_some()
            && (populate_automatically.is_some()
                || BUCKETS
                    .into_iter()
                    .all(|edge| self.read(hash, edge).is_some()))
        {
            return Ok(true);
        }
        let mut variants = std::array::from_fn(|i| Variant {
            hash: digest(&images[i].data),
            png: images[i].mime == "image/png",
            bucket: None,
        });
        for i in 1..variants.len() {
            if let Some(first) = variants[..i]
                .iter()
                .position(|v| v.hash == variants[i].hash && v.png == variants[i].png)
            {
                variants[i].bucket = Some(BUCKETS[first]);
            }
        }
        let manifest = Manifest {
            width: dimensions.0,
            height: dimensions.1,
            variants,
        };
        let manifest_bytes = serde_json::to_vec(&manifest)?;
        let bytes = images
            .iter()
            .zip(&manifest.variants)
            .filter(|(_, variant)| variant.bucket.is_none())
            .map(|(image, _)| image.data.len() as u64)
            .sum::<u64>()
            + manifest_bytes.len() as u64;
        if let Some(background) = populate_automatically {
            let occupied = if background {
                &self.used
            } else {
                &self.pinned_used
            };
            if occupied.load(Ordering::Relaxed).saturating_add(bytes)
                > self.cap.load(Ordering::Relaxed)
            {
                if background {
                    self.blocked_size.store(bytes, Ordering::Relaxed);
                }
                return Ok(false);
            }
        }
        fs::create_dir_all(&self.dir)?;
        for (i, variant) in manifest
            .variants
            .iter()
            .enumerate()
            .filter(|(_, v)| v.bucket.is_none())
        {
            let path = self.variant_path(hash, BUCKETS[i], variant.png);
            if read_bounded(&path, MAX_VARIANT_BYTES)
                .is_none_or(|bytes| digest(&bytes) != variant.hash)
            {
                atomic_file(&self.dir, &path, &images[i].data)?;
            }
        }
        atomic_file(&self.dir, &self.manifest_path(hash), &manifest_bytes)?;
        self.used.fetch_add(bytes, Ordering::Relaxed);
        Ok(true)
    }

    pub(super) fn read(&self, hash: &str, max_edge: u32) -> Option<CoverArt> {
        let manifest = self.manifest(hash)?;
        let i = BUCKETS
            .iter()
            .position(|&b| b >= max_edge)
            .unwrap_or(BUCKETS.len() - 1);
        let variant = &manifest.variants[i];
        let bytes = read_bounded(
            &self.variant_path(hash, variant.bucket.unwrap_or(BUCKETS[i]), variant.png),
            MAX_VARIANT_BYTES,
        )?;
        if digest(&bytes) != variant.hash {
            return None;
        }
        if let Ok(file) = OpenOptions::new()
            .write(true)
            .open(self.manifest_path(hash))
        {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(CoverArt {
            mime: if variant.png {
                "image/png"
            } else {
                "image/jpeg"
            }
            .into(),
            data: bytes,
        })
    }

    /// Remove orphan files. Returns whether files changed, the referenced hashes whose
    /// files were missing or incomplete, and those evicted for space.
    pub(super) fn sweep(
        &self,
        refs: &HashSet<String>,
        pinned: &HashSet<String>,
        trim: bool,
        keep: Option<&str>,
    ) -> io::Result<(bool, Vec<String>, Vec<String>)> {
        let files = match fs::read_dir(&self.dir) {
            Ok(files) => files,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.used.store(0, Ordering::Relaxed);
                self.pinned_used.store(0, Ordering::Relaxed);
                return Ok((false, refs.iter().cloned().collect(), Vec::new()));
            }
            Err(e) => return Err(e),
        };
        let mut groups = HashMap::<String, (u64, SystemTime, Vec<PathBuf>)>::new();
        let mut changed = false;
        for file in files {
            let file = file?;
            let ty = file.file_type()?;
            if !ty.is_file() {
                continue;
            }
            let name = file.file_name();
            let name = name.to_string_lossy();
            let meta = file.metadata()?;
            if name.starts_with(".tmp-") {
                if meta.modified()?.elapsed().is_ok_and(|age| age >= TEMP_AGE) {
                    remove(&file.path())?;
                    changed = true;
                }
                continue;
            }
            let Some(hash) = name.get(..64).filter(|hash| valid_hash(hash)) else {
                continue;
            };
            if !refs.contains(hash) {
                remove(&file.path())?;
                changed = true;
                continue;
            }
            let group = groups
                .entry(hash.into())
                .or_insert_with(|| (0, SystemTime::UNIX_EPOCH, Vec::new()));
            group.0 += meta.len();
            if name.ends_with(".json") {
                group.1 = meta.modified()?;
            }
            group.2.push(file.path());
        }
        let mut missing = refs
            .iter()
            .filter(|hash| !groups.contains_key(*hash))
            .cloned()
            .collect::<Vec<_>>();
        // A crash or a corrupt read can leave variants without a manifest.
        // Remove the incomplete bundle even when an asset row still references it.
        groups.retain(|hash, (_, _, paths)| {
            if self.dimensions(hash).is_some() {
                return true;
            }
            missing.push(hash.clone());
            for path in paths {
                if let Err(error) = remove(path) {
                    tracing::debug!(
                        %error, "incomplete artist image cache entry could not be removed"
                    );
                }
            }
            changed = true;
            false
        });
        let pinned_bytes = pinned
            .iter()
            .filter_map(|hash| groups.get(hash))
            .map(|group| group.0)
            .sum();
        self.pinned_used.store(pinned_bytes, Ordering::Relaxed);
        let mut total: u64 = groups.values().map(|g| g.0).sum();
        let cap = self.cap.load(Ordering::Relaxed);
        let mut evicted = Vec::new();
        if trim && total > cap {
            let mut entries: Vec<_> = groups.into_iter().collect();
            entries.sort_unstable_by(|(a, x), (b, y)| (x.1, a).cmp(&(y.1, b)));
            for (hash, (size, _, paths)) in entries {
                if total <= cap {
                    break;
                }
                if pinned.contains(&hash) || keep == Some(&hash) {
                    continue;
                }
                // Remove the manifest first to make interrupted eviction a miss.
                self.invalidate(&hash)?;
                for path in paths {
                    remove(&path)?;
                }
                total -= size;
                evicted.push(hash);
                changed = true;
            }
        }
        self.used.store(total, Ordering::Relaxed);
        Ok((changed, missing, evicted))
    }

    pub(super) fn invalidate(&self, hash: &str) -> io::Result<()> {
        if valid_hash(hash) {
            remove(&self.manifest_path(hash))?;
        }
        Ok(())
    }
}

fn atomic_file(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() as u64 <= limit).then_some(data)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
