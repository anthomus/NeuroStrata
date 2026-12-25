//! Crediting a graph or memory lookup to the in-progress task it served.

use super::*;

/// Credits one graph query to an in-progress task: the count, the flag and
/// the last ten entries. The row is read again under the task's claim lock.
/// A row retired since the caller picked it is closed, replaced or not, so
/// the query is not credited: the credit never moves to a replacement, which
/// may be another session's work. Nor is it credited when the row's holder
/// changed since the pick (`picked` is the row as listed): the task is then
/// another session's work. A failed read or write is logged, not swallowed.
pub(crate) async fn credit_graph_query(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    picked: &SearchResult,
    entry: &str,
) {
    let task_id = picked.id.as_str();
    let lock = claim_lock(task_id);
    let _guard = lock.lock().await;
    let (vec, mut payload) = match store.get(namespace, task_id).await {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(task = %task_id, error = %e, "graph-query credit: read failed");
            return;
        }
    };
    if gate::is_retired(&payload.metadata, chrono::Utc::now().timestamp()) {
        return;
    }
    if holder_identity(&payload) != holder_identity(&picked.payload) {
        return;
    }
    let obj = task_obj_mut(&mut payload);
    // Re-check under the lock: the task may have left in_progress.
    if obj.get("status").and_then(Value::as_str) != Some(Status::InProgress.as_str()) {
        return;
    }
    let count = obj
        .get("graph_queries_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        + 1;
    obj.insert("graph_queries_count".to_string(), json!(count));
    obj.insert("graph_queried".to_string(), json!(true));
    let mut recent: Vec<String> = obj
        .get("recent_queries")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    recent.push(entry.to_string());
    if recent.len() > 10 {
        let drop_n = recent.len() - 10;
        recent.drain(0..drop_n);
    }
    obj.insert("recent_queries".to_string(), json!(recent));
    if let Err(e) = store.upsert(namespace, task_id, vec, payload).await {
        tracing::warn!(task = %task_id, error = %e, "graph-query credit: write failed");
    }
}

/// The session holding a task's claim, if any.
pub(super) fn claim_holder_session(payload: &MemoryPayload) -> Option<String> {
    claim::read_claim(payload.metadata.get("task").unwrap_or(&Value::Null))
        .map(|c| c.holder.session_id)
}

/// Who holds a task, for the graph-credit check: the claim's session, and
/// the legacy `assignee` and `session_id` fields, so a change between two
/// holders that only an older build recorded is seen too.
pub(super) fn holder_identity(
    payload: &MemoryPayload,
) -> (Option<String>, Option<String>, Option<String>) {
    let view = claim::legacy_view_of(payload.metadata.get("task"));
    (
        claim_holder_session(payload),
        view.assignee.map(String::from),
        view.session_id.map(String::from),
    )
}
