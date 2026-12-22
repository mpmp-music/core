use super::{provider::*, *};
use mpmp_library::{Lyrics as ProviderLyrics, metadata::LyricsBudget};
use provider::ProviderError::*;
use serde_json::value::RawValue;

#[cfg(test)]
mod samples;

pub struct Lrclib;

const PAGE_SIZE: usize = 20;

pub(super) fn duration_seconds(ms: Option<u64>) -> Option<u64> {
    ms.map(|n| n.saturating_add(500) / 1000)
        .filter(|n| (1..=3600).contains(n))
}

impl Provider for Lrclib {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: ID,
            version: VERSION,
            api: 1,
            capabilities: vec![MetadataCapability::Lyrics],
            needs_network: true,
        }
    }
    fn lookup<'a>(&'a self, cx: LookupContext<'a>, request: Lookup) -> Reply<'a, Found> {
        Box::pin(async move {
            let endpoint = match request {
                Lookup::Lyrics(t) => Endpoint::Get {
                    track_name: t.title,
                    artist_name: t.artist,
                    // LRCLIB treats an album as a hard filter. Rank it locally.
                    album_name: None,
                    duration: duration_seconds(t.duration_ms),
                },
                Lookup::SearchLyrics(t) => Endpoint::Search {
                    track_name: t.title,
                    artist_name: t.artist,
                },
                Lookup::LyricsById(id) => Endpoint::ById(id),
                _ => return Err(ProviderError::Rejected),
            };
            let check = || {
                if cx.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    Err(Cancelled)
                } else if cx.clock.now() >= cx.deadline {
                    Err(Timeout)
                } else {
                    Ok(())
                }
            };
            check()?;
            let response = cx.transport.get(endpoint.clone(), cx.cancelled).await?;
            // A service cooldown survives even if this track became stale.
            match response.status {
                404 if matches!(endpoint, Endpoint::ById(_)) => return Err(Gone),
                404 if matches!(endpoint, Endpoint::Get { .. }) => {
                    return Ok(Found::Lyrics {
                        hits: vec![],
                        full_page: false,
                    });
                }
                429 | 503 => {
                    return Err(RateLimited {
                        retry_after_ms: response
                            .retry_after
                            .as_deref()
                            .and_then(|v| retry_after(v, cx.clock.unix_ms())),
                    });
                }
                500..=599 => return Err(Transport),
                200 => {}
                _ => return Err(Rejected),
            }
            check()?;
            if !is_json(&response.content_type) {
                return Err(BadResponse);
            }
            let mut chunks = response.chunks.into_iter();
            let mut body = chunks.next().unwrap_or_default();
            if body.len() > endpoint.body_limit() {
                return Err(TooLarge);
            }
            for chunk in chunks {
                check()?;
                if chunk.len() > endpoint.body_limit() - body.len() {
                    return Err(TooLarge);
                }
                body.extend(chunk);
            }
            if matches!(endpoint, Endpoint::Search { .. }) {
                let rows = search_rows(&body)?;
                let mut hits = Vec::new();
                for row in &rows {
                    check()?;
                    // A broken upload (e.g. just a newline) must not discard
                    // unrelated results. Only a genuine [] is a negative hit.
                    if let Ok(hit) = parse_hit(row.get().as_bytes(), cx.lyrics_budget, |_| {}) {
                        hits.push(hit);
                    }
                }
                if hits.is_empty() && !rows.is_empty() {
                    return Err(BadResponse);
                }
                return Ok(Found::Lyrics {
                    hits,
                    full_page: rows.len() == PAGE_SIZE,
                });
            }
            let hit = parse_hit(&body, cx.lyrics_budget, |_| {}).map_err(|why| match why {
                Reject::OversizedLyrics => TooLarge,
                _ => BadResponse,
            })?;
            if matches!(endpoint, Endpoint::ById(id) if hit.id != id) {
                return Err(BadResponse);
            }
            Ok(Found::Lyrics {
                hits: vec![hit],
                full_page: false,
            })
        })
    }
}

// Bound the array before allocating records. Borrow the original JSON so
// unknown fields (including the large YAML lyricsfile) need no owned copy.
struct SearchRows;
impl<'de> serde::de::Visitor<'de> for SearchRows {
    type Value = Vec<&'de RawValue>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("at most 20 search results")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut rows = Vec::new();
        while let Some(row) = seq.next_element()? {
            if rows.len() == PAGE_SIZE {
                return Err(serde::de::Error::invalid_length(21, &self));
            }
            rows.push(row);
        }
        Ok(rows)
    }
}

fn search_rows(body: &[u8]) -> Result<Vec<&RawValue>, ProviderError> {
    let mut json = serde_json::Deserializer::from_slice(body);
    let rows =
        serde::Deserializer::deserialize_seq(&mut json, SearchRows).map_err(|_| BadResponse)?;
    json.end().map_err(|_| BadResponse)?;
    Ok(rows)
}

#[derive(Debug)]
enum Reject {
    InvalidRecord,
    InvalidDuration,
    InvalidId,
    InvalidFields,
    OversizedLyrics,
    InstrumentalWithLyrics,
    NoUsableLyrics,
}

type WordResult = Result<ProviderLyrics, lyricsfile::Error>;

fn parse_hit(
    bytes: &[u8],
    budget: &mut LyricsBudget,
    inspect: impl FnOnce(&WordResult),
) -> Result<LyricsHit, Reject> {
    let record = serde_json::from_slice::<Record<'_>>(bytes).map_err(|_| Reject::InvalidRecord)?;
    let duration_ms = match record.duration {
        Some(n) if (0.0..=MAX_SAFE_INTEGER as f64 / 1000.).contains(&n) => {
            Some((n * 1000.).round() as u64).filter(|&v| v > 0)
        }
        None => None,
        _ => return Err(Reject::InvalidDuration),
    };
    let mut used = *budget;
    let words = record.words(duration_ms, &mut used);
    // Observe the actual fallback decision and piece counts before single
    // pieces are stripped. The live provider never records these details.
    inspect(&words);
    if words.is_err() {
        used = *budget;
    }
    let hit = record.hit(words.ok().map(classify_timing), duration_ms, &mut used)?;
    *budget = used;
    Ok(hit)
}

pub(super) fn retry_after(value: &str, now: i64) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let when = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis();
    Some((when as u64).saturating_sub(now.max(0) as u64))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record<'a> {
    #[serde(borrow)]
    has_word_sync: Option<&'a RawValue>,
    #[serde(borrow)]
    lyricsfile: Option<&'a RawValue>,
    id: u64,
    track_name: String,
    artist_name: String,
    album_name: Option<String>,
    duration: Option<f64>,
    instrumental: bool,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}
impl Record<'_> {
    fn words(&self, duration: Option<u64>, budget: &mut LyricsBudget) -> WordResult {
        use lyricsfile::Error::*;
        if !self.has_word_sync.is_some_and(|v| v.get() == "true") {
            return Err(NotAdvertised);
        }
        let raw = self.lyricsfile.ok_or(Missing)?;
        let yaml: String = serde_json::from_str(raw.get()).map_err(|_| NotString)?;
        lyricsfile::parse(&yaml, duration, budget)
    }

    fn hit(
        self,
        words: Option<ProviderLyrics>,
        duration_ms: Option<u64>,
        budget: &mut LyricsBudget,
    ) -> Result<LyricsHit, Reject> {
        let track = LyricsRequest {
            title: self.track_name,
            artist: self.artist_name,
            album: self
                .album_name
                .filter(|a| !a.trim().is_empty() && !a.trim().eq_ignore_ascii_case("null")),
            duration_ms,
        };
        if self.id == 0 {
            return Err(Reject::InvalidId);
        }
        if !valid_fields(&track.title, &track.artist, track.album.as_deref()) {
            return Err(Reject::InvalidFields);
        }
        let synced = self.synced_lyrics.as_deref().unwrap_or("");
        let plain = self.plain_lyrics.as_deref().unwrap_or("");
        if synced.len() > 1 << 20 || plain.len() > 1 << 20 {
            return Err(Reject::OversizedLyrics);
        }
        let has_words = words.is_some();
        let lyrics = if self.instrumental {
            if words.is_some() || !synced.trim().is_empty() || !plain.trim().is_empty() {
                return Err(Reject::InstrumentalWithLyrics);
            }
            None
        } else {
            Some(match words {
                Some(lyrics) => lyrics,
                None => {
                    let mut trial = *budget;
                    let parsed = if let Some(l) = trial.parse(synced)
                        && l.format != mpmp_library::LyricsFormat::Plain
                    {
                        *budget = trial;
                        l
                    } else {
                        budget.parse(plain).ok_or(Reject::NoUsableLyrics)?
                    };
                    classify_timing(parsed)
                }
            })
        };
        Ok(LyricsHit {
            id: self.id,
            track,
            lyrics,
            synced_fallback: if has_words { self.synced_lyrics } else { None },
            recording: None,
        })
    }
}
