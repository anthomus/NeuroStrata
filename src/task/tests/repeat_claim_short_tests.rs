//! A claim that takes a task again in the same context (after the session's
//! own release) leaves out the task context the context already holds
//! (`auto_retrieved_context`, `subagent_prompt_injection`) while that context
//! is unchanged, and the decisions already sent with a claim of the task; a
//! new context, a subagent, `stateless`, an unreported session, a changed
//! context and a failed read get the whole reply (neurostrata-x6jw).
use super::*;
use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};

fn reported(session: &str) -> DeliveredLedger {
    let ledger = DeliveredLedger::default();
    ledger.begin_session_epoch(
        &SessionScope::new("MyProj", session, None),
        EpochStart::Startup,
    );
    ledger
}

async fn claim_on(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    id: &str,
    extra: Value,
) -> Value {
    let mut args =
        json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "s1" });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let reply = task_claim_with_delivery(args, store.clone(), ledger).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

async fn release(store: &Arc<dyn VectorStore>, id: &str) {
    let out = handle_task_update(
        json!({ "id": id, "namespace": "MyProj", "status": "open", "note": "pushing", "session_id": "s1" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!out.starts_with("ERROR"), "{out}");
}

fn is_full(reply: &Value) -> bool {
    reply.get("auto_retrieved_context").is_some()
        && reply.get("subagent_prompt_injection").is_some()
        && reply.get("context_already_delivered").is_none()
}

fn is_short(reply: &Value) -> bool {
    reply.get("auto_retrieved_context").is_none()
        && reply.get("subagent_prompt_injection").is_none()
        && reply["context_already_delivered"]
            .as_str()
            .is_some_and(|n| n.contains("include_prompt_injection: true"))
}

async fn tied_rule(store: &Arc<dyn VectorStore>, row: &str, task: &str, text: &str) {
    put_tied_memory(
        store,
        row,
        "rule",
        text,
        json!({ "extracted_from": [task] }),
    )
    .await;
}

#[tokio::test]
async fn a_claim_again_after_its_own_release_leaves_out_the_context() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    let first = claim_on(&store, &ledger, &id, json!({})).await;
    assert!(is_full(&first), "{first}");
    release(&store, &id).await;
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(again["claimed"], json!(true), "{again}");
    assert!(is_short(&again), "{again}");
    // The claim state and the task summary still come.
    assert_eq!(again["transition"]["to"], json!("in_progress"), "{again}");
    assert!(again["task"]["history"].is_array(), "{again}");
    assert!(again["claim"].is_object(), "{again}");
}

#[tokio::test]
async fn a_new_context_gets_the_whole_claim_again() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    ledger.begin_session_epoch(
        &SessionScope::new("MyProj", "s1", None),
        EpochStart::Compact,
    );
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn stateless_a_subagent_and_an_unreported_session_get_the_whole_claim() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    let stateless = claim_on(&store, &ledger, &id, json!({ "stateless": true })).await;
    assert!(is_full(&stateless), "{stateless}");
    release(&store, &id).await;
    let sub = claim_on(&store, &ledger, &id, json!({ "agent_id": "sub-1" })).await;
    assert!(is_full(&sub), "{sub}");

    // A session the daemon never heard start leaves nothing out.
    let other = create_task(&store, "MyProj", "other work", 2).await;
    let unreported = DeliveredLedger::default();
    claim_on(&store, &unreported, &other, json!({})).await;
    release(&store, &other).await;
    let again = claim_on(&store, &unreported, &other, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn another_task_still_gets_its_context() {
    let store = store_with_namespace("MyProj").await;
    let a = create_task(&store, "MyProj", "first work", 2).await;
    let b = create_task(&store, "MyProj", "second work", 2).await;
    let ledger = reported("s1");
    claim_on(&store, &ledger, &a, json!({})).await;
    release(&store, &a).await;
    let other = claim_on(&store, &ledger, &b, json!({})).await;
    assert!(is_full(&other), "{other}");
}

#[tokio::test]
async fn decisions_are_sent_once_per_context_and_a_new_one_still_comes() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    tied_rule(&store, "d1", &id, "Keep the parser pure.").await;
    let ledger = reported("s1");
    let first = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(first["task_decisions"][0]["id"], json!("d1"), "{first}");

    tied_rule(&store, "d2", &id, "Run the fixture tests first.").await;
    let repeat = claim_on(&store, &ledger, &id, json!({})).await;
    let ids: Vec<&str> = repeat["task_decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(ids, ["d2"], "{repeat}");
    assert_eq!(
        repeat["task_decisions_already_delivered"],
        json!([{ "id": "d1", "memory_type": "rule" }]),
        "{repeat}"
    );

    release(&store, &id).await;
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(again["task_decisions"], json!([]), "{again}");
    assert_eq!(
        again["task_decisions_already_delivered"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "{again}"
    );
}

#[tokio::test]
async fn a_given_back_first_claim_brings_the_context_again() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    let first = claim_on(&store, &ledger, &id, json!({ "request_id": "r1" })).await;
    assert!(is_full(&first), "{first}");
    release(&store, &id).await;
    // The reply was lost: the caller gives it back, so nothing of it counts.
    let again = claim_on(&store, &ledger, &id, json!({ "forget_request": "r1" })).await;
    assert!(is_full(&again), "{again}");
}

/// A claim again after a release, in the same context, is smaller than the
/// fresh claim by at least the subagent block it leaves out. Prints the
/// serialized UTF-8 bytes per top-level field of each reply (shown with
/// --nocapture).
#[tokio::test]
async fn a_claim_again_after_release_is_smaller_by_the_context() {
    let store = store_with_namespace("MyProj").await;
    for (i, text) in [
        "Run the parser tests before every push; a red parser blocks the release.",
        "Keep handoff notes on the claimed task, never in files.",
        "Never trim what agents receive without proof they did not use it.",
    ]
    .iter()
    .enumerate()
    {
        put_tied_memory(
            &store,
            &format!("g{i}"),
            "rule",
            text,
            json!({ "pinned": true, "source": "test" }),
        )
        .await;
    }
    let id = create_task(&store, "MyProj", "write the parser for the work", 2).await;
    tied_rule(&store, "d1", &id, "The parser keeps no global state.").await;
    for i in 0..4 {
        put_tied_memory(
            &store,
            &format!("m{i}"),
            "fact",
            &format!("The parser work note {i}: the writer reads fixtures from disk."),
            json!({}),
        )
        .await;
    }
    let ledger = reported("s1");
    let sizes = |label: &str, reply: &Value| {
        let mut fields: Vec<(String, usize)> = reply
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.to_string().len()))
            .collect();
        fields.sort_by_key(|a| std::cmp::Reverse(a.1));
        println!(
            "claim reply {label}: bytes={} {:?}",
            reply.to_string().len(),
            fields
        );
    };
    let fresh = claim_on(&store, &ledger, &id, json!({})).await;
    sizes("fresh", &fresh);
    let repeat = claim_on(&store, &ledger, &id, json!({})).await;
    sizes("repeat", &repeat);
    release(&store, &id).await;
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    sizes("release+claim", &again);
    let block = fresh["subagent_prompt_injection"]
        .as_str()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| panic!("no subagent block: {fresh}"))
        .len();
    assert!(
        again.to_string().len() + block <= fresh.to_string().len(),
        "fresh {} again {} block {block}",
        fresh.to_string().len(),
        again.to_string().len()
    );
}

/// Claims, releases and claims again, expecting the second claim short.
async fn short_again(store: &Arc<dyn VectorStore>, ledger: &DeliveredLedger, id: &str) -> Value {
    let first = claim_on(store, ledger, id, json!({})).await;
    assert!(is_full(&first), "{first}");
    release(store, id).await;
    let again = claim_on(store, ledger, id, json!({})).await;
    assert!(is_short(&again), "{again}");
    again
}

#[tokio::test]
async fn task_list_gives_the_subagent_block_while_the_task_is_held() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    short_again(&store, &ledger, &id).await;
    // The way back the short reply names works while this session holds it.
    let listed: Value = serde_json::from_str(
        &handle_task_list(
            json!({ "namespace": "MyProj", "id": id, "query": id, "status": "in_progress",
                    "include_prompt_injection": true }),
            store.clone(),
        )
        .await,
    )
    .unwrap();
    let row = listed["tasks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["id"] == json!(id)))
        .unwrap_or_else(|| panic!("no row: {listed}"));
    assert!(
        row["subagent_prompt_injection"]
            .as_str()
            .is_some_and(|b| !b.is_empty()),
        "{row}"
    );
}

#[tokio::test]
async fn a_golden_rule_added_between_claims_sends_the_context_again() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    short_again(&store, &ledger, &id).await;
    release(&store, &id).await;
    put_tied_memory(
        &store,
        "g-new",
        "rule",
        "Tag every release with its version.",
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn a_renamed_task_sends_the_context_again() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    short_again(&store, &ledger, &id).await;
    release(&store, &id).await;
    let out = handle_task_update(
        json!({ "id": id, "namespace": "MyProj", "title": "the renamed work", "session_id": "s1" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!out.starts_with("ERROR"), "{out}");
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn full_rows_after_a_short_first_claim_send_the_context_again() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    let again = claim_on(&store, &ledger, &id, json!({ "include_metadata": true })).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn a_failed_search_on_the_first_claim_is_not_counted_as_sent() {
    let inner = store_with_namespace("MyProj").await;
    let id = create_task(&inner, "MyProj", "the work", 2).await;
    let failing: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_search: true,
        ..FaultStore::new(inner.clone())
    });
    let ledger = reported("s1");
    let first = claim_on(&failing, &ledger, &id, json!({})).await;
    assert!(is_full(&first), "{first}");
    release(&inner, &id).await;
    let again = claim_on(&inner, &ledger, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn a_failed_golden_rules_read_on_the_first_claim_is_not_counted_as_sent() {
    let inner = store_with_namespace("MyProj").await;
    let id = create_task(&inner, "MyProj", "the work", 2).await;
    let failing: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_list_namespace: Some("global".to_string()),
        ..FaultStore::new(inner.clone())
    });
    let ledger = reported("s1");
    let first = claim_on(&failing, &ledger, &id, json!({})).await;
    assert!(
        first["auto_retrieved_context"]["golden_rules_read_failure"].is_string(),
        "{first}"
    );
    release(&inner, &id).await;
    let again = claim_on(&inner, &ledger, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
}

#[tokio::test]
async fn a_memory_named_like_the_old_key_does_not_hold_the_context() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let other = create_task(&store, "MyProj", "other work", 2).await;
    // A rule whose id and text match the form a memory id could take.
    put_tied_memory(
        &store,
        &format!("claim-context:{id}"),
        "rule",
        &id,
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    let ledger = reported("s1");
    claim_on(&store, &ledger, &other, json!({})).await;
    release(&store, &other).await;
    let first = claim_on(&store, &ledger, &id, json!({})).await;
    assert!(is_full(&first), "{first}");
}

#[tokio::test]
async fn a_decision_tied_to_two_tasks_comes_with_each_first_claim() {
    let store = store_with_namespace("MyProj").await;
    let a = create_task(&store, "MyProj", "first work", 2).await;
    let b = create_task(&store, "MyProj", "second work", 2).await;
    put_tied_memory(
        &store,
        "shared",
        "rule",
        "Both tasks keep the parser pure.",
        json!({ "extracted_from": [a, b] }),
    )
    .await;
    let ledger = reported("s1");
    let first = claim_on(&store, &ledger, &a, json!({})).await;
    assert_eq!(first["task_decisions"][0]["id"], json!("shared"), "{first}");
    release(&store, &a).await;
    let other = claim_on(&store, &ledger, &b, json!({})).await;
    assert_eq!(other["task_decisions"][0]["id"], json!("shared"), "{other}");
}

#[tokio::test]
async fn a_replayed_request_keeps_the_receipt() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    let ledger = reported("s1");
    let first = claim_on(&store, &ledger, &id, json!({ "request_id": "r1" })).await;
    assert!(is_full(&first), "{first}");
    release(&store, &id).await;
    // The replay is short; recording it takes back r1's first record, so the
    // short reply must record what it holds again for the next claim.
    let replay = claim_on(&store, &ledger, &id, json!({ "request_id": "r1" })).await;
    assert!(is_short(&replay), "{replay}");
    release(&store, &id).await;
    let third = claim_on(&store, &ledger, &id, json!({ "request_id": "r2" })).await;
    assert!(is_short(&third), "{third}");
}
