use super::worker::Runner;
use super::*;
use crate::metadata::{
    credit::{fold, generic as generic_word},
    provider::{Found, Lookup},
};
use mpmp_library::metadata::artist::{ArtistIdentity, ArtistPhotoMode};

fn exact(name: &str, artist: &ArtistHit) -> Option<u8> {
    let name = mpmp_library::normalize(name);
    if name == mpmp_library::normalize(&artist.name) {
        Some(70)
    } else {
        artist
            .aliases
            .iter()
            .any(|a| mpmp_library::normalize(a) == name)
            .then_some(65)
    }
}

/// A name to search for an artist, and whether a person found by it may be bound
/// without the user's choice.
struct SearchName {
    text: String,
    binds: bool,
}

/// The whole name, then for a second name in brackets ("BTS（防弹少年团）") the part
/// outside and at most two parts inside. A part inside may name somebody else (a
/// member's group), so it only offers candidates, and roles and versions there
/// ("CV：…", "feat. …", "Live") are skipped.
fn search_names(name: &str) -> Vec<SearchName> {
    let mut names = vec![SearchName {
        text: name.to_owned(),
        binds: true,
    }];
    let pieces = name
        .split(['(', ')', '（', '）', '[', ']', '【', '】'])
        .map(str::trim)
        .collect::<Vec<_>>();
    if pieces.len() == 1 {
        return names;
    }
    let outside = pieces
        .iter()
        .step_by(2)
        .filter(|piece| !piece.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let inside = pieces.iter().skip(1).step_by(2).filter(|part| {
        let key = fold(part);
        let first = key.split(|c: char| !c.is_alphanumeric()).next();
        !generic_word(&key)
            && !first.is_some_and(|word| matches!(word, "cv" | "vo") || generic_word(word))
    });
    let parts =
        std::iter::once((outside.as_str(), true)).chain(inside.take(2).map(|part| (*part, false)));
    for (part, binds) in parts {
        let key = fold(part);
        if key.chars().any(char::is_alphanumeric) && !names.iter().any(|n| fold(&n.text) == key) {
            names.push(SearchName {
                text: part.to_owned(),
                binds,
            });
        }
    }
    names
}

/// Whether the person has the whole name or the part outside its brackets as name or alias.
fn named(name: &str, artist: &ArtistHit) -> bool {
    search_names(name)
        .iter()
        .any(|part| part.binds && exact(&part.text, artist).is_some())
}

/// The first part of a bracketed name that is the person's name or an alias.
/// None when that is the whole name, or when no part is.
pub(super) fn matched_name(name: &str, artist: &ArtistHit) -> Option<String> {
    search_names(name)
        .into_iter()
        .find(|part| exact(&part.text, artist).is_some())
        .map(|part| part.text)
        .filter(|part| part != name)
}

fn album_key(s: &str) -> String {
    let mut name = fold(s);
    while let Some((start, end)) = name.char_indices().last().and_then(|(end, c)| {
        let opening = match c {
            ')' => '(',
            ']' => '[',
            _ => return None,
        };
        name[..end].rfind(opening).map(|start| (start, end))
    }) {
        let suffix = &name[start + 1..end];
        if !suffix.split(|c: char| !c.is_alphanumeric()).any(|part| {
            matches!(
                part,
                "remaster"
                    | "remastered"
                    | "edition"
                    | "deluxe"
                    | "expanded"
                    | "reissue"
                    | "anniversary"
            )
        }) {
            break;
        }
        name.truncate(name[..start].trim_end().len());
    }
    name
}

// Compare complete titles first, then collapse editions of the same work for scoring.
fn work_key(mut title: &str) -> &str {
    const EDITIONS: &[&str] = &[
        "ver", "version", "mix", "remix", "remixes", "live", "ep", "single",
    ];
    const QUALIFIERS: &[&str] = &[
        "acoustic",
        "alternate",
        "extended",
        "original",
        "radio",
        "studio",
    ];
    loop {
        let brackets = match title.chars().last() {
            Some(')') => Some(('(', ')')),
            Some(']') => Some(('[', ']')),
            Some('】') => Some(('【', '】')),
            _ => None,
        };
        let stem = brackets.and_then(|(open, close)| {
            let mut depth = 0;
            title.char_indices().rev().find_map(|(i, c)| {
                if c == close {
                    depth += 1;
                } else if c == open {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&title[..i]);
                    }
                }
                None
            })
        });
        let stem = stem.or_else(|| {
            fn token(s: &str) -> (&str, &str) {
                let s = s.trim_end_matches([' ', '.']);
                let (prefix, token) = s
                    .rsplit_once([' ', '.', '-', '–', '—', ':'])
                    .unwrap_or(("", s));
                (prefix, token.trim_matches(|c: char| !c.is_alphanumeric()))
            }
            let (prefix, suffix) = token(title);
            let (base, prior) = token(prefix);
            let number = !suffix.is_empty()
                && (suffix.chars().all(char::is_numeric)
                    || suffix.bytes().all(|b| b"ivxlcdm".contains(&b)));
            if number
                && (matches!(prior, "vol" | "volume" | "pt" | "part") || EDITIONS.contains(&prior))
            {
                Some(base)
            } else if EDITIONS.contains(&suffix) {
                let qualifier = QUALIFIERS.contains(&prior)
                    || (matches!(suffix, "ver" | "version")
                        && prior.len() <= 3
                        && prior.bytes().all(|b| b.is_ascii_lowercase()));
                Some(if !base.is_empty() && qualifier {
                    base
                } else {
                    prefix
                })
            } else {
                None
            }
        });
        let Some(stem) = stem else { return title };
        title = stem.trim_end_matches([' ', '-', '–', '—', ':', '/', ',']);
    }
}

fn bare_title(title: &str) -> bool {
    !title.chars().any(char::is_alphabetic)
}

fn generic(album: &str) -> bool {
    matches!(
        album,
        "" | "greatest hits"
            | "best of"
            | "the best of"
            | "collection"
            | "the collection"
            | "essentials"
            | "live"
            | "singles"
            | "single"
            | "vol"
            | "vol."
            | "volume"
            | "part"
            | "pt"
            | "pt."
            | "demo"
            | "ep"
            | "best"
            | "best album"
            | "unplugged"
            | "anthology"
            | "hits"
            | "gold"
            | "remixes"
            | "covers"
            | "ost"
            | "soundtrack"
            | "self-titled"
            | "self titled"
            | "hello"
            | "more"
            | "dawn"
            | "nostalgia"
            | "the voice"
            | "new me"
            | "goodbye"
            | "ベスト"
            | "ベストアルバム"
            | "精选"
            | "精选辑"
            | "精选集"
            | "金曲"
            | "合辑"
            | "合集"
            | "现场"
            | "同名专辑"
    ) || ["best of ", "the best of ", "greatest hits "]
        .iter()
        .any(|prefix| album.starts_with(prefix))
}

#[derive(Clone, Copy)]
struct SearchCoverage {
    complete: bool,
    inexact_tail: bool,
}

type LocalAlbums<'a> = std::collections::BTreeMap<String, Vec<(&'a str, Option<i32>)>>;

#[derive(Default)]
struct Matches<'a> {
    titles: std::collections::BTreeMap<String, (&'a str, bool)>,
}

impl<'a> Matches<'a> {
    fn add(&mut self, local: &LocalAlbums<'a>, groups: &[(String, Option<i32>)]) {
        for (group, year) in groups {
            let key = album_key(group);
            let Some(editions) = local.get(&key) else {
                continue;
            };
            let matching = editions.iter().find(|(_, local_year)| {
                local_year
                    .zip(*year)
                    .is_some_and(|(a, b)| a.abs_diff(b) <= 1)
            });
            let title = matching.unwrap_or(&editions[0]).0;
            let work = work_key(&key);
            if generic(work) || (bare_title(work) && matching.is_none()) {
                continue;
            }
            let evidence = self.titles.entry(work.into()).or_insert((title, false));
            if matching.is_some() && !evidence.1 {
                *evidence = (title, true);
            }
        }
    }

    fn strong(&self, allow_single_year: bool) -> bool {
        self.titles.len() >= 2 || (allow_single_year && self.titles.values().any(|(_, year)| *year))
    }

    fn weak(&self, local: &LocalAlbums<'_>) -> bool {
        self.titles.keys().any(|title| {
            let letters = title.chars().filter(|c| c.is_alphanumeric()).count();
            let minimum = if title.is_ascii() { 6 } else { 3 };
            // Multiple local editions of one work need a year or another independent match.
            letters >= minimum
                && local
                    .iter()
                    .filter(|(album, _)| work_key(album) == title)
                    .map(|(_, editions)| editions.len())
                    .sum::<usize>()
                    == 1
        })
    }

    fn display_titles(&self) -> Vec<String> {
        let mut titles = self.titles.values().copied().collect::<Vec<_>>();
        titles.sort_by_key(|(_, year)| !*year);
        titles
            .into_iter()
            .take(3)
            .map(|(title, _)| title.to_owned())
            .collect()
    }
}

fn local_albums<'a>(
    evidence: &'a ArtistEvidence,
    name: &str,
    artist: &ArtistHit,
) -> LocalAlbums<'a> {
    let names = std::iter::once(name)
        .chain(std::iter::once(artist.name.as_str()))
        .chain(artist.aliases.iter().map(String::as_str))
        .map(album_key)
        .collect::<std::collections::HashSet<_>>();
    let mut albums = LocalAlbums::new();
    for (title, year) in &evidence.album_years {
        let key = album_key(title);
        let work = work_key(&key);
        if !generic(&key)
            && !generic(work)
            && !names.contains(&key)
            && (!bare_title(work) || year.is_some())
        {
            albums.entry(key).or_default().push((title, *year));
        }
    }
    albums
}

fn ordered_people(name: &str, hits: Vec<ArtistHit>) -> Vec<Person> {
    // Keep the service ranking among exact names and aliases.
    let mut ids = std::collections::HashSet::new();
    let mut rows = hits
        .into_iter()
        .filter(|hit| ids.insert(hit.mbid.clone()))
        .filter(|hit| !mpmp_library::metadata::artist::artist_is_placeholder(&hit.name, &hit.mbid))
        .map(|hit| {
            let score = exact(name, &hit).unwrap_or(30);
            Person {
                hit,
                requested_mbid: None,
                score,
                corroborated: false,
                matched_albums: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    rows.sort_by_key(|row| row.score < 65);
    if rows.iter().filter(|row| row.score >= 65).count() == 1 {
        rows[0].score += 5;
    }
    rows
}

fn bad() -> ContractError {
    artist_error(ErrorCode::ProviderBadResponse)
}

impl Runner {
    pub(super) async fn resolve(&self, task: &Task) -> Result<Output> {
        let input = &task.work.input;
        let now = self.shared.clock.unix_ms();
        self.gate(task)?;
        match &task.work.action {
            Action::Search(name) => self.manual_search(task, name).await,
            Action::Images(person) => {
                let person = self.details(task, person).await?;
                self.picture_candidate(task, &person).await
            }
            Action::PinnedImages => {
                let mbid = input
                    .pinned_id()
                    .or_else(|| input.photo.as_ref().map(|p| p.asset.artist_mbid.as_str()))
                    .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))?;
                let person = self.by_id(task, mbid, 100, &input.name).await?;
                self.picture_candidate(task, &person).await
            }
            Action::Preview { id, image, expires } => {
                if now >= *expires {
                    return Err(error(ErrorCode::MetadataCandidateStale));
                }
                let bytes = self
                    .download_image(task, image)
                    .await?
                    .ok_or_else(|| error(ErrorCode::MetadataCandidateStale))?;
                let art = Library::prepare_artist_preview(&bytes).map_err(library_error)?;
                self.gate(task)?;
                Ok(Output {
                    state: MetadataState::NeedsChoice,
                    rows: None,
                    preview: Some((id.clone(), art)),
                    pinned_asset: None,
                })
            }
            Action::Pin(image) => self
                .save(task, image, true)
                .await?
                .ok_or_else(|| error(ErrorCode::MetadataCandidateStale)),
            Action::Ensure => self.ensure(task, input, now).await,
        }
    }

    async fn manual_search(&self, task: &Task, name: &str) -> Result<Output> {
        // A bracketed name is searched by its parts like an automatic lookup; nothing
        // here binds, so a part inside is as good as the outside.
        let mut people = Vec::new();
        for (i, part) in search_names(name).into_iter().enumerate() {
            let (rows, _) = self.search(task, &part.text).await?;
            let exact = rows.first().is_some_and(|row| row.score >= 65);
            if i == 0 || exact {
                people = rows;
            }
            if exact {
                break;
            }
        }
        // Current hosts can wait for completion. Bound only the extra evidence work.
        let deadline = task
            .deadline()
            .min(self.shared.clock.now() + Duration::from_secs(9));
        let input = &task.work.input;
        let mut unchecked = Vec::new();
        for person in people.iter_mut().take_while(|row| row.score >= 65).take(5) {
            let local = local_albums(&input.evidence, &input.name, &person.hit);
            if local.is_empty() {
                continue;
            }
            let id = &person.hit.mbid;
            let first = self.checked_release_page(task, id, 0);
            let first_cached = first.is_some();
            let mut matches = Matches::default();
            for (titles, _) in first
                .into_iter()
                .chain(self.checked_release_page(task, id, 100))
            {
                matches.add(&local, &titles);
            }
            person.matched_albums = matches.display_titles();
            if !first_cached {
                unchecked.push((id.clone(), local, matches));
            }
        }
        let state = if people.first().is_some_and(|person| person.score >= 65) {
            MetadataState::NeedsChoice
        } else {
            MetadataState::NotFound
        };
        self.send(Update::Search(task.id, SearchUpdate::People(people)));

        for (mbid, local, mut matches) in unchecked {
            if self.shared.clock.now() >= deadline {
                break;
            }
            if let Ok((titles, _)) = self.cached_release_groups(task, &mbid, 0, deadline).await {
                matches.add(&local, &titles);
                let titles = matches.display_titles();
                if !titles.is_empty() {
                    self.send(Update::Search(
                        task.id,
                        SearchUpdate::Albums { mbid, titles },
                    ));
                }
            }
            self.gate(task)?;
        }
        Ok(Output::state(state))
    }

    async fn search(&self, task: &Task, name: &str) -> Result<(Vec<Person>, SearchCoverage)> {
        let (hits, truncated) = self.search_hits(task, name).await?;
        let tail = &hits[hits.len().div_ceil(2)..];
        let coverage = SearchCoverage {
            complete: !truncated,
            inexact_tail: !tail.is_empty()
                && tail
                    .iter()
                    .all(|hit| hit.as_ref().is_some_and(|hit| exact(name, hit).is_none())),
        };
        Ok((
            ordered_people(name, hits.into_iter().flatten().collect()),
            coverage,
        ))
    }

    async fn by_id(&self, task: &Task, mbid: &str, score: u8, name: &str) -> Result<Person> {
        let existing = self
            .library
            .artist_canonical_id(mbid)
            .map_err(library_error)?;
        let requested = existing.as_deref().unwrap_or(mbid);
        let mut reply = self
            .fetch(
                task,
                Lookup::ArtistById(requested.into()),
                MetadataStage::Identity,
            )
            .await?;
        if let Found::ArtistRedirect(id) = reply {
            if id == requested {
                return Err(error(ErrorCode::MetadataCandidateStale));
            }
            reply = self
                .fetch(task, Lookup::ArtistById(id), MetadataStage::Identity)
                .await?;
        }
        let Found::Artist(hit) = reply else {
            return Err(error(ErrorCode::MetadataCandidateStale));
        };
        if mpmp_library::metadata::artist::artist_is_placeholder(&hit.name, &hit.mbid)
            || hit
                .disambiguation
                .to_ascii_lowercase()
                .contains("special purpose artist")
        {
            return Err(error(ErrorCode::MetadataCandidateStale));
        }
        if hit.mbid != requested {
            if !named(name, &hit) {
                return Err(error(ErrorCode::MetadataCandidateStale));
            }
            self.library
                .remember_artist_merge(mbid, &hit.mbid, task.permit.clone())
                .map_err(library_error)?;
        }
        Ok(Person {
            requested_mbid: (hit.mbid != mbid).then(|| mbid.to_owned()),
            hit,
            score,
            corroborated: false,
            matched_albums: Vec::new(),
        })
    }

    async fn details(&self, task: &Task, person: &Person) -> Result<Person> {
        let mut detail = self
            .by_id(task, &person.hit.mbid, person.score, &person.hit.name)
            .await?;
        detail.corroborated = person.corroborated;
        detail.matched_albums.clone_from(&person.matched_albums);
        Ok(detail)
    }

    async fn ensure(&self, task: &Task, input: &Input, now: i64) -> Result<Output> {
        let pinned = input.pinned_id();
        let tag = input.evidence.mbids.keys().next().map(String::as_str);
        let previous = input.photo.as_ref();
        let legacy = self
            .library
            .legacy_artist_photo_binding(&input.evidence)
            .map_err(library_error)?;
        let known = pinned.or(tag);
        let album_keys = if known.is_none()
            && previous.is_none()
            && legacy.is_none()
            && !input.evidence.album_titles.is_empty()
        {
            let keys = input
                .evidence
                .album_years
                .iter()
                .map(|(title, year)| (album_key(title), year))
                .collect::<std::collections::BTreeSet<_>>();
            Some(serde_json::to_string(&("v5", keys)).map_err(|_| bad())?)
        } else {
            None
        };
        let bound = if let Some(keys) = &album_keys {
            self.library
                .read_artist_binding(&input.name, keys, now)
                .map_err(library_error)?
        } else {
            None
        };
        let cached_id = known
            .or(bound.as_deref())
            .or(legacy.as_deref())
            .or_else(|| previous.map(|p| p.asset.artist_mbid.as_str()));
        let canonical = match cached_id {
            Some(id) => self
                .library
                .artist_canonical_id(id)
                .map_err(library_error)?,
            None => None,
        };
        let mut proof = None;
        let mut identity_checked = false;
        if let Some(mbid) = canonical.as_deref().or(cached_id) {
            let identity = self
                .library
                .read_artist_identity(mbid, now)
                .map_err(library_error)?;
            let established = pinned.is_some() || previous.is_some() || legacy.is_some();
            if identity.is_some() || established {
                let (name, aliases) = identity.map_or_else(
                    || (input.name.clone(), Vec::new()),
                    |identity| (identity.name, identity.aliases),
                );
                let hit = ArtistHit {
                    mbid: mbid.into(),
                    name,
                    aliases,
                    kind: None,
                    area: None,
                    years: None,
                    disambiguation: String::new(),
                };
                if established || named(&input.name, &hit) {
                    proof = Some(Person {
                        requested_mbid: cached_id.filter(|id| *id != mbid).map(str::to_owned),
                        hit,
                        score: 100,
                        corroborated: false,
                        matched_albums: Vec::new(),
                    });
                }
            }
        }
        let person = if let Some(person) = proof {
            person
        } else if let Some(mbid) = cached_id {
            let mut person = self.by_id(task, mbid, 100, &input.name).await?;
            if pinned.is_none() && !named(&input.name, &person.hit) {
                let _ = self.negative_for(
                    IDENTITY,
                    task,
                    MetadataState::NeedsChoice,
                    previous.map(|p| &p.asset),
                )?;
                person.score = 30;
                return Ok(Output::rows(vec![Candidate::Person(Box::new(person))]));
            }
            identity_checked = true;
            person
        } else {
            let mut found = None;
            for part in search_names(&input.name) {
                let (rows, coverage) = self.search(task, &part.text).await?;
                let exact_count = rows.iter().take_while(|row| row.score >= 65).count();
                if exact_count > 0 {
                    found = Some((part, rows, coverage, exact_count));
                    break;
                }
            }
            let Some((part, mut rows, coverage, exact_count)) = found else {
                return self.negative_for(IDENTITY, task, MetadataState::NotFound, None);
            };
            if !part.binds {
                self.negative_for(IDENTITY, task, MetadataState::NeedsChoice, None)?;
                return Ok(Output::rows(
                    rows.into_iter()
                        .map(|row| Candidate::Person(Box::new(row)))
                        .collect(),
                ));
            }
            let winner = self
                .corroborate(task, input, &mut rows, exact_count, coverage)
                .await?;
            let Some(winner) = winner else {
                self.negative_for(IDENTITY, task, MetadataState::NeedsChoice, None)?;
                return Ok(Output::rows(
                    rows.into_iter()
                        .map(|row| Candidate::Person(Box::new(row)))
                        .collect(),
                ));
            };
            let winner = &rows[winner];
            let verified = if let Some(identity) = self
                .library
                .read_artist_identity(&winner.hit.mbid, now)
                .map_err(library_error)?
            {
                let mut verified = winner.clone();
                verified.hit.name = identity.name;
                verified.hit.aliases = identity.aliases;
                verified
            } else {
                identity_checked = true;
                self.details(task, winner).await?
            };
            if exact(&part.text, &verified.hit).is_none() {
                self.negative_for(IDENTITY, task, MetadataState::NeedsChoice, None)?;
                return Ok(Output::rows(
                    rows.into_iter()
                        .map(|row| Candidate::Person(Box::new(row)))
                        .collect(),
                ));
            }
            verified
        };
        self.wait_for_turn(task).await?;
        if pinned.is_none()
            && self
                .library
                .artist_was_rejected(&input.name, &person.hit.mbid)
                .map_err(library_error)?
        {
            self.negative_for(IDENTITY, task, MetadataState::NeedsChoice, None)?;
            return Ok(Output::rows(vec![Candidate::Person(Box::new(person))]));
        }
        if identity_checked {
            self.library
                .remember_artist_identity(
                    person.hit.mbid.clone(),
                    ArtistIdentity {
                        name: person.hit.name.clone(),
                        aliases: person.hit.aliases.clone(),
                    },
                    &input.evidence,
                    now,
                    task.permit.clone(),
                )
                .map_err(library_error)?;
        }
        if person.corroborated
            && let Some(keys) = album_keys
        {
            self.library
                .remember_artist_binding(
                    std::iter::once(&input.name)
                        .chain(std::iter::once(&person.hit.name))
                        .chain(&person.hit.aliases),
                    &keys,
                    &person.hit.mbid,
                    &input.evidence,
                    now,
                    task.permit.clone(),
                )
                .map_err(library_error)?;
        }
        worker::Service::AudioDb.mark(task);
        self.ensure_audio(task, &person, previous, now).await
    }

    async fn ensure_audio(
        &self,
        task: &Task,
        person: &Person,
        previous: Option<&ArtistPhotoRef>,
        now: i64,
    ) -> Result<Output> {
        let input = &task.work.input;
        let previous = previous.filter(|photo| photo.asset.provider == AUDIO_DB);
        if input.pinned_id().is_none()
            && previous.is_none()
            && self.adopt(task, person, AUDIO_DB, now)?
        {
            return Ok(Output::state(MetadataState::Ready));
        }
        for image in self.audio_images(task, person).await? {
            if let Some(output) = self.save(task, &image, input.pinned_id().is_some()).await? {
                return Ok(output);
            }
        }
        let same_person = previous.is_some_and(|photo| {
            photo.asset.artist_mbid == person.hit.mbid
                || person.requested_mbid.as_ref() == Some(&photo.asset.artist_mbid)
        });
        let result = self.negative_for(
            AUDIO_DB,
            task,
            MetadataState::NotFound,
            previous.filter(|_| !same_person).map(|p| &p.asset),
        )?;
        Ok(if same_person {
            Output::state(MetadataState::Ready)
        } else {
            result
        })
    }

    async fn corroborate(
        &self,
        task: &Task,
        input: &Input,
        rows: &mut [Person],
        exact_count: usize,
        coverage: SearchCoverage,
    ) -> Result<Option<usize>> {
        const MAX_CHECKED: usize = 8;
        let rows = &mut rows[..exact_count.min(MAX_CHECKED)];
        let album_count = input
            .evidence
            .album_titles
            .iter()
            .map(|title| album_key(title))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let local = rows
            .iter()
            .map(|row| local_albums(&input.evidence, &input.name, &row.hit))
            .collect::<Vec<_>>();
        let mut matches = (0..rows.len())
            .map(|_| Matches::default())
            .collect::<Vec<_>>();
        let allow_single_year = exact_count <= MAX_CHECKED
            && album_count < 5
            && (coverage.complete || coverage.inexact_tail);
        let allow_weak = exact_count == 1 && coverage.complete;
        let mut more = vec![true; rows.len()];
        for offset in [0, 100] {
            for (i, person) in rows.iter_mut().enumerate() {
                let can_bind_with_one = allow_single_year || allow_weak;
                if local[i].is_empty()
                    || !more[i]
                    || (offset != 0 && !can_bind_with_one && local[i].len() < 2)
                {
                    continue;
                }
                let (titles, has_more) = self
                    .cached_release_groups(task, &person.hit.mbid, offset, task.deadline())
                    .await?;
                matches[i].add(&local[i], &titles);
                person.matched_albums = matches[i].display_titles();
                more[i] = offset == 0 && has_more;
            }
            // Check every first page. A unique strong match need not wait for
            // unchecked second pages, and two strong matches cannot be disambiguated.
            if matches.iter().any(|m| m.strong(allow_single_year)) {
                break;
            }
        }
        let mut strong = matches
            .iter()
            .enumerate()
            .filter(|(_, evidence)| evidence.strong(allow_single_year))
            .map(|(i, _)| i);
        let winner = match (strong.next(), strong.next()) {
            (Some(i), None) => Some(i),
            (None, _) if allow_weak && !more[0] && matches[0].weak(&local[0]) => Some(0),
            _ => None,
        };
        if let Some(i) = winner {
            rows[i].corroborated = true;
            rows[i].score += 20;
            Ok(Some(i))
        } else {
            Ok(None)
        }
    }

    fn adopt(&self, task: &Task, person: &Person, provider: &str, now: i64) -> Result<bool> {
        let input = &task.work.input;
        if let Some(photo) = self
            .library
            .fresh_artist_asset(&person.hit.mbid, provider, now)
            .map_err(library_error)?
        {
            self.gate(task)?;
            self.library
                .adopt_artist_asset(
                    input.library_view,
                    &input.name,
                    &input.evidence,
                    photo,
                    now,
                    task.permit.clone(),
                )
                .map_err(library_error)
        } else {
            Ok(false)
        }
    }

    async fn audio_images(&self, task: &Task, person: &Person) -> Result<Vec<Image>> {
        let key = self
            .shared
            .data()
            .audiodb_key()
            .map(|key| MetadataApiKey(key.to_owned()))
            .ok_or_else(|| error(ErrorCode::MetadataKeyRejected))?;
        let mbid = person.hit.mbid.clone();
        let mut alias = None;
        for id in task
            .work
            .input
            .evidence
            .mbids
            .keys()
            .map(String::as_str)
            .chain(task.work.input.pinned_id())
            .chain(person.requested_mbid.as_deref())
        {
            if id != mbid
                && self
                    .library
                    .artist_canonical_id(id)
                    .map_err(library_error)?
                    .as_deref()
                    == Some(mbid.as_str())
            {
                alias = Some(id.to_owned());
                break;
            }
        }
        let Found::Images(hits) = self
            .fetch(
                task,
                Lookup::AudioDb { mbid, alias, key },
                MetadataStage::Theaudiodb,
            )
            .await?
        else {
            return Err(bad());
        };
        Ok(hits
            .into_iter()
            .map(|hit| Image {
                person: person.clone(),
                hit,
            })
            .collect())
    }

    /// The one picture to offer for a person.
    async fn picture_candidate(&self, task: &Task, person: &Person) -> Result<Output> {
        for image in self.audio_images(task, person).await? {
            if !self.slot_missing(task, &Self::image_slot(&image))? {
                return Ok(Output::rows(vec![Candidate::Image(Box::new(image))]));
            }
        }
        Ok(Output::rows(Vec::new()))
    }

    fn image_slot(image: &Image) -> String {
        format!("{}:{}", image.person.hit.mbid, image.hit.revision)
    }

    fn slot_missing(&self, task: &Task, slot: &str) -> Result<bool> {
        self.library
            .artist_slot_missing(&task.work.input.evidence, slot, self.shared.clock.unix_ms())
            .map_err(library_error)
    }

    fn mark_slot_missing(&self, task: &Task, slot: String) -> Result<()> {
        self.library
            .remember_artist_slot_missing(
                &task.work.input.evidence,
                slot,
                self.shared.clock.unix_ms(),
                task.permit.clone(),
            )
            .map_err(library_error)
    }

    async fn download_image(&self, task: &Task, image: &Image) -> Result<Option<Vec<u8>>> {
        let slot = Self::image_slot(image);
        if self.slot_missing(task, &slot)? {
            return Ok(None);
        }
        let download = image.hit.download.clone().ok_or_else(bad)?;
        match self
            .fetch(task, Lookup::Image(download), MetadataStage::Download)
            .await
        {
            Ok(Found::Image(bytes)) => Ok(Some(bytes)),
            Err(e)
                if !matches!(
                    e.code,
                    ErrorCode::ImageTooLarge | ErrorCode::ProviderBadResponse
                ) =>
            {
                Err(e)
            }
            _ => {
                self.mark_slot_missing(task, slot)?;
                Ok(None)
            }
        }
    }

    async fn save(&self, task: &Task, image: &Image, pin: bool) -> Result<Option<Output>> {
        let input = &task.work.input;
        let mut asset = image.asset();
        let Some(bytes) = self.download_image(task, image).await? else {
            return Ok(None);
        };
        self.wait_for_turn(task).await?;
        use sha2::{Digest, Sha256};
        let credit = serde_json::to_vec(&asset.attribution).map_err(|_| bad())?;
        asset.revision = format!("{:x}:{:x}", Sha256::digest(&bytes), Sha256::digest(credit));
        self.stage(task, MetadataStage::Save);
        let pinned_asset = pin.then(|| (AUDIO_DB, asset.remote_id.clone(), asset.revision.clone()));
        let mode = if matches!(task.work.action, Action::Pin(_)) {
            ArtistPhotoMode::Pin
        } else if pin {
            ArtistPhotoMode::RefreshPin
        } else if task.background() {
            ArtistPhotoMode::Background
        } else {
            ArtistPhotoMode::Auto
        };
        match self.library.publish_artist_photo(
            input.library_view,
            &input.name,
            &input.evidence,
            mode,
            asset,
            &bytes,
            self.shared.clock.unix_ms(),
            Some(task.permit.clone()),
        ) {
            Ok(true) => Ok(Some(Output {
                pinned_asset,
                ..Output::state(MetadataState::Ready)
            })),
            Ok(false) => Err(error(ErrorCode::MetadataCandidateStale)),
            Err(mpmp_library::LibraryError::CoverInput(
                "artist_picture_unsuitable" | "invalid_image" | "image_too_large",
            )) => {
                self.mark_slot_missing(task, Self::image_slot(image))?;
                Ok(None)
            }
            Err(error) => Err(library_error(error)),
        }
    }

    fn negative_for(
        &self,
        provider: &'static str,
        task: &Task,
        state: MetadataState,
        retire: Option<&ArtistAsset>,
    ) -> Result<Output> {
        let input = &task.work.input;
        self.gate(task)?;
        self.library
            .finish_artist_source(
                input.library_view,
                &input.name,
                &input.evidence,
                self.shared.clock.unix_ms(),
                provider,
                Some(if state == MetadataState::NeedsChoice {
                    "needs_choice"
                } else {
                    "not_found"
                }),
                retire,
                task.permit.clone(),
            )
            .map_err(library_error)?;
        Ok(Output::state(state))
    }
}

#[cfg(test)]
mod tests {
    /// Shared with the host: the names searched, in order, and whether each may bind.
    #[test]
    fn search_names_follow_the_shared_vectors() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/shared/artist_search_names.json"
        ))
        .unwrap();
        for case in cases["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let actual = super::search_names(name)
                .into_iter()
                .map(|part| serde_json::json!([part.text, part.binds]))
                .collect::<Vec<_>>();
            assert_eq!(serde_json::Value::from(actual), case["names"], "{name}");
        }
    }
}
