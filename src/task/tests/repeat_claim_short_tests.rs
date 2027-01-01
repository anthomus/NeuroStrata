//! A claim that takes a task again in the same context (after the session's
//! own release) leaves out the task context the context already holds
//! (`auto_retrieved_context`, `subagent_prompt_injection`) while that context
//! is unchanged, and the decisions already sent with a claim of the task; a
//! new context, a subagent, `stateless`, an unreported session, a changed
//! context, a failed read and a claim in the lost-reply protocol get the
//! whole reply (neurostrata-x6jw).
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
            .is_some_and(|n| n.contains("stateless: true"))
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

/// Claims `id` plainly, releases it, then claims it again with `extra`.
async fn again_after_release(
    store: &Arc<dyn VectorStore>,
    ledger: &DeliveredLedger,
    id: &str,
    extra: Value,
) -> Value {
    let first = claim_on(store, ledger, id, json!({})).await;
    assert!(is_full(&first), "{first}");
    release(store, id).await;
    claim_on(store, ledger, id, extra).await
}

async fn work() -> (Arc<dyn VectorStore>, String, DeliveredLedger) {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    (store, id, reported("s1"))
}

#[tokio::test]
async fn a_claim_again_after_its_own_release_leaves_out_the_context() {
    let (store, id, ledger) = work().await;
    let again = again_after_release(&store, &ledger, &id, json!({})).await;
    assert!(is_short(&again), "{again}");
    // The claim state and the task summary still come.
    assert_eq!(again["transition"]["to"], json!("in_progress"), "{again}");
    assert!(
        again["task"]["history"].is_array() && again["claim"].is_object(),
        "{again}"
    );
}

#[tokio::test]
async fn the_whole_claim_comes_where_the_context_may_lack_it() {
    // A new context.
    let (store, id, ledger) = work().await;
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    ledger.begin_session_epoch(
        &SessionScope::new("MyProj", "s1", None),
        EpochStart::Compact,
    );
    assert!(is_full(&claim_on(&store, &ledger, &id, json!({})).await));
    // stateless, a subagent, full rows, and the lost-reply protocol.
    for extra in [
        json!({ "stateless": true }),
        json!({ "agent_id": "sub-1" }),
        json!({ "include_metadata": true }),
        json!({ "request_id": "r2" }),
    ] {
        let (store, id, ledger) = work().await;
        let again = again_after_release(&store, &ledger, &id, extra.clone()).await;
        assert!(is_full(&again), "{extra}: {again}");
    }
    // A given-back first reply.
    let (store, id, ledger) = work().await;
    claim_on(&store, &ledger, &id, json!({ "request_id": "r1" })).await;
    release(&store, &id).await;
    let again = claim_on(&store, &ledger, &id, json!({ "forget_request": "r1" })).await;
    assert!(is_full(&again), "{again}");
    // A session the daemon never heard start.
    let (store, id, _) = work().await;
    let unreported = DeliveredLedger::default();
    let again = again_after_release(&store, &unreported, &id, json!({})).await;
    assert!(is_full(&again), "{again}");
    // Another task.
    let (store, a, ledger) = work().await;
    let b = create_task(&store, "MyProj", "second work", 2).await;
    claim_on(&store, &ledger, &a, json!({})).await;
    release(&store, &a).await;
    assert!(is_full(&claim_on(&store, &ledger, &b, json!({})).await));
}

#[tokio::test]
async fn a_changed_context_comes_again() {
    // A Golden Rule added between the claims.
    let (store, id, ledger) = work().await;
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    put_tied_memory(
        &store,
        "g-new",
        "rule",
        "Tag every release with its version.",
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    assert!(is_full(&claim_on(&store, &ledger, &id, json!({})).await));
    // The task renamed between the claims.
    let (store, id, ledger) = work().await;
    claim_on(&store, &ledger, &id, json!({})).await;
    release(&store, &id).await;
    let out = handle_task_update(
        json!({ "id": id, "namespace": "MyProj", "title": "the renamed work", "session_id": "s1" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!out.starts_with("ERROR"), "{out}");
    assert!(is_full(&claim_on(&store, &ledger, &id, json!({})).await));
}

#[tokio::test]
async fn a_first_claim_from_a_failed_read_is_not_counted_as_sent() {
    for fault in ["search", "rules"] {
        let (inner, id, ledger) = work().await;
        let failing: Arc<dyn VectorStore> = Arc::new(match fault {
            "search" => FaultStore {
                fail_search: true,
                ..FaultStore::new(inner.clone())
            },
            _ => FaultStore {
                fail_list_namespace: Some("global".to_string()),
                ..FaultStore::new(inner.clone())
            },
        });
        claim_on(&failing, &ledger, &id, json!({})).await;
        release(&inner, &id).await;
        let again = claim_on(&inner, &ledger, &id, json!({})).await;
        assert!(is_full(&again), "{fault}: {again}");
    }
}

#[tokio::test]
async fn a_lost_first_reply_comes_back_with_one_stateless_claim() {
    let (store, id, ledger) = work().await;
    // A plain claim whose reply never arrives: it counts as sent.
    let _lost = claim_on(&store, &ledger, &id, json!({})).await;
    // The agent claims again: the holder's repeat, which names the way back.
    let again = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(
        again["note"],
        json!("already claimed by this session"),
        "{again}"
    );
    assert!(is_short(&again), "{again}");
    let back = claim_on(&store, &ledger, &id, json!({ "stateless": true })).await;
    assert!(is_full(&back), "{back}");
    // The same call works after a short claim again.
    release(&store, &id).await;
    assert!(is_short(&claim_on(&store, &ledger, &id, json!({})).await));
    let back = claim_on(&store, &ledger, &id, json!({ "stateless": true })).await;
    assert!(is_full(&back), "{back}");
}

#[tokio::test]
async fn a_memory_named_like_a_plain_key_does_not_hold_the_context() {
    let (store, id, ledger) = work().await;
    let other = create_task(&store, "MyProj", "other work", 2).await;
    put_tied_memory(
        &store,
        &format!("claim-context:{id}"),
        "rule",
        &id,
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    claim_on(&store, &ledger, &other, json!({})).await;
    release(&store, &other).await;
    assert!(is_full(&claim_on(&store, &ledger, &id, json!({})).await));
}

#[tokio::test]
async fn decisions_are_sent_once_per_context_and_per_task() {
    let (store, id, ledger) = work().await;
    tied_rule(&store, "d1", &id, "Keep the parser pure.").await;
    let first = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(first["task_decisions"][0]["id"], json!("d1"), "{first}");
    // A new one still comes; the one sent is named.
    tied_rule(&store, "d2", &id, "Run the fixture tests first.").await;
    let repeat = claim_on(&store, &ledger, &id, json!({})).await;
    assert_eq!(repeat["task_decisions"][0]["id"], json!("d2"), "{repeat}");
    assert_eq!(
        repeat["task_decisions_already_delivered"],
        json!([{ "id": "d1", "memory_type": "rule" }]),
        "{repeat}"
    );
    // A decision tied to two tasks comes with the other task's first claim.
    let (store, a, ledger) = work().await;
    let b = create_task(&store, "MyProj", "second work", 2).await;
    put_tied_memory(
        &store,
        "shared",
        "rule",
        "Both tasks keep the parser pure.",
        json!({ "extracted_from": [a, b] }),
    )
    .await;
    claim_on(&store, &ledger, &a, json!({})).await;
    release(&store, &a).await;
    let other = claim_on(&store, &ledger, &b, json!({})).await;
    assert_eq!(other["task_decisions"][0]["id"], json!("shared"), "{other}");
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
