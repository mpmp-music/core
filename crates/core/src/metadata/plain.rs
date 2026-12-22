//! Private comparison text. Neither this nor the fingerprint is a provider term.
use super::{HAN, TrackInfo, playback, sung};
use mpmp_library::{Lyrics, LyricsFormat, metadata::local_fingerprint};
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

const MAX_BYTES: usize = 64 * 1024;
const MAX_CHARS: usize = 6000;
const MAX_GAP: usize = 7;

pub(super) struct Plain {
    pub fingerprint: [u8; 32],
    headers: Headers,
    words: Words,
}

impl Plain {
    pub fn from_local(lyrics: &Lyrics, track: &TrackInfo) -> Option<Self> {
        if lyrics.format != LyricsFormat::Plain
            && (track.cue.is_none() || playback::cue_range(track).is_some())
        {
            return None;
        }
        let headers = Headers::new(track);
        let words = Words::read(lyrics, &headers)?;
        let body = words.body().iter().collect::<String>();
        if [
            "instrumental",
            "instrumentalversion",
            "music",
            "纯音乐",
            "純音樂",
            "纯音乐请欣赏",
            "純音樂請欣賞",
            "此歌曲为没有填词的纯音乐",
            "此歌曲為沒有填詞的純音樂",
            "伴奏",
            "无歌词",
            "無歌詞",
            "nolyrics",
        ]
        .iter()
        .any(|marker| body.trim_start_matches(*marker).is_empty())
        {
            return None;
        }
        Some(Self {
            fingerprint: local_fingerprint(lyrics),
            headers,
            words,
        })
    }

    pub fn accepts(&self, online: &Lyrics) -> bool {
        online.format != LyricsFormat::Plain
            && Words::read(online, &self.headers).is_some_and(|other| self.words.matches(&other))
    }
}

fn letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .map(|c| if c == '妳' { '你' } else { c })
}

// Fold Han only for the track labels. Never transliterate the sung text.
struct Headers([String; 4]);

impl Headers {
    fn new(track: &TrackInfo) -> Self {
        let label = |s: &str| {
            if s.len() > 1024 {
                return String::new();
            }
            Self::key(&s.nfkc().collect::<String>())
        };
        let title = label(&track.title);
        let artist = label(track.artist.as_deref().unwrap_or_default());
        Self([
            format!("{title}{artist}"),
            format!("{artist}{title}"),
            title,
            artist,
        ])
    }

    fn key(s: &str) -> String {
        letters(s)
            .map(|c| {
                if c.is_ascii() {
                    c
                } else {
                    *HAN.0.get(&c).unwrap_or(&c)
                }
            })
            .collect()
    }

    fn contains(&self, line: &str) -> bool {
        let label = Self::key(line);
        self.0.contains(&label)
            || line
                .trim_end()
                .strip_suffix(')')
                .and_then(|s| s.rsplit_once('('))
                .is_some_and(|(main, _)| self.0[..2].contains(&Self::key(main)))
    }
}

// Broader production credits only at the edges of a lyric. Keep the shared
// definition of sung lines for timing coverage and excerpts unchanged.
fn credit(line: &str) -> bool {
    let Some((label, _)) = line.split_once(':') else {
        return false;
    };
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "混音"
            | "混音工程"
            | "混音师"
            | "混音師"
            | "录音"
            | "錄音"
            | "录音师"
            | "錄音師"
            | "录音工程"
            | "錄音工程"
            | "录音助理"
            | "錄音助理"
            | "监制"
            | "監製"
            | "母带"
            | "母帶"
            | "和声"
            | "和聲"
            | "合声"
            | "合聲"
            | "合声编写"
            | "合聲編寫"
            | "吉他"
            | "贝斯"
            | "貝斯"
            | "鼓"
            | "op"
            | "sp"
            | "op/sp"
            | "producer"
            | "produced by"
            | "arranger"
            | "mixed by"
            | "recorded by"
    )
}

struct Words {
    full: Vec<char>,
    header: usize,
}

impl Words {
    fn read(lyrics: &Lyrics, headers: &Headers) -> Option<Self> {
        if lyrics.raw.len() > MAX_BYTES || lyrics.lines.len() > 4096 {
            return None;
        }
        let mut bytes = MAX_BYTES;
        let mut full = Vec::new();
        let mut header = 0;
        let mut end = 0;
        for line in &lyrics.lines {
            for text in std::iter::once(line.text.as_str())
                .chain(line.translation.iter().flat_map(|t| t.lines()))
            {
                bytes = bytes.checked_sub(text.len())?;
                let normalized: String = text.nfkc().collect();
                if !sung(&normalized) {
                    continue;
                }
                let production = credit(&normalized);
                if production && end == header {
                    continue;
                }
                let start = full.len();
                for c in letters(&normalized) {
                    if full.len() == MAX_CHARS {
                        return None;
                    }
                    full.push(c);
                }
                if !production && full.len() > start {
                    end = full.len();
                    if start == 0 && headers.contains(&normalized) {
                        header = end;
                    }
                }
            }
        }
        full.truncate(end);
        // A title can itself be the entire song.
        if header == end {
            header = 0;
        }
        (!full.is_empty()).then_some(Self { full, header })
    }

    fn body(&self) -> &[char] {
        &self.full[self.header..]
    }

    // Keep a shared opening even when it occupies a line of its own on
    // just one side. A duplicated title can precede a sung title.
    fn aligned(&self, other: &Self) -> &[char] {
        let header = &self.full[..self.header];
        if other.body().starts_with(header)
            || (other.header == 0 || other.header == self.header)
                && other.full.strip_prefix(header).is_some_and(|rest| {
                    !self.body().starts_with(header) || rest.starts_with(header)
                })
        {
            &self.full
        } else {
            self.body()
        }
    }

    fn matches(&self, other: &Self) -> bool {
        let (a, b) = (self.aligned(other), other.aligned(self));
        if self.full == other.full {
            return true;
        }
        // Even a minimum-cost alignment can split one long insertion
        // into small gaps by matching letters inside the inserted text.
        if missing_passage(a, b) {
            return false;
        }
        if close(a, b) {
            return true;
        }
        if a.len().max(b.len()) < 20 {
            return false;
        }
        let (short_a, short_b) = (reduced(a), reduced(b));
        (short_a.len() != a.len() || short_b.len() != b.len()) && close(&short_a, &short_b)
    }
}

// If everything outside a single gap matches exactly, we know where
// the extra passage is. Require a repeat of that passage as a whole.
// Otherwise small windows from different verses can hide a missing line.
fn missing_passage(a: &[char], b: &[char]) -> bool {
    let (a, b) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let n = b.len() - a.len();
    if n <= MAX_GAP / 2 {
        return false;
    }
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    if a[prefix..] != b[prefix + n..] {
        return false;
    }
    // A shared boundary can slide to either end of the repeated words.
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let shorter: String = a.iter().collect();
    [prefix, a.len() - suffix].into_iter().all(|start| {
        let gap: String = b[start..start + n].iter().collect();
        // Multiple identical choruses (or a prolonged hum) may be missing.
        // The first recurrence in the doubled string gives the period.
        let skip = gap.chars().next().unwrap().len_utf8();
        let period = skip + gap.repeat(2)[skip..].find(&gap).unwrap();
        let unit = &gap[..period];
        unit.chars().map(weight).sum::<usize>() > MAX_GAP && !shorter.contains(unit)
    })
}

// Approximate syllable density. Allow a short interjection in either script.
fn weight(c: char) -> usize {
    if matches!(c as u32, 0x3040..=0x30ff | 0x31f0..=0x31ff | 0x3400..=0x9fff |
        0xac00..=0xd7af | 0xf900..=0xfaff | 0x20000..=0x323af)
    {
        2
    } else {
        1
    }
}

// Drop the union of windows with an earlier, non-overlapping occurrence.
// Windows have 4–7 characters. No line boundaries or pairwise substring search.
fn reduced(text: &[char]) -> Vec<char> {
    let mut first = HashMap::new();
    let mut out = Vec::new();
    let mut kept = 0;
    for start in 0..text.len() {
        let mut end = start;
        let mut size = 0;
        while size < MAX_GAP && end < text.len() {
            size += weight(text[end]);
            end += 1;
        }
        if size < MAX_GAP {
            break;
        }
        if *first.entry(&text[start..end]).or_insert(end) <= start {
            if kept < start {
                out.extend_from_slice(&text[kept..start]);
            }
            kept = end;
        }
    }
    out.extend_from_slice(&text[kept..]);
    // Keep ordinary doubled letters, shorten sustained sounds.
    let mut run = 0;
    let mut last = None;
    out.retain(|&c| {
        run = if last == Some(c) { run + 1 } else { 1 };
        last = Some(c);
        run <= 2
    });
    out
}

fn close(a: &[char], b: &[char]) -> bool {
    if a == b {
        return true;
    }
    let limit = a.len().max(b.len()) / 20;
    limit > 0 && distance(a, b, limit).is_some_and(|(_, gap)| gap <= MAX_GAP)
}

// Levenshtein with a canonical orientation to break alignment ties symmetrically.
// A path with d net insertions can afford at most (limit - d)/2 deletions.
// Store two cost rows and one traceback byte per visited cell.
fn distance(a: &[char], b: &[char], limit: usize) -> Option<(usize, usize)> {
    let (a, b) = if (a.len(), a) <= (b.len(), b) {
        (a, b)
    } else {
        (b, a)
    };
    let delta = b.len() - a.len();
    let left = limit.checked_sub(delta)? / 2;
    let right = left + delta;
    let width = left + right + 1;
    #[derive(Clone, Copy, PartialEq)]
    enum Step {
        Both,
        OnlyA,
        OnlyB,
    }
    let at = |i: usize, j: usize| i * width + (j + left - i);
    let mut trace = vec![Step::Both; (a.len() + 1) * width];
    let mut prev: Vec<_> = (0..=b.len()).collect();
    let mut row = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        let start = i.saturating_sub(left).max(1);
        let end = (i + right).min(b.len());
        row[start - 1] = if i <= left { i } else { limit + 1 };
        if end == i + right {
            prev[end] = limit + 1;
        }
        let mut best = limit + 1;
        for j in start..=end {
            let diagonal = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let cost = diagonal.min(1 + prev[j].min(row[j - 1]));
            row[j] = cost;
            best = best.min(cost);
            trace[at(i, j)] = if cost == diagonal {
                Step::Both
            } else if cost == prev[j] + 1 {
                Step::OnlyA
            } else {
                Step::OnlyB
            };
        }
        if best > limit && i > left {
            return None;
        }
        std::mem::swap(&mut row, &mut prev);
    }
    let edits = prev[b.len()];
    if edits > limit {
        return None;
    }
    // Between exact matches count the unmatched material on each side
    // separately, including substitutions. A long replacement also fails.
    let (mut i, mut j) = (a.len(), b.len());
    let (mut x, mut y, mut longest) = (0, 0, 0);
    while i != 0 || j != 0 {
        let step = if i == 0 {
            Step::OnlyB
        } else if j == 0 {
            Step::OnlyA
        } else {
            trace[at(i, j)]
        };
        if step == Step::Both && a[i - 1] == b[j - 1] {
            x = 0;
            y = 0;
        } else {
            if step != Step::OnlyB {
                x += weight(a[i - 1]);
            }
            if step != Step::OnlyA {
                y += weight(b[j - 1]);
            }
            longest = longest.max(x).max(y);
        }
        i -= usize::from(step != Step::OnlyB);
        j -= usize::from(step != Step::OnlyA);
    }
    Some((edits, longest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::TrackCue;
    use mpmp_library::metadata::parse_lyrics;

    fn compare(a: &str, b: &str) -> bool {
        compare_track(a, b, &TrackInfo::default())
    }

    fn compare_track(a: &str, b: &str, track: &TrackInfo) -> bool {
        let headers = Headers::new(track);
        let words = |s: &str| Words::read(&parse_lyrics(s).unwrap(), &headers).unwrap();
        let (a, b) = (words(a), words(b));
        let result = a.matches(&b);
        assert_eq!(result, b.matches(&a));
        result
    }

    #[test]
    fn five_percent_inclusive_with_no_fixed_edit_cap() {
        let line = "sunlitpathsunderblue";
        assert_eq!(line.len(), 20);
        assert!(!compare("aa", "aaaa"));
        assert!(compare(line, "sunlitpathsunderbluu"));
        assert!(!compare("sunlitpathsunderblu", "sunlitpathsunderbla"));
        assert!(!compare(line, "sunlitpathsunderblaz"));
        let long = line.repeat(20);
        let variant = "sunlitpathsunderbluu".repeat(20);
        assert!(compare(&long, &variant));
        // Distinct material so the second pass cannot erase excess edits.
        let a: String = (0..400)
            .map(|i| char::from_u32(0x4e00 + i).unwrap())
            .collect();
        let variant = |n| {
            a.chars()
                .enumerate()
                .map(|(i, c)| if i % 19 == 0 && i / 19 < n { '光' } else { c })
                .collect::<String>()
        };
        assert!(compare(&a, &variant(20)));
        assert!(!compare(&a, &variant(21)));
    }

    #[test]
    fn gap_guard_catches_short_missing_verses_even_in_long_text() {
        let base = "Our yellow sails return to sea\n".repeat(40);
        for extra in ["yeah", "ah", "bluefin", "噢呀呀"] {
            assert!(compare(&base, &format!("{base}{extra}")));
        }
        for extra in ["Ice melts", "星落山间", "ひかるよ", "灯glows灯"] {
            assert!(!compare(&base, &format!("{base}{extra}")));
        }
        // An optimal alignment can match "signal" inside the extra
        // phrase and leave two gaps of seven and four letters.
        assert!(!compare(
            &format!("{base}Signal"),
            &format!("{base}Signal\nI signal back")
        ));
        let changed = format!("Ice melts\n{base}");
        assert!(!compare(&base, &changed));
        assert!(!compare(
            &format!("{base}山路入云"),
            &format!("{base}船停湖畔")
        ));
    }

    #[test]
    fn repeats_and_typing_variations_are_independent_of_line_breaks() {
        let single = "The gate hums\ncarry me back to the moon\nRain comes";
        let repeat =
            "The gate hums carry me\nback to the moon Rain comes carry\nme back to the moon";
        assert!(compare(single, repeat));
        assert!(compare(single, &repeat.replace('\n', "")));
        let verse = "Beyond the glass a small blue engine sings\n".repeat(8);
        assert!(compare(
            &verse,
            &verse
                .replace("sings", "sin's")
                .replace("engine", "en\ngine")
        ));
        let outro = format!("{verse}Between two hills the last green light fades");
        assert!(compare(
            &outro,
            &format!("{outro}mm, mm, mm, mm, mm, mm, mm")
        ));
        assert!(compare(
            single,
            &format!("{single}{}", "carry me back to the moon".repeat(3))
        ));
    }

    #[test]
    fn headers_and_edge_credits_do_not_hide_sung_titles_or_change_excerpts() {
        let track = TrackInfo {
            title: "蓝色渡口".into(),
            artist: Some("小云".into()),
            ..Default::default()
        };
        let song = "窗前的风\n送来一叶舟";
        for label in [
            "蓝色渡口",
            "小云",
            "蓝色渡口 - 小云",
            "小云 / 蓝色渡口",
            "藍色渡口 - 小雲 (Cloud)",
        ] {
            let file = format!(
                "{label}\n作词 : 双星\n编曲：远山\n制作人 : 海\n录音：平\n混音：晚风\n{song}\n监制: 一\nOP/SP : 浪\nProducer: Pine"
            );
            assert!(compare_track(&file, song, &track));
        }
        assert!(compare_track(
            &format!("蓝色渡口 - 小云\n{song}"),
            &format!("蓝色渡口\n{song}"),
            &track
        ));
        assert!(sung("Producer: Pine"));
        assert!(!compare_track(
            song,
            "窗前的风\n混音：这是歌词\n送来一叶舟",
            &track
        ));
        assert!(compare_track(
            "蓝色渡口\n窗前的风",
            "蓝色渡口窗前的风",
            &track
        ));
        assert!(compare_track(
            "蓝色渡口\n蓝色渡口\n窗前的风",
            "蓝色渡口\n窗前的风",
            &track
        ));
        assert!(compare_track("蓝色渡口", "蓝色渡口", &track));
        let instrumental = parse_lyrics("蓝色渡口 - 小云\n录音: 松\n纯音乐").unwrap();
        assert!(Plain::from_local(&instrumental, &track).is_none());
        let repeated = parse_lyrics("纯音乐\n纯音乐").unwrap();
        assert!(Plain::from_local(&repeated, &track).is_none());
    }

    #[test]
    fn one_gap_cannot_be_assembled_from_fragments_of_other_verses() {
        let verse = "Paint the sky in indigo\nThe night train waits by the sea\n";
        assert!(!compare(verse, &format!("{verse}Paint the sky by the sea")));
        assert!(compare(verse, &format!("{verse}Paint the sky in indigo")));
    }

    #[test]
    fn spelling_variants_are_not_a_script_veto_or_a_transliteration() {
        assert!(compare("妳和你", "你和妳"));
        assert!(!compare("她和他", "他和她"));
        let same = "一二三四五六七八九十".repeat(4);
        assert!(compare(&format!("{same}著"), &format!("{same}着")));
        assert!(compare(&format!("{same}空"), &format!("{same}そら")));
        assert!(!compare("风吹过纸鸢飞向远处", "風吹過紙鳶飛向遠處"));
    }

    #[test]
    fn worst_case_band_stays_bounded() {
        let a = vec!['x'; MAX_CHARS];
        let mut b = a.clone();
        let limit = MAX_CHARS / 20;
        for c in b.iter_mut().step_by(20) {
            *c = 'y';
        }
        assert_eq!(distance(&a, &b, limit), Some((limit, 1)));
        assert!((a.len() + 1) * (limit + 1) < 1_810_000);
        b[1] = 'y';
        assert_eq!(distance(&a, &b, limit), None);
    }

    #[test]
    fn words_ignore_formatting_and_repeated_sections_but_keep_verses_and_scripts() {
        let song =
            "作詞：墨\n[Verse 1]\nＷＩＮＤ, rustles!\n\nｶﾞﾗｽ\n[Chorus]\nSail home\nSilver lake";
        assert!(compare(
            song,
            "[00:01]Lyrics by: Cloud\n[00:02]Wind rustles\n[00:03]ガラス\n[00:04][00:08]Sail home\n[00:06]Silver lake"
        ));
        assert!(compare("A silver\nledge", "a silverledge"));
        assert!(!compare(song, "Wind rustles\nガラス\nSail home"));
        assert!(!compare(
            song,
            "Wind rustles\nガラス\nSail home\n归航\nSilver lake\n银湖"
        ));
        assert!(!compare("Clouds rise", "[00:01]Clouds rise\n[00:01]云起"));
        assert!(!compare("くものそで", "kumo no sode"));
        let chorus = "Our yellow sails return to sea\n".repeat(100);
        assert!(!compare(&chorus, &format!("{chorus}Ice melts")));
    }

    #[test]
    fn oversized_lyrics_are_kept_without_comparing_prefixes() {
        let mut l = parse_lyrics("River").unwrap();
        l.raw = "x".repeat(1 << 20);
        assert!(Words::read(&l, &Headers::new(&TrackInfo::default())).is_none());
        l.raw = "River".into();
        l.lines[0].text = "a".repeat(MAX_CHARS + 1);
        assert!(Words::read(&l, &Headers::new(&TrackInfo::default())).is_none());
    }

    #[test]
    fn unreliable_cue_uses_the_same_plain_fallback_as_playback() {
        let lyrics = parse_lyrics("[00:02]A bright noon").unwrap();
        let mut track = TrackInfo {
            cue: Some(TrackCue {
                start_ms: 6000,
                end_ms: Some(4000),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(Plain::from_local(&lyrics, &track).unwrap().accepts(&lyrics));
        track.cue.as_mut().unwrap().end_ms = Some(7000);
        assert!(Plain::from_local(&lyrics, &track).is_none());
    }
}
