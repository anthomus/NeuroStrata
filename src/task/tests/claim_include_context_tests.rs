//! task_claim takes include_context: false, as task_create does: the reply
//! leaves out auto_retrieved_context and subagent_prompt_injection and
//! builds neither; a release tells the agent it can use it
//! (neurostrata-7o0r).
use super::*;
use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};

async fn claim(store: &Arc<dyn VectorStore>, id: &str, extra: Value) -> Value {
    let mut args =
        json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "s1" });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let reply = task_claim_with_delivery(args, store.clone(), &DeliveredLedger::default()).await;
    serde_json::from_str(&reply).unwrap_or_else(|_| panic!("not JSON: {reply}"))
}

async fn update(store: &Arc<dyn VectorStore>, id: &str, extra: Value) -> Value {
    let mut args = json!({ "id": id, "namespace": "MyProj", "session_id": "s1" });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let out = handle_task_update(args, emb(), store.clone()).await;
    serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out}"))
}

/// A task with a pinned rule and a tied decision, so both sides of the
/// reply have something to carry.
async fn task_with_context(store: &Arc<dyn VectorStore>) -> String {
    put_tied_memory(
        store,
        "g1",
        "rule",
        "Run the parser tests before every push.",
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    let id = create_task(store, "MyProj", "write the parser", 2).await;
    put_tied_memory(
        store,
        "d1",
        "rule",
        "The parser keeps no global state.",
        json!({ "extracted_from": [id.clone()], "source": "test" }),
    )
    .await;
    id
}

#[tokio::test]
async fn a_claim_without_context_leaves_out_both_fields_and_keeps_the_rest() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    let reply = claim(&store, &id, json!({ "include_context": false })).await;
    assert_eq!(reply["claimed"], json!(true), "{reply}");
    assert!(reply.get("auto_retrieved_context").is_none(), "{reply}");
    assert!(reply.get("subagent_prompt_injection").is_none(), "{reply}");
    assert!(
        reply["task"].is_object() && reply["claim"].is_object(),
        "{reply}"
    );
    let decisions = reply["task_decisions"].as_array().expect("decisions");
    assert!(decisions.iter().any(|d| d["id"] == json!("d1")), "{reply}");
    assert!(reply.get("related_rulings").is_some(), "{reply}");
}

#[tokio::test]
async fn a_claim_without_context_runs_no_search() {
    let inner = store_with_namespace("MyProj").await;
    let id = task_with_context(&inner).await;
    let store: Arc<dyn VectorStore> = Arc::new(FaultStore {
        fail_search: true,
        ..FaultStore::new(inner.clone())
    });
    let reply = claim(&store, &id, json!({ "include_context": false })).await;
    assert_eq!(reply["claimed"], json!(true), "{reply}");
    let refused = VectorStore::as_any(&*store)
        .downcast_ref::<FaultStore>()
        .unwrap()
        .search_failures
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        refused, 0,
        "a claim without context must not search: {reply}"
    );
}

#[tokio::test]
async fn a_claim_by_default_or_with_null_still_carries_the_context() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    let reply = claim(&store, &id, json!({ "include_context": null })).await;
    assert!(reply["auto_retrieved_context"].is_object(), "{reply}");
    let block = reply["subagent_prompt_injection"]
        .as_str()
        .unwrap_or_default();
    assert!(
        block.contains("write the parser") && block.contains("Run the parser tests"),
        "{reply}"
    );
}

#[tokio::test]
async fn a_non_boolean_include_context_is_refused() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "write the parser", 2).await;
    let args = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "s1", "include_context": "no" });
    let reply = task_claim_with_delivery(args, store.clone(), &DeliveredLedger::default()).await;
    assert!(
        reply.starts_with("ERROR: neurostrata_task_claim.include_context must be a boolean"),
        "{reply}"
    );
    // The value is not echoed back.
    assert!(!reply.contains("\"no\""), "{reply}");
}

#[tokio::test]
async fn a_release_carries_the_reclaim_hint_and_other_updates_do_not() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    claim(&store, &id, json!({})).await;
    let noted = update(&store, &id, json!({ "note": "halfway" })).await;
    assert!(noted.get("reclaim_hint").is_none(), "{noted}");
    let released = update(&store, &id, json!({ "status": "open", "note": "pushing" })).await;
    assert_eq!(released["reclaim_hint"], json!(RECLAIM_HINT), "{released}");
    assert!(RECLAIM_HINT.contains("include_context: false"));
    let back = claim(&store, &id, json!({ "include_context": false })).await;
    assert_eq!(back["claimed"], json!(true), "{back}");
    // Blocked is not claimable directly: its hint says to reopen first.
    let blocked = update(&store, &id, json!({ "status": "blocked", "note": "waits" })).await;
    assert_eq!(
        blocked["reclaim_hint"],
        json!(RECLAIM_HINT_BLOCKED),
        "{blocked}"
    );
    assert!(RECLAIM_HINT_BLOCKED.contains("with a note"));
    // Follow the hint: reopen with a note, then claim without context.
    let reopened = update(
        &store,
        &id,
        json!({ "status": "open", "note": "unblocked" }),
    )
    .await;
    assert_eq!(reopened["status"], json!("open"), "{reopened}");
    let again = claim(&store, &id, json!({ "include_context": false })).await;
    assert_eq!(again["claimed"], json!(true), "{again}");
    assert!(again.get("subagent_prompt_injection").is_none(), "{again}");
}

#[tokio::test]
async fn task_list_gives_the_block_back_for_a_task_claimed_without_context() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    claim(&store, &id, json!({ "include_context": false })).await;
    let listed: Value = serde_json::from_str(
        &handle_task_list(
            json!({ "namespace": "MyProj", "status": "in_progress", "id": id, "include_prompt_injection": true }),
            store.clone(),
        )
        .await,
    )
    .unwrap();
    let block = listed["tasks"][0]["subagent_prompt_injection"]
        .as_str()
        .unwrap_or_else(|| panic!("no block: {listed}"));
    assert!(block.contains("write the parser"), "{block}");
}

/// A claim without context is smaller than one with it by at least the
/// subagent block. Prints serialized UTF-8 bytes per reply (--nocapture).
#[tokio::test]
async fn a_claim_without_context_is_smaller_by_the_block() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    let raw = |extra: Value| {
        let store = store.clone();
        let id = id.clone();
        async move {
            let mut args = json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "s1" });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            task_claim_with_delivery(args, store, &DeliveredLedger::default()).await
        }
    };
    let full_text = raw(json!({})).await;
    update(&store, &id, json!({ "status": "open", "note": "pushing" })).await;
    let lean_text = raw(json!({ "include_context": false })).await;
    let full: Value = serde_json::from_str(&full_text).unwrap();
    let lean: Value = serde_json::from_str(&lean_text).unwrap_or_else(|_| panic!("{lean_text}"));
    assert_eq!(full["claimed"], json!(true), "{full_text}");
    assert_eq!(lean["claimed"], json!(true), "{lean_text}");
    // Both take the task (not a holder's repeat, which is short anyway).
    assert_eq!(
        full["transition"]["to"],
        json!("in_progress"),
        "{full_text}"
    );
    assert_eq!(
        lean["transition"]["to"],
        json!("in_progress"),
        "{lean_text}"
    );
    assert!(
        lean.get("subagent_prompt_injection").is_none(),
        "{lean_text}"
    );
    let block = full["subagent_prompt_injection"]
        .as_str()
        .filter(|b| !b.is_empty())
        .expect("a block in the full claim")
        .len();
    // The handler's own reply strings, as the caller receives them.
    let (full_len, lean_len) = (full_text.len(), lean_text.len());
    println!("claim reply bytes: with context {full_len}, without {lean_len}, block {block}");
    assert!(
        lean_len + block <= full_len,
        "{full_len} {lean_len} {block}"
    );
}

#[tokio::test]
async fn a_claim_without_context_keeps_the_stored_block() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    claim(&store, &id, json!({})).await;
    let stored = |row: Option<(Vec<f32>, MemoryPayload)>| {
        row.expect("task row").1.metadata["task"]["subagent_prompt_injection"].clone()
    };
    let before = stored(store.get("MyProj", &id).await.unwrap());
    assert!(before.as_str().is_some_and(|b| !b.is_empty()), "{before}");
    update(&store, &id, json!({ "status": "open", "note": "pushing" })).await;
    // A new Golden Rule would show in a rebuilt block: the block must be the
    // old one, not rebuilt.
    put_tied_memory(
        &store,
        "g2",
        "rule",
        "Tag every release commit.",
        json!({ "pinned": true, "source": "test" }),
    )
    .await;
    claim(&store, &id, json!({ "include_context": false })).await;
    let after = stored(store.get("MyProj", &id).await.unwrap());
    assert_eq!(after, before);
    assert!(
        !after
            .as_str()
            .unwrap_or_default()
            .contains("Tag every release"),
        "{after}"
    );
}

/// A reported session: a claim without context records no rule as sent, so a
/// later claim with context still brings the Golden Rules whole.
#[tokio::test]
async fn a_claim_without_context_records_nothing_as_sent_for_a_reported_session() {
    let store = store_with_namespace("MyProj").await;
    let id = task_with_context(&store).await;
    let ledger = DeliveredLedger::default();
    ledger.begin_session_epoch(
        &SessionScope::new("MyProj", "s1", None),
        EpochStart::Startup,
    );
    let on = |extra: Value| {
        let mut args =
            json!({ "namespace": "MyProj", "id": id, "assignee": "agent-a", "session_id": "s1" });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        task_claim_with_delivery(args, store.clone(), &ledger)
    };
    let lean: Value = serde_json::from_str(&on(json!({ "include_context": false })).await).unwrap();
    assert!(lean.get("auto_retrieved_context").is_none(), "{lean}");
    update(&store, &id, json!({ "status": "open", "note": "pushing" })).await;
    let full: Value = serde_json::from_str(&on(json!({})).await).unwrap();
    let block = full["subagent_prompt_injection"]
        .as_str()
        .unwrap_or_default();
    // The rule arrives whole, in both fields.
    let whole = "Run the parser tests before every push.";
    assert!(block.contains(whole), "{full}");
    let rules = full["auto_retrieved_context"]["golden_rules"].to_string();
    assert!(rules.contains(whole) && rules.contains("\"g1\""), "{full}");
}
