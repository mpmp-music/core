//! Offline replay only. Never print paths, input fields or error messages
//! from the filesystem or decoders. See test-data/metadata/README.md.
use super::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io::Read, path::Path};

#[derive(Deserialize)]
struct Track {
    title: String,
    artist: String,
    album: Option<String>,
    duration_ms: u64,
}

fn input(bytes: &[u8]) -> Option<Input> {
    let t: Track = serde_json::from_slice(bytes).ok()?;
    let input = Input {
        plain: None,
        check: Default::default(),
        track: TrackInfo {
            title: t.title,
            artist: Some(t.artist),
            album: t.album,
            duration_ms: Some(t.duration_ms),
            ..Default::default()
        },
        choice: Choice::default(),
        stamp: None,
        key: String::new(),
        r47_key: None,
        legacy_artist_keys: vec![],
        recording: None,
    };
    (input.valid() && (1..=MAX_SAFE_INTEGER).contains(&t.duration_ms)).then_some(input)
}

fn counts(lyrics: &ProviderLyrics) -> Value {
    let mut histogram = BTreeMap::<usize, usize>::new();
    let mut pieces = 0;
    let mut multi = 0;
    let mut sung_lines = 0;
    for line in &lyrics.lines {
        let n = line.words.len();
        *histogram.entry(n).or_default() += 1;
        pieces += n;
        if sung(&line.text) {
            sung_lines += 1;
            multi += usize::from(n >= 2);
        }
    }
    json!({
        "lines": lyrics.lines.len(), "pieces": pieces, "pieces_per_line": histogram,
        "sung_lines": sung_lines, "multi_piece_sung_lines": multi,
    })
}

fn report(body: &[u8], input: &Input) -> Option<Value> {
    let rows = search_rows(body).ok()?;
    let mut budget = LyricsBudget::default();
    let mut hits = vec![];
    let mut sources = vec![];
    let mut items = vec![];
    let mut rejected = BTreeMap::<String, usize>::new();
    let mut yaml = BTreeMap::<String, usize>::new();
    for (index, row) in rows.iter().enumerate() {
        let mut item = json!({"index":index});
        let mut outcome = "NotChecked".to_owned();
        let parsed = parse_hit(row.get().as_bytes(), &mut budget, |words| match words {
            Ok(lyrics) => {
                outcome = "Accepted".to_owned();
                item["timing"] = counts(lyrics);
            }
            Err(reason) => outcome = format!("{reason:?}"),
        });
        *yaml.entry(outcome.clone()).or_default() += 1;
        item["lyricsfile"] = json!(outcome);
        match parsed {
            Err(reason) => {
                let reason = format!("{reason:?}");
                *rejected.entry(reason.clone()).or_default() += 1;
                item["rejected"] = json!(reason);
            }
            Ok(hit) => {
                let lyrics = hit.lyrics.as_ref();
                let format = lyrics.map(|l| l.format);
                item["script"] = json!(credit::script(lyrics));
                item["format"] = json!(format);
                item["word_synced"] =
                    json!(format == Some(mpmp_library::LyricsFormat::EnhancedLrc));
                if let Some(l) = lyrics
                    && item.get("timing").is_none()
                {
                    item["timing"] = counts(l);
                }
                // Ranking deduplicates IDs by score and timing quality. Keep
                // the original array index even across rejections and ties.
                sources.push((index, hit.id, hit.track.clone(), format));
                hits.push(hit);
            }
        }
        items.push(item);
    }
    let (ranked, accept) = matching::rank(input, hits, false);
    let pick = ranked.first().and_then(|r| {
        let hit = &r.hit;
        sources
            .iter()
            .find(|(_, id, track, format)| {
                *id == hit.id
                    && *track == hit.track
                    && *format == hit.lyrics.as_ref().map(|l| l.format)
            })
            .map(|s| s.0)
    });
    Some(json!({
        "parsed": sources.len(), "rejected": items.len() - sources.len(),
        "rejection_counts": rejected, "lyricsfile_counts": yaml, "items": items,
        "pick_index": pick, "auto_accept": accept,
    }))
}

fn read(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = vec![];
    fs::File::open(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

#[test]
#[ignore = "requires private MPMP_LRCLIB_SAMPLES pairs outside the repository"]
fn replay_search() {
    let dir = std::env::var_os("MPMP_LRCLIB_SAMPLES").expect("missing MPMP_LRCLIB_SAMPLES");
    let mut pairs = vec![];
    let Ok(entries) = fs::read_dir(dir) else {
        panic!("unreadable sample directory");
    };
    for entry in entries {
        let Ok(entry) = entry else {
            panic!("unreadable directory entry");
        };
        let name = entry.file_name();
        if let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".search.json")) {
            pairs.push((
                entry.path(),
                entry.path().with_file_name(format!("{stem}.track.json")),
            ));
        }
    }
    assert!(!pairs.is_empty(), "no .search.json files");
    pairs.sort();
    let limit = Endpoint::Search {
        track_name: String::new(),
        artist_name: String::new(),
    }
    .body_limit();
    let mut failures = 0;
    for (index, (search, track)) in pairs.iter().enumerate() {
        let result = match (
            read(search, limit),
            read(track, 16 << 10).and_then(|b| input(&b)),
        ) {
            (None, _) => Err("UnreadableOrOversizedSearch"),
            (_, None) => Err("InvalidTrack"),
            (Some(body), Some(input)) => report(&body, &input).ok_or("InvalidSearchArray"),
        };
        let mut summary = result.unwrap_or_else(|reason| {
            failures += 1;
            json!({"error":reason})
        });
        summary["sample"] = json!(index);
        println!("{summary}");
    }
    assert_eq!(failures, 0, "unreadable sample pairs");
}

#[test]
fn report_preserves_indices_and_counts_before_removing_singletons_without_echoing_input() {
    let track = input(br#"{"title":"Private","artist":"Hidden","duration_ms":9000}"#).unwrap();
    let mut row = json!({
        "trackName":"Private", "artistName":"Hidden", "duration":9, "id":12,
        "instrumental":false, "hasWordSync":true, "syncedLyrics":"[00:00]Private verse",
        "lyricsfile":"lines:\n- text: 星の音\n  start_ms: 500\n  words:\n  \
            - text: 星の音\n    start_ms: 500\n"
    });
    let accepted = row.clone();
    row["lyricsfile"] = json!("lines:\n- text: !Hidden");
    row["id"] = json!(13);
    let fallback = row.clone();
    row["id"] = json!(0);
    let body = json!([{"Private":"Hidden"}, row, fallback, accepted]);
    let result = report(body.to_string().as_bytes(), &track).unwrap();
    assert_eq!(result["parsed"], 2);
    assert_eq!(
        result["rejection_counts"],
        json!({"InvalidRecord":1, "InvalidId":1})
    );
    assert_eq!(
        result["lyricsfile_counts"],
        json!({"Accepted":1, "Scalar":2, "NotChecked":1})
    );
    assert_eq!(
        result["items"][3]["timing"]["pieces_per_line"],
        json!({"1":1})
    );
    assert_eq!(result["items"][3]["script"], "kana");
    assert_eq!(result["items"][3]["format"], "lrc");
    assert_eq!(result["pick_index"], 3);
    assert_eq!(result["auto_accept"], true);
    for marker in ["Private", "Hidden", "verse", "星の音"] {
        assert!(!result.to_string().contains(marker));
    }
}
