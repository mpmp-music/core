[English](../api-v1-changes.md) · 本文为英文版的译文，如有出入以英文版为准。

# API 1 变更记录

当前 API **1.2**（`CONTRACT_VERSION=1`、`CONTRACT_MINOR=2`）仍在开发，还没有冻结。最近发布的 API **1.1** 配套 SDK **1.1.0**。应用版本独立。

当前能力和消息见 [guarantees](../../crates/core/src/guarantees.md)、[Schema](../contract.schema.json) 与[当前样本](../../crates/core/tests/golden/current)。

## API 1.2（开发中）

### 元数据和歌词

- `metadata_providers` 新增 `metadata_settings`、`metadata_status` 和 `metadata_candidates`。查询预览前要另外确认有 `metadata_candidate_preview`，早先的 core 能列出候选但不能预览。只有配置了网络传输的 core 才会报告 `online_lyrics`。LRCLIB 和联网开关默认都是关的，设备是否联网由宿主另行报告。开启前要向用户说明：搜索 LRCLIB 会发送歌名和歌手署名，也可能发送其他写法或署名的一部分；手动搜索可以只发歌名；最后的精确查找还会发送秒级时长；按已知记录获取时只发送 LRCLIB 编号。专辑名不会发出。歌名来自文件名时，必须明确给出搜索词。
- 歌词候选可带 `merged_count`（合并了多少个不同的来源编号，包括代表自己，只有一条记录时省略）和 `in_use`（其中任意一条已钉选或正在使用）。先合并文字和逐行时间都相同的结果，再按 20 行截取。
- 歌词候选还有四个字段，早先的 core 可能不返回：`script`（无法判断时为 `unknown`）、`word_synced`、`line_count` 和 `excerpt`（最多三段，每段不超过 80 个 Unicode 标量值）。文字种类按演唱行计算，同时显示的翻译也算在内。含假名的日文为 `kana`，日文与罗马字逐行交替时为 `mixed`。在线歌词要有过半数的演唱行各含至少两个带时间的片段，才会标为 `word_synced` 和 `enhanced_lrc`。某一行只要有两个以上片段，即使整体是 `lrc` 也保留 `words`；只有一个片段的行省略。预览传入 `target` 和 `candidate_id`，返回的 `lines` 含 `text` 和可为空的 `start_ms`，未计入用户的延迟设置。译文紧跟原文，时间相同。预览只读取当前这批候选，过期或被替换后返回 `metadata_candidate_stale`。
- 歌词页出现时宿主可以发送 `ensure`。它跳过自动查找的一秒等待，并与播放触发的同一查找合并。如果手动搜索正在进行，回执返回那次作业的 ID，`changed` 为 `false`。LRCLIB 的逐字时间保存为增强 LRC。
- `playback_lyrics` 返回按播放时间换算好的行和字，不含原始文本。行的可选字段 `end_ms` 表示最后一个片段的结束时间，时间基准与 `start_ms` 相同。本机增强 LRC 的收尾时间和 LRCLIB 的行尾时间在解析和缓存后都会保留，不知道结束时间时省略。不要再叠加 CUE 偏移。`lyrics_offset` 支持 −10000 到 10000 毫秒的延迟。两个字段都可为空但都要发送：曲目为空表示全局默认值，延迟为空表示恢复继承，或把全局默认值归零。
- 只有 Ui 可以更改设置、搜索、`ensure`、选择 `auto`、`never` 或 `pin`、取消元数据作业和清除缓存。`set_metadata_network_state` 可由 Ui 和 System 发送。收到 `metadata_changed` 后重新查询受影响的目标；收到 `metadata_settings_changed` 或需要重新同步时，重新查询设置和所有可见目标。搜索候选十分钟后过期。清除缓存会保留钉选、延迟、设置和服务的冷却时间。
- 作业类型 `metadata` 报告状态和候选数量。来源出错时，错误可带 `details.provider` 和 Unix 毫秒时间 `details.retry_at_ms`。
- 用 `metadata_changed.job` 与查找回执里的 `job` 对应来判断作业结束。查询到的状态只在作业进行时带 `job`。新的搜索取代旧作业时，旧作业收到状态为已取消的 `job_finished`，目标直接进入新的搜索。漏掉事件时用作业查询恢复。

### 艺人图片

- 当 `Snapshot.features` 含 `artist_cover_fallback` 时，可查询 `{type: "artist_cover", view?, name, exclude?}`。视图与 `artist_albums` 一致，默认 `album_group`。名字上限为 `limits.max_artist_name_bytes` 个 UTF-8 字节。响应 `{type: "artist_cover", album, track}` 包含专辑键和曲目 ID，候选用尽时两者均为 null。
- 宿主用 `cover_thumbnail(track, max_edge)` 取图。读取或解码失败、无图时，把该 ID 加入 `exclude`，带上本次选图中**所有**失败的 ID 重新查询。重新选图或曲库变化后从空列表开始。core 会先试同一专辑的其他曲目。查询只读取本机曲库。
- 当能力含 `artist_images` 时，`artist_image { view, name }` 返回本机专辑封面、附尺寸及署名的已存照片，或空图和状态。受信宿主用图片修订令牌读取字节。Ui 用状态修订令牌设置 `auto`、`never` 或 `album_cover`。清除缓存和扫描都会保留为艺人选的图片。列表只查询本机曲库和应用私有缓存，无关写入不会改变图片引用。
- 艺人人物候选可带 `matched_albums`，最多三个匹配的本机专辑名，发行年份也相符的排在前面。专辑名不会发给来源。候选还可带 `matched_name`，即带括号的名字中第一个等于此人本名或别名的部分（「BTS（防弹少年团）」中的「BTS」），整个名字都相符时省略。
- `online_artist_images` 允许 Ui 对艺人执行 `ensure`、`search`、`images` 和 `preview`。来源 `theaudiodb` 默认关闭，需要用户自己的密钥，也需要打开全局联网开关。人物和图片候选只是临时结果，图片预览经由受信宿主的二进制接口读取。用当前状态修订令牌钉选人物或照片，或进入 `review`。照片过期后，在后台重新核对期间继续显示原照片和署名。曲目或专辑变化时，只要 MusicBrainz ID 没有冲突就保留照片。艺人列表仍然只读取本机曲库和缓存。
- core 对艺人照片做过转码或缩放时，署名里的说明固定为 `Re-encoded` 和 `Resized for smaller display sizes`。
- TheAudioDB 是唯一的在线艺人照片来源，使用由 Ui 管理的私有密钥，并且只查找已确认 MusicBrainz 身份的艺人。设置只公开是否有密钥及上次检查的结果。以前钉选在本机的图片保留署名。待查统计含 `failed` 和 `excluded`。图片存储已满时，后台查找以 `storage_full` 暂停。
- 用户开启过的艺人图片来源已不存在时，`metadata_settings` 带 `artist_source_replaced: true`。Ui 用新命令 `dismiss_artist_source_notice` 关闭提示，启用 TheAudioDB 也会清除。
- 新错误码 `device_storage_full` 表示设备空间不足，出现在元数据结果和待查统计的 `blocked` 中。`storage_full` 仍指图片存储自身的上限。
- `artist_photo_backlog` 把 `review` 计入 `excluded`，把已认定人物但还没有图片的艺人计入 `remaining`。中断后的短暂等待也计入 `remaining`，但不列入 `next`。`blocked` 有值或来源关闭时，计数仍是实际值。
- `metadata_custom_files` 让受信宿主为目标暂存图片，再设为 `custom` 自选图。`artist_photo_backlog` 新增本机的待查和待选择查询，并以较低优先级在后台查找。两个查询都可带 `view`（默认 `album_group`），为 `person` 时按人物统计并列出人物名。专辑分组页上明确选过的图片，以及自动页当前显示的图、没找到的结果和待选择的问题，会一次性复制到同名人物页。`AlbumSummary` 可带 `artists`，即署名中的各个人物，用于从专辑进入人物页。

### 歌单封面

- 歌单摘要新增 `cover_tracks`，最多四个有封面的曲目 ID，来自不同的专辑分组，按在歌单中首次出现的顺序排列，不可用的曲目跳过。智能歌单按保存的查询顺序只看前 256 个结果，并受 `max_tracks` 限制。每个 ID 都用普通的曲目封面接口取图：有四个时拼成四格，一到三个时用第一张，空数组表示没有封面。封面和标签写入后也会发出 ID 列表为空的 `playlists_changed`，提醒客户端刷新摘要。

### 队列和播放限制

- `move_after_current` 把选中的条目按队列顺序移到当前条目之后。请求带 `entries`、`expected_revision` 和 `expected_current`。当前条目和重复项会忽略，任何一个条目不存在则整次拒绝，队列没有当前条目时返回 `nothing_playing`。整次移动只产生一个队列版本，可用 `undo` 撤销。随机播放的顺序不变。
- `queue.failed_upcoming` 按播放顺序列出接下来预计无法播放的条目，没有时省略。
- `playback_limits` 的响应带已发布快照的 `seq`，没有定时器时也一样。剩余时长在查询时按 core 的播放时钟取值。
- 快照和 `queue_changed` 事件可带 `queue.context`，内容是来源类型和可选的显示名称。队列中的位置仍用从 0 开始的 `current_index` 和 `entry_count` 表示。

### 搜索

- `search` 查询和搜索播放上下文可带 `fields`。`names` 只匹配歌名和歌手，默认的 `all` 保持原来的范围。专辑和艺人结果不受影响。

### 信号路径

- `signal_path.source.decoder` 报告小写的编码名称，以及实际打开文件的解码器。
- `signal_path.output_latency` 报告后端输出流的延迟，单位毫秒，能取得回调缓冲长度时一并返回。按缓冲时长估算的值标记 `estimated: true`，后端没有可用数据时为 null。
- 更新锁定的 core 契约后，用 `npm run gen:types --prefix apps/desktop/sdk` 重新生成 SDK 声明和运行时 Schema。

### 响度测量

- `loudness_policy` 在快照中新增 `audio.loudness_policy`，并新增命令 `set_loudness_policy`。宿主可以用 `ui` 或 `system` 身份发送 `set_device_conditions`。
- `loudness_queue` 新增有顺序的手动队列，用 `enqueue_loudness`、`pause_loudness`、`resume_loudness` 和 `clear_loudness_queue` 管理。继续测量，或用户向空队列加入歌曲时，当前的系统暂停条件会被忽略，直到该条件解除。用户暂停后再加入歌曲仍保持暂停。导入时加入的歌曲服从系统暂停。`loudness_status` 和 `loudness_queue_changed` 都用 `manual.done` 和 `manual.total` 报告整个队列的进度，重启后仍保留。`manual.fraction` 是当前曲目的进度。
- `loudness_partial` 在 `loudness` 结果中新增可选的帧进度。智能测量保存结果时，照常发出曲目和曲库变化通知。
- `loudness_status` 用 `failed` 单独统计失败的曲目，并按曲目 ID 顺序在 `failures` 中列出最多 1000 条及错误码。文件失败计入 `manual.done`。队列自然完成时，最后一次 `loudness_queue_changed` 报告完成时的总数。空队列的状态查询和清空操作都报告进度为零。清空会保留失败记录。
- 每条 `LoudnessFailure` 保留 `track` 和 `code`，新增可选的 `detail`（已去除敏感内容的诊断文字，最多 200 个 UTF-8 字节）和 `failed_at_ms`（Unix 毫秒），旧记录的这两项为 null。程序应按 `code` 分支，文字只供诊断。队列未暂停且等待重试时 `retrying` 为 `true`。重试成功或产生新的失败之前，原来的失败只计入 `failed`，暂停和清空都不改变它。
- 音频有修复或跳过的部分但结果可用时，`LoudnessInfo` 带 `analysis_incomplete: true`，并算作已测量。缺少该字段表示 `false`。未测完的部分进度仍算未完成。读取中断或丢包时不会写入完整波形缓存。升级前留下的 `decode_error` 会由智能扫描或导入扫描用新的分析器重试一次，升级后才开启导入扫描也一样。
- `enqueue_loudness` 的范围 `retry_failed` 在同一事务中选取目前所有可用曲目的失败记录，1000 条的上限只影响显示。手动重试会丢弃失败时的部分进度。临时的访问和读取失败仍会自动重试，每个入队版本最多尝试五次，来源前后给出的文件信息不一致也算一次，之后移出队列。临时失败的次数和自动重扫的上限在重启后保留。数据库恢复和智能扫描各有自己的次数。`manual.deferred` 统计这些被移出的条目，直到清空或开始下一批，它们以后仍可被自动扫描。
- `loudness_status.batch_pending` 是按宿主的批量策略可以测量的歌曲数，`outside_queue` 是其中还不在手动队列里的数量。处于 `waiting` 时，`waiting_for` 给出原因（`playback`、`checkpoint`、`rescan`、`retry`、`access` 或 `decoder`），`next_check_at_ms` 给出 Unix 毫秒时间。自然完成的通知不受进度限流影响。
- `gain_data` 为 `failed` 的曲目不再进入待测扫描和列表检查，直到文件版本变化、用户重试，或用户明确把曲目或专辑加入队列。播放时仍可使用 ReplayGain 标签。
- `loudness_needed` 为每个曲目行新增 `gain_data`，并新增只读查询 `{type: "loudness_needed", list}`，返回 `{type: "loudness_needed", needed: boolean}`。`list` 可以是队列、曲库的歌曲列表或已有的播放上下文。完整的测量结果优先于完整的 ReplayGain 标签，只有部分进度时算 `none`。

### 备份与恢复

- 有 `backup_restore` 时，受信 Ui 可发送 `export_backup`、`inspect_backup` 和 `restore_backup`。检查备份后，回执的 `backup` 给出各类数量、没有匹配到的歌曲、跳过的内容和 `token`。用户确认后把该令牌作为 `expected` 发送，文件或曲库有变化时令牌失效。
- 恢复前会先为即将被替换的数据保存一份安全副本。报告里有 `safety_id`，以 `safety:<safety_id>` 为路径再次检查并恢复，即可撤销。`safety_backups` 列出保留的副本和对应的报告。
- `host` 携带应用自己的可迁移设置。恢复完成后，以及启动时查到 `pending_restore` 时，把设置一次性写入磁盘，再发送 `acknowledge_restore`。确认之前不能再次恢复。
- Agent 不能使用这些命令。备份文件含私人的播放记录。

## API 1.1

- `library_sections` 新增 `library.sections` 查询以及专辑、艺人、曲目的可选 `index_key`。字母排序采用排序标签和转写键。缺失值在升降序中均在最后，没有分段。搜索相关度顺序保持原样。
- `album_work_grouping` 新增专辑分组设置和实际分组状态，以及曲目的可选作曲家、作品、乐章字段。命令 `library.set_album_work_grouping` 按 `library_edit` 授权并记录可撤销动作。
- 旧消息可继续解码。旧专辑摘要的分组设置默认为 `auto`，`works` 默认为 `false`。API 1.1 追加独立冻结集和清单条目，保留 API 1.0 冻结原字节。SDK 声明由当前 Schema 生成。

## 错误码索引

此表对应当前 API，包括 1.2 新增的错误码。ContractError 按 code/kind 与结构化 details 分支，不解析 message；ErrorCode 开放，ErrorKind 封闭。完整清单与 Rust/Schema 逐项核对。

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
