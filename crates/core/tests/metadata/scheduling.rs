use super::*;
use mpmp_core::contract::{JobKind, JobOutcome, MetadataState};

fn play(c: &CoreHandle) {
    ok(
        c,
        json!({"type":"play","context":{"type":"tracks","tracks":[1]}}),
    );
    playing_barrier(c);
    ELAPSED.fetch_add(1000, Ordering::Relaxed);
}

#[test]
fn reconnect_flaps_restart_full_credit_search_once_after_debounce() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.empty_searches(4);
    // Pause just before the second submission, after the first empty page.
    let (started, ready) = std::sync::mpsc::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let http = f.http.clone();
    *f.http.on_send.lock().unwrap() = Some(Box::new(move || {
        *http.before_submit.lock().unwrap() = Some(Box::new(move || {
            started.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(8)).unwrap();
        }));
    }));
    play(&c);
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    net(&c, "offline");
    release.send(()).unwrap();
    for _ in 0..4 {
        net(&c, "unmetered");
        ELAPSED.fetch_add(1500, Ordering::Relaxed);
        net(&c, "unmetered");
        net(&c, "offline");
    }
    net(&c, "unmetered");
    ELAPSED.fetch_add(1999, Ordering::Relaxed);
    net(&c, "unmetered");
    assert_eq!(f.http.count(), 1);
    ELAPSED.fetch_add(1, Ordering::Relaxed);
    wait(|| playback(&c)["status"]["state"] == "not_found");
    assert!(matches!(
        f.http.requests.lock().unwrap().as_slice(),
        [
            Endpoint::Search { .. },
            Endpoint::Search { .. },
            Endpoint::Search { .. },
            Endpoint::Search { .. }
        ]
    ));
    net(&c, "offline");
    net(&c, "unmetered");
    ELAPSED.fetch_add(2000, Ordering::Relaxed);
    wait(|| {
        q(&c, json!({"type":"jobs","limit":10}))["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|j| j["kind"] == "metadata" && j["state"] == "completed")
            .count()
            == 2
    });
    assert_eq!(f.http.count(), 4);
}

#[test]
fn disabling_metered_access_does_not_cancel_unmetered_work() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let permission = |allow: bool| {
        ok(
            &c,
            json!({"type":"set_metadata_network","enabled":true,"allow_metered":allow}),
        )
    };
    permission(true);
    f.http.replies.lock().unwrap().push_back(None);
    play(&c);
    wait(|| f.http.count() == 1);
    let id = playback(&c)["status"]["job"].clone();
    assert!(id.is_number());
    permission(false);
    assert_eq!(playback(&c)["status"]["job"], id);
    net(&c, "metered");
    assert_eq!(finish(&c, &id)["state"], "cancelled");
    assert_eq!(f.http.count(), 1);
}

#[test]
fn service_spacing_waits_a_quarter_second_after_response() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.empty_searches(1);
    f.http.push(200, SEARCH, None);
    *f.http.before_submit.lock().unwrap() = Some(Box::new(|| {
        ELAPSED.fetch_add(800, Ordering::Relaxed);
    }));
    let (send, receive) = std::sync::mpsc::channel();
    *f.http.on_send.lock().unwrap() = Some(Box::new(move || {
        ELAPSED.fetch_add(300, Ordering::Relaxed);
        send.send(ELAPSED.load(Ordering::Relaxed)).unwrap();
    }));
    let job = finish(&c, &ok(&c, lookup(1, false))["job"]);
    assert_eq!(job["state"], "completed", "{job}");
    let first = receive.try_recv().unwrap();
    assert_eq!(f.http.count(), 2);
    assert_eq!(ELAPSED.load(Ordering::Relaxed) - first, 250);
}

#[test]
fn superseded_automatic_job_does_not_settle_manual_search() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.replies.lock().unwrap().push_back(None);
    f.http.push(200, SEARCH, None);
    play(&c);
    wait(|| f.http.count() == 1);
    let old = playback(&c)["status"]["job"].clone();
    let events = c
        .subscribe(Origin::Ui, SubscribeOptions::default())
        .unwrap()
        .events;
    let new = ok(&c, lookup(1, true))["job"].clone();
    assert_ne!(old, new);
    assert_eq!(finish(&c, &old)["state"], "cancelled");
    assert_eq!(finish(&c, &new)["state"], "completed");
    let mut settled = vec![];
    let mut cancelled = vec![];
    for e in events.try_iter() {
        match e.event {
            Event::MetadataChanged { job, state, .. }
                if !matches!(state, MetadataState::Queued | MetadataState::Running) =>
            {
                settled.push((json!(job), state))
            }
            Event::JobFinished {
                kind: JobKind::Metadata,
                job,
                outcome: JobOutcome::Cancelled,
            } => cancelled.push(json!(job)),
            _ => {}
        }
    }
    assert_eq!(cancelled, vec![old]);
    assert_eq!(settled, vec![(new, MetadataState::NeedsChoice)]);
    assert!(playback(&c)["status"]["job"].is_null());
    assert_eq!(candidates(&c)["candidates"].as_array().unwrap().len(), 2);
}

#[test]
fn page_ensure_starts_immediately_and_joins_automatic_work_in_either_order() {
    for auto_first in [true, false] {
        let f = Fixture::new();
        let c = f.core();
        enable(&c);
        f.http.replies.lock().unwrap().push_back(None);
        let start = ELAPSED.load(Ordering::Relaxed);
        ok(
            &c,
            json!({"type":"play","context":{"type":"tracks","tracks":[1,2]}}),
        );
        playing_barrier(&c);
        if auto_first {
            ELAPSED.fetch_add(1000, Ordering::Relaxed);
            wait(|| f.http.count() == 1);
        }
        let receipt = ok(&c, lookup(1, false));
        wait(|| f.http.count() == 1);
        assert_eq!(receipt["changed"], !auto_first);
        let id = &receipt["job"];
        assert_eq!(playback(&c)["status"]["job"], *id);
        if !auto_first {
            assert_eq!(ELAPSED.load(Ordering::Relaxed), start);
            ELAPSED.fetch_add(1100, Ordering::Relaxed);
        }
        ok(&c, json!({"type":"next"}));
        assert_eq!(playback(&c)["status"]["job"], *id);
        ok(&c, json!({"type":"cancel_metadata","job":id}));
        assert_eq!(finish(&c, id)["state"], "cancelled");
        assert_eq!(f.http.count(), 1);
    }
}

#[test]
fn rolling_minute_counts_submissions_across_jobs_and_expires_one_at_a_time() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    let start = ELAPSED.load(Ordering::Relaxed);
    for _ in 0..30 {
        f.http.push(200, SEARCH, None);
        let job = finish(&c, &ok(&c, lookup(1, true))["job"]);
        assert_eq!(job["state"], "completed", "{job}");
    }
    assert_eq!(ELAPSED.load(Ordering::Relaxed) - start, 29 * 250);
    let limited = finish(&c, &ok(&c, lookup(1, true))["job"]);
    assert_eq!(limited["outcome"]["error"]["code"], "provider_rate_limited");
    assert_eq!(f.http.count(), 30);
    ELAPSED.store(start + 59_999, Ordering::Relaxed);
    for instant in [60_000, 60_250] {
        f.http.push(200, SEARCH, None);
        finish(&c, &ok(&c, lookup(1, true))["job"]);
        assert_eq!(ELAPSED.load(Ordering::Relaxed) - start, instant);
    }
    assert_eq!(f.http.count(), 32);
}

#[test]
fn page_ensure_waits_for_explicit_search_even_with_cached_lyrics() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.search_row(GET);
    finish(&c, &ok(&c, lookup(1, false))["job"]);
    f.http.replies.lock().unwrap().push_back(None);
    let mut search = lookup(1, true);
    search["action"]["terms"] = json!({"type":"lyrics","title":"Other","artist":"Sky"});
    let job = ok(&c, search)["job"].clone();
    wait(|| f.http.count() == 2);
    let joined = ok(&c, lookup(1, false));
    assert_eq!(joined["changed"], false);
    assert_eq!(joined["job"], job);
    assert_eq!(playback(&c)["status"]["job"], job);
    assert_eq!(f.http.count(), 2);
    assert_eq!(f.http.builds.load(Ordering::Relaxed), 1);
    ok(&c, json!({"type":"cancel_metadata","job":job}));
    assert_eq!(finish(&c, &job)["state"], "cancelled");
}

#[test]
fn reconnect_after_interrupted_alias_restarts_from_full_credit() {
    let f = Fixture::new();
    let c = f.core();
    enable(&c);
    f.http.empty_searches(1);
    f.http.replies.lock().unwrap().push_back(None);
    f.http.empty_searches(3);
    play(&c);
    wait(|| f.http.count() == 2);
    net(&c, "offline");
    net(&c, "unmetered");
    ELAPSED.fetch_add(2000, Ordering::Relaxed);
    wait(|| playback(&c)["status"]["state"] == "not_found");
    let requests = f.http.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[0] == requests[2]);
    assert!(
        requests[1..]
            .iter()
            .all(|r| matches!(r, Endpoint::Search { .. }))
    );
}
