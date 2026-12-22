//! Rebuildable links from file observations to image cache keys.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::cache_key;
use crate::TrackId;

pub(crate) type ProviderCoverVersions = HashMap<String, (u64, i64)>;

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Reference {
    pub track: String,
    pub folder: Option<String>,
    pub image_key: String,
}

pub(super) struct SourceIndex {
    dir: PathBuf,
    next_temp: AtomicU64,
    providers: Mutex<HashMap<PathBuf, ProviderCoverVersions>>,
}

impl SourceIndex {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            next_temp: AtomicU64::new(0),
            providers: Mutex::default(),
        }
    }

    pub fn reference(&self, id: TrackId) -> Option<Reference> {
        let mut data = Vec::new();
        File::open(self.reference_path(id))
            .ok()?
            .take(512)
            .read_to_end(&mut data)
            .ok()?;
        let reference: Reference = serde_json::from_slice(&data).ok()?;
        let key = reference.image_key.as_bytes();
        (key.len() == 32
            && key
                .iter()
                .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then_some(reference)
    }

    pub fn reference_path(&self, id: TrackId) -> PathBuf {
        self.dir.join(format!("track-{}.json", id.0))
    }

    pub fn provider_version(&self, root: &Path, key: &str) -> Option<(u64, i64)> {
        let mut providers = self.providers.lock().unwrap_or_else(|p| p.into_inner());
        let versions = providers.entry(root.to_owned()).or_insert_with(|| {
            File::open(self.provider_path(root))
                .ok()
                .and_then(|file| serde_json::from_reader(BufReader::new(file)).ok())
                .unwrap_or_default()
        });
        versions.get(key).copied()
    }

    pub fn store_provider_versions(&self, root: &Path, versions: ProviderCoverVersions) {
        let path = self.provider_path(root);
        if versions.is_empty() {
            let _ = fs::remove_file(path);
        } else if let Err(err) = self.store(&path, &versions) {
            let _ = fs::remove_file(&path);
            tracing::debug!(%err, path = %path.display(), "cover source versions not cached");
        }
        self.providers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(root.to_owned(), versions);
    }

    fn provider_path(&self, root: &Path) -> PathBuf {
        let key = cache_key(root.as_os_str().as_encoded_bytes());
        self.dir.join(format!("provider-{key}.json"))
    }

    fn store(&self, path: &Path, data: &impl Serialize) -> io::Result<()> {
        let data = serde_json::to_vec(data)?;
        fs::create_dir_all(&self.dir)?;
        let temp = self.dir.join(format!(
            "{}{}-{}",
            super::TEMP_PREFIX,
            std::process::id(),
            self.next_temp.fetch_add(1, Ordering::Relaxed),
        ));
        let result = fs::write(&temp, data).and_then(|()| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}
