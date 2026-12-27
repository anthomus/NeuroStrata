//! Tests of the session start frame and staged follow-up children.

use super::*;

/// Seeds `id` held by `ses-a` and marks it a staged child of `t-p`.
async fn seed_staged(f: &Fixture, id: &str, now: i64) {
    seed(&f.store, id, ("ses-a", None), &f.root(), now).await;
    let (vector, mut row) = f.store.get(NS, id).await.unwrap().unwrap();
    row.metadata["task"]["follow_up_staged"] = json!(true);
    row.metadata["task"]["spawned_from"] = json!("t-p");
    f.store.upsert(NS, id, vector, row).await.unwrap();
}

/// The start frame shows the handoff of a staged child its parent
/// committed and leaves out an uncommitted one, judged from the same
/// listing; a failed listing is reported and shows no handoffs.
#[tokio::test]
async fn the_start_frame_hides_an_uncommitted_staged_child() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-p", ("ses-z", None), &f.root(), now).await;
    seed_staged(&f, "t-c", now).await;
    seed_staged(&f, "t-u", now).await;
    let (vector, mut parent) = f.store.get(NS, "t-p").await.unwrap().unwrap();
    parent.metadata["task"]["committed_follow_ups"] = json!(["t-c"]);
    f.store.upsert(NS, "t-p", vector, parent).await.unwrap();
    let end = send(&f, "admin", event("end", "ses-a", &f.root()), now + 1).await;
    assert_eq!(end["ok"], json!(true), "{end}");

    let start = send(&f, "admin", event("start", "ses-b", &f.root()), now + 2).await;
    let ids: Vec<&str> = start["handoffs"]
        .as_array()
        .expect("handoffs array")
        .iter()
        .filter_map(|h| h["task_id"].as_str())
        .collect();
    assert!(ids.contains(&"t-c"), "{start}");
    assert!(!ids.contains(&"t-u"), "{start}");

    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    flaky.fail_list.store(true, Ordering::SeqCst);
    let store: Arc<dyn VectorStore> = flaky.clone();
    let ev = SessionEvent::from_json(&event("start", "ses-d", &f.root()));
    let failed = handle_session_event_at(ev, store, "admin", now + 3).await;
    assert_eq!(failed["handoffs"], json!([]), "{failed}");
    assert_ne!(failed["ok"], json!(true), "{failed}");
}
