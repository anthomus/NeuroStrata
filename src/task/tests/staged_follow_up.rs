//! Tests of staged follow-up tasks taken up, noted or completed around recovery.

use super::*;
use crate::task::graph_credit::claim_holder_session;

/// A committed parked child that is reopened and claimed before
/// recovery runs keeps its holder: the reopening write drops the staged
/// flag, and recovery opens only a row still parked at done.
#[tokio::test]
async fn recovery_leaves_a_committed_child_that_was_taken_up() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "committed child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    let (pvec, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["committed_follow_ups"] = json!([child]);
    store.upsert("MyProj", &parent, pvec, prow).await.unwrap();

    let reply = handle_task_update(
        json!({ "namespace": "MyProj", "id": child, "status": "open", "note": "taking it up" }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let (_, reopened) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(
        reopened.metadata["task"].get("follow_up_staged").is_none(),
        "the reopening update drops the flag"
    );
    claim(&store, &child).await;
    let (_, held) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(held.metadata["task"].get("follow_up_staged").is_none());
    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert_eq!(after.metadata, held.metadata);

    // A row an older build moved on with the flag still set keeps its
    // status and holder; recovery removes only the flag.
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["task"]["follow_up_staged"] = json!(true);
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(
        !pass.activated.contains(&child),
        "a flag-only repair opens nothing"
    );
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert_eq!(after.metadata["task"]["status"], json!("in_progress"));
    assert!(after.metadata["task"].get("follow_up_staged").is_none());
    assert_eq!(
        claim_holder_session(&after),
        claim_holder_session(&held),
        "the holder survives recovery"
    );

    // A repeat claim by the holder that changes nothing else still drops
    // a flag an older build left.
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["task"]["follow_up_staged"] = json!(true);
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    claim(&store, &child).await;
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(after.metadata["task"].get("follow_up_staged").is_none());

    // A flagged child its holder completes before recovery stays done.
    let (vector, mut row) = store.get("MyProj", &child).await.unwrap().unwrap();
    row.metadata["task"]["follow_up_staged"] = json!(true);
    store.upsert("MyProj", &child, vector, row).await.unwrap();
    handle_task_complete(
        json!({ "namespace": "MyProj", "id": child, "session_id": "ses_a", "memory": { "content": "what the child taught" } }),
        emb(),
        store.clone(),
        None,
        quiet_bus(),
    )
    .await
    .expect("the holder completes the child");
    let (_, done) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(done.metadata["task"].get("follow_up_staged").is_none());
    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    assert_eq!(status_of(&store, "MyProj", &child).await, Status::Done);
}

/// A child an older build completed while keeping the staged flag is
/// finished work: recovery drops the flag and leaves it done.
#[tokio::test]
async fn recovery_leaves_a_child_completed_before_the_upgrade() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    task_meta.insert(
        "history".to_string(),
        json!([
            { "from": "done", "to": "open", "note": "reopened" },
            { "from": "open", "to": "in_progress", "note": "claimed" },
            { "from": "in_progress", "to": "done", "note": "finished" }
        ]),
    );
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "finished child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    let (pvec, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["committed_follow_ups"] = json!([child]);
    store.upsert("MyProj", &parent, pvec, prow).await.unwrap();
    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(!pass.activated.contains(&child), "{:?}", pass.activated);
    let (_, after) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert_eq!(after.metadata["task"]["status"], json!("done"));
    assert!(after.metadata["task"].get("follow_up_staged").is_none());
    let (_, replacement) = {
        let (_, row) = store.get("MyProj", &child).await.unwrap().unwrap();
        let mut row = row;
        row.metadata["task"]["follow_up_staged"] = json!(true);
        (
            (),
            open_committed_follow_up(&child, row).expect("a completed child stays done"),
        )
    };
    assert_eq!(replacement.metadata["task"]["status"], json!("done"));
    assert!(replacement.metadata["task"]
        .get("follow_up_staged")
        .is_none());
}

/// History that does not name a real source status proves no
/// completion: the child stays parked and recovery opens it.
#[tokio::test]
async fn malformed_history_does_not_mark_a_parked_child_completed() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "parked", 2).await;
    let (_, base) = store.get("MyProj", &id).await.unwrap().unwrap();
    for history in [
        json!([{ "to": "done" }]),
        json!([{ "from": "bogus", "to": "done" }]),
        json!([{ "from": 3, "to": "done" }]),
    ] {
        let mut payload = base.clone();
        payload.metadata["task"]["status"] = json!("done");
        payload.metadata["task"]["follow_up_staged"] = json!(true);
        payload.metadata["task"]["history"] = history.clone();
        assert!(!completed_after_staging(&payload), "{history}");
        let opened = open_committed_follow_up(&id, payload).expect("opens");
        assert_eq!(
            opened.metadata["task"]["status"],
            json!("open"),
            "{history}"
        );
    }
}

/// A note or field change on a committed child still parked at done
/// keeps it parked, so recovery opens it and it can be claimed.
#[tokio::test]
async fn a_note_leaves_a_committed_child_parked_for_recovery() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "parked child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    let (pvec, mut prow) = store.get("MyProj", &parent).await.unwrap().unwrap();
    prow.metadata["task"]["committed_follow_ups"] = json!([child]);
    store.upsert("MyProj", &parent, pvec, prow).await.unwrap();
    let reply = handle_task_update(
        json!({ "namespace": "MyProj", "id": child, "note": "a note", "priority": 1 }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let (_, noted) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert_eq!(noted.metadata["task"]["follow_up_staged"], json!(true));
    let pass = activate_legacy_staged_follow_ups(&store).await;
    assert!(pass.activated.contains(&child), "{:?}", pass.activated);
    assert_eq!(status_of(&store, "MyProj", &child).await, Status::Open);
    claim(&store, &child).await;
}

/// A staged row that names no parent is parked: no update reaches it.
#[tokio::test]
async fn a_staged_row_without_a_parent_refuses_updates() {
    let store = store_with_namespace("MyProj").await;
    let mut meta = Map::new();
    meta.insert("follow_up_staged".to_string(), json!(true));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "parentless staged row",
        user_id: "unknown",
        agent_name: None,
        task_meta: meta,
        top_level: Map::new(),
        surface: "task_follow_up",
    })
    .await
    .expect("staged row");
    let (_, payload) = store.get("MyProj", &child).await.unwrap().unwrap();
    assert!(!follow_up_may_proceed(&store, "MyProj", &child, &payload)
        .await
        .unwrap());
    let before = payload_rows(&store, "MyProj").await;
    let reply = handle_task_update(
        json!({ "namespace": "MyProj", "id": child, "note": "a note" }),
        emb(),
        store.clone(),
    )
    .await;
    assert_eq!(
        reply,
        format!(
            "ERROR: task {child} is a staged follow-up with no parent task and cannot be mutated until that completion commits."
        )
    );
    assert_eq!(payload_rows(&store, "MyProj").await, before);
}

/// A listing judges a staged child by its own parent's commit list, as
/// recovery and the task writers do: another parent naming the child does
/// not make it visible work, which a claim would then refuse.
#[tokio::test]
async fn another_parents_list_does_not_list_a_staged_child() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let bystander = create_task(&store, "MyProj", "bystander", 2).await;
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!("done"));
    let (child, _) = store_new_task(TaskWrite {
        store: &store,
        emb: &emb(),
        namespace: "MyProj",
        content: "staged child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    for (id, list) in [(&parent, json!([])), (&bystander, json!([child]))] {
        let (vector, mut row) = store.get("MyProj", id).await.unwrap().unwrap();
        row.metadata["task"]["committed_follow_ups"] = list;
        store.upsert("MyProj", id, vector, row).await.unwrap();
    }
    let listed = handle_task_list(
        json!({ "namespace": "MyProj", "include_done": true }),
        store.clone(),
    )
    .await;
    assert!(!listed.contains(&child), "{listed}");

    let (vector, mut row) = store.get("MyProj", &parent).await.unwrap().unwrap();
    row.metadata["task"]["committed_follow_ups"] = json!([child]);
    store.upsert("MyProj", &parent, vector, row).await.unwrap();
    let listed = handle_task_list(
        json!({ "namespace": "MyProj", "include_done": true }),
        store.clone(),
    )
    .await;
    assert!(
        listed.contains(&child),
        "its own parent's list commits it: {listed}"
    );
}

async fn staged_child(store: &Arc<dyn VectorStore>, parent: &str, status: &str) -> String {
    let mut task_meta = Map::new();
    task_meta.insert("spawned_from".to_string(), json!(parent));
    task_meta.insert("follow_up_staged".to_string(), json!(true));
    task_meta.insert("status".to_string(), json!(status));
    let (child, _) = store_new_task(TaskWrite {
        store,
        emb: &emb(),
        namespace: "MyProj",
        content: "staged child",
        user_id: "unknown",
        agent_name: None,
        task_meta,
        top_level: Map::new(),
        surface: "test_follow_up",
    })
    .await
    .expect("a staged child");
    child
}

/// A child an older build left open and flagged, under a done parent that
/// keeps no commit list, is committed by the shared rule: listed as ready
/// and claimable before recovery runs, as recovery would treat it.
#[tokio::test]
async fn a_legacy_child_listed_as_ready_can_be_claimed() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let (vector, mut row) = store.get("MyProj", &parent).await.unwrap().unwrap();
    row.metadata["task"]["status"] = json!("done");
    store.upsert("MyProj", &parent, vector, row).await.unwrap();
    let child = staged_child(&store, &parent, "open").await;
    let ready = handle_task_list(
        json!({ "namespace": "MyProj", "ready": true }),
        store.clone(),
    )
    .await;
    assert!(ready.contains(&child), "{ready}");
    let claim = handle_task_claim(
        json!({ "namespace": "MyProj", "id": child, "assignee": "a", "session_id": "ses_a" }),
        store.clone(),
    )
    .await;
    assert!(!claim.starts_with("ERROR"), "{claim}");
}

/// The snapshot hides an uncommitted staged child even when it reads in
/// progress, as listings do, and shows its committed sibling.
#[tokio::test]
async fn the_snapshot_hides_an_uncommitted_claimed_child() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let hidden = staged_child(&store, &parent, "in_progress").await;
    let shown = staged_child(&store, &parent, "in_progress").await;
    let (vector, mut row) = store.get("MyProj", &parent).await.unwrap().unwrap();
    row.metadata["task"]["committed_follow_ups"] = json!([shown]);
    store.upsert("MyProj", &parent, vector, row).await.unwrap();
    let rows = store.list("MyProj", None, Some("task")).await.unwrap();
    let prefix = snapshot_prefix(&rows);
    assert!(!prefix.contains(&hidden), "{prefix}");
    assert!(prefix.contains(&shown), "{prefix}");
}

/// The snapshot judges commitment from rows read before any filter, so a
/// committed child stays listed when the caller cannot see its parent.
#[tokio::test]
async fn the_snapshot_keeps_a_child_whose_parent_is_filtered_out() {
    let store = store_with_namespace("MyProj").await;
    let parent = create_task(&store, "MyProj", "parent", 2).await;
    let child = staged_child(&store, &parent, "in_progress").await;
    let (vector, mut row) = store.get("MyProj", &parent).await.unwrap().unwrap();
    row.metadata["task"]["committed_follow_ups"] = json!([child]);
    store.upsert("MyProj", &parent, vector, row).await.unwrap();
    let all = store.list("MyProj", None, Some("task")).await.unwrap();
    let committed = committed_follow_ups(&all);
    let without_parent: Vec<_> = all.into_iter().filter(|r| r.id != parent).collect();
    assert!(!snapshot_prefix(&without_parent).contains(&child));
    assert!(snapshot_prefix_with(&without_parent, &committed).contains(&child));
}
