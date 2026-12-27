//! Tests of an untimed end report sent again to a session with revived claims.

use super::*;

async fn revive(f: &Fixture, id: &str, now: i64) {
    let root = f.root();
    let revived = crate::task::resolve::renew_seen_at(
        &f.store,
        NS,
        id,
        "ses-a",
        now,
        Some(root.as_str()),
        crate::task::claim::ReviveCall::Write,
    )
    .await;
    assert!(revived, "the holder's call revives {id}");
}

fn end_with(event_id: &str, f: &Fixture) -> SessionEvent {
    let mut end = event("end", "ses-a", &f.root());
    end["event_id"] = json!(event_id);
    SessionEvent::from_json(&end)
}

/// A revived claim whose end failed to save is ended when the report comes
/// again, though the report's event id is already on another of the
/// session's tasks: the claim was revived before the report, so it never
/// saw that end.
#[tokio::test]
async fn a_resent_end_ends_a_revived_claim_whose_end_failed() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW - 60).await;
    let store: Arc<dyn VectorStore> = f.store.clone();
    handle_session_event_at(end_with("evt-0", &f), store, "admin", NOW + 5).await;
    revive(&f, "t-1", NOW + 30).await;
    revive(&f, "t-2", NOW + 30).await;
    let flaky = Arc::new(FlakyStore::over(f.store.clone()));
    *flaky.fail_write_id.lock().unwrap() = Some("t-2".to_string());
    let store: Arc<dyn VectorStore> = flaky.clone();
    handle_session_event_at(end_with("evt-1", &f), store.clone(), "admin", NOW + 40).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
    assert!(claim_of(&f.store, "t-2").await.ended.is_none());
    assert!(
        handoff_entry(&task_of(&f.store, "t-1").await)
            .and_then(|h| h["note"].as_str())
            .is_some_and(|n| n.ends_with("[event_id:evt-1]")),
        "the event id is on t-1"
    );
    *flaky.fail_write_id.lock().unwrap() = None;
    let reply = handle_session_event_at(end_with("evt-1", &f), store, "admin", NOW + 50).await;
    let t2 = claim_of(&f.store, "t-2").await;
    assert!(
        t2.ended.is_some(),
        "the resent end ends the claim that missed it: {reply} {t2:?}"
    );
}

/// A claim the report found already ended, and revived after the report, is
/// spared when the report comes again: the end it would apply predates its
/// revival.
#[tokio::test]
async fn a_resent_end_spares_a_claim_revived_after_it() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    seed(&f.store, "t-2", ("ses-a", None), &f.root(), NOW - 60).await;
    let store: Arc<dyn VectorStore> = f.store.clone();
    handle_session_event_at(end_with("evt-0", &f), store.clone(), "admin", NOW + 5).await;
    revive(&f, "t-1", NOW + 30).await;
    handle_session_event_at(end_with("evt-1", &f), store.clone(), "admin", NOW + 40).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_some());
    revive(&f, "t-1", NOW + 50).await;
    revive(&f, "t-2", NOW + 50).await;
    handle_session_event_at(end_with("evt-1", &f), store, "admin", NOW + 60).await;
    assert!(claim_of(&f.store, "t-1").await.ended.is_none());
    assert!(
        claim_of(&f.store, "t-2").await.ended.is_none(),
        "an end from before the revival does not end it"
    );
}
