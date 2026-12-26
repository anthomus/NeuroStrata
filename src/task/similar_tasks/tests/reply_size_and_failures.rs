use super::*;

// ---- reply size --------------------------------------------------------

#[tokio::test]
async fn truncates_multibyte_titles_on_grapheme_boundary() {
    let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"; // 18 bytes
    let title = family.repeat(20);
    let assignee = "\u{00FC}".repeat(40); // 80 bytes
    let store = fresh().await;
    put(
        &store,
        "simns-emoji",
        &title,
        at(0.9),
        json!({"assignee": assignee}),
        json!({}),
    )
    .await;
    let found = run(&store).await;
    let row = &rows(&found)[0];
    assert_eq!(row["title"], json!(family.repeat(13)));
    assert_eq!(row["title_truncated"], json!(true));
    assert_eq!(row.get("assignee"), Some(&json!("\u{00FC}".repeat(32))));
    let text = serde_json::to_string(row).unwrap();
    let back: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(&back, row);
}

fn oversized_id(tag: &str) -> String {
    format!("{NS}::{tag}-{}", "p".repeat(2100))
}

#[tokio::test]
async fn oversized_best_match_then_three_ordinary() {
    let store = fresh().await;
    put_near(&store, &oversized_id("big"), 0.99).await;
    put_near(&store, "simns-a", 0.90).await;
    put_near(&store, "simns-b", 0.89).await;
    put_near(&store, "simns-c", 0.88).await;
    let found = run(&store).await;
    assert_eq!(names(&found), vec!["simns-a", "simns-b", "simns-c"]);
    assert_eq!(dropped_and_incomplete(&found), (1, false));
}

#[tokio::test]
async fn oversized_row_on_several_pages_counted_once() {
    let inner = fresh().await;
    put_near(&inner, &oversized_id("big"), 0.99).await;
    for i in 0..25 {
        put_with(
            &inner,
            &format!("simns-done{i:02}"),
            0.95,
            json!({"status": "done"}),
            json!({}),
        )
        .await;
    }
    put_near(&inner, "simns-valid", 0.80).await;
    let hook = HookStore::wrap(inner);
    let found = run(&as_dyn(&hook)).await;
    assert!(
        hook.lookups.load(AtomicOrdering::SeqCst) >= 2,
        "several pages"
    );
    assert_eq!(names(&found), vec!["simns-valid"]);
    assert_eq!(dropped_and_incomplete(&found), (1, false));
}

#[tokio::test]
async fn oversized_row_failing_verification_still_counted() {
    let store = fresh().await;
    put(
        &store,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    put_with(
        &store,
        &oversized_id("staged"),
        0.95,
        json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
        json!({}),
    )
    .await;
    let found = run(&store).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (1, false));
}

/// The `similar_tasks` array as it appears in the encoded reply.
fn array_text(text: &str) -> &str {
    let key = "\"similar_tasks\": ";
    let start = text.find(key).expect("field present") + key.len();
    let end = start + text[start..].find("\n  ]").expect("array end") + "\n  ]".len();
    &text[start..end]
}

#[tokio::test]
async fn array_just_over_2048_bytes_drops_lowest() {
    let now = chrono::Utc::now().timestamp();
    let id = |tag: char, pad: usize| format!("{NS}::{tag}{}", "q".repeat(pad));
    let payload =
        |tag: char| task_payload(&format!("{tag} {}", "w".repeat(200)), json!({}), json!({}));
    let scores = [('a', 0.9f32), ('b', 0.89), ('c', 0.88)];
    let bytes = |pad: usize| {
        let all: Vec<Value> = scores
            .iter()
            .map(|(tag, s)| entry(&id(*tag, pad), &payload(*tag), *s, now))
            .collect();
        reply_array_bytes(&all)
    };
    let pad = (1..3000)
        .find(|p| bytes(*p) > BYTES)
        .expect("a pad crosses the budget");
    assert!(bytes(pad) <= BYTES + 8, "just over: {}", bytes(pad));

    let store = fresh().await;
    for (tag, s) in scores {
        put(
            &store,
            &id(tag, pad),
            &payload(tag).content,
            at(f64::from(s)),
            json!({}),
            json!({}),
        )
        .await;
    }
    let found = run(&store).await;
    assert_eq!(names(&found), vec![id('a', pad), id('b', pad)]);
    assert_eq!(dropped_and_incomplete(&found), (1, false));
    let kept = rows(&found).clone();
    let mut reply = json!({ "id": NEW, "namespace": NS });
    insert_into_reply(&mut reply, found);
    let text = serde_json::to_string_pretty(&reply).unwrap();
    let array = array_text(&text);
    assert!(array.len() <= BYTES, "{}", array.len());
    assert_eq!(
        array.len(),
        reply_array_bytes(&kept),
        "the size model matches the reply"
    );
    assert_eq!(reply["similar_tasks_dropped"], json!(1));
}

// ---- held ----------------------------------------------------------

#[tokio::test]
async fn held_matches_task_get_claim() {
    let now = chrono::Utc::now();
    let recent = now.to_rfc3339();
    let old = (now - chrono::Duration::days(3)).to_rfc3339();
    let claim = |session: &str, at: &str| json!({"holder": {"session_id": session}, "claimed_at": at, "seen_at": at});
    let fixtures: Vec<(&str, Value)> = vec![
        (
            "simns-live",
            json!({"status": "in_progress", "assignee": "agent-a", "session_id": "sess-a", "claim": claim("sess-a", &recent), "updated_at": recent}),
        ),
        (
            "simns-stale",
            json!({"status": "in_progress", "assignee": "agent-b", "session_id": "sess-b", "claim": claim("sess-b", &old), "updated_at": old}),
        ),
        ("simns-free", json!({})),
        ("simns-assigned", json!({"assignee": "agent-c"})),
        (
            "simns-released",
            json!({"claim": claim("sess-d", &old), "updated_at": recent}),
        ),
        (
            "simns-ended",
            json!({"status": "in_progress", "claim": {"holder": {"session_id": "sess-e"}, "claimed_at": recent, "seen_at": recent, "ended": {"reason": "released", "at": recent}}, "updated_at": recent}),
        ),
        (
            "simns-malformed",
            json!({"status": "in_progress", "assignee": "agent-f", "session_id": "sess-f", "claim": "garbage", "updated_at": recent}),
        ),
        (
            "simns-legacy",
            json!({"status": "in_progress", "assignee": "agent-g", "session_id": "sess-g", "updated_at": recent}),
        ),
    ];
    let store = fresh().await;
    for (id, task) in &fixtures {
        put(&store, id, &title_of(id), far(), task.clone(), json!({})).await;
    }
    let mut held_ids = Vec::new();
    for (id, _) in &fixtures {
        let (_, payload) = store.get(NS, id).await.unwrap().unwrap();
        let row = entry(id, &payload, 0.9, now.timestamp());
        let reply =
            crate::task::handle_task_get(json!({"namespace": NS, "id": id}), store.clone()).await;
        let reply: Value = serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{reply}: {e}"));
        let c = &reply["claim"];
        let want = !c["holder"].is_null() && c["live"] == json!(true) && c["ended"].is_null();
        assert_eq!(row["held"], json!(want), "{id}: claim view {c}");
        if want {
            held_ids.push(id.to_string());
        }
    }
    assert!(held_ids.contains(&"simns-live".to_string()), "{held_ids:?}");
    assert!(
        !held_ids.contains(&"simns-stale".to_string()),
        "{held_ids:?}"
    );
    assert!(
        !held_ids.contains(&"simns-assigned".to_string()),
        "{held_ids:?}"
    );
    assert!(
        !held_ids.contains(&"simns-ended".to_string()),
        "{held_ids:?}"
    );

    // Through detection: the live claim shows as held.
    put(
        &store,
        "simns-live",
        &title_of("simns-live"),
        at(0.9),
        fixtures[0].1.clone(),
        json!({}),
    )
    .await;
    let found = run(&store).await;
    assert_eq!(names(&found), vec!["simns-live"]);
    let row = &rows(&found)[0];
    assert_eq!(row["held"], json!(true));
    assert_eq!(row.get("assignee"), Some(&json!("agent-a")));
}

// ---- failures and time -------------------------------------------------

#[tokio::test]
async fn read_error_in_check_fails_not_empty() {
    let inner = fresh().await;
    put_near(&inner, "simns-x", 0.9).await;
    put(
        &inner,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "done", "committed_follow_ups": ["simns-kid0"]}),
        json!({}),
    )
    .await;
    put_with(
        &inner,
        "simns-kid0",
        0.85,
        json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
        json!({}),
    )
    .await;
    let hook = HookStore::wrap(inner);
    let store = as_dyn(&hook);
    assert_eq!(
        names(&run(&store).await),
        vec!["simns-x", "simns-kid0"],
        "control"
    );

    hook.set(|h| h.fail_fresh = HashSet::from(["simns-x".to_string()]));
    assert_eq!(reason(&run(&store).await), ROW_UNREADABLE, "fresh read");
    hook.set(|h| {
        h.fail_fresh.clear();
        h.fail_reads = HashSet::from(["simns-x".to_string()]);
    });
    assert_eq!(reason(&run(&store).await), ROW_UNREADABLE, "typed lookup");
    hook.set(|h| h.fail_reads = HashSet::from(["simns-par0".to_string()]));
    assert_eq!(reason(&run(&store).await), PARENT_UNREADABLE, "parent read");
    hook.set(|h| h.fail_reads = HashSet::from([NEW.to_string()]));
    assert_eq!(reason(&run(&store).await), TREE_UNWALKED, "ancestor walk");
    hook.set(|h| {
        h.fail_reads.clear();
        h.lookup_error = Some("engine exploded".to_string());
    });
    assert_eq!(reason(&run(&store).await), LOOKUP_FAILED, "lookup");
    hook.set(|h| {
        h.lookup_error = Some("task similarity lookup is not supported by this store".to_string())
    });
    assert_eq!(
        reason(&run(&store).await),
        LOOKUP_UNSUPPORTED,
        "unsupported"
    );
}

/// A store with a listed row and a staged follow-up, so every read site
/// of the check runs: the identity read, the row read, the fresh read, the
/// parent read, the ancestor walk and the lookup page.
async fn busy_fixture() -> Arc<HookStore> {
    let inner = fresh().await;
    put_near(&inner, "simns-x", 0.9).await;
    put(
        &inner,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "done", "committed_follow_ups": ["simns-kid0"]}),
        json!({}),
    )
    .await;
    put_with(
        &inner,
        "simns-kid0",
        0.85,
        json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
        json!({}),
    )
    .await;
    HookStore::wrap(inner)
}

/// Every wrapped read site: its busy key and the reason it reports when
/// the read cannot be made.
fn busy_sites() -> Vec<(&'static str, &'static str)> {
    vec![
        ("identity", LOOKUP_FAILED),
        ("get:simns-x", ROW_UNREADABLE),
        ("fresh:simns-x", ROW_UNREADABLE),
        ("get:simns-par0", PARENT_UNREADABLE),
        ("get_resolved:simns-new0", TREE_UNWALKED),
        ("lookup", LOOKUP_FAILED),
    ]
}

#[tokio::test]
async fn busy_once_on_each_read_still_lists() {
    for (key, _) in busy_sites() {
        let hook = busy_fixture().await;
        let store = as_dyn(&hook);
        hook.set(|h| {
            h.busy.insert(key.to_string(), (1, false));
        });
        assert_eq!(
            names(&run(&store).await),
            vec!["simns-x", "simns-kid0"],
            "{key}"
        );
        assert_eq!(hook.busy_count(key), 1, "{key}: busy answered once");
    }
}

#[tokio::test]
async fn busy_every_time_fails_with_the_sites_own_reason() {
    for (key, expected) in busy_sites() {
        let hook = busy_fixture().await;
        let store = as_dyn(&hook);
        hook.set(|h| {
            h.busy.insert(key.to_string(), (99, false));
        });
        assert_eq!(reason(&run(&store).await), expected, "{key}");
        assert_eq!(
            hook.busy_count(key),
            crate::store::ladybug::BUSY_READ_ATTEMPTS,
            "{key}: tried the attempt limit, no more"
        );
    }
}

#[tokio::test]
async fn post_dispatch_busy_is_not_retried() {
    for (key, expected) in busy_sites() {
        let hook = busy_fixture().await;
        let store = as_dyn(&hook);
        hook.set(|h| {
            h.busy.insert(key.to_string(), (99, true));
        });
        assert_eq!(reason(&run(&store).await), expected, "{key}");
        assert_eq!(hook.busy_count(key), 1, "{key}: one try");
    }
}

#[tokio::test]
async fn busy_retries_do_not_change_the_logical_read_count() {
    let control = busy_fixture().await;
    let _ = run(&as_dyn(&control)).await;
    let expected = control.reads();
    let hook = busy_fixture().await;
    hook.set(|h| {
        h.busy.insert("get:simns-x".to_string(), (2, false));
        h.busy.insert("fresh:simns-x".to_string(), (1, false));
    });
    let _ = run(&as_dyn(&hook)).await;
    assert_eq!(hook.reads(), expected);
}

#[tokio::test]
async fn stalled_assembly_ancestor_and_check_each_time_out() {
    let inner = fresh().await;
    put_near(&inner, "simns-x", 0.9).await;
    let hook = HookStore::wrap(inner);
    let store = as_dyn(&hook);

    let started = std::time::Instant::now();
    let found = ASSEMBLY_STALL
        .scope(Duration::from_secs(3), run(&store))
        .await;
    assert_eq!(reason(&found), TIMED_OUT, "assembly");
    assert!(
        started.elapsed() < Duration::from_millis(2900),
        "{:?}",
        started.elapsed()
    );

    hook.set(|h| h.stall_resolved = HashSet::from([NEW.to_string()]));
    let started = std::time::Instant::now();
    assert_eq!(reason(&run(&store).await), TIMED_OUT, "ancestor walk");
    assert!(started.elapsed() < Duration::from_millis(2900));

    hook.set(|h| {
        h.stall_resolved.clear();
        h.stall_fresh = HashSet::from(["simns-x".to_string()]);
    });
    let started = std::time::Instant::now();
    assert_eq!(reason(&run(&store).await), TIMED_OUT, "per-row check");
    assert!(started.elapsed() < Duration::from_millis(2900));
}

/// The store's batched point reads (a plain store) and the one-by-one
/// reads (the same store behind a wrapper without the batch) give the
/// same answer, including when rows are rejected across several batches.
#[tokio::test]
async fn batched_and_one_by_one_checks_answer_alike() {
    let staged = json!({"follow_up_staged": true, "spawned_from": "simns-par0"});
    let committed = json!({
        "follow_up_staged": true,
        "spawned_from": "simns-par1",
    });
    type Fixture = Vec<(String, f64, Value)>;
    let row = |id: &str, c: f64, task: &Value| (id.to_string(), c, task.clone());
    // (label, rows, ids listed, (dropped, incomplete))
    type Expect = (&'static str, Fixture, Vec<&'static str>, (usize, bool));
    let fixtures: Vec<Expect> = vec![
        (
            "five rejected, then two",
            (0..5)
                .map(|i| row(&format!("simns-s{i}"), 0.95 - 0.01 * f64::from(i), &staged))
                .chain([
                    row("simns-ok0", 0.85, &json!({})),
                    row("simns-ok1", 0.84, &json!({})),
                ])
                .collect(),
            vec!["simns-ok0", "simns-ok1"],
            (0, false),
        ),
        (
            "committed follow-up between open rows",
            vec![
                row("simns-a", 0.93, &json!({})),
                row("simns-kid", 0.92, &committed),
                row("simns-s0", 0.91, &staged),
                row("simns-b", 0.90, &json!({"status": "blocked"})),
                row("simns-c", 0.89, &json!({"status": "in_progress"})),
            ],
            vec!["simns-a", "simns-kid", "simns-b"],
            (0, false),
        ),
        (
            "twelve rejected",
            (0..12)
                .map(|i| {
                    row(
                        &format!("simns-r{i:02}"),
                        0.95 - 0.005 * f64::from(i),
                        &staged,
                    )
                })
                .collect(),
            vec![],
            (0, true),
        ),
        (
            "four open",
            vec![
                row("simns-o1", 0.9, &json!({})),
                row("simns-o2", 0.89, &json!({})),
                row("simns-o3", 0.88, &json!({})),
                row("simns-o4", 0.87, &json!({})),
            ],
            vec!["simns-o1", "simns-o2", "simns-o3"],
            (0, false),
        ),
    ];
    for (label, rows, listed, outcome) in fixtures {
        let store = fresh().await;
        put(
            &store,
            "simns-par0",
            "parent",
            far(),
            json!({"status": "in_progress"}),
            json!({}),
        )
        .await;
        put(
            &store,
            "simns-par1",
            "parent",
            far(),
            json!({"status": "done", "committed_follow_ups": ["simns-kid"]}),
            json!({}),
        )
        .await;
        for (id, c, task) in rows {
            put_with(&store, &id, c, task, json!({})).await;
        }
        // The plain store batches its point reads; without this the
        // comparison below could be two one-by-one runs.
        let probe = crate::traits::TaskCheckRequest {
            id: "simns-par0".to_string(),
            spellings: vec!["simns-par0".to_string()],
        };
        assert!(
            matches!(store.task_check_reads(NS, &[probe]).await, Ok(Some(_))),
            "{label}: the plain store batches"
        );
        let batched = run(&store).await;
        assert_eq!(names(&batched), listed, "{label}: batched ids");
        assert_eq!(
            dropped_and_incomplete(&batched),
            outcome,
            "{label}: batched"
        );
        let hook = HookStore::wrap(store.clone());
        let one_by_one = run(&as_dyn(&hook)).await;
        assert!(
            hook.reads().iter().any(|(kind, _)| *kind == "fresh"),
            "{label}: the wrapper reads one by one"
        );
        assert_eq!(names(&one_by_one), listed, "{label}: one-by-one ids");
        assert_eq!(
            dropped_and_incomplete(&one_by_one),
            outcome,
            "{label}: one-by-one"
        );
        assert_eq!(format!("{batched:?}"), format!("{one_by_one:?}"), "{label}");
    }
}

/// A store with three similar open rows behind a wrapper that answers
/// with the real store's batch, plus the reads it records.
async fn batch_fixture(rows: &[(&str, f64)]) -> Arc<HookStore> {
    let inner = fresh().await;
    for (id, c) in rows {
        put_near(&inner, id, *c).await;
    }
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.batch = true);
    hook
}

fn one_by_one_reads(hook: &HookStore) -> Vec<(&'static str, String)> {
    hook.reads()
        .into_iter()
        .filter(|(kind, _)| *kind == "get" || *kind == "fresh")
        .collect()
}

fn deletes(id: &'static str) -> Mutation {
    Box::new(move |s: Arc<dyn VectorStore>| {
        Box::pin(async move {
            s.delete(NS, id).await.expect("delete");
        })
    })
}

/// A batched row whose legacy-alias reload met a busy turn is read again
/// one by one under the check's retry, as before the batch: a row deleted
/// since the lookup is then skipped, not reported unreadable.
#[tokio::test]
async fn busy_alias_reload_in_a_batch_is_read_again_under_the_retry() {
    let hook = batch_fixture(&[("simns-a", 0.9), ("simns-b", 0.85)]).await;
    hook.set(|h| {
        h.batch_alias_busy.insert("simns-a".to_string());
        h.after_first_page = vec![deletes("simns-a")];
    });
    let found = run(&as_dyn(&hook)).await;
    assert_eq!(names(&found), vec!["simns-b"], "{found:?}");
    let reads = hook.reads();
    assert!(
        reads.contains(&("batch", "simns-a".to_string())),
        "{reads:?}"
    );
    assert!(reads.contains(&("get", "simns-a".to_string())), "{reads:?}");

    // Still there: read again, and named.
    let hook = batch_fixture(&[("simns-a", 0.9), ("simns-b", 0.85)]).await;
    hook.set(|h| {
        h.batch_alias_busy.insert("simns-a".to_string());
    });
    assert_eq!(
        names(&run(&as_dyn(&hook)).await),
        vec!["simns-a", "simns-b"]
    );
}

/// A failed batched point read fails the check at that row; nothing is
/// read one by one after it.
#[tokio::test]
async fn batched_read_failure_fails_at_its_row() {
    let hook = batch_fixture(&[("simns-a", 0.9), ("simns-b", 0.88), ("simns-c", 0.86)]).await;
    hook.set(|h| {
        h.batch_get_fail.insert("simns-b".to_string());
    });
    assert_eq!(reason(&run(&as_dyn(&hook)).await), ROW_UNREADABLE);
    let batched: Vec<String> = hook
        .reads()
        .into_iter()
        .filter(|(kind, _)| *kind == "batch")
        .map(|(_, id)| id)
        .collect();
    assert_eq!(batched, vec!["simns-a", "simns-b"]);
    assert!(one_by_one_reads(&hook).is_empty(), "{:?}", hook.reads());
}

/// A failed batched fresh read fails the check only for a row whose
/// lookup passed, as the one-by-one path made that read only then.
#[tokio::test]
async fn batched_fresh_failure_counts_only_where_the_row_is_read() {
    let hook = batch_fixture(&[("simns-a", 0.9), ("simns-b", 0.85)]).await;
    hook.set(|h| {
        h.batch_fresh_fail.insert("simns-a".to_string());
    });
    assert_eq!(reason(&run(&as_dyn(&hook)).await), ROW_UNREADABLE, "found");

    // Deleted after the lookup: the lookup finds nothing, so the failed
    // fresh read is never used.
    let hook = batch_fixture(&[("simns-a", 0.9), ("simns-b", 0.85)]).await;
    hook.set(|h| {
        h.batch_fresh_fail.insert("simns-a".to_string());
        h.after_first_page = vec![deletes("simns-a")];
    });
    assert_eq!(
        names(&run(&as_dyn(&hook)).await),
        vec!["simns-b"],
        "missing"
    );
    assert!(one_by_one_reads(&hook).is_empty(), "{:?}", hook.reads());
}

/// The batch's own store turn keeps the busy retry: retried before
/// dispatch up to the attempt limit, never after dispatch.
#[tokio::test]
async fn busy_batch_turn_is_retried_like_one_read() {
    let rows = [("simns-a", 0.9), ("simns-b", 0.85)];
    let hook = batch_fixture(&rows).await;
    hook.set(|h| {
        h.busy.insert("batch".to_string(), (1, false));
    });
    assert_eq!(
        names(&run(&as_dyn(&hook)).await),
        vec!["simns-a", "simns-b"]
    );
    assert_eq!(hook.busy_count("batch"), 1);
    assert_eq!(hook.batches.load(AtomicOrdering::SeqCst), 1);
    assert!(one_by_one_reads(&hook).is_empty(), "{:?}", hook.reads());

    let hook = batch_fixture(&rows).await;
    hook.set(|h| {
        h.busy.insert("batch".to_string(), (99, false));
    });
    assert_eq!(reason(&run(&as_dyn(&hook)).await), ROW_UNREADABLE);
    assert_eq!(
        hook.busy_count("batch"),
        crate::store::ladybug::BUSY_READ_ATTEMPTS
    );

    let hook = batch_fixture(&rows).await;
    hook.set(|h| {
        h.busy.insert("batch".to_string(), (99, true));
    });
    assert_eq!(reason(&run(&as_dyn(&hook)).await), ROW_UNREADABLE);
    assert_eq!(hook.busy_count("batch"), 1);
}

/// On the batch path: ten checks at most, in at most four batches, and
/// at most 40 logical point reads (each batched row counts its spellings
/// and its fresh read; parent reads count one each).
#[tokio::test]
async fn batch_path_stays_within_10_checks_40_point_reads() {
    let inner = fresh().await;
    put(
        &inner,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    for i in 0..12 {
        put_with(
            &inner,
            &format!("simns-kid{i:02}"),
            0.95 - 0.005 * i as f64,
            json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
            json!({}),
        )
        .await;
    }
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.batch = true);
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, true));
    let reads = hook.reads();
    let batched: Vec<&String> = reads
        .iter()
        .filter(|(kind, _)| *kind == "batch")
        .map(|(_, id)| id)
        .collect();
    let parents = reads
        .iter()
        .filter(|(kind, id)| *kind == "get" && id == "simns-par0")
        .count();
    let point_reads: usize = batched
        .iter()
        .map(|id| crate::task::typed_reads::task_spellings(NS, id).len() + 1)
        .sum::<usize>()
        + parents;
    assert_eq!(batched.len(), CHECKED, "{reads:?}");
    assert!(hook.batches.load(AtomicOrdering::SeqCst) <= 4);
    assert!(point_reads <= 40, "{point_reads} point reads: {reads:?}");
    assert!(
        !reads
            .iter()
            .any(|(kind, id)| (*kind == "get" || *kind == "fresh")
                && id != "simns-par0"
                && id != NEW),
        "{reads:?}"
    );
}

#[tokio::test]
async fn query_count_at_most_3_lookups_10_checks_40_point_reads() {
    let inner = fresh().await;
    put(
        &inner,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    for i in 0..12 {
        put_with(
            &inner,
            &format!("simns-kid{i:02}"),
            0.95 - 0.005 * i as f64,
            json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
            json!({}),
        )
        .await;
    }
    let hook = HookStore::wrap(inner);
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, true));
    let lookups = hook.lookups.load(AtomicOrdering::SeqCst);
    let reads = hook.reads();
    let checks = reads.iter().filter(|(kind, _)| *kind == "fresh").count();
    let point_reads = reads.iter().filter(|(_, id)| id != NEW).count();
    let page_rows = hook.page_rows.load(AtomicOrdering::SeqCst);
    assert!(lookups <= 3, "{lookups} lookups");
    assert_eq!(checks, CHECKED, "{reads:?}");
    assert!(point_reads <= 40, "{point_reads} point reads: {reads:?}");
    assert!(page_rows <= 20 + 100 + 500, "{page_rows} page rows");
}

/// The worst case per check: the canonical spelling misses, so the typed
/// lookup reads two spellings, then the fresh read and the parent read.
#[tokio::test]
async fn worst_case_two_spellings_and_parent_stay_within_40_point_reads() {
    let inner = fresh().await;
    put(
        &inner,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    let hook = HookStore::wrap(inner);
    let staged = json!({"follow_up_staged": true, "spawned_from": "simns-par0"});
    hook.set(|h| {
        for i in 0..12 {
            // A lower-case prefix: canonical `SimNs::kidNN` holds no row.
            let id = format!("simns::kid{i:02}");
            let c = 0.95 - 0.005 * f64::from(i);
            let payload = task_payload(&title_of(&id), staged.clone(), json!({}));
            let distance = (2.0 - 2.0 * c).sqrt() as f32;
            h.injected
                .push(injected_row(&id, distance, payload.clone()));
            h.virtual_rows.insert(id, (at(c), payload));
        }
    });
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty(), "{found:?}");
    assert_eq!(dropped_and_incomplete(&found), (0, true));
    let reads = hook.reads();
    let checks = reads.iter().filter(|(kind, _)| *kind == "fresh").count();
    let canonical_misses = reads
        .iter()
        .filter(|(kind, id)| *kind == "get" && id.starts_with("SimNs::kid"))
        .count();
    let point_reads = reads.iter().filter(|(_, id)| id != NEW).count();
    assert_eq!(checks, CHECKED, "{reads:?}");
    assert_eq!(canonical_misses, CHECKED, "every check read two spellings");
    assert_eq!(point_reads, 40, "{reads:?}");
}

#[tokio::test]
async fn raw_score_observer_sees_every_candidate() {
    let store = fresh().await;
    put_near(&store, "simns-obs-ok", 0.9).await;
    put_with(
        &store,
        "simns-obs-done",
        0.95,
        json!({"status": "done"}),
        json!({}),
    )
    .await;
    put_near(&store, "simns-obs-low", 0.5).await;
    put(
        &store,
        "simns-obs-long",
        "long",
        scaled(0.9, 1.5),
        json!({}),
        json!({}),
    )
    .await;
    let seen: Arc<Mutex<HashMap<String, f32>>> = Arc::default();
    let sink = seen.clone();
    set_raw_score_observer(Box::new(move |id, score| {
        if id.starts_with("simns-obs-") {
            sink.lock().unwrap().insert(id.to_string(), score);
        }
    }));
    let found = run(&store).await;
    clear_raw_score_observer();
    assert_eq!(names(&found), vec!["simns-obs-ok"]);
    let seen = seen.lock().unwrap().clone();
    for (id, want) in [
        ("simns-obs-ok", 0.9f32),
        ("simns-obs-done", 0.95),
        ("simns-obs-low", 0.5),
        ("simns-obs-long", 0.9),
    ] {
        let got = seen
            .get(id)
            .copied()
            .unwrap_or_else(|| panic!("{id} unseen: {seen:?}"));
        assert!((got - want).abs() < 1e-4, "{id}: {got} vs {want}");
    }
}
