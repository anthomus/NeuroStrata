use super::*;

#[tokio::test]
async fn lookup_effective_row_resolved_reports_the_physical_row() {
    let tmp = tempfile::tempdir().unwrap();
    let store = test_store(&tmp).await;
    let payload = crate::traits::MemoryPayload {
        content: "stored".to_string(),
        user_id: "owner".to_string(),
        memory_type: "fact".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: serde_json::json!({}),
    };
    store
        .upsert("ns", "row-1", vec![1.0, 0.0, 0.0, 0.0], payload)
        .await
        .unwrap();
    // An exact row answers as itself.
    let (spelling, physical, _, row) = lookup_effective_row_resolved(store.as_ref(), "ns", "row-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((spelling.as_str(), physical.as_str()), ("row-1", "row-1"));
    assert_eq!(row.content, "stored");
    // The wrapper returns what it always returned: spelling, vector, payload.
    let (spelling, vector, row) = lookup_effective_row(store.as_ref(), "ns", "row-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(spelling, "row-1");
    assert_eq!(vector.len(), 4);
    assert_eq!(row.content, "stored");
    assert!(
        lookup_effective_row_resolved(store.as_ref(), "ns", "missing")
            .await
            .unwrap()
            .is_none()
    );
}
