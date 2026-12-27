//! Tests of replaced tasks: no credit, prompt, activation or action step lands on a replaced row.

use super::*;
use crate::rdf::action::{
    apply_action, revert_action, ActionInvocation, ActionSecurityContext, RevertInvocation,
};
use std::collections::BTreeMap;

/// Graph-query bookkeeping credits the live task, never a replaced row
/// that still reads in progress, and never moves a credit to a
/// replacement.
#[tokio::test]
async fn graph_query_bookkeeping_skips_a_replaced_task() {
    let store = store_with_namespace("MyProj").await;
    let first = create_task(&store, "MyProj", "first", 2).await;
    let second = create_task(&store, "MyProj", "second", 2).await;
    for id in [&first, &second] {
        let (vector, mut row) = store.get("MyProj", id).await.unwrap().unwrap();
        row.metadata["task"]["status"] = json!("in_progress");
        store.upsert("MyProj", id, vector, row).await.unwrap();
    }
    let (old, live) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    let listed = |store: Arc<dyn VectorStore>, id: String| async move {
        store
            .list("MyProj", None, Some("task"))
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap()
    };
    let picked_old = listed(store.clone(), old.clone()).await;
    // The lower id, which the bookkeeping would pick, is replaced.
    let (vector, mut row) = store.get("MyProj", &old).await.unwrap().unwrap();
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp());
    row.metadata["superseded_by"] = json!(live);
    store.upsert("MyProj", &old, vector, row).await.unwrap();
    let (_, before) = store.get("MyProj", &old).await.unwrap().unwrap();

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".NeuroStrata")).unwrap();
    record_graph_query_with_root(
        &store,
        "MyProj",
        "neurostrata_locate",
        "q",
        tmp.path().to_str(),
    )
    .await;

    let (_, after) = store.get("MyProj", &old).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    let (_, credited) = store.get("MyProj", &live).await.unwrap().unwrap();
    assert_eq!(credited.metadata["task"]["graph_queries_count"], json!(1));

    // Picked before the supersede, credited after it: nothing is
    // credited, and the credit never moves to the replacement.
    credit_graph_query(&store, "MyProj", &picked_old, "neurostrata_locate:q").await;
    let (_, after) = store.get("MyProj", &old).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    let (_, credited) = store.get("MyProj", &live).await.unwrap().unwrap();
    assert_eq!(credited.metadata["task"]["graph_queries_count"], json!(1));

    // Picked while one session held it, credited after another session
    // took it over: the query is not credited to the new holder's work.
    let taken = create_task(&store, "MyProj", "taken over", 2).await;
    let claim_as = |session: &'static str| {
        let store = store.clone();
        let taken = taken.clone();
        async move {
            let reply = handle_task_claim(
                json!({ "namespace": "MyProj", "id": taken, "session_id": session }),
                store,
            )
            .await;
            let parsed: Value = serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{reply}"));
            assert_eq!(parsed["claimed"], json!(true), "{reply}");
        }
    };
    claim_as("ses-a").await;
    let picked = listed(store.clone(), taken.clone()).await;
    let reply = handle_task_update(
        json!({ "namespace": "MyProj", "id": taken, "status": "open", "note": "handing over", "session_id": "ses-a" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    claim_as("ses-b").await;
    let (_, before) = store.get("MyProj", &taken).await.unwrap().unwrap();
    credit_graph_query(&store, "MyProj", &picked, "neurostrata_locate:q").await;
    let (_, after) = store.get("MyProj", &taken).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    // The same holder is still credited.
    let picked = listed(store.clone(), taken.clone()).await;
    credit_graph_query(&store, "MyProj", &picked, "neurostrata_locate:q").await;
    let (_, after) = store.get("MyProj", &taken).await.unwrap().unwrap();
    assert_eq!(after.metadata["task"]["graph_queries_count"], json!(1));

    // A holder change that only the legacy fields record is seen too.
    let legacy = create_task(&store, "MyProj", "legacy held", 2).await;
    let (vector, mut row) = store.get("MyProj", &legacy).await.unwrap().unwrap();
    row.metadata["task"]["status"] = json!("in_progress");
    row.metadata["task"]["assignee"] = json!("agent-a");
    store.upsert("MyProj", &legacy, vector, row).await.unwrap();
    let picked = listed(store.clone(), legacy.clone()).await;
    let (vector, mut row) = store.get("MyProj", &legacy).await.unwrap().unwrap();
    row.metadata["task"]["assignee"] = json!("agent-b");
    store.upsert("MyProj", &legacy, vector, row).await.unwrap();
    let (_, before) = store.get("MyProj", &legacy).await.unwrap().unwrap();
    credit_graph_query(&store, "MyProj", &picked, "neurostrata_locate:q").await;
    let (_, after) = store.get("MyProj", &legacy).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

/// A replaced follow-up is closed: activation leaves it as history, and
/// the create path stores no prompt block on it.
#[tokio::test]
async fn a_replaced_task_is_neither_activated_nor_given_a_prompt() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    // A done parent makes its parked child ready for recovery.
    let (pvec, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["status"] = json!("done");
    store.upsert("MyProj", &parent, pvec, prow).await.unwrap();
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "replaced child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["valid_to"] = json!(chrono::Utc::now().timestamp());
    row.metadata["superseded_by"] = json!("MyProj-replacement");
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    let (_, before) = store.get("MyProj", &child).await.unwrap().unwrap();

    assert!(!activate_staged_follow_up(&store, "MyProj", &child)
        .await
        .expect("activation skips a replaced row"));
    for _ in 0..2 {
        let pass = activate_legacy_staged_follow_ups(&store).await;
        assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    }
    store_created_task_prompt(&store, "MyProj", &child, "a prompt block").await;

    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
}

/// A replaced task is closed: a forward step finds no live target, and an
/// undo of an earlier step on it conflicts with the task's newer head.
#[tokio::test]
async fn action_steps_on_a_replaced_task_are_refused() {
    let tmp = std::env::temp_dir().join(format!("ns-action-replaced-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let store = crate::store::ladybug::LadybugStore::for_testing(&tmp, 4).expect("store");
    let ns = "ns-action-replaced";
    store.init(ns).await.unwrap();
    store.upsert(ns, "task-1", vec![0.1;4], MemoryPayload {
        content: "Task 1".to_string(), user_id: "alice".to_string(), memory_type: "task".to_string(),
        agent_name: None, location: String::new(), location_lines: String::new(),
        metadata: json!({"task":{"title":"Task 1","status":"open","priority":1,"created_at":1700000000,"updated_at":1700000000,"history":[]}}),
    }).await.unwrap();
    store.upsert(ns, "act-open", vec![0.1;4], MemoryPayload {
        content: "Action: open-task".to_string(), user_id: "alice".to_string(), memory_type: "action_type".to_string(),
        agent_name: None, location: String::new(), location_lines: String::new(),
        metadata: json!({"action_type":{"slug":"open-task","title":"Open","description":"d","required_role":"editor","parameters":{"task_id":{"param_type":"memory_id","required":true,"target_memory_type":"task"}},"submission_criteria":[],"effects":[{"op":"transition_task","target_param":"task_id","new_status":"in_progress","note_template":"go"}]}}),
    }).await.unwrap();
    let security = ActionSecurityContext {
        session_id: None,
        authenticated_principal: "alice".to_string(),
        requested_principal: None,
    };
    let invocation = ActionInvocation {
        namespace: ns.to_string(),
        slug: "open-task".to_string(),
        security: security.clone(),
        params: BTreeMap::from([("task_id".to_string(), json!("task-1"))]),
    };
    let out = apply_action(&store, &invocation, &DummyActionEmbedder)
        .await
        .unwrap();
    let receipt_id = out.receipt_id().unwrap().to_string();

    // Replace task-1 as a supersede does: the replacement carries the
    // row, and the old row names it.
    let (vector, mut old) = store.get(ns, "task-1").await.unwrap().unwrap();
    store
        .upsert(ns, "task-2", vector.clone(), old.clone())
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    old.metadata["valid_to"] = json!(now);
    old.metadata["superseded_by"] = json!("task-2");
    store.upsert(ns, "task-1", vector, old).await.unwrap();
    let (_, before) = store.get(ns, "task-1").await.unwrap().unwrap();

    let err = revert_action(
        &store,
        &RevertInvocation {
            namespace: ns.to_string(),
            receipt_id,
            security,
            force: false,
        },
        &DummyActionEmbedder,
    )
    .await
    .expect_err("an undo on a replaced task is refused");
    assert!(err.to_string().contains("task:task-1:inactive"), "{err}");
    let forward = apply_action(&store, &invocation, &DummyActionEmbedder).await;
    let rejected = format!("{forward:?}");
    assert!(
        rejected.starts_with("Ok(Rejected") && rejected.contains("target_not_found"),
        "a forward step finds no live target: {rejected}"
    );
    let (_, after) = store.get(ns, "task-1").await.unwrap().unwrap();
    assert_eq!(after.metadata, before.metadata);
    let (_, replacement) = store.get(ns, "task-2").await.unwrap().unwrap();
    assert_eq!(replacement.metadata["task"]["status"], json!("in_progress"));
    let _ = std::fs::remove_dir_all(&tmp);
}

struct DummyActionEmbedder;

#[async_trait::async_trait]
impl crate::traits::Embedder for DummyActionEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let n = (text.len() % 17) as f32 / 17.0;
        Ok(vec![n, 0.25, 0.5, 0.75])
    }

    fn dimensions(&self) -> usize {
        4
    }
}

/// A retired row whose `superseded_by` is set but is no task id is still
/// replaced, as the store reads it: claims, updates and completions are
/// refused. An expired row with no marker, a null or a blank one is not
/// replaced and keeps its usual handling.
#[tokio::test]
async fn writes_to_a_row_with_an_unreadable_replacement_are_refused() {
    let store = store_with_namespace("MyProj").await;
    let past = chrono::Utc::now().timestamp() - 60;
    for marker in [json!(["task-new"]), json!({ "id": "task-new" }), json!(7)] {
        let id = create_task(&store, "MyProj", "old", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(past);
        row.metadata["superseded_by"] = marker.clone();
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let note = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "a note" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(
            note.contains("names no task id") && !note.contains("instead"),
            "{marker}: {note}"
        );
        let claim = handle_task_claim(
            json!({ "namespace": "MyProj", "id": id, "assignee": "a", "session_id": "ses_a" }),
            store.clone(),
        )
        .await;
        assert!(
            claim.contains("names no task id") && !claim.contains("instead"),
            "{marker}: {claim}"
        );
        let complete = handle_task_complete(
            json!({ "namespace": "MyProj", "id": id, "session_id": "ses_a", "memory": { "content": "x" } }),
            emb(),
            store.clone(),
            None,
            quiet_bus(),
        )
        .await;
        let complete = format!("{complete:?}");
        assert!(
            complete.contains("names no task id") && !complete.contains("instead"),
            "{marker}: {complete}"
        );
    }
    for marker in [None, Some(Value::Null), Some(json!("  "))] {
        let id = create_task(&store, "MyProj", "expired", 2).await;
        let (vector, mut row) = store.get("MyProj", &id).await.unwrap().unwrap();
        row.metadata["valid_to"] = json!(past);
        if let Some(marker) = &marker {
            row.metadata["superseded_by"] = marker.clone();
        }
        store.upsert("MyProj", &id, vector, row).await.unwrap();
        let note = handle_task_update(
            json!({ "namespace": "MyProj", "id": id, "note": "a note" }),
            emb(),
            store.clone(),
        )
        .await;
        assert!(!note.contains("replaced"), "{marker:?}: {note}");
    }
}
