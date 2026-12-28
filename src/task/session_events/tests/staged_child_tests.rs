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

/// Gives `id` its own handoff note: an end writes one only on its target.
async fn add_handoff(f: &Fixture, id: &str, at: i64) {
    let (vector, mut row) = f.store.get(NS, id).await.unwrap().unwrap();
    let note = format!("handoff (end, {}): status in_progress.", utc(at));
    let entry = json!({ "session": "ses-a", "at": utc(at), "note": note });
    match row.metadata["task"]["history"].as_array_mut() {
        Some(history) => history.push(entry),
        None => row.metadata["task"]["history"] = json!([entry]),
    }
    f.store.upsert(NS, id, vector, row).await.unwrap();
}

fn handoff_ids(reply: &Value) -> Vec<String> {
    reply["handoffs"]
        .as_array()
        .expect("handoffs array")
        .iter()
        .filter_map(|h| h["task_id"].as_str().map(String::from))
        .collect()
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
    for id in ["t-c", "t-u"] {
        add_handoff(&f, id, now + 1).await;
    }

    let start = send(&f, "admin", event("start", "ses-b", &f.root()), now + 2).await;
    let ids = handoff_ids(&start);
    assert!(ids.contains(&"t-c".to_string()), "{start}");
    assert!(!ids.contains(&"t-u".to_string()), "{start}");

    // A listing after the first fails: the commit lists come from the same
    // read as the held rows, so a failing second read cannot let the
    // uncommitted child through.
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    flaky.fail_list_from.store(1, Ordering::SeqCst);
    let store: Arc<dyn VectorStore> = flaky.clone();
    let ev = SessionEvent::from_json(&event("start", "ses-d", &f.root()));
    let second = handle_session_event_at(ev, store, "admin", now + 3).await;
    let ids = handoff_ids(&second);
    assert!(
        ids.contains(&"t-c".to_string()) && !ids.contains(&"t-u".to_string()),
        "{second}"
    );

    // The one listing fails: reported, with no handoffs.
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    flaky.fail_list.store(true, Ordering::SeqCst);
    let store: Arc<dyn VectorStore> = flaky.clone();
    let ev = SessionEvent::from_json(&event("start", "ses-e", &f.root()));
    let failed = handle_session_event_at(ev, store, "admin", now + 4).await;
    assert_eq!(failed["handoffs"], json!([]), "{failed}");
    assert_ne!(failed["ok"], json!(true), "{failed}");
}
