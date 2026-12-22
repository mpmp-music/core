//! Artist page state from the catalog and the private image store.
use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{artist_store::digest, artist_tags};
use crate::db::reads::{self, ARTIST_MEMBER_AVAILABLE, artist_membership};
use crate::{
    AlbumKey, ArtistView, CoverArt, Library, LibraryError, NotFound, Result, RootId, TrackId,
};

pub use crate::db::reads::ArtistCoverRef;

mod lookup;
pub use lookup::{ArtistIdentity, ArtistPublication};
mod backlog;
pub use backlog::{ArtistPhotoBacklog, ArtistPhotoState};
mod carry;
#[cfg(all(test, feature = "desktop-fs"))]
pub(crate) use carry::FAIL_PERSON_CARRY;
mod custom;
pub use custom::PreparedArtistImage;

const PHOTO_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    pub title: String,
    pub author: String,
    pub credit: String,
    pub source_url: String,
    pub license: String,
    pub version: Option<String>,
    pub jurisdiction: Option<String>,
    pub license_url: Option<String>,
    pub pd_basis: Option<String>,
    pub notices: Vec<String>,
    pub changes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistAsset {
    pub provider: String,
    pub remote_id: String,
    pub revision: String,
    pub artist_mbid: String,
    pub qid: String,
    pub file_title: String,
    pub attribution: Attribution,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtistChoice {
    Auto,
    Never,
    Review,
    Pin {
        provider: String,
        remote_id: Option<String>,
        artist_mbid: String,
        qid: Option<String>,
        file_title: Option<String>,
        revision: Option<String>,
    },
    AlbumCover {
        album: AlbumKey,
    },
    Custom {
        hash: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArtistPhotoMode {
    Auto,
    Background,
    Pin,
    RefreshPin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistPhotoRef {
    pub asset: ArtistAsset,
    pub content_hash: String,
    pub width: u32,
    pub height: u32,
    pub checked_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtistImageRef {
    Cover(ArtistCoverRef),
    Photo(Box<ArtistPhotoRef>),
    Custom {
        hash: String,
        width: u32,
        height: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistImagePage {
    pub key: String,
    pub choice: ArtistChoice,
    pub choice_revision: i64,
    pub needs_choice: bool,
    pub custom_missing: bool,
    pub lookup_state: Option<String>,
    pub cover_root_version: u64,
    pub image: Option<ArtistImageRef>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtistEvidence {
    pub key: String,
    pub choice_revision: i64,
    pub member_tracks: Vec<TrackId>,
    pub mbids: BTreeMap<String, Vec<TrackId>>,
    cache_epoch: u64,
    pub album_titles: Vec<String>,
    pub album_years: BTreeMap<String, Option<i32>>,
    pub tags_pending: bool,
    pub automatic_lookup: bool,
    pub input_hash: String,
    pub display_hash: String,
}

/// MusicBrainz placeholders are not real photo subjects.
pub fn artist_is_placeholder(name: &str, mbid: &str) -> bool {
    artist_special_id(mbid)
        || matches!(
            crate::normalize(name).as_str(),
            "various artists"
                | "[unknown]"
                | "[no artist]"
                | "[anonymous]"
                | "[traditional]"
                | "[data]"
                | "[deleted artist]"
                | "[dialogue]"
                | "[silence]"
        )
}

fn artist_special_id(mbid: &str) -> bool {
    matches!(
        mbid,
        "89ad4ac3-39f7-470e-963a-56509c546377" | "125ec42a-7229-4250-afc5-e057484327fe"
    )
}

/// Compute the view-specific page identity. Use the lookup methods to establish
/// that this identity has a page in the catalog.
pub fn artist_page_key(view: ArtistView, name: &str) -> String {
    Page::new(view, name).key
}

struct Page {
    view: ArtistView,
    norm: String,
    person: String,
    key: String,
}

impl Page {
    fn new(view: ArtistView, name: &str) -> Self {
        let norm = crate::normalize(name);
        let person = crate::person::person_key(&norm);
        let key = match view {
            ArtistView::Person => person.clone(),
            ArtistView::AlbumGroup => format!("group:v1:{}", digest(norm.as_bytes())),
        };
        Self {
            view,
            norm,
            person,
            key,
        }
    }

    fn member_key(&self) -> &str {
        match self.view {
            ArtistView::Person => &self.person,
            ArtistView::AlbumGroup => &self.norm,
        }
    }

    fn exists(&self, conn: &Connection) -> Result<()> {
        let sql = match self.view {
            ArtistView::Person => "SELECT 1 FROM person_artists WHERE key=?1",
            ArtistView::AlbumGroup => {
                "SELECT 1 FROM artists WHERE artist_norm=?1
                UNION ALL SELECT 1 FROM albums WHERE artist_norm=?1 LIMIT 1"
            }
        };
        if conn.prepare_cached(sql)?.exists([self.member_key()])? {
            Ok(())
        } else {
            Err(LibraryError::not_found(
                NotFound::Artist,
                "artist page no longer exists",
            ))
        }
    }

    fn choice(&self, conn: &Connection) -> Result<(ArtistChoice, i64, Option<TrackId>)> {
        Ok(conn.prepare_cached(
            "SELECT mode,revision,provider,remote_id,artist_mbid,qid,file_title,pinned_version,album_key,anchor_track,custom_hash
             FROM metadata_choice WHERE kind='artist_image' AND subject=?1"
        )?.query_row([&self.key], |r| {
            let mode: String = r.get(0)?;
            let choice = match mode.as_str() {
                "never" => ArtistChoice::Never,
                "review" => ArtistChoice::Review,
                "pin" => ArtistChoice::Pin {
                    provider: r.get(2)?, remote_id: r.get(3)?, artist_mbid: r.get(4)?,
                    qid: r.get(5)?, file_title: r.get(6)?, revision: r.get(7)?,
                },
                "custom" => ArtistChoice::Custom { hash: r.get(10)? },
                "album_cover" => ArtistChoice::AlbumCover { album: AlbumKey(r.get(8)?) },
                _ => ArtistChoice::Auto,
            };
            Ok((choice, r.get(1)?, r.get::<_, Option<i64>>(9)?.map(TrackId)))
        }).optional()?.unwrap_or((ArtistChoice::Auto, 0, None)))
    }

    fn other_key(&self) -> String {
        match self.view {
            ArtistView::Person => format!("group:v1:{}", digest(self.norm.as_bytes())),
            ArtistView::AlbumGroup => self.person.clone(),
        }
    }

    fn member(
        &self,
        conn: &Connection,
        roots: &str,
        album: Option<&str>,
        track: Option<TrackId>,
    ) -> Result<Option<(AlbumKey, TrackId)>> {
        let membership = artist_membership(self.view);
        let sql = format!(
            "SELECT t.album_key,t.id FROM {membership} AND {ARTIST_MEMBER_AVAILABLE}
               AND (?3 IS NULL OR t.album_key=?3) AND (?4 IS NULL OR t.id=?4)
             ORDER BY t.id LIMIT 1"
        );
        Ok(conn
            .prepare_cached(&sql)?
            .query_row(
                params![self.member_key(), roots, album, track.map(|id| id.0)],
                |r| Ok((AlbumKey(r.get(0)?), TrackId(r.get(1)?))),
            )
            .optional()?)
    }

    fn cover(
        &self,
        conn: &Connection,
        roots: &str,
        fixed: Option<&str>,
        failed: &str,
    ) -> Result<Option<ArtistCoverRef>> {
        reads::artist_cover_ref(
            conn,
            self.view,
            self.member_key(),
            roots,
            "[]",
            fixed,
            failed,
        )
    }

    fn mbid_roles(&self) -> &'static str {
        match self.view {
            ArtistView::Person => "m.role='track'",
            ArtistView::AlbumGroup => "
              ((trim(coalesce(t.album_artist,''))<>'' AND m.role='album'
                AND (SELECT count(*) FROM track_artist_mbids z WHERE z.track_id=t.id AND z.role='album')=1)
               OR (trim(coalesce(t.album_artist,''))='' AND NOT t.compilation AND m.role='track'
                AND (SELECT count(*) FROM track_artists a WHERE a.track_id=t.id)=1))",
        }
    }

    fn display_hash<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> String {
        let mut hash = Sha256::new()
            .chain_update(b"artist-display:v3\0")
            .chain_update(self.key.as_bytes());
        for id in ids {
            hash.update(id.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }

    fn has_auto_photo(
        &self,
        conn: &Connection,
        display_hash: &str,
        tag: Option<String>,
    ) -> Result<bool> {
        let tag = match tag {
            Some(ref id) => merged_artist(conn, id)?.or(tag),
            None => None,
        };
        Ok(conn
            .prepare_cached(
                "SELECT 1 FROM metadata_cache c JOIN artist_assets a
               ON a.provider=c.provider AND a.remote_id=c.remote_id
               AND a.revision=c.format AND a.content_hash=c.asset_hash
             WHERE c.kind='artist_image' AND c.subject=?1
               AND ((?3 IS NULL AND (c.input_hash=?2 OR c.match_version=3)) OR a.artist_mbid=?3)
               AND c.provider='theaudiodb' LIMIT 1",
            )?
            .exists(params![self.key, display_hash, tag])?)
    }

    fn auto_photo_assets(
        &self,
        conn: &Connection,
        display_hash: &str,
        tag_mbid: Option<String>,
    ) -> Result<Vec<(ArtistAsset, String, i64)>> {
        let tag_mbid = match tag_mbid {
            Some(ref id) => merged_artist(conn, id)?.or(tag_mbid),
            None => None,
        };
        Ok(conn
            .prepare_cached(&format!(
                "SELECT {ASSET_COLUMNS} FROM metadata_cache c JOIN artist_assets a
               ON a.provider=c.provider AND a.remote_id=c.remote_id
               AND a.revision=c.format AND a.content_hash=c.asset_hash
             WHERE c.kind='artist_image' AND c.subject=?1
               AND ((?3 IS NULL AND (c.input_hash=?2 OR c.match_version=3)) OR a.artist_mbid=?3)
               AND c.provider='theaudiodb'
             ORDER BY c.fetched_at_ms DESC"
            ))?
            .query_map(params![self.key, display_hash, tag_mbid], asset_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn pin_photo_asset(
        &self,
        conn: &Connection,
        choice: &ArtistChoice,
    ) -> Result<Option<(ArtistAsset, String, i64)>> {
        match choice {
            ArtistChoice::Pin {
                provider,
                remote_id: Some(id),
                revision: Some(version),
                artist_mbid,
                qid,
                file_title,
            } => Ok(conn
                .prepare_cached(&format!(
                    "SELECT {ASSET_COLUMNS} FROM artist_assets a WHERE provider=?1 AND remote_id=?2
                     AND revision=?3 AND artist_mbid=?4 AND qid IS ?5 AND file_title IS ?6"
                ))?
                .query_row(
                    params![provider, id, version, artist_mbid, qid, file_title],
                    asset_row,
                )
                .optional()?),
            _ => Ok(None),
        }
    }

    fn display_binding(
        &self,
        conn: &Connection,
        roots: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        if !artist_tags::auto_name(&self.norm)
            || self.norm.len() > 512
            || self.member(conn, roots, None, None)?.is_none()
        {
            return Ok(None);
        }
        let membership = artist_membership(self.view);
        let selected = self.mbid_roles();
        let sql = format!(
            "WITH members AS (SELECT t.* FROM {membership} AND {ARTIST_MEMBER_AVAILABLE}
                AND NOT t.tags_pending AND t.artists_parser_version>=?4)
             SELECT DISTINCT m.mbid FROM members t CROSS JOIN track_artist_mbids m ON m.track_id=t.id
             WHERE m.artist_key=?3 AND {selected} LIMIT 2"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![
            self.member_key(),
            roots,
            self.person,
            crate::person::PARSER_VERSION
        ])?;
        let id = rows
            .next()?
            .map(|row| row.get::<_, String>(0))
            .transpose()?;
        if rows.next()?.is_some() || id.as_deref().is_some_and(artist_special_id) {
            return Ok(None);
        }
        Ok(Some((self.display_hash(id.as_deref()), id)))
    }

    fn evidence(
        &self,
        conn: &Connection,
        roots: &str,
        revision: i64,
        cache_epoch: u64,
    ) -> Result<ArtistEvidence> {
        let membership = artist_membership(self.view);
        let selected = self.mbid_roles();
        // Join after establishing membership. The role and name must still agree with
        // the page, including for a one-track appearance on a compilation.
        let sql = format!(
            "WITH members AS (SELECT t.* FROM {membership} AND {ARTIST_MEMBER_AVAILABLE})
             SELECT t.id,t.album,t.album_norm,(t.compilation OR t.group_artist_norm='various artists'),m.mbid,t.year,(t.tags_pending=1)
             FROM members t LEFT JOIN track_artist_mbids m
               ON m.track_id=t.id AND m.artist_key=?3 AND {selected}
               AND NOT t.tags_pending AND t.artists_parser_version>=?4
             ORDER BY t.id,m.ordinal"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![
            self.member_key(),
            roots,
            self.person,
            crate::person::PARSER_VERSION
        ])?;
        let mut members = Vec::new();
        let mut ids = BTreeMap::<String, Vec<TrackId>>::new();
        let mut titles = Vec::new();
        let mut seen_titles = HashSet::new();
        let mut titles_key = BTreeMap::new();
        let mut album_years = BTreeMap::new();
        let mut tags_pending = false;
        while let Some(row) = rows.next()? {
            let id = TrackId(row.get(0)?);
            let title: Option<String> = row.get(1)?;
            let norm: String = row.get(2)?;
            let compilation: bool = row.get(3)?;
            let mbid: Option<String> = row.get(4)?;
            let year: Option<i32> = row.get(5)?;
            tags_pending |= row.get::<_, bool>(6)?;
            if members.last() != Some(&id) {
                members.push(id);
            }
            if let Some(mbid) = &mbid {
                let examples = ids.entry(mbid.clone()).or_default();
                if examples.last() != Some(&id) {
                    examples.push(id);
                }
            }
            if !compilation
                && !norm.is_empty()
                && norm != self.norm
                && let Some(title) = title.filter(|s| s.len() <= 512)
            {
                if titles.len() < 20 && seen_titles.insert(norm.clone()) {
                    titles_key.insert(norm.clone(), (title.clone(), year));
                    titles.push(title);
                } else if let Some((_, held)) = titles_key.get_mut(&norm) {
                    // Unknown track years do not obscure a known year. Conflicting
                    // years use the earliest known year for this album title.
                    if let Some(year) = year {
                        *held = Some(held.map_or(year, |old| old.min(year)));
                    }
                }
            }
        }
        for (title, year) in titles_key.values() {
            album_years.insert(title.clone(), *year);
        }
        let automatic_lookup = artist_tags::auto_name(&self.norm)
            && self.norm.len() <= 512
            && !members.is_empty()
            && ids.len() <= 1
            && !ids.keys().any(|id| artist_special_id(id))
            && !tags_pending;
        let display_hash = self.display_hash(ids.keys().map(String::as_str));
        let input_hash = digest(
            &serde_json::to_vec(&(&display_hash, &album_years, tags_pending))
                .expect("artist evidence serializes"),
        );
        Ok(ArtistEvidence {
            key: self.key.clone(),
            choice_revision: revision,
            member_tracks: members,
            mbids: ids,
            cache_epoch,
            album_titles: titles,
            album_years,
            tags_pending,
            automatic_lookup,
            input_hash,
            display_hash,
        })
    }
}

fn merged_artist(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached(
            "SELECT remote_id FROM metadata_cache WHERE kind='artist_merge'
         AND subject=?1 AND provider='mb_commons' AND input_hash='v1'",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?)
}

fn artist_tag_agrees(conn: &Connection, original: &str, artist: &str) -> Result<bool> {
    Ok(original == artist || merged_artist(conn, original)?.as_deref() == Some(artist))
}

fn rejected_artist(conn: &Connection, name: &str, mbid: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT 1 FROM metadata_cache WHERE kind='artist_rejected' AND subject=?1
         AND provider='mb_commons' AND input_hash=?2",
        )?
        .exists(params![name, mbid])?)
}

pub(super) fn remember_rejection(tx: &Connection, name: &str, id: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
         VALUES('artist_rejected',?1,'mb_commons',?2,'1',1,'rejected',0,0,?3)",
        params![name, id, i64::MAX],
    )?;
    Ok(())
}

fn apply_artist_pin(
    tx: &Connection,
    page: &Page,
    current: &ArtistChoice,
    id: &str,
) -> Result<bool> {
    let canonical = merged_artist(tx, id)?;
    let cleared = tx.execute(
        "DELETE FROM metadata_cache WHERE kind='artist_rejected' AND subject=?1
         AND provider='mb_commons' AND input_hash IN (?2,?3)",
        params![page.norm, id, canonical],
    )? != 0;
    // What earlier lookups found says nothing about the person chosen now.
    tx.execute(
        "DELETE FROM metadata_cache WHERE subject=?1
         AND kind IN ('artist_lookup','artist_failed','artist_retry','artist_evicted')",
        [&page.key],
    )?;
    if matches!(
        current,
        ArtistChoice::Auto | ArtistChoice::AlbumCover { .. }
    ) {
        let other = page.other_key();
        let automatic: Option<String> = tx.query_row(
            "SELECT coalesce(
              (SELECT a.artist_mbid FROM metadata_cache c JOIN artist_assets a
               ON a.provider=c.provider AND a.remote_id=c.remote_id AND a.revision=c.format
               WHERE c.kind='artist_image' AND c.subject IN (?1,?2)
               ORDER BY (c.subject=?1) DESC,c.fetched_at_ms DESC LIMIT 1),
              (SELECT remote_id FROM metadata_cache WHERE kind='artist_photo_binding' AND subject IN (?1,?2)
               ORDER BY (subject=?1) DESC,fetched_at_ms DESC LIMIT 1),
              (SELECT remote_id FROM metadata_cache WHERE kind='artist_binding' AND subject=?3
               AND provider='mb_commons' ORDER BY fetched_at_ms DESC LIMIT 1))",
            params![page.key, other, page.norm],
            |row| row.get(0),
        )?;
        if let Some(old) = automatic
            && !artist_tag_agrees(tx, &old, id)?
            && canonical.as_deref() != Some(&old)
        {
            remember_rejection(tx, &page.norm, &old)?;
            tx.execute(
                "DELETE FROM metadata_cache WHERE kind='artist_binding' AND subject=?1 AND remote_id=?2",
                params![page.norm, old],
            )?;
            tx.execute(
                "DELETE FROM metadata_cache WHERE kind='artist_photo_binding' AND subject IN (?1,?2) AND remote_id=?3",
                params![page.key, other, old],
            )?;
            tx.execute(
                "DELETE FROM metadata_cache WHERE kind='artist_image' AND subject IN (?1,?2) AND EXISTS (
                    SELECT 1 FROM artist_assets a WHERE a.provider=metadata_cache.provider
                    AND a.remote_id=metadata_cache.remote_id AND a.revision=metadata_cache.format
                    AND a.artist_mbid=?3)",
                params![page.key, other, old],
            )?;
        }
    }
    Ok(cleared)
}

fn encoded_artist_credit(attribution: &mut Attribution, dimensions: (u32, u32)) -> Result<String> {
    let changes = &mut attribution.changes;
    if !changes.iter().any(|change| change == "Re-encoded") {
        changes.push("Re-encoded".into());
    }
    if dimensions.0.max(dimensions.1) > crate::cover::thumbnail::BUCKETS[0]
        && !changes
            .iter()
            .any(|change| change == "Resized for smaller display sizes")
    {
        changes.push("Resized for smaller display sizes".into());
    }
    let credit = serde_json::to_string(attribution)
        .map_err(|_| LibraryError::CoverInput("invalid_image"))?;
    if credit.len() > 32 * 1024 {
        return Err(LibraryError::CoverInput("invalid_image"));
    }
    Ok(credit)
}

fn roots_json(blocked: &[RootId]) -> String {
    serde_json::to_string(blocked).expect("root IDs serialize")
}

fn stale() -> LibraryError {
    LibraryError::MetadataCandidateStale
}

fn write_choice(
    tx: &Connection,
    key: &str,
    revision: i64,
    choice: &ArtistChoice,
    anchor: Option<TrackId>,
) -> Result<()> {
    let (mode, album, custom) = match choice {
        ArtistChoice::Auto => ("auto", None, None),
        ArtistChoice::Custom { hash } => ("custom", None, Some(hash)),
        ArtistChoice::Never => ("never", None, None),
        ArtistChoice::Review => ("review", None, None),
        ArtistChoice::Pin { .. } => ("pin", None, None),
        ArtistChoice::AlbumCover { album } => ("album_cover", Some(album.as_str()), None),
    };
    let (provider, id, mbid, qid, title, version) = match choice {
        ArtistChoice::Pin {
            provider,
            remote_id,
            artist_mbid,
            qid,
            file_title,
            revision,
        } => (
            Some(provider),
            remote_id.as_ref(),
            Some(artist_mbid),
            qid.as_ref(),
            file_title.as_ref(),
            revision.as_ref(),
        ),
        _ => (None, None, None, None, None, None),
    };
    tx.execute(
        "INSERT INTO metadata_choice(kind,subject,mode,revision,album_key,anchor_track,provider,remote_id,artist_mbid,qid,file_title,pinned_version,custom_hash)
         VALUES('artist_image',?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
         ON CONFLICT(kind,subject) DO UPDATE SET mode=excluded.mode,revision=excluded.revision,
            album_key=excluded.album_key,anchor_track=excluded.anchor_track,provider=excluded.provider,
            remote_id=excluded.remote_id,artist_mbid=excluded.artist_mbid,qid=excluded.qid,
            file_title=excluded.file_title,pinned_version=excluded.pinned_version,custom_hash=excluded.custom_hash",
        params![key, mode, revision + 1, album, anchor.map(|id| id.0), provider, id, mbid, qid,
            title, version, custom],
    )?;
    Ok(())
}

fn forget_missing_legacy_pins(tx: &Connection) -> Result<()> {
    tx.execute(
        "UPDATE metadata_choice AS m SET provider='theaudiodb',remote_id=NULL,qid=NULL,
            file_title=NULL,pinned_version=NULL,revision=revision+1
         WHERE m.kind='artist_image' AND m.mode='pin' AND m.provider='mb_commons'
           AND m.remote_id IS NOT NULL AND NOT EXISTS (
               SELECT 1 FROM artist_assets a WHERE a.provider=m.provider
               AND a.remote_id=m.remote_id AND a.revision=m.pinned_version
               AND a.artist_mbid=m.artist_mbid AND a.qid IS m.qid AND a.file_title IS m.file_title)",
        [],
    )?;
    Ok(())
}

fn asset_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(ArtistAsset, String, i64)> {
    let json: String = row.get(7)?;
    let attribution = serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok((
        ArtistAsset {
            provider: row.get(0)?,
            remote_id: row.get(1)?,
            revision: row.get(2)?,
            artist_mbid: row.get(3)?,
            qid: row.get(4)?,
            file_title: row.get(5)?,
            attribution,
        },
        row.get(6)?,
        row.get(8)?,
    ))
}

const ASSET_COLUMNS: &str = "a.provider,a.remote_id,a.revision,a.artist_mbid,a.qid,a.file_title,\
    a.content_hash,a.credit_json,a.checked_at_ms";

impl Library {
    pub fn artist_evidence(&self, view: ArtistView, name: &str) -> Result<ArtistEvidence> {
        let page = Page::new(view, name);
        let roots = roots_json(&self.inner.file_access.blocked_roots());
        self.inner.pool.read(|conn| {
            let tx = conn.unchecked_transaction()?;
            page.exists(&tx)?;
            let (_, rev, _) = page.choice(&tx)?;
            page.evidence(&tx, &roots, rev, self.inner.artist_images.epoch())
        })
    }

    /// Indexed list projection. Only a prepared photo hit needs a private-store
    /// stat; album references come entirely from the catalog snapshot.
    pub fn artist_image_page(
        &self,
        view: ArtistView,
        name: &str,
        failed: &[String],
        now: i64,
        photos: bool,
    ) -> Result<ArtistImagePage> {
        self.artist_image_snapshot(view, name, failed, now, photos, true, true)
    }

    /// The list reference carries the last lookup status. A detail status
    /// read validates that status against current album evidence.
    pub fn artist_image_reference(
        &self,
        view: ArtistView,
        name: &str,
        failed: &[String],
        now: i64,
        photos: bool,
    ) -> Result<ArtistImagePage> {
        self.artist_image_snapshot(view, name, failed, now, photos, false, true)
    }

    pub fn artist_album_cover_reference(
        &self,
        view: ArtistView,
        name: &str,
        failed: &[String],
        now: i64,
    ) -> Result<ArtistImagePage> {
        self.artist_image_snapshot(view, name, failed, now, false, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn artist_image_snapshot(
        &self,
        view: ArtistView,
        name: &str,
        failed: &[String],
        now: i64,
        photos: bool,
        detailed: bool,
        custom: bool,
    ) -> Result<ArtistImagePage> {
        let roots = roots_json(&self.inner.file_access.blocked_roots());
        let failed = serde_json::to_string(failed).expect("cover stamps serialize");
        let read = || {
            self.inner.pool.read(|conn| {
            let page = Page::new(view, name);
            let tx = conn.unchecked_transaction()?;
            page.exists(&tx)?;
            let (choice, choice_revision, anchor) = page.choice(&tx)?;
            let custom_ref = if custom && let ArtistChoice::Custom { hash } = &choice {
                self.inner.custom_artist_images.dimensions(hash).map(|(width, height)| {
                    ArtistImageRef::Custom { hash: hash.clone(), width, height }
                })
            } else { None };
            let custom_missing = custom && matches!(choice, ArtistChoice::Custom { .. })
                && custom_ref.is_none();
            let assets = match &choice {
                ArtistChoice::Auto | ArtistChoice::Custom { .. }
                    if photos && custom_ref.is_none() => {
                    let has_photo = tx.prepare_cached(
                        "SELECT 1 FROM metadata_cache WHERE kind='artist_image' AND subject=?1
                           AND asset_hash IS NOT NULL LIMIT 1"
                    )?.exists([&page.key])?;
                    if has_photo {
                        if let Some((display_hash, tag_mbid)) = page.display_binding(&tx, &roots)? {
                            page.auto_photo_assets(&tx, &display_hash, tag_mbid)?
                        } else { Vec::new() }
                    } else { Vec::new() }
                }
                ArtistChoice::Pin { .. } if custom => {
                    if page.member(&tx, &roots, None, None)?.is_some() {
                        page.pin_photo_asset(&tx, &choice)?.into_iter().collect()
                    } else { Vec::new() }
                }
                _ => Vec::new(),
            };
            let photo = assets.into_iter().find_map(|(asset, content_hash, checked_at_ms)| {
                let (width, height) = self.inner.artist_images.dimensions(&content_hash)?;
                Some(ArtistImageRef::Photo(Box::new(ArtistPhotoRef { asset, content_hash, width,
                    height, checked_at_ms })))
            });
            let photo = custom_ref.or(photo);
            let needs_choice;
            let image = if photo.is_some() {
                needs_choice = false;
                photo
            } else {
                let fixed = if let ArtistChoice::AlbumCover { album } = &choice {
                    let key = if page.member(&tx, &roots, Some(album.as_str()), None)?.is_some() {
                        Some(album.clone())
                    } else if let Some(anchor) = anchor {
                        page.member(&tx, &roots, None, Some(anchor))?.map(|(key, _)| key)
                    } else {
                        None
                    };
                    match key {
                        Some(key) => page.cover(&tx, &roots, Some(key.as_str()), &failed)?,
                        None => None,
                    }
                } else {
                    None
                };
                needs_choice = matches!(choice, ArtistChoice::Review);
                let cover = match fixed {
                    Some(cover) => Some(cover),
                    None => page.cover(&tx, &roots, None, &failed)?,
                };
                cover.map(ArtistImageRef::Cover)
            };
            let lookup_state = if !matches!(
                image, Some(ArtistImageRef::Photo(_) | ArtistImageRef::Custom { .. })
            ) && photos
                && matches!(choice, ArtistChoice::Auto | ArtistChoice::Pin { .. })
            {
                let mut stmt = tx.prepare_cached(
                    "SELECT provider,status,input_hash FROM metadata_cache WHERE kind='artist_lookup' AND subject=?1
                     AND expires_at_ms>?2 AND match_version=?3"
                )?;
                let entries = stmt.query_map(params![page.key, now, lookup::RESULT_VERSION],
                    |row| Ok((
                        row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?
                    )))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let hash = (detailed && !entries.is_empty()).then(|| {
                    page.evidence(&tx, &roots, choice_revision, self.inner.artist_images.epoch())
                        .map(|e| e.input_hash)
                }).transpose()?;
                let active = entries.iter().filter(|(provider, _, input)| {
                    matches!(provider.as_str(), "musicbrainz" | "theaudiodb")
                        && hash.as_ref().is_none_or(|hash| hash == input)
                }).collect::<Vec<_>>();
                if active.iter().any(|(_, status, _)| status == "needs_choice") {
                    Some("needs_choice".into())
                } else if !active.is_empty() {
                    Some("not_found".into())
                } else { None }
            } else { None };
            let cover_root_version = match &image {
                Some(ArtistImageRef::Cover(cover)) => self.inner.file_access.version(cover.root),
                _ => 0,
            };
            Ok(ArtistImagePage { key: page.key, choice, choice_revision, needs_choice,
                custom_missing, lookup_state, image, cover_root_version })
        })
        };
        let result = read()?;
        if custom
            && !matches!(result.image, Some(ArtistImageRef::Photo(_)))
            && self.reconcile_legacy_artist_pin(view, name, &result.choice)?
        {
            read()
        } else {
            Ok(result)
        }
    }

    fn reconcile_legacy_artist_pin(
        &self,
        view: ArtistView,
        name: &str,
        choice: &ArtistChoice,
    ) -> Result<bool> {
        if !matches!(choice, ArtistChoice::Pin { provider, remote_id: Some(_), .. }
            if provider == "mb_commons")
        {
            return Ok(false);
        }
        let page = Page::new(view, name);
        let store = &self.inner.artist_images;
        let _lock = store.lock();
        let asset = self
            .inner
            .pool
            .read(|conn| page.pin_photo_asset(conn, choice))?;
        let missing = match asset {
            Some((_, hash, _)) if store.dimensions(&hash).is_some() => return Ok(false),
            Some((_, hash, _)) => Some(hash),
            None => None,
        };
        self.inner.writer.run(move |conn| {
            let tx = conn.transaction()?;
            if let Some(hash) = missing {
                tx.execute(
                    "DELETE FROM metadata_cache WHERE kind='artist_image' AND asset_hash=?1",
                    [&hash],
                )?;
                tx.execute("DELETE FROM artist_assets WHERE content_hash=?1", [&hash])?;
            }
            forget_missing_legacy_pins(&tx)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Set user intent in the same writer transaction as the page, version, album
    /// membership and anchor checks. A same-mode auto reset may clear earlier hits.
    pub fn set_artist_choice(
        &self,
        view: ArtistView,
        name: &str,
        expected: i64,
        next: ArtistChoice,
        failed: &[String],
    ) -> Result<Option<i64>> {
        if matches!(next, ArtistChoice::Custom { .. }) {
            return Err(LibraryError::CoverInput("invalid_image"));
        }
        let failed = serde_json::to_string(failed).expect("cover stamps serialize");
        let page = Page::new(view, name);
        let access = self.inner.file_access.clone();
        let result = self.inner.writer.run(move |conn| {
            let tx = conn.transaction()?;
            page.exists(&tx)?;
            let (current, revision, _) = page.choice(&tx)?;
            if revision != expected {
                return Err(stale());
            }
            let anchor = if let ArtistChoice::AlbumCover { album } = &next {
                if reads::album_summary(&tx, album)?.is_none() {
                    return Err(LibraryError::not_found(
                        NotFound::Album,
                        "album no longer exists",
                    ));
                }
                let roots = roots_json(&access.blocked_roots());
                let anchor = page
                    .member(&tx, &roots, Some(album.as_str()), None)?
                    .ok_or_else(stale)?
                    .1;
                let cover = page
                    .cover(&tx, &roots, Some(album.as_str()), &failed)?
                    .ok_or_else(stale)?;
                let lease = |id: TrackId| -> Result<_> {
                    let location = reads::cover_location(&tx, id)?.ok_or_else(stale)?;
                    access.acquire(location.root).ok_or_else(stale)
                };
                Some((anchor, lease(anchor)?, lease(cover.track)?))
            } else {
                None
            };
            let cleared = if matches!(next, ArtistChoice::Auto | ArtistChoice::Review) {
                let other = page.other_key();
                if matches!(current, ArtistChoice::Auto) || matches!(next, ArtistChoice::Review) {
                    let rejected = match &current {
                        ArtistChoice::Pin { artist_mbid, .. } => Some(artist_mbid.clone()),
                        ArtistChoice::Auto => tx.prepare_cached(
                            "SELECT coalesce(
                             (SELECT a.artist_mbid FROM metadata_cache c JOIN artist_assets a
                              ON a.provider=c.provider AND a.remote_id=c.remote_id AND a.revision=c.format
                              WHERE c.kind='artist_image' AND c.subject IN (?1,?2)
                              ORDER BY (c.subject=?1) DESC,c.fetched_at_ms DESC LIMIT 1),
                             (SELECT remote_id FROM metadata_cache WHERE kind='artist_photo_binding'
                              AND subject IN (?1,?2) ORDER BY (subject=?1) DESC,fetched_at_ms DESC LIMIT 1))"
                        )?.query_row(
                            params![page.key,other], |row| row.get::<_, Option<String>>(0)
                        )?,
                        _ => None,
                    };
                    if let Some(id) = rejected {
                        remember_rejection(&tx, &page.norm, &id)?;
                        tx.execute("DELETE FROM metadata_cache WHERE kind='artist_binding' AND \
                            remote_id=?1", [id])?;
                    }
                }
                let bindings = tx.execute("DELETE FROM metadata_cache WHERE \
                    kind='artist_binding' AND subject=?1", [&page.norm])?;
                let rows = tx.execute(
                    "DELETE FROM metadata_cache WHERE kind IN ('artist_image','artist_lookup','artist_photo_binding','artist_failed','artist_retry','artist_evicted','artist_slot_missing') AND subject IN (?1,?2)",
                    params![page.key, other],
                )?;
                rows != 0 || bindings != 0
            } else if let ArtistChoice::Pin { artist_mbid, .. } = &next {
                apply_artist_pin(&tx, &page, &current, artist_mbid)?
            } else {
                false
            };
            if current == next && !cleared {
                return Ok(None);
            }
            write_choice(
                &tx,
                &page.key,
                revision,
                &next,
                anchor.as_ref().map(|(id, ..)| *id),
            )?;
            tx.commit()?;
            Ok(Some((revision + 1, matches!(current, ArtistChoice::Custom { .. }))))
        })?;
        if let Some((_, custom)) = result {
            if custom {
                let _ = self.prune_custom_artist_images();
            }
            let _ = self.prune_artist_images(i64::MIN);
        }
        Ok(result.map(|(revision, _)| revision))
    }

    /// Publish an already vetted, attributed photo atomically. The caller supplies
    /// license facts and bytes. Automatic publications must still match the
    /// exact local evidence. Manual publication pins the verified version.
    #[allow(clippy::too_many_arguments)]
    pub fn store_artist_photo(
        &self,
        view: ArtistView,
        name: &str,
        evidence: &ArtistEvidence,
        pin: bool,
        asset: ArtistAsset,
        bytes: &[u8],
        now: i64,
    ) -> Result<bool> {
        let mode = if pin {
            ArtistPhotoMode::Pin
        } else {
            ArtistPhotoMode::Auto
        };
        self.publish_artist_photo(view, name, evidence, mode, asset, bytes, now, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn publish_artist_photo(
        &self,
        view: ArtistView,
        name: &str,
        evidence: &ArtistEvidence,
        mode: ArtistPhotoMode,
        mut asset: ArtistAsset,
        bytes: &[u8],
        now: i64,
        permit: Option<ArtistPublication>,
    ) -> Result<bool> {
        let pin = matches!(mode, ArtistPhotoMode::Pin | ArtistPhotoMode::RefreshPin);
        if asset.attribution.source_url.is_empty()
            || asset.attribution.license.is_empty()
            || (asset.provider != "theaudiodb" && asset.attribution.author.is_empty())
            || artist_tags::mbid(&asset.artist_mbid).as_ref() != Some(&asset.artist_mbid)
            || (asset.provider != "theaudiodb" && asset.qid.is_empty())
            || asset.qid.len() > 1024
            || [
                &asset.provider,
                &asset.remote_id,
                &asset.revision,
                &asset.file_title,
            ]
            .iter()
            .any(|s| s.is_empty() || s.len() > 1024)
        {
            return Err(LibraryError::CoverInput("invalid_image"));
        }
        let (dimensions, images) = crate::cover::thumbnail::prepare_artist_photo(bytes)?;
        if permit.is_some() && mode != ArtistPhotoMode::Pin {
            let min = dimensions.0.min(dimensions.1);
            let max = dimensions.0.max(dimensions.1);
            if min < 200 || max > min.saturating_mul(2) {
                return Err(LibraryError::CoverInput("artist_picture_unsuitable"));
            }
        }
        let credit = encoded_artist_credit(&mut asset.attribution, dimensions)?;
        let hash = digest(bytes);
        let page = Page::new(view, name);
        let store = &self.inner.artist_images;
        let _lock = store.lock();
        if store.epoch() != evidence.cache_epoch {
            return Ok(false);
        }
        if !store.write(
            &hash,
            dimensions,
            &images,
            (!pin).then_some(mode == ArtistPhotoMode::Background),
        )? {
            return Err(LibraryError::CoverInput("storage_full"));
        }
        let evidence = evidence.clone();
        let access = self.inner.file_access.clone();
        let stored_hash = hash.clone();
        let saved = self.inner.writer.run(move |conn| {
            let _guard = match permit.as_ref().map(ArtistPublication::lock).transpose() {
                Ok(guard) => guard,
                Err(_) => return Ok(false),
            };
            let tx = conn.transaction()?;
            page.exists(&tx)?;
            let (choice, revision, _) = page.choice(&tx)?;
            let roots = roots_json(&access.blocked_roots());
            let current = page.evidence(&tx, &roots, revision, evidence.cache_epoch)?;
            let tag_agrees = match current.mbids.keys().next() {
                Some(id) => artist_tag_agrees(&tx, id, &asset.artist_mbid)?,
                None => true,
            };
            if evidence.key != page.key || evidence.choice_revision != revision
                || evidence.input_hash != current.input_hash || current.member_tracks.is_empty()
                || matches!(choice, ArtistChoice::Never)
                || (!pin && (choice != ArtistChoice::Auto || !current.automatic_lookup
                    || !tag_agrees || rejected_artist(&tx, &page.norm, &asset.artist_mbid)?
                    || (current.mbids.is_empty() && current.album_titles.is_empty())))
            {
                return Ok(false);
            }
            let published = tx.execute(
                "INSERT INTO artist_assets(provider,remote_id,revision,artist_mbid,qid,file_title,content_hash,credit_json,checked_at_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 ON CONFLICT(provider,remote_id,revision) DO UPDATE SET checked_at_ms=excluded.checked_at_ms
                 WHERE artist_assets.content_hash=excluded.content_hash AND artist_assets.credit_json=excluded.credit_json
                   AND artist_assets.artist_mbid=excluded.artist_mbid AND artist_assets.qid=excluded.qid
                   AND artist_assets.file_title=excluded.file_title",
                params![asset.provider,asset.remote_id,asset.revision,asset.artist_mbid,
                    asset.qid,asset.file_title,stored_hash,credit,now],
            )?;
            if published == 0 {
                return Err(stale());
            }
            tx.execute("DELETE FROM metadata_cache WHERE subject=?1 AND kind IN ('artist_retry',\
                'artist_failed')", [&page.key])?;
            if pin {
                if mode == ArtistPhotoMode::Pin {
                    apply_artist_pin(&tx, &page, &choice, &asset.artist_mbid)?;
                }
                let next = ArtistChoice::Pin {
                    provider: asset.provider, remote_id: Some(asset.remote_id),
                    artist_mbid: asset.artist_mbid,
                    qid: Some(asset.qid), file_title: Some(asset.file_title),
                    revision: Some(asset.revision),
                };
                if choice != next {
                    write_choice(&tx, &page.key, revision, &next, None)?;
                }
            } else {
                tx.execute("DELETE FROM metadata_cache WHERE kind IN ('artist_image',\
                    'artist_lookup','artist_failed','artist_evicted') AND subject=?1 AND \
                    provider=?2", params![page.key, asset.provider])?;
                tx.execute(
                    "INSERT INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,format,asset_hash,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     VALUES('artist_image',?1,?2,?3,'1',3,'ready',?4,?5,?6,?7,?7,?8)
                     ON CONFLICT(kind,subject,provider,input_hash) DO UPDATE SET status=excluded.status,
                        remote_id=excluded.remote_id,format=excluded.format,asset_hash=excluded.asset_hash,
                        fetched_at_ms=excluded.fetched_at_ms,last_used_at_ms=excluded.last_used_at_ms,expires_at_ms=excluded.expires_at_ms",
                    params![page.key,asset.provider,evidence.display_hash,asset.remote_id,
                        asset.revision,stored_hash,now,now.saturating_add(PHOTO_TTL_MS)],
                )?;
            }
            tx.commit()?;
            Ok(true)
        });
        if mode == ArtistPhotoMode::Pin {
            let _ = self.prune_custom_artist_images();
        }
        let trim = mode == ArtistPhotoMode::Auto && matches!(&saved, Ok(true));
        if let Err(error) =
            self.sweep_artist_images(now, false, trim, trim.then_some(hash.as_str()))
        {
            tracing::debug!(%error, "artist image cache sweep failed after publication");
        }
        Ok(saved? && store.dimensions(&hash).is_some())
    }

    pub fn artist_cover_thumbnail(&self, track: TrackId, edge: u32) -> Result<Option<CoverArt>> {
        Ok(self
            .cover_thumbnail(track, edge)?
            .filter(crate::cover::thumbnail::decodable_cover))
    }

    pub fn read_artist_photo(
        &self,
        photo: &ArtistPhotoRef,
        max_edge: u32,
    ) -> Result<Option<CoverArt>> {
        let store = &self.inner.artist_images;
        let _lock = store.lock();
        let image = store.read(&photo.content_hash, max_edge);
        if image.is_none() {
            store.invalidate(&photo.content_hash)?;
            let hash = photo.content_hash.clone();
            self.inner.writer.run(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "DELETE FROM metadata_cache WHERE kind='artist_image' AND asset_hash=?1",
                    [&hash],
                )?;
                tx.execute("DELETE FROM artist_assets WHERE content_hash=?1", [&hash])?;
                forget_missing_legacy_pins(&tx)?;
                tx.commit()?;
                Ok(())
            })?;
            self.sweep_artist_images(i64::MIN, false, false, None)?;
        }
        Ok(image)
    }

    pub fn set_artist_image_cache_limit(&self, bytes: u64) {
        self.inner.artist_images.set_limit(bytes);
        let _lock = self.inner.artist_images.lock();
        let _ = self.sweep_artist_images(crate::db::writer::now_ms(), false, true, None);
    }

    pub fn artist_image_storage_full(&self) -> bool {
        self.inner.artist_images.storage_full()
    }

    pub(crate) fn prune_artist_images(&self, now: i64) -> Result<bool> {
        let _lock = self.inner.artist_images.lock();
        self.sweep_artist_images(now, false, false, None)
    }

    pub(super) fn clear_artist_images(&self) -> Result<bool> {
        let _lock = self.inner.artist_images.lock();
        self.inner.artist_images.clear_epoch();
        self.sweep_artist_images(i64::MAX, true, false, None)
    }

    fn sweep_artist_images(
        &self,
        now: i64,
        clear: bool,
        trim: bool,
        keep: Option<&str>,
    ) -> Result<bool> {
        let (changed, refs, pinned) = self.inner.writer.run(move |c| {
            let tx = c.transaction()?;
            if !clear {
                tx.execute(
                    "INSERT OR REPLACE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,remote_id,fetched_at_ms,last_used_at_ms,expires_at_ms)
                     SELECT 'artist_photo_binding',c.subject,'musicbrainz',c.input_hash,'1',1,'ready',a.artist_mbid,c.fetched_at_ms,c.last_used_at_ms,?1
                     FROM metadata_cache c JOIN artist_assets a
                     ON a.provider=c.provider AND a.remote_id=c.remote_id AND a.revision=c.format
                     WHERE c.kind='artist_image' AND c.provider='mb_commons'",
                    [i64::MAX],
                )?;
            }
            tx.execute("DELETE FROM metadata_cache WHERE provider='mb_commons' AND kind IN \
                ('artist_image','artist_lookup')", [])?;
            let dropped = tx.execute(
                "DELETE FROM metadata_cache WHERE kind IN ('artist_image','artist_lookup','artist_identity','artist_binding','artist_photo_binding','artist_failed','artist_retry','artist_evicted','artist_slot_missing')
                   AND (?1 OR (kind NOT IN ('artist_image','artist_failed','artist_retry') AND \
                   expires_at_ms<=?2) OR (kind='artist_failed' AND fetched_at_ms<=?3) OR \
                   (kind='artist_retry' AND fetched_at_ms<=?2-86400000))",
                params![clear, now, now.saturating_sub(90 * 86_400_000)],
            )?;
            let removed = tx.execute(
                "DELETE FROM artist_assets AS a WHERE (?1 AND a.provider<>'mb_commons') OR NOT (
                   EXISTS(SELECT 1 FROM metadata_choice m WHERE m.kind='artist_image'
                          AND m.mode='pin' AND m.provider=a.provider AND m.remote_id=a.remote_id AND m.pinned_version=a.revision)
                   OR EXISTS(SELECT 1 FROM metadata_cache c WHERE c.kind='artist_image'
                          AND c.provider=a.provider AND c.remote_id=a.remote_id AND c.format=a.revision AND c.asset_hash=a.content_hash)
                 )",
                [clear],
            )?;
            forget_missing_legacy_pins(&tx)?;
            let refs = tx.prepare("SELECT DISTINCT content_hash FROM artist_assets")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?;
            let pinned = tx.prepare(
                "SELECT DISTINCT a.content_hash FROM metadata_choice m JOIN artist_assets a
                 ON a.provider=m.provider AND a.remote_id=m.remote_id AND a.revision=m.pinned_version
                 WHERE m.kind='artist_image' AND m.mode='pin'"
            )?.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
            tx.commit()?;
            Ok((dropped != 0 || removed != 0, refs, pinned))
        })?;
        let (files, missing, evicted) =
            self.inner.artist_images.sweep(&refs, &pinned, trim, keep)?;
        let repaired = !missing.is_empty() || !evicted.is_empty();
        if repaired {
            self.inner.writer.run(move |c| {
                let tx = c.transaction()?;
                for hash in &evicted {
                    tx.execute(
                        "INSERT OR REPLACE INTO metadata_cache(kind,subject,provider,input_hash,provider_version,match_version,status,fetched_at_ms,last_used_at_ms,expires_at_ms)
                         SELECT 'artist_evicted',subject,provider,'v1','1',1,'evicted',?2,?2,?3 FROM metadata_cache
                         WHERE kind='artist_image' AND asset_hash=?1",
                        params![hash, now, now.saturating_add(PHOTO_TTL_MS)],
                    )?;
                }
                for hash in missing.into_iter().chain(evicted) {
                    tx.execute(
                        "DELETE FROM metadata_cache WHERE kind='artist_image' AND asset_hash=?1",
                        [&hash],
                    )?;
                    tx.execute("DELETE FROM artist_assets WHERE content_hash=?1", [&hash])?;
                }
                forget_missing_legacy_pins(&tx)?;
                tx.commit()?;
                Ok(())
            })?;
        }
        Ok(changed || files || repaired)
    }

    /// Mark known MusicBrainz-tagged legacy rows once. The existing scoped
    /// incremental scan re-reads only their tags for unchanged files.
    pub(crate) fn queue_legacy_artist_evidence(&self) -> Result<()> {
        self.inner.writer.run(|c| {
            let tx = c.transaction()?;
            let new = tx.execute("INSERT OR IGNORE INTO meta(key,value) \
                VALUES('artist_mbid_backfill_v1',1)", [])?;
            if new != 0 {
                tx.execute(
                    "UPDATE tracks SET tags_pending=1 WHERE id IN (SELECT track_id FROM track_tags
                     WHERE key IN ('MUSICBRAINZ_ARTISTID','MUSICBRAINZ_ALBUMARTISTID','MUSICBRAINZ ARTIST ID','MUSICBRAINZ ALBUM ARTIST ID'))",
                    [],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Queue selected roots for a tags-only refresh when an older scanner did
    /// not retain enough raw values to identify affected files individually.
    pub fn queue_artist_evidence_refresh(&self, root: RootId) -> Result<usize> {
        self.inner.writer.run(move |c| {
            Ok(c.execute(
                "UPDATE tracks SET tags_pending=1 WHERE root_id=?1 AND available=1 AND \
                tags_pending=0",
                [root.0],
            )?)
        })
    }
}
