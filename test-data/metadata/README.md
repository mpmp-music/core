# LRCLIB v1 test data

Created 2026-12-12 from the response shapes documented in section 3 of
[provider privacy notes](https://github.com/mpmp-music/android#privacy). These are synthetic
offline recordings of the mock transport. No request was made to LRCLIB.
All names, identifiers and lyrics are invented for these tests and offered
under the repository's MIT OR Apache-2.0 terms.

- GET /api/get and /api/get/73 return a valid timed result on the +2000 ms boundary.
- GET /api/search returns a plain fallback and a longer live instrumental.

`tls-test-chain.pem` contains two locally generated public test certificates
for the reserved name `music.invalid` and its private test CA. The tests use
a fixed time within their validity period. No private keys are retained.
The production trust store never loads this file.

`search-20.json` mirrors the fields, durations and nulls of a redacted
20-result search. Row 13 had one redacted character and no synced lyrics.
A newline models an unusable entry. The test repeats the other synthetic
verses and YAML strings to approximate the original response size.

## Replay private LRCLIB search results offline

Keep the directory outside the repository. Put one pair of UTF-8 files per
track directly in it, using a common stem such as `001`.

- `001.search.json` contains the unmodified JSON array from one LRCLIB
  `/api/search` response, without HTTP headers or an envelope. The normal
  search limits apply (8 MiB after decompression, up to 20 items). Keep the
  original fields, including `duration` in seconds and any `lyricsfile`
  encoded as a JSON string.
- `001.track.json` contains the local tags to match against (up to 16 KiB).
  Use a tagged title, full credited artist and positive integer duration in
  **milliseconds**. The album is optional and may be null.

```json
{"title":"Paper Wheel","artist":"Blue Desk & Amber","duration_ms":182400,"album":"Fold"}
```

Run from the repository root with the usual offline build environment.

```sh
MPMP_LRCLIB_SAMPLES=/absolute/path/to/private/pairs \
  cargo test --locked --offline -p mpmp-core --features online-metadata \
  --lib metadata::lrclib::samples::replay_search -- --ignored --exact --nocapture
```

The test reads files locally and prints one JSON summary per pair. It omits
names, paths, provider IDs, text and decoder messages. `sample` counts pairs
in filename order from zero. `index` and `pick_index` refer to the original
zero-based response positions, including any rejected items. The pick is the
first candidate after automatic ranking of this response alone, or null if
none remain. `auto_accept` reports whether it would be adopted.

- `parsed`, `rejected` and `rejection_counts` describe the records before ranking.
  `InvalidRecord` includes missing required fields and incorrect JSON types.
- `lyricsfile_counts` and each item's `lyricsfile` give the YAML parser outcome.
  `NotChecked` means the JSON record could not be decoded. `NotAdvertised`
  means the flag was absent or not true. `Accepted` means the generated
  subset parsed, even if it supplies only whole-line timing. Other categories
  identify why the parser fell back, such as `Missing`, `Scalar`,
  `PieceRange` or `TextMismatch`. A record may still fail other checks.
  Layout errors distinguish the top level (`DocumentLayout`), a missing,
  duplicate or malformed lines block (`LinesLayout`), a line (`LineLayout`),
  its words list (`WordsLayout`) and a timed piece (`PieceLayout`).
  Only `version` and `lines` are interpreted. Metadata, `plain` and other
  top-level values are skipped by indentation within the same size limit.
- Each parsed item reports the same script used for candidate ranking.
  At least two thirds of the sung lines must agree on a dominant script.
  Japanese kanji and kana count together. Parallel romaji translations
  count as separate lines even at identical timestamps.
- Each parsed item reports format and word timing. When YAML is
  accepted, `timing.pieces_per_line` is a histogram **before** single pieces
  are removed. For example, `{"1":27,"2":10}` means 47 pieces over 37 lines.
  On fallback the counts describe the usable lyrics. Only a strict majority
  of sung lines with at least two pieces qualifies as word timing. Blanks,
  section labels and common songwriting credits are excluded from that ratio.

`artist-photo.png` is a synthetic 300 × 100 RGBA gradient created on
2026-12-13 for local image-store tests. It has no external source or
real subject and is covered by the repository's MIT OR Apache-2.0
license. Tests use fictional attribution data and expect the full
aspect ratio and transparency to survive resizing.

`artist-square.png` is a synthetic solid-color image used in offline picture-provider and local image tests.

`artist-rect.png` is a synthetic 400 × 250 solid-color image used for the rectangular portrait acceptance and crop regression.
