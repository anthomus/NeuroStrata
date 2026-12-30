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
