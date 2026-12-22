//! Lyrics-only comparisons and search keys. Never used for catalog identity.
use super::{HAN, Map};
use super::{LyricsScript, provider::LyricsRequest};

fn convert(s: &str, table: &Map) -> String {
    s.chars()
        .map(|c| table.get(&c).copied().unwrap_or(c))
        .collect()
}

pub(super) fn fold(s: &str) -> String {
    let s = mpmp_library::normalize(s);
    if s.is_ascii() { s } else { convert(&s, &HAN.0) }
}

fn han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af)
}

fn letter(c: char) -> LyricsScript {
    use LyricsScript::*;
    match c as u32 {
        0x3041..=0x30ff | 0x31f0..=0x31ff | 0xff66..=0xff9f => Kana,
        0x1100..=0x11ff | 0x3130..=0x318f | 0xac00..=0xd7ff => Hangul,
        0x41..=0x7a | 0xc0..=0x24f | 0x1e00..=0x1eff | 0xff21..=0xff5a => Latin,
        _ if han(c) => Han,
        _ => Unknown,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Variant {
    Simplified,
    Traditional,
}

// Inspect the original spelling, before folding. Shared characters and
// conflicting evidence cannot establish a preference. Kana rules out Chinese.
pub(super) fn variant<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<Variant> {
    let mut found = None;
    for c in lines.into_iter().flat_map(str::chars) {
        if letter(c) == LyricsScript::Kana && c.is_alphabetic() {
            return None;
        }
        if !han(c) {
            continue;
        }
        let vote = match (HAN.0.contains_key(&c), HAN.1.contains_key(&c)) {
            (true, false) => Variant::Traditional,
            (false, true) => Variant::Simplified,
            _ => continue,
        };
        if found.is_some_and(|v| v != vote) {
            return None;
        }
        found = Some(vote);
    }
    found
}

pub(super) fn native(script: LyricsScript) -> bool {
    matches!(
        script,
        LyricsScript::Han | LyricsScript::Kana | LyricsScript::Hangul
    )
}

pub(super) fn han_or_kana(c: char) -> bool {
    matches!(letter(c), LyricsScript::Han | LyricsScript::Kana) && c.is_alphabetic()
}

pub(super) fn cjk(s: &str) -> bool {
    s.chars().any(|c| c.is_alphabetic() && native(letter(c)))
}

// Count Japanese kanji and kana together, including kanji-only lines.
// Require a two-thirds majority to distinguish a dominant script from
// alternating original and romanised lines.
fn dominant(votes: impl Iterator<Item = LyricsScript>) -> Option<LyricsScript> {
    use LyricsScript::*;
    let (mut han_kana, mut hangul, mut latin, mut unknown, mut total) = (0usize, 0, 0, 0, 0usize);
    let mut kana = false;
    for vote in votes {
        total += 1;
        match vote {
            Han | Kana => {
                han_kana += 1;
                kana |= vote == Kana;
            }
            Hangul => hangul += 1,
            Latin => latin += 1,
            Unknown => unknown += 1,
            Mixed => {}
        }
    }
    if total == 0 {
        return None;
    }
    Some(if unknown == total {
        Unknown
    } else if han_kana * 3 >= total * 2 {
        if kana { Kana } else { Han }
    } else if hangul * 3 >= total * 2 {
        Hangul
    } else if latin * 3 >= total * 2 {
        Latin
    } else {
        Mixed
    })
}

pub(super) fn script(lyrics: Option<&mpmp_library::Lyrics>) -> LyricsScript {
    // Count each sung line once, including separate rows that the LRC
    // reader grouped as translations at the same timestamp.
    let lines = lyrics.into_iter().flat_map(|l| &l.lines).flat_map(|l| {
        std::iter::once(l.text.as_str()).chain(l.translation.iter().flat_map(|s| s.lines()))
    });
    dominant(lines.filter(|line| super::sung(line)).filter_map(|line| {
        // A long Latin word embedded in a CJK line gets one vote.
        let mut latin = false;
        let letters = line.chars().filter_map(|c| {
            let script = letter(c);
            let alphabetic = c.is_alphabetic();
            let previous = latin;
            latin = alphabetic && script == LyricsScript::Latin;
            (alphabetic && !(previous && latin)).then_some(script)
        });
        dominant(letters)
    }))
    .unwrap_or(LyricsScript::Unknown)
}

// Split people first. Parenthesised names and adjacent names in different
// scripts can then be aliases of *one* person, never of the entire duet.
fn people(credit: &str) -> Vec<&str> {
    let mut groups = Vec::new();
    let mut start = 0;
    for (i, c) in credit.char_indices() {
        let len = match c {
            '/' | '／' | '&' | '＆' | '、' | ',' | '，' => c.len_utf8(),
            'f' | 'F'
                if credit[i..]
                    .get(..5)
                    .is_some_and(|s| s.eq_ignore_ascii_case("feat.")) =>
            {
                5
            }
            _ => continue,
        };
        let person = credit[start..i].trim();
        if !person.is_empty() {
            groups.push(person);
        }
        start = i + len;
    }
    let person = credit[start..].trim();
    if !person.is_empty() {
        groups.push(person);
    }
    groups
}

fn aliases(person: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for piece in person.split(['(', ')', '（', '）', '[', ']', '【', '】']) {
        let name = piece.trim();
        if name.is_empty() {
            continue;
        }
        // Keep multi-word names such as JJ Lin whole.
        let mut start = 0;
        let mut last = None;
        let mut offset = 0;
        for word in name.split_inclusive(char::is_whitespace) {
            if word.chars().any(char::is_alphabetic) {
                let east = cjk(word);
                if last.is_some_and(|prev| prev != east) {
                    names.push(name[start..offset].trim());
                    start = offset;
                }
                last = Some(east);
            }
            offset += word.len();
        }
        names.push(&name[start..]);
    }
    names
}

// Splitting is intentionally broad for recall. For acceptance one entire
// name must be an alias, not merely a token in two different credits.
pub(super) fn generic(name: &str) -> bool {
    matches!(
        name.trim_matches('.'),
        "dj" | "mc"
            | "feat"
            | "ft"
            | "featuring"
            | "prod"
            | "producer"
            | "vocal"
            | "vocals"
            | "singer"
            | "artist"
            | "rapper"
            | "composer"
            | "lyrics"
            | "歌手"
            | "作词"
            | "作曲"
            | "演唱"
            | "编曲"
            | "主唱"
            | "原唱"
            | "和声"
            | "version"
            | "ver"
            | "original"
            | "studio"
            | "radio edit"
            | "remaster"
            | "remastered"
    ) || super::matching::versioned(name)
}

fn same_person(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let is_alias = |name: &str, credit: &str| {
        if generic(name) || !name.chars().any(char::is_alphanumeric) {
            return false;
        }
        let names = aliases(credit);
        let writing = dominant(name.chars().filter(|c| c.is_alphabetic()).map(letter));
        names.contains(&name)
            && names.iter().all(|other| {
                *other == name
                    || generic(other)
                    || dominant(other.chars().filter(|c| c.is_alphabetic()).map(letter)) != writing
            })
    };
    is_alias(a, b) || is_alias(b, a)
}

pub(super) fn matches(a: &str, b: &str, members: &[&str]) -> bool {
    let (a, b) = (fold(a), fold(b));
    if a == b {
        return true;
    }
    if !members.is_empty() {
        let right = people(&b);
        return members.len() == right.len()
            && members
                .iter()
                .zip(right)
                .all(|(x, y)| same_person(&fold(x), y));
    }
    let (left, right) = (people(&a), people(&b));
    !left.is_empty()
        && left.len() == right.len()
        && left.iter().zip(right).all(|(x, y)| same_person(x, y))
}

pub(super) fn contains_credit(original: &str, credit: &str) -> bool {
    let original = fold(original);
    let credit = fold(credit);
    let mut credited = people(&credit);
    let names = people(&original);
    !names.is_empty()
        && names.into_iter().all(|name| {
            if generic(name) || !name.chars().any(char::is_alphanumeric) {
                return false;
            }
            credited
                .iter()
                .position(|other| same_person(name, other))
                .is_some_and(|i| {
                    credited.swap_remove(i);
                    true
                })
        })
}

// Search only the supplied fields. Reserve the last automatic slot for
// script conversion where it produces a distinct query.
pub(super) fn searches(full: LyricsRequest, manual: bool) -> Vec<LyricsRequest> {
    if manual && full.artist.is_empty() {
        return vec![full];
    }
    let mut plan = vec![full.clone()];
    let parts: Vec<_> = people(&full.artist).into_iter().flat_map(aliases).collect();
    let primary = parts.first().copied().unwrap_or(&full.artist);
    let mut add = |title: String, artist: String| {
        let request = LyricsRequest {
            title,
            artist,
            album: None,
            duration_ms: None,
        };
        if !plan
            .iter()
            .any(|p| p.title == request.title && p.artist == request.artist)
        {
            plan.push(request);
        }
    };
    add(full.title.clone(), primary.into());
    if full.title.chars().chain(full.artist.chars()).any(han) {
        let name = parts
            .iter()
            .copied()
            .find(|n| n.chars().any(han))
            .unwrap_or(primary);
        let table = if convert(name, &HAN.0) != name || convert(&full.title, &HAN.0) != full.title {
            &HAN.0
        } else {
            &HAN.1
        };
        add(convert(&full.title, table), convert(name, table));
    }
    if let Some(second) = parts.get(1) {
        add(full.title.clone(), (*second).into());
    }
    plan.truncate(3);
    if manual {
        plan.push(LyricsRequest {
            artist: String::new(),
            album: None,
            duration_ms: None,
            ..full
        });
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_are_per_person_and_script_folding_is_private_to_lyrics() {
        for name in [
            "林俊杰 (JJ Lin)",
            "林俊杰（JJ Lin）",
            "JJ Lin 林俊杰",
            "林俊杰 JJ Lin",
        ] {
            for alias in ["林俊傑", "林俊杰", "JJ Lin"] {
                assert!(matches(name, alias, &[]), "{name} vs {alias}");
                assert!(matches(alias, name, &[]));
            }
        }
        for join in ["/", " & ", "、", ", ", " feat. "] {
            let credit = format!("林俊杰 (JJ Lin){join}孙燕姿");
            assert!(!matches(&credit, "林俊杰", &[]));
            assert!(!matches(&credit, "孙燕姿", &[]));
            assert!(!matches(&credit, "JJ Lin", &[]));
            assert!(matches(&credit, "林俊傑 & 孫燕姿", &[]));
        }
        assert!(!matches("林俊杰 (feat. 孙燕姿)", "林俊杰", &[]));
        assert_ne!(mpmp_library::normalize("聲"), mpmp_library::normalize("声"));
        assert_eq!(fold("愛與風聲"), fold("爱与风声"));
    }

    #[test]
    fn alias_overlap_must_identify_the_whole_person() {
        for (a, b) in [
            ("DJ 小林", "DJ 小陈"),
            ("甲 (翻唱)", "乙 (翻唱)"),
            ("甲 (DJ)", "DJ"),
            ("MC 小林", "MC"),
            ("甲 (作曲)", "作曲"),
            ("甲 (JJ Lin)", "乙 (JJ Lin)"),
            ("甲 (乙)", "乙"),
            ("甲 (Live at Home)", "Live at Home"),
        ] {
            assert!(!matches(a, b, &[]), "{a} / {b}");
        }
        assert!(matches("ROSÉ", "Rosé", &[]));
        assert!(matches("林俊傑", "林俊杰", &[]));
        assert!(!matches("林俊杰 JJ Lin", "林俊杰", &["林俊杰", "JJ Lin"]));
        assert!(matches(
            "林俊杰 JJ Lin",
            "林俊傑 JJ Lin",
            &["林俊杰", "JJ Lin"]
        ));
    }

    #[test]
    fn identical_credit_keeps_separators_inside_declared_names() {
        let credit = "AC/DC & Queen";
        assert!(matches(credit, credit, &["AC/DC", "Queen"]));
        assert!(!matches(credit, "DC & Queen", &["AC/DC", "Queen"]));
    }

    #[test]
    fn declared_people_must_each_match_in_order() {
        let names = ["甲", "Alice", "乙"];
        let full = "甲 Alice & 乙";
        assert!(matches(full, full, &names));
        assert!(!matches(full, "甲 & 乙", &names));
        assert!(!matches(full, "Alice & 甲 & 乙", &names));
        assert!(!matches(full, "甲 & Bob & 乙", &names));
        assert!(matches(full, "甲 & Alice & 乙", &names));
        assert!(matches(full, "甲 & 乙", &["甲 Alice", "乙"]));
    }

    #[test]
    fn all_script_categories_describe_sung_text() {
        use LyricsScript::*;
        for (text, expected) in [
            ("窗前", Han),
            ("木の葉", Kana),
            ("하늘", Hangul),
            ("luz", Latin),
            ("风 light", Mixed),
            ("风停在月台 daylight", Han),
            ("作词：Blue Desk\n[Chorus]\n风停在月台", Han),
            ("Lyrics by: 雨声\nAt the station", Latin),
            ("窓の灯\n夕暮\n明日\n朝日", Kana),
            ("窓の灯\nmado no hi\n風の声\nkaze no koe", Mixed),
            (
                "[00:01]窓の灯\n[00:01]mado no hi\n[00:02]風の声\n[00:02]kaze no koe",
                Mixed,
            ),
            ("星光\nmoon\n潮水\nsea\n落日", Mixed),
            ("한낮\n하늘\nclouds", Hangul),
            ("asa no mado\n風\nkaze ga uta u", Latin),
            ("… 123", Unknown),
        ] {
            let lyrics = super::super::parse_lyrics(text).unwrap();
            assert_eq!(script(Some(&lyrics)), expected, "{text}");
        }
    }

    #[test]
    fn one_foreign_line_does_not_override_sixty_eight_han_lines() {
        let text = "纸船停在窗边\n".repeat(68) + &"one long line ".repeat(128);
        let lyrics = super::super::parse_lyrics(&text).unwrap();
        assert_eq!(script(Some(&lyrics)), LyricsScript::Han);
    }
}
