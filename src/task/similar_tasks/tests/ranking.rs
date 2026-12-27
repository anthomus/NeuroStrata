use super::*;

// ---- cutoff, ranking, top three --------------------------------------

#[tokio::test]
async fn names_near_copy_and_not_unrelated() {
    let store = nomic_identity_store().await;
    seed_namespace(&store).await;
    let emb = TableEmbedder::new(
        &[
            ("Fix the login timeout", at(1.0)),
            ("Fix login timeout bug", at(0.95)),
            ("Write the release notes", vec![0.0, 1.0, 0.0, 0.0]),
            ("Plan the offsite", far()),
        ],
        1.0,
    );
    let near = create(&store, &emb, "Fix the login timeout").await;
    let _unrelated = create(&store, &emb, "Write the release notes").await;
    let new = create(&store, &emb, "Fix login timeout bug").await;
    let (vector, _) = store.get(NS, &new).await.unwrap().unwrap();
    let found = find_similar_tasks(&store, NS, &new, &vector, ME).await;
    assert_eq!(names(&found), vec![near]);
    assert_eq!(rows(&found)[0]["similarity"], json!(0.95));

    let other = create(&store, &emb, "Plan the offsite").await;
    let (vector, _) = store.get(NS, &other).await.unwrap().unwrap();
    let found = find_similar_tasks(&store, NS, &other, &vector, ME).await;
    assert!(names(&found).is_empty(), "{found:?}");
    assert_eq!(dropped_and_incomplete(&found), (0, false));
}

#[tokio::test]
async fn cutoff_boundary_0_75_named_0_7499_not() {
    // Exactly 0.75 on a unit row, from the formula alone.
    assert!(cosine_from_distance(0.5f32.sqrt(), 1.0) >= MIN_COSINE);
    assert!(cosine_from_distance((2.0f64 - 2.0 * 0.7499).sqrt() as f32, 1.0) < MIN_COSINE);
    // Through the store, 0.75 to float precision is named.
    let store = fresh().await;
    put_near(&store, "simns-at75", 0.750_001).await;
    put_near(&store, "simns-below", 0.7499).await;
    let found = run(&store).await;
    assert_eq!(names(&found), vec!["simns-at75"]);
    assert_eq!(rows(&found)[0]["similarity"], json!(0.75));
}

#[tokio::test]
async fn only_top_three_ties_by_id() {
    let store = fresh().await;
    for id in ["simns-d", "simns-c", "simns-b", "simns-a"] {
        put_near(&store, id, 0.9).await;
    }
    put_near(&store, "simns-e", 0.8).await;
    let found = run(&store).await;
    assert_eq!(names(&found), vec!["simns-a", "simns-b", "simns-c"]);
    assert_eq!(dropped_and_incomplete(&found), (0, false));
}

#[tokio::test]
async fn ranks_by_cosine_not_distance() {
    let store = fresh().await;
    // A: higher cosine but a longer stored vector, so farther away.
    put(
        &store,
        "simns-a",
        "a",
        scaled(0.9001, 1.0009),
        json!({}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-b",
        "b",
        scaled(0.9000, 0.9991),
        json!({}),
        json!({}),
    )
    .await;
    let page = store
        .nearest_page_by_raw_distance(
            NS,
            Q.to_vec(),
            crate::traits::RawDistanceQuery {
                limit: 20,
                scope: DedupCandidateScope::Task,
            },
        )
        .await
        .unwrap();
    let order: Vec<&str> = page.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(order, vec![NEW, "simns-b", "simns-a"], "distance order");
    assert_eq!(names(&run(&store).await), vec!["simns-a", "simns-b"]);
}

// ---- which tasks may be named ----------------------------------------

#[tokio::test]
async fn open_in_progress_blocked_named_done_retired_archived_not() {
    let store = fresh().await;
    put_with(&store, "simns-open", 0.80, json!({}), json!({})).await;
    put_with(
        &store,
        "simns-prog",
        0.81,
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    put_with(
        &store,
        "simns-blkd",
        0.82,
        json!({"status": "blocked"}),
        json!({}),
    )
    .await;
    put_with(
        &store,
        "simns-done",
        0.99,
        json!({"status": "done"}),
        json!({}),
    )
    .await;
    put_with(
        &store,
        "simns-retd",
        0.98,
        json!({}),
        json!({"valid_to": 1}),
    )
    .await;
    put_with(
        &store,
        "simns-arch",
        0.97,
        json!({}),
        json!({"archived": true}),
    )
    .await;
    let found = run(&store).await;
    assert_eq!(
        names(&found),
        vec!["simns-blkd", "simns-prog", "simns-open"]
    );
    let statuses: Vec<&str> = rows(&found)
        .iter()
        .map(|r| r["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, vec!["blocked", "in_progress", "open"]);
}

#[tokio::test]
async fn missing_top_level_status_with_nested_status_not_named() {
    let store = fresh().await;
    put_with(
        &store,
        "simns-nest",
        0.95,
        json!({"status": null, "task": {"status": "open"}}),
        json!({}),
    )
    .await;
    put_with(&store, "simns-malf", 0.94, json!({"status": 5}), json!({})).await;
    put_with(
        &store,
        "simns-unkn",
        0.93,
        json!({"status": "canceled"}),
        json!({}),
    )
    .await;
    put_near(&store, "simns-ctrl", 0.80).await;
    assert_eq!(names(&run(&store).await), vec!["simns-ctrl"]);
}

#[tokio::test]
async fn staged_followups_each_form() {
    const KID: &str = "simns-kid0";
    const PAR: &str = "simns-par0";
    let staged =
        |status: &str| json!({"status": status, "follow_up_staged": true, "spawned_from": PAR});

    // Parked as done: never named.
    let store = fresh().await;
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "done", "committed_follow_ups": [KID]}),
        json!({}),
    )
    .await;
    put_with(&store, KID, 0.9, staged("done"), json!({})).await;
    assert!(names(&run(&store).await).is_empty(), "parked done");

    // Activated (flag removed): named like any open task.
    let store = fresh().await;
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    put_with(&store, KID, 0.9, json!({"spawned_from": PAR}), json!({})).await;
    assert_eq!(names(&run(&store).await), vec![KID], "activated");

    // Open and still staged: named once its declared parent committed it,
    // and still named after that parent reopens.
    let store = fresh().await;
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "done", "committed_follow_ups": [KID]}),
        json!({}),
    )
    .await;
    put_with(&store, KID, 0.9, staged("open"), json!({})).await;
    assert_eq!(names(&run(&store).await), vec![KID], "committed");
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "open", "committed_follow_ups": [KID]}),
        json!({}),
    )
    .await;
    assert_eq!(names(&run(&store).await), vec![KID], "parent reopened");

    // Staged, parent has not committed it.
    let store = fresh().await;
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    put_with(&store, KID, 0.9, staged("open"), json!({})).await;
    assert!(names(&run(&store).await).is_empty(), "not committed");

    // Missing or malformed spawned_from.
    let store = fresh().await;
    put_with(
        &store,
        "simns-kid1",
        0.9,
        json!({"follow_up_staged": true}),
        json!({}),
    )
    .await;
    put_with(
        &store,
        "simns-kid2",
        0.9,
        json!({"follow_up_staged": true, "spawned_from": 7}),
        json!({}),
    )
    .await;
    assert!(
        names(&run(&store).await).is_empty(),
        "missing or malformed parent"
    );

    // A non-task parent whose stray list names the child.
    let store = fresh().await;
    let mut fact = task_payload("a fact", json!({"committed_follow_ups": [KID]}), json!({}));
    fact.memory_type = "fact".to_string();
    store.upsert(NS, PAR, far(), fact).await.unwrap();
    put_with(&store, KID, 0.9, staged("open"), json!({})).await;
    assert!(names(&run(&store).await).is_empty(), "non-task parent");

    // Committed only by another task, not its declared parent.
    let store = fresh().await;
    put(
        &store,
        PAR,
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-oth0",
        "other",
        far(),
        json!({"status": "done", "committed_follow_ups": [KID]}),
        json!({}),
    )
    .await;
    put_with(&store, KID, 0.9, staged("open"), json!({})).await;
    assert!(
        names(&run(&store).await).is_empty(),
        "committed by another task"
    );
}

#[tokio::test]
async fn ancestors_not_named() {
    const CTRL: &str = "simns-ctrl";

    // Parent and grandparent.
    let store = nomic_identity_store().await;
    put_new(&store, json!({"contained_by": "simns-par0"})).await;
    put_with(
        &store,
        "simns-par0",
        0.95,
        json!({}),
        json!({"contained_by": "simns-gra0"}),
    )
    .await;
    put_near(&store, "simns-gra0", 0.93).await;
    put_near(&store, CTRL, 0.80).await;
    assert_eq!(names(&run(&store).await), vec![CTRL], "parent, grandparent");

    // A replaced parent: its successor is an ancestor too.
    let store = nomic_identity_store().await;
    put_new(&store, json!({"contained_by": "simns-old0"})).await;
    put_with(
        &store,
        "simns-old0",
        0.97,
        json!({}),
        json!({"valid_to": 1, "superseded_by": "simns-suc0"}),
    )
    .await;
    put_near(&store, "simns-suc0", 0.95).await;
    put_near(&store, CTRL, 0.80).await;
    assert_eq!(names(&run(&store).await), vec![CTRL], "replaced parent");

    // Two parents.
    let store = nomic_identity_store().await;
    put_new(
        &store,
        json!({"contained_by": ["simns-par1", "simns-par2"]}),
    )
    .await;
    put_near(&store, "simns-par1", 0.95).await;
    put_near(&store, "simns-par2", 0.94).await;
    put_near(&store, CTRL, 0.80).await;
    assert_eq!(names(&run(&store).await), vec![CTRL], "two parents");

    // A qualified parent id that resolves to a bare legacy row. A fresh
    // store records no legacy alias (only a migration from an older store
    // does), so the alias is injected at the read the walk uses.
    let inner = nomic_identity_store().await;
    let qualified = format!("{NS}::legacy-par");
    put_new(&inner, json!({"contained_by": qualified.clone()})).await;
    put_near(&inner, "legacy-par", 0.95).await;
    put_near(&inner, CTRL, 0.80).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.alias = Some((qualified, "legacy-par".to_string())));
    assert_eq!(
        names(&run(&as_dyn(&hook)).await),
        vec![CTRL],
        "alias parent"
    );
}

#[tokio::test]
async fn ancestor_walk_past_max_chain_fails() {
    let store = nomic_identity_store().await;
    put_new(&store, json!({"contained_by": "simns-c000"})).await;
    let depth = crate::task::MAX_PARENT_CHAIN + 2;
    for i in 0..depth {
        let next = json!({"contained_by": format!("simns-c{:03}", i + 1)});
        put(
            &store,
            &format!("simns-c{i:03}"),
            "chain",
            far(),
            json!({}),
            next,
        )
        .await;
    }
    assert_eq!(reason(&run(&store).await), TREE_UNWALKED);
}

#[tokio::test]
async fn unreadable_matches_do_not_hide_readable_fourth() {
    let store = fresh().await;
    put_with(
        &store,
        "simns-r1",
        0.99,
        json!({}),
        json!({"visible_to": ["someone-else"]}),
    )
    .await;
    put_with(
        &store,
        "simns-r2",
        0.98,
        json!({}),
        json!({"visible_to": [{"principal": "someone-else"}]}),
    )
    .await;
    put_with(
        &store,
        "simns-r3",
        0.97,
        json!({}),
        json!({"visible_to": "malformed"}),
    )
    .await;
    put_near(&store, "simns-ok", 0.80).await;
    assert_eq!(names(&run(&store).await), vec!["simns-ok"]);
}

#[tokio::test]
async fn excluded_task_never_appears() {
    let store = fresh().await;
    put(
        &store,
        "simns-secret",
        "secret duplicate title",
        at(0.99),
        json!({"status": "done"}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-hidden",
        "hidden duplicate title",
        at(0.98),
        json!({}),
        json!({"visible_to": ["someone-else"]}),
    )
    .await;
    put_near(&store, "simns-ok", 0.80).await;
    let mut reply = json!({ "id": NEW });
    insert_into_reply(&mut reply, run(&store).await);
    let text = serde_json::to_string_pretty(&reply).unwrap();
    for hidden in [
        "simns-secret",
        "secret duplicate",
        "simns-hidden",
        "hidden duplicate",
    ] {
        assert!(!text.contains(hidden), "{hidden} leaked: {text}");
    }
    assert!(text.contains("simns-ok"));
}

// ---- completeness ----------------------------------------------------

/// Ten staged follow-ups whose parent never committed them: each passes
/// the cheap checks and is rejected by the per-row checks.
async fn put_ten_rejected(store: &Arc<dyn VectorStore>) {
    put(
        store,
        "simns-par0",
        "parent",
        far(),
        json!({"status": "in_progress"}),
        json!({}),
    )
    .await;
    for i in 0..10 {
        put_with(
            store,
            &format!("simns-kid{i}"),
            0.95 - 0.005 * i as f64,
            json!({"follow_up_staged": true, "spawned_from": "simns-par0"}),
            json!({}),
        )
        .await;
    }
}

#[tokio::test]
async fn ten_rejected_then_valid_eleventh_same_page_and_next_page_sets_incomplete() {
    // Same page: everything fits on the first page, which is exhausted.
    let store = fresh().await;
    put_ten_rejected(&store).await;
    put_near(&store, "simns-valid", 0.80).await;
    let found = run(&store).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, true), "same page");

    // Next page: ten closer done rows push the eleventh off the first
    // page, which already holds ten passing rows.
    let store = fresh().await;
    put_ten_rejected(&store).await;
    for i in 0..10 {
        put_with(
            &store,
            &format!("simns-done{i}"),
            0.85,
            json!({"status": "done"}),
            json!({}),
        )
        .await;
    }
    put_near(&store, "simns-valid", 0.80).await;
    let found = run(&store).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, true), "next page");

    // Past the stopping distance with nothing left: not incomplete.
    let store = fresh().await;
    put_ten_rejected(&store).await;
    for i in 0..10 {
        put(
            &store,
            &format!("simns-far{i}"),
            "far",
            far(),
            json!({}),
            json!({}),
        )
        .await;
    }
    let found = run(&store).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, false), "proven");
}

#[tokio::test]
async fn exhausted_small_namespace_never_incomplete() {
    let store = fresh().await;
    let found = run(&store).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, false), "first create");
    put_near(&store, "simns-one", 0.9).await;
    let found = run(&store).await;
    assert_eq!(names(&found), vec!["simns-one"]);
    assert_eq!(dropped_and_incomplete(&found), (0, false), "tiny namespace");
}

#[tokio::test]
async fn twenty_one_rows_last_match_found() {
    let inner = fresh().await;
    for i in 0..20 {
        put_with(
            &inner,
            &format!("simns-done{i:02}"),
            0.95,
            json!({"status": "done"}),
            json!({}),
        )
        .await;
    }
    put_near(&inner, "simns-last", 0.80).await;
    let hook = HookStore::wrap(inner);
    let found = run(&as_dyn(&hook)).await;
    assert_eq!(names(&found), vec!["simns-last"]);
    assert_eq!(dropped_and_incomplete(&found), (0, false));
    assert_eq!(
        hook.lookups.load(AtomicOrdering::SeqCst),
        2,
        "the pool grew once"
    );
}

#[tokio::test]
async fn five_thousand_filtered_rows_then_match_sets_incomplete() {
    let inner = fresh().await;
    put_near(&inner, "simns-match", 0.80).await;
    let hook = HookStore::wrap(inner);
    let done = task_payload("done work", json!({"status": "done"}), json!({}));
    hook.set(|h| {
        h.injected = (0..5000)
            .map(|i| injected_row(&format!("simns-x{i:04}"), 0.0, done.clone()))
            .collect();
    });
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty());
    assert_eq!(dropped_and_incomplete(&found), (0, true));
    assert_eq!(hook.lookups.load(AtomicOrdering::SeqCst), 3);
}

// ---- vectors ---------------------------------------------------------

#[tokio::test]
async fn non_unit_stored_rows_skipped() {
    let store = fresh().await;
    put(
        &store,
        "simns-long",
        "long",
        scaled(0.99, 1.002),
        json!({}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-half",
        "half",
        scaled(0.99, 0.5),
        json!({}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-two",
        "two",
        scaled(0.99, 2.0),
        json!({}),
        json!({}),
    )
    .await;
    put_near(&store, "simns-ok", 0.80).await;
    assert_eq!(names(&run(&store).await), vec!["simns-ok"]);
}

#[tokio::test]
async fn zero_vector_row_never_named() {
    let store = fresh().await;
    put(
        &store,
        "simns-zero",
        "zero",
        vec![0.0; 4],
        json!({}),
        json!({}),
    )
    .await;
    put_near(&store, "simns-ok", 0.80).await;
    assert_eq!(names(&run(&store).await), vec!["simns-ok"]);
}

#[tokio::test]
async fn missing_stored_norm_fails() {
    let inner = fresh().await;
    put_near(&inner, "simns-ok", 0.80).await;
    // Enough closer ineligible rows that a lookup that kept going would
    // grow the pool: a missing norm must stop it on the first page.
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
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.strip_norms = true);
    assert_eq!(reason(&run(&as_dyn(&hook)).await), NO_NORMS);
    assert_eq!(
        hook.lookups.load(AtomicOrdering::SeqCst),
        1,
        "failed at once"
    );
}

#[tokio::test]
async fn unsupported_store_is_named_by_the_trait_default_text() {
    let mock: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
    let hook = HookStore::wrap(mock);
    hook.set(|h| h.identity = Some(Some(BUILTIN_EMBEDDING_IDENTITY.to_string())));
    assert_eq!(reason(&run(&as_dyn(&hook)).await), LOOKUP_UNSUPPORTED);
    // Other text that merely mentions support is an ordinary failure.
    let inner = fresh().await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.lookup_error = Some("scan is not supported right now".to_string()));
    assert_eq!(reason(&run(&as_dyn(&hook)).await), LOOKUP_FAILED);
}

#[tokio::test]
async fn store_without_the_fresh_read_is_named_unsupported() {
    let inner = fresh().await;
    put_near(&inner, "simns-x", 0.9).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.fresh_error = Some(TASK_LOOKUP_UNSUPPORTED.to_string()));
    assert_eq!(reason(&run(&as_dyn(&hook)).await), LOOKUP_UNSUPPORTED);
}

#[tokio::test]
async fn query_norm_at_tolerance_edges_scores_exactly() {
    let store = fresh().await;
    put_near(&store, "simns-edge", 0.750_01).await;
    for norm in [0.9991f32, 1.0009] {
        let query: Vec<f32> = Q.iter().map(|x| x * norm).collect();
        let found = find_similar_tasks(&store, NS, NEW, &query, ME).await;
        assert_eq!(names(&found), vec!["simns-edge"], "raw norm {norm}");
        assert_eq!(rows(&found)[0]["similarity"], json!(0.75));
    }
}

#[tokio::test]
async fn query_norm_outside_tolerance_fails() {
    let store = fresh().await;
    put_near(&store, "simns-ok", 0.9).await;
    for norm in [0.998f32, 1.002] {
        let query: Vec<f32> = Q.iter().map(|x| x * norm).collect();
        let found = find_similar_tasks(&store, NS, NEW, &query, ME).await;
        assert_eq!(reason(&found), UNCALIBRATED, "raw norm {norm}");
    }
}

#[tokio::test]
async fn zero_or_nonfinite_query_fails() {
    let store = fresh().await;
    for query in [
        vec![0.0f32; 4],
        vec![f32::NAN, 0.0, 0.0, 0.0],
        vec![f32::INFINITY, 0.0, 0.0, 0.0],
        Vec::new(),
    ] {
        let found = find_similar_tasks(&store, NS, NEW, &query, ME).await;
        assert_eq!(reason(&found), UNCALIBRATED, "{query:?}");
    }
}

#[tokio::test]
async fn other_embedding_model_identity_fails() {
    let inner = fresh().await;
    put_near(&inner, "simns-ok", 0.9).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.identity = Some(Some("openai:text-embedding-3-small".to_string())));
    assert_eq!(reason(&run(&as_dyn(&hook)).await), OTHER_MODEL);
    hook.set(|h| h.identity = Some(None));
    assert_eq!(
        reason(&run(&as_dyn(&hook)).await),
        OTHER_MODEL,
        "no identity recorded"
    );
}

#[tokio::test]
async fn norm_two_embedder_identical_creates_fail_not_empty() {
    let store = nomic_identity_store().await;
    seed_namespace(&store).await;
    let emb = TableEmbedder::new(&[("Same work", at(1.0))], 2.0);
    let _first = create(&store, &emb, "Same work").await;
    let second = create(&store, &emb, "Same work").await;
    let (vector, _) = store.get(NS, &second).await.unwrap().unwrap();
    let found = find_similar_tasks(&store, NS, &second, &vector, ME).await;
    assert_eq!(reason(&found), UNCALIBRATED);
}

// ---- changes between the lookup and the checks ------------------------

/// Runs once unchanged (the row is named), then again with `mutation`
/// applied right after the first lookup page (the row is not named).
async fn named_then_not_after(
    id: &str,
    inner: Arc<dyn VectorStore>,
    mutation: Mutation,
    label: &str,
) {
    let hook = HookStore::wrap(inner);
    assert_eq!(
        names(&run(&as_dyn(&hook)).await),
        vec![id.to_string()],
        "{label}: control"
    );
    hook.reset_counts();
    hook.set(|h| h.after_first_page.push(mutation));
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty(), "{label}: {found:?}");
}

#[tokio::test]
async fn renamed_completed_restricted_between_lookup_and_check_not_named() {
    const ID: &str = "simns-x";
    let changes: Vec<(&str, MemoryPayload)> = vec![
        ("renamed", task_payload("a new title", json!({}), json!({}))),
        (
            "completed",
            task_payload(&title_of(ID), json!({"status": "done"}), json!({})),
        ),
        (
            "restricted",
            task_payload(
                &title_of(ID),
                json!({}),
                json!({"visible_to": ["someone-else"]}),
            ),
        ),
        (
            "retired",
            task_payload(&title_of(ID), json!({}), json!({"valid_to": 1})),
        ),
    ];
    for (label, payload) in changes {
        let inner = fresh().await;
        put_near(&inner, ID, 0.9).await;
        named_then_not_after(ID, inner, mutation_upsert(ID, at(0.9), payload), label).await;
    }
}

#[tokio::test]
async fn row_moves_into_each_store_filter_between_lookup_and_check_not_named() {
    const ID: &str = "simns-x";
    let title = title_of(ID);
    let mut ingested = task_payload(&title, json!({}), json!({}));
    ingested.user_id = "auto-ingestor".to_string();
    let changes: Vec<(&str, MemoryPayload)> = vec![
        (
            "mesh",
            task_payload(&title, json!({}), json!({"mesh": {"conflict": true}})),
        ),
        (
            "registry",
            task_payload(&title, json!({}), json!({"domain_registry": {}})),
        ),
        ("auto-ingestor", ingested),
    ];
    for (label, payload) in changes {
        let inner = fresh().await;
        put_near(&inner, ID, 0.9).await;
        named_then_not_after(ID, inner, mutation_upsert(ID, at(0.9), payload), label).await;
    }

    // An older generation: a new publication makes the row inactive.
    let gen_id = format!("{NS}::1::t-gen");
    let inner = fresh().await;
    put(
        &inner,
        &gen_id,
        "generation row",
        at(0.9),
        json!({}),
        json!({"source_key": "source-a"}),
    )
    .await;
    let publish: Mutation = Box::new(|s: Arc<dyn VectorStore>| {
        Box::pin(async move {
            s.publish_generation(NS, "source-a", 2)
                .await
                .expect("publish");
        })
    });
    named_then_not_after(&gen_id, inner, publish, "inactive generation").await;
}

#[tokio::test]
async fn change_after_check_not_reflected() {
    const ID: &str = "simns-x";
    let inner = fresh().await;
    put_near(&inner, ID, 0.9).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| {
        h.after_fresh_read.insert(
            ID.to_string(),
            vec![mutation_upsert(
                ID,
                at(0.9),
                task_payload(&title_of(ID), json!({"status": "done"}), json!({})),
            )],
        );
    });
    let found = run(&as_dyn(&hook)).await;
    assert_eq!(names(&found), vec![ID]);
    assert_eq!(rows(&found)[0]["status"], json!("open"));
}

#[tokio::test]
async fn vector_replaced_same_id_and_title_skipped() {
    const ID: &str = "simns-x";
    let inner = fresh().await;
    put_near(&inner, ID, 0.95).await;
    let same = task_payload(&title_of(ID), json!({}), json!({}));
    named_then_not_after(
        ID,
        inner,
        mutation_upsert(ID, at(0.80), same),
        "another vector",
    )
    .await;
    // The store keeps a row's embedding when an update carries a zero
    // vector (metadata only), so a zero replacement is injected at the
    // fresh read.
    let inner = fresh().await;
    put_near(&inner, ID, 0.95).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| {
        h.fresh_vector.insert(ID.to_string(), vec![0.0; 4]);
    });
    let found = run(&as_dyn(&hook)).await;
    assert!(names(&found).is_empty(), "zero vector: {found:?}");
    // Rewriting the same vector changes nothing.
    let inner = fresh().await;
    put_near(&inner, ID, 0.95).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| {
        h.after_first_page.push(mutation_upsert(
            ID,
            at(0.95),
            task_payload(&title_of(ID), json!({}), json!({})),
        ))
    });
    assert_eq!(names(&run(&as_dyn(&hook)).await), vec![ID]);
}

#[tokio::test]
async fn fresh_score_change_never_reorders() {
    let inner = fresh().await;
    put_near(&inner, "simns-a", 0.99).await;
    put_near(&inner, "simns-b", 0.98).await;
    put_near(&inner, "simns-c", 0.97).await;
    put_near(&inner, "simns-d", 0.96).await;
    let hook = HookStore::wrap(inner);
    hook.set(|h| {
        h.after_first_page.push(mutation_upsert(
            "simns-c",
            at(0.76),
            task_payload(&title_of("simns-c"), json!({}), json!({})),
        ))
    });
    let found = run(&as_dyn(&hook)).await;
    assert_eq!(names(&found), vec!["simns-a", "simns-b", "simns-d"]);
    let shown: Vec<f64> = rows(&found)
        .iter()
        .map(|r| r["similarity"].as_f64().unwrap())
        .collect();
    assert_eq!(shown, vec![0.99, 0.98, 0.96]);
}

#[tokio::test]
async fn legacy_twin_different_vector_does_not_promote_canonical() {
    // The store canonicalizes ids on write, so the case-variant legacy
    // twin is injected into the lookup page; the canonical row is real.
    let canonical = format!("{NS}::twin");
    let inner = fresh().await;
    put(
        &inner,
        &canonical,
        "twin work",
        at(0.3),
        json!({}),
        json!({}),
    )
    .await;
    put_near(&inner, "simns-ctrl", 0.80).await;
    let hook = HookStore::wrap(inner);
    let twin = injected_row(
        "simns::twin",
        (2.0f32 - 2.0 * 0.95).sqrt(),
        task_payload("twin work", json!({}), json!({})),
    );
    hook.set(|h| h.injected = vec![twin]);
    assert_eq!(names(&run(&as_dyn(&hook)).await), vec!["simns-ctrl"]);
}

#[tokio::test]
async fn deleted_row_alias_fallback_skipped() {
    let qualified = format!("{NS}::alias-x");
    let inner = fresh().await;
    put(
        &inner,
        &qualified,
        "alias work",
        at(0.95),
        json!({}),
        json!({}),
    )
    .await;
    put(&inner, "alias-x", "alias work", far(), json!({}), json!({})).await;
    // The qualified spelling falls back to the bare row once its own row
    // is gone, as a store's legacy alias does (a fresh store records
    // none, so the alias is injected).
    let hook = HookStore::wrap(inner);
    hook.set(|h| h.alias = Some((qualified.clone(), "alias-x".to_string())));
    let store = as_dyn(&hook);
    assert_eq!(
        names(&run(&store).await),
        vec![qualified.clone()],
        "control"
    );
    hook.reset_counts();
    hook.set(|h| h.after_first_page.push(mutation_delete(&qualified)));
    let found = run(&store).await;
    assert!(names(&found).is_empty(), "{found:?}");
    // The skip came past the typed lookup: the alias answered the same
    // spelling with the bare row, and only the exact-id fresh read
    // refused it.
    match crate::task::resolve_task_row(&store, NS, &qualified).await {
        Ok(crate::task::TaskLookup::Found { spelling, .. }) => assert_eq!(spelling, qualified),
        other => panic!("the alias must answer the spelling: {other:?}"),
    }
    let (physical, _, _) = store.get_resolved(NS, &qualified).await.unwrap().unwrap();
    assert_eq!(physical, "alias-x");
    assert!(hook
        .reads()
        .iter()
        .any(|(kind, id)| *kind == "fresh" && *id == qualified));
}

#[tokio::test]
async fn two_independent_identical_titles_both_named() {
    let store = fresh().await;
    put(
        &store,
        "simns-one",
        "Fix the flaky upload test",
        at(0.9),
        json!({}),
        json!({}),
    )
    .await;
    put(
        &store,
        "simns-two",
        "Fix the flaky upload test",
        at(0.9),
        json!({}),
        json!({}),
    )
    .await;
    assert_eq!(names(&run(&store).await), vec!["simns-one", "simns-two"]);
}
