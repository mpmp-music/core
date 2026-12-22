use super::*;
use serde::de::{Deserializer, SeqAccess, Visitor};

// Only the safety: reader constructs this wrapper. Keep the exception
// scoped to this synchronous decode, including nested playlist items.
// Neither a JSON field nor a library ID can enable it.
thread_local! {
    static LOCAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub struct SafetyData(pub Data);
impl<'de> Deserialize<'de> for SafetyData {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                LOCAL.set(false);
            }
        }
        let _reset = Reset;
        LOCAL.set(true);
        Data::deserialize(decoder).map(Self)
    }
}

/// Stop deserializing at the limit. A byte cap alone would permit millions of
/// small JSON entries with a much larger in-memory representation.
pub(super) fn bounded<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(
    decoder: D,
) -> std::result::Result<Vec<T>, D::Error> {
    struct List<T, const MAX: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for List<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "at most {MAX} entries")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Vec<T>, A::Error> {
            let mut list = Vec::new();
            while let Some(value) = seq.next_element()? {
                if list.len() == MAX {
                    return Err(serde::de::Error::invalid_length(MAX + 1, &self));
                }
                list.push(value);
            }
            Ok(list)
        }
    }
    if LOCAL.get() {
        Vec::<T>::deserialize(decoder)
    } else {
        decoder.deserialize_seq(List::<T, N>(std::marker::PhantomData))
    }
}

fn text(s: &str) -> bool {
    s.len() <= 16384 && !s.contains('\0')
}
fn time(n: i64) -> bool {
    (0..=253402300799999).contains(&n)
}
fn unique<T: Eq + std::hash::Hash>(iter: impl Iterator<Item = T>) -> bool {
    let mut keys = HashSet::new();
    iter.into_iter().all(|key| keys.insert(key))
}

impl Data {
    /// Local exports retain the newest plays and stable prefixes of other
    /// sections. clean_stored subsequently removes orphaned references.
    pub(super) fn limit_sections(&mut self) {
        fn trim<T>(rows: &mut Vec<T>, max: usize, count: &mut u32) {
            *count += rows.len().saturating_sub(max) as u32;
            rows.truncate(max);
        }
        let count = &mut self.limited_rows;
        let old = self.history.len().saturating_sub(500000);
        self.history.drain(..old);
        *count += old as u32;
        trim(&mut self.roots, 10000, count);
        trim(&mut self.encodings, 10000, count);
        trim(&mut self.playlists, 10000, count);
        let mut items = 500000;
        for p in &mut self.playlists {
            trim(&mut p.items, items, count);
            items -= p.items.len();
        }
        trim(&mut self.tracks, 100000, count);
        trim(&mut self.choices, 200000, count);
        trim(&mut self.rejected, 100000, count);
        trim(&mut self.albums, 100000, count);
    }

    pub(super) fn clean_stored(&mut self) {
        fn keep<T>(rows: &mut Vec<T>, invalid: &mut u32, valid: impl Fn(&T) -> bool) {
            let n = rows.len();
            rows.retain(valid);
            *invalid += (n - rows.len()) as u32;
        }
        keep(&mut self.tracks, &mut self.invalid_rows, |r| {
            track(r).is_ok()
        });
        let ids: HashSet<_> = self.tracks.iter().map(|t| t.id).collect();
        keep(&mut self.manual_loudness, &mut self.invalid_rows, |id| {
            ids.contains(id)
        });
        keep(&mut self.users, &mut self.invalid_rows, |r| {
            user(r).is_ok() && ids.contains(&r.0)
        });
        keep(&mut self.stats, &mut self.invalid_rows, |r| {
            stats(r).is_ok() && ids.contains(&r.0)
        });
        keep(&mut self.albums, &mut self.invalid_rows, |r| {
            album(r).is_ok()
        });
        keep(&mut self.offsets, &mut self.invalid_rows, |r| {
            offset(r).is_ok() && ids.contains(&r.0)
        });
        keep(&mut self.playlists, &mut self.invalid_rows, |r| {
            playlist(r).is_ok()
        });
        keep(&mut self.history, &mut self.invalid_rows, |r| {
            play(r).is_ok() && ids.contains(&r.track)
        });
        keep(&mut self.loudness, &mut self.invalid_rows, |r| {
            measurement(r).is_ok() && ids.contains(&r.track)
        });
        keep(&mut self.choices, &mut self.invalid_rows, |r| {
            choice(r).is_ok()
                && if r.kind == "lyrics" {
                    r.subject.parse::<i64>().is_ok_and(|id| ids.contains(&id))
                } else {
                    r.anchor.is_none_or(|id| ids.contains(&id))
                }
        });
        keep(&mut self.encodings, &mut self.invalid_rows, |r| {
            encoding(r).is_ok()
        });
        keep(&mut self.rejected, &mut self.invalid_rows, |r| {
            rejection(r).is_ok()
        });
        for p in &mut self.playlists {
            keep(&mut p.items, &mut self.invalid_rows, |id| ids.contains(id));
        }
        let refs: HashSet<_> = self
            .choices
            .iter()
            .filter_map(|ch| ch.custom.as_ref())
            .collect();
        self.pictures.retain(|p| refs.contains(&p.id));
    }

    pub fn validate(&mut self, queue: &[i64], safety: Option<&std::path::Path>) -> Result<()> {
        check(
            safety.is_some()
                || (self.tracks.len() <= 100000
                    && self.history.len() <= 500000
                    && self.playlists.len() <= 10000
                    && self.playlists.iter().map(|p| p.items.len()).sum::<usize>() <= 500000
                    && self.choices.len() <= 200000
                    && self.pictures.len() <= 4096
                    && self.albums.len() <= 100000),
        )?;
        let ids: HashSet<_> = self.tracks.iter().map(|t| t.id).collect();
        check(ids.len() == self.tracks.len() && self.references(queue).is_subset(&ids))?;
        check(
            unique(self.manual_loudness.iter())
                && unique(self.users.iter().map(|u| u.0))
                && unique(self.stats.iter().map(|u| u.0))
                && unique(self.offsets.iter().map(|u| u.0))
                && unique(self.albums.iter().map(|u| &u.0))
                && unique(self.loudness.iter().map(|l| l.track))
                && unique(self.playlists.iter().map(|p| p.id))
                && unique(self.choices.iter().map(|ch| (&ch.kind, &ch.subject))),
        )?;
        check(
            self.library_id.len() <= 64
                && self.roots.iter().all(|id| *id > 0)
                && unique(self.roots.iter())
                && unique(self.encodings.iter().map(|e| e.0))
                && unique(self.rejected.iter()),
        )?;
        for row in &self.tracks {
            track(row)?;
        }
        for row in &self.users {
            user(row)?;
        }
        for row in &self.stats {
            stats(row)?;
        }
        for row in &self.albums {
            album(row)?;
        }
        for row in &self.offsets {
            offset(row)?;
        }
        for row in &self.playlists {
            playlist(row)?;
        }
        for row in &self.history {
            play(row)?;
        }
        for row in &self.loudness {
            measurement(row)?;
        }
        for row in &self.choices {
            choice(row)?;
        }
        for row in &self.encodings {
            encoding(row)?;
        }
        for row in &self.rejected {
            rejection(row)?;
        }
        let mut refs: HashSet<_> = self
            .choices
            .iter()
            .filter_map(|ch| ch.custom.as_ref())
            .collect();
        check(refs.len() == self.pictures.len())?;
        let mut bytes = 0;
        for pic in &mut self.pictures {
            if let Some(dir) = safety {
                pic.bind_local(dir);
            }
            check(refs.remove(&pic.id))?;
            bytes += pic.validate()?;
            check(safety.is_some() || bytes <= 64 << 20)?
        }
        Ok(())
    }
}

fn track(t: &Song) -> Result<()> {
    check(
        t.root_id >= 0
            && t.sheet.as_ref().is_none_or(|v| text(v))
            && t.cue_start.is_none_or(|v| v >= 0)
            && t.cue_end.is_none_or(|v| v >= 0),
    )?;
    check(
        t.id > 0
            && [
                &t.relative_path,
                &t.folder,
                &t.title,
                &t.artist,
                &t.album,
                &t.album_artist,
                &t.album_key,
            ]
            .into_iter()
            .all(|s| text(s))
            && t.size <= i64::MAX as u64
            && t.duration_ms.is_none_or(|n| n <= 9_007_199_254_740_991)
            && t.sample_rate.is_none_or(|n| n <= 10000000)
            && t.channels.is_none_or(|n| n <= 1024)
            && t.codec.as_ref().is_none_or(|s| s.len() <= 256),
    )?;
    Ok(())
}

fn user((_, rating, _): &(i64, Option<u8>, bool)) -> Result<()> {
    check(rating.is_none_or(|n| (1..=5).contains(&n)))?;
    Ok(())
}

fn stats((_, _, _, first, last): &TrackStats) -> Result<()> {
    check(first.is_none_or(time) && last.is_none_or(time) && first <= last)?;
    Ok(())
}

fn album((album, mode): &(String, String)) -> Result<()> {
    check(text(album) && matches!(mode.as_str(), "on" | "off" | "auto"))?;
    Ok(())
}

fn offset((_, delay): &(i64, i32)) -> Result<()> {
    check((-10000..=10000).contains(delay))?;
    Ok(())
}

fn playlist(p: &Playlist) -> Result<()> {
    check(
        p.id > 0
            && time(p.created)
            && time(p.updated)
            && text(&p.name)
            && !p.name.trim().is_empty(),
    )?;
    if let Some(q) = &p.query {
        check(q.len() <= 1 << 20 && p.items.is_empty())?;
        crate::playlist::decode_query(q)
            .map_err(|_| invalid())?
            .validate()
            .map_err(|_| invalid())?;
    } else {
        check(p.limit.is_none())?
    };
    Ok(())
}

fn play(p: &Play) -> Result<()> {
    check(
        time(p.started)
            && time(p.played)
            && text(&p.origin)
            && p.context.as_ref().is_none_or(|s| s.len() <= 1 << 20)
            && matches!(
                p.reason.as_str(),
                "completed" | "skipped" | "stopped" | "failed" | "unknown"
            ),
    )?;
    Ok(())
}

fn measurement(l: &Measurement) -> Result<()> {
    check(
        time(l.measured)
            && (0.0..=1e6).contains(&l.peak)
            && l.lufs.is_none_or(|n| (-200.0..=100.0).contains(&n)),
    )?;
    if let Some(bytes) = l.statistics()? {
        check(mpmp_engine::Loudness::from_statistics(&bytes, l.peak).is_some())?;
    }
    Ok(())
}

fn choice(ch: &Choice) -> Result<()> {
    check(
        ch.local_subject
            .as_ref()
            .is_none_or(|v| text(v) && !v.is_empty()),
    )?;
    check(
        text(&ch.subject)
            && !ch.subject.is_empty()
            && [
                &ch.provider,
                &ch.remote_id,
                &ch.mbid,
                &ch.qid,
                &ch.title,
                &ch.pin,
                &ch.album,
            ]
            .into_iter()
            .flatten()
            .all(|s| text(s)),
    )?;
    let lyrics = ch.kind == "lyrics";
    if lyrics {
        check(
            ch.subject
                .parse::<i64>()
                .is_ok_and(|n| n.to_string() == ch.subject),
        )?
    } else {
        check(matches!(
            ch.kind.as_str(),
            "person" | "group" | "unresolved"
        ))?
    }
    check(
        (ch.mode == "custom") == ch.custom.is_some()
            && (ch.mode == "album_cover") == ch.album.is_some(),
    )?;
    check(ch.anchor.is_none() || ch.mode == "album_cover")?;
    if ch.mode != "pin" {
        check(
            ch.provider.is_none()
                && ch.remote_id.is_none()
                && ch.mbid.is_none()
                && ch.qid.is_none()
                && ch.title.is_none()
                && ch.pin.is_none(),
        )?;
    }
    match ch.mode.as_str() {
        "never" => (),
        "review" | "album_cover" if !lyrics => (),
        "custom" if !lyrics => {}
        "pin" if lyrics => check(
            ch.provider.as_deref() == Some("lrclib")
                && ch
                    .remote_id
                    .as_ref()
                    .is_some_and(|v| v.parse::<u64>().is_ok()),
        )?,
        "pin" => check(
            matches!(ch.provider.as_deref(), Some("theaudiodb" | "mb_commons"))
                && ch
                    .mbid
                    .as_deref()
                    .and_then(super::super::artist_tags::mbid)
                    .is_some(),
        )?,
        _ => return Err(invalid()),
    };
    Ok(())
}

fn encoding((id, label): &(i64, String)) -> Result<()> {
    check(
        *id > 0 && label.len() <= 128 && crate::tags::encoding::encoding_for_label(label).is_some(),
    )?;
    Ok(())
}

fn rejection((name, id): &(String, String)) -> Result<()> {
    check(text(name) && !name.is_empty() && super::super::artist_tags::mbid(id).is_some())?;
    Ok(())
}

#[test]
fn local_overflow_retains_order_and_counts_rows_across_sections() {
    let mut data: Data = serde_json::from_value(serde_json::json!({
        "tracks":[], "users":[], "history":[], "stats":[], "choices":[],
        "offsets":[], "albums":[], "loudness":[], "pictures":[],
        "playlists":[{"id":1,"name":"list","created":0,"updated":0,"items":[]},
                     {"id":2,"name":"list2","created":0,"updated":0,"items":[2,3]}]
    }))
    .unwrap();
    data.roots = (1..=10002).collect();
    data.playlists[0].items = vec![1; 499999];
    data.limit_sections();
    assert_eq!(data.roots.last(), Some(&10000));
    assert_eq!(data.playlists[1].items, [2]);
    assert_eq!(data.limited_rows, 3);
}
