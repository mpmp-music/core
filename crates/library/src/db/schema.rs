//! Published schemas and guarded recognition of development databases.
use rusqlite::{Connection, OptionalExtension};

mod fingerprint;
pub(super) mod reset;
#[cfg(all(test, feature = "desktop-fs"))]
pub(crate) use reset::migrate;
pub(crate) use reset::{
    RESET_NOTICE, inspect, notice_backup, notice_lock, prepare_latest, relabel_copy,
};

pub(crate) const LATEST_VERSION: i64 = 7;
pub(crate) const APPLICATION_ID: i64 = i64::from_be_bytes([0, 0, 0, 0, b'M', b'P', b'M', b'P']);
pub(crate) const SCHEMA_SHA256: &str =
    "a0c2e40b19c08cb291dc067e723e1a5bbc82ae09e068a9aaccc95bcfa3438a26";
const V1_SOURCE: &str = include_str!("schema/v1.sql");

/// The schema 1 DDL with LF line endings. The fingerprint covers the SQL text SQLite
/// stores, so a checkout that converted `v1.sql` to CRLF (Git's `core.autocrlf` on
/// Windows) must still create exactly the published schema.
pub(crate) fn v1() -> std::borrow::Cow<'static, str> {
    lf(V1_SOURCE)
}

fn lf(source: &str) -> std::borrow::Cow<'_, str> {
    if source.contains('\r') {
        std::borrow::Cow::Owned(source.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(source)
    }
}

const V2_SOURCE: &str = include_str!("schema/v2.sql");
const V2_INDEXES: &str = include_str!("schema/v2-indexes.sql");
const V2_SHA256: &str = "809ea6ebe1a098a93d05f441c3ca7c01b0a288fe8c2f8ec5b1e04b5ead1ac74e";

const V3_SOURCE: &str = include_str!("schema/v3.sql");
const V3_SHA256: &str = "be8574e205769c9a7d9eb8af2b7dd3484f6176287452ec5e4c41967527ee1ff5";

const V4_SOURCE: &str = include_str!("schema/v4.sql");
const V4_SHA256: &str = "bd1fe19aae1e3037a6249a55219267d05d95cd21d1c50d7240173beecc4bb216";

fn v4_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(V4_SOURCE))
}

fn upgrade_to_v4(conn: &Connection) -> crate::Result<()> {
    v4_ddl(conn)?;
    conn.pragma_update(None, "user_version", 4)?;
    Ok(())
}

const V5_SOURCE: &str = include_str!("schema/v5.sql");
const V5_SHA256: &str = "12ba25e5b28e25bd75c0a87b293c22310d0863d04a56b9cd6b6264dd322b4d10";

fn v5_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(V5_SOURCE))
}

fn upgrade_to_v5(conn: &Connection) -> crate::Result<()> {
    v5_ddl(conn)?;
    conn.pragma_update(None, "user_version", 5)?;
    Ok(())
}

const V6_SOURCE: &str = include_str!("schema/v6.sql");
const V6_SHA256: &str = "589f38a746c0034e6dd9ec24b8aaa6874ede356d183a55868454a1bd4589e761";

fn v6_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(V6_SOURCE))
}

fn upgrade_to_v6(conn: &Connection) -> crate::Result<()> {
    v6_ddl(conn)?;
    // Smart selects these directly. OnImport needs a durable import signal
    // even for files whose directory stamp never changes.
    conn.execute_batch(
        "INSERT OR IGNORE INTO loudness_import
         SELECT track_id FROM track_loudness_failure WHERE code='decode_error';
         DELETE FROM track_loudness_partial WHERE track_id IN
           (SELECT track_id FROM track_loudness_failure WHERE code='decode_error');",
    )?;
    conn.pragma_update(None, "user_version", 6)?;
    Ok(())
}

const V7_SHA256: &str = "46b289d97b547fad0845aed3fba2f69e3da6a57359a918559adaf4137c76cae1";

fn v7_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(include_str!("schema/v7.sql")))
}

fn upgrade_to_v7(conn: &Connection) -> crate::Result<()> {
    v7_ddl(conn)?;
    conn.pragma_update(None, "user_version", LATEST_VERSION)?;
    Ok(())
}

fn v3_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(V3_SOURCE))
}

fn upgrade_to_v3(conn: &Connection) -> crate::Result<()> {
    v3_ddl(conn)?;
    conn.execute_batch(
        "INSERT INTO loudness_import
         SELECT t.id FROM tracks t JOIN roots r ON r.id=t.root_id
         WHERE t.available=1 AND t.hidden=0 AND r.removed=0
           AND NOT EXISTS (SELECT 1 FROM track_loudness l
                           WHERE l.track_id=t.id AND length(l.statistics)=8005);",
    )?;
    conn.pragma_update(None, "user_version", 3)?;
    Ok(())
}

fn v2_ddl(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&lf(V2_SOURCE))?;
    conn.execute_batch(&lf(V2_INDEXES))
}

/// Upgrade in the caller's transaction. No file stamps, search keys or loudness
/// rows change; pending rows are retried independently on subsequent scans.
fn upgrade_to_v2(conn: &Connection) -> crate::Result<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function(
        "backfill_sort_key",
        3,
        FunctionFlags::SQLITE_DETERMINISTIC | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let text = ctx.get::<Option<String>>(0)?;
            let fallback = ctx.get::<Option<String>>(2)?;
            let display = text
                .as_deref()
                .or_else(|| fallback.as_deref().map(crate::types::file_stem));
            Ok(crate::sort_index::sort_key(display, None, ctx.get(1)?))
        },
    )?;
    let result = (|| {
        conn.execute_batch(&lf(V2_SOURCE))?;
        conn.execute_batch(
            "UPDATE tracks SET
                title_sort=backfill_sort_key(title, 0, rel_path),
                artist_sort=backfill_sort_key(artist, 1, NULL),
                album_sort=backfill_sort_key(album, 0, NULL),
                album_artist_sort=backfill_sort_key(album_group_artist, 1, NULL),
                tags_pending=1;
             UPDATE albums SET title_sort=backfill_sort_key(title, 0, NULL), artist_sort=backfill_sort_key(artist, 1, NULL);
             UPDATE artists SET artist_sort=backfill_sort_key(name, 1, NULL);
             UPDATE track_artists SET name_sort=backfill_sort_key(name, 1, NULL);",
        )?;
        conn.execute_batch(&lf(V2_INDEXES))?;
        conn.pragma_update(None, "user_version", 2)?;
        Ok::<_, rusqlite::Error>(())
    })();
    let removed = conn.remove_function("backfill_sort_key", 3);
    result?;
    removed?;
    Ok(())
}

/// Keeps the query planner's statistics current: a full `ANALYZE` when the library has
/// tracks but no statistics yet (a new or migrated database; without them SQLite picks
/// poor plans at scale), else `PRAGMA optimize`, which re-analyzes tables whose size has
/// changed a lot. Run when the database is opened (after migrations) and after each
/// completed scan, on the writer's connection.
pub(crate) fn optimize(conn: &Connection) -> rusqlite::Result<()> {
    let analyzed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1')",
        [],
        |row| row.get(0),
    )? && conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_stat1 WHERE tbl = 'tracks')",
        [],
        |row| row.get(0),
    )?;
    if analyzed {
        conn.execute_batch("PRAGMA optimize = 0x10002")
    } else if conn.query_row("SELECT EXISTS (SELECT 1 FROM tracks)", [], |row| row.get(0))? {
        let started = std::time::Instant::now();
        conn.execute_batch("ANALYZE")?;
        tracing::info!(elapsed = ?started.elapsed(), "library statistics computed");
        Ok(())
    } else {
        Ok(())
    }
}

const RESCAN_KEY: &str = "rescan_recommended";

/// Records that files must be re-read (until the next completed scan). Each request bumps
/// the counter, so a scan clears only the requests it has seen begin.
pub(crate) fn request_rescan(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, 1)
         ON CONFLICT (key) DO UPDATE SET value = value + 1",
        [RESCAN_KEY],
    )
    .map(drop)
}

/// The rescan request counter, if a rescan is recommended.
pub(crate) fn rescan_request(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        [RESCAN_KEY],
        |row| row.get(0),
    )
    .optional()
}

/// Clears the rescan request if it is still the one `seen` when the scan pass began.
pub(crate) fn clear_rescan(conn: &Connection, seen: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE key = ?1 AND value = ?2",
        rusqlite::params![RESCAN_KEY, seen],
    )
    .map(drop)
}

/// Recomputes the `albums` and `artists` rows whose keys the triggers marked dirty. Called
/// by the writer at the end of every transaction that changes `tracks`, so readers always
/// see aggregates that match the tracks.
pub(crate) fn refresh_aggregates(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DELETE FROM albums WHERE album_key IN (SELECT album_key FROM dirty_albums);
         INSERT INTO albums
         SELECT album_key, COALESCE(MIN(album), ''), MIN(album_group_artist), MIN(year), COUNT(*),
                COUNT(DISTINCT COALESCE(disc_no, 1)), SUM(COALESCE(duration_ms, 0)),
                COALESCE(MIN(CASE WHEN has_embedded_art THEN id END),
                         MIN(CASE WHEN has_folder_art THEN id END)),
                MIN(added_at),
                substr(album_key, instr(album_key, char(31)) + 1),
                substr(album_key, 1, instr(album_key, char(31)) - 1),
                COALESCE(MIN(CASE WHEN sort_tag_mask & 4 THEN album_sort END), MIN(album_sort)),
                COALESCE(MIN(CASE WHEN sort_tag_mask & 8 THEN album_artist_sort END), MIN(album_artist_sort)),
                0
         FROM tracks
         WHERE available = 1 AND album_key IN (SELECT album_key FROM dirty_albums)
         GROUP BY album_key;",
    )?;
    crate::works::refresh(conn)?;
    conn.execute_batch("DELETE FROM dirty_albums;

         DELETE FROM artists WHERE artist_norm IN (SELECT artist_norm FROM dirty_artists);
         INSERT INTO artists
         SELECT group_artist_norm, MIN(album_group_artist), COUNT(DISTINCT album_key), COUNT(*),
                COALESCE(MIN(CASE WHEN sort_tag_mask & 8 THEN album_artist_sort END), MIN(album_artist_sort))
         FROM tracks
         WHERE available = 1 AND group_artist_norm <> ''
           AND group_artist_norm IN (SELECT artist_norm FROM dirty_artists)
         GROUP BY group_artist_norm;
         DELETE FROM dirty_artists;",
    )
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "desktop-fs"))]
mod crash_tests;
