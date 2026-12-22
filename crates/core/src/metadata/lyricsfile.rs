//! Strict, non-recursive reader for LRCLIB's generated Lyricsfile 1.0 block
//! layout. Only version and lines are interpreted. A malformed lines block
//! discards the whole enhancement, never the ordinary LRC.
use mpmp_library::{Lyrics, LyricsFormat, LyricsLine, LyricsWord, metadata::LyricsBudget};
use std::fmt::Write;

const LIMIT: usize = 1 << 20;
const MAX_LINES: usize = 4096;
const MAX_WORDS: usize = 256;

fn scalar(value: &str) -> Option<String> {
    let value = value.trim();
    let text = if value.starts_with('\'') {
        let single = value.strip_prefix('\'')?.strip_suffix('\'')?;
        if single.replace("''", "").contains('\'') {
            return None;
        }
        single.replace("''", "'")
    } else if value.starts_with('"') {
        serde_json::from_str::<String>(value).ok()?
    } else {
        // No anchors, aliases, tags, flow collections, comments or nested maps.
        if value.starts_with([
            '&', '*', '!', '[', '{', ']', '}', '|', '>', '#', '%', '@', '`',
        ]) || value.starts_with("- ")
            || value.starts_with("? ")
            || value.contains(": ")
            || value.contains(" #")
            || value.ends_with(':')
        {
            return None;
        }
        value.to_owned()
    };
    (!text.chars().any(char::is_control)).then_some(text)
}

fn millis(s: &str) -> Option<u64> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&n| n < 6_000_000_000)
}

fn stamp(ms: u64) -> String {
    format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

// Keep failures independent of untrusted text. The offline sample check
// can report which part of the generated subset was not recognized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Error {
    NotAdvertised,
    Missing,
    NotString,
    SizeLimit,
    DocumentLayout,
    Version,
    LinesLayout,
    LineLayout,
    WordsLayout,
    PieceLayout,
    Scalar,
    TooManyLines,
    LineTime,
    LineOrder,
    LrcMarker,
    TooManyPieces,
    EmptyPiece,
    PieceTime,
    PieceRange,
    TextMismatch,
    NoPieces,
    InvalidLrc,
}

pub(super) fn parse(
    doc: &str,
    duration: Option<u64>,
    budget: &mut LyricsBudget,
) -> Result<Lyrics, Error> {
    use Error::*;
    if doc.len() > LIMIT {
        return Err(SizeLimit);
    }
    if doc.contains('\0') {
        return Err(DocumentLayout);
    }
    let mut rows = doc.lines().peekable();
    rows.next_if_eq(&"---");
    let mut version_seen = false;
    let mut lyrics = None;
    while let Some(row) = rows.next() {
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let (key, value) = row.split_once(':').ok_or(DocumentLayout)?;
        if key.is_empty() || key.starts_with(char::is_whitespace) || row.starts_with("- ") {
            return Err(DocumentLayout);
        }
        match key.trim_end() {
            "version" => {
                if version_seen || scalar(value).as_deref() != Some("1.0") {
                    return Err(Version);
                }
                version_seen = true;
            }
            "lines" => {
                if lyrics.is_some() || !value.is_empty() {
                    return Err(LinesLayout);
                }
                lyrics = Some(parse_lines(&mut rows, duration, budget)?);
            }
            _ => {
                // Values can be quoted, folded, literal or an entire subtree.
                // Never decode them or follow references. YAML also allows
                // a sequence at the same indentation as its parent key.
                while rows
                    .next_if(|s| {
                        s.is_empty()
                            || s.starts_with([' ', '\t'])
                            || s.starts_with("- ")
                            || *s == "-"
                    })
                    .is_some()
                {}
            }
        }
    }
    lyrics.ok_or(LinesLayout)
}

fn parse_lines(
    rows: &mut std::iter::Peekable<std::str::Lines<'_>>,
    duration: Option<u64>,
    budget: &mut LyricsBudget,
) -> Result<Lyrics, Error> {
    use Error::*;
    let mut raw = String::new();
    let mut previous = None;
    let mut expected = Vec::new();
    let mut total_words = 0;
    let mut last_piece = 0;
    let limit = duration.unwrap_or(u64::MAX);
    while let Some(row) = rows.next_if(|s| s.starts_with("- text: ")) {
        if expected.len() >= MAX_LINES {
            return Err(TooManyLines);
        }
        if row.contains('\t') {
            return Err(LineLayout);
        }
        let text = scalar(&row[8..]).ok_or(Scalar)?;
        let start = rows
            .next()
            .and_then(|s| s.strip_prefix("  start_ms: "))
            .ok_or(LineLayout)?;
        let start = millis(start).ok_or(LineTime)?;
        if previous.is_some_and(|p| p >= start) {
            return Err(LineOrder);
        }
        if start >= limit {
            return Err(LineTime);
        }
        if last_piece > start {
            return Err(PieceRange);
        }
        previous = Some(start);
        let end = match rows.next_if(|s| s.starts_with("  end_ms: ")) {
            Some(row) => Some(
                millis(&row["  end_ms: ".len()..])
                    .filter(|&n| n >= start && n <= limit)
                    .ok_or(LineTime)?,
            ),
            None => None,
        };
        write!(raw, "[{}]", stamp(start)).unwrap();
        let mut pieces = vec![];
        if rows.next_if_eq(&"  words:").is_some() {
            last_piece = start;
            let mut combined = String::new();
            while let Some(word) = rows.next_if(|s| s.starts_with("  - text: ")) {
                if word.contains('\t') {
                    return Err(PieceLayout);
                }
                let piece = scalar(&word[10..]).ok_or(Scalar)?;
                let ms = rows
                    .next()
                    .and_then(|s| s.strip_prefix("    start_ms: "))
                    .ok_or(PieceLayout)?;
                let ms = millis(ms).ok_or(PieceTime)?;
                total_words += 1;
                if piece.is_empty() {
                    return Err(EmptyPiece);
                }
                if pieces.len() >= MAX_WORDS || total_words > LyricsBudget::MAX_WORDS {
                    return Err(TooManyPieces);
                }
                if ms < last_piece || end.is_some_and(|e| ms > e) || ms >= limit {
                    return Err(PieceRange);
                }
                last_piece = ms;
                combined.push_str(&piece);
                write!(raw, "<{}>{piece}", stamp(ms)).unwrap();
                pieces.push(LyricsWord {
                    start_ms: ms,
                    text: piece,
                });
            }
            if rows
                .peek()
                .is_some_and(|s| s.starts_with(char::is_whitespace))
            {
                return Err(WordsLayout);
            }
            if pieces.is_empty() {
                return Err(NoPieces);
            }
            if combined.trim() != text.trim() || combined.trim().is_empty() {
                return Err(TextMismatch);
            }
        } else {
            rows.next_if_eq(&"  words: []");
            if rows.peek().is_some_and(|s| s.starts_with("  words:")) {
                return Err(WordsLayout);
            }
            raw.push_str(&text);
        }
        if let Some(end) = end {
            write!(raw, "<{}>", stamp(end)).unwrap();
        }
        expected.push(LyricsLine {
            end_ms: end,
            start_ms: Some(start),
            text: text.trim().to_owned(),
            words: pieces,
            translation: None,
        });
        raw.push('\n');
        if raw.len() > LIMIT {
            return Err(SizeLimit);
        }
    }
    if expected.is_empty() {
        return Err(LinesLayout);
    }
    if rows
        .peek()
        .is_some_and(|s| s.starts_with(char::is_whitespace) || s.starts_with("- ") || *s == "-")
    {
        return Err(LineLayout);
    }
    // Actual LRC tags can change timestamps, text or word boundaries.
    // Check the whole round trip instead of banning literal '<' or ':'.
    let lyrics = budget.parse(&raw).ok_or(InvalidLrc)?;
    if lyrics.lines != expected {
        return Err(LrcMarker);
    }
    if lyrics.format != LyricsFormat::EnhancedLrc {
        return Err(NoPieces);
    }
    Ok(lyrics)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(doc: &str) -> Result<Lyrics, Error> {
        super::parse(doc, None, &mut LyricsBudget::default())
    }

    const LINES: &str = "lines:
- text: 纸船
  start_ms: 750
  words:
  - text: 纸
    start_ms: 750
  - text: 船
    start_ms: 1200
";

    #[test]
    fn only_version_and_lines_are_interpreted() {
        let expected = parse(LINES).unwrap();
        for plain in [
            r#"plain: " 作词：窗边\n纸船""#,
            r#"plain: "[test]\n纸船""#,
            "plain: '纸船'",
            "plain: >-\n  lines:\n  - text: *ignored",
            "plain: |-\n  纸船",
            "plain: 纸船",
        ] {
            let doc = format!(
                "---\nmetadata:\n  title: >\n    A: B\n  language: z1\n  title: X\n  nested:\n    lines: []\nversion: '1.0'\n{LINES}{plain}\nextra:\n- data: ignored\n  more: ignored\n"
            );
            assert_eq!(parse(&doc).unwrap(), expected);
        }
        let doc = format!("plain: |\n  lines:\n  version: 3\n{LINES}metadata: {{}}\nversion: 1.0");
        assert_eq!(parse(&doc).unwrap(), expected);
        assert_eq!(parse(&format!("{LINES}version: 2")), Err(Error::Version));
        assert_eq!(parse(&format!("{LINES}{LINES}")), Err(Error::LinesLayout));
        assert_eq!(
            parse(&format!("plain: {}\n{LINES}", "x".repeat(LIMIT))),
            Err(Error::SizeLimit)
        );
    }

    #[test]
    fn word_times_must_fit_the_next_line_and_the_track() {
        let early = format!("{LINES}- text: 远处\n  start_ms: 1199\n");
        assert_eq!(parse(&early), Err(Error::PieceRange));
        let on_time = early.replace("1199", "1200");
        assert!(parse(&on_time).is_ok());
        assert_eq!(
            super::parse(LINES, Some(1199), &mut LyricsBudget::default()),
            Err(Error::PieceRange)
        );
        assert_eq!(
            super::parse(LINES, Some(700), &mut LyricsBudget::default()),
            Err(Error::LineTime)
        );
        let long = LINES.replace("  words:", "  end_ms: 2000\n  words:");
        assert_eq!(
            super::parse(&long, Some(1500), &mut LyricsBudget::default()),
            Err(Error::LineTime)
        );
    }

    #[test]
    fn literal_angle_and_section_labels_survive_but_real_markers_do_not() {
        let doc = "lines:
- text: '[Verse 1: Mary]'
  start_ms: 100
- text: I <3 you
  start_ms: 200
  words:
  - text: 'I <3 '
    start_ms: 200
  - text: you
    start_ms: 300
";
        let lyrics = parse(doc).unwrap();
        assert_eq!(lyrics.lines[0].text, "[Verse 1: Mary]");
        assert_eq!(lyrics.lines[1].words[0].text, "I <3 ");
        assert_eq!(lyrics.lines[1].words[1].start_ms, 300);
        for injection in ["[00:20]", "[offset:900]", "[ar:Name]"] {
            assert!(parse(&doc.replace("[Verse 1: Mary]", injection)).is_err());
        }
        assert!(parse(&doc.replace("<3", "<00:01>")).is_err());
    }

    #[test]
    fn unexpected_layout_identifies_the_section_without_exposing_text() {
        use Error::*;
        assert_eq!(parse("bad header"), Err(DocumentLayout));
        assert_eq!(parse("metadata:\n  lines: []"), Err(LinesLayout));
        assert_eq!(parse("lines:\n- text: 灯"), Err(LineLayout));
        assert_eq!(
            parse(&LINES.replace("  words:", "  words: !bad")),
            Err(WordsLayout)
        );
        assert_eq!(
            parse(&LINES.replace("    start_ms:", "   start_ms:")),
            Err(PieceLayout)
        );
        assert_eq!(parse(&format!("{LINES}    extra: value")), Err(WordsLayout));
        assert_eq!(parse(&format!("{LINES}- wrong: value")), Err(LineLayout));
    }
}
