//! Keep eligibility separate from preferences among credible versions.
use super::{provider::*, *};
use credit::fold as norm;
use mpmp_library::LyricsFormat as Format;
use std::cmp::Reverse;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Timing {
    Instrumental,
    Plain,
    Line,
    Word,
}

pub(super) struct Ranked {
    pub hit: LyricsHit,
    pub score: u8,
    pub reasons: Vec<String>,
    pub eligible: bool,
    pub ids: Vec<u64>,
    variant: Option<credit::Variant>,
    exact_album: bool,
    text: [u8; 32],
    starts: Vec<Option<u64>>,
    pub script: LyricsScript,
    delta: u64,
}

impl Ranked {
    pub fn rank(
        input: &Input,
        mut hit: LyricsHit,
        search: bool,
        terms: Option<&LyricsRequest>,
        upgrade: Option<(&plain::Plain, &mut mpmp_library::metadata::LyricsBudget)>,
    ) -> Option<Self> {
        let a = &input.track;
        let b = &hit.track;
        let cover = cover::note(&a.title);
        let compared_title = terms.map_or_else(
            || cover.as_ref().map_or(a.title.as_str(), |note| note.title),
            |terms| terms.title.as_str(),
        );
        let (local, local_version) = title_key(compared_title);
        let (remote, remote_version) = title_key(&b.title);
        let title = (terms.is_some() || !a.title_from_file) && local == remote;
        let compared_artist = match (terms, &cover) {
            (Some(terms), _) => Some(terms.artist.as_str()).filter(|s| !s.is_empty()),
            (None, Some(note)) => note.original,
            (None, None) => a.artist.as_deref(),
        };
        let artist = compared_artist.is_some_and(|artist| {
            if cover.is_some() {
                credit::contains_credit(artist, &b.artist)
            } else if terms.is_some() {
                credit::matches(artist, &b.artist, &[])
            } else {
                credit::matches(artist, &b.artist, &joint_members(a))
            }
        });
        let local_album = terms.map_or(a.album.as_deref(), |terms| terms.album.as_deref());
        let albums = album(local_album).zip(album(b.album.as_deref()));
        let delta = a
            .duration_ms
            .filter(|n| *n > 0)
            .zip(b.duration_ms)
            .map(|(x, y)| x.abs_diff(y));
        if !search && cover.is_none() && delta.is_some_and(|d| d > 5000) {
            return None;
        }
        let mut reasons = vec![];
        let mut score = 0;
        if title {
            score += 40;
        } else {
            reasons.push("title_mismatch".into());
        }
        if artist {
            score += 30;
        } else if !search || compared_artist.is_some() {
            reasons.push("artist_mismatch".into());
        }
        let exact_album = albums.is_some_and(|(x, y)| x == y);
        let local_album_version = local_album.and_then(if cover.is_some() {
            noncover_version
        } else {
            version
        });
        let remote_album_version = b.album.as_deref().and_then(version);
        let (local_version, remote_version) = if cover.is_some() {
            (cover_version(compared_title), cover_version(&b.title))
        } else {
            (local_version, remote_version)
        };
        let conflict = if cover.is_some() && !search {
            hit.lyrics.is_none()
                || local_version
                || remote_version
                || local_album_version.is_some()
                || remote_album_version.is_some()
        } else {
            local_version != remote_version
                || (local_version && local != remote)
                || (!exact_album
                    && (terms.is_none() || local_album.is_some())
                    && local_album_version != remote_album_version)
        };
        if conflict {
            reasons.push("album_conflict".into());
        } else if exact_album {
            score += 10;
        }
        match delta {
            Some(0..=2000) => score += 20,
            Some(2001..=5000) => {
                score += 5;
                reasons.push("duration_mismatch".into());
            }
            Some(_) => reasons.push("duration_over_5s".into()),
            None => reasons.push("duration_unknown".into()),
        }
        if let Some((id, other)) = input.recording.as_ref().zip(hit.recording.as_ref()) {
            if id != other {
                return None;
            }
            score = 100;
        }
        let mut eligible = !search
            && title
            && artist
            && !conflict
            && matches!(delta, Some(0..=2000))
            && score >= 90;
        if search {
            reasons.push("manual_search".into());
        }
        // An uploader may transcribe an extra passage only in the word copy.
        // Select the matching body before computing script, identity and timing.
        let fallback = hit.synced_fallback.take();
        if let Some((plain, budget)) = upgrade.filter(|_| eligible || cover.is_none()) {
            if !eligible {
                return None;
            }
            if !hit.lyrics.as_ref().is_some_and(|l| plain.accepts(l)) {
                let line = fallback
                    .as_deref()
                    .and_then(|raw| budget.parse(raw))
                    .map(classify_timing)
                    .filter(|line| plain.accepts(line));
                if let Some(line) = line {
                    hit.lyrics = Some(line);
                } else if cover.is_some() {
                    eligible = false;
                } else {
                    return None;
                }
            }
        }
        let mut digest = Sha256::new();
        let lines = hit.lyrics.iter().flat_map(|l| &l.lines);
        let script = credit::script(hit.lyrics.as_ref());
        // Ignore case, punctuation, whitespace and line wrapping. Preserve
        // translations separately so a bilingual version remains selectable.
        let mut normalized = String::new();
        let mut starts = Vec::new();
        for translation in [false, true] {
            digest.update([0]);
            for l in lines.clone() {
                let s = if translation {
                    l.translation.as_deref().unwrap_or("")
                } else {
                    &l.text
                };
                normalized.clear();
                normalized.extend(
                    s.chars()
                        .filter(|c| c.is_alphanumeric())
                        .flat_map(char::to_lowercase),
                );
                if !translation && !normalized.is_empty() {
                    starts.push(l.start_ms);
                }
                digest.update(normalized.as_bytes());
            }
        }
        let text = digest.finalize().into();
        let variant = credit::variant(lines.map(|l| l.text.as_str()).filter(|s| sung(s)));
        Some(Self {
            ids: vec![hit.id],
            variant,
            hit,
            score,
            reasons,
            eligible,
            exact_album,
            text,
            starts,
            script,
            delta: delta.unwrap_or(u64::MAX),
        })
    }

    fn timing(&self) -> Timing {
        match self.hit.lyrics.as_ref().map(|l| l.format) {
            Some(Format::EnhancedLrc) => Timing::Word,
            Some(Format::Lrc) => Timing::Line,
            Some(Format::Plain) => Timing::Plain,
            None => Timing::Instrumental,
        }
    }

    fn duration_step(&self) -> u8 {
        match self.delta {
            0..=1000 => 0,
            1001..=2000 => 1,
            2001..=5000 => 2,
            u64::MAX => 4,
            _ => 3,
        }
    }

    fn same_version(&self, other: &Self) -> bool {
        if self.text != other.text {
            return false;
        }
        match (&self.hit.lyrics, &other.hit.lyrics) {
            (Some(a), Some(b)) => {
                if a.format == Format::Plain || b.format == Format::Plain {
                    return true;
                }
                self.starts.len() == other.starts.len()
                    && self
                        .starts
                        .iter()
                        .zip(&other.starts)
                        .all(|(&a, &b)| match (a, b) {
                            (Some(a), Some(b)) => a.abs_diff(b) <= 1000,
                            _ => a == b,
                        })
            }
            // An instrumental has no text to identify unrelated manual results.
            (None, None) => self.eligible && other.eligible,
            _ => false,
        }
    }
}

// Only the full remaster note may be ignored for automatic matching.
// A second, year-bearing prefix is useful for search but never a match key.
struct TitleNote<'a> {
    base: &'a str,
    with_year: Option<&'a str>,
    remaster: bool,
}

fn year(s: &str) -> bool {
    s.len() == 4 && matches!(s.parse::<u16>(), Ok(1900..=2099))
}

fn title_note(title: &str) -> Option<TitleNote<'_>> {
    let title = title.trim_end();
    let bracketed = match title.chars().last()? {
        ')' => Some(title.strip_suffix(')')?.rsplit_once('(')?),
        '）' => Some(title.strip_suffix('）')?.rsplit_once('（')?),
        ']' => Some(title.strip_suffix(']')?.rsplit_once('[')?),
        '】' => Some(title.strip_suffix('】')?.rsplit_once('【')?),
        _ => None,
    };
    if let Some((base, note)) = bracketed {
        return parse_note(base, note);
    }
    if let Some((base, note)) = title.rsplit_once(['-', '–', '—'])
        && let Some(parsed) = parse_note(base, note)
    {
        return Some(parsed);
    }

    // Without a delimiter, require a marker. A year alone can be the
    // whole song title or the last word of one.
    let lower = title.to_ascii_lowercase();
    let i = lower
        .rfind(" feat. ")
        .or_else(|| lower.rfind(" remaster"))?;
    parse_note(&title[..i], &title[i..])
}

fn parse_note<'a>(base: &'a str, note: &str) -> Option<TitleNote<'a>> {
    let base = base.trim_end().trim_end_matches(['-', '–', '—']).trim_end();
    let note = norm(note);
    if base.is_empty() || versioned(&note) {
        return None;
    }
    let remaster = note
        .split_whitespace()
        .any(|w| matches!(w, "remastered" | "remaster"))
        && note.split_whitespace().all(|w| {
            year(w)
                || matches!(
                    w,
                    "remaster" | "remastered" | "version" | "edition" | "digital" | "digitally"
                )
        });
    let extra = year(&note)
        || note == "edition"
        || note.ends_with(" edition")
        || note
            .strip_prefix("feat.")
            .is_some_and(|s| !s.trim().is_empty());
    // A year just outside the note can belong to either the title or
    // the remaster. Never use the intermediate prefix for auto-acceptance.
    if remaster
        && !note.split_whitespace().any(year)
        && let Some((short, last)) = base.rsplit_once(char::is_whitespace)
        && year(last)
        && !short.trim().is_empty()
    {
        return Some(TitleNote {
            base: short.trim_end(),
            with_year: Some(base),
            remaster,
        });
    }
    (remaster || extra).then_some(TitleNote {
        base,
        with_year: None,
        remaster,
    })
}

// Read version markers before punctuation folding. The key retains the
// complete description, including word boundaries and concert dates.
fn title_key(title: &str) -> (String, bool) {
    use unicode_general_category::get_general_category;

    let base = title_note(title)
        .filter(|note| note.remaster)
        .map_or(title, |note| note.base);
    if !base.chars().any(char::is_alphanumeric) {
        return (base.to_owned(), false);
    }
    let version = versioned(&norm(base));
    let separator =
        |c: char| c.is_whitespace() || get_general_category(c).abbreviation().starts_with('P');
    // ASCII tilde is a symbol, but also used as decoration at either end.
    let mut chars = base
        .trim_matches(|c| separator(c) || c == '~')
        .chars()
        .peekable();
    let mut key = String::new();
    let mut word = String::new();
    let mut space = false;
    let mut previous = None;
    while let Some(c) = chars.next() {
        let apostrophe = matches!(c, '\'' | '’' | '‘')
            && previous.is_some_and(char::is_alphabetic)
            && chars.peek().is_some_and(|next| next.is_alphabetic());
        previous = Some(c);
        if apostrophe {
            continue;
        }
        let symbol = get_general_category(c).abbreviation().starts_with('S');
        if separator(c) || symbol {
            // Fold words separately so compatibility normalization cannot
            // turn symbols such as ™ into letters.
            if !word.is_empty() {
                key.push_str(&norm(&word));
                word.clear();
            }
            if !symbol {
                space = !key.ends_with(credit::han_or_kana);
                continue;
            }
        }
        if space && !credit::han_or_kana(c) {
            key.push(' ');
        }
        space = false;
        if symbol {
            key.push(c);
        } else {
            word.push(c);
        }
    }
    key.push_str(&norm(&word));
    (key, version)
}

pub(super) fn search_titles(title: &str) -> impl Iterator<Item = &str> {
    title_note(title)
        .into_iter()
        .flat_map(|note| std::iter::once(note.base).chain(note.with_year))
}

// Retain the whole description: two concerts or mixes need not be the
// same recording just because they share the same marker.
fn version(name: &str) -> Option<String> {
    let folded = norm(name);
    versioned(&folded).then_some(folded)
}

fn noncover_version(name: &str) -> Option<String> {
    let folded = norm(name);
    other_versioned(&folded).then_some(folded)
}

fn cover_version(title: &str) -> bool {
    let folded = norm(title);
    cover::note(title).is_some()
        || title_note(title).is_some_and(|note| note.remaster)
        || other_versioned(&folded)
        || cover::cjk_word(&folded)
        || ["翻自", "原唱", "歌ってみた"]
            .iter()
            .any(|marker| title.contains(marker))
}

pub(super) fn versioned(name: &str) -> bool {
    other_versioned(name) || cover::album_word(name)
}

fn other_versioned(name: &str) -> bool {
    if [
        "伴奏",
        "现场",
        "纯音乐",
        "混音",
        "不插电",
        "演唱会",
        "ライブ",
        "カラオケ",
        "インスト",
        "リミックス",
        "オフボーカル",
    ]
    .iter()
    .any(|marker| name.contains(marker))
    {
        return true;
    }
    let mut previous = "";
    for word in name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if matches!(
            word,
            "live"
                | "remix"
                | "remixes"
                | "instrumental"
                | "karaoke"
                | "acoustic"
                | "unplugged"
                | "concert"
                | "demo"
                | "offvocal"
        ) || (previous == "off" && matches!(word, "vocal" | "vocals"))
        {
            return true;
        }
        previous = word;
    }
    false
}
fn album(a: Option<&str>) -> Option<String> {
    a.map(norm).filter(|s| !s.is_empty())
}

pub(super) fn rank(input: &Input, hits: Vec<LyricsHit>, search: bool) -> (Vec<Ranked>, bool) {
    let ranked = hits
        .into_iter()
        .filter_map(|h| Ranked::rank(input, h, search, None, None))
        .collect();
    finish(input, ranked)
}

pub(super) fn finish(input: &Input, mut ranked: Vec<Ranked>) -> (Vec<Ranked>, bool) {
    let track = &input.track;
    let variant = credit::variant(
        [
            (!track.title_from_file).then_some(track.title.as_str()),
            track.artist.as_deref(),
            track.album.as_deref(),
        ]
        .into_iter()
        .flatten(),
    );
    let cjk = credit::cjk(&track.title)
        || track.artist.as_deref().is_some_and(credit::cjk)
        || ranked
            .iter()
            .any(|r| r.eligible && credit::native(r.script));
    let key = |r: &Ranked, count: usize| {
        (
            Reverse(r.eligible),
            Reverse(if r.eligible { 0 } else { r.score }),
            Reverse(cjk && credit::native(r.script)),
            Reverse(r.eligible && r.timing() > Timing::Plain),
            Reverse(variant.is_some() && variant == r.variant),
            r.duration_step(),
            Reverse(r.timing()),
            Reverse(r.exact_album),
            Reverse(count),
            r.delta,
            Reverse(r.score),
            r.hit.id,
        )
    };
    // Build each group around the copy that will actually be previewed,
    // pinned or adopted. A weak hit cannot borrow automatic eligibility.
    ranked.sort_by_key(|r| {
        (
            Reverse(r.eligible),
            Reverse(r.timing()),
            r.duration_step(),
            key(r, 1),
        )
    });
    let mut seen = std::collections::HashSet::new();
    ranked.retain(|r| seen.insert(r.hit.id));
    let mut groups: Vec<Vec<Ranked>> = vec![];
    for item in ranked {
        if let Some(g) = groups.iter_mut().find(|g| {
            let shown = &g[0];
            // Keep both sides of a timing/duration tradeoff. Check all
            // timelines so plain text or small shifts cannot bridge versions.
            (item.timing() == Timing::Plain
                || shown.timing() == Timing::Plain
                || (shown.timing() >= item.timing()
                    && shown.duration_step() <= item.duration_step()))
                && g.iter().all(|r| r.same_version(&item))
        }) {
            g.push(item);
        } else {
            groups.push(vec![item]);
        }
    }
    // The strongest match determines list position only. Keep the shown
    // record's own score, reasons and provider ID for display and selection.
    groups.sort_by_key(|g| g.iter().map(|r| key(r, g.len())).min());
    let mut best = Vec::new();
    for mut group in groups {
        let mut winner = group.swap_remove(0);
        winner.ids.extend(group.iter().map(|r| r.hit.id));
        best.push(winner);
    }
    let mut accept = best.first().is_some_and(|r| r.eligible);
    if accept
        && best
            .iter()
            .any(|r| r.eligible && r.hit.lyrics.is_some() != best[0].hit.lyrics.is_some())
    {
        best[0].reasons.push("ambiguous".into());
        accept = false;
    }
    best.truncate(20);
    (best, accept)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input() -> Input {
        Input {
            plain: None,
            check: Default::default(),
            track: TrackInfo {
                title: "Paper".into(),
                artist: Some("A & B".into()),
                album: Some("Fold".into()),
                duration_ms: Some(182400),
                ..Default::default()
            },
            choice: Choice::default(),
            stamp: None,
            key: String::new(),
            r47_key: None,
            legacy_artist_keys: vec![],
            recording: None,
        }
    }
    fn hit(id: u64, delta: i64, text: &str) -> LyricsHit {
        LyricsHit {
            id,
            track: LyricsRequest {
                title: "Ｐａｐｅｒ".into(),
                artist: "a & b".into(),
                album: None,
                duration_ms: Some(182400u64.saturating_add_signed(delta)),
            },
            recording: None,
            synced_fallback: None,
            lyrics: parse_lyrics(text),
        }
    }
    #[test]
    fn exact_boundaries_in_both_directions() {
        for sign in [-1, 1] {
            for (ms, score) in [(2000, 90), (2001, 75), (5000, 75), (5001, 70)] {
                let (list, ok) = rank(&input(), vec![hit(1, ms * sign, "light")], false);
                assert_eq!(ok, ms == 2000);
                assert_eq!(list.len(), usize::from(ms <= 5000));
                let (manual, ok) = rank(&input(), vec![hit(1, ms * sign, "light")], true);
                assert_eq!(manual[0].score, score);
                assert!(!ok);
            }
        }
    }
    #[test]
    fn agreement_requires_full_credit_duration_and_version_but_allows_compilations() {
        for change in 0..4 {
            let mut h = hit(1, 0, "day");
            match change {
                0 => h.track.artist = "A".into(),
                1 => h.track.album = Some("Another".into()),
                2 => h.track.title.push_str(" (live)"),
                _ => h.track.duration_ms = None,
            }
            assert_eq!(rank(&input(), vec![h], false).1, change == 1);
        }
        let mut i = input();
        i.track.album = Some("Fold (live)".into());
        assert!(!rank(&i, vec![hit(1, 0, "day")], false).1);
        i.recording = Some("local".into());
        let mut h = hit(1, 0, "day");
        h.recording = Some("other".into());
        assert!(rank(&i, vec![h], true).0.is_empty());
    }
    #[test]
    fn one_sided_album_blocks_version_markers_but_not_ordinary_albums() {
        for name in [
            "伴奏版",
            "专辑现场版",
            "Live 版",
            "音乐会Live版",
            "現場",
            "MTV Unplugged",
            "Off Vocal Collection",
            "Off-Vocal",
            "Remixes",
            "Concert",
            "Demo",
            "cover",
            "翻唱",
            "カバー",
            "ライブ",
            "カラオケ",
            "acoustic",
            "instrumental",
            "伴奏",
            "Remix",
        ] {
            let mut local = input();
            local.track.album = Some(name.into());
            assert!(!rank(&local, vec![hit(1, 0, "day")], false).1, "{name}");
            let mut remote = hit(1, 0, "day");
            remote.track.album = local.track.album.take();
            assert!(!rank(&local, vec![remote], false).1, "{name}");
        }
        let (ranked, accept) = rank(&input(), vec![hit(1, 0, "day")], false);
        assert!(accept);
        assert_eq!(ranked[0].score, 90);
    }
    #[test]
    fn reject_different_concerts_and_demos() {
        let mut local = input();
        let mut other = hit(1, 0, "day");
        local.track.album = Some("Live at the square".into());
        other.track.album = Some("Live at the bay".into());
        assert!(!rank(&local, vec![other], false).1);
        let mut demo = hit(3, 0, "night");
        demo.track.title.push_str(" (demo)");
        assert!(!rank(&input(), vec![demo], false).1);
    }

    #[test]
    fn word_timing_beats_exact_album_within_a_duration_step() {
        for (delta, expected) in [(0, 1), (1000, 1), (1001, 2), (-2000, 2)] {
            let mut studio = hit(2, 0, "[00:01]day");
            studio.track.album = Some("Fold".into());
            let mut timed = hit(1, delta, "[00:01]<00:01>night <00:02>falls");
            timed.track.album = Some("Greatest Hits".into());
            let (ranked, ok) = rank(&input(), vec![studio, timed], false);
            assert!(ok);
            assert_eq!(ranked[0].hit.id, expected);
        }
        let mut studio = hit(3, 1000, "[00:01]day");
        studio.track.album = Some("Fold".into());
        let (rows, _) = rank(
            &input(),
            vec![studio, hit(1, 0, "[00:01]night"), hit(2, 0, "[00:01]night")],
            false,
        );
        assert_eq!(rows[0].hit.id, 3);
    }

    #[test]
    fn title_punctuation_is_optional_only_for_titles_with_letters_or_digits() {
        let accepts = |a: &str, b: &str| {
            let mut local = input();
            local.track.title = a.into();
            let mut remote = hit(1, 0, "tin moon");
            remote.track.title = b.into();
            rank(&local, vec![remote], false).1
        };
        for suffix in ["・・・", "･･･", "…", "...", ""] {
            assert!(accepts("ありがとう・・・", &format!("ありがとう{suffix}")));
        }
        for (a, b) in [
            ("~「ありがとう!!」〜", "ありがとう"),
            ("“Hello?!”", "Hello"),
            ("Part 1/2", "Part 1 2"),
            ("Now... Here", "Now Here"),
            ("Don't", "Dont"),
            ("Don’t", "Dont"),
            ("风 雨 A", "風雨A"),
            ("A か な B", "AかなB"),
            ("Song (Live 1/12)", "Song - Live 1.12"),
            ("…", "…"),
            ("Song! (2020 Remaster)", "Song"),
            ("Song (Live)", "Song - Live"),
        ] {
            assert!(accepts(a, b), "{a} / {b}");
        }
        for (a, b) in [
            ("Part 1/2", "Part 12"),
            ("Vol. 1.2", "Vol. 12"),
            ("Now Here", "Nowhere"),
            ("A + B™", "ab"),
            ("1 / 2", "12"),
            ("A+B", "AB"),
            ("♥2", "★2"),
            ("$2", "2"),
            ("A=B", "A B"),
            ("A™", "ATM"),
            ("Song (Live 1/12)", "Song (Live 11/2)"),
            ("…", "..."),
            ("!!!", "?"),
            ("!!!", "A"),
            ("Song (Live)", "Song"),
            ("Song (Live)", "SongLive"),
            ("Song (Live 2)", "Song (Live 3)"),
        ] {
            assert!(!accepts(a, b), "{a} / {b}");
        }
    }

    #[test]
    fn pick_between_texts_but_require_confirmation_for_instrumental_conflicts() {
        let mut h = hit(1, 0, "day");
        h.track.album = Some("Fold".into());
        assert!(!rank(&input(), vec![h, hit(2, 0, "")], false).1);
        let (groups, accept) = rank(&input(), vec![hit(1, 0, "day"), hit(2, 0, "night")], false);
        assert_eq!(groups.len(), 2);
        assert!(accept);
        let (groups, accept) = rank(
            &input(),
            vec![hit(1, 0, "day light"), hit(2, 1000, "[00:02]day   light")],
            false,
        );
        assert_eq!(groups.len(), 1);
        assert!(accept);
        assert_eq!(groups[0].hit.id, 2);
        let (groups, _) = rank(
            &input(),
            vec![hit(1, -2000, "day"), hit(2, 0, "day"), hit(3, 2000, "day")],
            false,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].hit.id, 2);
    }
    #[test]
    fn coverage_excludes_headers_and_credits_but_includes_untimed_singing() {
        let lyrics = parse_lyrics(concat!(
            "[00:00]作词：小河\n[00:01][Verse]\n[00:02]\n",
            "[00:03]<00:03>风<00:03.5>停\n[00:04]云来\n",
            "[00:05]<00:05>灯<00:05.5>亮",
        ))
        .unwrap();
        assert_eq!(lyrics.format, Format::EnhancedLrc);
        let lyrics = parse_lyrics("[00:01]<00:01>风<00:01.5>停\n[00:02]云来").unwrap();
        assert_eq!(lyrics.format, Format::Lrc);
        assert_eq!(lyrics.lines[0].words.len(), 2);
    }

    #[test]
    fn native_preference_uses_the_candidate_script_even_with_credits_or_parallel_romaji() {
        let roman = hit(1, 0, "[00:00]作词：青空\n[00:01]<00:01>asa <00:02>no mado");
        let parallel = hit(2, 0, "[00:01]朝の窓\n[00:01]asa no mado");
        let native = hit(3, 1800, "朝の窓\n星の海\nhello");
        let (ranked, accept) = rank(&input(), vec![roman, parallel, native], false);
        assert!(accept);
        assert_eq!(ranked[0].hit.id, 3);
        assert_eq!(ranked[0].script, LyricsScript::Kana);
        assert_eq!(ranked[1].script, LyricsScript::Latin);
        assert_eq!(ranked[2].script, LyricsScript::Mixed);

        let roman = hit(4, 0, "[00:01]雨\n[00:02]yu\n[00:03]feng");
        let han = hit(5, 2000, "风起\n雨停\n灯亮\nhello");
        let (ranked, accept) = rank(&input(), vec![roman, han], false);
        assert!(accept);
        assert_eq!(ranked[0].hit.id, 5);
        assert_eq!(ranked[0].script, LyricsScript::Han);
        assert_eq!(ranked[1].script, LyricsScript::Latin);
    }

    #[test]
    fn native_then_timed_then_duration_step_then_precision_then_consensus_then_distance() {
        let cases = [
            (
                vec![hit(1, 0, "[00:01]<00:01>a<00:02>sa"), hit(2, 0, "朝の音")],
                2,
            ),
            (
                vec![
                    hit(1, 0, "[00:01]米"),
                    hit(2, 1000, "[00:01]<00:01>麦<00:02>田"),
                ],
                2,
            ),
            (vec![hit(1, 0, "sun"), hit(2, 2000, "[00:01]moon")], 2),
            (
                vec![
                    hit(1, 0, "sun"),
                    hit(2, 1000, "moon light"),
                    hit(3, -900, "Moon, light!"),
                ],
                3,
            ),
            (vec![hit(1, 10, "sun"), hit(2, 5, "moon")], 2),
        ];
        for (hits, expected) in cases {
            let (ranked, accept) = rank(&input(), hits, false);
            assert!(accept);
            assert_eq!(ranked[0].hit.id, expected);
        }
    }

    #[test]
    fn duration_bins_apply_within_and_across_texts() {
        for text in ["lit glass", "quiet desk"] {
            for (ms, expected) in [(1000, 2), (1001, 1), (-2000, 1)] {
                let (rows, _) = rank(
                    &input(),
                    vec![
                        hit(1, 0, &format!("[00:01]{text}")),
                        hit(2, ms, "[00:01]<00:01>lit <00:02>glass"),
                    ],
                    false,
                );
                assert_eq!(rows[0].hit.id, expected);
            }
        }
    }

    #[test]
    fn variant_needs_clear_evidence_on_both_sides() {
        for (album, expected) in [
            ("風聲", 2),
            ("风声", 1),
            ("雨天", 1),
            ("风聲", 1),
            ("風の聲", 1),
        ] {
            let mut local = input();
            local.track.album = Some(album.into());
            let (rows, _) = rank(
                &local,
                vec![hit(1, 0, "[00:01]风吹灯"), hit(2, 2000, "[00:01]風吹燈")],
                false,
            );
            assert_eq!(rows[0].hit.id, expected, "{album}");
            assert_eq!(
                rows[0].hit.lyrics.as_ref().unwrap().lines[0].text,
                if expected == 2 {
                    "風吹燈"
                } else {
                    "风吹灯"
                }
            );
        }
        let mut local = input();
        local.track.album = Some("风声".into());
        let (rows, accept) = rank(
            &local,
            vec![hit(1, 0, "风吹灯"), hit(2, 2000, "[00:01]風吹燈")],
            false,
        );
        assert!(accept);
        assert_eq!(rows[0].hit.id, 2);

        let mut artist = input();
        artist.track.artist = Some("风声".into());
        let mut traditional = hit(1, 0, "[00:01]風吹燈");
        traditional.track.artist = "風聲".into();
        traditional.track.album = artist.track.album.clone();
        let mut simplified = hit(2, 2000, "[00:01]风吹灯");
        simplified.track.artist = "风声".into();
        let (rows, accept) = rank(&artist, vec![traditional, simplified], false);
        assert!(accept);
        assert_eq!(rows[0].hit.id, 2);

        let mut local = input();
        local.track.title = "灯".into();
        for other in ["燈", "灯の影", "风與雲", "山"] {
            let mut a = hit(1, 0, other);
            let mut b = hit(2, 0, "雨天");
            a.track.title = "燈".into();
            b.track.title = "灯".into();
            assert_eq!(rank(&local, vec![a, b], false).0[0].hit.id, 1);
        }
    }

    #[test]
    fn manual_duplicates_merge_before_limit_without_bridging_different_times() {
        let mut copies: Vec<_> = (1..=24)
            .map(|id| hit(id, 0, "[00:01]Sun!\n[00:04]in ink"))
            .collect();
        copies.push(hit(1, 0, "[00:01]Sun!\n[00:04]in ink"));
        let mut alias = hit(25, 0, "[00:02]sun\n[00:05]IN INK");
        alias.track.artist = "Solo".into();
        alias.track.album = Some("Other".into());
        copies.push(alias);
        copies.push(hit(26, 0, "[00:01]Sun\n[00:05.001]in ink"));
        copies.push(hit(27, 0, "Sun in ink"));
        copies.extend((28..=49).map(|id| hit(id, 0, &format!("new dawn {id}"))));
        let (rows, _) = rank(&input(), copies, true);
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].hit.id, 1);
        assert_eq!(rows[0].ids.len(), 26);
        assert!(rows[0].ids.contains(&25));
        assert_eq!(rows[1].ids, [26]);
    }

    #[test]
    fn merged_row_orders_by_strongest_match_but_selects_best_timing() {
        for search in [true, false] {
            for timed in ["[00:01]tin moon", "[00:01]<00:01>tin <00:02>moon"] {
                let mut plain = hit(1, 0, "tin moon");
                plain.track.album = Some("Fold".into());
                let other = hit(2, 0, "[00:01]<00:01>glass <00:02>sun");
                let better = hit(3, 1000, timed);
                let (rows, accepted) = rank(&input(), vec![plain, other, better], search);
                assert_eq!(accepted, !search);
                assert_eq!(rows.len(), 2);
                // Only manual ranking can use the plain copy's higher score
                // ahead of a timed match. For two word copies, group size wins.
                let merged = usize::from(!search && !timed.contains('<'));
                assert_eq!(rows[merged].hit.id, 3);
                assert_eq!(rows[merged].score, 90);
                assert_eq!(rows[merged].ids, [3, 1]);
            }
        }
    }

    #[test]
    fn better_timing_in_a_worse_duration_step_stays_selectable() {
        for search in [true, false] {
            for close in ["tin moon", "[00:01]tin moon"] {
                let mut worse = hit(2, 1001, "[00:01]<00:01>tin <00:02>moon");
                worse.track.album = Some("Fold".into());
                let (rows, _) = rank(&input(), vec![worse, hit(1, 1000, close)], search);
                if close == "tin moon" {
                    assert_eq!(rows.len(), 1);
                    assert_eq!(rows[0].hit.id, 2);
                    assert_eq!(rows[0].ids.len(), 2);
                } else {
                    assert_eq!(rows.len(), 2);
                    assert_eq!(rows[0].hit.id, if search { 2 } else { 1 });
                }
            }
        }
    }

    #[test]
    fn a_timed_artist_mismatch_cannot_borrow_automatic_acceptance() {
        for manual in [true, false] {
            let mut weak = hit(2, 0, "[00:01]tin moon");
            weak.track.artist = "Solo".into();
            let (rows, accepted) = rank(&input(), vec![hit(1, 0, "tin moon"), weak], manual);
            if manual {
                assert!(!accepted);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].hit.id, 2);
                assert!(rows[0].reasons.iter().any(|r| r == "artist_mismatch"));
            } else {
                assert!(accepted);
                assert_eq!(rows[0].hit.id, 1);
                assert_eq!(rows.len(), 1);
            }
        }
    }

    #[test]
    fn remaster_consumes_the_whole_year_in_both_directions() {
        let accepts = |a: &str, b: &str| {
            let mut local = input();
            local.track.title = a.into();
            let mut remote = hit(1, 0, "tin moon");
            remote.track.title = b.into();
            rank(&local, vec![remote], false).1
        };
        for title in [
            "Paper (2020 Remaster)",
            "Paper - Remastered 2020",
            "Paper 2020 Remaster",
            "Paper (2011 Remastered Version)",
            "Paper Remastered 2020",
            "Paper – 2020 Remaster",
            "Paper [Remaster 2020]",
            "Paper 2020 Remastered Version",
            "Paper 2020 - Remaster",
            "Paper 2020 (Remastered)",
        ] {
            assert_eq!(search_titles(title).next(), Some("Paper"), "{title}");
            assert!(
                accepts(title, "Paper") && accepts("Paper", title),
                "{title}"
            );
            for wrong in ["Paper 2020", "Paper 2011"] {
                assert!(!accepts(title, wrong) && !accepts(wrong, title), "{title}");
            }
        }
        assert_eq!(
            search_titles("Paper 2020 Remaster").collect::<Vec<_>>(),
            ["Paper", "Paper 2020"]
        );
        for title in ["1999", "Summer of 2020", "Paper 2020"] {
            assert_eq!(search_titles(title).next(), None);
            assert!(accepts(title, title));
        }
        assert!(!accepts("Summer of 2020", "Summer of"));
        assert!(!accepts("Summer of", "Summer of 2020"));
    }

    #[test]
    fn title_notes_preserve_version_and_credit_checks() {
        for note in [
            " (2020 Remaster)",
            " - Remastered 2020",
            " [Remastered]",
            "（2020）",
            " (Deluxe Edition)",
            " feat. Kite",
        ] {
            let title = format!("Paper{note}");
            assert_eq!(search_titles(&title).next(), Some("Paper"));
            let mut local = input();
            local.track.title = title.clone();
            assert_eq!(
                rank(&local, vec![hit(1, 0, "tin kite")], false).1,
                note.contains("Remaster")
            );
            let mut exact = hit(2, 0, "tin kite");
            exact.track.title = title;
            assert!(rank(&local, vec![exact], false).1);
        }
        for version in [
            "Live",
            "Cover",
            "Remix",
            "Instrumental",
            "Off Vocal",
            "Acoustic",
        ] {
            let mut local = input();
            local.track.title = format!("Paper ({version} Remastered 2020)");
            assert_eq!(search_titles(&local.track.title).next(), None);
            assert!(!rank(&local, vec![hit(1, 0, "tin kite")], false).1);
        }
    }
}
