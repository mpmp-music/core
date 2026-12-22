use super::provider::{ImageHit, MediaPath, ProviderError};
use mpmp_library::metadata::artist::Attribution;
use serde_json::Value;
use sha2::{Digest, Sha256};

const PREFIX: &str = "/images/media/artist/";
const ORIGIN: &str = "https://r2.theaudiodb.com";
// The wide picture only stands in for a missing or unusable square one.
const FIELDS: [(&str, &str, &str); 2] = [
    ("strArtistThumb", "thumb", "Artist thumb"),
    ("strArtistWideThumb", "widethumb", "Wide thumb"),
];

pub(super) fn allowed_path(path: &str) -> bool {
    let Some((kind, rest)) = path
        .strip_prefix(PREFIX)
        .and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    let (file, size) = rest.split_once('/').unwrap_or((rest, ""));
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    matches!(kind, "thumb" | "widethumb")
        && (size == "medium" || size == "small" || !rest.contains('/'))
        && matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp"
        )
        && (1..=240).contains(&stem.len())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(super) fn images(
    body: &Value,
    mbid: &str,
    alias: Option<&str>,
) -> Result<Vec<ImageHit>, ProviderError> {
    use ProviderError::BadResponse;

    let artists = body.get("artists").ok_or(BadResponse)?;
    if artists.is_null() {
        return Ok(Vec::new());
    }
    let [row] = artists.as_array().ok_or(BadResponse)?.as_slice() else {
        return Ok(Vec::new());
    };
    if !row["strMusicBrainzID"]
        .as_str()
        .is_some_and(|id| id == mbid || Some(id) == alias)
    {
        return Ok(Vec::new());
    }
    let id = row["idArtist"]
        .as_str()
        .filter(|value| {
            (1..=16).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
        })
        .ok_or(BadResponse)?;
    let license = row["strCreativeCommons"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    // Keep an explicit CC tag when present. A boolean or arbitrary text does
    // not establish a license or its version.
    let normalized = license.to_ascii_uppercase();
    let mut words = normalized.split_whitespace();
    let license = match (words.next(), words.next(), words.next(), words.next()) {
        (
            Some("CC"),
            Some(tag @ ("BY" | "BY-SA" | "BY-NC" | "BY-ND" | "BY-NC-SA" | "BY-NC-ND")),
            version,
            None,
        ) if version.is_none_or(|v| matches!(v, "1.0" | "2.0" | "2.5" | "3.0" | "4.0")) => {
            version.map_or_else(|| format!("CC {tag}"), |v| format!("CC {tag} {v}"))
        }
        (Some("CC0"), None | Some("1.0"), None, None) => normalized,
        _ => "unknown".into(),
    };
    Ok(FIELDS
        .iter()
        .filter_map(|(field, kind, title)| {
            let path = row[field].as_str()?.strip_prefix(ORIGIN)?;
            if !allowed_path(path) || path.strip_prefix(PREFIX)?.split_once('/')?.0 != *kind {
                return None;
            }
            let revision = format!("{:x}", Sha256::digest(path.as_bytes()));
            Some(ImageHit {
                title: format!("{id} {title}"),
                preferred: *kind == "thumb",
                // The API omits dimensions. The checked image supplies them on publication.
                width: 0,
                height: 0,
                revision,
                attribution: Attribution {
                    title: (*title).into(),
                    author: String::new(),
                    credit: "TheAudioDB".into(),
                    source_url: format!("https://www.theaudiodb.com/artist/{id}"),
                    license: license.clone(),
                    version: None,
                    jurisdiction: None,
                    license_url: None,
                    pd_basis: None,
                    notices: Vec::new(),
                    changes: Vec::new(),
                },
                download: Some(MediaPath { path: path.into() }),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn media_host_kind_and_path_are_exact() {
        let id = "12345678-9abc-4def-8123-456789abcdef";
        for url in [
            "http://r2.theaudiodb.com/images/media/artist/thumb/test.jpg",
            "https://r2.theaudiodb.com.evil.example/images/media/artist/thumb/test.jpg",
            "https://r2.theaudiodb.com:443/images/media/artist/thumb/test.jpg",
            "https://r2.theaudiodb.com/images/media/artist/thumb/test.jpg?extra=1",
            "https://r2.theaudiodb.com/images/media/artist/thumb/test.jpg#x",
            "https://r2.theaudiodb.com/images/media/artist/thumb/test.jpg/large",
            "https://r2.theaudiodb.com/images/media/artist/fanart/test.jpg",
            "https://r2.theaudiodb.com/images/media/artist/thumb/../test.jpg",
            "https://r2.theaudiodb.com/images/media/artist/thumb/%2f.jpg",
            "https://r2.theaudiodb.com/images/media/artist/thumb/test.jpg/",
        ] {
            let body = json!({"artists":[{"idArtist":"12345","strMusicBrainzID":id,
                "strArtistThumb":url}]});
            assert!(images(&body, id, None).unwrap().is_empty(), "{url}");
        }
        assert!(!allowed_path("/images/media/artist/fanart/test.jpg"));
        let body = json!({"artists":[{"idArtist":"12345","strMusicBrainzID":id,
            "strArtistThumb":"https://r2.theaudiodb.com/images/media/artist/thumb/test.jpg/medium",
            "strCreativeCommons":"CC BY-SA 4.0"}]});
        assert_eq!(
            images(&body, id, None).unwrap()[0].attribution.license,
            "CC BY-SA 4.0"
        );
        assert!(
            images(&body, "abcdef01-2345-4678-9012-abcdef012345", None)
                .unwrap()
                .is_empty()
        );
    }
}
