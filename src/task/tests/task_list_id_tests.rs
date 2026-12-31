//! task_list's exact `id` filter and the `corrupt_downgraded` flag on its rows.

use super::*;

/// Ids where one is a prefix of another, and a task whose title and
/// description cite another task's id: `query` finds all of them, `id` one.
async fn store_with_lookalike_ids() -> Arc<dyn VectorStore> {
    let store = store_with_namespace("MyProj").await;
    for (id, title, description) in [
        ("MyProj-ab", "the short one", ""),
        ("MyProj-abcd", "the long one", ""),
        (
            "MyProj-epic",
            "epic over MyProj-ab",
            "Children: MyProj-ab and MyProj-abcd.",
        ),
    ] {
        let task = json!({ "status": "in_progress", "priority": 1,
            "description": description });
        upsert_task_row(&store, "MyProj", id, title, task, json!({})).await;
    }
    store
}

/// `id` lists only the task with exactly that id, even when the id is part of
/// other tasks' ids and text, which `query` lists too.
#[tokio::test]
async fn task_list_id_lists_only_the_exact_task() {
    let store = store_with_lookalike_ids().await;

    let by_text = listed(
        &store,
        json!({ "namespace": "MyProj", "query": "MyProj-ab" }),
    )
    .await;
    assert_eq!(
        listed_ids(&by_text),
        vec!["MyProj-ab", "MyProj-abcd", "MyProj-epic"],
        "query is a text match: {by_text}"
    );

    for (id, expected) in [
        ("MyProj-ab", "MyProj-ab"),
        ("MyProj-abcd", "MyProj-abcd"),
        ("MyProj-epic", "MyProj-epic"),
    ] {
        let one = listed(&store, json!({ "namespace": "MyProj", "id": id })).await;
        assert_eq!(listed_ids(&one), vec![expected], "{id}: {one}");
        assert_eq!(one["count"], json!(1), "{id}: {one}");
    }

    // Combined with the other filters, as `query` is.
    let filtered = listed(
        &store,
        json!({ "namespace": "MyProj", "id": "MyProj-ab", "status": "open" }),
    )
    .await;
    assert_eq!(filtered["count"], json!(0), "{filtered}");
    let both = listed(
        &store,
        json!({ "namespace": "MyProj", "id": "MyProj-ab", "query": "MyProj-ab",
            "status": "in_progress" }),
    )
    .await;
    assert_eq!(listed_ids(&both), vec!["MyProj-ab"], "{both}");
}

/// An unknown id lists nothing: no case folding, no prefix match.
#[tokio::test]
async fn task_list_unknown_id_lists_none() {
    let store = store_with_lookalike_ids().await;
    for id in ["MyProj-zzzz", "MyProj-a", "myproj-ab", "MyProj-AB", "ab"] {
        let none = listed(&store, json!({ "namespace": "MyProj", "id": id })).await;
        assert_eq!(none["count"], json!(0), "{id}: {none}");
        assert_eq!(none["tasks"], json!([]), "{id}: {none}");
    }
}

/// A wrongly typed, blank or malformed id is refused, never read as "no
/// filter", which with the prompt block would build every task's block.
#[tokio::test]
async fn task_list_refuses_a_bad_id() {
    let store = store_with_lookalike_ids().await;
    for value in [json!(7), json!(["MyProj-ab"]), json!(true)] {
        assert_eq!(
            handle_task_list(
                json!({ "namespace": "MyProj", "id": value, "include_prompt_injection": true }),
                store.clone()
            )
            .await,
            "ERROR: 'id' must be a string."
        );
    }
    for value in ["", "   ", "has space", "Other::MyProj-ab"] {
        let reply = handle_task_list(
            json!({ "namespace": "MyProj", "id": value, "include_prompt_injection": true }),
            store.clone(),
        )
        .await;
        assert!(reply.starts_with("ERROR [ID]:"), "{value:?}: {reply}");
    }
    // Null is not set, like the other arguments.
    assert_eq!(
        handle_task_list(json!({ "namespace": "MyProj", "id": null }), store.clone()).await,
        handle_task_list(json!({ "namespace": "MyProj" }), store.clone()).await
    );
}

/// With the prompt block asked for, only the task `id` names gets one, at one
/// search; `query` with the same text builds a block for every match.
#[tokio::test]
async fn task_list_id_builds_the_block_for_that_task_only() {
    let store = store_with_lookalike_ids().await;
    let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counting: Arc<dyn VectorStore> = Arc::new(SearchCountingStore {
        inner: store.clone(),
        searches: searches.clone(),
        fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let run = |args: Value| {
        let counting = counting.clone();
        let searches = searches.clone();
        async move {
            searches.store(0, std::sync::atomic::Ordering::SeqCst);
            let list = listed(&counting, args).await;
            (list, searches.load(std::sync::atomic::Ordering::SeqCst))
        }
    };

    let (by_text, ran) = run(json!({ "namespace": "MyProj", "status": "in_progress",
        "query": "MyProj-ab", "include_prompt_injection": true }))
    .await;
    assert_eq!(by_text["count"], json!(3), "{by_text}");
    assert_eq!(ran, 3, "query builds a block for every matching row");

    let (one, ran) = run(json!({ "namespace": "MyProj", "status": "in_progress",
        "id": "MyProj-ab", "include_prompt_injection": true }))
    .await;
    assert_eq!(listed_ids(&one), vec!["MyProj-ab"], "{one}");
    assert!(
        one["tasks"][0]["subagent_prompt_injection"]
            .as_str()
            .is_some_and(|b| b.contains("| Goal: the short one")),
        "the named task gets its block: {one}"
    );
    assert!(one["golden_rules_prompt"].is_string(), "{one}");
    assert_eq!(ran, 1, "one block, one search");

    let (none, ran) = run(json!({ "namespace": "MyProj", "status": "in_progress",
        "id": "MyProj-zzzz", "include_prompt_injection": true }))
    .await;
    assert_eq!(none["count"], json!(0), "{none}");
    assert_eq!(ran, 0, "an unknown id builds no block");
    // The Golden Rules still come back with no row: a caller whose session
    // holds no task asks for them this way, by id or by a query that matches
    // nothing, and starts its subagent with them.
    assert!(none["golden_rules_prompt"].is_string(), "{none}");

    let (no_match, ran) = run(json!({ "namespace": "MyProj", "status": "in_progress",
        "query": "neurostrata:golden-rules-only:no-such-text", "include_prompt_injection": true }))
    .await;
    assert_eq!(no_match["count"], json!(0), "{no_match}");
    assert_eq!(ran, 0, "a query that matches nothing builds no block");
    assert!(no_match["golden_rules_prompt"].is_string(), "{no_match}");
}

/// Rows carry `corrupt_downgraded`, the flag task_get's claim view shows:
/// true when the stored claim object cannot be read, false otherwise.
#[tokio::test]
async fn task_list_rows_carry_corrupt_downgraded() {
    let store = store_with_namespace("MyProj").await;
    upsert_task_row(
        &store,
        "MyProj",
        "MyProj-bad",
        "unreadable claim",
        json!({ "status": "in_progress", "priority": 1, "claim": { "holder": 7 } }),
        json!({}),
    )
    .await;
    upsert_task_row(
        &store,
        "MyProj",
        "MyProj-good",
        "plain row",
        json!({ "status": "open", "priority": 1 }),
        json!({}),
    )
    .await;

    let list = listed(&store, json!({ "namespace": "MyProj" })).await;
    let flag = |id: &str| {
        list["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .unwrap_or_else(|| panic!("{id} listed: {list}"))["corrupt_downgraded"]
            .clone()
    };
    assert_eq!(flag("MyProj-bad"), json!(true), "{list}");
    assert_eq!(flag("MyProj-good"), json!(false), "{list}");

    for id in ["MyProj-bad", "MyProj-good"] {
        let got: Value = serde_json::from_str(
            &handle_task_get(json!({ "namespace": "MyProj", "id": id }), store.clone()).await,
        )
        .unwrap();
        assert_eq!(
            got["claim"]["corrupt_downgraded"],
            flag(id),
            "the listing agrees with task_get for {id}: {got}"
        );
    }
}

/// The id task_get reads for `id`, or its error text.
async fn task_get_resolves(store: &Arc<dyn VectorStore>, id: &str) -> Result<String, String> {
    let reply = handle_task_get(json!({ "namespace": "MyProj", "id": id }), store.clone()).await;
    match serde_json::from_str::<Value>(&reply) {
        Ok(v) if v["task"]["id"].is_string() => Ok(v["task"]["id"].as_str().unwrap().to_string()),
        _ => Err(reply),
    }
}

/// A row stored under exactly `id`, of the given memory type and task status.
async fn put_row(store: &Arc<dyn VectorStore>, id: &str, memory_type: &str, status: &str) {
    let vector = emb().embed(id).await.unwrap();
    store
        .upsert(
            "MyProj",
            id,
            vector,
            MemoryPayload {
                content: format!("row {id}"),
                user_id: "kenton".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": { "status": status, "priority": 1 } }),
            },
        )
        .await
        .unwrap();
}

/// `id` resolves a qualified id exactly as task_get does: the canonical
/// spelling first, then the raw one; a canonical row that is not a task means
/// no task, and a canonical task the other filters drop is not replaced by
/// the raw spelling. The rows live in a mock store because the real one
/// writes every qualified id in its canonical spelling, so it cannot hold the
/// raw spelling an older release stored.
#[tokio::test]
async fn task_list_id_resolves_like_task_get() {
    let raw_store =
        || -> Arc<dyn VectorStore> { Arc::new(crate::guard::testkit::MockStore::new()) };
    const CANONICAL: &str = "MyProj::t1";
    const RAW: &str = "myproj::t1";
    /// One stored layout: its rows (id, memory type, task status), the id
    /// task_get reads (None: it refuses), and the id task_list shows.
    struct Case {
        name: &'static str,
        rows: &'static [(&'static str, &'static str, &'static str)],
        get_reads: Option<&'static str>,
        list_shows: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "canonical only",
            rows: &[(CANONICAL, "task", "open")],
            get_reads: Some(CANONICAL),
            list_shows: Some(CANONICAL),
        },
        Case {
            name: "raw only",
            rows: &[(RAW, "task", "open")],
            get_reads: Some(RAW),
            list_shows: Some(RAW),
        },
        Case {
            name: "both present",
            rows: &[(CANONICAL, "task", "open"), (RAW, "task", "open")],
            get_reads: Some(CANONICAL),
            list_shows: Some(CANONICAL),
        },
        Case {
            name: "canonical row is not a task",
            rows: &[(CANONICAL, "fact", "open"), (RAW, "task", "open")],
            get_reads: None,
            list_shows: None,
        },
        Case {
            name: "canonical task dropped by another filter",
            rows: &[(CANONICAL, "task", "done"), (RAW, "task", "open")],
            get_reads: Some(CANONICAL),
            list_shows: None,
        },
    ];
    for Case {
        name,
        rows,
        get_reads,
        list_shows,
    } in cases
    {
        let store = raw_store();
        for (id, memory_type, status) in rows {
            put_row(&store, id, memory_type, status).await;
        }
        for addressed in [RAW, CANONICAL] {
            // The canonical spelling has no raw fallback: addressed that way,
            // a raw-only row is not found by either tool.
            let unreachable = addressed == CANONICAL && !rows.iter().any(|r| r.0 == CANONICAL);
            let (get_reads, list_shows) = if unreachable {
                (None, None)
            } else {
                (get_reads, list_shows)
            };
            let got = task_get_resolves(&store, addressed).await;
            match get_reads {
                Some(want) => assert_eq!(got.as_deref(), Ok(want), "{name}: task_get {addressed}"),
                None => assert!(got.is_err(), "{name}: task_get {addressed}: {got:?}"),
            }
            let list = listed(&store, json!({ "namespace": "MyProj", "id": addressed })).await;
            let want: Vec<&str> = list_shows.into_iter().collect();
            assert_eq!(
                listed_ids(&list),
                want,
                "{name}: task_list {addressed}: {list}"
            );
        }
    }

    // The dropped canonical task comes back once the filter admits it; the
    // raw row is never listed for that id.
    let store = raw_store();
    put_row(&store, CANONICAL, "task", "done").await;
    put_row(&store, RAW, "task", "open").await;
    for extra in [json!({ "include_done": true }), json!({ "status": "done" })] {
        let mut args = json!({ "namespace": "MyProj", "id": RAW });
        for (k, v) in extra.as_object().unwrap() {
            args[k.as_str()] = v.clone();
        }
        let list = listed(&store, args).await;
        assert_eq!(listed_ids(&list), vec![CANONICAL], "{extra}: {list}");
    }
}

/// `id` combines with the other filters: a done task needs include_done or
/// status done, and a retired one include_retired.
#[tokio::test]
async fn task_list_id_still_needs_the_done_and_retired_opt_ins() {
    let store = store_with_namespace("MyProj").await;
    upsert_task_row(
        &store,
        "MyProj",
        "MyProj-done",
        "finished work",
        json!({ "status": "done", "priority": 1 }),
        json!({}),
    )
    .await;
    upsert_task_row(
        &store,
        "MyProj",
        "MyProj-old",
        "replaced work",
        json!({ "status": "open", "priority": 1 }),
        json!({ "valid_to": chrono::Utc::now().timestamp() - 1 }),
    )
    .await;
    for (id, extra, expected) in [
        ("MyProj-done", json!({}), vec![]),
        (
            "MyProj-done",
            json!({ "include_done": true }),
            vec!["MyProj-done"],
        ),
        (
            "MyProj-done",
            json!({ "status": "done" }),
            vec!["MyProj-done"],
        ),
        ("MyProj-old", json!({}), vec![]),
        (
            "MyProj-old",
            json!({ "include_retired": true }),
            vec!["MyProj-old"],
        ),
    ] {
        let mut args = json!({ "namespace": "MyProj", "id": id });
        for (k, v) in extra.as_object().unwrap() {
            args[k.as_str()] = v.clone();
        }
        let list = listed(&store, args).await;
        assert_eq!(listed_ids(&list), expected, "{id} {extra}: {list}");
    }
}

/// A task an older release stored bare and the migration aliased to its
/// qualified spelling: task_get reads it through the alias, and task_list's
/// `id` filter lists that same row under the id it is stored as, on the real
/// store that follows the alias.
#[tokio::test]
async fn task_list_id_finds_a_task_through_a_legacy_alias() {
    // Owned for the whole test, so both store handles drop before the
    // directory does and the database leaves nothing behind.
    let dir = tempfile::tempdir().expect("temp dir");
    let ladybug = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("open temp database"),
    );
    let store: Arc<dyn VectorStore> = ladybug.clone();
    store.init("global").await.expect("create the schema");
    upsert_task_row(
        &store,
        "MyProj",
        "t1",
        "migrated work",
        json!({ "status": "open", "priority": 1 }),
        json!({}),
    )
    .await;
    ladybug
        .record_legacy_alias_for_tests("MyProj", "MyProj::t1", "t1")
        .await
        .expect("record the alias");

    for (addressed, get_reads) in [("MyProj::t1", "MyProj::t1"), ("t1", "t1")] {
        let got = task_get_resolves(&store, addressed).await;
        assert_eq!(got.as_deref(), Ok(get_reads), "task_get {addressed}");
        let list = listed(&store, json!({ "namespace": "MyProj", "id": addressed })).await;
        assert_eq!(
            listed_ids(&list),
            vec!["t1"],
            "task_list {addressed}: {list}"
        );
        assert_eq!(list["tasks"][0]["title"], json!("migrated work"), "{list}");
    }
    // `query` matches the stored id and text, so with an aliased task it
    // keeps the row for the stored spelling and drops it for the alias.
    for (query, kept) in [("t1", vec!["t1"]), ("MyProj::t1", vec![])] {
        let list = listed(
            &store,
            json!({ "namespace": "MyProj", "id": "MyProj::t1", "query": query }),
        )
        .await;
        assert_eq!(listed_ids(&list), kept, "query {query}: {list}");
    }
    let none = listed(&store, json!({ "namespace": "MyProj", "id": "MyProj::t2" })).await;
    assert_eq!(none["count"], json!(0), "{none}");
    drop(store);
    drop(ladybug);
}

/// Two generation-scoped spellings of one bare id, with no generation
/// pointer: the bulk listing keeps only the higher generation, yet `id`
/// lists the exact row task_get reads for either spelling.
#[tokio::test]
async fn task_list_id_lists_a_generation_scoped_task_the_bulk_listing_drops() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ladybug = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("open temp database"),
    );
    let store: Arc<dyn VectorStore> = ladybug.clone();
    store.init("global").await.expect("create the schema");
    for (id, title) in [
        ("MyProj::1::t1", "first generation"),
        ("MyProj::2::t1", "second generation"),
    ] {
        upsert_task_row(
            &store,
            "MyProj",
            id,
            title,
            json!({ "status": "open", "priority": 1 }),
            json!({}),
        )
        .await;
    }
    let bulk = listed(&store, json!({ "namespace": "MyProj" })).await;
    assert_eq!(listed_ids(&bulk), vec!["MyProj::2::t1"], "{bulk}");

    for (addressed, title) in [
        ("MyProj::1::t1", "first generation"),
        ("MyProj::2::t1", "second generation"),
    ] {
        let got = task_get_resolves(&store, addressed).await;
        assert_eq!(got.as_deref(), Ok(addressed), "task_get {addressed}");
        let list = listed(&store, json!({ "namespace": "MyProj", "id": addressed })).await;
        assert_eq!(
            listed_ids(&list),
            vec![addressed],
            "task_list {addressed}: {list}"
        );
        assert_eq!(list["tasks"][0]["title"], json!(title), "{list}");
    }
    drop(store);
    drop(ladybug);
}

/// A failed row read is an error, never an empty listing that reads like an
/// unknown id.
#[tokio::test]
async fn task_list_id_reports_a_store_error() {
    let inner = store_with_lookalike_ids().await;
    let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_get_id: Some("MyProj-ab".to_string()),
        ..FaultStore::new(inner)
    });
    let reply = handle_task_list(json!({ "namespace": "MyProj", "id": "MyProj-ab" }), store).await;
    assert!(reply.starts_with("ERROR:"), "{reply}");
    assert!(!reply.contains("\"count\":0"), "{reply}");
}

/// With `id`, the reply is that task's brief: when the row's second read
/// (its vector, for the brief's search) fails after the first worked, the
/// reply is an error, not a brief built from no vector.
#[tokio::test]
async fn task_list_id_reports_a_failed_brief_read() {
    let inner = store_with_lookalike_ids().await;
    let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_get_id_from_call: Some(("MyProj-ab".to_string(), 2)),
        ..FaultStore::new(inner)
    });
    let reply = handle_task_list(
        json!({ "namespace": "MyProj", "id": "MyProj-ab", "include_prompt_injection": true }),
        store,
    )
    .await;
    assert!(reply.starts_with("ERROR"), "{reply}");
    assert!(reply.contains("injected get failure on read 2"), "{reply}");
    assert!(!reply.contains("\"tasks\""), "{reply}");
}

/// `MyProj::1::p` (done) committed `MyProj-child`, and `MyProj::2::p` makes
/// the bulk listing drop it; `MyProj-staged` is a staged child `MyProj::2::p`
/// never committed.
async fn seed_a_dropped_committing_parent(store: &Arc<dyn VectorStore>) {
    store.init("global").await.expect("create the schema");
    let staged = |parent: &str| {
        json!({ "status": "open", "priority": 1, "follow_up_staged": true,
            "spawned_from": parent })
    };
    for (id, task) in [
        (
            "MyProj::1::p",
            json!({ "status": "done", "priority": 1,
                "committed_follow_ups": ["MyProj-child"] }),
        ),
        ("MyProj::2::p", json!({ "status": "open", "priority": 1 })),
        ("MyProj-child", staged("MyProj::1::p")),
        ("MyProj-staged", staged("MyProj::2::p")),
    ] {
        upsert_task_row(store, "MyProj", id, id, task, json!({})).await;
    }
}

/// A staged follow-up whose parent committed it is listed by `id` even when
/// the bulk listing drops that parent (it keeps one generation per bare id):
/// the parent's commit list is read directly, as task_claim does.
#[tokio::test]
async fn task_list_id_lists_a_committed_follow_up_whose_parent_the_bulk_listing_drops() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ladybug = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("open temp database"),
    );
    let store: Arc<dyn VectorStore> = ladybug.clone();
    seed_a_dropped_committing_parent(&store).await;
    let bulk = listed(
        &store,
        json!({ "namespace": "MyProj", "include_done": true }),
    )
    .await;
    assert!(
        !listed_ids(&bulk).contains(&"MyProj::1::p"),
        "the bulk listing drops the committing parent: {bulk}"
    );

    for args in [
        json!({ "namespace": "MyProj", "id": "MyProj-child" }),
        json!({ "namespace": "MyProj", "id": "MyProj-child", "ready": true }),
    ] {
        let list = listed(&store, args.clone()).await;
        assert_eq!(listed_ids(&list), vec!["MyProj-child"], "{args}: {list}");
        assert_eq!(list["tasks"][0]["ready"], json!(true), "{args}: {list}");
    }
    // A staged child its parent never committed stays hidden.
    let hidden = listed(
        &store,
        json!({ "namespace": "MyProj", "id": "MyProj-staged" }),
    )
    .await;
    assert_eq!(hidden["count"], json!(0), "{hidden}");
    drop(store);
    drop(ladybug);
}

/// With `id`, a failed read of a staged follow-up's parent is an error, not
/// an empty listing that reads like an unknown id.
#[tokio::test]
async fn task_list_id_reports_a_failed_parent_read() {
    let dir = tempfile::tempdir().expect("temp dir");
    let ladybug = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
            .expect("open temp database"),
    );
    let inner: Arc<dyn VectorStore> = ladybug.clone();
    seed_a_dropped_committing_parent(&inner).await;
    let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_get_id: Some("MyProj::1::p".to_string()),
        ..FaultStore::new(inner.clone())
    });
    let reply = handle_task_list(
        json!({ "namespace": "MyProj", "id": "MyProj-child" }),
        store.clone(),
    )
    .await;
    assert!(reply.starts_with("ERROR:"), "{reply}");
    assert!(reply.contains("injected get failure"), "{reply}");
    assert!(!reply.contains("\"count\":0"), "{reply}");
    drop(store);
    drop(inner);
    drop(ladybug);
}

/// A staged row whose `spawned_from` is missing, empty or not a string names
/// no parent that could have committed it, so `id` hides it, as the bulk
/// listing does.
#[tokio::test]
async fn task_list_id_hides_a_staged_row_with_no_parent() {
    let store = store_with_namespace("MyProj").await;
    for (id, parent) in [
        ("MyProj-none", None),
        ("MyProj-empty", Some(json!(""))),
        ("MyProj-number", Some(json!(7))),
    ] {
        let mut task = json!({ "status": "open", "priority": 1, "follow_up_staged": true });
        if let Some(parent) = parent {
            task["spawned_from"] = parent;
        }
        upsert_task_row(&store, "MyProj", id, id, task, json!({})).await;
    }
    for id in ["MyProj-none", "MyProj-empty", "MyProj-number"] {
        let bulk = listed(&store, json!({ "namespace": "MyProj" })).await;
        assert!(!listed_ids(&bulk).contains(&id), "bulk {id}: {bulk}");
        for args in [
            json!({ "namespace": "MyProj", "id": id }),
            json!({ "namespace": "MyProj", "id": id, "ready": true }),
        ] {
            let list = listed(&store, args.clone()).await;
            assert_eq!(list["count"], json!(0), "{args}: {list}");
        }
    }
}
