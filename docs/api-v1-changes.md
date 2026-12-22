[中文](zh-CN/api-v1-changes.md)

# API 1 changelog

API **1.2** (`CONTRACT_VERSION=1`, `CONTRACT_MINOR=2`) is in development and not frozen. SDK **1.1.0** accompanies the released API **1.1**. Application versions are independent.

See the [guarantees](../crates/core/src/guarantees.md), [Schema](contract.schema.json) and [current examples](../crates/core/tests/golden/current/).

## API 1.2 (in development)

### Metadata and lyrics

- `metadata_providers` adds `metadata_settings`, `metadata_status` and `metadata_candidates`. Check the independent `metadata_candidate_preview` feature before querying a preview. Earlier cores can list candidates without supporting previews. Only a configured transport advertises `online_lyrics`. LRCLIB and the network default off. Hosts must report device connectivity separately. Before enabling, explain that LRCLIB searches send the title and artist credit, including alternate spellings or parts of the credit. Manual searches may send just the title. The exact fallback also sends duration in seconds. Fetching a known record sends only its LRCLIB ID. Album names stay local. Search terms are explicit for filename-derived titles.
- Lyrics candidates can include `merged_count` (distinct provider IDs including the representative, omitted for a single record) and `in_use` (any member is pinned or currently used). The 20-row limit applies after merging matching text and line timing.
- Lyrics candidates may omit the following four fields on older cores. Current results carry `script` (including `unknown` for unclassified text), `word_synced`, `line_count` and `excerpt` (up to three strings of at most 80 Unicode scalar values each). The dominant script counts sung lines, including parallel translations. Japanese with kana is `kana`, while alternating Japanese and romaji lines are `mixed`. For online lyrics, `word_synced` and `enhanced_lrc` require at least two timed pieces on a strict majority of sung lines. Each line with two or more pieces keeps its `words` even in `lrc`. Single-piece lines omit `words`. Preview takes `target` and `candidate_id` and returns `lines` containing nullable `start_ms` and `text` before user delay. Translations follow their original line at the same timestamp. It reads only the current snapshot and reports `metadata_candidate_stale` on expiry or replacement.
- Hosts can send `ensure` when the lyrics page appears. This bypasses the automatic one-second timer and shares matching work with playback. If a manual search is running, the receipt returns its job ID and `changed: false`. LRCLIB word timestamps persist as enhanced LRC.
- `playback_lyrics` supplies projected lines and words without raw text. The optional line field `end_ms` ends the last piece in the same time base as `start_ms`. Local enhanced LRC closing timestamps and LRCLIB line ends survive parsing and caching. An unknown end is omitted. Do not apply CUE offsets again. `lyrics_offset` supports a signed delay from −10000 to 10000 ms. Send both nullable fields. A null track selects the global default and a null delay restores inheritance or resets the global default.
- Only Ui can set preferences, search, ensure, choose auto, never or pin, cancel metadata jobs or clear cache. Ui and System may send `set_metadata_network_state`. Requery affected targets on `metadata_changed`, and all visible targets and settings on `metadata_settings_changed` or resync. Search candidates expire in ten minutes. Clearing the cache preserves pins, delays, preferences and service cooldowns.
- Job kind `metadata` reports state and candidate count. Provider failures may include `details.provider` and Unix `details.retry_at_ms`.
- Match terminal `metadata_changed.job` to the lookup receipt's `job`. The queried status only carries a job while work is active. When a new search replaces an old job, the old job receives a cancelled `job_finished` and the target moves directly to the new search. Use the job query to recover after missed events.

### Artist pictures

- With `artist_cover_fallback` in `Snapshot.features`, send `{type: "artist_cover", view?, name, exclude?}`. The view matches `artist_albums` and defaults to `album_group`. The name limit is `limits.max_artist_name_bytes` UTF-8 bytes. The result is `{type: "artist_cover", album, track}` with an album key and track ID, both null if no candidate remains.
- Fetch pixels through `cover_thumbnail(track, max_edge)`. If reading or decoding fails, or the resource returns no image, append that track ID to `exclude` and repeat with **all** failures for this selection. Start fresh on a new selection or library change. Core ranks albums and retries other tracks on the same album first. This read uses only local catalog data.
- With `artist_images`, `artist_image { view, name }` resolves a local album cover, a prepared photo with attribution and dimensions, or a null image with status. Read bytes using the opaque image revision on a trusted host. Ui can set `auto`, `never` or `album_cover` with the status revision. Artist image choices survive cache clearing and scan changes. The list projection uses the catalog and private cache, with stable references across unrelated writes.
- Artist person candidates can include optional `matched_albums` with up to three locally matched album titles, ordered with matching release years first. Providers do not receive these titles. They can also include optional `matched_name`: the first part of a bracketed artist name that is the person's name or an alias ("BTS" for "BTS（防弹少年团）"), omitted when that is the whole name.
- With `online_artist_images`, Ui can use `ensure`, `search`, `images`, and `preview` on an artist target. The `theaudiodb` provider is initially off and requires a key from the user and the separate global network switch. Person and image candidates are temporary. Image previews use the trusted binary API. Use the current status revision to pin a person or photo or to enter `review`. A stale photo and its saved attribution remain visible while the provider revalidates them. Track and album changes without conflicting MusicBrainz IDs preserve the photo. The artist list query continues to read the local catalog and cache.
- For artist photos, attribution changes produced by core use the stable strings `Re-encoded` and `Resized for smaller display sizes`.
- TheAudioDB is the sole online artist photo provider, using a UI-managed private credential and a verified MusicBrainz identity. Provider settings expose its presence and last check. Existing local pins retain their attribution. Backlog counts include `failed` and `excluded`. A full image store pauses background work with `storage_full`.
- `metadata_settings` can include `artist_source_replaced: true` when the user had switched on the artist picture source that no longer exists. Clear it with the new Ui command `dismiss_artist_source_notice`. Enabling TheAudioDB clears it too.
- The new error code `device_storage_full` reports a device without free space in metadata results, including the backlog's `blocked` reason. `storage_full` remains the picture store's own limit.
- `artist_photo_backlog` counts a `review` choice as `excluded`, a chosen person without a picture as `remaining`, and a short wait after an interruption as `remaining` without listing it in `next`. The counts stay real while `blocked` is set, also with the source switched off.
- `metadata_custom_files` lets trusted hosts stage image bytes for a target and apply a `custom` artist image choice. `artist_photo_backlog` adds local backlog and pending-choice projections with lower-priority background lookup. Both take an optional `view` (default `album_group`); with `person` they count people and list person names. Explicit picture choices made on album-group pages, and for automatic pages the picture shown, misses and open questions, are copied once to the person page of the same name. `AlbumSummary` can include optional `artists`, the people its credit names, to link an album to person pages.

### Playlist artwork

- Playlist summaries include `cover_tracks`, up to four track IDs with artwork from distinct album groups, ordered by their first covered occurrence in the playlist. Unavailable tracks are skipped. Smart playlists consider the first 256 results in their saved query order, within `max_tracks`. Use the usual track artwork resource for each ID. Four IDs are used for a mosaic and one to three use the first cover. An empty array indicates no selected cover. Cover and tag writes also emit `playlists_changed` with an empty ID list so clients can refresh summaries.

### Queue and playback limits

- `move_after_current` moves selected entries in queue order after the guarded current entry. The request supplies `entries`, `expected_revision`, and `expected_current`. It ignores the current entry and duplicates, rejects the whole edit if any selected entry is missing, and reports `nothing_playing` when the queue has no current entry. One queue revision records the edit for `undo`. The shuffled play order stays as it was.
- `queue.failed_upcoming` lists the upcoming entries that are expected to fail, in play order. It is omitted when empty.
- `playback_limits` replies include the published snapshot's `seq`, even when no timer is active. The query samples the remaining duration on core's playback clock.
- Snapshots and `queue_changed` events can include `queue.context` with a source kind and optional display label. Use the existing zero-based `current_index` and `entry_count` for the position in queue order.

### Signal path

- `signal_path.source.decoder` reports the lower-case codec and the decoder implementation that opened it.
- `signal_path.output_latency` reports backend stream latency in milliseconds. It includes the callback buffer length when available and marks buffer-duration estimates with `estimated: true`. The value is null when the backend has no usable data.
- Regenerate the SDK declarations and runtime schema with `npm run gen:types --prefix apps/desktop/sdk` after updating the pinned core contract.

### Loudness measurement additions

- `loudness_policy` adds `audio.loudness_policy` to snapshots and `set_loudness_policy` to commands. Hosts can send `set_device_conditions` as `ui` or `system`.
- `loudness_queue` adds an ordered manual queue. Use `enqueue_loudness`, `pause_loudness`, `resume_loudness`, and `clear_loudness_queue` to manage it. Resume and a user enqueue that starts an empty lane override current system pause conditions until each clears. User pauses persist on enqueue. Import enqueues follow system pauses. `loudness_status` and `loudness_queue_changed` both report persistent whole-queue progress as `manual.done` and `manual.total`. `manual.fraction` describes the current track.
- `loudness_partial` adds optional frame progress to `loudness` results. Smart measurements produce ordinary track and library change notifications when they save results.
- `loudness_status` counts failed tracks separately in `failed` and lists up to 1000 `failures` in track ID order with their error codes. A file failure counts toward `manual.done`. On natural completion the last `loudness_queue_changed` reports the finished total. An empty status query or a clear reports zero progress. Clearing keeps failures.
- Each `LoudnessFailure` keeps `track` and `code` and adds optional `detail` (sanitised diagnostic, up to 200 UTF-8 bytes) and `failed_at_ms` (Unix milliseconds). Both are null for older records. Branch on `code`, as the text is for diagnostics. An outstanding retry in an unpaused queue has `retrying: true`. The previous failure still counts only in `failed` until success removes it or a new failure replaces it. Pausing or clearing preserves that outcome.
- An accepted measurement with repaired or skipped audio has `analysis_incomplete: true` in `LoudnessInfo` and counts as measured. Missing means false. A partial checkpoint still denotes unfinished work. Interrupted reads and dropped packets do not populate the full waveform cache. Smart and import scans can retry pre-upgrade `decode_error` records once with the new analyser, including when import scanning is enabled after the upgrade.
- The `enqueue_loudness` scope `retry_failed` selects all current, available failures in the enqueue transaction. The 1000-detail limit applies only to display. Explicit retries discard failed checkpoints. Temporary access and read failures remain eligible for automatic retry. After five transient attempts per queued version, including inconsistent provider metadata, the entry leaves the queue. The transient budget and automatic rescan limits survive restarts. Database recovery and Smart scans have separate budgets. `manual.deferred` counts these entries until Clear or the next batch. They remain eligible for automatic scans.
- `loudness_status.batch_pending` counts songs eligible under the host's bulk policy. `outside_queue` counts those still outside the manual queue. A `waiting` lane supplies `waiting_for` with `playback`, `checkpoint`, `rescan`, `retry`, `access` or `decoder`, and `next_check_at_ms` in Unix milliseconds. A natural completion bypasses progress throttling.
- A track with `gain_data: "failed"` is excluded from pending scans and list probes until the file version changes or the user retries the failure or explicitly enqueues the track or its album. Playback can still use ReplayGain tags.
- `loudness_needed` adds `gain_data` to every track row and the read query `{type: "loudness_needed", list}`. It returns `{type: "loudness_needed", needed: boolean}`. The list selects the queue, the main library tracks list, or an existing play context. Complete measurements take precedence over complete ReplayGain tags, and partial progress alone counts as `none`.

### Backup and restore

- With `backup_restore`, a trusted Ui can send `export_backup`, `inspect_backup` and `restore_backup`. An inspection returns `backup` in its receipt with counts, songs without a match, skipped items and a `token`. Send that token as `expected` when the user confirms. A changed file or library invalidates it.
- A restore first saves a safety copy of the replaced data. Its report carries the `safety_id`, and `safety:<safety_id>` as the path of a later inspection and restore undoes it. `safety_backups` lists the retained copies and their reports.
- `host` carries the application's own portable settings. After a restore, and at startup through `pending_restore`, apply them in one durable write and send `acknowledge_restore`. Further restores are refused until then.
- Agents cannot use these commands. Backup files contain private listening history.

### Search

- `search` queries and search play contexts accept `fields`. `names` matches only the title and track artist, and `all`, the default, keeps the existing fields. Album and artist results are independent of it.

## API 1.1

- `library_sections` adds `library.sections` and optional `index_key` to album, artist and track records. Alphabetic sorts use transliterated keys and sort tags. Missing values sort last in both directions and have no section. Search relevance retains its existing order.
- `album_work_grouping` adds a per-album override, the album's grouping status, and optional composer, work and movement fields. The new `library.set_album_work_grouping` command uses `library_edit` permissions and records an undoable action.
- Older messages still decode. An older album summary defaults to `auto` and `works: false`. API 1.1 has its own frozen set and manifest entries alongside the original API 1.0 bytes. The SDK declarations are generated from the current Schema.

## Error code index

This table covers the current API, including the codes that are new in 1.2. Branch on ContractError code, kind, and structured details. Do not parse the message. ErrorCode is open and ErrorKind is closed. The complete list is checked entry by entry against Rust and the schema.

<!-- error-kinds:start -->
| Kind | Codes |
|---|---|
| conflict | `metadata_candidate_stale`, `cover_recovery_changed`, `output_settings_conflict`, `queue_conflict`, `playlist_conflict`, `entry_not_current`, `action_conflict`, `file_changed`, `rescan_needed` |
| not_found | `cover_recovery_not_found`, `output_device_not_found`, `entry_not_found`, `track_not_found`, `playlist_not_found`, `root_not_found`, `album_not_found`, `artist_not_found`, `job_not_found`, `item_not_found`, `confirmation_not_found`, `nothing_to_undo`, `empty_context`, `action_not_found`, `file_not_found`, `agent_not_found`, `grant_not_found` |
| invalid | `invalid_image`, `image_too_large`, `invalid_json`, `invalid_query`, `out_of_range`, `not_a_directory`, `root_overlaps`, `path_not_unicode`, `playlist_kind_mismatch`, `not_in_trash`, `blank_name`, `not_an_m3u`, `not_a_regular_file`, `unknown_encoding`, `already_exists`, `idempotency_key_reused`, `invalid_request`, `nothing_playing`, `playlist_in_trash`, `already_undone`, `not_grantable`, `invalid_agent_name`, `invalid_location`, `location_not_normal`, `location_changed`, `invalid_tag`, `undo_too_large`, `not_undoable`, `session_ended` |
| forbidden | `metadata_disabled`, `metadata_key_rejected`, `origin_not_allowed`, `confirmation_rejected`, `confirmation_expired`, `path_not_allowed`, `permission_denied` |
| unsupported | `cover_edit_unsupported`, `output_mode_unsupported`, `unknown_command`, `unknown_query`, `unknown_field`, `unknown_variant`, `not_implemented` |
| needs_confirmation | `needs_confirmation` |
| failed | `metadata_offline`, `metadata_metered`, `provider_timeout`, `provider_rate_limited`, `provider_unavailable`, `provider_bad_response`, `output_format_unsupported`, `cover_recovery_required`, `output_device_unavailable`, `exclusive_unavailable`, `root_released`, `core_stopped`, `db`, `io`, `schema_too_new`, `corrupt_data`, `cancelled`, `writer_stopped`, `scan_panicked`, `open_failed`, `unsupported_format`, `decode_error`, `output_failed`, `job_busy`, `storage_full`, `device_storage_full`, `file_missing`, `file_in_use`, `cue_track`, `write_failed`, `file_read_only`, `track_unavailable`, `permissions_unavailable`, `library_damaged` |
| unknown | `unknown` |
<!-- error-kinds:end -->
