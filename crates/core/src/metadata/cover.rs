//! Explicit trailing cover notes, used only for lyrics lookup.

pub(super) struct CoverNote<'a> {
    pub title: &'a str,
    pub original: Option<&'a str>,
}

pub(super) fn cjk_word(name: &str) -> bool {
    name.contains("翻唱") || name.contains("カバー")
}

pub(super) fn album_word(normalized: &str) -> bool {
    cjk_word(normalized)
        || normalized
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "cover")
}

pub(super) fn note(title: &str) -> Option<CoverNote<'_>> {
    let title = title.trim_end();
    if let Some((open, close)) = match title.chars().last()? {
        ')' => Some(('(', ')')),
        '）' => Some(('（', '）')),
        ']' => Some(('[', ']')),
        '］' => Some(('［', '］')),
        '】' => Some(('【', '】')),
        _ => None,
    } {
        let end = title.len() - close.len_utf8();
        let mut depth = 1;
        for (i, c) in title[..end].char_indices().rev() {
            if c == close {
                depth += 1;
            } else if c == open {
                depth -= 1;
                if depth == 0 {
                    if let Some(note) = parse(&title[..i], &title[i + open.len_utf8()..end]) {
                        return Some(note);
                    }
                    break;
                }
            }
        }
    }
    title
        .rmatch_indices(['-', '－', '–', '—'])
        .find_map(|(i, dash)| parse(&title[..i], &title[i + dash.len()..]))
}

fn parse<'a>(title: &'a str, suffix: &'a str) -> Option<CoverNote<'a>> {
    let title = title
        .trim_end()
        .trim_end_matches(['-', '－', '–', '—'])
        .trim();
    if title.is_empty() {
        return None;
    }
    let suffix = suffix.trim();
    if suffix.ends_with([')', '）', ']', '］', '】'])
        && !suffix.contains(['(', '（', '[', '［', '【'])
    {
        return None;
    }
    let lower = suffix.to_ascii_lowercase();
    let original = if matches!(lower.as_str(), "cover" | "歌ってみた" | "カバー")
        || lower
            .strip_suffix("cover")
            .is_some_and(|s| s.ends_with(char::is_whitespace))
    {
        None
    } else {
        let marker = ["cover", "翻唱", "翻自", "原唱"]
            .into_iter()
            .find(|marker| {
                lower.strip_prefix(marker).is_some_and(|tail| {
                    tail.is_empty()
                        || tail.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))
                })
            })?;
        let name = suffix[marker.len()..]
            .trim_start()
            .trim_start_matches([':', '：'])
            .trim();
        let cover_by = marker == "cover"
            && name
                .get(..2)
                .is_some_and(|by| by.eq_ignore_ascii_case("by"))
            && (name.len() == 2
                || name[2..].starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | '：')));
        (!cover_by && name.chars().any(char::is_alphanumeric)).then_some(name)
    };
    Some(CoverNote { title, original })
}
