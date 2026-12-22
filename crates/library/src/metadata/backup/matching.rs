use super::*;

#[derive(Default)]
pub struct Matches {
    pub(super) same: bool,
    pub(super) mapped_roots: HashSet<i64>,
    pub(super) folders: filters::Folders,
    pub(super) queries: HashMap<i64, String>,
    pub skipped: Vec<(String, &'static str)>,
    pub(super) settings: HashMap<String, String>,
    pub skipped_albums: usize,
    pub(super) encodings: HashMap<i64, String>,
    pub skipped_encodings: usize,
    pub(super) tracks: HashMap<i64, Song>,
    pub(super) artists: HashMap<(String, String), String>,
    pub(super) albums: HashMap<String, String>,
    pub(super) counts: HashMap<String, usize>,
    pub fingerprint: String,
    pub(super) album_gains: Vec<(String, f64, f64, i64)>,
}

impl Matches {
    pub fn track(&self, id: i64) -> Option<i64> {
        self.tracks.get(&id).map(|t| t.id)
    }
    pub fn duration(&self, id: i64) -> Option<u64> {
        self.tracks.get(&id)?.duration_ms
    }
    pub fn album<'a>(&'a self, key: &'a str) -> Option<&'a str> {
        if self.same {
            Some(key)
        } else {
            self.albums.get(key).map(String::as_str)
        }
    }
    pub(super) fn subject(&self, ch: &Choice) -> Option<String> {
        if ch.kind == "lyrics" {
            return self
                .track(ch.subject.parse().ok()?)
                .map(|id| id.to_string());
        }
        if self.same {
            return ch.local_subject.clone();
        }
        if ch.mode == "album_cover" && self.cover(ch).is_none() {
            return None;
        }
        self.artists
            .get(&(ch.kind.clone(), ch.subject.clone()))
            .cloned()
    }
    pub(super) fn cover<'a>(&'a self, ch: &'a Choice) -> Option<&'a str> {
        if self.same {
            return ch.album.as_deref();
        }
        ch.anchor
            .and_then(|id| self.tracks.get(&id))
            .map(|t| t.album_key.as_str())
            .or_else(|| self.album(ch.album.as_ref()?))
    }
}

impl Song {
    fn tags(&self) -> (String, String, String) {
        (
            normalize(&self.title),
            normalize(&self.artist),
            normalize(&self.album),
        )
    }
    fn compatible_path(&self, other: &Song) -> bool {
        if !matches!((self.duration_ms,other.duration_ms),(Some(a),Some(b)) if a.abs_diff(b)<=2000)
        {
            return false;
        }
        match (self.cue, other.cue) {
            (None, None) => true,
            (Some(_), Some(_)) => {
                // CUE offsets are CD frames, 75 per second. A missing end
                // denotes the end of the audio file.
                let near = |a: Option<i64>, b: Option<i64>| {
                    matches!((a,b),(Some(x),Some(y))
                        if x.abs_diff(y)<=crate::cue::CD_FRAMES_PER_SECOND)
                };
                self.sheet.as_ref().is_some_and(|v| !v.is_empty())
                    && self.sheet == other.sheet
                    && near(self.cue_start, other.cue_start)
                    && ((self.cue_end.is_none() && other.cue_end.is_none())
                        || near(self.cue_end, other.cue_end))
            }
            _ => false,
        }
    }
    fn identical(&self, other: &Song) -> bool {
        self.duration_ms.is_some()
            && self.codec.is_some()
            && self.sample_rate.is_some()
            && self.channels.is_some()
            && self.size > 0
            && self.size == other.size
            && self.duration_ms == other.duration_ms
            && self.codec == other.codec
            && self.sample_rate == other.sample_rate
            && self.channels == other.channels
            && self.cue_start == other.cue_start
            && self.cue_end == other.cue_end
    }
}

impl Library {
    pub fn match_backup(&self, data: &Data) -> Result<Matches> {
        if self
            .inner
            .scan_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .busy()
        {
            return Err(LibraryError::Corrupt("scan_running".into()));
        }
        self.inner.pool.read(|c| {
            let _pages = Sequential::begin(c)?;
            let tx = c.unchecked_transaction()?;
            let files = self.inner.storage.files.as_ref();
            let roots = folder_names(&tx, files)?;
            let local = songs(&tx, files, &roots, &mut 0)?;
            data.match_to(&tx, local)
        })
    }
}
impl Data {
    pub fn missing<'a>(&'a self, m: &'a Matches) -> impl Iterator<Item = &'a Song> {
        self.tracks.iter().filter(|t| !m.tracks.contains_key(&t.id))
    }
    pub fn skipped_plays(&self, m: &Matches) -> usize {
        self.history
            .iter()
            .filter(|p| m.track(p.track).is_none())
            .count()
    }
    pub fn skipped_choices(&self, m: &Matches) -> usize {
        self.choices
            .iter()
            .filter(|ch| m.subject(ch).is_none())
            .count()
            + m.skipped_albums
            + m.skipped_encodings
    }
    pub(super) fn identical(&self, m: &Matches) -> HashSet<i64> {
        self.tracks
            .iter()
            .filter(|t| m.tracks.get(&t.id).is_some_and(|dest| t.identical(dest)))
            .map(|t| t.id)
            .collect()
    }
    pub fn matched_loudness(&self, m: &Matches) -> usize {
        let same = self.identical(m);
        self.loudness
            .iter()
            .filter(|l| same.contains(&l.track))
            .count()
    }
    /// Compute the scalar album gains on the worker, one histogram at
    /// a time. The writer only expands validated bins into SQLite blobs.
    pub fn prepare_album_gains(&self, m: &mut Matches) -> Result<()> {
        let same = self.identical(m);
        let mut sorted: Vec<_> = self
            .loudness
            .iter()
            .filter(|l| same.contains(&l.track))
            .collect();
        sorted.sort_unstable_by_key(|l| &m.tracks[&l.track].album_key);
        for group in
            sorted.chunk_by(|a, b| m.tracks[&a.track].album_key == m.tracks[&b.track].album_key)
        {
            let key = &m.tracks[&group[0].track].album_key;
            if m.counts.get(key) != Some(&group.len())
                || crate::AlbumKey(key.clone()).is_unknown_album()
                || group
                    .iter()
                    .any(|l| !m.tracks[&l.track].active || l.bins.is_none())
            {
                continue;
            }
            let mut merged: Option<mpmp_engine::Loudness> = None;
            let mut measured = 0;
            for l in group {
                let bytes = l.statistics()?.ok_or_else(invalid)?;
                let stats =
                    mpmp_engine::Loudness::from_statistics(&bytes, l.peak).ok_or_else(invalid)?;
                if let Some(total) = &mut merged {
                    total.merge_statistics(&stats).map_err(|_| invalid())?;
                } else {
                    merged = Some(stats);
                }
                measured = measured.max(l.measured);
            }
            if let Some(stats) = merged
                && let Some(lufs) = stats.integrated_lufs
            {
                m.album_gains
                    .push((key.clone(), lufs, stats.sample_peak, measured));
            }
        }
        Ok(())
    }
    pub(super) fn fingerprint(&self, local: &[Song], m: &Matches) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update([u8::from(m.same)]);
        for t in local.iter().filter(|t| m.same || t.active) {
            hash.update(serde_json::to_vec(t).map_err(|_| invalid())?);
            hash.update(t.version.as_bytes());
        }
        for ch in &self.choices {
            hash.update(serde_json::to_vec(&m.subject(ch)).map_err(|_| invalid())?);
        }
        Ok(format!("{:x}", hash.finalize()))
    }
    fn match_to(&self, c: &Connection, mut local: Vec<Song>) -> Result<Matches> {
        let same = identity(c)? == self.library_id;
        if !same {
            local.retain(|t| t.active)
        }
        if local.is_empty() {
            return Err(LibraryError::Corrupt("empty_library".into()));
        }
        let mut m = Matches {
            same,
            artists: artists(c)?
                .into_iter()
                .map(|(key, name)| (name, key))
                .collect(),
            ..Default::default()
        };
        for t in local.iter().filter(|t| t.active) {
            *m.counts.entry(t.album_key.clone()).or_default() += 1;
        }
        if same {
            let ids: HashSet<_> = self.tracks.iter().map(|t| t.id).collect();
            for t in &local {
                if ids.contains(&t.id) {
                    m.tracks.insert(t.id, t.clone());
                }
            }
        } else {
            self.across_libraries(&local, &mut m);
        }
        m.fingerprint = self.fingerprint(&local, &m)?;
        m.smart_playlists(self)?;
        // Count every source row involved in a conflict, including the first.
        let mut collisions = HashSet::new();
        for (src, mode) in &self.albums {
            if let Some(key) = m.album(src).map(str::to_owned)
                && m.settings
                    .insert(key.clone(), mode.clone())
                    .is_some_and(|v| v != *mode)
            {
                collisions.insert(key);
            }
        }
        m.settings.retain(|k, _| !collisions.contains(k));
        m.skipped_albums = self
            .albums
            .iter()
            .filter(|(k, _)| m.album(k).is_none_or(|key| collisions.contains(key)))
            .count();
        m.mapped_roots = if same {
            self.roots
                .iter()
                .copied()
                .chain(self.tracks.iter().map(|t| t.root_id))
                .chain(self.encodings.iter().map(|e| e.0))
                .collect()
        } else {
            m.folders.mapped_targets().collect()
        };
        let root = |id: i64| if same { Some(id) } else { m.folders.root(id) };
        let mut conflicts = HashSet::new();
        for (id, label) in &self.encodings {
            if let Some(dest) = root(*id)
                && m.encodings
                    .insert(dest, label.clone())
                    .is_some_and(|v| v != *label)
            {
                conflicts.insert(dest);
            }
        }
        m.encodings.retain(|k, _| !conflicts.contains(k));
        m.skipped_encodings = self
            .encodings
            .iter()
            .filter(|(id, _)| root(*id).is_none_or(|k| conflicts.contains(&k)))
            .count();
        Ok(m)
    }

    fn across_libraries(&self, local: &[Song], m: &mut Matches) {
        m.folders.note_sources(&self.tracks);
        let mut paths = HashMap::new();
        let mut tags = HashMap::new();
        for (i, t) in local.iter().enumerate() {
            paths
                .entry(t.relative_path.as_str())
                .or_insert_with(Vec::new)
                .push(i);
            if let Some(duration) = t.duration_ms {
                tags.entry(t.tags())
                    .or_insert_with(Vec::new)
                    .push((duration, i));
            }
        }
        for group in tags.values_mut() {
            group.sort_unstable()
        }
        let mut selected = HashMap::new();
        for t in &self.tracks {
            let mut candidates = paths
                .get(t.relative_path.as_str())
                .into_iter()
                .flatten()
                .copied()
                .filter(|&i| !t.relative_path.is_empty() && t.compatible_path(&local[i]))
                .peekable();
            let by_path = if let Some(first) = candidates.next() {
                if candidates.peek().is_none() {
                    Some(first)
                } else {
                    let mut named = std::iter::once(first)
                        .chain(candidates)
                        .filter(|&i| !t.folder.is_empty() && local[i].folder == t.folder);
                    let Some(one) = named.next() else { continue };
                    if named.next().is_some() {
                        continue;
                    }
                    Some(one)
                }
            } else {
                None
            };
            let index = by_path.or_else(|| {
                if t.title.trim().is_empty() {
                    return None;
                }
                let ms = t.duration_ms?;
                let group = tags.get(&t.tags())?;
                let begin = group.partition_point(|(d, _)| *d < ms.saturating_sub(2000));
                let end = group.partition_point(|(d, _)| *d <= ms.saturating_add(2000));
                (end == begin + 1).then(|| group[begin].1)
            });
            if let Some(i) = index {
                let exact = by_path.is_some();
                let entry = selected.entry(i).or_insert((exact, Some(t)));
                if exact && !entry.0 {
                    *entry = (true, Some(t))
                } else if exact == entry.0 && entry.1.is_none_or(|old| old.id != t.id) {
                    entry.1 = None
                }
            }
        }
        let mut split = HashSet::new();
        for (i, (_, source)) in selected {
            let Some(src) = source else { continue };
            let dest = &local[i];
            m.folders.add(src, dest);
            if m.albums
                .insert(src.album_key.clone(), dest.album_key.clone())
                .is_some_and(|old| old != dest.album_key)
            {
                split.insert(src.album_key.clone());
            }
            m.tracks.insert(src.id, dest.clone());
        }
        m.albums.retain(|k, _| !split.contains(k));
    }
}
