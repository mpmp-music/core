//! Device-local choices, content-addressed lyrics and service cooldowns.
pub use crate::lyrics::LyricsBudget;
use crate::{Library, Lyrics, Result, TrackId};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::Path,
};

pub mod artist;
pub(crate) mod artist_store;
pub(crate) mod artist_tags;
#[cfg(all(test, feature = "desktop-fs"))]
mod artist_tests;
pub mod backup;
pub use artist_store::DEFAULT_ARTIST_IMAGE_CACHE_BYTES;

const CAP: u64 = 32 << 20;
pub const ARTIST_BACKOFF_LIMIT_MS: i64 = 18 * 60_000;
pub const SERVER_WAIT_LIMIT_MS: i64 = 24 * 60 * 60_000;
const MAX: usize = crate::lyrics::find::MAX_LYRICS_BYTES;

fn server_wait(service: &str) -> String {
    format!("{service}:retry_after")
}

/// Parse only a bounded, usable provider body, including on every cache read.
pub fn parse_lyrics(raw: &str) -> Option<Lyrics> {
    LyricsBudget::default().parse(raw)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choice {
    pub revision: i64,
    pub never: bool,
    pub pinned: Option<String>,
    pub delay_ms: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct CacheEntry {
    pub key: String,
    pub provider: String,
    pub version: String,
    pub match_version: i64,
    pub status: String,
    pub remote_id: Option<String>,
    pub score: Option<u8>,
    pub format: Option<String>,
    pub raw: Option<String>,
    pub fetched_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub revision: i64,
    pub size: u64,
    pub mtime_ms: i64,
    pub metadata_revision: i64,
}

fn stamp(c: &Connection, id: TrackId) -> rusqlite::Result<Option<Stamp>> {
    c.query_row(
        "SELECT COALESCE(m.revision,0), t.size, t.mtime_ms, t.metadata_revision
         FROM tracks t JOIN roots r ON r.id=t.root_id
         LEFT JOIN metadata_choice m ON m.kind='lyrics' AND m.subject=CAST(t.id AS TEXT)
         WHERE t.id=?1 AND t.available AND NOT t.hidden AND NOT r.removed",
        [id.0],
        |r| {
            Ok(Stamp {
                revision: r.get(0)?,
                size: r.get::<_, i64>(1)? as u64,
                mtime_ms: r.get(2)?,
                metadata_revision: r.get(3)?,
            })
        },
    )
    .optional()
}

/// Bind an automatic decision to the exact decoded file or embedded text.
/// Even formatting and credit changes invalidate the old decision.
pub fn local_fingerprint(lyrics: &Lyrics) -> [u8; 32] {
    let source = match lyrics.source {
        crate::LyricsSource::File => b"file".as_slice(),
        crate::LyricsSource::Embedded => b"embedded",
        crate::LyricsSource::Provider => b"provider",
    };
    Sha256::new()
        .chain_update(source)
        .chain_update(lyrics.raw.as_bytes())
        .finalize()
        .into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LocalRequirement {
    Any,
    Absent,
    Unchanged([u8; 32]),
}
impl LocalRequirement {
    pub fn satisfied(self, lyrics: Option<&Lyrics>) -> bool {
        match self {
            Self::Any => true,
            Self::Absent => lyrics.is_none(),
            Self::Unchanged(hash) => lyrics.is_some_and(|l| local_fingerprint(l) == hash),
        }
    }
}

pub struct PublicationGuard {
    pub local: LocalRequirement,
    pub current: Box<dyn Fn() -> bool + Send>,
}

impl Library {
    pub fn metadata_stamp(&self, id: TrackId) -> Result<Option<Stamp>> {
        self.inner.pool.read(|c| Ok(stamp(c, id)?))
    }

    pub fn lyrics_choice(&self, id: TrackId) -> Result<Choice> {
        self.inner.pool.read(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(revision,0), COALESCE(mode='never',0), remote_id, delay_ms
                 FROM (SELECT ?1 AS id)
                 LEFT JOIN metadata_choice ON kind='lyrics' AND subject=CAST(id AS TEXT)
                 LEFT JOIN lyrics_offsets ON track_id=id",
                [id.0],
                |r| {
                    Ok(Choice {
                        revision: r.get(0)?,
                        never: r.get(1)?,
                        pinned: r.get(2)?,
                        delay_ms: r.get(3)?,
                    })
                },
            )?)
        })
    }

    pub fn set_lyrics_delay(&self, id: TrackId, delay: Option<i32>) -> Result<bool> {
        self.inner.writer.run(move |c| {
            let count = match delay {
                Some(ms) => c.execute(
                    "INSERT INTO lyrics_offsets VALUES(?1,?2)
                     ON CONFLICT(track_id) DO UPDATE SET delay_ms=?2 WHERE delay_ms!=?2",
                    params![id.0, ms],
                )?,
                None => c.execute("DELETE FROM lyrics_offsets WHERE track_id=?1", [id.0])?,
            };
            Ok(count != 0)
        })
    }

    pub fn metadata_backoff(&self, service: &str) -> Result<(u32, i64)> {
        self.inner.pool.read(|c| {
            Ok(c.query_row(
                "SELECT failures,retry_at_ms FROM metadata_backoff WHERE service=?1",
                [service],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
        })
    }
    /// Our own backoff and a wait named by the server are stored apart, so that each
    /// has its own limit in case the clock was ahead when it was written.
    pub fn capped_artist_backoff(&self, service: &str, now: i64) -> Result<(u32, i64)> {
        let (failures, own) = self.capped_backoff(service, now, ARTIST_BACKOFF_LIMIT_MS)?;
        let (_, named) = self.capped_backoff(&server_wait(service), now, SERVER_WAIT_LIMIT_MS)?;
        Ok((failures, own.max(named)))
    }

    fn capped_backoff(&self, service: &str, now: i64, limit: i64) -> Result<(u32, i64)> {
        let (failures, until) = self.metadata_backoff(service)?;
        let ceiling = now.saturating_add(limit);
        if until <= ceiling {
            return Ok((failures, until));
        }
        let service = service.to_owned();
        self.inner.writer.run(move |conn| {
            conn.execute(
                "UPDATE metadata_backoff SET retry_at_ms=?2 WHERE service=?1 AND retry_at_ms>?2",
                params![service, ceiling],
            )?;
            Ok(conn
                .query_row(
                    "SELECT failures,retry_at_ms FROM metadata_backoff WHERE service=?1",
                    [service],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .unwrap_or_default())
        })
    }

    pub fn set_metadata_backoff(
        &self,
        service: String,
        failures: u32,
        retry_at_ms: i64,
    ) -> Result<()> {
        self.inner.writer.run(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO metadata_backoff VALUES(?1,?2,?3)",
                params![service, failures, retry_at_ms],
            )?;
            Ok(())
        })
    }

    /// Wait until the time that the server named, keeping the count of failures.
    pub fn set_artist_server_wait(
        &self,
        service: &'static str,
        failures: u32,
        retry_at_ms: i64,
    ) -> Result<()> {
        self.inner.writer.run(move |c| {
            let tx = c.transaction()?;
            let named = server_wait(service);
            for (key, until) in [(service, 0), (named.as_str(), retry_at_ms)] {
                tx.execute(
                    "INSERT OR REPLACE INTO metadata_backoff VALUES(?1,?2,?3)",
                    params![key, failures, until],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn clear_audiodb_backoff(&self) -> Result<()> {
        self.inner.writer.run(|conn| {
            for service in ["theaudiodb", "theaudiodb_media"] {
                conn.execute(
                    "DELETE FROM metadata_backoff WHERE service IN (?1,?2)",
                    [service, server_wait(service).as_str()],
                )?;
            }
            Ok(())
        })
    }

    /// Choice changes and their adopted record commit together. The asset lock spans
    /// file reads and publication, never an HTTP wait.
    pub fn publish_lyrics(
        &self,
        id: TrackId,
        expected: Stamp,
        choice: Option<Choice>,
        entry: Option<CacheEntry>,
        now: i64,
    ) -> Result<bool> {
        self.publish_checked(id, expected, choice, entry, now, None)
    }

    /// The validity callback only inspects in-memory job state. Check once
    /// under the asset lock and again around the final local evidence check.
    pub fn publish_checked(
        &self,
        id: TrackId,
        expected: Stamp,
        choice: Option<Choice>,
        entry: Option<CacheEntry>,
        now: i64,
        guard: Option<PublicationGuard>,
    ) -> Result<bool> {
        let dir = self
            .inner
            .lyrics_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A clear may have won the asset lock while this job was waiting.
        if guard.as_ref().is_some_and(|g| !(g.current)()) {
            return Ok(false);
        }
        let lease = self.file_lease(id)?;
        let storage = self.inner.storage.files.clone();
        // Reclaim expired and unreferenced assets before allocating a
        // temporary body, including after a crash on a nearly full disk.
        if entry.as_ref().is_some_and(|e| e.raw.is_some()) {
            self.sweep(&dir, now, false)?;
        }
        let hash = entry
            .as_ref()
            .and_then(|e| e.raw.as_deref())
            .map(|raw| write_body(&dir, raw))
            .transpose()?;
        let changed = self.inner.writer.run(move |c| {
            let tx = c.transaction()?;
            if stamp(&tx, id)? != Some(expected) {
                return Ok(false);
            }
            let subject = id.0.to_string();
            if let Some(ch) = choice {
                let mode = if ch.never {
                    "never"
                } else if ch.pinned.is_some() {
                    "pin"
                } else {
                    "auto"
                };
                let provider = ch.pinned.as_ref().map(|_| "lrclib");
                tx.execute(
                    "INSERT OR REPLACE INTO metadata_choice(kind,subject,mode,provider,remote_id,revision)
                     VALUES('lyrics',?1,?2,?3,?4,?5)",
                    params![subject, mode, provider, ch.pinned, expected.revision + 1],
                )?;
                tx.execute(
                    "DELETE FROM metadata_cache WHERE kind='lyrics' AND subject=?1",
                    [&subject],
                )?;
            }
            if let Some(e) = entry {
                tx.execute(
                    "INSERT OR REPLACE INTO metadata_cache(
                        kind,subject,provider,input_hash,provider_version,match_version,status,
                        remote_id,score,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('lyrics',?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                    params![
                        subject, e.provider, e.key, e.version, e.match_version, e.status,
                        e.remote_id, e.score, e.format, hash, e.fetched_at_ms, now, e.expires_at_ms
                    ],
                )?;
            }
            if let Some(g) = guard {
                if !(g.current)() {
                    return Ok(false);
                }
                // Local files can change while queued. For document providers
                // the worker checks immediately before staging, then current()
                // checks the live observation through commit. Never call SAF
                // under the writer or asset lock.
                if g.local != LocalRequirement::Any {
                    let path = Self::lyrics_path(&tx, id)?;
                    if storage.media_uri(&path)?.is_none()
                        && !crate::lyrics::find::checked_lyrics(storage.as_ref(), &path,
                            &Default::default())
                            .is_ok_and(|lyrics| g.local.satisfied(lyrics.as_ref()))
                        || !(g.current)()
                    {
                        return Ok(false);
                    }
                }
            }
            tx.commit()?;
            Ok(true)
        });
        drop(lease);
        // Sweep also on rollback and SQL errors. Never remove a staged
        // digest directly: another track may already own the same body.
        if self.sweep(&dir, now, false).is_err() {
            tracing::warn!("lyrics cache cleanup deferred");
        }
        changed
    }

    /// Reserve a single provider upgrade attempt, even across shutdowns.
    /// Leave the old body, original expiry and any user pin intact on failure.
    pub fn claim_lyrics_refresh(
        &self,
        id: TrackId,
        entry: &CacheEntry,
        next_version: i64,
        now: impl FnOnce() -> i64 + Send + 'static,
    ) -> Result<bool> {
        let key = entry.key.clone();
        let provider = entry.provider.clone();
        let previous = entry.match_version;
        let fetched = entry.fetched_at_ms;
        let hash = entry.raw.as_deref().map(digest);
        let remote_id = entry.remote_id.clone();
        self.inner.writer.run(move |c| {
            Ok(c.execute(
                "UPDATE metadata_cache SET match_version=?1
                 WHERE kind='lyrics' AND subject=?2 AND provider=?3 AND input_hash=?4
                 AND match_version=?5 AND fetched_at_ms=?6 AND status='lyrics'
                 AND asset_hash=?7 AND remote_id=?8 AND expires_at_ms>?9",
                params![
                    next_version,
                    id.0.to_string(),
                    provider,
                    key,
                    previous,
                    fetched,
                    hash,
                    remote_id,
                    now()
                ],
            )? == 1)
        })
    }

    /// Includes decisions scoped to a particular local lyrics fingerprint.
    pub fn has_lyrics_cache(&self, id: TrackId, positive_only: bool, now: i64) -> Result<bool> {
        self.inner.pool.read(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM metadata_cache WHERE kind='lyrics' AND subject=?1
             AND expires_at_ms>?2 AND (NOT ?3 OR status IN ('lyrics','instrumental')))",
                params![id.0.to_string(), now, positive_only],
                |r| r.get(0),
            )?)
        })
    }

    pub fn cached_lyrics(
        &self,
        id: TrackId,
        provider: &str,
        key: &str,
        now: i64,
    ) -> Result<Option<CacheEntry>> {
        let dir = self
            .inner
            .lyrics_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let row = self.inner.pool.read(|c| {
            Ok(c.query_row(
                "SELECT provider_version, match_version, status, remote_id, score, format,
                        asset_hash, fetched_at_ms, expires_at_ms
                 FROM metadata_cache WHERE kind='lyrics' AND subject=?1 AND provider=?2 AND input_hash=?3",
                params![id.0.to_string(), provider, key],
                |r| {
                    let entry = CacheEntry {
                        key: key.into(),
                        provider: provider.into(),
                        version: r.get(0)?,
                        match_version: r.get(1)?,
                        status: r.get(2)?,
                        remote_id: r.get(3)?,
                        score: r.get(4)?,
                        format: r.get(5)?,
                        raw: None,
                        fetched_at_ms: r.get(7)?,
                        expires_at_ms: r.get(8)?,
                    };
                    Ok((entry, r.get::<_, Option<String>>(6)?))
                },
            ).optional()?)
        })?;
        let Some((mut entry, hash)) = row else {
            return Ok(None);
        };
        if entry.expires_at_ms <= now {
            self.sweep(&dir, now, false)?;
            return Ok(None);
        }
        if let Some(hash) = hash {
            // Older versions accepted impossible timestamps. Treat those
            // bodies like corrupt files so ensure can refetch the ID and
            // choose the provider's plain fallback.
            entry.raw = read_body(&dir, &hash).filter(|raw| parse_lyrics(raw).is_some());
            let hit = entry.raw.is_some();
            self.inner.writer.run(move |c| {
                if hit {
                    c.execute(
                        "UPDATE metadata_cache SET last_used_at_ms=max(last_used_at_ms,?1)
                         WHERE kind='lyrics' AND asset_hash=?2",
                        params![now, hash],
                    )?;
                } else {
                    c.execute(
                        "UPDATE metadata_cache SET asset_hash=NULL WHERE kind='lyrics' AND asset_hash=?1",
                        [hash],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(Some(entry))
    }

    pub fn clear_metadata_cache(&self) -> Result<bool> {
        let dir = self
            .inner
            .lyrics_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let lyrics = self.sweep(&dir, i64::MAX, true);
        let images = self.clear_artist_images();
        Ok(lyrics? | images?)
    }

    pub fn prune_lyrics_cache(&self, now: i64) -> Result<bool> {
        let dir = self
            .inner
            .lyrics_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.sweep(&dir, now, false)
    }

    fn sweep(&self, dir: &Path, now: i64, clear: bool) -> Result<bool> {
        let (mut changed, refs) = self.inner.writer.run(move |c| {
            let n = c.execute(
                "DELETE FROM metadata_cache WHERE kind='lyrics' AND expires_at_ms<=?1",
                [now],
            )?;
            let refs = c
                .prepare(
                    "SELECT asset_hash,max(last_used_at_ms) FROM metadata_cache
                 WHERE kind='lyrics' AND asset_hash IS NOT NULL GROUP BY asset_hash",
                )?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            Ok((n != 0, refs))
        })?;
        if !dir.try_exists()? {
            return Ok(changed);
        }
        let mut files = Vec::new();
        let mut total = 0;
        for file in fs::read_dir(dir)? {
            let file = file?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            let meta = file.metadata()?;
            if !meta.is_file() {
                continue;
            }
            if let Some(hash) = name.strip_suffix(".txt").filter(|h| valid_hash(h)) {
                if let Some(&used) = refs.get(hash) {
                    files.push((used, hash.to_owned(), meta.len()));
                    total += meta.len();
                } else {
                    fs::remove_file(file.path())?;
                    changed = true;
                }
            } else if name.starts_with(".tmp-")
                && (clear
                    || meta
                        .modified()?
                        .elapsed()
                        .is_ok_and(|d| d.as_secs() >= 3600))
            {
                fs::remove_file(file.path())?;
                changed = true;
            }
        }
        if total > CAP {
            files.sort_unstable();
            for (_, hash, len) in files {
                if total <= CAP * 9 / 10 {
                    break;
                }
                let path = dir.join(format!("{hash}.txt"));
                self.inner.writer.run(move |c| {
                    c.execute(
                        "UPDATE metadata_cache SET asset_hash=NULL WHERE kind='lyrics' AND asset_hash=?1",
                        [hash],
                    )?;
                    Ok(())
                })?;
                fs::remove_file(path)?;
                total -= len;
                changed = true;
            }
        }
        Ok(changed)
    }
}

fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}
fn digest(raw: &str) -> String {
    format!("{:x}", Sha256::digest(raw.as_bytes()))
}
fn read_body(dir: &Path, hash: &str) -> Option<String> {
    if !valid_hash(hash) {
        return None;
    }
    let path = dir.join(format!("{hash}.txt"));
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX as u64 + 1)
        .read_to_string(&mut raw)
        .ok()?;
    (raw.len() <= MAX && digest(&raw) == hash).then_some(raw)
}
fn write_body(dir: &Path, raw: &str) -> std::io::Result<String> {
    if raw.len() > MAX {
        return Err(std::io::Error::other("lyrics too large"));
    }
    let hash = digest(raw);
    fs::create_dir_all(dir)?;
    if read_body(dir, &hash).is_none() {
        let mut file = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
        file.write_all(raw.as_bytes())?;
        file.persist(dir.join(format!("{hash}.txt")))?;
    }
    Ok(hash)
}

#[cfg(all(test, feature = "desktop-fs"))]
mod tests {
    use super::*;
    #[test]
    fn shared_bodies_are_counted_once_and_lru_evicts_to_ninety_percent() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let lib = Library::open(&db).unwrap();
        let c = Connection::open(db).unwrap();
        let path = dir.path().join("lyrics/cache");
        fs::create_dir_all(&path).unwrap();
        let body = |n: i64| format!("{n:064x}");
        let add = |n: i64, hash: &str| {
            c.execute(
                "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,
                    match_version,status,remote_id,asset_hash,fetched_at_ms,last_used_at_ms,
                    expires_at_ms)
                 VALUES('lyrics',?1,'lrclib','key','1',1,'lyrics','12',?2,0,?1,2000)",
                params![n, hash],
            )
            .unwrap();
        };
        for n in 0..32 {
            fs::File::create(path.join(format!("{}.txt", body(n))))
                .unwrap()
                .set_len(1 << 20)
                .unwrap();
            add(n, &body(n));
        }
        add(35, &body(0));
        assert!(!lib.prune_lyrics_cache(100).unwrap());
        fs::File::create(path.join(format!("{}.txt", body(32))))
            .unwrap()
            .set_len(1 << 20)
            .unwrap();
        add(32, &body(32));
        assert!(lib.prune_lyrics_cache(200).unwrap());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 28);
        for n in 0..=32 {
            assert_eq!(
                path.join(format!("{}.txt", body(n))).exists(),
                !(1..=5).contains(&n)
            );
        }
        let entry = lib
            .cached_lyrics(TrackId(1), "lrclib", "key", 300)
            .unwrap()
            .unwrap();
        assert_eq!(entry.remote_id.as_deref(), Some("12"));
        assert!(entry.raw.is_none());
        assert!(lib.prune_lyrics_cache(2000).unwrap());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    }
    #[test]
    fn staging_reclaims_orphans_then_rechecks_local_evidence_and_commit_permission() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let lib = Library::open(&db).unwrap();
        let c = Connection::open(db).unwrap();
        let music = dir.path().join("song.flac");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/fixtures/sine44_a.flac"),
            music,
        )
        .unwrap();
        c.execute(
            "INSERT INTO roots(id,path,added_at) VALUES(1,?1,0)",
            [dir.path().to_str().unwrap()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,album_key,added_at,updated_at)
                   VALUES(1,1,'song.flac',1,1,'a',0,0)",
            [],
        )
        .unwrap();
        let id = TrackId(1);
        let stamp = lib.metadata_stamp(id).unwrap().unwrap();
        let cache = dir.path().join("lyrics/cache");
        fs::create_dir_all(&cache).unwrap();
        let entry = CacheEntry {
            key: "key".into(),
            provider: "lrclib".into(),
            version: "1".into(),
            match_version: 2,
            status: "lyrics".into(),
            remote_id: Some("37".into()),
            score: None,
            format: Some("plain".into()),
            raw: Some("The tide turns slowly".into()),
            fetched_at_ms: 11,
            expires_at_ms: 1000,
        };
        for add_sidecar in [true, false] {
            let orphan = cache.join(format!("{}.txt", digest("orphan")));
            let staged = cache.join(format!("{}.txt", digest(entry.raw.as_ref().unwrap())));
            fs::write(&orphan, b"orphan").unwrap();
            let sidecar = dir.path().join("song.lrc");
            let path = sidecar.clone();
            let checks = std::sync::atomic::AtomicUsize::new(0);
            let guard = PublicationGuard {
                local: LocalRequirement::Absent,
                current: Box::new(move || {
                    let check = checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if check == 0 {
                        assert!(!staged.exists());
                        return true;
                    }
                    if check == 1 {
                        // Already on the writer, after staging and the INSERT.
                        assert!(!orphan.exists());
                        assert!(staged.exists());
                        if add_sidecar {
                            fs::write(&path, "Late arrival").unwrap();
                        }
                        true
                    } else {
                        // This callback runs at the commit boundary. It should
                        // never be reached if a local sidecar won.
                        assert!(!add_sidecar);
                        false
                    }
                }),
            };
            assert!(
                !lib.publish_checked(id, stamp, None, Some(entry.clone()), 20, Some(guard))
                    .unwrap()
            );
            assert!(
                lib.cached_lyrics(id, "lrclib", "key", 21)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
            if add_sidecar {
                fs::remove_file(sidecar).unwrap();
            }
        }
        // A plain file can also change after the worker's final read.
        let path = dir.path().join("song.lrc");
        fs::write(&path, "The tide turns slowly").unwrap();
        let local = lib.checked_lyrics(id).unwrap().unwrap();
        let guard = PublicationGuard {
            local: LocalRequirement::Unchanged(local_fingerprint(&local)),
            current: Box::new(move || {
                fs::write(&path, "[00:05]The tide turns slowly").unwrap();
                true
            }),
        };
        assert!(
            !lib.publish_checked(id, stamp, None, Some(entry.clone()), 20, Some(guard))
                .unwrap()
        );
        assert!(!lib.has_lyrics_cache(id, false, 21).unwrap());
        fs::remove_file(dir.path().join("song.lrc")).unwrap();
        // A failed INSERT after staging must not leave the new asset behind.
        c.execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON metadata_cache
            BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
        assert!(
            lib.publish_lyrics(id, stamp, None, Some(entry.clone()), 20)
                .is_err()
        );
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
        c.execute_batch("DROP TRIGGER refuse").unwrap();
        assert!(
            lib.publish_lyrics(id, stamp, None, Some(entry.clone()), 20)
                .unwrap()
        );
        assert!(lib.clear_metadata_cache().unwrap());
        lib.release_root(crate::RootId(1)).unwrap();
        let revoked = PublicationGuard {
            local: LocalRequirement::Absent,
            current: Box::new(|| false),
        };
        assert!(
            !lib.publish_checked(id, stamp, None, Some(entry.clone()), 20, Some(revoked))
                .unwrap()
        );
        assert!(
            lib.publish_lyrics(id, stamp, None, Some(entry), 20)
                .is_err()
        );
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
    }
}
