use super::*;
use crate::store::ladybug::tests::common::searchable_store;

/// A point read reports the id of the row that answered it.
#[tokio::test]
async fn get_resolved_reports_exact_row() {
    let (_dir, store) = searchable_store().await;
    store
        .write_with_deadline("seeding", |conn| {
            conn.query("CREATE (:Memory {id: 'probe::row-1', namespace: 'probe', content: 'exact', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}'})")?;
            Ok(())
        })
        .await
        .unwrap();
    let (physical, _, payload) = store
        .get_resolved("probe", "probe::row-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(physical, "probe::row-1");
    assert_eq!(payload.content, "exact");
    assert!(store
        .get_resolved("probe", "probe::gone")
        .await
        .unwrap()
        .is_none());
}

/// A qualified id answered by the bare row an older release wrote reports
/// the bare id, the row that was read.
#[tokio::test]
async fn get_resolved_reports_bare_row_behind_qualified_alias() {
    let (_dir, store) = searchable_store().await;
    store
        .write_with_deadline("seeding", |conn| {
            conn.query("CREATE (:Memory {id: 'src/a.rs', namespace: 'probe', content: 'legacy', user_id: 'owner', memory_type: 'fact', agent_name: '', location: '', location_lines: '', metadata: '{}'})")?;
            conn.query("CREATE (:LegacyIdAlias {canonical_id: 'probe::src/a.rs', id: 'src/a.rs', namespace: 'probe'})")?;
            Ok(())
        })
        .await
        .unwrap();
    store.invalidate_legacy_aliases();
    let (physical, _, payload) = store
        .get_resolved("probe", "probe::src/a.rs")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(physical, "src/a.rs");
    assert_eq!(payload.content, "legacy");
    let plain = store
        .get("probe", "probe::src/a.rs")
        .await
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(plain.content, "legacy");
}
