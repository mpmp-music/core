//! MusicBrainz identity and TheAudioDB picture requests.
use super::{AUDIO_DB, lrclib::retry_after, provider::*};
use serde_json::Value;

pub(super) struct ArtistProvider;

impl Provider for ArtistProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: AUDIO_DB,
            version: "1.0.0",
            api: 1,
            capabilities: vec![crate::contract::MetadataCapability::ArtistImages],
            needs_network: true,
        }
    }

    fn lookup<'a>(&'a self, cx: LookupContext<'a>, lookup: Lookup) -> Reply<'a, Found> {
        Box::pin(async move {
            use ProviderError::*;
            let endpoint = endpoint(&lookup)?;
            let response = cx.transport.get(endpoint.clone(), cx.cancelled).await?;
            let audio = matches!(
                endpoint,
                Endpoint::AudioDbArtist { .. } | Endpoint::AudioDbMedia(_)
            );
            match response.status {
                200 => {}
                301 | 302 | 303 | 307 | 308 if matches!(endpoint, Endpoint::MbArtist(_)) => {
                    let id = response
                        .chunks
                        .first()
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .filter(|id| mbid(id))
                        .ok_or(Gone)?;
                    return Ok(Found::ArtistRedirect(id.into()));
                }
                404 if matches!(endpoint, Endpoint::AudioDbArtist { .. }) => {
                    return Err(KeyRejected);
                }
                404 | 410 if endpoint.is_image() => return Ok(Found::ImageMissing),
                404 | 410 if matches!(endpoint, Endpoint::MbArtist(_)) => {
                    return Err(Gone);
                }
                503 if audio || response.retry_after.is_none() => return Err(Transport),
                429 | 503 => {
                    return Err(RateLimited {
                        retry_after_ms: response
                            .retry_after
                            .as_deref()
                            .and_then(|v| retry_after(v, cx.clock.unix_ms())),
                    });
                }
                400..=499 => return Err(ClientBackoff),
                500..=599 => return Err(Transport),
                _ => return Err(BadResponse),
            }
            let mut bytes = Vec::new();
            for chunk in response.chunks {
                if cx.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(Cancelled);
                }
                if chunk.len() > endpoint.body_limit() - bytes.len() {
                    return Err(TooLarge);
                }
                bytes.extend(chunk);
            }
            if endpoint.is_image() {
                if image_mime(&bytes).is_none() {
                    return Err(BadResponse);
                }
                return Ok(Found::Image(bytes));
            }
            if !is_json(&response.content_type) {
                return Err(BadResponse);
            }
            let body: Value = serde_json::from_slice(&bytes).map_err(|_| BadResponse)?;
            parse(lookup, &body)
        })
    }
}

pub(super) fn endpoint(lookup: &Lookup) -> Result<Endpoint, ProviderError> {
    Ok(match lookup {
        Lookup::SearchArtists(name) if super::valid_field(name) => Endpoint::MbSearch(name.clone()),
        Lookup::ArtistById(id) if mbid(id) => Endpoint::MbArtist(id.clone()),
        Lookup::ReleaseGroups { mbid: id, offset } if mbid(id) && matches!(*offset, 0 | 100) => {
            Endpoint::MbReleaseGroups {
                mbid: id.clone(),
                offset: *offset,
            }
        }
        Lookup::Image(path) => Endpoint::AudioDbMedia(path.clone()),
        Lookup::AudioDb { mbid: id, key, .. } if mbid(id) && super::valid_api_key(&key.0) => {
            Endpoint::AudioDbArtist {
                mbid: id.clone(),
                key: key.clone(),
            }
        }
        _ => return Err(ProviderError::Rejected),
    })
}

pub(super) fn mbid(s: &str) -> bool {
    s.len() == 36
        && s != "00000000-0000-0000-0000-000000000000"
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub(super) fn parse(lookup: Lookup, json: &Value) -> Result<Found, ProviderError> {
    use ProviderError::*;
    Ok(match lookup {
        Lookup::SearchArtists(_) => {
            let rows = json["artists"].as_array().ok_or(BadResponse)?;
            let count = json["count"].as_u64().ok_or(BadResponse)?;
            let hits = rows
                .iter()
                .take(100)
                .map(|row| artist(row).ok())
                .collect::<Vec<_>>();
            Found::Artists {
                truncated: count > rows.len() as u64
                    || rows.len() > 100
                    || hits.iter().any(Option::is_none),
                hits,
            }
        }
        Lookup::ArtistById(_) => Found::Artist(artist(json)?),
        Lookup::AudioDb { mbid, alias, .. } => {
            return super::theaudiodb::images(json, &mbid, alias.as_deref()).map(Found::Images);
        }
        Lookup::ReleaseGroups { offset, .. } => {
            let rows = json["release-groups"].as_array().ok_or(BadResponse)?;
            let count = json["release-group-count"].as_u64().ok_or(BadResponse)?;
            let titles = rows
                .iter()
                .take(100)
                .filter_map(|v| {
                    let title = bounded(&v["title"], 512)?;
                    let year = v["first-release-date"]
                        .as_str()
                        .and_then(|date| date.get(..4))
                        .and_then(|year| year.parse().ok());
                    Some((title, year))
                })
                .collect();
            Found::ReleaseGroups {
                titles,
                more: count > u64::from(offset) + 100,
            }
        }
        _ => return Err(Rejected),
    })
}

fn bounded(value: &Value, size: usize) -> Option<String> {
    let value = value.as_str()?.trim();
    (!value.is_empty() && value.len() <= size && !value.chars().any(char::is_control))
        .then(|| value.to_owned())
}

fn artist(json: &Value) -> Result<ArtistHit, ProviderError> {
    let id = bounded(&json["id"], 36)
        .filter(|s| mbid(s))
        .ok_or(ProviderError::BadResponse)?;
    let name = bounded(&json["name"], 512)
        .filter(|_| {
            json["name"]
                .as_str()
                .is_some_and(|s| !s.chars().any(char::is_control))
        })
        .ok_or(ProviderError::BadResponse)?;
    let aliases = json["aliases"]
        .as_array()
        .into_iter()
        .flatten()
        .take(128)
        .filter_map(|a| bounded(&a["name"], 512))
        .collect();
    let begin = bounded(&json["life-span"]["begin"], 20);
    let end = bounded(&json["life-span"]["end"], 20);
    let years = match (begin, end) {
        (None, None) => None,
        (a, b) => Some(format!(
            "{}–{}",
            a.as_deref().unwrap_or(""),
            b.as_deref().unwrap_or("")
        )),
    };
    Ok(ArtistHit {
        mbid: id,
        name,
        aliases,
        kind: bounded(&json["type"], 80),
        area: bounded(&json["area"]["name"], 256),
        years,
        disambiguation: bounded(&json["disambiguation"], 512).unwrap_or_default(),
    })
}
