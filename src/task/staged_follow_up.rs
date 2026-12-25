//! Staged follow-up tasks: when a parked child counts as committed work, and recovery that opens it.

use super::*;

/// True when the parent has committed this follow-up. Reads the parent's
/// commit list, not its current status, so reopening a parent cannot strand
/// work the earlier completion already made visible. A missing parent keeps
/// the child uncommitted -- the conservative default; a failed read is an
/// error, not "not committed".
pub(super) async fn follow_up_committed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    child_id: &str,
    parent_id: &str,
) -> Result<bool, String> {
    match store.get(namespace, parent_id).await {
        Ok(Some((_, parent))) => Ok(parent.memory_type == "task"
            && parent
                .metadata
                .get("task")
                .and_then(|t| t.get("committed_follow_ups"))
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(child_id)))),
        Ok(None) => Ok(false),
        Err(e) => Err(format!(
            "ERROR: could not read parent task {} of {}: {}",
            parent_id, child_id, e
        )),
    }
}

/// A child row written by a completion that has not committed yet. The flag
/// is durable and the row is parked in `done` state, so an older daemon in a
/// rolling deployment -- which knows nothing about this protocol -- treats
/// it as history and never offers it for claim. Children written before the
/// protocol have no flag and stay ordinary work.
pub(super) fn follow_up_is_staged(payload: &MemoryPayload) -> bool {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("follow_up_staged"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// True when a follow-up may be read as work. A child with no staged flag is
/// already committed work (a legacy child from before the protocol: hiding it
/// after an upgrade would strand it). A flagged child needs its parent's
/// commit list to name it, so a flagged row with no parent stays parked; a
/// flagged child of a done parent with no list waits for recovery, which
/// opens it. A failed read of the parent is returned as the error, so the
/// caller reports it instead of a staged-child refusal.
pub(super) async fn follow_up_may_proceed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) -> Result<bool, String> {
    if !follow_up_is_staged(payload) {
        return Ok(true);
    }
    let Some(parent) = spawned_from_of(payload) else {
        return Ok(false);
    };
    follow_up_committed(store, namespace, id, &parent).await
}

/// True when a row at done got there by a completion, not by being parked:
/// a staging completion wrote the child at done with no history, so an entry
/// that moves the row from another known status to done is a later
/// completion (an older build kept the flag through it). Such a row is
/// finished work. An entry with no source status, or one that is not a
/// status, proves nothing: the row stays parked.
pub(super) fn completed_after_staging(payload: &MemoryPayload) -> bool {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("history"))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                e.get("to").and_then(Value::as_str) == Some(Status::Done.as_str())
                    && e.get("from")
                        .and_then(Value::as_str)
                        .and_then(Status::parse)
                        .is_some_and(|from| from != Status::Done)
            })
        })
}

/// Removes the staged flag from a committed child that a claim or update
/// moves on.
pub(super) fn clear_staged_flag(payload: &mut MemoryPayload) {
    if let Some(t) = payload
        .metadata
        .get_mut("task")
        .and_then(Value::as_object_mut)
    {
        t.remove("follow_up_staged");
    }
}

/// " of <parent>" for a staged follow-up's refusals, or " with no parent
/// task" for a staged row that names none.
pub(super) fn staged_parent_phrase(payload: &MemoryPayload) -> String {
    match spawned_from_of(payload) {
        Some(parent) => format!(" of {}", parent),
        None => " with no parent task".to_string(),
    }
}

/// Whether a parent row commits the staged child `child_id`: the one rule
/// shared by recovery and the supersede. Claims, updates and completions
/// require the commit list to name the child (see [`follow_up_may_proceed`]).
/// Only a task row can be a parent. The parent's commit
/// list decides when it has one: the child is committed when the list names
/// it, and a list that leaves it out means the completion that staged it
/// never committed. A list that is not an array is unreadable and commits
/// nothing. A parent with no list at all comes from an older completion that
/// kept none: then its done status is the only evidence left. A missing
/// parent commits nothing.
pub(super) fn parent_commits_follow_up(child_id: &str, parent: Option<&MemoryPayload>) -> bool {
    let Some(task) = parent
        .filter(|p| p.memory_type == "task")
        .and_then(|p| p.metadata.get("task"))
    else {
        return false;
    };
    match task.get("committed_follow_ups") {
        Some(Value::Array(ids)) => ids.iter().any(|v| v.as_str() == Some(child_id)),
        Some(_) => false,
        None => task.get("status").and_then(Value::as_str) == Some(Status::Done.as_str()),
    }
}

/// For a staged follow-up, whether its parent has committed it; `Ok(None)`
/// for any other task. A failed read of the parent is an error, not "not
/// committed".
pub(crate) async fn staged_follow_up_committed(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
) -> Result<Option<bool>, String> {
    if !follow_up_is_staged(payload) {
        return Ok(None);
    }
    // A staged row with no parent to vouch for it is not committed work.
    let Some(parent) = spawned_from_of(payload) else {
        return Ok(Some(false));
    };
    let parent_row = store
        .get(namespace, &parent)
        .await
        .map_err(|e| format!("could not read parent task {}: {}", parent, e))?;
    Ok(Some(parent_commits_follow_up(
        id,
        parent_row.as_ref().map(|(_, p)| p),
    )))
}

/// The replacement of a committed staged child, as activation would leave
/// it: the staged flag cleared and the parked row opened.
pub(crate) fn open_committed_follow_up(
    id: &str,
    mut payload: MemoryPayload,
) -> Result<MemoryPayload, String> {
    if let Some(t) = payload
        .metadata
        .get_mut("task")
        .and_then(Value::as_object_mut)
    {
        t.remove("follow_up_staged");
    }
    let task = Task {
        id: id.to_string(),
        payload: payload.clone(),
    };
    // Only a row still parked at done is opened; a row already moved on, or
    // completed since, keeps its status and holder.
    if task.status() != Status::Done || completed_after_staging(&payload) {
        return Ok(payload);
    }
    let ctx = Ctx {
        reason: FOLLOW_UP_ACTIVATED_NOTE.to_string(),
        extraction_edge_exists: false,
        actor: "system".to_string(),
        session: String::new(),
    };
    apply(&task, Status::Open, &ctx)
        .map(|t| t.payload)
        .map_err(|e| format!("could not open follow-up {}: {}", id, e))
}

/// Outcome of one [`activate_legacy_staged_follow_ups`] pass. `activated`
/// names the rows opened; `pending` says a scan failed, so "nothing
/// activated" is not "nothing remains".
pub struct ActivationPass {
    pub activated: Vec<String>,
    pub pending: bool,
}

/// Opens parked staged follow-ups whose parent committed them, judged by
/// [`parent_commits_follow_up`].
///
/// Before the parent's commit list existed, a completion staged its
/// follow-ups as `done` + `follow_up_staged` and left no durable record of
/// having created them. For a parent with no list, its done status is the
/// only evidence left, so a staged child of a done parent is activated: no
/// live completion can own it (the current protocol creates follow-ups open,
/// in the parent's own atomic batch), and hiding it forever would silently
/// strand real work. A parent with a list decides by the list alone. A
/// staged child whose parent has not committed it is left parked -- a live
/// completion still owns it and opens it when it commits.
pub async fn activate_legacy_staged_follow_ups(store: &Arc<dyn VectorStore>) -> ActivationPass {
    let mut activated = Vec::new();
    let mut pending = false;
    let namespaces = match store.list_namespaces().await {
        Ok(namespaces) => namespaces,
        Err(e) => {
            tracing::warn!("follow-up activation could not list namespaces: {}", e);
            return ActivationPass {
                activated,
                pending: true,
            };
        }
    };
    for namespace in namespaces {
        let rows = match store.list(&namespace, None, Some("task")).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("follow-up activation could not list '{}': {}", namespace, e);
                pending = true;
                continue;
            }
        };
        let parents: HashMap<&str, &MemoryPayload> = rows
            .iter()
            .filter(|r| gate::is_task(r))
            .map(|r| (r.id.as_str(), &r.payload))
            .collect();
        for row in &rows {
            if !follow_up_is_staged(&row.payload)
                || row.payload.metadata.get("task").is_none()
                || gate::is_retired(&row.payload.metadata, chrono::Utc::now().timestamp())
            {
                continue;
            }
            let parent =
                spawned_from_of(&row.payload).and_then(|p| parents.get(p.as_str()).copied());
            if !parent_commits_follow_up(&row.id, parent) {
                continue;
            }
            match activate_staged_follow_up(store, &namespace, &row.id).await {
                Ok(true) => activated.push(row.id.clone()),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("follow-up activation failed for {}: {}", row.id, e);
                    pending = true;
                }
            }
        }
    }
    ActivationPass { activated, pending }
}

/// Clears the staged flag and returns a parked child to open work. The vector
/// is reused -- activation changes metadata, not the title -- and the lock
/// serialises with a completion still rolling the child back.
pub(super) async fn activate_staged_follow_up(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
) -> Result<bool, String> {
    let lock = claim_lock(id);
    let _guard = lock.lock().await;
    let (vector, mut payload) = store
        .get(namespace, id)
        .await
        .map_err(|e| format!("could not read follow-up {}: {}", id, e))?
        .ok_or_else(|| format!("follow-up {} no longer exists", id))?;
    // A retired row is history: a replaced child is activated as its
    // replacement, which carries the staged flag.
    if !follow_up_is_staged(&payload)
        || gate::is_retired(&payload.metadata, chrono::Utc::now().timestamp())
    {
        return Ok(false);
    }
    if let Some(obj) = payload.metadata.as_object_mut() {
        if let Some(t) = obj.get_mut("task").and_then(Value::as_object_mut) {
            t.remove("follow_up_staged");
        }
    }
    let task = Task {
        id: id.to_string(),
        payload: payload.clone(),
    };
    // Only a row still parked at done is opened. A row someone already moved
    // on (open, in progress, blocked), or completed since, keeps its status
    // and holder: the flag is all that goes, and the row is not reported as
    // opened.
    let opened = task.status() == Status::Done && !completed_after_staging(&payload);
    if opened {
        let ctx = Ctx {
            reason: FOLLOW_UP_ACTIVATED_NOTE.to_string(),
            extraction_edge_exists: false,
            actor: "system".to_string(),
            session: String::new(),
        };
        payload = apply(&task, Status::Open, &ctx)
            .map_err(|e| format!("could not open follow-up {}: {}", id, e))?
            .payload;
    }
    store
        .upsert(namespace, id, vector, payload)
        .await
        .map(|_| opened)
        .map_err(|e| format!("could not write follow-up {}: {}", id, e))
}

/// Whether a supersede of `id` may go on, and whether its replacement opens
/// as committed work. A task that passed every earlier check without the
/// task locks (`locked` false) became a task only after the first read:
/// copying it unlocked could lose a claim. A staged follow-up is work only
/// once its parent's completion lists it. Before that it is not replaced;
/// after it, the replacement is ordinary work, since the parent's list names
/// the old id and a copied flag would hide the replacement for good. The
/// error is the supersede's reply.
pub(crate) async fn supersede_commit_of(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    old_payload: &MemoryPayload,
    locked: bool,
) -> Result<bool, String> {
    if old_payload.memory_type != "task" {
        return Ok(false);
    }
    if !locked {
        return Err(format!(
            "Memory {} changed while it was read; nothing was changed. Retry the supersede.",
            id
        ));
    }
    match staged_follow_up_committed(store, namespace, id, old_payload).await {
        Err(e) => Err(format!("Failed to read memory {}: {}", id, e)),
        Ok(Some(false)) => Err(format!(
            "ERROR: task {} is a staged follow-up whose parent has not committed it yet; it cannot be replaced until then.",
            id
        )),
        Ok(committed) => Ok(committed == Some(true)),
    }
}
