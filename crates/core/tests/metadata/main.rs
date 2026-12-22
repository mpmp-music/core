//! End-to-end tests through the public JSON path, real catalog and an in-memory service.
use mpmp_core::{
    CoreConfig, CoreHandle, SubscribeOptions,
    contract::{Event, Origin},
    metadata::{
        Clock, Options,
        provider::{Endpoint, Reply, Response, Transport},
    },
};
use mpmp_media_io::FileResolver;
use mpmp_test_support::core::null_output;
use serde_json::{Value as V, json};
use std::{
    collections::VecDeque,
    fs,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

mod artist_images;
mod connection;
mod covers;
mod lrclib;
mod online_artists;
mod online_lyrics;
mod plain;
mod scheduling;

const GET: &str = include_str!("../../../../test-data/metadata/get.json");
const SEARCH: &str = include_str!("../../../../test-data/metadata/search.json");
const DAY: i64 = 86_400_000;
static SERIAL: Mutex<()> = Mutex::new(());
static START: OnceLock<Instant> = OnceLock::new();
// Process-wide service cooldowns outlive each fixture. Give independent
// tests non-overlapping wall-clock intervals, including TTL jumps.
static NEXT_EPOCH: AtomicI64 = AtomicI64::new(1830000000000);
static ELAPSED: AtomicU64 = AtomicU64::new(0);

struct FakeClock(AtomicI64);
impl Clock for FakeClock {
    fn unix_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
    fn now(&self) -> Instant {
        *START.get_or_init(Instant::now) + Duration::from_millis(ELAPSED.load(Ordering::Relaxed))
    }
    fn sleep(&self, d: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        ELAPSED.fetch_add(d.as_millis() as u64, Ordering::Relaxed);
        self.0.fetch_add(d.as_millis() as i64, Ordering::Relaxed);
        Box::pin(async {})
    }
}

#[derive(Default)]
struct MockHttp {
    client: OnceLock<()>,
    builds: AtomicU64,
    replies: Mutex<VecDeque<Option<Response>>>,
    requests: Mutex<Vec<Endpoint>>,
    before_submit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_send: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    hold_reply: Mutex<Option<Arc<tokio::sync::Notify>>>,
}
impl Transport for MockHttp {
    fn prepare(&self) -> Result<(), mpmp_core::metadata::provider::ProviderError> {
        if let Some(hook) = self.before_submit.lock().unwrap().take() {
            hook();
        }
        Ok(())
    }

    fn get<'a>(
        &'a self,
        req: Endpoint,
        _: &'a std::sync::atomic::AtomicBool,
    ) -> Reply<'a, Response> {
        let hold = self.hold_reply.lock().unwrap().take();
        self.requests.lock().unwrap().push(req);
        if let Some(hook) = self.on_send.lock().unwrap().take() {
            hook();
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected outbound request");
        Box::pin(async move {
            self.client.get_or_init(|| {
                self.builds.fetch_add(1, Ordering::Relaxed);
            });
            if let Some(hold) = hold {
                hold.notified().await;
            }
            match reply {
                Some(r) => Ok(r),
                None => std::future::pending().await,
            }
        })
    }
}
impl MockHttp {
    fn push(&self, status: u16, body: &str, retry: Option<String>) {
        self.replies.lock().unwrap().push_back(Some(Response {
            status,
            content_type: "application/json; charset=utf-8".into(),
            retry_after: retry,
            chunks: body.as_bytes().chunks(31).map(Vec::from).collect(),
        }));
    }
    fn search_row(&self, row: &str) {
        self.push(200, &format!("[{row}]"), None);
    }
    fn empty_searches(&self, n: usize) {
        for _ in 0..n {
            self.push(200, "[]", None);
        }
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
fn wait(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(8), "timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
}
struct Fixture {
    _serial: std::sync::MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
    http: Arc<MockHttp>,
    clock: Arc<FakeClock>,
}
impl Fixture {
    fn new() -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        ELAPSED.fetch_add(61_000, Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let music = dir.path().join("music");
        fs::create_dir(&music).unwrap();
        let path = dir.path().join("library.db");
        let lib = mpmp_library::Library::open(&path).unwrap();
        let root = lib
            .add_root(&music, mpmp_library::ActionMeta::new("ui"))
            .unwrap()
            .value;
        let conn = rusqlite::Connection::open(path).unwrap();
        for n in 1..=3 {
            let filename = format!("private{n}.flac");
            fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../engine/tests/fixtures/sine44_a.flac"),
                music.join(&filename),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tracks(id,root_id,rel_path,size,mtime_ms,title,artist,album,
                    album_key,duration_ms,added_at,updated_at,lossless)
                 VALUES(?1,?2,?3,1,1,?4,'Blue Desk & Amber','Fold','fold',182400,0,0,1)",
                rusqlite::params![n, root.0, filename, (n != 3).then_some("Paper Wheel")],
            )
            .unwrap();
        }
        drop(conn);
        drop(lib);
        Self {
            _serial: serial,
            dir,
            http: Arc::default(),
            clock: Arc::new(FakeClock(AtomicI64::new(
                NEXT_EPOCH.fetch_add(100 * DAY, Ordering::Relaxed),
            ))),
        }
    }
    fn core(&self) -> CoreHandle {
        self.core_at(self.dir.path())
    }
    fn core_at(&self, dir: &Path) -> CoreHandle {
        self.core_with_transport(dir, self.http.clone())
    }
    fn core_with_transport(&self, dir: &Path, transport: Arc<dyn Transport>) -> CoreHandle {
        let lib = mpmp_library::Library::open(&dir.join("library.db")).unwrap();
        CoreHandle::start(
            Box::new(null_output()),
            Arc::new(FileResolver),
            Arc::new(lib),
            CoreConfig {
                startup_scan_by_host: true,
                automatic_loudness_scan: Some(false),
                state_file: Some(dir.join("queue.json")),
                metadata: Options {
                    transport: Some(transport),
                    clock: Some(self.clock.clone()),
                },
                ..Default::default()
            },
        )
        .unwrap()
    }
    fn sidecar(&self, text: &str) {
        fs::write(self.dir.path().join("music/private1.lrc"), text).unwrap();
    }
}
fn cmd(core: &CoreHandle, value: V) -> V {
    let response: V = serde_json::from_str(&core.execute_json(
        &json!({"request_id":1,"command":value}).to_string(),
        Origin::Ui,
    ))
    .unwrap();
    response["result"].clone()
}
fn ok(core: &CoreHandle, v: V) -> V {
    let r = cmd(core, v);
    assert_eq!(r["type"], "ok", "{r}");
    r
}
fn q(core: &CoreHandle, value: V) -> V {
    serde_json::from_str(&core.query_json(&value.to_string())).unwrap()
}
fn lookup(track: i64, search: bool) -> V {
    let action = if search {
        json!({"type":"search","provider":"lrclib"})
    } else {
        json!({"type":"ensure"})
    };
    json!({"type":"lookup_metadata","target":{"type":"lyrics","track":track},"action":action})
}
fn finish(c: &CoreHandle, id: &V) -> V {
    assert!(id.is_number(), "{id}");
    let query = json!({"type":"job","job":id});
    wait(|| q(c, query.clone())["job"]["state"] != "running");
    q(c, query)["job"].clone()
}
fn enable(c: &CoreHandle) {
    ok(
        c,
        json!({"type":"set_metadata_provider","provider":"lrclib","enabled":true}),
    );
    ok(
        c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    net(c, "unmetered");
}
fn net(c: &CoreHandle, state: &str) {
    ok(
        c,
        json!({"type":"set_metadata_network_state","state":state}),
    );
}
fn playing_barrier(c: &CoreHandle) {
    wait(|| q(c, json!({"type":"snapshot"}))["snapshot"]["state"] == "playing");
    // Playing may be published before check_metadata records the start.
    // The actor processes this no-op command only after finishing that turn.
    net(c, "unmetered");
}
fn playback(c: &CoreHandle) -> V {
    q(c, json!({"type":"playback_lyrics","track":1}))
}
fn candidates(c: &CoreHandle) -> V {
    q(
        c,
        json!({"type":"metadata_candidates","target":{"type":"lyrics","track":1}}),
    )
}
fn choose(c: &CoreHandle, batch: &V, choice: V) -> V {
    cmd(
        c,
        json!({
            "type":"set_metadata_choice", "target":{"type":"lyrics","track":1},
            "expected_revision":batch["revision"], "choice":choice,
        }),
    )
}
#[test]
fn gates_never_infer_consent_and_local_wins() {
    let f = Fixture::new();
    let c = f.core();
    let settings = json!({"type":"metadata_settings"});
    assert_eq!(q(&c, settings.clone())["network_enabled"], false);
    assert_eq!(q(&c, settings)["network_state"], "unavailable");
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_disabled"
    );
    ok(
        &c,
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":false}),
    );
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_disabled"
    );
    enable(&c);
    for (state, code) in [
        ("offline", "metadata_offline"),
        ("metered", "metadata_metered"),
        ("unavailable", "metadata_offline"),
    ] {
        net(&c, state);
        assert_eq!(cmd(&c, lookup(1, true))["error"]["code"], code);
    }
    net(&c, "unmetered");
    assert_eq!(
        choose(&c, &candidates(&c), json!({"type":"never"}))["type"],
        "ok"
    );
    assert_eq!(
        cmd(&c, lookup(1, true))["error"]["code"],
        "metadata_disabled"
    );
    assert_eq!(
        choose(&c, &candidates(&c), json!({"type":"auto"}))["type"],
        "ok"
    );
    for search in [true, false] {
        assert_eq!(
            cmd(&c, lookup(3, search))["error"]["code"],
            "invalid_request"
        );
    }
    f.sidecar("[00:01]This text stays here.");
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    fs::remove_file(f.dir.path().join("music/private2.flac")).unwrap();
    assert_eq!(cmd(&c, lookup(2, false))["type"], "err");
    assert_eq!(f.http.count(), 0);
}

#[test]
fn accepted_body_is_private_offline_and_expires_without_renewal() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["outcome"]["report"]["state"], "ready", "{job}");
    assert!(matches!(
        &f.http.requests.lock().unwrap()[0],
        Endpoint::Search { track_name, artist_name }
            if track_name == "Paper Wheel" && artist_name == "Blue Desk & Amber"
    ));
    let p = playback(&c);
    assert_eq!(p["lyrics"]["cached"], true, "{p}");
    assert!(p["lyrics"].get("raw").is_none());
    assert!(q(&c, json!({"type":"lyrics","track":1}))["lyrics"].is_null());
    let fetched = f.clock.unix_ms();
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "offline");
    f.clock.0.store(fetched + 30 * DAY - 1, Ordering::Relaxed);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    f.sidecar("A closer note");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    fs::remove_file(f.dir.path().join("music/private1.lrc")).unwrap();
    f.clock.0.fetch_add(1, Ordering::Relaxed);
    assert!(playback(&c)["lyrics"].is_null());
    assert_eq!(
        fs::read_dir(f.dir.path().join("lyrics/cache"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(f.http.count(), 1);
}

#[test]
fn search_never_adopts_pin_survives_clear_and_refetches_only_by_id() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.sidecar("[00:02]Window");
    f.http.push(200, SEARCH, None);
    let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(job["outcome"]["report"]["candidate_count"], 2, "{job}");
    let batch = candidates(&c);
    assert_eq!(batch["candidates"][0]["format"], "plain");
    assert!(batch.to_string().contains("paper spoke"));
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    let pin = json!({"type":"pin","candidate_id":batch["candidates"][0]["candidate_id"]});
    assert_eq!(choose(&c, &batch, pin.clone())["type"], "ok");
    assert_eq!(
        choose(&c, &batch, pin)["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    // A rescan changing title invalidates automatic matches, not a user-selected ID.
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute(
        "UPDATE tracks SET title='New title', metadata_revision=metadata_revision+1 WHERE id=1",
        [],
    )
    .unwrap();
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    ok(&c, json!({"type":"clear_metadata_cache"}));
    assert_eq!(playback(&c)["status"]["mode"], "pin");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    let a: V = serde_json::from_str(SEARCH).unwrap();
    f.http.push(200, &a[0].to_string(), None);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(matches!(
        &f.http.requests.lock().unwrap()[..],
        [Endpoint::Search { .. }, Endpoint::ById(76)]
    ));
    assert_eq!(playback(&c)["lyrics"]["format"], "plain");
}

#[test]
fn instrumental_is_success_and_negative_cache_requires_complete_plan() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.empty_searches(3);
    assert_eq!(
        finish(&c, &ok(&c, lookup(1, false))["job"])["outcome"]["report"]["state"],
        "not_found"
    );
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    f.clock.0.fetch_add(7 * DAY, Ordering::Relaxed);
    f.http.push(
        200,
        r#"[{"id":91,"trackName":"Paper Wheel","artistName":"Blue Desk & Amber",
            "duration":182.4,"instrumental":true}]"#,
        None,
    );
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let p = playback(&c);
    assert_eq!(p["instrumental"], true, "{p}");
    assert!(p["lyrics"].is_null());
    assert_eq!(f.http.count(), 4);
    assert!(!f.dir.path().join("lyrics/cache").exists());
}

#[test]
fn backoff_survives_restart_and_clear() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.push(503, "", Some("60".into()));
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    let due = job["outcome"]["error"]["details"]["retry_at_ms"]
        .as_i64()
        .unwrap();
    assert!(due >= f.clock.unix_ms() + 60_000);
    ok(&c, json!({"type":"clear_metadata_cache"}));
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    drop(c);
    let c = f.core();
    net(&c, "unmetered");
    assert_eq!(
        finish(&c, &ok(&c, lookup(1, false))["job"])["outcome"]["error"]["code"],
        "provider_rate_limited"
    );
    assert_eq!(f.http.count(), 1);
    f.clock.0.store(due, Ordering::Relaxed);
    f.http.push(
        429,
        "",
        Some(httpdate::fmt_http_date(
            std::time::UNIX_EPOCH + Duration::from_millis(due as u64 + 30000),
        )),
    );
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(
        job["outcome"]["error"]["details"]["retry_at_ms"]
            .as_i64()
            .unwrap()
            >= due + 29000
    );
}

#[test]
fn cancelled_and_cleared_jobs_cannot_publish() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    for n in 1..=3 {
        f.http.replies.lock().unwrap().push_back(None);
        let id = ok(&c, lookup(1, false))["job"].clone();
        wait(|| f.http.count() == n);
        assert_eq!(ok(&c, lookup(1, false))["job"], id);
        match n {
            1 => {
                ok(&c, json!({"type":"cancel_metadata","job":id}));
            }
            2 => {
                ok(&c, json!({"type":"clear_metadata_cache"}));
            }
            _ => net(&c, "offline"),
        }
        assert_eq!(finish(&c, &id)["state"], "cancelled");
        assert!(playback(&c)["lyrics"].is_null());
    }
}

#[test]
fn automatic_lookup_waits_for_play_and_cancels_on_switch() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    f.http.replies.lock().unwrap().push_back(None);
    ok(
        &c,
        json!({"type":"play","context":{"type":"tracks","tracks":[1,2]}}),
    );
    playing_barrier(&c);
    assert_eq!(f.http.count(), 0);
    ELAPSED.fetch_add(1100, Ordering::Relaxed);
    wait(|| f.http.count() == 1);
    let job = events
        .try_iter()
        .find_map(|e| match e.event {
            Event::MetadataChanged { job: Some(job), .. } => {
                assert!(e.origin.is_none());
                Some(job)
            }
            _ => None,
        })
        .unwrap();
    ok(&c, json!({"type":"next"}));
    assert_eq!(finish(&c, &json!(job))["state"], "cancelled");
    assert!(playback(&c)["lyrics"].is_null());
}

#[test]
fn offsets_are_required_nullable_bounded_and_do_not_mutate_local_text() {
    let f = Fixture::new();
    let c = f.core();
    f.sidecar("[offset:+200]\n[00:01.00]Wind\n[00:01.50]Wheel");
    let before = q(&c, json!({"type":"lyrics","track":1}));
    for n in [-10001, 10001] {
        assert_eq!(
            cmd(
                &c,
                json!({"type":"set_lyrics_offset","track":null,"delay_ms":n})
            )["error"]["details"]["field"],
            "command.delay_ms"
        );
    }
    assert_eq!(
        cmd(&c, json!({"type":"set_lyrics_offset","track":1}))["error"]["code"],
        "invalid_request"
    );
    ok(
        &c,
        json!({"type":"set_lyrics_offset","track":null,"delay_ms":-10000}),
    );
    let p = playback(&c);
    for i in [0, 1] {
        assert_eq!(p["lyrics"]["lines"][i]["start_ms"], 0);
    }
    ok(
        &c,
        json!({"type":"set_lyrics_offset","track":1,"delay_ms":0}),
    );
    assert_eq!(playback(&c)["lyrics"]["lines"][0]["start_ms"], 800);
    ok(
        &c,
        json!({"type":"set_lyrics_offset","track":1,"delay_ms":null}),
    );
    assert_eq!(playback(&c)["effective_delay_ms"], -10000);
    assert_eq!(q(&c, json!({"type":"lyrics","track":1})), before);
    assert_eq!(f.http.count(), 0);
}

#[test]
fn malformed_contradictory_and_oversized_replies_are_not_negative_hits() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.push(200, "{", None);
    f.http.search_row(&GET.replace("false", "true"));
    f.http.replies.lock().unwrap().push_back(Some(Response {
        status: 200,
        content_type: "application/json".into(),
        retry_after: None,
        chunks: vec![vec![b' '; 8 << 20], vec![b' ']],
    }));
    f.http.search_row(GET);
    for n in 1..=3 {
        let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
        assert_eq!(job["outcome"]["error"]["code"], "provider_bad_response");
        assert_eq!(f.http.count(), n);
    }
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
}

#[test]
fn bounded_retry_and_expiring_manual_results_do_not_change_auto_cache() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let snap = q(&c, json!({"type":"snapshot"}));
    assert!(
        snap["snapshot"]["features"]
            .as_array()
            .unwrap()
            .contains(&json!("online_lyrics"))
    );
    let start = f.clock.unix_ms();
    f.http.push(429, "", Some("3".into()));
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(f.clock.unix_ms() >= start + 3000);
    f.http.push(200, SEARCH, None);
    let mut manual = lookup(1, true);
    manual["action"]["terms"] =
        json!({"type":"lyrics","title":"A song","artist":"Agency","album":"Will not travel"});
    finish(&c, &ok(&c, manual)["job"]);
    assert!(
        matches!(&f.http.requests.lock().unwrap()[2], Endpoint::Search{track_name, artist_name}
        if track_name=="A song" && artist_name=="Agency")
    );
    let batch = candidates(&c);
    let pin = json!({"type":"pin","candidate_id":batch["candidates"][0]["candidate_id"]});
    f.clock.0.fetch_add(600_000, Ordering::Relaxed);
    assert_eq!(
        choose(&c, &batch, pin)["error"]["code"],
        "metadata_candidate_stale"
    );
    assert_eq!(candidates(&c)["candidates"], json!([]));
    assert_eq!(playback(&c)["lyrics"]["format"], "lrc");
    assert_eq!(f.http.count(), 3);
}

#[test]
fn mixed_preference_save_failure_only_revokes_permissions() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let path = f.dir.path().join("metadata-settings.json");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let update = json!({"type":"set_metadata_network","enabled":false,"allow_metered":true});
    assert_eq!(cmd(&c, update.clone())["error"]["code"], "io");
    let prefs = q(&c, json!({"type":"metadata_settings"}));
    assert_eq!(prefs["network_enabled"], false);
    assert_eq!(prefs["allow_metered"], false);
    assert_eq!(
        cmd(&c, lookup(1, false))["error"]["code"],
        "metadata_disabled"
    );
    fs::remove_dir(path).unwrap();
    ok(&c, update);
    assert_eq!(
        q(&c, json!({"type":"metadata_settings"}))["allow_metered"],
        true
    );
    assert_eq!(f.http.count(), 0);
}

#[test]
fn shutdown_drops_the_pending_provider_future() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.replies.lock().unwrap().push_back(None);
    ok(&c, lookup(1, false));
    wait(|| f.http.count() == 1);
    c.shutdown_with_result(Duration::from_secs(3)).unwrap();
    assert_eq!(f.http.count(), 1);
}

#[test]
fn only_ui_can_start_work_or_change_consent_and_system_can_report_connectivity() {
    let f = Fixture::new();
    let c = f.core();
    let run = |cmd: &V, origin| {
        let v: V = serde_json::from_str(
            &c.execute_json(&json!({"request_id":1,"command":cmd}).to_string(), origin),
        )
        .unwrap();
        v["result"].clone()
    };
    let net_state = json!({"type":"set_metadata_network_state","state":"unmetered"});
    for command in [
        json!({"type":"set_metadata_provider","provider":"lrclib","enabled":true}),
        json!({"type":"set_metadata_network","enabled":true,"allow_metered":true}),
        json!({"type":"set_lyrics_offset","track":1,"delay_ms":20}),
        lookup(1, false),
        json!({
            "type":"set_metadata_choice", "target":{"type":"lyrics","track":1},
            "expected_revision":"r1", "choice":{"type":"never"},
        }),
        json!({"type":"cancel_metadata","job":1}),
        json!({"type":"clear_metadata_cache"}),
        net_state.clone(),
    ] {
        for origin in [
            Origin::MediaControls,
            Origin::Remote {
                device: "mock".into(),
            },
            Origin::System,
        ] {
            let r = run(&command, origin.clone());
            if command == net_state && origin == Origin::System {
                assert_eq!(r["type"], "ok");
            } else {
                assert_eq!(r["error"]["code"], "origin_not_allowed", "{r}");
            }
        }
    }
    assert_eq!(f.http.count(), 0);
}

#[test]
fn releasing_root_or_replacing_choice_prevents_late_publication() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    for n in 1..=2 {
        f.http.replies.lock().unwrap().push_back(None);
        let id = ok(&c, lookup(1, false))["job"].clone();
        wait(|| f.http.count() == n);
        if n == 1 {
            assert_eq!(
                choose(&c, &candidates(&c), json!({"type":"never"}))["type"],
                "ok"
            );
            assert_eq!(
                choose(&c, &candidates(&c), json!({"type":"auto"}))["type"],
                "ok"
            );
        } else {
            ok(&c, json!({"type":"release_root","root":1}));
        }
        assert_eq!(finish(&c, &id)["state"], "cancelled");
    }
    assert_eq!(cmd(&c, lookup(1, true))["error"]["code"], "root_released");
    assert_eq!(f.http.count(), 2);
}

#[test]
fn weak_match_expires_after_one_day_and_corrupt_body_is_refetched_by_id() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(&GET.replace("184.4", "184.401"));
    f.http.empty_searches(2);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(candidates(&c)["candidates"].as_array().unwrap().len(), 1);
    f.clock.0.fetch_add(DAY - 1, Ordering::Relaxed);
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert_eq!(playback(&c)["status"]["state"], "needs_choice");
    f.clock.0.fetch_add(1, Ordering::Relaxed);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let dir = f.dir.path().join("lyrics/cache");
    let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    fs::write(file, "changed by another program").unwrap();
    assert!(playback(&c)["lyrics"].is_null());
    f.http.push(200, GET, None);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert!(matches!(
        f.http.requests.lock().unwrap()[4],
        Endpoint::ById(73)
    ));
    assert_eq!(playback(&c)["lyrics"]["cached"], true);
}

#[test]
fn late_sidecar_prevents_publication_and_embedded_plain_beats_online() {
    use lofty::{
        config::WriteOptions,
        file::{AudioFile, TaggedFileExt},
        tag::{ItemKey, Tag, TagType},
    };
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    let path = f.dir.path().join("music/private1.lrc");
    *f.http.on_send.lock().unwrap() =
        Some(Box::new(move || fs::write(path, "My new note").unwrap()));
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    assert!(!f.dir.path().join("lyrics/cache").exists());
    fs::remove_file(f.dir.path().join("music/private1.lrc")).unwrap();
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    let audio = f.dir.path().join("music/private1.flac");
    let mut tag = lofty::read_from_path(&audio).unwrap();
    if tag.primary_tag().is_none() {
        tag.insert_tag(Tag::new(TagType::VorbisComments));
    }
    tag.primary_tag_mut()
        .unwrap()
        .insert_text(ItemKey::Lyrics, "A shorter note".into());
    tag.save_to_path(audio, WriteOptions::default()).unwrap();
    assert_eq!(playback(&c)["lyrics"]["source"], "embedded");
    f.http.search_row(
        &GET.replace("I fold a wheel from yesterday's map.", "A shorter note")
            .replace("The window turns it north.", ""),
    );
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
    f.sidecar("My sidecar");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");
    f.http.empty_searches(3);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(ok(&c, lookup(1, false))["changed"], false);
    assert_eq!(f.http.count(), 6);
}

#[test]
fn queue_deadline_is_measured_from_enqueue_and_includes_rate_wait() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.replies.lock().unwrap().push_back(None);
    let first = ok(&c, lookup(1, false))["job"].clone();
    wait(|| f.http.count() == 1);
    let queued = ok(&c, lookup(2, false))["job"].clone();
    ELAPSED.fetch_add(20_001, Ordering::Relaxed);
    assert_eq!(
        finish(&c, &queued)["outcome"]["error"]["code"],
        "provider_timeout"
    );
    ok(&c, json!({"type":"cancel_metadata","job":first}));
    assert_eq!(f.http.count(), 1);
}

#[test]
fn revocation_between_authorization_and_http_submission_is_final() {
    let f = Fixture::new();
    let c = f.core();
    for revoke in 0..5 {
        enable(&c);
        let (entered, wait_enter) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        *f.http.before_submit.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(8)).unwrap();
        }));
        let job = ok(&c, lookup(1, false))["job"].clone();
        wait_enter.recv_timeout(Duration::from_secs(5)).unwrap();
        match revoke {
            0 => {
                ok(
                    &c,
                    json!({"type":"set_metadata_network","enabled":false,"allow_metered":false}),
                );
            }
            1 => {
                ok(
                    &c,
                    json!({"type":"set_metadata_provider","provider":"lrclib","enabled":false}),
                );
            }
            2 => net(&c, "metered"),
            3 => {
                let r = choose(&c, &candidates(&c), json!({"type":"never"}));
                assert_eq!(r["type"], "ok", "{r}");
                assert_eq!(
                    choose(&c, &candidates(&c), json!({"type":"auto"}))["type"],
                    "ok"
                );
            }
            _ => {
                ok(&c, json!({"type":"clear_metadata_cache"}));
            }
        }
        // Re-enable before releasing the old operation. Neither ABA nor a
        // new choice version may resurrect its original permission.
        enable(&c);
        release.send(()).unwrap();
        assert_eq!(finish(&c, &job)["state"], "cancelled");
    }
    c.shutdown_with_result(Duration::from_secs(5)).unwrap();
    assert_eq!(f.http.builds.load(Ordering::Relaxed), 0);
    assert_eq!(f.http.count(), 0);
}

#[test]
fn cooldown_crosses_database_even_after_rescan_or_persistence_failure() {
    for stale in [true, false] {
        let f = Fixture::new();
        let db_path = f.dir.path().join("library.db");
        let other = tempfile::tempdir().unwrap();
        fs::copy(&db_path, other.path().join("library.db")).unwrap();
        let a = f.core();
        let b = f.core_at(other.path());
        enable(&a);
        enable(&b);
        let db = rusqlite::Connection::open(db_path).unwrap();
        if stale {
            *f.http.on_send.lock().unwrap() = Some(Box::new(move || {
                db.execute(
                    "UPDATE tracks SET metadata_revision=metadata_revision+1 WHERE id=1",
                    [],
                )
                .unwrap();
            }));
        } else {
            db.execute_batch(
                "CREATE TRIGGER blocked BEFORE INSERT ON metadata_backoff
                BEGIN SELECT RAISE(FAIL,'content://vault/private?token=sentinel'); END;",
            )
            .unwrap();
        }
        f.http.push(429, "", Some("60".into()));
        let start = f.clock.unix_ms();
        let first = finish(&a, &ok(&a, lookup(1, false))["job"]);
        assert_eq!(
            first["state"],
            if stale { "cancelled" } else { "failed" },
            "{first}"
        );
        assert!(!first.to_string().contains("sentinel"));
        let second = finish(&b, &ok(&b, lookup(2, true))["job"]);
        assert_eq!(
            second["outcome"]["error"]["code"], "provider_rate_limited",
            "{second}"
        );
        assert!(
            second["outcome"]["error"]["details"]["retry_at_ms"]
                .as_i64()
                .unwrap()
                >= start + 60000
        );
        assert_eq!(f.http.count(), 1);
    }
}

#[test]
fn all_artist_values_determine_query_score_and_cache_identity() {
    let f = Fixture::new();
    let c = f.core();
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    db.execute_batch(
        "UPDATE tracks SET artist='Blue Desk' WHERE id=1;
        INSERT INTO track_tags(track_id,key,value,value_norm)
        VALUES(1,'ARTIST','Blue Desk','blue desk'),(1,'ARTIST','Amber','amber');",
    )
    .unwrap();
    enable(&c);
    f.http.search_row(GET);
    let first = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(first["outcome"]["report"]["state"], "ready", "{first}");
    assert!(
        matches!(&f.http.requests.lock().unwrap()[0], Endpoint::Search {artist_name,..}
        if artist_name=="Blue Desk & Amber")
    );
    db.execute_batch(
        "UPDATE track_tags SET value='River',value_norm='river' WHERE value='Amber';
        UPDATE tracks SET metadata_revision=metadata_revision+1 WHERE id=1;",
    )
    .unwrap();
    assert!(playback(&c)["lyrics"].is_null());
    f.http
        .search_row(&GET.replace("Blue Desk & Amber", "Blue Desk"));
    f.http.empty_searches(2);
    let second = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(
        second["outcome"]["report"]["state"], "needs_choice",
        "{second}"
    );
    assert_eq!(candidates(&c)["candidates"][0]["score"], 70);
    assert!(
        matches!(&f.http.requests.lock().unwrap()[1], Endpoint::Search {artist_name,..}
        if artist_name=="Blue Desk & River")
    );
    // An older library can still have multiple declared people while the
    // display credit is only the first one. Do not invent a full ARTIST.
    db.execute_batch(
        "DELETE FROM track_tags WHERE track_id=1;
        INSERT INTO track_tags(track_id,key,value,value_norm)
        VALUES(1,'ARTISTS','Blue Desk','blue desk'),(1,'ARTISTS','Desk','desk');
        UPDATE tracks SET artists_parser_version=0, metadata_revision=metadata_revision+1
        WHERE id=1;",
    )
    .unwrap();
    assert_eq!(cmd(&c, lookup(1, true))["error"]["code"], "invalid_request");
    assert_eq!(f.http.count(), 4);
}

#[test]
fn autoplay_preserves_live_candidate_snapshot_and_clear_suppresses_delayed_demand() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(&GET.replace("184.4", "184.401"));
    f.http.empty_searches(2);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let batch = candidates(&c);
    assert!(!batch["candidates"].as_array().unwrap().is_empty());
    ok(
        &c,
        json!({"type":"play","context":{"type":"tracks","tracks":[1,2]}}),
    );
    playing_barrier(&c);
    ELAPSED.fetch_add(1100, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(180));
    assert_eq!(batch, candidates(&c));
    ok(&c, json!({"type":"next"}));
    ok(&c, json!({"type":"clear_metadata_cache"}));
    ELAPSED.fetch_add(1100, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(180));
    assert_eq!(f.http.count(), 3);
    assert_eq!(candidates(&c)["candidates"], json!([]));
}

#[test]
fn partial_file_cleanup_invalidates_clients_and_returns_sanitized_failure() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    let cache = f.dir.path().join("lyrics/cache");
    fs::rename(&cache, f.dir.path().join("old")).unwrap();
    fs::write(&cache, b"not a directory").unwrap();
    assert_eq!(
        cmd(&c, json!({"type":"clear_metadata_cache"}))["error"]["code"],
        "io"
    );
    assert!(
        events
            .try_iter()
            .any(|e| matches!(e.event, Event::MetadataSettingsChanged))
    );
    let db = rusqlite::Connection::open(f.dir.path().join("library.db")).unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM metadata_cache", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn restoring_consent_rechecks_only_the_current_track_after_one_second() {
    use mpmp_core::contract::{JobKind, JobOutcome, JobReport, MetadataState};
    let f = Fixture::new();
    let c = f.core();
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    let completed = |expected| {
        wait(|| {
            events.try_iter().any(|e| {
                let Event::JobFinished {
                    kind: JobKind::Metadata,
                    outcome,
                    ..
                } = e.event
                else {
                    return false;
                };
                assert!(e.origin.is_none());
                let JobOutcome::Completed {
                    report: JobReport::Metadata { state, .. },
                } = outcome
                else {
                    panic!("unexpected automatic outcome: {outcome:?}");
                };
                assert_eq!(state, expected);
                true
            })
        });
    };
    let master = |enabled: bool| {
        ok(
            &c,
            json!({"type":"set_metadata_network","enabled":enabled,"allow_metered":false}),
        )
    };
    let provider = |enabled: bool| {
        ok(
            &c,
            json!({"type":"set_metadata_provider","provider":"lrclib","enabled":enabled}),
        )
    };
    net(&c, "unmetered");
    provider(true);
    ok(
        &c,
        json!({"type":"play","context":{"type":"tracks","tracks":[1,2]}}),
    );
    playing_barrier(&c);

    // Enabling early must neither bypass nor restart the playback timer.
    ELAPSED.fetch_add(999, Ordering::Relaxed);
    master(true);
    net(&c, "unmetered");
    assert_eq!(f.http.count(), 0);
    f.http.empty_searches(3);
    ELAPSED.fetch_add(1, Ordering::Relaxed);
    completed(MetadataState::NotFound);
    assert_eq!(f.http.count(), 3);

    // Stay on the same entry without advancing the playback clock.
    provider(false);
    provider(true);
    completed(MetadataState::NotFound);
    assert_eq!(f.http.count(), 3, "negative cache must win");
    f.clock.0.fetch_add(7 * DAY, Ordering::Relaxed);
    f.sidecar("My pencil draws a circle.");
    f.http.empty_searches(3);
    net(&c, "offline");
    net(&c, "unmetered");
    ELAPSED.fetch_add(2000, Ordering::Relaxed); // Device reconnect debounce.
    completed(MetadataState::Ready);
    assert_eq!(f.http.count(), 6, "plain lyrics get a fresh lookup");
    assert_eq!(playback(&c)["lyrics"]["source"], "file");

    fs::remove_file(f.dir.path().join("music/private1.lrc")).unwrap();
    f.http.empty_searches(3);
    master(false);
    master(true);
    completed(MetadataState::NotFound);
    assert_eq!(f.http.count(), 9);
    net(&c, "unavailable");
    f.clock.0.fetch_add(7 * DAY, Ordering::Relaxed);
    f.http.search_row(GET);
    net(&c, "unmetered");
    ELAPSED.fetch_add(2000, Ordering::Relaxed); // Device reconnect debounce.
    completed(MetadataState::Ready);
    assert_eq!(f.http.count(), 10);
    assert_eq!(playback(&c)["lyrics"]["source"], "provider");
}
