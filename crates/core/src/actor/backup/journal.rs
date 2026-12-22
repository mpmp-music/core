//! One transaction directory per restore. SQLite's last_restore is the
//! commit decision. Publishing the directory by rename is the durable
//! core-complete marker. Its host.json survives until the host acknowledges.
use super::*;
use crate::contract::{PendingRestore, QueryResult, SafetyCopy};
use serde::de::DeserializeOwned;
pub(super) const TXN: &str = ".transaction";
pub(super) const FILE: &str = "backup.mpmpbackup";
const MAX_BYTES: u64 = 256 << 20;
const HOST: &str = "host.json";
const SUMMARY: &str = "report.json";
const STATE: &str = ".mpmp-restore-state";
const PREFS: &str = ".mpmp-restore-prefs";

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 48 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn marker(id: &str) -> i64 {
    // Last 64 bits of a fresh, random token. meta stores SQLite integers.
    u64::from_str_radix(&id[32..], 16).expect("validated restore id") as i64
}

pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    })?
    .sync_all()?;
    // Windows has no way to sync a directory.
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}
fn read<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    Ok(serde_json::from_reader(io::BufReader::new(
        fs::File::open(path)?,
    ))?)
}
fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let mut out = io::BufWriter::new(fs::File::create(path)?);
    serde_json::to_writer(&mut out, value)?;
    out.flush()?;
    out.get_ref().sync_all()
}
fn directories(dir: &Path) -> io::Result<Vec<String>> {
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if valid_id(&name) && entry.file_type()?.is_dir() {
            ids.push(name)
        }
    }
    ids.sort_unstable_by(|a, b| b.cmp(a));
    Ok(ids)
}
fn prune(dir: &Path) -> io::Result<()> {
    let mut total = 0;
    for (i, id) in directories(dir)?.into_iter().enumerate() {
        let path = dir.join(id);
        for entry in fs::read_dir(&path)? {
            total += entry?.metadata()?.len();
        }
        if i > 0 && (i >= 3 || total > MAX_BYTES) && !path.join(HOST).try_exists()? {
            // A kill during removal must not expose a half-deleted entry.
            let trash = dir.join(".pruning");
            fs::rename(path, &trash)?;
            sync_dir(dir)?;
            fs::remove_dir_all(trash)?;
        }
    }
    sync_dir(dir)
}
pub(super) fn pending(dir: &Path) -> io::Result<Option<PendingRestore>> {
    for id in directories(dir)? {
        let path = dir.join(id).join(HOST);
        if path.try_exists()? {
            return read(&path).map(Some);
        }
    }
    Ok(None)
}
// A committed transaction is visible even if a state-file rename failed.
// Never offer an uncommitted transaction to the host.
fn committed(lib: &Library) -> io::Result<Option<Decision>> {
    let path = lib.backup_directory().join(TXN).join("commit.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let decision: Decision = read(&path)?;
    if !valid_id(&decision.id) {
        return Err(io::Error::other("invalid restore journal"));
    }
    Ok(lib
        .committed_restore(marker(&decision.id))
        .map_err(io::Error::other)?
        .then_some(decision))
}

fn active(lib: &Library) -> io::Result<Option<PendingRestore>> {
    let dir = lib.backup_directory();
    if committed(lib)?.is_some() {
        let path = dir.join(TXN).join(HOST);
        if path.try_exists()? {
            return read(&path).map(Some);
        }
    }
    pending(dir)
}

pub(super) fn safety_path(lib: &Library, id: &str) -> Result<PathBuf> {
    if !valid_id(id) {
        return Err(invalid("invalid_backup"));
    }
    // A report may already offer Undo while its directory is awaiting
    // publication. Explain the pending work instead of reporting a lost file.
    if committed(lib)
        .map_err(failure)?
        .is_some_and(|decision| decision.id == id)
    {
        return Err(invalid("restore_finishing"));
    }
    Ok(lib.backup_directory().join(id).join(FILE))
}

pub(super) fn acknowledge(lib: &Library, id: &str) -> Result<bool> {
    if !valid_id(id) {
        return Err(invalid("invalid_backup"));
    }
    let dir = lib.backup_directory();
    let current = match active(lib) {
        Ok(Some(current)) => current,
        Ok(None) => return Ok(true),
        Err(error) => {
            tracing::warn!(%error, "restore acknowledgement deferred");
            return Ok(false);
        }
    };
    if current.safety_id != id {
        return Err(invalid("backup_changed"));
    }
    let cleanup = || -> io::Result<()> {
        let copy = if committed(lib)?.is_some() {
            // Keep the decision until startup has published both core files.
            dir.join(TXN)
        } else {
            let copy = dir.join(id);
            remove(&copy.join("commit.json"))?;
            copy
        };
        remove(&copy.join(HOST))?;
        sync_dir(&copy)
    };
    if let Err(error) = cleanup() {
        tracing::warn!(%error,"restore acknowledged, cleanup deferred");
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn list(catalog: &dyn Catalog, pending_only: bool) -> QueryResult {
    let get = || -> Result<QueryResult> {
        let lib = catalog
            .metadata_store()
            .ok_or_else(|| crate::catalog::not_supported("backup"))?;
        let dir = lib.backup_directory();
        let mut copies = Vec::new();
        if !pending_only {
            let mut paths = Vec::new();
            if committed(lib).map_err(failure)?.is_some() {
                paths.push(dir.join(TXN));
            }
            paths.extend(
                directories(dir)
                    .map_err(failure)?
                    .iter()
                    .map(|id| dir.join(id)),
            );
            for path in paths {
                match read::<SafetyCopy>(&path.join(SUMMARY)) {
                    Ok(mut copy) => {
                        if path.ends_with(TXN) {
                            deferred(&mut copy.report);
                        }
                        copies.push(copy);
                    }
                    Err(error) => tracing::warn!(%error,"unreadable safety report"),
                }
            }
        }
        Ok(QueryResult::SafetyBackups {
            copies,
            pending: active(lib).map_err(failure)?,
        })
    };
    get().unwrap_or_else(|error| QueryResult::Err { error })
}

pub(super) fn deferred(report: &mut BackupReport) {
    report.warnings.insert("finishing".into(), 1);
}

pub(super) fn begin(dir: &Path) -> Result<()> {
    if pending(dir).map_err(failure)?.is_some() {
        return Err(invalid("host_pending"));
    }
    let txn = dir.join(TXN);
    fs::create_dir_all(dir).map_err(failure)?;
    sync_dir(dir.parent().unwrap()).map_err(failure)?;
    fs::create_dir(&txn).map_err(failure)?;
    Ok(())
}

/// Runs on the backup worker. A partial preparation has no commit marker.
pub(super) fn prepare(
    dir: &Path,
    safety: Document,
    report: &mut BackupReport,
    host: &serde_json::Value,
) -> Result<()> {
    let txn = dir.join(TXN);
    // Keep creation order even if the device clock goes backwards. The
    // displayed timestamp remains the original wall-clock creation time.
    let last = directories(dir)
        .map_err(failure)?
        .first()
        .and_then(|id| u64::from_str_radix(&id[..16], 16).ok())
        .unwrap_or_default();
    let serial = (unix_ms() as u64).max(last.saturating_add(1));
    let id = format!("{serial:016x}{}", crate::metadata::token());
    report.safety_id = Some(id.clone());
    if safety.core.invalid_rows > 0 {
        report
            .warnings
            .insert("local_rows".into(), safety.core.invalid_rows);
    }
    if safety.core.missing_photos > 0 {
        report
            .warnings
            .insert("local_photos".into(), safety.core.missing_photos);
    }
    safety.write(&txn.join(FILE), u64::MAX).map_err(failure)?;
    write(
        &txn.join(SUMMARY),
        &SafetyCopy {
            id: id.clone(),
            created_at: safety.created_at,
            counts: safety.counts,
            report: report.clone(),
        },
    )
    .map_err(failure)?;
    write(
        &txn.join(HOST),
        &PendingRestore {
            safety_id: id,
            host: host.clone(),
        },
    )
    .map_err(failure)?;
    sync_dir(&txn).map_err(failure)?;
    sync_dir(dir).map_err(failure)?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct Decision {
    id: String,
    has_state: bool,
}

/// Called inside the SQL transaction once destination playlist IDs are known.
pub(super) fn stage(
    dir: &Path,
    id: String,
    state: Option<&Path>,
    next: &SavedState,
    prefs: &crate::metadata::Preferences,
) -> io::Result<()> {
    if let Some(path) = state {
        StateFile::new(path.with_file_name(STATE)).save(next)?;
        write(&path.with_file_name(PREFS), prefs)?;
        sync_dir(path.parent().unwrap())?;
    }
    let txn = dir.join(TXN);
    write(
        &txn.join("preparing"),
        &Decision {
            id,
            has_state: state.is_some(),
        },
    )?;
    fs::rename(txn.join("preparing"), txn.join("commit.json"))?;
    sync_dir(&txn)
}
fn publish(stage: &Path, live: &Path) -> io::Result<()> {
    if stage.try_exists()? {
        fs::rename(stage, live)?;
    } else if !live.try_exists()? {
        return Err(io::Error::other("missing staged restore file"));
    }
    sync_dir(live.parent().unwrap())
}
fn complete(dir: &Path, state: Option<&Path>, decision: Decision) -> io::Result<()> {
    if decision.has_state {
        let path = state.ok_or_else(|| io::Error::other("restore requires a state file"))?;
        publish(&path.with_file_name(STATE), path)?;
        publish(
            &path.with_file_name(PREFS),
            &path.with_file_name("metadata-settings.json"),
        )?;
    }
    fs::rename(dir.join(TXN), dir.join(decision.id))?;
    sync_dir(dir)
}

pub(super) fn discard(dir: &Path, state: Option<&Path>) -> io::Result<()> {
    if let Some(path) = state {
        for name in [STATE, PREFS, ".mpmp-restore-state.tmp"] {
            remove(&path.with_file_name(name))?;
        }
    }
    let txn = dir.join(TXN);
    if txn.try_exists()? {
        fs::remove_dir_all(txn)?;
    }
    Ok(())
}

/// A later successful save must supersede a still-staged restore, even
/// across another crash. Update the staged value first, then publish it.
pub(crate) fn save_newer(temp: &Path, live: &Path, metadata: bool) -> io::Result<()> {
    let staged = live.with_file_name(if metadata { PREFS } else { STATE });
    if live != staged && staged.try_exists()? {
        fs::rename(temp, &staged)?;
        sync_dir(staged.parent().unwrap())?;
        publish(&staged, live)
    } else {
        fs::rename(temp, live)
    }
}

/// Housekeeping has no bearing on the durable commit decision.
fn housekeeping(lib: &Library) -> bool {
    let dir = lib.backup_directory();
    let tidy = || -> io::Result<()> {
        let trash = dir.join(".pruning");
        if trash.try_exists()? {
            fs::remove_dir_all(trash)?;
        }
        prune(dir)
    };
    let mut done = true;
    if let Err(error) = tidy() {
        tracing::warn!(%error,"safety-copy pruning deferred");
        done = false;
    }
    if let Err(error) = lib.finish_restore_pictures() {
        tracing::warn!(%error,"artist picture cleanup deferred");
        done = false;
    }
    done
}

/// Startup cannot load stale state after a committed transaction. Cleanup
/// failures, however, must never prevent startup.
pub(crate) fn recover(lib: &Library, state: Option<&Path>) -> io::Result<()> {
    let dir = lib.backup_directory();
    if !dir.try_exists()? {
        return Ok(());
    }
    if let Some(decision) = committed(lib)? {
        complete(dir, state, decision)?;
    } else if let Err(error) = discard(dir, state) {
        tracing::warn!(%error,"staged restore cleanup deferred");
    }
    housekeeping(lib);
    Ok(())
}

pub(super) fn finish(lib: &Library, state: Option<&Path>, report: &mut BackupReport) {
    let dir = lib.backup_directory();
    let id = report.safety_id.clone().expect("prepared safety copy");
    match complete(
        dir,
        state,
        Decision {
            id: id.clone(),
            has_state: state.is_some(),
        },
    ) {
        Ok(()) if housekeeping(lib) => return,
        Ok(()) => (),
        Err(error) => tracing::warn!(%error,"committed restore will finish at next startup"),
    }
    deferred(report);
    // Persist the note where possible. Publication failure must never
    // destroy the original summary or turn success into a failed restore.
    let folder = if dir.join(TXN).is_dir() {
        dir.join(TXN)
    } else {
        dir.join(id)
    };
    let note = || -> io::Result<()> {
        let mut copy: SafetyCopy = read(&folder.join(SUMMARY))?;
        deferred(&mut copy.report);
        write(&folder.join("note.tmp"), &copy)?;
        fs::rename(folder.join("note.tmp"), folder.join(SUMMARY))?;
        sync_dir(&folder)
    };
    if let Err(error) = note() {
        tracing::warn!(%error,"could not save restore completion note");
    }
}

#[cfg(all(test, feature = "desktop-fs"))]
mod tests;
