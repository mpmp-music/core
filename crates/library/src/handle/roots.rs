use super::*;
use crate::{db::reads, journal};

impl Library {
    // ---- roots ---

    /// Validates that this location is a root directory in the configured storage.
    pub fn check_root_directory(&self, path: &Path) -> Result<()> {
        if self.inner.storage.files.is_directory(path) {
            Ok(())
        } else {
            Err(LibraryError::NotADirectory(path.to_owned()))
        }
    }

    /// Checks whether a reachable location matches an already registered active root.
    pub fn has_root_at(&self, path: &Path) -> Result<bool> {
        let storage = self.inner.storage.files.as_ref();
        let canonical = storage_access::canonical(storage, path)?;
        Ok(self.roots()?.iter().any(|root| {
            storage_access::canonical(storage, &root.path)
                .is_ok_and(|other| storage.same_dir(&other, &canonical))
        }))
    }

    /// Adds a folder to the library; returns the existing id if it is already a root (no
    /// action), and revives a removed root with the same path (same id and track ids).
    /// Folders inside or around an active root are rejected. Call [`Library::scan`] to
    /// index it. Recorded as `root_add`; its undo removes the root again. A path checked
    /// by the caller ([`ActionMeta::checked`]) must still be the folder's canonical form
    /// (else `location_changed`).
    pub fn add_root(&self, path: &Path, meta: ActionMeta<'_>) -> Result<Done<RootId>> {
        self.inner.check_open()?;
        self.check_root_directory(path)?;
        // Canonical, so that `..`, symlinks and (on Windows) letter case cannot make two
        // roots overlap unnoticed.
        let canonical = storage_access::canonical(self.inner.storage.files.as_ref(), path)?;
        if meta.checked && canonical != path {
            return Err(storage_access::location_changed(path));
        }
        let path = canonical;
        let origin = meta.owned();
        let storage = self.inner.storage.files.clone();
        self.inner
            .writer
            .run_data(move |conn| writer::add_root(storage.as_ref(), conn, &path, origin.meta()))
    }

    /// Removes a root. Removal is soft: its tracks become unavailable but keep their rows,
    /// so re-adding the same folder (then scanning) brings back the same track ids and the
    /// play history stays linked. Recorded as `root_remove`; its undo makes the root active
    /// again (its tracks come back with the next scan). Removing a root that is removed
    /// already changes nothing (no action); an unknown id is `root_not_found`.
    pub fn remove_root(&self, id: RootId, meta: ActionMeta<'_>) -> Result<Done<()>> {
        let origin = meta.owned();
        let done = self
            .inner
            .writer
            .run_data(move |conn| writer::remove_root(conn, id, origin.meta()))?;
        self.inner.file_access.resume(id);
        Ok(done)
    }

    /// Stop opening files in this root and wait for all registered file access to end.
    /// Session-local: `resume_root`, removing the root, or reopening the library ends suspension.
    pub fn release_root(&self, root: RootId) -> Result<bool> {
        self.check_active_root(root)?;
        let changed = self.suspend_root(root)?;
        if !self.wait_root_idle(root, std::time::Duration::from_secs(5))? {
            return Err(LibraryError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "root file access did not drain within 5 seconds",
            )));
        }
        Ok(changed)
    }
    /// Mark suspension without waiting. Call before stopping playback and draining leases.
    pub fn suspend_root(&self, root: RootId) -> Result<bool> {
        let path = self.check_active_root(root)?;
        let changed = self.inner.file_access.suspend(root);
        self.inner.storage.files.invalidate_lyrics(&path);
        Ok(changed)
    }
    /// Audit an authorized root-access request, independently of its later barrier
    /// result. Record before changing state so journal I/O errors fail closed.
    pub fn audit_root_access(
        &self,
        root: RootId,
        released: bool,
        meta: ActionMeta<'_>,
    ) -> Result<ActionId> {
        self.check_active_root(root)?;
        let origin = meta.owned();
        self.inner.writer.run(move |conn| {
            let kind = if released {
                "root_release"
            } else {
                "root_resume"
            };
            let tx = conn.unchecked_transaction()?;
            let path: String = tx.query_row(
                "SELECT path FROM roots WHERE id=?1 AND removed = 0",
                [root.0],
                |row| row.get(0),
            )?;
            let id = journal::record_audit(
                &tx,
                origin.meta(),
                kind,
                format!("request {kind} for library root {root}"),
                1,
                now_ms(),
            )?;
            let details =
                serde_json::json!({"v":1,"details":{"type":"root","root":root.0,"path":path}});
            tx.execute(
                "UPDATE actions SET details_json=?2 WHERE id=?1",
                rusqlite::params![id.0, details.to_string()],
            )?;
            tx.commit()?;
            Ok(id)
        })
    }
    pub fn wait_root_idle(&self, root: RootId, timeout: std::time::Duration) -> Result<bool> {
        self.inner.check_open()?;
        Ok(self.inner.file_access.wait_idle(root, timeout))
    }
    /// Leases for a playback URI; acquire before resolver/open and retain through decode.
    pub fn playback_lease(&self, uri: &MediaUri) -> Result<Vec<crate::FileLease>> {
        self.inner.check_open()?;
        match uri.to_file_path() {
            Some(path) => self.path_leases(&path),
            None => self
                .inner
                .pool
                .read(reads::root_paths)?
                .into_iter()
                .filter(|(_, path)| self.inner.storage.files.owns_media_uri(path, uri.as_str()))
                .map(|(root, _)| {
                    self.inner
                        .file_access
                        .acquire(root)
                        .ok_or(LibraryError::RootReleased(root))
                })
                .collect(),
        }
    }
    /// Re-enable file access. Does not start playback or a scan itself.
    pub fn resume_root(&self, root: RootId) -> Result<bool> {
        let path = self.check_active_root(root)?;
        self.inner.storage.files.invalidate_lyrics(&path);
        Ok(self.inner.file_access.resume(root))
    }
    pub fn root_released(&self, root: RootId) -> bool {
        self.inner.file_access.released(root)
    }

    /// Restore the session's provider barriers before starting any workers.
    pub fn initialize_root_grants(&self) -> Result<()> {
        if let Some(grants) = self.inner.storage.files.granted_roots() {
            for root in self.roots()? {
                if !grants.contains(&root.path) {
                    self.inner.file_access.await_grant(root.id);
                }
            }
        }
        Ok(())
    }

    /// Whether there are provisional barriers owned by the grant checker.
    pub fn pending_root_grants(&self) -> bool {
        self.inner.file_access.pending_grants()
    }

    /// One host snapshot covers all waiting roots. Only newly confirmed
    /// roots need a rescan. Explicit releases still require resume_root.
    pub fn retry_root_grants(&self) -> Result<Vec<RootId>> {
        let Some(grants) = self.inner.storage.files.granted_roots() else {
            return Ok(vec![]);
        };
        Ok(self
            .roots()?
            .into_iter()
            .filter(|root| {
                grants.contains(&root.path) && self.inner.file_access.confirm_grant(root.id)
            })
            .map(|root| root.id)
            .collect())
    }

    /// Records a provider root whose grant was revoked. The host must first release
    /// the root and drain all access. Rows, user metadata and references are retained.
    pub fn mark_root_unavailable(&self, root: RootId) -> Result<u64> {
        self.inner.mark_root_unavailable(root)
    }
    fn check_active_root(&self, root: RootId) -> Result<PathBuf> {
        use rusqlite::OptionalExtension;
        self.inner.pool.read(|c| {
            let path: Option<String> = c
                .query_row(
                    "SELECT path FROM roots WHERE id=?1 AND removed=0",
                    [root.0],
                    |r| r.get(0),
                )
                .optional()?;
            path.map(PathBuf::from).ok_or_else(|| {
                LibraryError::not_found(NotFound::Root, format!("library root {root}"))
            })
        })
    }
    /// Hold across a complete physical file read, including opening and decoding.
    pub fn file_lease(&self, track: TrackId) -> Result<crate::FileLease> {
        let track = self
            .track(track)?
            .ok_or_else(|| LibraryError::not_found(NotFound::Track, "unknown track"))?;
        self.inner
            .file_access
            .acquire(track.root_id)
            .ok_or(LibraryError::RootReleased(track.root_id))
    }

    /// Explicit M3U paths inside a released root must obey the same barrier as media.
    /// Hold both the named location and its resolved location until the operation ends.
    pub(super) fn path_leases(&self, path: &Path) -> Result<Vec<crate::FileLease>> {
        let roots = self.inner.pool.read(reads::root_paths)?;
        let mut leases = Vec::new();
        let mut held = std::collections::HashSet::new();
        let mut hold = |path: &Path| -> Result<()> {
            for (id, root_path) in &roots {
                if path.starts_with(root_path) && held.insert(*id) {
                    leases.push(
                        self.inner
                            .file_access
                            .acquire(*id)
                            .ok_or(LibraryError::RootReleased(*id))?,
                    );
                }
            }
            Ok(())
        };
        hold(path)?;
        if let Ok(resolved) = std::fs::canonicalize(path) {
            hold(&resolved)?;
        } else if let Some(parent) = path.parent()
            && let Ok(parent) = std::fs::canonicalize(parent)
        {
            hold(&parent)?;
        }
        Ok(leases)
    }

    /// Sets or clears the encoding used for Latin-1 ID3 text in this root, instead of
    /// detection. Files of the root are re-read on the next scan.
    pub fn set_root_encoding(&self, id: RootId, label: Option<&str>) -> Result<()> {
        let label = match label {
            None => None,
            Some(label) => match encoding_for_label(label) {
                Some(encoding) => Some(encoding.name().to_ascii_lowercase()),
                None => {
                    return Err(LibraryError::invalid(
                        Invalid::UnknownEncoding,
                        format!("unknown text encoding {label:?}"),
                    ));
                }
            },
        };
        self.inner
            .writer
            .call(|reply| WriteCmd::SetRootEncoding { id, label, reply })
    }

    /// Internal scoped scanning; None retains the ordinary full-library scan.
    pub fn scan_roots(
        &self,
        roots: Option<Vec<RootId>>,
        progress: impl Fn(crate::ScanProgress) + Send + 'static,
    ) -> Result<crate::ScanStart> {
        crate::scan::start_scoped(
            Arc::clone(&self.inner),
            roots.map(|ids| ids.into_iter().collect()),
            progress,
        )
    }

    /// Retry only these directories beneath active registered roots. This repair pass
    /// preserves missing/out-of-scope rows; ordinary verification handles removals.
    pub fn scan_directories(
        &self,
        directories: Vec<PathBuf>,
        progress: impl Fn(crate::ScanProgress) + Send + 'static,
    ) -> Result<crate::ScanStart> {
        crate::scan::start_directories(Arc::clone(&self.inner), directories, progress)
    }

    pub fn roots(&self) -> Result<Vec<Root>> {
        self.inner.pool.read(reads::roots)
    }

    /// Whether root `id` is removed (`Some(true)`), active (`Some(false)`) or unknown
    /// (`None`).
    pub fn root_removed(&self, id: RootId) -> Result<Option<bool>> {
        self.inner.pool.read(|conn| reads::root_removed(conn, id))
    }

    /// Starts an incremental scan of all roots on a background thread. `progress` is called
    /// from that thread, at most about ten times a second and once at the end.
    ///
    /// Only one scan runs at a time: a request while one runs returns
    /// [`ScanStart::Coalesced`] with the running scan's id and makes it do another pass over
    /// the then current roots before it finishes; its [`crate::ScanReport`] covers that pass
    /// and counts the request. Fails only if the scan thread cannot be started.
    pub fn scan(&self, progress: impl Fn(ScanProgress) + Send + 'static) -> Result<ScanStart> {
        scan::start(self.inner.clone(), progress)
    }

    /// Requests cancellation of the active scan, including coalesced passes.
    /// Returns whether a live scan received a new cancellation request.
    pub fn cancel_scan(&self) -> bool {
        self.inner
            .scan_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel()
    }
}

impl Inner {
    pub(crate) fn mark_root_unavailable(&self, root: RootId) -> Result<u64> {
        self.writer.run_data(move |conn| {
            let tx = conn.transaction()?;
            // Grant loss hides the rows but does not cancel user work. The
            // normal removal trigger still runs, so snapshot just this root's
            // work and put it back before the transaction becomes visible.
            tx.execute(
                "CREATE TEMP TABLE suspended_queue AS SELECT q.* FROM loudness_queue q
                 JOIN tracks t ON t.id=q.track_id WHERE t.root_id=?1 AND t.available=1",
                [root.0],
            )?;
            // Deleting a queue row cascades to its retry budgets. Preserve
            // every version, including ones hidden by the current stamp.
            tx.execute_batch(
                "CREATE TEMP TABLE suspended_retry AS SELECT b.* FROM loudness_queue_retry b
                 JOIN suspended_queue q ON q.track_id=b.track_id;",
            )?;
            tx.execute(
                "CREATE TEMP TABLE suspended_partial AS SELECT p.* FROM track_loudness_partial p
                 JOIN tracks t ON t.id=p.track_id WHERE t.root_id=?1 AND t.available=1",
                [root.0],
            )?;
            let count = tx.execute(
                "UPDATE tracks SET available = 0 WHERE root_id = ?1 AND available = 1",
                [root.0],
            )?;
            tx.execute_batch(
                "INSERT INTO loudness_queue SELECT * FROM suspended_queue;
                 INSERT INTO loudness_queue_retry SELECT * FROM suspended_retry;
                 INSERT INTO track_loudness_partial SELECT * FROM suspended_partial;
                 DROP TABLE suspended_retry;
                 DROP TABLE suspended_queue;
                 DROP TABLE suspended_partial;",
            )?;
            if count != 0 {
                crate::db::schema::refresh_aggregates(&tx)?;
            }
            tx.commit()?;
            Ok(count as u64)
        })
    }
}
