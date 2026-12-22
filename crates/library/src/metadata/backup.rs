//! Portable data only. Local row ids in the file are foreign keys within the
//! document. Only the originating library can reuse these identities.
use super::artist_store::ArtistImageStore;
use crate::loudness::VERSION;
use crate::{Library, LibraryError, Result, normalize};
use base64::prelude::*;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

mod apply;
mod filters;
mod matching;
mod pictures;
mod validate;
pub use matching::Matches;
use pictures::Picture;
pub use validate::SafetyData;

fn invalid() -> LibraryError {
    LibraryError::Corrupt("invalid_backup".into())
}
fn check(ok: bool) -> Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}

// Source track id, play and skip counts, first and last counted play.
type TrackStats = (i64, u64, u64, Option<i64>, Option<i64>);

#[derive(Serialize, Deserialize)]
pub struct Data {
    #[serde(default)]
    library_id: String,
    // Preserve the distinction between an unmapped root and a mapped root
    // using automatic encoding, including same-library empty folders.
    #[serde(default, deserialize_with = "validate::bounded::<_,_,10000>")]
    roots: Vec<i64>,
    #[serde(default, deserialize_with = "validate::bounded::<_,_,100000>")]
    rejected: Vec<(String, String)>,
    #[serde(default, deserialize_with = "validate::bounded::<_,_,10000>")]
    encodings: Vec<(i64, String)>,
    #[serde(default)]
    pub invalid_rows: u32,
    #[serde(default)]
    pub missing_photos: u32,
    #[serde(default)]
    pub limited_photos: u32,
    #[serde(default)]
    pub limited_rows: u32,
    #[serde(default, deserialize_with = "validate::bounded::<_,_,100000>")]
    manual_loudness: Vec<i64>,
    #[serde(default)]
    loudness_paused: bool,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    tracks: Vec<Song>,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    users: Vec<(i64, Option<u8>, bool)>,
    #[serde(deserialize_with = "validate::bounded::<_,_,10000>")]
    playlists: Vec<Playlist>,
    #[serde(deserialize_with = "validate::bounded::<_,_,500000>")]
    history: Vec<Play>,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    stats: Vec<TrackStats>,
    #[serde(deserialize_with = "validate::bounded::<_,_,200000>")]
    choices: Vec<Choice>,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    offsets: Vec<(i64, i32)>,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    albums: Vec<(String, String)>,
    #[serde(deserialize_with = "validate::bounded::<_,_,100000>")]
    loudness: Vec<Measurement>,
    #[serde(deserialize_with = "validate::bounded::<_,_,4096>")]
    pictures: Vec<Picture>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Song {
    pub id: i64,
    #[serde(default)]
    root_id: i64,
    #[serde(default)]
    opaque_path: bool,
    sheet: Option<String>,
    folder: String,
    pub relative_path: String,
    pub title: String,
    pub artist: String,
    album: String,
    album_artist: String,
    disc: Option<u32>,
    track: Option<u32>,
    album_key: String,
    cue: Option<u32>,
    cue_start: Option<i64>,
    cue_end: Option<i64>,
    duration_ms: Option<u64>,
    size: u64,
    codec: Option<String>,
    sample_rate: Option<u32>,
    channels: Option<u32>,
    #[serde(skip)]
    version: String,
    #[serde(skip)]
    active: bool,
}

#[derive(Serialize, Deserialize)]
struct Playlist {
    id: i64,
    name: String,
    query: Option<String>,
    limit: Option<u32>,
    created: i64,
    updated: i64,
    #[serde(deserialize_with = "validate::bounded::<_,_,500000>")]
    items: Vec<i64>,
}
#[derive(Serialize, Deserialize)]
struct Play {
    track: i64,
    context: Option<String>,
    started: i64,
    played: i64,
    reason: String,
    origin: String,
}
#[derive(Serialize, Deserialize)]
struct Choice {
    local_subject: Option<String>,
    kind: String,
    subject: String,
    mode: String,
    provider: Option<String>,
    remote_id: Option<String>,
    mbid: Option<String>,
    qid: Option<String>,
    title: Option<String>,
    pin: Option<String>,
    custom: Option<String>,
    album: Option<String>,
    anchor: Option<i64>,
}
#[derive(Serialize, Deserialize)]
struct Measurement {
    track: i64,
    lufs: Option<f64>,
    peak: f64,
    measured: i64,
    incomplete: bool,
    // R128 v1 stores 1000 little-endian u64 bins. Most of them are empty.
    bins: Option<Bins>,
}
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Bins(#[serde(deserialize_with = "validate::bounded::<_,_,1000>")] Vec<(u16, u64)>);

impl Measurement {
    fn statistics(&self) -> Result<Option<Vec<u8>>> {
        let Some(Bins(bins)) = &self.bins else {
            return Ok(None);
        };
        check(bins.len() <= 1000)?;
        let mut bytes = vec![0; 8005];
        bytes[..5].copy_from_slice(b"R128\x01");
        let mut last = None;
        for &(index, n) in bins {
            check(index < 1000 && n > 0 && last.is_none_or(|i| i < index))?;
            last = Some(index);
            let start = 5 + index as usize * 8;
            bytes[start..start + 8].copy_from_slice(&n.to_le_bytes());
        }
        Ok(Some(bytes))
    }
}

// Sequential passes over every R128 blob would otherwise fault up to
// 256 MiB into each connection's mapping. Use the bounded SQLite page
// cache during these passes and restore the usual tuning afterwards.
struct Sequential<'a>(&'a Connection);
impl<'a> Sequential<'a> {
    fn begin(c: &'a Connection) -> Result<Self> {
        #[cfg(target_pointer_width = "64")]
        c.pragma_update(None, "mmap_size", 0)?;
        Ok(Self(c))
    }
}
impl Drop for Sequential<'_> {
    fn drop(&mut self) {
        let _ = crate::db::pool::tune(self.0);
    }
}

fn rows<T>(
    c: &Connection,
    sql: &str,
    f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    Ok(c.prepare(sql)?
        .query_map([], f)?
        .collect::<rusqlite::Result<_>>()?)
}

// A storage-class or range error belongs to this row. Never swallow a
// SQLite execution error (e.g. a failed disk read).
fn stored_rows<T>(
    invalid: &mut u32,
    c: &Connection,
    sql: &str,
    f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut result = Vec::new();
    for row in c.prepare(sql)?.query_map([], f)? {
        match row {
            Ok(row) => result.push(row),
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::IntegralValueOutOfRange(..)
                | rusqlite::Error::FromSqlConversionFailure(..),
            ) => *invalid += 1,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}

fn artists(c: &Connection) -> Result<HashMap<String, (String, String)>> {
    let mut keys = HashMap::new();
    for (key, norm) in rows(c, "SELECT key,name_norm FROM person_artists", |r| {
        Ok((r.get(0)?, r.get(1)?))
    })? {
        keys.insert(key, ("person".into(), norm));
    }
    for norm in rows(
        c,
        "SELECT artist_norm FROM artists UNION SELECT artist_norm FROM albums WHERE artist_norm<>''",
        |r| r.get::<_, String>(0),
    )? {
        let key = super::artist::artist_page_key(crate::ArtistView::AlbumGroup, &norm);
        keys.insert(key, ("group".into(), norm));
    }
    Ok(keys)
}

// SAF resolves these names from its local scan index.
fn folder_names(
    c: &Connection,
    files: &dyn mpmp_storage::LibraryStorage,
) -> Result<HashMap<String, String>> {
    let paths = rows(c, "SELECT path FROM roots", |r| r.get::<_, String>(0))?;
    Ok(paths
        .into_iter()
        .map(|root| {
            let name = files.backup_folder_name(&root);
            (root, name)
        })
        .collect())
}

fn songs(
    c: &Connection,
    files: &dyn mpmp_storage::LibraryStorage,
    roots: &HashMap<String, String>,
    invalid_rows: &mut u32,
) -> Result<Vec<Song>> {
    let sql = format!(
        "SELECT t.id,r.path,t.rel_path,ifnull(t.title,''),ifnull(t.artist,''),ifnull(t.album,''),
        ifnull(t.album_artist,''),t.disc_no,t.track_no,t.album_key,t.cue_number,t.cue_start,t.cue_end,
        t.duration_ms,t.size,t.codec,t.sample_rate,t.channels,{VERSION},t.available AND NOT t.hidden AND NOT r.removed,t.root_id,t.cue_sheet
        FROM tracks t JOIN roots r ON r.id=t.root_id ORDER BY t.id"
    );
    stored_rows(invalid_rows, c, &sql, |r| {
        let root: String = r.get(1)?;
        let key: String = r.get(2)?;
        let relative_path = files.backup_relative_path(&root, &key);
        let folder = roots.get(&root).cloned().unwrap_or_default();
        Ok(Song {
            id: r.get(0)?,
            folder,
            relative_path: relative_path.clone(),
            title: r.get(3)?,
            artist: r.get(4)?,
            album: r.get(5)?,
            album_artist: r.get(6)?,
            disc: r.get(7)?,
            track: r.get(8)?,
            album_key: r.get(9)?,
            cue: r.get(10)?,
            cue_start: r.get(11)?,
            cue_end: r.get(12)?,
            duration_ms: r.get::<_, Option<i64>>(13)?.map(|n| n as u64),
            size: r.get::<_, i64>(14)? as u64,
            codec: r.get(15)?,
            sample_rate: r.get(16)?,
            channels: r.get(17)?,
            version: r.get(18)?,
            active: r.get(19)?,
            root_id: r.get(20)?,
            opaque_path: key != relative_path,
            sheet: r
                .get::<_, Option<String>>(21)?
                .map(|s| files.backup_relative_path(&root, &s)),
        })
    })
}

fn identity(c: &Connection) -> Result<String> {
    Ok(c.query_row(
        "SELECT printf('%016x',value) FROM meta WHERE key='backup_library_id'",
        [],
        |r| r.get(0),
    )?)
}
impl Library {
    pub fn committed_restore(&self, id: i64) -> Result<bool> {
        self.inner.pool.read(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='last_restore' AND value=?)",
                [id],
                |r| r.get(0),
            )?)
        })
    }
    pub fn finish_restore_pictures(&self) -> Result<()> {
        self.prune_custom_artist_images()
    }

    pub fn backup_directory(&self) -> &std::path::Path {
        &self.inner.backup_dir
    }
    pub fn backup_data(
        &self,
        queue: &[i64],
        query_folders: bool,
        safety: Option<&std::path::Path>,
    ) -> Result<Data> {
        self.flush()?;
        let _lock = self.inner.custom_artist_images.lock();
        self.inner.pool.read(|c| {
            let _pages = Sequential::begin(c)?;
            let tx = c.unchecked_transaction()?;
            let files = self.inner.storage.files.as_ref();
            let roots = folder_names(&tx, files)?;
            let mut invalid_rows = 0;
            let tracks = songs(&tx, files, &roots, &mut invalid_rows)?;
            Data::read(
                &tx,
                tracks,
                invalid_rows,
                &self.inner.custom_artist_images,
                queue,
                query_folders,
                safety,
            )
        })
    }
}
impl Data {
    fn read(
        c: &Connection,
        tracks: Vec<Song>,
        mut invalid_rows: u32,
        store: &ArtistImageStore,
        queue: &[i64],
        query_folders: bool,
        safety: Option<&std::path::Path>,
    ) -> Result<Self> {
        let mut playlists = stored_rows(
            &mut invalid_rows,
            c,
            "SELECT id,name,query_json,item_limit,created_at,updated_at FROM playlists WHERE deleted_at IS NULL ORDER BY id",
            |r| {
                Ok(Playlist {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    query: r.get(2)?,
                    limit: r.get(3)?,
                    created: r.get(4)?,
                    updated: r.get(5)?,
                    items: vec![],
                })
            },
        )?;
        let mut lists: HashMap<_, _> = playlists.iter_mut().map(|p| (p.id, p)).collect();
        for (list, id) in stored_rows(
            &mut invalid_rows,
            c,
            "SELECT playlist_id,track_id FROM playlist_items ORDER BY playlist_id,position,id",
            |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)),
        )? {
            if let Some(p) = lists.get_mut(&list) {
                p.items.push(id)
            }
        }
        let people = artists(c)?;
        let choice_sql = "SELECT kind,subject,mode,provider,remote_id,artist_mbid,qid,\
            file_title,pinned_version,custom_hash,album_key,anchor_track
            FROM metadata_choice WHERE kind IN ('artist_image','lyrics') AND mode!='auto'";
        let mut choices = stored_rows(&mut invalid_rows, c, choice_sql, |r| {
            Ok(Choice {
                local_subject: None,
                kind: r.get(0)?,
                subject: r.get(1)?,
                mode: r.get(2)?,
                provider: r.get(3)?,
                remote_id: r.get(4)?,
                mbid: r.get(5)?,
                qid: r.get(6)?,
                title: r.get(7)?,
                pin: r.get(8)?,
                custom: r.get(9)?,
                album: r.get(10)?,
                anchor: r.get(11)?,
            })
        })?;
        for ch in &mut choices {
            if ch.kind == "artist_image" {
                ch.local_subject = Some(ch.subject.clone());
                // A tag edit can remove the last occurrence of a name while
                // its choice survives. Keep it in the file and count it as
                // unmatched. An opaque key alone cannot identify a person.
                if let Some(person) = people.get(&ch.subject) {
                    (ch.kind, ch.subject) = person.clone();
                } else {
                    ch.kind = "unresolved".into();
                }
            }
        }
        let (pictures, missing_photos, limited_photos) =
            Picture::collect(store, &mut choices, safety)?;
        let mut loudness = vec![];
        let mut statement = c.prepare(&format!(
            "SELECT track_id,integrated_lufs,sample_peak,measured_at,analysis_incomplete,statistics
            FROM track_loudness JOIN tracks t ON track_id=t.id WHERE version={VERSION}"
        ))?;
        let mut cursor = statement.query([])?;
        while let Some(r) = cursor.next()? {
            let measurement = (|| -> Result<Measurement> {
                let peak = r.get(2)?;
                let bins = if let Some(bytes) = r.get::<_, Option<Vec<u8>>>(5)? {
                    check(bytes.len() == 8005 && bytes.starts_with(b"R128\x01"))?;
                    Some(Bins(
                        bytes[5..]
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .enumerate()
                            .filter_map(|(i, b)| {
                                let n = u64::from_le_bytes(*b);
                                (n != 0).then_some((i as u16, n))
                            })
                            .collect(),
                    ))
                } else {
                    None
                };
                Ok(Measurement {
                    track: r.get(0)?,
                    lufs: r.get(1)?,
                    peak,
                    measured: r.get(3)?,
                    incomplete: r.get(4)?,
                    bins,
                })
            })();
            match measurement {
                Ok(value) => loudness.push(value),
                Err(_) => invalid_rows += 1,
            }
        }
        let mut data = Self {
            library_id: identity(c)?,
            roots: rows(c, "SELECT id FROM roots ORDER BY id", |r| r.get(0))?,
            manual_loudness: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT track_id FROM loudness_queue WHERE origin='user' ORDER BY sequence,track_id",
                |r| r.get(0),
            )?,
            loudness_paused: c.query_row(
                "SELECT EXISTS(SELECT 1 FROM loudness_lane WHERE pause_reason='user')",
                [],
                |r| r.get(0),
            )?,
            rejected: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT subject,input_hash FROM metadata_cache WHERE kind='artist_rejected' AND provider='mb_commons'",
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?,
            encodings: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT id,forced_encoding FROM roots WHERE forced_encoding IS NOT NULL",
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?,
            missing_photos,
            limited_photos,
            limited_rows: 0,
            tracks,
            playlists,
            choices,
            pictures,
            loudness,
            users: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT track_id,rating,loved FROM track_user WHERE rating IS NOT NULL OR loved",
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?,
            history: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT track_id,context,started_at,played_ms,ended_reason,origin FROM play_events ORDER BY id",
                |r| {
                    Ok(Play {
                        track: r.get(0)?,
                        context: r.get(1)?,
                        started: r.get(2)?,
                        played: r.get(3)?,
                        reason: r.get(4)?,
                        origin: r.get(5)?,
                    })
                },
            )?,
            stats: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT track_id,min(play_count,2147483647),min(skip_count,2147483647),first_played_at,last_played_at FROM track_stats",
                |r| {
                    Ok((
                        r.get(0)?,
                        u64::from(r.get::<_, u32>(1)?),
                        u64::from(r.get::<_, u32>(2)?),
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )?,
            offsets: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT track_id,delay_ms FROM lyrics_offsets",
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?,
            albums: stored_rows(
                &mut invalid_rows,
                c,
                "SELECT album_key,work_grouping FROM album_settings",
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?,
            invalid_rows,
        };
        let ids = data.references(queue);
        let albums: HashSet<_> = data
            .albums
            .iter()
            .map(|a| &a.0)
            .chain(data.choices.iter().filter_map(|ch| ch.album.as_ref()))
            .collect();
        let map_folders = query_folders
            || data
                .playlists
                .iter()
                .any(|p| p.query.as_ref().is_some_and(|q| filters::uses_folders(q)));
        let roots: HashSet<_> = data.encodings.iter().map(|(id, _)| *id).collect();
        data.tracks.retain(|t| {
            map_folders
                || roots.contains(&t.root_id)
                || ids.contains(&t.id)
                || albums.contains(&t.album_key)
        });
        if safety.is_none() {
            data.limit_sections();
        }
        data.clean_stored();
        // The caller removes dangling player references before writing the file.
        data.validate(&[], safety)?;
        Ok(data)
    }

    /// Account for the play that the successful replacement retires.
    pub fn add_interrupted_play(&mut self, event: crate::PlayEvent) {
        let id = event.track_id.0;
        let Some(track) = self.tracks.iter().find(|t| t.id == id) else {
            self.invalid_rows += 1;
            return;
        };
        let started = event.started_at;
        // A gapless change can record this play before the snapshot is read.
        if self
            .history
            .iter()
            .rev()
            .any(|p| p.track == id && p.started == started)
        {
            return;
        }
        let counted =
            crate::play_stats::classify(event.ended_reason, event.played_ms, track.duration_ms);
        self.history.push(Play {
            track: id,
            context: event.context,
            started,
            played: event.played_ms as i64,
            reason: event.ended_reason.as_str().into(),
            origin: event.origin,
        });
        if counted.play {
            if let Some((_, plays, _, first, last)) = self.stats.iter_mut().find(|s| s.0 == id) {
                *plays += 1;
                *first = Some(first.unwrap_or(started).min(started));
                *last = Some(last.unwrap_or(started).max(started));
            } else {
                self.stats.push((id, 1, 0, Some(started), Some(started)));
            }
        }
    }

    pub fn track_ids(&self) -> HashSet<i64> {
        self.tracks.iter().map(|t| t.id).collect()
    }
    fn references(&self, queue: &[i64]) -> HashSet<i64> {
        queue
            .iter()
            .copied()
            .chain(self.manual_loudness.iter().copied())
            .chain(self.users.iter().map(|u| u.0))
            .chain(self.history.iter().map(|p| p.track))
            .chain(self.stats.iter().map(|s| s.0))
            .chain(self.playlists.iter().flat_map(|p| p.items.iter().copied()))
            .chain(self.choices.iter().filter_map(|ch| {
                if ch.kind == "lyrics" {
                    ch.subject.parse().ok()
                } else {
                    ch.anchor
                }
            }))
            .chain(self.offsets.iter().map(|o| o.0))
            .chain(self.loudness.iter().map(|l| l.track))
            .collect()
    }
    pub fn counts(&self) -> BTreeMap<String, u32> {
        [
            ("tracks", self.tracks.len()),
            ("manual_loudness", self.manual_loudness.len()),
            ("encodings", self.encodings.len()),
            ("rejections", self.rejected.len()),
            ("loved", self.users.iter().filter(|u| u.2).count()),
            (
                "ratings",
                self.users.iter().filter(|u| u.1.is_some()).count(),
            ),
            ("playlists", self.playlists.len()),
            (
                "smart",
                self.playlists.iter().filter(|p| p.query.is_some()).count(),
            ),
            ("plays", self.history.len()),
            ("stats", self.stats.len()),
            ("pictures", self.pictures.len()),
            ("choices", self.choices.len()),
            ("offsets", self.offsets.len()),
            ("albums", self.albums.len()),
            ("loudness", self.loudness.len()),
        ]
        .into_iter()
        .map(|(k, n)| (k.to_owned(), n as u32))
        .collect()
    }
}

#[test]
fn interrupted_play_already_in_the_history_is_not_counted_twice() {
    let mut data: Data = serde_json::from_value(serde_json::json!({
        "tracks":[{"id":1,"root_id":1,"folder":"","relative_path":"a.flac","title":"a",
            "artist":"","album":"","album_artist":"","album_key":"k","size":1,"duration_ms":1000}],
        "playlists":[],"users":[],"history":[],"stats":[],"offsets":[],"albums":[],
        "loudness":[],"choices":[],"pictures":[]
    }))
    .unwrap();
    let play = |started_at| crate::PlayEvent {
        track_id: crate::TrackId(1),
        context: None,
        started_at,
        played_ms: 1000,
        ended_reason: crate::EndedReason::Completed,
        origin: "ui".into(),
    };
    data.add_interrupted_play(play(5));
    data.add_interrupted_play(play(5));
    assert_eq!((data.history.len(), data.stats[0].1), (1, 1));
    data.add_interrupted_play(play(6));
    assert_eq!((data.history.len(), data.stats[0].1), (2, 2));
}
