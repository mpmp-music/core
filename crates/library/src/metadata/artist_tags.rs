use rusqlite::{Transaction, params};

use crate::person::person_key;
use crate::tags::read::TrackMeta;
use crate::{Result, TrackId, normalize};

pub(crate) const TRACK: &str = "track";
pub(crate) const ALBUM: &str = "album";
pub(crate) const ARTIST_ID: &str = "MUSICBRAINZ_ARTISTID";
pub(crate) const ALBUM_ARTIST_ID: &str = "MUSICBRAINZ_ALBUMARTISTID";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ArtistMbid {
    pub role: &'static str,
    pub ordinal: usize,
    pub artist_key: String,
    pub mbid: String,
}

pub(crate) fn mbid(value: &str) -> Option<String> {
    let value = value.trim();
    if value.len() != 36
        || !value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
        || value == "00000000-0000-0000-0000-000000000000"
    {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

/// Whether a normalized name stands for no artist at all.
pub(crate) fn placeholder(name: &str) -> bool {
    matches!(
        name,
        "" | "various artists"
            | "群星"
            | "v.a."
            | "v.a"
            | "va"
            | "合辑"
            | "合集"
            | "合輯"
            | "原声带"
            | "原聲帶"
            | "原声帶"
            | "various"
            | "unknown"
            | "unknown artist"
            | "[unknown]"
            | "<unknown>"
            | "[unknown artist]"
            | "<unknown artist>"
            | "未知艺术家"
            | "未知歌手"
            | "不明なアーティスト"
    )
}

pub(crate) fn auto_name(name: &str) -> bool {
    !placeholder(name)
        && !name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .windows(3)
            .any(|words| matches!(words[1], "feat" | "ft" | "featuring"))
}

/// Count the original values including duplicates and empty positions. A single
/// invalid value invalidates the pairing, since removing it could shift the IDs.
pub(crate) fn pair(role: &'static str, names: &[String], ids: &[&str]) -> Vec<ArtistMbid> {
    if names.len() != ids.len() {
        return Vec::new();
    }
    names
        .iter()
        .zip(ids)
        .enumerate()
        .map(|(ordinal, (name, id))| {
            let name = normalize(name);
            if name.is_empty() || (names.len() > 1 && !auto_name(&name)) {
                return None;
            }
            Some(ArtistMbid {
                role,
                ordinal,
                artist_key: person_key(&name),
                mbid: mbid(id)?,
            })
        })
        .collect::<Option<_>>()
        .unwrap_or_default()
}

pub(crate) fn replace(tx: &Transaction<'_>, id: TrackId, meta: &TrackMeta) -> Result<()> {
    tx.prepare_cached("DELETE FROM track_artist_mbids WHERE track_id=?1")?
        .execute([id.0])?;
    if let Some(artists) = &meta.artists {
        let mut insert = tx.prepare_cached(
            "INSERT INTO track_artist_mbids (track_id,role,ordinal,artist_key,mbid) VALUES (?1,?2,?3,?4,?5)"
        )?;
        for entry in &meta.artist_mbids {
            if entry.role == TRACK && !artists.artists.iter().any(|a| a.key == entry.artist_key) {
                continue;
            }
            insert.execute(params![
                id.0,
                entry.role,
                entry.ordinal as i64,
                entry.artist_key,
                entry.mbid
            ])?;
        }
    }
    Ok(())
}
