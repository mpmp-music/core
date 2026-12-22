use super::*;

pub(super) fn cue_range(track: &TrackInfo) -> Option<(u64, u64)> {
    let cue = track.cue.as_ref()?;
    let start = cue.start_ms;
    let end = cue
        .end_ms
        .or_else(|| start.checked_add(track.duration_ms?))?;
    (end > start && end <= MAX_SAFE_INTEGER).then_some((start, end))
}

pub(super) fn project(lyrics: Lyrics, track: &TrackInfo, cached: bool) -> PlaybackLyrics {
    let online = lyrics.source == LyricsSource::Provider;
    let mut out = PlaybackLyrics {
        source: lyrics.source,
        provider: online.then(|| ID.into()),
        cached,
        format: lyrics.format,
        lines: lyrics.lines,
    };
    if online || out.format == LyricsFormat::Plain {
        return out;
    }
    if track.cue.is_none() {
        return out;
    }
    let Some((start, end)) =
        cue_range(track).filter(|_| out.lines.iter().all(|l| l.start_ms.is_some()))
    else {
        out.format = LyricsFormat::Plain;
        for l in &mut out.lines {
            l.start_ms = None;
            l.end_ms = None;
            l.words.clear();
        }
        return out;
    };
    window(&mut out.lines, |line| line.start_ms.unwrap(), start, end);
    out.lines
        .retain(|line| line.end_ms.is_none_or(|t| t > start));
    for line in &mut out.lines {
        line.start_ms = line.start_ms.map(|n| n.saturating_sub(start));
        line.end_ms = line.end_ms.map(|n| n.min(end).saturating_sub(start));
        window(&mut line.words, |word| word.start_ms, start, end);
        for w in &mut line.words {
            w.start_ms = w.start_ms.saturating_sub(start);
        }
    }
    out
}
fn window<T>(items: &mut Vec<T>, time: impl Fn(&T) -> u64, start: u64, end: u64) {
    let before = items.iter().rposition(|v| time(v) < start);
    let mut i = 0;
    items.retain(|v| {
        let keep = Some(i) == before || (start..end).contains(&time(v));
        i += 1;
        keep
    });
}
pub(super) fn delay(lyrics: &mut PlaybackLyrics, ms: i32, duration: Option<u64>) {
    let shift = |n: u64| n.saturating_add_signed(i64::from(ms)).min(MAX_SAFE_INTEGER);
    let limit = duration.filter(|&d| d > 0).unwrap_or(MAX_SAFE_INTEGER);
    for l in &mut lyrics.lines {
        l.start_ms = l.start_ms.map(shift);
        l.end_ms = l.end_ms.map(|t| shift(t).min(limit));
        for w in &mut l.words {
            w.start_ms = shift(w.start_ms).min(l.end_ms.unwrap_or(limit));
        }
    }
    if let Some(end) = duration.filter(|&d| d > 0) {
        lyrics.lines.retain(|l| l.start_ms.is_none_or(|t| t < end));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local() -> Lyrics {
        let text = concat!(
            "[offset:+200]\n[00:03]Past\n",
            "[00:59]<00:58>Wind <00:59>comes <01:01>in<01:02.500>\n",
            "[01:05]Wheel\n[01:05]纸轮\n[01:10.20]End",
        );
        let mut l = lyrics_info(parse_lyrics(text).unwrap());
        l.source = LyricsSource::Embedded;
        l
    }
    #[test]
    fn cue_applies_file_offset_then_window_then_delay_to_words_and_lines() {
        let track = TrackInfo {
            cue: Some(TrackCue {
                start_ms: 60000,
                end_ms: Some(70000),
                ..Default::default()
            }),
            duration_ms: Some(10000),
            ..Default::default()
        };
        let mut projected = project(local(), &track, false);
        delay(&mut projected, 300, track.duration_ms);
        assert_eq!(projected.lines.len(), 2);
        assert_eq!(projected.lines[0].start_ms, Some(300));
        assert_eq!(projected.lines[0].end_ms, Some(2600));
        assert_eq!(
            projected.lines[0]
                .words
                .iter()
                .map(|w| w.start_ms)
                .collect::<Vec<_>>(),
            [300, 1100]
        );
        assert_eq!(projected.lines[1].start_ms, Some(5100));
        assert_eq!(projected.lines[1].translation.as_deref(), Some("纸轮"));
        let mut projected = project(local(), &track, false);
        delay(&mut projected, -10000, track.duration_ms);
        assert_eq!(projected.lines.len(), 2);
        assert!(projected.lines.iter().all(|l| l.start_ms == Some(0)));
        let mut online = local();
        online.source = LyricsSource::Provider;
        assert_eq!(project(online, &track, true).lines[0].start_ms, Some(2800));
    }
    #[test]
    fn completed_cue_lead_in_is_dropped_and_delayed_words_stop_at_the_line_end() {
        let text = "[00:05]gone<00:09.9>\n[00:18]<00:18>stay <00:19.7>here<00:19.9>";
        let mut lyrics = lyrics_info(parse_lyrics(text).unwrap());
        lyrics.source = LyricsSource::Embedded;
        let track = TrackInfo {
            cue: Some(TrackCue {
                start_ms: 10_000,
                end_ms: Some(20_000),
                ..Default::default()
            }),
            duration_ms: Some(10_000),
            ..Default::default()
        };
        let mut projected = project(lyrics, &track, false);
        delay(&mut projected, 500, track.duration_ms);
        assert_eq!(projected.lines.len(), 1);
        let line = &projected.lines[0];
        assert_eq!(line.text, "stay here");
        assert_eq!(line.start_ms, Some(8500));
        assert_eq!(line.words[1].start_ms, 10_000);
        assert_eq!(line.end_ms, Some(10_000));
    }

    #[test]
    fn unreliable_cue_degrades_to_untimed_text() {
        let t = TrackInfo {
            cue: Some(Default::default()),
            ..Default::default()
        };
        let result = project(local(), &t, false);
        assert_eq!(result.format, LyricsFormat::Plain);
        assert!(
            result
                .lines
                .iter()
                .all(|l| l.start_ms.is_none() && l.end_ms.is_none() && l.words.is_empty())
        );
    }
}
