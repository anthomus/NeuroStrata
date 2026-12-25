use super::{gate, task_parents, MemoryPayload, MAX_PARENT_CHAIN};
use crate::traits::VectorStore;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

/// Where a follow-up child stands against its parent's commit list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FollowUp {
    Committed,
    NotCommitted,
    /// The parent row exists but is not a task. `names_child` says whether
    /// its (stray) commit list names the child, which the legacy boolean
    /// answer counted as committed.
    ParentNotTask {
        names_child: bool,
    },
}

/// The typed form of [`follow_up_committed`]: reads the parent's commit list,
/// not its current status. A missing parent is `NotCommitted`; a read error is
/// the caller's to flatten.
pub(super) async fn follow_up_status(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    child_id: &str,
    parent_id: &str,
) -> anyhow::Result<FollowUp> {
    let Some((_, parent)) = store.get(namespace, parent_id).await? else {
        return Ok(FollowUp::NotCommitted);
    };
    let committed = parent
        .metadata
        .get("task")
        .and_then(|t| t.get("committed_follow_ups"))
        .and_then(Value::as_array)
        .map(|ids| ids.iter().any(|v| v.as_str() == Some(child_id)))
        .unwrap_or(false);
    Ok(if parent.memory_type != "task" {
        FollowUp::ParentNotTask {
            names_child: committed,
        }
    } else if committed {
        FollowUp::Committed
    } else {
        FollowUp::NotCommitted
    })
}

/// What a task id addresses, typed so a caller can tell a missing row from a
/// row of another memory type.
#[derive(Debug)]
pub(super) enum TaskLookup {
    Found {
        spelling: String,
        payload: MemoryPayload,
    },
    Missing,
    WrongType {
        spelling: String,
        memory_type: String,
    },
}

/// The read behind [`load_task_for_read`]; the `Err` is the store's own error
/// text, which the caller frames.
pub(super) async fn resolve_task_row(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<TaskLookup, String> {
    resolve_task_row_typed(store, namespace, id)
        .await
        .map_err(|e| e.to_string())
}

/// [`resolve_task_row`] with the store's error kept typed, so a caller can
/// tell a busy turn from any other failure and retry it.
pub(super) async fn resolve_task_row_typed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> anyhow::Result<TaskLookup> {
    for spelling in task_spellings(namespace, id) {
        let found = match store.task_store() {
            Some(tasks) => tasks.load_task_row(namespace, &spelling).await,
            None => store
                .get(namespace, &spelling)
                .await
                .map(|opt| opt.map(|(_, payload)| payload)),
        }?;
        let Some(payload) = found else { continue };
        return Ok(task_lookup_of(Some((spelling, payload))));
    }
    Ok(TaskLookup::Missing)
}

/// The spellings [`resolve_task_row_typed`] reads, in order: the canonical
/// id, then the caller's spelling when it differs.
pub(super) fn task_spellings(namespace: &str, id: &str) -> Vec<String> {
    let canonical = crate::domain::canonicalize_id_for_namespace(id, namespace)
        .unwrap_or_else(|_| id.to_string());
    let mut spellings = vec![canonical.clone()];
    if canonical != id {
        spellings.push(id.to_string());
    }
    spellings
}

/// The answer of [`resolve_task_row_typed`] from the first spelling that
/// held a row, if any did.
pub(super) fn task_lookup_of(answered: Option<(String, MemoryPayload)>) -> TaskLookup {
    match answered {
        None => TaskLookup::Missing,
        Some((spelling, payload)) if payload.memory_type != "task" => TaskLookup::WrongType {
            spelling,
            memory_type: payload.memory_type,
        },
        Some((spelling, payload)) => TaskLookup::Found { spelling, payload },
    }
}

/// Every task id the ancestry walk from one task touches.
#[derive(Debug, Default)]
pub(super) struct AncestorSets {
    /// The ids the walk addressed rows by: the start, each row's effective
    /// spelling, and each link it followed.
    pub spellings: HashSet<String>,
    /// The physical ids of the rows that answered; they differ from the
    /// spelling when a qualified id resolved to a bare legacy row.
    pub physical: HashSet<String>,
}

/// The one ancestry walk: breadth-first over stored parent links, following a
/// retired row to its live replacement. With a `target`, ends as soon as the
/// walk reaches it (the `bool`); without one, visits the whole tree.
///
/// With a `retry`, each step's read is retried while the store turn is busy
/// before dispatch; without one, a busy read fails the walk at once.
pub(super) async fn walk_task_tree(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    start: &str,
    target: Option<&str>,
    retry: Option<crate::store::ladybug::BusyRetry>,
) -> Result<(AncestorSets, bool), String> {
    let now = chrono::Utc::now().timestamp();
    let mut sets = AncestorSets::default();
    sets.spellings.insert(start.to_string());
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(start.to_string());
    let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
    queue.push_back((start.to_string(), 0));
    while let Some((current, depth)) = queue.pop_front() {
        if depth >= MAX_PARENT_CHAIN {
            return Err(format!(
                "ERROR: task ancestry walk exceeded MAX_PARENT_CHAIN ({}) while checking for a cycle.",
                MAX_PARENT_CHAIN
            ));
        }
        let step =
            || crate::server::lookup_effective_row_resolved(store.as_ref(), namespace, &current);
        let read = match retry {
            Some(retry) => retry.read("reading the task tree", step).await,
            None => step().await,
        };
        let nexts: Vec<String> = match read {
            Ok(Some((effective, physical, _, row))) => {
                sets.spellings.insert(effective.clone());
                sets.physical.insert(physical);
                if target == Some(effective.as_str()) {
                    return Ok((sets, true));
                }
                if gate::is_retired(&row.metadata, now) {
                    row.metadata
                        .get("superseded_by")
                        .and_then(Value::as_str)
                        .map(|s| vec![s.to_string()])
                        .unwrap_or_default()
                } else {
                    task_parents(&row)
                        .into_iter()
                        .map(|s| s.to_string())
                        .collect()
                }
            }
            Ok(None) => Vec::new(),
            Err(e) => return Err(format!("ERROR: could not read the task tree: {}", e)),
        };
        for next in nexts {
            sets.spellings.insert(next.clone());
            if target == Some(next.as_str()) {
                return Ok((sets, true));
            }
            if seen.insert(next.clone()) {
                queue.push_back((next, depth + 1));
            }
        }
    }
    Ok((sets, false))
}

/// The ids and physical rows of `start` and everything above it.
pub(super) async fn task_ancestors(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    start: &str,
) -> Result<AncestorSets, String> {
    task_ancestors_retrying(store, namespace, start, None).await
}

/// [`task_ancestors`] that retries busy reads inside the caller's window.
pub(super) async fn task_ancestors_retrying(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    start: &str,
    retry: Option<crate::store::ladybug::BusyRetry>,
) -> Result<AncestorSets, String> {
    walk_task_tree(store, namespace, start, None, retry)
        .await
        .map(|(sets, _)| sets)
}
