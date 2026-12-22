use rusqlite::{Connection, params};

use crate::{WorkGrouping, text::normalize};

// The entries use the same normalized spelling as genre_norm.
const CLASSICAL_GENRES: &[&str] = &[
    "classical",
    "klassik",
    "classique",
    "classica",
    "clasica",
    "clasico",
    "古典",
    "クラシック",
    "클래식",
    "고전 음악",
    "классика",
    "классическая",
    "κλασικη",
    "opera",
    "oper",
    "chamber",
    "orchestral",
    "baroque",
    "symphony",
    "concerto",
    "choral",
];

fn classical_genre(genre: &str) -> bool {
    CLASSICAL_GENRES.iter().any(|word| {
        if word.is_ascii() {
            genre.match_indices(word).any(|(start, _)| {
                let end = start + word.len();
                !genre[..start].ends_with(char::is_alphanumeric)
                    && !genre[end..].starts_with(char::is_alphanumeric)
            })
        } else {
            genre.contains(word)
        }
    })
}

#[derive(Default)]
struct Track {
    id: i64,
    disc: u32,
    title: String,
    genre: String,
    composer: Option<String>,
    album_artist: Option<String>,
    tagged_work: Option<String>,
    tagged_movement: Option<String>,
    id3_work: Option<String>,
    show_movement: bool,
    has_work: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Work {
    name: String,
    movement: Option<String>,
    source: &'static str,
}

struct Segment<'a> {
    text: &'a str,
    end: usize,
    remainder: &'a str,
}

fn segments(title: &str) -> Vec<Segment<'_>> {
    let mut segments = Vec::new();
    let mut rest = title;
    let mut start = 0;
    while let Some((at, delimiter)) = [": ", " - ", " – ", " — "]
        .into_iter()
        .filter_map(|separator| rest.find(separator).map(|pos| (pos, separator)))
        .min_by_key(|&(pos, _)| pos)
    {
        let (part, tail) = rest.split_at(at);
        rest = &tail[delimiter.len()..];
        segments.push(Segment {
            text: part.trim(),
            end: start + at,
            remainder: rest.trim(),
        });
        start += at + delimiter.len();
    }
    segments.push(Segment {
        text: rest.trim(),
        end: title.len(),
        remainder: "",
    });
    segments
}

fn movement_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    let roman =
        |number: &str| !number.is_empty() && number.bytes().all(|c| b"ivxlcdm".contains(&c));
    let number = |word: &str| {
        let number = word.trim_end_matches(['.', ':', ')', ',']);
        roman(number) || (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
    };
    let mut words = lower.split_whitespace();
    let first = words.next().unwrap_or("");
    first
        .split_once('.')
        .is_some_and(|(prefix, _)| roman(prefix))
        || (matches!(first, "no." | "nr." | "n°" | "nº" | "act" | "akt" | "part")
            && words.next().is_some_and(number))
        || ["n°", "nº", "№"].iter().any(|prefix| {
            lower
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        })
        || (first.starts_with('(')
            && first.as_bytes().get(1).is_some_and(u8::is_ascii_lowercase)
            && first.as_bytes().get(2) == Some(&b')'))
        || lower.strip_prefix('第').is_some_and(|rest| {
            let digits =
                |c: char| c.is_ascii_digit() || "〇零一二三四五六七八九十百两壹贰叁".contains(c);
            rest.starts_with(digits) && rest.trim_start_matches(digits).starts_with("乐章")
        })
}

struct Title<'a> {
    text: &'a str,
    parts: Vec<Segment<'a>>,
    start: usize,
}

impl<'a> Title<'a> {
    fn new(track: &'a Track) -> Self {
        let text = track.title.trim();
        let mut parts = segments(text);
        let mut start = 0;
        if parts.len() > 1 {
            let prefix = normalize(parts[0].text);
            if !prefix.is_empty()
                && [track.composer.as_deref(), track.album_artist.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|name| normalize(name) == prefix)
            {
                let remainder = parts.remove(0).remainder;
                start = remainder.as_ptr() as usize - text.as_ptr() as usize;
            }
        }
        Self { text, parts, start }
    }

    fn prefix(&self, boundary: usize) -> Option<&'a str> {
        let part = self.parts.get(boundary)?;
        (!part.remainder.is_empty()).then(|| self.text[self.start..part.end].trim())
    }

    fn tag_movement(&self, work: &str) -> Option<String> {
        let wanted = normalize(work);
        self.parts
            .iter()
            .enumerate()
            .find_map(|(i, part)| {
                (normalize(self.prefix(i)?) == wanted).then(|| part.remainder.to_owned())
            })
            .or_else(|| {
                (!self.text.is_empty() && normalize(self.text) != wanted)
                    .then(|| self.text.to_owned())
            })
    }
}

fn infer(tracks: &[Track], mode: WorkGrouping) -> Vec<Option<Work>> {
    let mut out: Vec<_> = (0..tracks.len()).map(|_| None).collect();
    if mode == WorkGrouping::Off
        || (mode == WorkGrouping::Auto
            && !tracks.iter().any(|track| {
                track.tagged_work.is_some() || track.show_movement || classical_genre(&track.genre)
            }))
    {
        return out;
    }
    let titles: Vec<_> = tracks.iter().map(Title::new).collect();
    let id3_matches = |a: &Track, b: &Track| {
        a.disc == b.disc
            && a.id3_work
                .as_ref()
                .zip(b.id3_work.as_ref())
                .is_some_and(|(a, b)| normalize(a) == normalize(b))
    };
    for (i, track) in tracks.iter().enumerate() {
        let id3_work = track.id3_work.as_ref().filter(|_| {
            (i > 0 && id3_matches(track, &tracks[i - 1]))
                || tracks
                    .get(i + 1)
                    .is_some_and(|next| id3_matches(track, next))
        });
        if let Some(name) = track.tagged_work.as_ref().or(id3_work) {
            out[i] = Some(Work {
                name: name.clone(),
                movement: track
                    .tagged_movement
                    .clone()
                    .or_else(|| titles[i].tag_movement(name)),
                source: "tag",
            });
        }
    }

    let mut begin = 0;
    while begin < tracks.len() {
        let Some(first) = titles[begin]
            .prefix(0)
            .map(normalize)
            .filter(|s| !s.is_empty())
        else {
            begin += 1;
            continue;
        };
        if out[begin].is_some() {
            begin += 1;
            continue;
        }
        let mut end = begin + 1;
        while end < tracks.len()
            && tracks[end].disc == tracks[begin].disc
            && out[end].is_none()
            && titles[end].prefix(0).is_some_and(|p| normalize(p) == first)
        {
            end += 1;
        }
        if end - begin >= 2 {
            let run = &titles[begin..end];
            let boundary = run
                .iter()
                .filter_map(|title| {
                    title
                        .parts
                        .iter()
                        .position(|part| movement_marker(part.remainder))
                })
                .min()
                .unwrap_or(0);
            let mut start = begin;
            while start < end {
                let Some(name) = titles[start].prefix(boundary) else {
                    start += 1;
                    continue;
                };
                let group_key = normalize(name);
                let mut next = start + 1;
                while next < end
                    && titles[next]
                        .prefix(boundary)
                        .is_some_and(|prefix| normalize(prefix) == group_key)
                {
                    next += 1;
                }
                if next - start >= 2 {
                    for i in start..next {
                        out[i] = Some(Work {
                            name: name.to_owned(),
                            movement: tracks[i]
                                .tagged_movement
                                .clone()
                                .or_else(|| Some(titles[i].parts[boundary].remainder.to_owned())),
                            source: "inferred",
                        });
                    }
                }
                start = next;
            }
        }
        begin = end;
    }
    out
}

/// Called in the same writer transaction as the dirty albums' summary refresh.
pub(crate) fn refresh(conn: &Connection) -> rusqlite::Result<()> {
    let mut albums = conn.prepare(
        "SELECT a.album_key, COALESCE(s.work_grouping, 'auto')
         FROM albums a LEFT JOIN album_settings s USING (album_key)
         WHERE a.album_key IN (SELECT album_key FROM dirty_albums)",
    )?;
    let mut tracks = conn.prepare(
        "SELECT id, COALESCE(disc_no, 1), COALESCE(title, ''), genre_norm, composer,
                album_group_artist, tagged_work, tagged_movement, id3_work, show_movement, work IS NOT NULL
         FROM tracks WHERE album_key=?1 AND available=1
         ORDER BY COALESCE(disc_no, 1), track_no IS NULL, track_no, rel_path, id"
    )?;
    let mut update = conn.prepare(
        "UPDATE tracks SET work=?2, movement=?3, work_source=?4
         WHERE id=?1 AND (work, movement, work_source) IS NOT (?2, ?3, ?4)",
    )?;
    conn.execute(
        "UPDATE tracks SET work=NULL, movement=NULL, work_source=NULL
         WHERE available=0 AND work IS NOT NULL
           AND album_key IN (SELECT album_key FROM dirty_albums)",
        [],
    )?;
    let mut rows = albums.query([])?;
    while let Some(album) = rows.next()? {
        let key: String = album.get(0)?;
        let mode = WorkGrouping::parse(&album.get::<_, String>(1)?);
        let tracks = tracks
            .query_map([&key], |r| {
                Ok(Track {
                    id: r.get(0)?,
                    disc: r.get(1)?,
                    title: r.get(2)?,
                    genre: r.get(3)?,
                    composer: r.get(4)?,
                    album_artist: r.get(5)?,
                    tagged_work: r.get(6)?,
                    tagged_movement: r.get(7)?,
                    id3_work: r.get(8)?,
                    show_movement: r.get(9)?,
                    has_work: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let works = infer(&tracks, mode);
        let grouped = tracks
            .windows(2)
            .zip(works.windows(2))
            .any(|(pair, works)| {
                pair[0].disc == pair[1].disc
                    && works[0]
                        .as_ref()
                        .zip(works[1].as_ref())
                        .is_some_and(|(a, b)| normalize(&a.name) == normalize(&b.name))
            });
        for (track, work) in tracks.iter().zip(&works) {
            if work.is_none() && !track.has_work {
                continue;
            }
            update.execute(params![
                track.id,
                work.as_ref().map(|w| &w.name),
                work.as_ref().and_then(|w| w.movement.as_ref()),
                work.as_ref().map(|w| w.source),
            ])?;
        }
        if grouped {
            conn.execute("UPDATE albums SET works=1 WHERE album_key=?1", [&key])?;
        }
    }
    Ok(())
}

pub(crate) fn set_mode(
    conn: &mut Connection,
    album: &crate::AlbumKey,
    mode: WorkGrouping,
    meta: crate::ActionMeta<'_>,
) -> crate::Result<crate::Done<()>> {
    use crate::journal::{self, Done, Inverse, Kind, NewAction};
    use rusqlite::OptionalExtension;
    let tx = conn.transaction()?;
    let current = tx
        .query_row(
            "SELECT s.id, COALESCE(s.work_grouping, 'auto')
         FROM albums a LEFT JOIN album_settings s USING (album_key) WHERE a.album_key=?1",
            [album.as_str()],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .ok_or_else(|| crate::LibraryError::not_found(crate::NotFound::Album, "unknown album"))?;
    if WorkGrouping::parse(&current.1) == mode {
        return Ok(Done::unchanged(()));
    }
    let id = match current.0 {
        Some(id) => id,
        None => tx.query_row(
            "INSERT INTO album_settings (album_key, work_grouping) VALUES (?1, 'auto') RETURNING id",
            [album.as_str()],
            |r| r.get(0),
        )?,
    };
    let now = crate::db::writer::now_ms();
    let before = apply_mode(&tx, id, mode)?;
    let target = journal::bump(&tx, Kind::AlbumSettings, id, now)?;
    let action = journal::record(
        &tx,
        meta,
        NewAction {
            kind: "set_album_work_grouping",
            summary: format!("set album work grouping to {}", mode.as_str()),
            inverse: Inverse::AlbumWorkGrouping(id, before),
            targets: vec![target],
        },
        now,
    )?;
    tx.commit()?;
    Ok(Done {
        value: (),
        action: Some(action),
    })
}

pub(crate) fn apply_mode(
    conn: &Connection,
    id: i64,
    mode: WorkGrouping,
) -> crate::Result<WorkGrouping> {
    let (album, before): (String, String) = conn.query_row(
        "SELECT album_key, work_grouping FROM album_settings WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    conn.execute(
        "UPDATE album_settings SET work_grouping=?2 WHERE id=?1",
        params![id, mode.as_str()],
    )?;
    conn.execute("INSERT INTO dirty_albums VALUES (?1)", [&album])?;
    crate::db::schema::refresh_aggregates(conn)?;
    Ok(WorkGrouping::parse(&before))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracks(titles: &[&str], genre: &str) -> Vec<Track> {
        titles
            .iter()
            .map(|title| Track {
                disc: 1,
                title: (*title).into(),
                genre: normalize(genre),
                ..Default::default()
            })
            .collect()
    }

    fn assert_inferred(titles: &[&str], groups: &[(&str, &[&str])]) {
        let expected = groups
            .iter()
            .flat_map(|(name, movements)| {
                movements
                    .iter()
                    .map(|movement| (!name.is_empty()).then_some((*name, *movement, "inferred")))
            })
            .collect::<Vec<_>>();
        let got = infer(&tracks(titles, "Classical"), WorkGrouping::Auto);
        let got = got
            .iter()
            .map(|work| {
                work.as_ref().map(|work| {
                    (
                        work.name.as_str(),
                        work.movement.as_deref().unwrap_or_default(),
                        work.source,
                    )
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(got, expected, "{titles:?}");
    }

    #[test]
    fn calibration_piano_sonata() {
        assert_inferred(
            &[
                "Piano Sonata no. 1 in C major, K. 279: I. Allegro",
                "Piano Sonata no. 1 in C major, K. 279: II. Andante",
                "Piano Sonata no. 1 in C major, K. 279: III. Allegro",
            ],
            &[(
                "Piano Sonata no. 1 in C major, K. 279",
                &["I. Allegro", "II. Andante", "III. Allegro"],
            )],
        );
    }

    #[test]
    fn calibration_four_seasons() {
        let movements = ["I. Allegro", "II. Largo", "III. Allegro"];
        let names = [
            "The Four Seasons: Concerto in E major \"Spring\"",
            "The Four Seasons: Concerto in G minor \"Summer\"",
            "The Four Seasons: Concerto in F major \"Autumn\"",
            "The Four Seasons: Concerto in F minor \"Winter\"",
        ];
        let titles: Vec<_> = names
            .iter()
            .flat_map(|name| movements.map(|m| format!("{name}: {m}")))
            .collect();
        let refs: Vec<_> = titles.iter().map(String::as_str).collect();
        assert_inferred(&refs, &names.map(|name| (name, movements.as_slice())));
    }

    #[test]
    fn calibration_mass() {
        assert_inferred(
            &[
                "Mass in B minor, BWV 232: I. (a) Kyrie: Kyrie eleison",
                "Mass in B minor, BWV 232: I. (b) Kyrie: Christe eleison",
            ],
            &[(
                "Mass in B minor, BWV 232",
                &[
                    "I. (a) Kyrie: Kyrie eleison",
                    "I. (b) Kyrie: Christe eleison",
                ],
            )],
        );
    }

    #[test]
    fn calibration_figaro() {
        let titles = &[
            "Le nozze di Figaro, K 492: Act I: (a) \"Cinque, dieci…\"",
            "Le nozze di Figaro, K 492: Act II: (a) Porgi",
        ];
        assert_inferred(
            titles,
            &[(
                "Le nozze di Figaro, K 492",
                &["Act I: (a) \"Cinque, dieci…\"", "Act II: (a) Porgi"],
            )],
        );
    }

    #[test]
    fn calibration_beethoven_symphony() {
        assert_inferred(
            &[
                "Symphony No. 9 in D minor, Op. 125: III. Adagio",
                "Symphony No. 9 in D minor, Op. 125: IV. Presto - \"O Freunde…\" - Allegro assai: …",
            ],
            &[(
                "Symphony No. 9 in D minor, Op. 125",
                &[
                    "III. Adagio",
                    "IV. Presto - \"O Freunde…\" - Allegro assai: …",
                ],
            )],
        );
    }

    #[test]
    fn calibration_nocturnes() {
        assert_inferred(
            &[
                "Nocturne No. 1 in B-flat minor, Op. 9 No. 1: Larghetto",
                "Nocturne No. 2 in E-flat major, Op. 9 No. 2: Andante",
            ],
            &[("", &["", ""])],
        );
    }

    #[test]
    fn calibration_tabula_rasa() {
        assert_inferred(
            &[
                "Fratres",
                "Cantus",
                "Tabula Rasa: I. Ludus",
                "Tabula Rasa: II. Silentium",
            ],
            &[
                ("", &["", ""]),
                ("Tabula Rasa", &["I. Ludus", "II. Silentium"]),
            ],
        );
    }

    #[test]
    fn calibration_commas_only() {
        assert_inferred(
            &[
                "N°1 In C Major, Bwv 846, Prelude",
                "N°1 In C Major, Bwv 846, Fugue",
            ],
            &[("", &["", ""])],
        );
    }

    #[test]
    fn calibration_album_title_is_not_inferred() {
        assert_inferred(
            &["No. 1 Prélude (Presto)", "No. 2 Allemande"],
            &[("", &["", ""])],
        );
    }

    #[test]
    fn calibration_yes_and_coltrane() {
        for (genre, titles) in [
            (
                "Progressive Rock",
                [
                    "Close to the Edge: I. The Solid Time of Change",
                    "And You and I: I. Cord of Life",
                ],
            ),
            ("Jazz", ["Part I - Acknowledgement", "Part II - Resolution"]),
        ] {
            for mode in [WorkGrouping::Auto, WorkGrouping::On] {
                assert!(
                    infer(&tracks(&titles, genre), mode)
                        .iter()
                        .all(Option::is_none)
                );
            }
        }
        let song = tracks(&["Suite: I. First", "Suite: II. Second"], "Jazz");
        assert!(infer(&song, WorkGrouping::Auto).iter().all(Option::is_none));
        assert!(infer(&song, WorkGrouping::On).iter().all(Option::is_some));
    }

    #[test]
    fn composer_prefix_and_movement_markers() {
        let mut liszt = tracks(
            &[
                "Ferencz Liszt: Transcendental Studies, S139 Nos. 1-12 - No. 6 Vision (Lento)",
                "Ferencz Liszt: Transcendental Studies, S139 Nos. 1-12 – Nr. 7 Eroica",
            ],
            "Orchestral",
        );
        liszt[0].composer = Some("Ferencz Liszt".into());
        liszt[1].album_artist = Some("Ferencz Liszt".into());
        let works = infer(&liszt, WorkGrouping::Auto);
        assert!(
            works
                .iter()
                .flatten()
                .all(|w| w.name == "Transcendental Studies, S139 Nos. 1-12")
        );
        assert_eq!(
            works[0].as_ref().unwrap().movement.as_deref(),
            Some("No. 6 Vision (Lento)")
        );
        for marker in [
            "I. Allegro",
            "IV. Presto",
            "No. 6 Vision",
            "Nr. 3",
            "N°1",
            "(a) Kyrie",
            "Act I",
            "Akt 2",
            "Part II",
            "第一乐章",
        ] {
            assert!(movement_marker(marker), "{marker}");
        }
        assert_inferred(
            &["Work — Slow", "Work - Fast"],
            &[("Work", &["Slow", "Fast"])],
        );
    }

    #[test]
    fn explicit_tags_win_and_manual_off_overrides_auto() {
        let mut tracks = tracks(&["Inferred: I. First", "Inferred: II. Second"], "Rock");
        for track in &mut tracks {
            track.tagged_work = Some("Tagged".into());
            track.tagged_movement = Some("Tagged movement".into());
        }
        let works = infer(&tracks, WorkGrouping::Auto);
        assert!(
            works
                .iter()
                .all(|w| w.as_ref().is_some_and(|w| w.name == "Tagged"
                    && w.movement.as_deref() == Some("Tagged movement")
                    && w.source == "tag"))
        );
        assert!(
            infer(&tracks, WorkGrouping::Off)
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn tit1_needs_enabled_album_and_matching_same_disc_neighbor() {
        let mut tracks = tracks(&["First", "Second", "Third"], "Rock");
        tracks[0].id3_work = Some("Old Group".into());
        tracks[1].id3_work = Some("Old Group".into());
        tracks[2].id3_work = Some("Different".into());
        assert!(
            infer(&tracks, WorkGrouping::Auto)
                .iter()
                .all(Option::is_none)
        );
        tracks[2].show_movement = true;
        let works = infer(&tracks, WorkGrouping::Auto);
        assert_eq!(
            works.iter().map(Option::is_some).collect::<Vec<_>>(),
            [true, true, false]
        );
        tracks[1].disc = 2;
        assert!(
            infer(&tracks, WorkGrouping::Auto)
                .iter()
                .all(Option::is_none)
        );
    }

    #[test]
    fn disc_and_interrupted_runs_stay_separate() {
        let mut tracks = tracks(
            &[
                "Suite: I. First",
                "Suite: II. Second",
                "Other",
                "Suite: III. Third",
            ],
            "古典音樂",
        );
        tracks[1].disc = 2;
        tracks[2].disc = 2;
        tracks[3].disc = 2;
        assert!(
            infer(&tracks, WorkGrouping::Auto)
                .iter()
                .all(Option::is_none)
        );
    }
}
