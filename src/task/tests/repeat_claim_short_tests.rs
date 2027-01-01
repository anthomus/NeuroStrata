//! A claim by the same session in the same context, whether a repeat or after
//! its own release, leaves out the task context the context already holds
//! (`auto_retrieved_context`, `subagent_prompt_injection`) and the decisions
//! already sent; a new context, a subagent, `stateless` and an unreported
//! session get the whole reply (neurostrata-x6jw).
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
/// characters per top-level field of each reply (shown with --nocapture).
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
            "claim reply {label}: total={} {:?}",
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
    let block = fresh["subagent_prompt_injection"].to_string().len();
    assert!(block > 0, "{fresh}");
    assert!(
        again.to_string().len() + block <= fresh.to_string().len(),
        "fresh {} again {} block {block}",
        fresh.to_string().len(),
        again.to_string().len()
    );
}
