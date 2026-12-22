//! Limit the bytes serde can consume while reading each small top-level
//! section. The gate sits *above* BufReader, so even bytes already buffered
//! count against the budget. No unbounded RawValue or second parsed copy.
use super::{Document, Read, io};
use serde::de::{Deserializer, Error, IgnoredAny, MapAccess, Visitor};
use std::cell::Cell;

struct Gate<'a, R> {
    input: R,
    left: &'a Cell<usize>,
}
impl<R: Read> Read for Gate<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.left.get();
        if left == 0 {
            return Ok(0);
        }
        let max = left.min(buf.len());
        let n = self.input.read(&mut buf[..max])?;
        self.left.set(left - n);
        Ok(n)
    }
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    Format,
    Version,
    CreatedAt,
    App,
    Core,
    Playback,
    Host,
    #[serde(other)]
    Other,
}

fn next_field<'de, A: MapAccess<'de>>(
    map: &mut A,
    left: &Cell<usize>,
) -> Result<Option<Field>, A::Error> {
    left.set(65536);
    let key = map.next_key()?;
    left.set(usize::MAX);
    Ok(key)
}

// If the body is incompatible, probe only the header. Keep the same
// allocation bounds on this error path, even if the body precedes it.
pub(super) fn newer(input: impl Read) -> bool {
    struct Header<'a>(&'a Cell<usize>);
    impl<'de> Visitor<'de> for Header<'_> {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("backup header")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut correct = false;
            let mut newer = false;
            while let Some(key) = next_field(&mut map, self.0)? {
                match key {
                    Field::Format => {
                        self.0.set(1024);
                        correct = map.next_value::<String>()? == super::FORMAT;
                    }
                    Field::Version => {
                        self.0.set(128);
                        newer = map.next_value::<u64>()? > 1;
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(correct && newer)
        }
    }
    let left = Cell::new(usize::MAX);
    serde_json::Deserializer::from_reader(Gate { input, left: &left })
        .deserialize_map(Header(&left))
        .unwrap_or(false)
}

struct Sections<'a>(&'a Cell<usize>, bool);
impl<'de> Visitor<'de> for Sections<'_> {
    type Value = Document;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("backup object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Document, A::Error> {
        let (mut format, mut version, mut created_at, mut app, mut core, mut playback, mut host) =
            (None, None, None, None, None, None, None);
        macro_rules! field {
            ($slot:ident,$limit:expr) => {{
                if $slot.is_some() {
                    return Err(A::Error::duplicate_field(stringify!($slot)));
                }
                // next_value consumes the separating colon as well.
                self.0.set($limit);
                $slot = Some(map.next_value()?);
                self.0.set(usize::MAX);
            }};
        }
        while let Some(key) = next_field(&mut map, self.0)? {
            match key {
                Field::Format => field!(format, 1024),
                Field::Version => field!(version, 128),
                Field::CreatedAt => field!(created_at, 128),
                Field::App => field!(app, 65537),
                Field::Core if self.1 => {
                    if core.is_some() {
                        return Err(A::Error::duplicate_field("core"));
                    }
                    core = Some(
                        map.next_value::<mpmp_library::metadata::backup::SafetyData>()?
                            .0,
                    );
                }
                Field::Core => field!(core, usize::MAX),
                Field::Playback => {
                    field!(playback, if self.1 { usize::MAX } else { (5 << 20) + 1 })
                }
                Field::Host => field!(host, 65537),
                Field::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        macro_rules! required {
            ($name:ident) => {
                $name.ok_or_else(|| A::Error::missing_field(stringify!($name)))?
            };
        }
        Ok(Document {
            format: required!(format),
            version: required!(version),
            created_at: required!(created_at),
            app: required!(app),
            core: required!(core),
            playback: required!(playback),
            host: required!(host),
            counts: Default::default(),
        })
    }
}
pub(super) fn read(input: impl Read, safety: bool) -> serde_json::Result<Document> {
    let left = Cell::new(usize::MAX);
    let mut de = serde_json::Deserializer::from_reader(Gate { input, left: &left });
    let doc = de.deserialize_map(Sections(&left, safety))?;
    de.end()?;
    Ok(doc)
}

#[cfg(test)]
mod tests {
    #[test]
    fn header_probe_also_bounds_allocations() {
        let mut input = std::io::Cursor::new(format!(
            r#"{{"format":"{}","version":2}}"#,
            "x".repeat(8192)
        ));
        assert!(!super::newer(&mut input));
        assert!(input.position() < 2048);
        assert!(super::newer(
            br#"{"core":false,"version":2,"format":"mpmp-backup"}"#.as_slice()
        ));
    }

    #[test]
    fn oversized_sections_stop_the_reader_before_consuming_the_payload() {
        for (field, limit) in [("host", 65536), ("playback", 5 << 20)] {
            let prefix = format!("{{\"{field}\":{{\"unknown\":\"");
            let mut input =
                std::io::Cursor::new(format!("{prefix}{}\"}}}}", "x".repeat(limit + 10000)));
            assert!(super::read(&mut input, false).is_err());
            assert!(input.position() as usize <= prefix.len() + limit);
        }
    }
}

#[test]
fn encoded_photos_yield_to_other_sections_before_the_total_limit() {
    use serde_json::json;
    let data = json!({
        "tracks":[], "playlists":[], "users":[], "history":[], "stats":[],
        "offsets":[], "albums":[], "loudness":[],
        "choices":[{"kind":"person","subject":"a","mode":"custom","custom":"abc"}],
        "pictures":[{"id":"abc","dimensions":[1,1],"variants":["AAAA".repeat(1000),"","",""]}]
    });
    let playback = json!({"tracks":[],"position_ms":0,"shuffle":false,"repeat":"off",
        "volume":1.0,"muted":false,"replay_gain":{"mode":"off"},"loudness_policy":"smart",
            "lyrics_delay_ms":0});
    let mut doc = Document::new(
        serde_json::from_value(data).unwrap(),
        serde_json::from_value(playback).unwrap(),
        json!({}),
    );
    let len = serde_json::to_vec(&doc).unwrap().len() as u64;
    doc.fit_export(len).unwrap();
    assert_eq!(doc.counts["pictures"], 1);
    doc.fit_export(len - 1).unwrap();
    assert_eq!(doc.counts["pictures"], 0);
    assert_eq!(doc.counts["choices"], 0);
    assert_eq!(doc.report().warnings["limited_photos"], 1);
    assert!((serde_json::to_vec(&doc).unwrap().len() as u64) < len);
}
