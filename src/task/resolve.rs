//! Which in-progress task a call that names its session is working on.
//!
//! Every place that picks "the active task" for a call carrying a session id
//! (snapshot, guard, lookup credit, receipts) asks [`active_task_for`], so they
//! cannot disagree. A call without a session keeps each caller's own code.

use crate::task::claim::{self, Claim};
use crate::task::gate;
use crate::task::machine::Status;
use crate::task::tree::{EndedClaims, TaskTree};
use crate::traits::{SearchResult, VectorStore};
use std::sync::Arc;

/// A call that names its session. Built only when the session id is present.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub session_id: &'a str,
    /// The folder the call works in (its worktree, project root or cwd).
    pub folder: Option<&'a str>,
    /// The subagent making the call, absent for the session's own calls.
    pub agent_id: Option<&'a str>,
}

fn updated_at(row: &SearchResult) -> &str {
    row.payload
        .metadata
        .get("task")
        .and_then(|t| t.get("updated_at"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

fn claim_of(row: &SearchResult) -> Option<Claim> {
    row.payload.metadata.get("task").and_then(claim::read_claim)
}

/// Whether `row` is the caller's own work: held by its session, or held
/// until its session's own end closed the claim (the caller's next call
/// revives it, unless another session has claimed the task since).
fn own(row: &SearchResult, caller: &Caller<'_>) -> bool {
    claim::held_by(row, caller.session_id)
        || claim_of(row).is_some_and(|c| {
            c.holder.session_id == caller.session_id
                && c.ended
                    .as_ref()
                    .is_some_and(|e| e.reason == claim::EndReason::SessionEnded)
        })
}

/// Whether the claim on `row` names the same agent as the caller: a
/// subagent's own claim for a subagent, the session's own for the session.
fn same_agent(row: &SearchResult, caller: &Caller<'_>) -> bool {
    claim_of(row).and_then(|c| c.holder.agent_id).as_deref() == caller.agent_id
}

/// The latest of `rows` by when the claim was taken, then `updated_at` (ISO
/// stamps sort as text), then id descending, so the answer never depends on
/// the order the store listed.
fn latest<'a>(rows: impl Iterator<Item = &'a SearchResult>) -> Option<&'a SearchResult> {
    rows.map(|r| (claim_of(r).and_then(|c| c.claimed_at), r))
        .max_by(|(ca, a), (cb, b)| {
            ca.cmp(cb)
                .then_with(|| updated_at(a).cmp(updated_at(b)))
                .then_with(|| a.id.cmp(&b.id))
        })
        .map(|(_, r)| r)
}

/// The in-progress task the caller is working on, among the rows
/// `is_active` accepts:
///
/// 1. a claim the caller's session holds now, in its folder, then anywhere:
///    one its own end closed may be of work it has left since;
/// 2. the caller's own claim, held or closed by its session's end, in its
///    folder, then anywhere;
/// 3. a claim in the caller's folder that its holder's own session ended
///    (the predecessor that left work here, e.g. a `/clear` whose start
///    carried no `replaces` proof to hand the claim over).
///
/// within each, a claim held by the caller's own agent (the subagent, or the
/// session itself) comes first, then the session's own claim (for a subagent
/// that holds none), then the latest claim. A caller that holds
/// none gets none of another window's *live* claim: after `/clear` the
/// session handover gives the new session its predecessor's claims, so the
/// folder's latest live task, likely another window's, is never offered as a
/// guess — but the ended predecessor's task (tier 3) still gives a session
/// that could not hand over its context here. Sessionless callers keep
/// [`super::active_task_for_root`], which has no session to own anything.
pub fn active_task_for<'a>(
    rows: &'a [SearchResult],
    caller: &Caller<'_>,
    is_active: impl Fn(&SearchResult) -> bool,
) -> Option<&'a SearchResult> {
    let is_active = &is_active;
    let active = move || rows.iter().filter(move |r| is_active(r));
    let in_folder = |r: &SearchResult| {
        caller.folder.is_some_and(|folder| {
            gate::task_in_worktree(r, folder)
                || claim_of(r)
                    .and_then(|c| c.worktree)
                    .is_some_and(|w| crate::paths::same_location(&w, folder))
        })
    };
    // A subagent without a claim of its own works for its session: the
    // session's own claim comes before a sibling subagent's.
    let sessions_own = |r: &SearchResult| claim_of(r).is_some_and(|c| c.holder.agent_id.is_none());
    let prefer_agent = |tier: &dyn Fn(&SearchResult) -> bool| {
        latest(active().filter(|r| tier(r) && same_agent(r, caller)))
            .or_else(|| latest(active().filter(|r| tier(r) && sessions_own(r))))
            .or_else(|| latest(active().filter(|r| tier(r))))
    };
    // Tier 3 (#672 PR #631 P2-2): the folder fallback for a caller whose
    // session never received a handover — only claims nobody live-holds.
    let ended_in_folder = |r: &SearchResult| {
        in_folder(r)
            && claim_of(r).is_some_and(|c| {
                c.ended
                    .as_ref()
                    .is_some_and(|e| e.reason == claim::EndReason::SessionEnded)
            })
    };
    let held = |r: &SearchResult| claim::held_by(r, caller.session_id);
    prefer_agent(&|r| held(r) && in_folder(r))
        .or_else(|| prefer_agent(&held))
        .or_else(|| prefer_agent(&|r| own(r, caller) && in_folder(r)))
        .or_else(|| prefer_agent(&|r| own(r, caller)))
        .or_else(|| prefer_agent(&ended_in_folder))
}

/// Whether a call that names `named_id` as its task may work on it: only a
/// task the caller holds. Any other named task, such as one another session
/// holds, is refused, so the caller gets the resolver's own answer instead.
pub fn accepts_named(
    rows: &[SearchResult],
    caller: &Caller<'_>,
    is_active: impl Fn(&SearchResult) -> bool,
    named_id: &str,
) -> bool {
    let Some(named) = rows.iter().find(|r| r.id == named_id && is_active(r)) else {
        return false;
    };
    claim::held_by(named, caller.session_id)
        || active_task_for(rows, caller, &is_active).is_some_and(|row| row.id == named_id)
}

/// Whether a call by `caller`, which works on `row`, has a claim to renew or
/// to bring back: `seen_at` is due ([`claim::seen_at_due`]) on `row` or on a
/// task above it that the session holds, or a claim in that tree comes back
/// ([`returning`]). `allow_revive` is false on read paths (#672 PR #631
/// P2-6): a read must not resurrect a claim a successor start may be about to
/// take over. Lets a decider skip the locked write on almost every call.
pub fn renewal_due(
    rows: &[SearchResult],
    row: &SearchResult,
    caller: &Caller<'_>,
    now: i64,
    allow_revive: bool,
) -> bool {
    let session = caller.session_id;
    claim_of(row).is_some_and(|c| !c.legacy && c.holder.session_id == session)
        && (!leases_due(rows, &row.id, session, now).is_empty()
            || (allow_revive
                && !returning(rows, &row.id, session, now, false)
                    .rows
                    .is_empty()))
}

/// Whether `session` holds `row` and its `seen_at` is due.
fn lease_due(row: &SearchResult, session: &str, now: i64) -> bool {
    claim::held_by(row, session)
        && gate::task_status(row) == Status::InProgress
        && claim_of(row)
            .is_some_and(|c| !c.legacy && c.ended.is_none() && claim::seen_at_due(&c, now))
}

/// The claims a call that works on `task_id` renews: on that task and on
/// those above it, where `session` holds them and `seen_at` is due.
fn leases_due<'a>(
    rows: &'a [SearchResult],
    task_id: &str,
    session: &str,
    now: i64,
) -> Vec<&'a str> {
    let due: Vec<&SearchResult> = rows.iter().filter(|r| lease_due(r, session, now)).collect();
    let above = if due.iter().any(|r| r.id != task_id) {
        TaskTree::new(rows, now).held_above(session, task_id)
    } else {
        Vec::new()
    };
    due.into_iter()
        .filter(|r| r.id == task_id || above.iter().any(|a| a.id == r.id))
        .map(|r| r.id.as_str())
        .collect()
}

/// The task rows among `rows`, when `session` has a lease to renew. For the
/// snapshot, which drops the replaced and archived rows a task's tree may
/// need: taken before that, it saves a second listing.
pub(crate) fn rows_for_renewal(
    rows: &[SearchResult],
    session: &str,
    now: i64,
) -> Option<Vec<SearchResult>> {
    rows.iter()
        .any(|r| lease_due(r, session, now))
        .then(|| rows.iter().filter(|r| gate::is_task(r)).cloned().collect())
}

/// The holder's own call keeps its lease: renews `seen_at` at most once per
/// [`claim::SEEN_AT_REFRESH_SECS`], on `task_id` and on the tasks above it
/// that the session holds, so that nobody can take a parent as stale while
/// work on its subtask goes on. A claim its own session's end closed is
/// revived (the kernel's `ReviveOwnEnded`) with its tree ([`revive_tree`]),
/// unless another session has claimed the task since. Every decider that
/// resolved a task for a caller with a session calls this. Returns whether a
/// row was written. The caller holds no session lock and no `claim_lock`.
///
/// `rows` is the namespace's task rows, replaced ones included: a subtask can
/// name its parent by the id the parent had before.
///
/// `folder` binds the renewal to the claim's recorded folder (#672 PR #631
/// P2-9): naming another session's id from a different folder must not pin
/// or revive its claim there; `scope_of`'s worktree is the claim's folder,
/// and a claim with none recorded (or a call with no folder) is unbound. It
/// is checked on `task_id` only: a parent may be claimed in another worktree
/// than its subtask.
/// `allow_revive` is false on read paths (P2-6): reviving is a working
/// call's act, and a read must not resurrect a claim a successor start may
/// be about to take over. Revival is also time-bounded
/// ([`claim::revive_due`], P3-1).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn renew_seen_at(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    rows: &[SearchResult],
    task_id: &str,
    caller_session: &str,
    now: i64,
    folder: Option<&str>,
    allow_revive: bool,
) -> bool {
    if !claim::is_session(Some(caller_session)) {
        return false;
    }
    let Some(row) = rows.iter().find(|r| r.id == task_id) else {
        return false;
    };
    if !claim_of(row).is_some_and(|c| !c.legacy && c.holder.session_id == caller_session) {
        return false;
    }
    if let Some(folder) = folder.filter(|f| !f.is_empty()) {
        let (_, recorded) = claim::scope_of(row.payload.metadata.get("task"));
        let foreign = recorded
            .filter(|w| !w.is_empty())
            .is_some_and(|w| !crate::paths::same_location(&w, folder));
        if foreign {
            return false;
        }
    }
    let due = leases_due(rows, task_id, caller_session, now);
    let wrote = renew_leases(store, namespace, due, caller_session, now).await;
    // Also for a live claim: an earlier attempt may have left some out.
    if !allow_revive
        || returning(rows, task_id, caller_session, now, false)
            .rows
            .is_empty()
    {
        return wrote;
    }
    // A claim in progress can hold this lock for seconds, and a lookup must
    // not wait for it: the session's next call revives instead.
    let lock = super::session_claim_lock(namespace, caller_session);
    let Ok(_session_guard) = lock.try_lock() else {
        return wrote;
    };
    // Listed again under the lock: the session may have claimed another task
    // since the caller's rows were read.
    let Ok(rows) = super::task_rows(store, namespace).await else {
        return wrote;
    };
    let revival = revive_tree(store, namespace, task_id, caller_session, &rows, now, false).await;
    wrote | revival.wrote
}

/// The part of [`renew_seen_at`] a task tool needs once it has saved the row
/// of `task_id`, which has its own renewal: the claims `session` holds above
/// it. Brings nothing back. The caller holds no session lock and no
/// `claim_lock`.
pub(super) async fn renew_above(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    rows: &[SearchResult],
    task_id: &str,
    session: &str,
    now: i64,
) {
    let mut due = leases_due(rows, task_id, session, now);
    due.retain(|id| *id != task_id);
    renew_leases(store, namespace, due, session, now).await;
}

/// Renews `session`'s claims on the tasks `due`, one lock at a time. A failed
/// one is logged. Returns whether a row was written.
async fn renew_leases(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    due: Vec<&str>,
    session: &str,
    now: i64,
) -> bool {
    let mut wrote = false;
    for id in due {
        match renew_claim(store, namespace, id, session, now, Renewal::SeenAt).await {
            Ok(renewed) => wrote |= renewed,
            Err(e) => tracing::warn!("renewing the claim on {id} failed: {e}"),
        }
    }
    wrote
}

/// The claims [`revive_tree`] brings back, the topmost first.
pub(super) fn returning<'a>(
    rows: &'a [SearchResult],
    task_id: &str,
    session: &str,
    now: i64,
    any_age: bool,
) -> EndedClaims<'a> {
    let ended = |r: &SearchResult| {
        gate::task_status(r) == Status::InProgress
            && claim_of(r).is_some_and(|c| claim::may_revive(&c, session, now, any_age))
    };
    if !rows.iter().any(ended) {
        return EndedClaims::default();
    }
    TaskTree::new(rows, now).ended_around(session, task_id, any_age, super::one_task_tree())
}

/// What [`revive_tree`] did.
#[derive(Default)]
pub(crate) struct Revival {
    pub(crate) wrote: bool,
    /// Still ended because the store failed, `task_id` itself left out.
    pub(crate) not_restored: Vec<String>,
}

/// Brings back the claims `session`'s own end closed in the tree of
/// `task_id`, which it works on again: the topmost first, then those below.
/// None of them when the session works on another tree by now, and none that
/// another session has claimed since. A lookup brings back recent ones only;
/// a claim, at `any_age`. The caller holds `session`'s lock, under which it
/// listed `rows`, and no `claim_lock`.
pub(crate) async fn revive_tree(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    session: &str,
    rows: &[SearchResult],
    now: i64,
    any_age: bool,
) -> Revival {
    let mut revival = Revival::default();
    let renewal = Renewal::Revive { any_age };
    let returning = returning(rows, task_id, session, now, any_age);
    for (nth, row) in returning.rows.iter().enumerate() {
        match renew_claim(store, namespace, &row.id, session, now, renewal).await {
            Ok(revived) => revival.wrote |= revived,
            Err(e) => {
                tracing::warn!("reviving the claim on {} failed: {e}", row.id);
                // Without the top of the tree, a claim below would become the
                // focus and keep the session from taking the top back.
                let stop = nth == 0 && returning.with_top;
                let end = if stop { returning.rows.len() } else { nth + 1 };
                let failed = returning.rows[nth..end].iter();
                let others = failed.filter(|r| r.id != task_id);
                revival.not_restored.extend(others.map(|r| r.id.clone()));
                if stop {
                    break;
                }
            }
        }
    }
    revival
}

#[derive(Clone, Copy)]
enum Renewal {
    /// A live claim's `seen_at`.
    SeenAt,
    /// A claim the session's own end closed ([`claim::may_revive`]).
    Revive { any_age: bool },
}

/// One locked write of `session`'s claim on `task_id`, as `renewal` says.
/// False when the row, read again under its lock, does not need it (any more).
async fn renew_claim(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    task_id: &str,
    session: &str,
    now: i64,
    renewal: Renewal,
) -> Result<bool, String> {
    let lock = super::claim_lock(task_id);
    let _guard = lock.lock().await;
    let (mut task, vector) = super::load_task(store, namespace, task_id).await?;
    if task.status() != Status::InProgress {
        return Ok(false);
    }
    let held = task
        .payload
        .metadata
        .get("task")
        .and_then(claim::read_claim);
    let Some(mut c) = held.filter(|c| !c.legacy && c.holder.session_id == session) else {
        return Ok(false);
    };
    let at = chrono::DateTime::from_timestamp(now, 0)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(super::machine::timestamp);
    match renewal {
        Renewal::Revive { any_age } if claim::may_revive(&c, session, now, any_age) => {
            claim::revive(&mut c, &at)
        }
        Renewal::SeenAt if c.ended.is_none() && claim::seen_at_due(&c, now) => c.seen_at = Some(at),
        _ => return Ok(false),
    }
    claim::write_claim(super::task_obj_mut(&mut task.payload), &c, None);
    super::save_task(store, namespace, task_id, vector, task.payload).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formal_kernel::KernelClaimState;
    use crate::guard::testkit::StubEmbedder;
    use crate::task::tests::one_tree_per_session::{LimitConfig, LIMIT_OFF};
    use crate::task::{handle_task_claim, handle_task_update, session_claim_lock, task_rows};
    use crate::traits::{Embedder, MemoryPayload};
    use serde_json::{json, Value};

    const FOLDER: &str = "/repo/one";

    fn task(id: &str, session: Option<&str>, worktree: &str, updated: &str) -> SearchResult {
        let mut task = json!({
            "status": "in_progress",
            "worktree": worktree,
            "updated_at": updated,
        });
        if let Some(s) = session {
            task["session_id"] = json!(s);
        }
        SearchResult {
            id: id.to_string(),
            score: 0.0,
            payload: MemoryPayload {
                content: String::new(),
                user_id: String::new(),
                memory_type: "task".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "task": task }),
            },
            evidence: None,
        }
    }

    fn in_progress(r: &SearchResult) -> bool {
        gate::task_status(r) == crate::task::machine::Status::InProgress
    }

    fn resolve<'a>(rows: &'a [SearchResult], session: &str) -> Option<&'a SearchResult> {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        active_task_for(rows, &caller, in_progress)
    }

    #[test]
    fn two_sessions_in_one_folder_each_get_their_own() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-a")
        );
        assert_eq!(
            resolve(&rows, "ses-b").map(|r| r.id.as_str()),
            Some("task-b")
        );
    }

    #[test]
    fn the_callers_own_claim_elsewhere_beats_the_folders_task() {
        let rows = vec![
            task("task-a", Some("ses-a"), "/repo/two", "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-a")
        );
    }

    /// The resolver's first tier is the caller's own claim in its folder, so
    /// a subagent's claim there is primary even when the session's own claim
    /// elsewhere is newer: the handover's here-subset ranking agrees.
    #[test]
    fn a_subagents_claim_in_the_folder_outranks_the_sessions_own_claim_elsewhere() {
        let rows = vec![
            task(
                "task-elsewhere",
                Some("ses-a"),
                "/repo/two",
                "2026-01-02T00:00:00Z",
            ),
            claimed(
                "task-sub-here",
                "ses-a",
                Some("agent-1"),
                "2026-01-01T00:00:00Z",
            ),
        ];
        assert_eq!(
            resolve(&rows, "ses-a").map(|r| r.id.as_str()),
            Some("task-sub-here")
        );
    }

    /// A session that holds nothing gets no task, whoever holds the
    /// folder's tasks: after `/clear` the handover gives the new session its
    /// predecessor's claims, so nothing needs a guess.
    #[test]
    fn a_session_holding_nothing_gets_no_task() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-c", None, FOLDER, "2026-01-03T00:00:00Z"),
        ];
        assert!(resolve(&rows, "ses-new").is_none());
    }

    fn accepts(rows: &[SearchResult], session: &str, named: &str) -> bool {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: None,
        };
        accepts_named(rows, &caller, in_progress, named)
    }

    #[test]
    fn a_named_task_another_session_holds_is_refused_when_the_caller_holds_its_own() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-a", "task-b"));
    }

    #[test]
    fn a_named_task_is_refused_when_the_caller_holds_none() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-b", Some("ses-b"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-new", "task-b"));
        assert!(!accepts(&rows, "ses-new", "task-a"));
    }

    #[test]
    fn a_named_task_in_another_folder_held_by_another_session_is_refused() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-c", Some("ses-c"), "/repo/two", "2026-01-03T00:00:00Z"),
        ];
        assert!(!accepts(&rows, "ses-new", "task-c"));
    }

    #[test]
    fn a_named_task_the_caller_holds_is_accepted() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-b", Some("ses-a"), "/repo/two", "2026-01-01T00:00:00Z"),
        ];
        assert!(accepts(&rows, "ses-a", "task-a"));
        // Held by the caller in another folder, though the resolver picks task-a.
        assert!(accepts(&rows, "ses-a", "task-b"));
    }

    #[test]
    fn a_named_task_that_is_not_active_is_refused() {
        let rows = vec![task(
            "task-a",
            Some("ses-a"),
            FOLDER,
            "2026-01-01T00:00:00Z",
        )];
        assert!(!accepts(&rows, "ses-a", "task-missing"));
    }

    #[test]
    fn ties_go_to_the_latest_update_not_the_lowest_id() {
        let rows = vec![
            task("task-a", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
            task("task-b", Some("ses-a"), FOLDER, "2026-01-01T00:00:00Z"),
            task("task-c", Some("ses-a"), FOLDER, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(resolve(&rows, "ses-a").unwrap().id, "task-c");
    }

    #[test]
    fn nothing_in_the_folder_and_nothing_held_resolves_to_none() {
        let rows = vec![task(
            "task-a",
            Some("ses-a"),
            "/repo/two",
            "2026-01-01T00:00:00Z",
        )];
        assert!(resolve(&rows, "ses-new").is_none());
    }

    /// A row whose claim object names `agent` and was taken at `claimed_at`.
    fn claimed(id: &str, session: &str, agent: Option<&str>, claimed_at: &str) -> SearchResult {
        let mut row = task(id, Some(session), FOLDER, "2026-01-01T00:00:00Z");
        let c = Claim {
            holder: claim::Holder {
                session_id: session.into(),
                agent_id: agent.map(str::to_string),
            },
            worktree: Some(FOLDER.into()),
            branch: None,
            claimed_at: Some(claimed_at.into()),
            last_claimed_at: None,
            seen_at: Some(claimed_at.into()),
            ended: None,
            revived_at: None,
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        };
        let obj = row.payload.metadata["task"].as_object_mut().unwrap();
        claim::write_claim(obj, &c, None);
        row
    }

    fn resolve_as<'a>(
        rows: &'a [SearchResult],
        session: &str,
        agent: Option<&str>,
    ) -> Option<&'a str> {
        let caller = Caller {
            session_id: session,
            folder: Some(FOLDER),
            agent_id: agent,
        };
        active_task_for(rows, &caller, in_progress).map(|r| r.id.as_str())
    }

    #[test]
    fn a_subagent_prefers_its_own_claim_else_its_sessions() {
        let rows = vec![
            claimed("task-sub", "ses-a", Some("agent-1"), "2026-01-01T00:00:00Z"),
            claimed("task-main", "ses-a", None, "2026-01-02T00:00:00Z"),
            claimed(
                "task-sub-new",
                "ses-a",
                Some("agent-2"),
                "2026-01-03T00:00:00Z",
            ),
        ];
        assert_eq!(
            resolve_as(&rows, "ses-a", Some("agent-1")),
            Some("task-sub")
        );
        // The session's own calls prefer the claim no subagent holds.
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-main"));
        // A subagent without a claim of its own gets the session's own
        // claim, not a sibling subagent's newer one.
        assert_eq!(
            resolve_as(&rows, "ses-a", Some("agent-3")),
            Some("task-main")
        );
        // Only when the session holds nothing itself does it get the
        // latest of its subagents' claims.
        let subagents_only = vec![rows[0].clone(), rows[2].clone()];
        assert_eq!(
            resolve_as(&subagents_only, "ses-a", Some("agent-3")),
            Some("task-sub-new")
        );
    }

    #[test]
    fn ties_go_to_the_latest_claim() {
        let mut older_update = claimed("task-a", "ses-a", None, "2026-01-02T00:00:00Z");
        older_update.payload.metadata["task"]["updated_at"] = json!("2026-01-01T00:00:00Z");
        let mut newer_update = claimed("task-b", "ses-a", None, "2026-01-01T00:00:00Z");
        newer_update.payload.metadata["task"]["updated_at"] = json!("2026-01-05T00:00:00Z");
        let rows = vec![older_update, newer_update];
        // The later claim wins over the later update.
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-a"));
        // Same claim time: the later update, then the higher id.
        let rows = vec![
            claimed("task-c", "ses-a", None, "2026-01-02T00:00:00Z"),
            claimed("task-d", "ses-a", None, "2026-01-02T00:00:00Z"),
        ];
        assert_eq!(resolve_as(&rows, "ses-a", None), Some("task-d"));
    }

    /// A namespace of its own for each test: a lookup gives up when its
    /// session's lock is taken, and the tests share the session ids.
    fn own_ns() -> &'static str {
        Box::leak(format!("RenewNs{}", uuid::Uuid::new_v4().simple()).into_boxed_str())
    }

    async fn store_of(ns: &str, rows: Vec<SearchResult>) -> Arc<dyn VectorStore> {
        let dir = std::env::temp_dir().join(format!("ns-renew-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
        );
        store.init("global").await.unwrap();
        store.init(ns).await.unwrap();
        for row in rows {
            let vector = StubEmbedder.embed(&row.id).await.unwrap();
            store
                .upsert(ns, &row.id, vector, row.payload)
                .await
                .unwrap();
        }
        store
    }

    /// `row` with its claim closed by its session's own end.
    fn session_ended(mut row: SearchResult, at: &str) -> SearchResult {
        let mut c = claim_of(&row).unwrap();
        claim::end_claim(&mut c, claim::EndReason::SessionEnded, at, None, None);
        let obj = row.payload.metadata["task"].as_object_mut().unwrap();
        claim::write_claim(obj, &c, None);
        row
    }

    async fn renew_store(seen_at: &str, ended: bool) -> (Arc<dyn VectorStore>, &'static str) {
        let mut row = claimed("task-r", "ses-a", None, seen_at);
        if ended {
            row = session_ended(row, seen_at);
        }
        let ns = own_ns();
        (store_of(ns, vec![row]).await, ns)
    }

    /// [`renew_seen_at`] with the rows as they are stored now.
    async fn renew(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        id: &str,
        session: &str,
        now: i64,
        folder: Option<&str>,
        allow_revive: bool,
    ) -> bool {
        let rows = task_rows(store, ns).await.unwrap();
        renew_seen_at(store, ns, &rows, id, session, now, folder, allow_revive).await
    }

    async fn stored_claim(store: &Arc<dyn VectorStore>, ns: &str) -> Claim {
        let (_, p) = store.get(ns, "task-r").await.unwrap().unwrap();
        claim::read_claim(&p.metadata["task"]).unwrap()
    }

    fn iso(ts: i64) -> String {
        chrono::DateTime::from_timestamp(ts, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    #[tokio::test]
    async fn seen_at_renews_at_most_every_five_minutes() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 100), false).await;
        assert!(!renew(&store, ns, "task-r", "ses-a", now, None, true).await);
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now - 100)));

        let (store, ns) = renew_store(&iso(now - claim::SEEN_AT_REFRESH_SECS), false).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-b", now, None, true).await,
            "another session"
        );
        assert!(renew(&store, ns, "task-r", "ses-a", now, None, true).await);
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(iso(now)));
    }

    /// Clock rollback: a claim whose `seen_at` sits ahead of the daemon
    /// clock must not strand — `state` clamps the negative age to Live —
    /// until the stored stamp ages out. The holder's next call repairs
    /// the stamp to the daemon clock, after which the claim goes stale
    /// on the normal window and another session can take over. Repair
    /// is not revival: a future-dated `SessionEnded` is still refused.
    #[tokio::test]
    async fn a_future_seen_at_is_repaired_so_the_claim_can_go_stale() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now + 7200), false).await;
        assert!(
            renew(&store, ns, "task-r", "ses-a", now, None, true).await,
            "the holder's call repairs the future stamp"
        );
        let repaired = stored_claim(&store, ns).await;
        assert_eq!(
            repaired.seen_at,
            Some(iso(now)),
            "the stored stamp is the daemon clock, not the future one"
        );
        assert_eq!(
            claim::state(
                &repaired,
                Some(now),
                now + crate::task::gate::STALE_AFTER_SECS + 1,
            ),
            KernelClaimState::Stale,
            "after repair the claim goes stale on the normal window, so another session can take over"
        );

        let (store, ns) = renew_store(&iso(now + 7200), true).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-a", now, None, true).await,
            "a future-dated end is not revived by a renewal call"
        );
        assert!(
            stored_claim(&store, ns).await.ended.is_some(),
            "the future-dated end stands"
        );
    }

    #[tokio::test]
    async fn a_call_from_the_holder_revives_its_ended_claim() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(!renew(&store, ns, "task-r", "ses-b", now, None, true).await);
        assert!(stored_claim(&store, ns).await.ended.is_some());
        assert!(renew(&store, ns, "task-r", "ses-a", now, None, true).await);
        let c = stored_claim(&store, ns).await;
        assert!(c.ended.is_none(), "revived");
        assert_eq!(c.seen_at, Some(iso(now)));
        assert_eq!(c.claimed_at, Some(iso(now - 30)), "the claim time stays");
    }

    /// P3-1 + P2-6: revival is bounded in time and refused on read paths,
    /// even from the holder's own session id.
    #[tokio::test]
    async fn revival_is_bounded_and_refused_without_allow_revive() {
        let now = 1_800_000_000;
        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-a", now, None, false).await,
            "a read path must not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());

        let old_end = iso(now - claim::REVIVE_MAX_AGE_SECS - 1);
        let (store, ns) = renew_store(&old_end, true).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-a", now, None, true).await,
            "an end older than the bound does not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());
    }

    /// P2-9: naming the holder's id from another folder neither renews nor
    /// revives the claim recorded in this folder.
    #[tokio::test]
    async fn renewal_is_bound_to_the_claims_folder() {
        let now = 1_800_000_000;
        let seen = iso(now - claim::SEEN_AT_REFRESH_SECS);
        let (store, ns) = renew_store(&seen, false).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-a", now, Some("/repo/two"), true).await,
            "a foreign folder does not renew"
        );
        assert_eq!(stored_claim(&store, ns).await.seen_at, Some(seen.clone()));
        assert!(
            renew(&store, ns, "task-r", "ses-a", now, Some(FOLDER), true).await,
            "the claim's own folder renews"
        );

        let (store, ns) = renew_store(&iso(now - 30), true).await;
        assert!(
            !renew(&store, ns, "task-r", "ses-a", now, Some("/repo/two"), true).await,
            "a foreign folder does not revive"
        );
        assert!(stored_claim(&store, ns).await.ended.is_some());
    }

    /// P2-2: a session that received no handover still resolves its
    /// folder's ended predecessor task — never another window's live one.
    #[test]
    fn an_ended_predecessor_in_the_folder_resolves_but_a_live_one_does_not() {
        let mut ended = claimed("task-old", "ses-a", None, "2026-01-01T00:00:00Z");
        let obj = ended.payload.metadata["task"].as_object_mut().unwrap();
        let mut c = claim::read_claim(&Value::Object(obj.clone())).unwrap();
        let _ = claim::end_claim(
            &mut c,
            claim::EndReason::SessionEnded,
            "2026-01-01T00:01:00Z",
            None,
            None,
        );
        claim::write_claim(obj, &c, None);
        let rows = vec![ended];
        assert_eq!(resolve_as(&rows, "ses-new", None), Some("task-old"));
        let rows = vec![claimed("task-live", "ses-a", None, "2026-01-01T00:00:00Z")];
        assert_eq!(resolve_as(&rows, "ses-new", None), None);
    }

    fn below(mut row: SearchResult, parent: &str) -> SearchResult {
        row.payload.metadata["contained_by"] = json!([parent]);
        row
    }

    fn open(id: &str) -> SearchResult {
        let mut row = task(id, None, "", "2026-01-01T00:00:00Z");
        row.payload.metadata["task"]["status"] = json!("open");
        row
    }

    async fn tree_claim(store: &Arc<dyn VectorStore>, ns: &str, id: &str) -> Claim {
        let (_, p) = store.get(ns, id).await.unwrap().unwrap();
        claim::read_claim(&p.metadata["task"]).unwrap()
    }

    /// The tasks `session` holds by the stored rows, and its focuses.
    async fn held(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        session: &str,
        now: i64,
    ) -> (Vec<String>, Vec<String>) {
        let rows = task_rows(store, ns).await.unwrap();
        let tree = TaskTree::new(&rows, now);
        let ids = |rows: Vec<&SearchResult>| {
            let mut ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
            ids.sort();
            ids
        };
        (ids(tree.tasks_held_by(session)), ids(tree.focuses(session)))
    }

    async fn claim_task(store: &Arc<dyn VectorStore>, ns: &str, id: &str, session: &str) -> String {
        let args = json!({ "namespace": ns, "id": id, "session_id": session });
        handle_task_claim(args, store.clone()).await
    }

    /// `t-a`, `t-b` below it and `t-c` below that, claimed in this order by
    /// ses-a, whose end closed all three half a minute ago.
    fn ended_tree(now: i64) -> Vec<SearchResult> {
        let taken = |id: &str, agent, ago: i64| {
            session_ended(claimed(id, "ses-a", agent, &iso(now - ago)), &iso(now - 30))
        };
        vec![
            taken("t-a", None, 300),
            below(taken("t-b", None, 200), "t-a"),
            below(taken("t-c", Some("agent-1"), 100), "t-b"),
        ]
    }

    #[tokio::test]
    async fn work_on_a_subtask_keeps_its_parent_fresh() {
        let now = chrono::Utc::now().timestamp();
        let old = iso(now - 61 * 60);
        let rows = vec![
            claimed("t-a", "ses-a", None, &old),
            below(open("t-b"), "t-a"),
            below(claimed("t-c", "ses-a", None, &iso(now - 10)), "t-b"),
            claimed("t-x", "ses-a", None, &old),
        ];
        let ns = own_ns();
        let store = store_of(ns, rows).await;
        let caller = Caller {
            session_id: "ses-a",
            folder: Some(FOLDER),
            agent_id: None,
        };
        let rows = task_rows(&store, ns).await.unwrap();
        let row = active_task_for(&rows, &caller, in_progress).unwrap();
        assert_eq!(row.id, "t-c");
        assert!(renewal_due(&rows, row, &caller, now, true));
        let before = tree_claim(&store, ns, "t-c").await;
        assert!(renew(&store, ns, "t-c", "ses-a", now, Some(FOLDER), true).await);

        let parent = tree_claim(&store, ns, "t-a").await;
        assert_eq!(parent.seen_at, Some(iso(now)));
        assert_eq!(parent.claimed_at, Some(old.clone()));
        assert_eq!(parent.last_claimed_at, None, "not a claim made again");
        assert_eq!(tree_claim(&store, ns, "t-c").await, before, "was fresh");
        let other = tree_claim(&store, ns, "t-x").await;
        assert_eq!(other.seen_at, Some(old), "not above the subtask");
        assert!(
            !renew(&store, ns, "t-c", "ses-a", now + 60, None, true).await,
            "the parent is renewed as seldom as any task"
        );

        let refused = claim_task(&store, ns, "t-a", "ses-b").await;
        assert!(refused.contains("that claim is live"), "{refused}");
        let release = json!({ "namespace": ns, "id": "t-a", "session_id": "ses-b",
                              "status": "open" });
        let refused = handle_task_update(release, Arc::new(StubEmbedder), store.clone()).await;
        assert!(refused.contains("only the holder's session"), "{refused}");
        assert_eq!(
            held(&store, ns, "ses-a", now).await.0,
            ["t-a", "t-c", "t-x"]
        );
    }

    /// With every claim fresh, a lookup finds nothing to do before it reaches
    /// the store.
    #[test]
    fn a_fresh_tree_has_no_renewal_due() {
        let now = 1_800_000_000;
        let rows = vec![
            claimed("t-a", "ses-a", None, &iso(now - 100)),
            below(claimed("t-b", "ses-a", None, &iso(now - 50)), "t-a"),
        ];
        let caller = Caller {
            session_id: "ses-a",
            folder: Some(FOLDER),
            agent_id: None,
        };
        assert!(!renewal_due(&rows, &rows[1], &caller, now, true));
        assert!(renewal_due(&rows, &rows[1], &caller, now + 200, true));
    }

    #[tokio::test]
    async fn a_resumed_session_gets_its_whole_tree_back() {
        for by_claim in [false, true] {
            let now = chrono::Utc::now().timestamp();
            let mut rows = ended_tree(now);
            rows.push(session_ended(
                claimed("t-x", "ses-a", None, &iso(now - 400)),
                &iso(now - 30),
            ));
            let ns = own_ns();
            let store = store_of(ns, rows).await;
            if by_claim {
                let reply = claim_task(&store, ns, "t-c", "ses-a").await;
                assert!(reply.contains("already claimed by this session"), "{reply}");
            } else {
                assert!(renew(&store, ns, "t-c", "ses-a", now, Some(FOLDER), true).await);
            }
            let (tasks, focuses) = held(&store, ns, "ses-a", now).await;
            assert_eq!(tasks, ["t-a", "t-b", "t-c"], "by claim: {by_claim}");
            assert_eq!(focuses, ["t-a"], "by claim: {by_claim}");
            for (id, ago) in [("t-a", 300), ("t-b", 200)] {
                let c = tree_claim(&store, ns, id).await;
                assert!(c.revived_at.is_some(), "a late end must not end it: {id}");
                assert_eq!(c.claimed_at, Some(iso(now - ago)), "{id}");
                assert_eq!(c.last_claimed_at, None, "{id}");
            }
            let agent = tree_claim(&store, ns, "t-c").await.holder.agent_id;
            assert_eq!(agent.as_deref(), Some("agent-1"));
            let parent = claim_task(&store, ns, "t-a", "ses-a").await;
            assert!(
                parent.contains("already claimed by this session"),
                "{parent}"
            );
        }
    }

    #[tokio::test]
    async fn an_ended_claim_is_not_revived_beside_another_focus() {
        let now = 1_800_000_000;
        let mut rows = ended_tree(now);
        rows.push(claimed("t-x", "ses-a", None, &iso(now - 10)));
        let ns = own_ns();
        let store = store_of(ns, rows).await;
        let before = tree_claim(&store, ns, "t-c").await;
        assert!(!renew(&store, ns, "t-c", "ses-a", now, None, true).await);
        assert_eq!(held(&store, ns, "ses-a", now).await.0, ["t-x"]);
        assert_eq!(tree_claim(&store, ns, "t-c").await, before);

        let _limit = LimitConfig::new(LIMIT_OFF);
        assert!(renew(&store, ns, "t-c", "ses-a", now, None, true).await);
        let all = ["t-a", "t-b", "t-c", "t-x"];
        assert_eq!(held(&store, ns, "ses-a", now).await.0, all);
    }

    /// The lookup's rows can be older than a claim the session has made since.
    #[tokio::test]
    async fn a_revival_goes_by_the_claims_at_the_time_it_has_the_lock() {
        let now = 1_800_000_000;
        let ns = own_ns();
        let store = store_of(ns, ended_tree(now)).await;
        let rows = task_rows(&store, ns).await.unwrap();
        let since = claimed("t-x", "ses-a", None, &iso(now - 1));
        let vector = StubEmbedder.embed("t-x").await.unwrap();
        store
            .upsert(ns, "t-x", vector, since.payload)
            .await
            .unwrap();
        assert!(!renew_seen_at(&store, ns, &rows, "t-c", "ses-a", now, None, true).await);
        assert_eq!(held(&store, ns, "ses-a", now).await.0, ["t-x"]);
    }

    #[tokio::test]
    async fn a_part_of_the_tree_taken_by_another_session_stays_taken() {
        for (taken, focuses) in [("t-b", vec!["t-a"]), ("t-a", vec!["t-b"])] {
            let now = 1_800_000_000;
            let mut rows = ended_tree(now);
            let row = rows.iter_mut().find(|r| r.id == taken).unwrap();
            let mut c = claim_of(row).unwrap();
            let by = claim::Holder {
                session_id: "ses-b".into(),
                agent_id: None,
            };
            let reason = claim::EndReason::SessionEnded;
            claim::replace_holder(&mut c, by, &iso(now - 5), reason);
            let obj = row.payload.metadata["task"].as_object_mut().unwrap();
            claim::write_claim(obj, &c, None);
            let ns = own_ns();
            let store = store_of(ns, rows).await;

            assert!(renew(&store, ns, "t-c", "ses-a", now, None, true).await);
            assert_eq!(tree_claim(&store, ns, taken).await, c);
            let (tasks, found) = held(&store, ns, "ses-a", now).await;
            assert_eq!(tasks.len(), 2, "{tasks:?}");
            assert_eq!(found, focuses);
        }
    }

    #[tokio::test]
    async fn a_lookup_does_not_wait_for_a_claim_in_progress() {
        let now = 1_800_000_000;
        let ns = own_ns();
        let store = store_of(ns, ended_tree(now)).await;
        let claiming = session_claim_lock(ns, "ses-a").lock_owned().await;
        let lookup = renew(&store, ns, "t-c", "ses-a", now, None, true);
        let waited = std::time::Duration::from_secs(20);
        assert_eq!(tokio::time::timeout(waited, lookup).await, Ok(false));
        drop(claiming);
        assert!(renew(&store, ns, "t-c", "ses-a", now, None, true).await);
    }

    /// A task the session left when it ended and did not take up again does
    /// not hide the one it works on now, even if claimed later.
    #[tokio::test]
    async fn the_claim_a_session_holds_comes_before_one_its_end_closed() {
        let now = 1_800_000_000;
        let live = claimed("t-x", "ses-a", None, &iso(now - 61 * 60));
        let left = session_ended(
            claimed("t-y", "ses-a", None, &iso(now - 300)),
            &iso(now - 200),
        );
        let caller = Caller {
            session_id: "ses-a",
            folder: Some(FOLDER),
            agent_id: None,
        };
        let only_left = vec![left.clone()];
        let found = active_task_for(&only_left, &caller, in_progress).unwrap();
        assert_eq!(found.id, "t-y", "with nothing held, as before");

        let mut elsewhere = live.clone();
        let mut c = claim_of(&elsewhere).unwrap();
        c.worktree = Some("/repo/two".into());
        let obj = elsewhere.payload.metadata["task"].as_object_mut().unwrap();
        claim::write_claim(obj, &c, None);
        let rows = vec![elsewhere, left.clone()];
        let found = active_task_for(&rows, &caller, in_progress).unwrap();
        assert_eq!(found.id, "t-x", "also when claimed in another folder");

        let ns = own_ns();
        let store = store_of(ns, vec![live, left]).await;
        let rows = task_rows(&store, ns).await.unwrap();
        let row = active_task_for(&rows, &caller, in_progress).unwrap();
        assert_eq!(row.id, "t-x");
        assert!(renewal_due(&rows, row, &caller, now, true));
        assert!(renew(&store, ns, &row.id, "ses-a", now, Some(FOLDER), true).await);
        assert_eq!(
            tree_claim(&store, ns, "t-x").await.seen_at,
            Some(iso(now)),
            "the live claim does not go stale"
        );
        assert!(tree_claim(&store, ns, "t-y").await.ended.is_some());
    }

    /// [`ended_tree`] with the session's end a day back.
    fn day_old_tree(now: i64) -> Vec<SearchResult> {
        ended_tree(now - 86_400)
    }

    #[tokio::test]
    async fn a_claim_brings_the_tree_back_at_any_age_and_a_lookup_does_not() {
        let now = chrono::Utc::now().timestamp();
        let ns = own_ns();
        let store = store_of(ns, day_old_tree(now)).await;
        assert!(!renew(&store, ns, "t-c", "ses-a", now, None, true).await);
        assert!(held(&store, ns, "ses-a", now).await.0.is_empty());

        let reply = claim_task(&store, ns, "t-c", "ses-a").await;
        assert!(reply.contains("already claimed by this session"), "{reply}");
        assert!(!reply.contains("not_restored"), "{reply}");
        let (tasks, focuses) = held(&store, ns, "ses-a", now).await;
        assert_eq!(tasks, ["t-a", "t-b", "t-c"]);
        assert_eq!(focuses, ["t-a"]);
    }

    #[tokio::test]
    async fn a_claim_brings_back_nothing_taken_or_released_since() {
        let now = chrono::Utc::now().timestamp();
        let mut rows = day_old_tree(now);
        let mut parent = claim_of(&rows[0]).unwrap();
        let by = claim::Holder {
            session_id: "ses-b".into(),
            agent_id: None,
        };
        let ended = claim::EndReason::SessionEnded;
        claim::replace_holder(&mut parent, by, &iso(now - 60), ended);
        let mut released = claim_of(&rows[1]).unwrap();
        let reason = claim::EndReason::Released;
        claim::end_claim(&mut released, reason, &iso(now - 60), None, None);
        for (row, c) in rows.iter_mut().zip([&parent, &released]) {
            let obj = row.payload.metadata["task"].as_object_mut().unwrap();
            claim::write_claim(obj, c, None);
        }
        let ns = own_ns();
        let store = store_of(ns, rows).await;
        claim_task(&store, ns, "t-c", "ses-a").await;
        assert_eq!(held(&store, ns, "ses-a", now).await.0, ["t-c"]);
        assert_eq!(tree_claim(&store, ns, "t-a").await, parent);
        assert_eq!(tree_claim(&store, ns, "t-b").await, released);
    }
}
