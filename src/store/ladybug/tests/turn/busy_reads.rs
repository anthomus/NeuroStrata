use super::*;
use crate::store::ladybug::tests::common::{
    FaultGuard, PROBE_SOURCE, fresh_store, generation_payload, retired_test_payload,
    retired_test_store,
};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;

#[tokio::test]
async fn a_read_behind_a_held_turn_reports_busy_not_empty() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;
    let busy_before = READ_TURNS_BUSY.load(Ordering::Relaxed);

    let err = match store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| {
            Ok(Vec::<u8>::new())
        })
        .await
    {
        Ok(empty) => panic!("a read behind a held turn returned {empty:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    // At least one: the counter is process-wide, and other tests in
    // this module add to it at the same time.
    assert!(
        READ_TURNS_BUSY.load(Ordering::Relaxed) > busy_before,
        "read contention must be visible in engine statistics"
    );
    assert!(
        store_busy_message(&err)
            .as_deref()
            .is_some_and(|m| m.contains("reading a memory")),
        "{err}"
    );
    drop(held);
}

#[tokio::test]
async fn active_generations_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;

    let err = match store.active_generations_public("probe").await {
        Ok(gens) => panic!("a held turn returned generations {gens:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

#[tokio::test]
async fn mention_symbol_ids_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;

    let err = match store.mention_symbol_ids("probe").await {
        Ok(ids) => panic!("a held turn returned symbol ids {ids:?}"),
        Err(e) => e,
    };

    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

#[tokio::test]
async fn shape_warnings_behind_a_held_turn_report_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    // A caller that already listed the rows still reads the link targets.
    let row = serde_json::json!({
        "content": "a", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": { "related_to": ["b"] },
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    let held = Arc::clone(&store.store_turn).write_owned().await;

    for reply in [
        store.shape_warnings("probe").await,
        store.shape_warnings_for("probe", &[row]).await,
    ] {
        let err = match reply {
            Ok(warnings) => panic!("a held turn returned shape warnings {warnings:?}"),
            Err(e) => e,
        };
        assert!(is_store_busy(&err), "{err:?}");
    }
    drop(held);
}

/// A blank target, or a qualified one with an empty half, is no link to the
/// broken-link check, so the shape check neither looks it up nor judges its
/// role: its warnings come back while another caller holds the turn.
#[tokio::test]
async fn shape_warnings_skip_targets_the_broken_link_check_drops() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let row = serde_json::json!({
        "content": "a", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "context",
        "metadata": {
            "governs": ["probe::", "::x", "", "  "],
            "related_to": ["probe::", "::x", ""],
        },
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    assert!(edge_specs(&row.payload.metadata).is_empty());
    let held = Arc::clone(&store.store_turn).write_owned().await;
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    drop(held);
    assert!(
        !warnings.iter().any(|w| w["why"]
            .as_str()
            .is_some_and(|why| why.contains("endpoint role mismatch"))),
        "{warnings:?}"
    );
}

/// A list whose rows declare no links needs no store turn: its warnings come
/// back while another caller holds it.
#[tokio::test]
async fn shape_warnings_without_links_need_no_turn() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let row = serde_json::json!({
        "content": "", "user_id": "u", "location": "", "location_lines": "",
        "memory_type": "fact", "metadata": {},
    });
    let row = SearchResult {
        id: "a".to_string(),
        score: 0.0,
        payload: serde_json::from_value(row).unwrap(),
        evidence: None,
    };
    let held = Arc::clone(&store.store_turn).write_owned().await;
    let warnings = store.shape_warnings_for("probe", &[row]).await.unwrap();
    drop(held);
    assert!(
        warnings
            .iter()
            .any(|w| w["id"] == "a" && w["field"] == "content"),
        "{warnings:?}"
    );
}

/// The shape check yields to other tasks during a long list, even when no row
/// declares a link.
#[tokio::test]
async fn shape_warnings_yield_during_a_long_list() {
    let (_dir, store) = fresh_store().await;
    let rows: Vec<SearchResult> = (0..1000)
        .map(|i| {
            let row = serde_json::json!({
                "content": "a", "user_id": "u", "location": "", "location_lines": "",
                "memory_type": "fact", "metadata": {},
            });
            SearchResult {
                id: format!("r{i}"),
                score: 0.0,
                payload: serde_json::from_value(row).unwrap(),
                evidence: None,
            }
        })
        .collect();
    let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ticker = {
        let ticks = Arc::clone(&ticks);
        tokio::spawn(async move {
            loop {
                ticks.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        })
    };
    store.shape_warnings_for("probe", &rows).await.unwrap();
    let seen = ticks.load(Ordering::Relaxed);
    ticker.abort();
    // An aggregate lower bound on yields: it shows the check yielded about
    // once per row overall, not that the ticker ran evenly throughout.
    assert!(
        seen >= rows.len() / 2,
        "the ticker ran {seen} times for {} rows",
        rows.len()
    );
}

/// The typed classification must not mistake an ordinary failure for a
/// busy store: callers retry a busy store and not a broken one.
#[test]
fn busy_detection_rejects_an_ordinary_error() {
    let ordinary = anyhow::anyhow!("the engine refused a duplicate key");
    assert!(!is_store_busy(&ordinary), "{ordinary:?}");
    assert_eq!(store_busy_message(&ordinary), None);
}

/// A busy store stays recognisable under the context a caller adds.
#[test]
fn busy_detection_finds_a_wrapped_busy() {
    let wrapped = anyhow::Error::new(StoreBusy {
        operation: "reading a memory".to_string(),
        budget: Duration::from_secs(3),
        dispatched: true,
        held_by: None,
        reason: None,
    })
    .context("outer context");
    assert!(is_store_busy(&wrapped), "{wrapped:?}");
    assert_eq!(
        store_busy_message(&wrapped).as_deref(),
        Some(
            "the database is busy: reading a memory did not finish within 3s. The statement may still be running, so read the record back before retrying."
        ),
        "{wrapped}"
    );
}

/// Only a pre-dispatch busy failure is safe to retry blindly: nothing was
/// sent, so re-applying the write cannot overcount. A post-dispatch busy
/// error is ambiguous (the statement may have landed) and must not be
/// retried.
#[test]
fn busy_pre_dispatch_is_retryable_post_dispatch_is_not() {
    let pre = anyhow::Error::new(StoreBusy {
        operation: "recording a guard rule hit".to_string(),
        budget: Duration::from_millis(5),
        dispatched: false,
        held_by: None,
        reason: None,
    });
    let post = anyhow::Error::new(StoreBusy {
        operation: "recording a guard rule hit".to_string(),
        budget: Duration::from_millis(5),
        dispatched: true,
        held_by: None,
        reason: None,
    });

    assert!(is_store_busy(&pre));
    assert!(is_store_busy(&post), "both are busy");
    assert!(
        is_store_busy_pre_dispatch(&pre),
        "pre-dispatch busy is safe to retry: {pre}"
    );
    assert!(
        !is_store_busy_pre_dispatch(&post),
        "post-dispatch busy may have landed; retry would overcount: {post}"
    );

    // Mirror the retry gate used by the concurrent hit-count test.
    let attempts = 1u32;
    assert!(attempts < 16 && is_store_busy_pre_dispatch(&pre));
    assert!(!(attempts < 16 && is_store_busy_pre_dispatch(&post)));
}

/// A busy refresh must leave the last good list in place: an empty list
/// cached here would silently drop every mention the caller checks.
#[tokio::test]
async fn mention_symbol_ids_keep_their_cache_when_a_refresh_is_busy() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let store = retired_test_store().await;
    let id = crate::parser::ingest::generation_scoped_id("probe", 1, "src/lib.rs");
    store
        .upsert(
            "probe",
            &id,
            vec![0.5; 4],
            retired_test_payload("file", "auto-ingestor", json!({})),
        )
        .await
        .expect("store the symbol row");
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .expect("publish generation 1");

    let seeded = store
        .mention_symbol_ids("probe")
        .await
        .expect("seed the cache");
    assert_eq!(
        seeded.as_slice(),
        std::slice::from_ref(&id),
        "the seeded cache must hold the symbol"
    );

    let held = Arc::clone(&store.store_turn).write_owned().await;
    let err = store
        .mention_symbol_ids("probe")
        .await
        .expect_err("a held turn must report busy, not an empty list");
    assert!(is_store_busy(&err), "{err:?}");
    drop(held);

    // The busy refresh inserted nothing: the cached list still holds
    // the symbol rather than an empty list.
    let cached = store
        .mention_symbol_ids
        .read()
        .await
        .get("probe")
        .cloned()
        .expect("the cache entry survives a busy refresh");
    assert_eq!(cached.1.as_slice(), std::slice::from_ref(&id));

    let after = store
        .mention_symbol_ids("probe")
        .await
        .expect("the cache is served cleanly once the turn is free");
    assert_eq!(after.as_slice(), std::slice::from_ref(&id));
    assert!(
        !after.is_empty(),
        "a busy refresh must not poison the cache with an empty list"
    );
}

/// `get` is a direct read: behind a held turn it must say busy, never
/// report the row as absent.
#[tokio::test]
async fn get_behind_a_held_turn_reports_busy_not_a_missing_row() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;

    let err = store
        .get("probe", "missing-row")
        .await
        .expect_err("a held turn must report busy, not a missing row");
    assert!(is_store_busy(&err), "{err:?}");
    drop(held);
}

/// `write_with_deadline` must bound its wait for the turn: a caller
/// behind a held turn hears busy instead of queueing for the default
/// thirty seconds, and its statement is never dispatched.
#[tokio::test]
async fn write_with_deadline_behind_a_held_turn_reports_busy() {
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;
    let _timeout_guard = WriteTimeoutEnvGuard::set("1");

    let outcome = store
        .write_with_deadline("writing a memory", |_conn| Ok(()))
        .await;
    let err = outcome.expect_err("a held turn must report busy, not dispatch the statement");
    assert!(is_store_busy(&err), "{err:?}");
    assert!(
        store_busy_message(&err)
            .as_deref()
            .is_some_and(|m| m.contains("writing a memory")),
        "{err}"
    );
    drop(held);
}

#[tokio::test]
async fn reads_recover_once_the_turn_is_released() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let (_dir, store) = fresh_store().await;
    let held = Arc::clone(&store.store_turn).write_owned().await;

    let busy = match store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(42u64))
        .await
    {
        Ok(value) => panic!("a held turn returned {value}"),
        Err(e) => e,
    };
    assert!(is_store_busy(&busy), "{busy:?}");

    drop(held);
    let value = store
        .read_with_turn_within("reading a memory", READ_TURN_BUDGET, |_| Ok(42u64))
        .await
        .expect("the read recovers once the turn is released");
    assert_eq!(value, 42);
}

/// Starts a read whose statement stays inside the engine, holding its
/// read turn, until the returned sender fires (or five seconds pass).
/// Returns once the statement is running.
async fn start_held_read(
    store: &Arc<LadybugStore>,
) -> (mpsc::Sender<()>, tokio::task::JoinHandle<Result<u8>>) {
    start_held_read_ending(store, || Ok(1u8)).await
}

/// [`start_held_read`] with the statement's result chosen by the test.
async fn start_held_read_ending(
    store: &Arc<LadybugStore>,
    end: impl FnOnce() -> Result<u8> + Send + 'static,
) -> (mpsc::Sender<()>, tokio::task::JoinHandle<Result<u8>>) {
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let reader = Arc::clone(store);
    let handle = tokio::spawn(async move {
        reader
            .read_with_turn_within("holding a read", Duration::from_secs(5), move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                end()
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started_rx.recv())
        .await
        .expect("the held read starts")
        .expect("the held read signals its start");
    (release_tx, handle)
}

/// Reads share the turn: a read whose statement is still inside the
/// engine does not make a second read wait.
#[tokio::test]
async fn a_read_does_not_wait_for_another_read() {
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let (release, first) = start_held_read(&store).await;

    let value = store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(9u8))
        .await
        .expect("a second read runs while the first is still in the engine");
    assert_eq!(value, 9);

    release.send(()).expect("release the first read");
    assert_eq!(first.await.expect("join").expect("first read"), 1);
}

/// Writes still exclude reads, both ways: a read waits while a
/// writer holds the turn, and a write waits while a read holds it.
#[tokio::test]
async fn reads_and_writes_exclude_each_other() {
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);

    let writer = Arc::clone(&store.store_turn).write_owned().await;
    let err = store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(0u8))
        .await
        .expect_err("a read must wait while a writer holds the turn");
    assert!(is_store_busy(&err), "{err:?}");
    drop(writer);

    let (release, reader) = start_held_read(&store).await;
    let err = match store
        .acquire_write_turn_within(
            "writing a memory",
            Duration::from_millis(20),
            std::panic::Location::caller(),
        )
        .await
    {
        Ok(_) => panic!("a write must wait while a read holds the turn"),
        Err(e) => e,
    };
    let message = store_busy_message(&err).expect("busy");
    assert!(
        message.contains("Turn held by holding a read at "),
        "{message}"
    );
    assert!(
        Arc::clone(&store.store_turn).try_write().is_err(),
        "the read still holds its share of the turn"
    );

    release.send(()).expect("release the read");
    assert_eq!(reader.await.expect("join").expect("held read"), 1);
    store
        .acquire_write_turn_within(
            "writing a memory",
            Duration::from_secs(5),
            std::panic::Location::caller(),
        )
        .await
        .expect("the write gets the turn once the read has ended");
}

/// At most MAX_CONCURRENT_READS reads are inside the engine at once;
/// the next one waits for a permit within its own budget.
#[tokio::test]
async fn a_read_past_the_cap_waits_for_a_permit() {
    assert_eq!(MAX_CONCURRENT_READS, 4);
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_READS {
        held.push(start_held_read(&store).await);
    }
    let busy_before = READ_TURNS_BUSY.load(Ordering::Relaxed);

    let err = store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(0u8))
        .await
        .expect_err("the read past the cap must wait for a permit");
    assert!(is_store_busy(&err), "{err:?}");
    assert!(
        READ_TURNS_BUSY.load(Ordering::Relaxed) > busy_before,
        "waiting for a permit is read contention and must be counted"
    );

    let (release, first) = held.remove(0);
    release.send(()).expect("release one read");
    assert_eq!(first.await.expect("join").expect("held read"), 1);
    let value = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| Ok(5u8))
        .await
        .expect("a freed permit lets the waiting read in");
    assert_eq!(value, 5);

    for (release, handle) in held {
        release.send(()).expect("release a read");
        assert_eq!(handle.await.expect("join").expect("held read"), 1);
    }
}

fn pool_full_error() -> anyhow::Error {
    anyhow::anyhow!(
        "Buffer manager exception: Unable to allocate memory! The buffer pool is full and \
             no memory could be freed!"
    )
}

fn assert_busy_for_want_of_pool(err: &anyhow::Error) {
    assert!(is_store_busy(err), "{err:?}");
    let message = store_busy_message(err).expect("busy message");
    assert!(
        message.starts_with(
            "the database is busy: holding a read ran out of buffer pool, and at least \
                 one other read ran at the same time"
        ),
        "{message}"
    );
    assert!(message.contains("The buffer pool is full"), "{message}");
    assert!(message.contains("retrying is safe"), "{message}");
    // The guard's busy retry covers it.
    assert!(is_store_busy_pre_dispatch(err), "{err:?}");
}

/// A read that runs out of buffer pool with the pool to itself cannot
/// succeed on a retry, so it reports the engine's error. A read that
/// ended before it started is not an overlap.
#[tokio::test]
async fn a_read_alone_that_runs_out_of_buffer_pool_keeps_the_engine_error() {
    let (_dir, store) = fresh_store().await;
    store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| Ok(1u8))
        .await
        .expect("an earlier read");

    let err = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| {
            Err::<u8, _>(pool_full_error())
        })
        .await
        .expect_err("the read failed");
    assert!(!is_store_busy(&err), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("The buffer pool is full"), "{message}");
    assert!(message.contains("store.buffer_pool_bytes"), "{message}");
}

/// The other read was running first and is still running.
#[tokio::test]
async fn a_read_that_runs_out_of_buffer_pool_beside_another_is_busy() {
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let (release_other, other) = start_held_read(&store).await;
    let (release, failing) = start_held_read_ending(&store, || Err(pool_full_error())).await;

    release.send(()).expect("release the failing read");
    let err = failing.await.expect("join").expect_err("the read failed");
    assert_busy_for_want_of_pool(&err);

    // Overlap alone makes no other failure busy.
    let ordinary = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| {
            Err::<u8, _>(anyhow::anyhow!("Binder exception: no such table"))
        })
        .await
        .expect_err("the read failed");
    assert!(!is_store_busy(&ordinary), "{ordinary:?}");

    release_other.send(()).expect("release the other read");
    assert_eq!(other.await.expect("join").expect("other read"), 1);
}

/// The other read overlapped but has ended by the time this one
/// fails, whichever of the two started first.
#[tokio::test]
async fn an_overlapping_read_that_finished_first_still_makes_it_busy() {
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);

    // The other read starts first.
    let (release_other, other) = start_held_read(&store).await;
    let (release, failing) = start_held_read_ending(&store, || Err(pool_full_error())).await;
    release_other.send(()).expect("release the other read");
    assert_eq!(other.await.expect("join").expect("other read"), 1);
    release.send(()).expect("release the failing read");
    let err = failing.await.expect("join").expect_err("the read failed");
    assert_busy_for_want_of_pool(&err);

    // The other read starts second.
    let (release, failing) = start_held_read_ending(&store, || Err(pool_full_error())).await;
    store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| Ok(1u8))
        .await
        .expect("a read that starts and ends inside the failing one");
    release.send(()).expect("release the failing read");
    let err = failing.await.expect("join").expect_err("the read failed");
    assert_busy_for_want_of_pool(&err);
}

/// A pool-full error that starts another read each time it is formatted.
struct ReadStartsWhileFormatted(Arc<ReadOverlap>);

impl std::fmt::Display for ReadStartsWhileFormatted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        drop(RunningRead::start(Arc::clone(&self.0)));
        write!(f, "{}", pool_full_error())
    }
}

impl std::fmt::Debug for ReadStartsWhileFormatted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for ReadStartsWhileFormatted {}

/// A read that starts after the failed statement ended, while its error
/// is still being handled, did not overlap it.
#[tokio::test]
async fn a_read_that_starts_after_the_statement_failed_is_not_an_overlap() {
    let (_dir, store) = fresh_store().await;
    let reads = Arc::clone(&store.read_overlap);
    let before = reads.lock().started;
    let failing = Arc::clone(&reads);
    let err = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), move |_| {
            Err::<u8, _>(anyhow::Error::new(ReadStartsWhileFormatted(failing)))
        })
        .await
        .expect_err("the read failed");
    assert!(
        reads.lock().started > before + 1,
        "handling the error must have started another read"
    );
    assert!(!is_store_busy(&err), "{err:?}");
    assert!(err.to_string().contains("store.buffer_pool_bytes"), "{err}");
}

/// A store whose `src/gone.rs` row belongs to a superseded generation.
/// Returns that row's id and the id of the current `src/a.rs` row.
async fn store_with_a_superseded_row() -> (tempfile::TempDir, LadybugStore, String, String) {
    use crate::traits::VectorStore;

    let (dir, store) = fresh_store().await;
    store.init("gen").await.expect("init");
    let scoped = crate::parser::ingest::generation_scoped_id;
    let mut published = Vec::new();
    for rows in [
        &[
            ("src/a.rs", "poolneedle old"),
            ("src/gone.rs", "poolneedle gone"),
        ][..],
        &[("src/a.rs", "poolneedle current")][..],
    ] {
        let generation = store
            .begin_generation("gen", PROBE_SOURCE)
            .await
            .expect("begin");
        for (path, content) in rows {
            // Vector search skips rows with a zero embedding.
            store
                .upsert(
                    "gen",
                    &scoped("gen", generation, path),
                    vec![0.5; 4],
                    generation_payload(content, PROBE_SOURCE, json!({})),
                )
                .await
                .expect("stage a row");
        }
        store
            .publish_generation("gen", PROBE_SOURCE, generation)
            .await
            .expect("publish");
        published.push(generation);
    }
    let gone = scoped("gen", published[0], "src/gone.rs");
    let current = scoped("gen", published[1], "src/a.rs");
    (dir, store, gone, current)
}

async fn vector_search(store: &LadybugStore) -> Result<Vec<SearchResult>> {
    use crate::traits::VectorStore;
    store.search("gen", vec![0.5; 4], 10, false, false).await
}

async fn tantivy_search(store: &LadybugStore) -> Result<Vec<SearchResult>> {
    Ok(store
        .search_tantivy_lexical(
            "gen",
            "poolneedle",
            10,
            SearchVisibility {
                include_tasks: false,
                include_archived: false,
            },
            CallerScope {
                domains: &[],
                principal: "admin",
            },
        )
        .await?
        .results)
}

fn assert_pool_full<T>(what: &str, result: Result<T>) {
    let Err(err) = result else {
        panic!("{what} hid a full buffer pool behind a successful reply");
    };
    assert!(!is_store_busy(&err), "{what}: no other read ran: {err:?}");
    let message = err.to_string();
    assert!(
        message.contains("The buffer pool is full"),
        "{what}: {message}"
    );
}

/// A refresh that fails after a pointer change is retried by the next
/// search. Otherwise a row the pointer reaches again (a rollback) stays
/// out of the open index, and search reports it as not there.
#[tokio::test]
async fn a_failed_lexical_refresh_is_retried_by_the_next_search() {
    let (_dir, store, _gone, current) = store_with_a_superseded_row().await;
    let ids =
        |rows: Vec<SearchResult>| -> Vec<String> { rows.into_iter().map(|row| row.id).collect() };
    assert_eq!(
        ids(tantivy_search(&store).await.expect("warm search")),
        vec![current.clone()]
    );
    // As after a rollback: the pointer reaches the row, the open index
    // does not hold it.
    store
        .tantivy_lexical
        .read()
        .unwrap()
        .as_ref()
        .expect("the warm search opened the index")
        .delete_memory("gen", &current)
        .expect("drop the row from the index");
    assert!(tantivy_search(&store).await.expect("search").is_empty());

    let faults = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::GenerationPointersPoolFull],
    );
    store.refresh_lexical_after_pointer_change("gen").await;
    drop(faults);

    assert_eq!(
        ids(tantivy_search(&store)
            .await
            .expect("search after the fault")),
        vec![current]
    );
    assert!(store.tantivy_refresh_failed.lock().unwrap().is_empty());
}

/// A pointer lookup that runs out of buffer pool fails the read. Read
/// as "no generations" it would return superseded rows as current.
#[tokio::test]
async fn a_pool_full_generation_lookup_fails_the_read() {
    use crate::graph_read::traversal::CrossNamespacePolicy;
    use crate::traits::VectorStore;

    let (_dir, store, gone, current) = store_with_a_superseded_row().await;
    let ids =
        |rows: Vec<SearchResult>| -> Vec<String> { rows.into_iter().map(|row| row.id).collect() };
    assert_eq!(
        ids(store.list("gen", None, None).await.expect("list")),
        vec![current.clone()]
    );
    assert_eq!(
        ids(vector_search(&store).await.expect("search")),
        vec![current.clone()]
    );
    // Open the index first, so the fault below meets the search's own
    // pointer lookup and not the one in a first rebuild.
    assert_eq!(
        ids(tantivy_search(&store).await.expect("warm search")),
        vec![current.clone()]
    );

    let faults = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::GenerationPointersPoolFull],
    );
    assert_pool_full("list", store.list("gen", None, None).await);
    assert_pool_full("search", vector_search(&store).await);
    assert_pool_full(
        "search_lexical",
        store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "gen",
                query: "poolneedle",
                limit: 10,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 0,
            })
            .await,
    );
    assert_pool_full(
        "search_tantivy_lexical",
        store
            .search_tantivy_lexical(
                "gen",
                "poolneedle",
                10,
                SearchVisibility {
                    include_tasks: false,
                    include_archived: false,
                },
                CallerScope {
                    domains: &[],
                    principal: "admin",
                },
            )
            .await,
    );
    assert_pool_full(
        "export_graph",
        store
            .export_graph(false, false, &HashMap::new(), None)
            .await,
    );
    assert_pool_full(
        "generation_summary",
        store.generation_summary("gen", 1).await,
    );
    assert_pool_full(
        "active_generation",
        store.active_generation("gen", PROBE_SOURCE).await,
    );
    assert_pool_full(
        "resolve_canonical_file_seed_id",
        store
            .resolve_canonical_file_seed_id("gen", &["src/a.rs".to_string()])
            .await,
    );
    for source in [None, Some(PROBE_SOURCE)] {
        assert_pool_full(
            "memories_for_file",
            store
                .raw_memories_for_single_form("gen", source, "src/a.rs", None, true, &[], &[])
                .await,
        );
    }
    assert_pool_full(
        "related",
        store
            .with_conn(|conn| {
                fetch_related_subgraph(
                    conn,
                    "gen",
                    "src/a.rs",
                    &[],
                    1,
                    &CrossNamespacePolicy::default(),
                    &Default::default(),
                )
            })
            .await,
    );
    let sparql =
        crate::rdf::sparql::project_sparql_dataset_with_meta_async("gen", false, false, &store)
            .await
            .expect_err("the SPARQL projection hid a full buffer pool");
    assert!(sparql.contains("The buffer pool is full"), "{sparql}");
    // On write the target is unresolved, not missing: a missing one
    // would get a stub file node.
    let resolution = store
        .with_conn(|conn| Ok(resolve_target_on_write(conn, "gen", "src/a.rs")))
        .await
        .expect("resolve");
    assert!(
        matches!(resolution, crate::traits::TargetResolution::Failed(_)),
        "{resolution:?}"
    );

    drop(faults);
    assert_eq!(
        ids(store.list("gen", None, None).await.expect("list")),
        vec![current],
        "the superseded {gone} must stay hidden once the pool has room"
    );
}

/// The same failure beside another read is busy, so callers retry it.
#[tokio::test]
async fn a_pool_full_generation_lookup_beside_another_read_is_busy() {
    use crate::traits::VectorStore;

    let (_dir, store, _, _) = store_with_a_superseded_row().await;
    let store = Arc::new(store);
    let _faults = FaultGuard::arm(
        &store,
        &[fault_injection::Fault::GenerationPointersPoolFull],
    );
    let (release_other, other) = start_held_read(&store).await;

    let list = store
        .list("gen", None, None)
        .await
        .expect_err("list hid a full buffer pool");
    assert!(is_store_busy(&list), "{list:?}");
    let search = vector_search(&store)
        .await
        .expect_err("search hid a full buffer pool");
    assert!(is_store_busy(&search), "{search:?}");

    release_other.send(()).expect("release the other read");
    assert_eq!(other.await.expect("join").expect("other read"), 1);
}

/// Any other failed pointer lookup fails a read that filters rows by
/// generation (#916), and still reads as "no generation" for a single
/// source's pointer.
#[tokio::test]
async fn another_failed_generation_lookup_fails_a_filtered_read() {
    use crate::traits::VectorStore;

    let (_dir, store, _gone, _current) = store_with_a_superseded_row().await;
    let _faults = FaultGuard::arm(&store, &[fault_injection::Fault::GenerationPointersRead]);
    let list = store.list("gen", None, None).await;
    assert!(list.is_err(), "list hid a failed pointer read");
    let search = vector_search(&store).await;
    assert!(search.is_err(), "search hid a failed pointer read");
    assert_eq!(
        store
            .active_generation("gen", PROBE_SOURCE)
            .await
            .expect("read"),
        0
    );
}

/// Context a read adds to the engine's error does not hide it, in
/// either outcome.
#[tokio::test]
async fn a_wrapped_pool_error_is_still_detected() {
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);

    let err = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| {
            Err::<u8, _>(pool_full_error().context("loading the rows"))
        })
        .await
        .expect_err("the read failed");
    assert!(!is_store_busy(&err), "{err:?}");
    let message = err.to_string();
    assert!(message.starts_with("loading the rows: "), "{message}");
    assert!(message.contains("The buffer pool is full"), "{message}");
    assert!(message.contains("store.buffer_pool_bytes"), "{message}");

    let (release_other, other) = start_held_read(&store).await;
    let (release, failing) =
        start_held_read_ending(
            &store,
            || Err(pool_full_error().context("loading the rows")),
        )
        .await;
    release.send(()).expect("release the failing read");
    let err = failing.await.expect("join").expect_err("the read failed");
    assert_busy_for_want_of_pool(&err);
    release_other.send(()).expect("release the other read");
    assert_eq!(other.await.expect("join").expect("other read"), 1);
}

/// A checkpoint has the store to itself: it does not start beside a
/// running read, and giving up keeps the dirty mark for the next try.
#[tokio::test]
async fn a_checkpoint_waits_for_a_running_read() {
    use crate::traits::VectorStore;
    // A busy checkpoint is recorded as a failed one.
    let _guard = super::super::checkpoint_latch_tests::counter_lock().await;
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    store.dirty.mark();
    let (release, reader) = start_held_read(&store).await;

    let err = store
        .checkpoint()
        .await
        .expect_err("a checkpoint must not run beside a read");
    assert!(is_store_busy(&err), "{err:?}");
    assert!(
        store.is_dirty(),
        "a checkpoint that never ran must leave the store dirty"
    );

    release.send(()).expect("release the read");
    assert_eq!(reader.await.expect("join").expect("held read"), 1);
    store
        .checkpoint()
        .await
        .expect("the checkpoint runs once the read has ended");
    assert!(!store.is_dirty(), "the checkpoint flushed the writes");
}

/// No read enters the engine while a checkpoint is in it. The
/// checkpoint is kept there by a write transaction opened outside the
/// turn: the engine waits up to five seconds for it to end.
#[tokio::test]
async fn a_read_waits_for_a_running_checkpoint() {
    use crate::traits::VectorStore;
    let _guard = super::super::checkpoint_latch_tests::counter_lock().await;
    let (_dir, store) = fresh_store().await;
    let store = Arc::new(store);
    let db = Arc::clone(&store.db);
    let blocker = Connection::new(&db).expect("raw connection");
    blocker
        .query("BEGIN TRANSACTION")
        .expect("open a write transaction");

    let checkpoint = {
        let store = Arc::clone(&store);
        tokio::spawn(async move { store.checkpoint().await })
    };
    wait_until(
        || Arc::clone(&store.store_turn).try_read().is_err(),
        Duration::from_secs(5),
    )
    .await;

    let err = store
        .read_with_turn_within("reading a memory", Duration::from_millis(20), |_| Ok(0u8))
        .await
        .expect_err("a read must wait while a checkpoint holds the turn");
    assert!(is_store_busy(&err), "{err:?}");
    assert!(!checkpoint.is_finished(), "the checkpoint is still running");

    blocker
        .query("ROLLBACK")
        .expect("end the write transaction");
    checkpoint
        .await
        .expect("join")
        .expect("the checkpoint finishes");
    let value = store
        .read_with_turn_within("reading a memory", Duration::from_secs(5), |_| Ok(3u8))
        .await
        .expect("the read runs once the checkpoint has ended");
    assert_eq!(value, 3);
}
