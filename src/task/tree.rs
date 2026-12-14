//! What one session works on: a task, the subtasks below it, and the tasks
//! that block one of those.
//!
//! The tree is read from the namespace's task rows and nothing is stored. This
//! module is the only place that walks it, so a claim, a release, a completion
//! and the push gate cannot disagree about what belongs together.

use super::claim;
use super::gate;
use super::machine::Status;
use super::{blocked_by_of, task_parents, task_statuses, unfinished_blocked_by};
use crate::formal_kernel::{evaluate_focus_decision, KernelFocusDecision};
use crate::lexical::archived_flag;
use crate::traits::SearchResult;
use chrono::{DateTime, FixedOffset};
use std::collections::{HashMap, HashSet};

/// The claims that come back with a task ([`TaskTree::ended_around`]).
#[derive(Default)]
pub(crate) struct EndedClaims<'a> {
    pub(crate) rows: Vec<&'a SearchResult>,
    /// The first row is the top of the tree; otherwise the session holds the
    /// top already.
    pub(crate) with_top: bool,
}

pub(crate) struct TaskTree<'a> {
    rows: &'a [SearchResult],
    by_id: HashMap<&'a str, &'a SearchResult>,
    /// A replaced task's id to the id of the live task that replaced it.
    replaced_by: HashMap<&'a str, &'a str>,
    subtasks: HashMap<&'a str, Vec<&'a str>>,
    now: i64,
}

impl<'a> TaskTree<'a> {
    /// `rows` is the namespace's task rows; other rows are ignored.
    pub(crate) fn new(rows: &'a [SearchResult], now: i64) -> Self {
        let tasks = || rows.iter().filter(|r| gate::is_task(r));
        let replaced_by = tasks()
            .filter(|r| gate::is_retired(&r.payload.metadata, now))
            .filter_map(|r| {
                let live = gate::live_successor(&r.payload.metadata, rows, now)?;
                gate::is_task(live).then_some((r.id.as_str(), live.id.as_str()))
            })
            .collect();
        let mut tree = Self {
            rows,
            by_id: tasks().map(|r| (r.id.as_str(), r)).collect(),
            replaced_by,
            subtasks: HashMap::new(),
            now,
        };
        // A replaced task's own parents are history: its replacement has its own.
        for row in tasks().filter(|r| !tree.replaced_by.contains_key(r.id.as_str())) {
            for parent in task_parents(&row.payload) {
                let parent = tree.current(parent);
                tree.subtasks.entry(parent).or_default().push(&row.id);
            }
        }
        tree
    }

    /// The id that carries the work now: `id`, or the task that replaced it.
    pub(crate) fn current<'s>(&self, id: &'s str) -> &'s str
    where
        'a: 's,
    {
        self.replaced_by.get(id).copied().unwrap_or(id)
    }

    /// `root` and every task below it, nearest first, each one once. With
    /// `blockers`, also the tasks that block one of those, and theirs.
    fn walk<'s>(&'s self, root: &'s str, blockers: bool) -> Vec<&'s str> {
        self.walk_around(root, blockers, None)
    }

    /// [`Self::walk`] that does not enter `closed`, so a task reached only
    /// through it is not found.
    fn walk_around<'s>(
        &'s self,
        root: &'s str,
        blockers: bool,
        closed: Option<&'s str>,
    ) -> Vec<&'s str> {
        let root = self.current(root);
        let mut seen: HashSet<&str> = closed.into_iter().chain([root]).collect();
        let mut found = vec![root];
        let mut next = 0;
        while let Some(&id) = found.get(next) {
            next += 1;
            let below = self.subtasks.get(id).into_iter().flatten().copied();
            let blocking = self
                .by_id
                .get(id)
                .filter(|_| blockers)
                .map(|row| blocked_by_of(&row.payload))
                .unwrap_or_default();
            for step in below.chain(blocking) {
                let step = self.current(step);
                if seen.insert(step) {
                    found.push(step);
                }
            }
        }
        found
    }

    /// `id` is `root`, a subtask of it, or a blocker of one of those, at any
    /// depth.
    pub(crate) fn contains(&self, root: &str, id: &str) -> bool {
        self.walk(root, true).contains(&self.current(id))
    }

    /// `id` is `root` or a subtask of it, at any depth. A blocker is not one.
    pub(crate) fn is_at_or_below(&self, root: &str, id: &str) -> bool {
        self.walk(root, false).contains(&self.current(id))
    }

    /// `root` and its subtasks at any depth, nearest first, each one once. For
    /// a caller that asks [`Self::is_at_or_below`] about many tasks.
    pub(crate) fn at_or_below(&self, root: &str) -> Vec<&'a SearchResult> {
        self.walk(root, false)
            .into_iter()
            .filter_map(|id| self.by_id.get(id).copied())
            .collect()
    }

    /// Subtasks at any depth that still count as unfinished. Blockers are not
    /// subtasks. Nor is a task in a parent loop with `root`: each would wait
    /// for the other, and neither could be completed.
    pub(crate) fn unfinished_subtasks(&self, root: &str) -> Vec<&'a SearchResult> {
        self.walk(root, false)
            .into_iter()
            .skip(1)
            .filter_map(|id| self.by_id.get(id).copied())
            .filter(|r| {
                gate::task_status(r) != Status::Done
                    && !gate::is_retired(&r.payload.metadata, self.now)
                    && !archived_flag(&r.payload.metadata)
            })
            .filter(|r| !self.is_at_or_below(&r.id, root))
            .collect()
    }

    /// The task's own blockers that are not done, in `blocked_by` order: the
    /// ones that keep it out of the ready list. A missing one has no row, and
    /// a replaced one comes with the row of the task that replaced it.
    pub(crate) fn unfinished_blockers(&self, id: &str) -> Vec<(String, Option<&'a SearchResult>)> {
        let Some(row) = self.by_id.get(self.current(id)) else {
            return Vec::new();
        };
        if blocked_by_of(&row.payload).is_empty() {
            return Vec::new();
        }
        unfinished_blocked_by(&row.payload, &task_statuses(self.rows, self.now))
            .into_iter()
            .map(|dep| {
                let row = self.by_id.get(self.current(dep)).copied();
                (dep.to_string(), row)
            })
            .collect()
    }

    /// In progress, held by `session`, claim not ended. Age does not matter.
    /// A retired row is history and holds nothing, as in the push gate.
    pub(crate) fn tasks_held_by(&self, session: &str) -> Vec<&'a SearchResult> {
        self.rows
            .iter()
            .filter(|r| gate::is_task(r) && !gate::is_retired(&r.payload.metadata, self.now))
            .filter(|r| {
                claim::holding_session(r.payload.metadata.get("task")).as_deref() == Some(session)
            })
            .collect()
    }

    /// What `session` gives up with `root`, once it has let go of that: what
    /// it still holds in `root`'s tree, except what another of its focuses
    /// reaches without going through `root`, since the work that goes on
    /// needs that. Nothing if it holds `root` again.
    pub(crate) fn held_below(&self, root: &str, session: &str) -> Vec<&'a SearchResult> {
        let root = self.current(root);
        let mut held = self.tasks_held_by(session);
        if held.iter().any(|r| r.id == root) {
            return Vec::new();
        }
        // With `root` among them, the focuses are those from before the
        // release, also where a loop is decided by the claim times.
        let mut before = held.clone();
        before.extend(self.by_id.get(root));
        let focuses = self.focuses_among(before);
        let needed: HashSet<&str> = focuses
            .iter()
            .filter(|f| f.id != root)
            .flat_map(|f| self.walk_around(&f.id, true, Some(root)))
            .collect();
        let below = self.walk(root, true);
        held.retain(|r| below.contains(&r.id.as_str()) && !needed.contains(r.id.as_str()));
        held
    }

    /// Those of `ids` that `session` would have to give up to be left with
    /// one focus, the latest claim first. `ids` are claims it got back; its
    /// other claims stay, however many trees they are in.
    pub(crate) fn beside_focus(&self, session: &str, ids: &[&str]) -> Vec<&'a SearchResult> {
        let mut held = self.tasks_held_by(session);
        let mut extra = Vec::new();
        loop {
            let focuses = self.focuses_among(held.clone());
            let next = focuses.iter().rev().find(|f| ids.contains(&f.id.as_str()));
            let Some(&next) = next.filter(|_| focuses.len() > 1) else {
                return extra;
            };
            held.retain(|r| r.id != next.id);
            extra.push(next);
        }
    }

    /// The other tasks `session` holds that have `id` in their tree.
    pub(crate) fn held_above(&self, session: &str, id: &str) -> Vec<&'a SearchResult> {
        let mut held = self.tasks_held_by(session);
        held.retain(|r| r.id != id && self.contains(&r.id, id));
        held
    }

    /// The claims that come back when `session` works on `id`: those its own
    /// end closed in the tree that `id` is in, the topmost first. The top of
    /// that tree is the highest task above `id` that the session holds or
    /// gets back. `any_age` as in [`claim::may_revive`]. With `limit`, none
    /// that would put the session in a second tree.
    pub(crate) fn ended_around(
        &self,
        session: &str,
        id: &str,
        any_age: bool,
        limit: bool,
    ) -> EndedClaims<'a> {
        let ended: Vec<_> = self
            .rows
            .iter()
            .filter(|r| gate::is_task(r) && gate::task_status(r) == Status::InProgress)
            .filter(|r| !gate::is_retired(&r.payload.metadata, self.now))
            .filter(|r| {
                claim_of(r).is_some_and(|c| claim::may_revive(&c, session, self.now, any_age))
            })
            .collect();
        if ended.is_empty() {
            return EndedClaims::default();
        }
        let mut tops = self.tasks_held_by(session);
        let focuses = self.focuses_among(tops.clone());
        tops.extend(&ended);
        if !tops.iter().any(|r| r.id == id) {
            tops.extend(self.by_id.get(id));
        }
        let Some(top) = self.focuses_among(tops).into_iter().find(|top| {
            self.contains(&top.id, id) && !(limit && self.is_beside(&focuses, &top.id))
        }) else {
            return EndedClaims::default();
        };
        let below = self.walk(&top.id, true);
        let ended_one = |id: &&str| ended.iter().find(|r| r.id == *id).copied();
        let rows: Vec<_> = below.iter().filter_map(ended_one).collect();
        let with_top = rows.first().is_some_and(|r| r.id == top.id);
        EndedClaims { rows, with_top }
    }

    /// Of the claims `moving` from `old` to `new`, those that would put `new`
    /// in another tree beside its own work, and the task it works on. A claim
    /// that came from `old` before is not `new`'s own work, because an earlier
    /// attempt moved only some of them; the rest of its tree goes with it.
    pub(crate) fn left_behind(
        &self,
        new: &str,
        old: &str,
        moving: &[&'a SearchResult],
    ) -> Option<(&'a SearchResult, Vec<&'a str>)> {
        let held = self.tasks_held_by(new);
        let (came, own): (Vec<_>, Vec<_>) = held.into_iter().partition(|r| {
            claim_of(r)
                .and_then(|c| c.history.last().cloned())
                .is_some_and(|past| {
                    past.holder.session_id == old
                        && past.ended.reason == claim::EndReason::HandedOver
                })
        });
        let own = self.focuses_among(own);
        let mut joining = self.focuses_among([came.as_slice(), moving].concat());
        joining.retain(|top| !self.is_beside(&own, &top.id));
        let left: Vec<&str> = moving
            .iter()
            .filter(|r| !joining.iter().any(|top| self.contains(&top.id, &r.id)))
            .map(|r| r.id.as_str())
            .collect();
        let focus = own.first().copied()?;
        (!left.is_empty()).then_some((focus, left))
    }

    /// Whether a session with these `focuses` would be in one more tree with
    /// `id`: neither is in the other's tree.
    fn is_beside(&self, focuses: &[&SearchResult], id: &str) -> bool {
        !focuses.is_empty()
            && !focuses
                .iter()
                .any(|f| self.contains(&f.id, id) || self.contains(id, &f.id))
    }

    /// Held tasks that are in no other held task's tree, earliest claim first.
    /// Tasks in a loop are in each other's trees; the first one claimed stands
    /// for them, so a session that holds something always has a focus.
    pub(crate) fn focuses(&self, session: &str) -> Vec<&'a SearchResult> {
        self.focuses_among(self.tasks_held_by(session))
    }

    /// The focus of the session that has the claims `held`, as seen from `id`,
    /// one of them.
    pub(crate) fn focus_above(
        &self,
        held: Vec<&'a SearchResult>,
        id: &str,
    ) -> Option<&'a SearchResult> {
        self.focuses_among(held)
            .into_iter()
            .find(|f| self.contains(&f.id, id))
    }

    fn focuses_among(&self, mut held: Vec<&'a SearchResult>) -> Vec<&'a SearchResult> {
        // A claim without a readable time is from before times were recorded.
        held.sort_by_cached_key(|r| (claim_time(r), r.id.clone()));
        let trees: Vec<HashSet<&str>> = held
            .iter()
            .map(|r| self.walk(&r.id, true).into_iter().collect())
            .collect();
        let inside = |task: usize, tree: usize| trees[tree].contains(held[task].id.as_str());
        (0..held.len())
            .filter(|&task| {
                (0..held.len()).all(|other| {
                    other == task || !inside(task, other) || (inside(other, task) && task < other)
                })
            })
            .map(|task| held[task])
            .collect()
    }

    /// Whether `session` may claim `id`, and the tasks it is working on.
    pub(crate) fn focus_verdict(&self, session: Option<&str>, id: &str) -> FocusVerdict {
        let session = session.filter(|s| claim::is_session(Some(s)));
        let held = session.map(|s| self.tasks_held_by(s)).unwrap_or_default();
        let (holds_any, already_held) = (
            !held.is_empty(),
            held.iter().any(|r| r.id == self.current(id)),
        );
        let focuses = self.focuses_among(held);
        let decision = evaluate_focus_decision(
            session.is_some(),
            holds_any,
            already_held,
            focuses.iter().any(|f| self.contains(&f.id, id)),
        );
        FocusVerdict {
            decision,
            focuses: focuses
                .iter()
                .map(|r| (r.id.clone(), r.payload.content.clone()))
                .collect(),
        }
    }
}

fn claim_of(row: &SearchResult) -> Option<claim::Claim> {
    claim::read_claim(row.payload.metadata.get("task")?)
}

fn claim_time(row: &SearchResult) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(&claim_of(row)?.claimed_at?).ok()
}

pub(crate) struct FocusVerdict {
    pub(crate) decision: KernelFocusDecision,
    /// (id, title) of each focus, for the refusal.
    pub(crate) focuses: Vec<(String, String)>,
}

impl FocusVerdict {
    /// None when the claim may go ahead.
    pub(crate) fn refusal(&self) -> Option<String> {
        if self.decision != KernelFocusDecision::RefuseOutsideTree {
            return None;
        }
        let names: Vec<String> = self
            .focuses
            .iter()
            .map(|(id, title)| format!("'{title}' ({id})"))
            .collect();
        let (working_on, these) = match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => {
                (format!("{} and {last}", rest.join(", ")), "them")
            }
            _ => (names.concat(), "this one"),
        };
        Some(format!(
            "ERROR: this session is working on {working_on}. File the new work with \
             neurostrata_task_create and carry on. If this task cannot be finished without it, \
             list it in that task's blocked_by, then claim it. To change tasks, save a handoff \
             and release {these} first: neurostrata_task_update with status 'open' and a note \
             that says why."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryPayload;
    use serde_json::{json, Value};

    const NOW: i64 = 1_800_000_000;

    /// A task row titled `Title ID`. A session's claim starts at 10:00.
    fn row(
        id: &str,
        parents: &[&str],
        blocked_by: &[&str],
        status: &str,
        session: Option<&str>,
    ) -> SearchResult {
        let mut task = json!({ "status": status, "blocked_by": blocked_by });
        if let Some(s) = session {
            task["session_id"] = json!(s);
            task["claim"] = json!({
                "holder": { "session_id": s },
                "claimed_at": "2026-12-14T10:00:00Z",
                "seen_at": "2026-12-14T10:00:00Z",
            });
        }
        SearchResult {
            id: id.into(),
            score: 1.0,
            payload: MemoryPayload {
                content: format!("Title {id}"),
                user_id: "proj".into(),
                memory_type: "task".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({ "contained_by": parents, "task": task }),
            },
            evidence: None,
        }
    }

    fn claimed_at(mut row: SearchResult, at: &str) -> SearchResult {
        row.payload.metadata["task"]["claim"]["claimed_at"] = json!(at);
        row
    }

    fn with(mut row: SearchResult, key: &str, value: Value) -> SearchResult {
        row.payload.metadata[key] = value;
        row
    }

    fn replaced(row: SearchResult, by: &str) -> SearchResult {
        with(
            with(row, "valid_to", json!(NOW - 10)),
            "superseded_by",
            json!(by),
        )
    }

    fn ids(rows: &[&SearchResult]) -> Vec<String> {
        rows.iter().map(|r| r.id.clone()).collect()
    }

    #[test]
    fn a_tree_holds_subtasks_at_any_depth_and_their_blockers() {
        let mut rule = row("R", &["A"], &[], "open", None);
        rule.payload.memory_type = "rule".into();
        let rows = [
            row("A", &[], &[], "open", None),
            row("B", &["A"], &[], "open", None),
            row("C", &["B"], &["D"], "open", None),
            row("D", &[], &[], "open", None),
            row("D1", &["D"], &[], "open", None),
            row("E", &[], &[], "open", None),
            rule,
        ];
        let tree = TaskTree::new(&rows, NOW);
        for id in ["A", "B", "C", "D", "D1"] {
            assert!(tree.contains("A", id), "{id}");
        }
        assert!(!tree.contains("A", "E"));
        assert!(!tree.contains("A", "R"), "only tasks are subtasks");
        assert!(!tree.contains("B", "A"), "a parent is not below its child");
        assert_eq!(
            ids(&tree.unfinished_subtasks("A")),
            ["B", "C"],
            "a blocker is in the tree but is not a subtask"
        );
    }

    #[test]
    fn the_rows_at_or_below_a_task_come_nearest_first_and_once() {
        let rows = [
            row("B2", &["A"], &[], "open", None),
            row("B1", &["old"], &[], "done", None),
            row("C", &["B1", "B2"], &["D"], "open", None),
            replaced(row("old", &[], &[], "open", None), "A"),
            row("A", &["C"], &[], "open", None),
            row("D", &[], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        for id in ["A", "old"] {
            assert_eq!(ids(&tree.at_or_below(id)), ["A", "B2", "B1", "C"], "{id}");
        }
        assert!(tree.at_or_below("gone").is_empty());
    }

    #[test]
    fn being_blocked_by_the_focus_is_not_being_inside_it() {
        let rows = [
            row("A", &[], &[], "open", None),
            row("E", &[], &["A"], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert!(!tree.contains("A", "E"));
        assert!(tree.contains("E", "A"));
    }

    #[test]
    fn a_middle_task_that_is_open_or_done_does_not_cut_the_tree() {
        for status in ["open", "done"] {
            let rows = [
                row("A", &[], &[], "in_progress", Some("s")),
                row("B", &["A"], &[], status, None),
                row("C", &["B"], &[], "open", None),
            ];
            let tree = TaskTree::new(&rows, NOW);
            assert!(tree.contains("A", "C"), "{status}");
            assert!(
                ids(&tree.unfinished_subtasks("A")).contains(&"C".to_string()),
                "{status}"
            );
        }
    }

    #[test]
    fn the_focus_is_the_held_task_above_the_others() {
        let tasks = |held: &[&str]| {
            let of = |id: &str| held.contains(&id).then_some("s");
            let status = |id: &str| of(id).map_or("open", |_| "in_progress");
            vec![
                row("C", &["B"], &["D"], status("C"), of("C")),
                row("D", &[], &[], status("D"), of("D")),
                row("B", &["A"], &[], status("B"), of("B")),
                row("A", &[], &[], status("A"), of("A")),
                row("E", &[], &[], status("E"), of("E")),
                row("X", &[], &[], "in_progress", Some("other")),
            ]
        };
        let rows = tasks(&["A", "C", "D"]);
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.focuses("s")), ["A"]);

        let rows = tasks(&["B", "E"]);
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.focuses("s")), ["B", "E"]);

        let decision = |id: &str| tree.focus_verdict(Some("s"), id).decision;
        assert_eq!(decision("B"), KernelFocusDecision::AlreadyHeld);
        assert_eq!(decision("C"), KernelFocusDecision::InsideTree);
        assert_eq!(decision("D"), KernelFocusDecision::InsideTree);
        assert_eq!(decision("A"), KernelFocusDecision::RefuseOutsideTree);
        assert_eq!(
            tree.focus_verdict(Some("idle"), "A").decision,
            KernelFocusDecision::StartFocus
        );
        for nobody in [None, Some(""), Some("unknown")] {
            assert_eq!(
                tree.focus_verdict(nobody, "A").decision,
                KernelFocusDecision::NoSession
            );
        }
    }

    #[test]
    fn releasing_a_task_takes_what_is_held_below_it() {
        let of = |id: &str, parents: &[&str], blocked_by: &[&str], session: &str| {
            row(id, parents, blocked_by, "in_progress", Some(session))
        };
        let rows = [
            row("A", &[], &["D"], "open", None),
            row("B", &["A"], &[], "open", None),
            of("C", &["B"], &[], "s"),
            of("D", &[], &[], "s"),
            of("E", &["A"], &[], "other"),
            of("X", &[], &[], "s"),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.held_below("A", "s")), ["C", "D"]);
        assert_eq!(ids(&tree.held_below("A", "other")), ["E"]);
        assert!(tree.held_below("B", "nobody").is_empty());
        assert!(
            tree.held_below("C", "s").is_empty(),
            "a task the session holds again keeps its tree"
        );
    }

    #[test]
    fn releasing_a_subtask_that_waits_for_the_focus_keeps_the_focus() {
        let (first, second) = ("2026-12-14T09:00:00Z", "2026-12-14T11:00:00Z");
        let a = claimed_at(row("A", &[], &[], "in_progress", Some("s")), first);
        let b = claimed_at(row("B", &["A"], &["A"], "in_progress", Some("s")), second);
        let released = |mut row: SearchResult| {
            let task = row.payload.metadata["task"].as_object_mut().unwrap();
            claim::clear_holder(task, claim::EndReason::Released, second, None, true);
            task.insert("status".into(), json!("open"));
            row
        };
        let rows = [a.clone(), released(b.clone())];
        assert!(TaskTree::new(&rows, NOW).held_below("B", "s").is_empty());
        let rows = [released(a), b];
        assert_eq!(ids(&TaskTree::new(&rows, NOW).held_below("A", "s")), ["B"]);
    }

    #[test]
    fn a_claim_given_back_beside_a_focus_is_extra() {
        let held = |id: &str, parents: &[&str], at: &str| {
            claimed_at(row(id, parents, &[], "in_progress", Some("s")), at)
        };
        let (first, second) = ("2026-12-14T09:00:00Z", "2026-12-14T11:00:00Z");
        let rows = [
            held("A", &[], first),
            held("B", &["A"], first),
            held("X", &[], second),
        ];
        let extra = |rows: &[SearchResult], got_back: &[&str]| {
            ids(&TaskTree::new(rows, NOW).beside_focus("s", got_back))
        };
        assert_eq!(extra(&rows, &["A", "B"]), ["A", "B"], "the whole tree");
        assert_eq!(extra(&rows, &["B"]), Vec::<String>::new(), "still below A");
        assert_eq!(extra(&rows, &["X"]), ["X"]);
        assert_eq!(extra(&rows[..2], &["A"]), Vec::<String>::new());
        assert_eq!(
            extra(&rows, &["A", "B", "X"]),
            ["X"],
            "of two trees given back, the one claimed first stays"
        );
    }

    #[test]
    fn focuses_come_in_the_order_they_were_claimed() {
        let held = |id: &str| row(id, &[], &[], "in_progress", Some("s"));
        let mut legacy = held("old");
        legacy.payload.metadata["task"]
            .as_object_mut()
            .unwrap()
            .remove("claim");
        // 12:30 at +02:00 is 10:30 UTC, so it is earlier than 11:00 UTC.
        let rows = [
            claimed_at(held("late"), "2026-12-14T11:00:00Z"),
            claimed_at(held("early"), "2026-12-14T12:30:00+02:00"),
            legacy,
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(
            ids(&tree.focuses("s")),
            ["old", "early", "late"],
            "a claim from before claim times were recorded comes first"
        );
    }

    #[test]
    fn an_ended_or_done_claim_is_not_held() {
        let mut ended = row("ended", &[], &[], "in_progress", Some("s"));
        claim::clear_holder(
            ended.payload.metadata["task"].as_object_mut().unwrap(),
            claim::EndReason::SessionEnded,
            "2026-12-14T10:05:00Z",
            None,
            true,
        );
        let rows = [
            ended,
            row("done", &[], &[], "done", Some("s")),
            row("open", &[], &[], "open", Some("s")),
            replaced(row("old", &[], &[], "in_progress", Some("s")), "new"),
            row("new", &[], &[], "open", None),
            row("kept", &[], &[], "in_progress", Some("s")),
            with(
                row("put_away", &[], &[], "in_progress", Some("s")),
                "archived",
                json!(true),
            ),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(
            ids(&tree.tasks_held_by("s")),
            ["kept", "put_away"],
            "archiving a task does not release its claim"
        );
        assert_eq!(ids(&tree.focuses("s")), ["kept", "put_away"]);
    }

    #[test]
    fn an_old_claim_is_still_held() {
        let rows = [claimed_at(
            row("A", &[], &[], "in_progress", Some("s")),
            "2020-01-01T00:00:00Z",
        )];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.tasks_held_by("s")), ["A"]);
        assert!(tree.tasks_held_by("other").is_empty());
    }

    #[test]
    fn finished_retired_and_archived_subtasks_do_not_count_as_unfinished() {
        let rows = [
            row("A", &[], &[], "in_progress", Some("s")),
            row("open", &["A"], &[], "open", None),
            row("working", &["A"], &[], "in_progress", Some("other")),
            row("blocked", &["A"], &[], "blocked", None),
            row("done", &["A"], &[], "done", None),
            with(
                row("retired", &["A"], &[], "open", None),
                "valid_to",
                json!(NOW - 10),
            ),
            with(
                row("archived", &["A"], &[], "open", None),
                "archived",
                json!(true),
            ),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(
            ids(&tree.unfinished_subtasks("A")),
            ["open", "working", "blocked"]
        );
    }

    #[test]
    fn unfinished_blockers_are_the_ones_that_keep_a_task_unready() {
        let blockers = [
            row("open", &[], &[], "open", None),
            row("done", &[], &[], "done", None),
            with(
                row("retired", &[], &[], "open", None),
                "valid_to",
                json!(NOW - 10),
            ),
            replaced(row("old", &[], &[], "open", None), "new"),
            row("new", &[], &[], "in_progress", None),
        ];
        let unfinished = |blocked_by: &[&str]| {
            let mut rows = blockers.to_vec();
            rows.push(row("T", &[], blocked_by, "open", None));
            let tree = TaskTree::new(&rows, NOW);
            let found: Vec<(String, Option<String>)> = tree
                .unfinished_blockers("T")
                .into_iter()
                .map(|(id, row)| (id, row.map(|r| r.id.clone())))
                .collect();
            let ready = crate::task::is_ready(
                "T",
                &rows.last().unwrap().payload,
                &task_statuses(&rows, NOW),
                &HashSet::new(),
            );
            assert_eq!(found.is_empty(), ready, "{blocked_by:?}");
            found
        };
        let some = |id: &str| Some(id.to_string());
        assert_eq!(unfinished(&[]), []);
        assert_eq!(unfinished(&["open"]), [("open".into(), some("open"))]);
        assert_eq!(unfinished(&["gone"]), [("gone".into(), None)]);
        assert_eq!(unfinished(&["done"]), []);
        assert_eq!(unfinished(&["retired"]), []);
        assert_eq!(
            unfinished(&["old"]),
            [("old".into(), some("new"))],
            "a replaced blocker comes with the task that carries the work now"
        );
        assert_eq!(
            unfinished(&["gone", "done", "open"]),
            [("gone".into(), None), ("open".into(), some("open"))]
        );
    }

    #[test]
    fn a_replaced_parent_keeps_its_subtasks() {
        let rows = [
            replaced(row("A", &[], &[], "in_progress", Some("s")), "A2"),
            row("A2", &[], &[], "in_progress", Some("s")),
            row("B", &["A"], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert!(tree.contains("A2", "B"));
        assert!(tree.contains("A", "B"));
        assert_eq!(ids(&tree.unfinished_subtasks("A2")), ["B"]);
        assert_eq!(ids(&tree.focuses("s")), ["A2"], "the old copy is history");
        assert_eq!(
            tree.focus_verdict(Some("s"), "A").decision,
            KernelFocusDecision::AlreadyHeld
        );
    }

    #[test]
    fn the_tree_goes_through_a_replaced_blocker() {
        let rows = [
            row("A", &[], &["D"], "open", None),
            replaced(row("D", &[], &[], "open", None), "D2"),
            row("D2", &[], &[], "open", None),
            row("below", &["D2"], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        for id in ["D", "D2", "below"] {
            assert!(tree.contains("A", id), "{id}");
        }
    }

    #[test]
    fn a_parent_replaced_twice_keeps_its_subtasks() {
        let rows = [
            replaced(row("A", &[], &[], "open", None), "A2"),
            replaced(row("A2", &[], &[], "open", None), "A3"),
            row("A3", &[], &[], "in_progress", Some("s")),
            row("B", &["A"], &[], "open", None),
            row("C", &["A2"], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        for root in ["A", "A2", "A3"] {
            assert_eq!(ids(&tree.unfinished_subtasks(root)), ["B", "C"], "{root}");
            assert!(tree.contains(root, "A3"), "{root}");
        }
        assert_eq!(
            tree.focus_verdict(Some("s"), "B").decision,
            KernelFocusDecision::InsideTree
        );
    }

    /// Rows that replace each other in a loop have no live task between them.
    /// They stay as they are, and nothing follows the loop.
    #[test]
    fn a_replacement_loop_ends_with_one_answer() {
        let a = replaced(row("A", &[], &[], "in_progress", Some("s")), "A2");
        let a2 = replaced(row("A2", &[], &[], "in_progress", Some("s")), "A");
        let b = row("B", &["A"], &[], "open", None);
        for rows in [[a.clone(), a2.clone(), b.clone()], [b, a2, a]] {
            let tree = TaskTree::new(&rows, NOW);
            assert!(tree.contains("A", "B"));
            assert!(!tree.contains("A2", "B"));
            assert_eq!(ids(&tree.unfinished_subtasks("A")), ["B"]);
            assert!(tree.focuses("s").is_empty(), "both copies are history");
        }
    }

    #[test]
    fn tasks_in_a_parent_loop_do_not_wait_for_each_other() {
        let rows = [
            row("A", &["B"], &[], "open", None),
            row("B", &["A"], &[], "in_progress", Some("s")),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert!(tree.unfinished_subtasks("A").is_empty());
        assert!(tree.unfinished_subtasks("B").is_empty());

        let [a, b] = rows;
        let rows = [a, b, row("C", &["B"], &[], "open", None)];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.unfinished_subtasks("A")), ["C"]);
        assert_eq!(ids(&tree.unfinished_subtasks("B")), ["C"]);
    }

    #[test]
    fn a_replaced_subtask_is_where_its_replacement_says() {
        let rows = [
            row("A", &[], &[], "open", None),
            row("Z", &[], &[], "open", None),
            replaced(row("B", &["A"], &[], "open", None), "B2"),
            row("B2", &["Z"], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert!(tree.contains("Z", "B2"));
        assert!(!tree.contains("A", "B2"));
    }

    #[test]
    fn loops_and_two_parents_end_and_give_one_answer() {
        let held = |id: &str, parents: &[&str], blocked_by: &[&str], at: &str| {
            claimed_at(row(id, parents, blocked_by, "in_progress", Some("s")), at)
        };
        let (first, second) = ("2026-12-14T09:00:00Z", "2026-12-14T11:00:00Z");

        // Two tasks that are each other's parent, then two that block each
        // other. Neither the row order nor the id decides.
        let loops = [
            [
                held("A", &["B"], &[], second),
                held("B", &["A"], &[], first),
            ],
            [
                held("A", &[], &["B"], second),
                held("B", &[], &["A"], first),
            ],
        ];
        for [a, b] in loops {
            for rows in [[a.clone(), b.clone()], [b, a]] {
                let tree = TaskTree::new(&rows, NOW);
                assert!(tree.contains("A", "B") && tree.contains("B", "A"));
                assert_eq!(ids(&tree.focuses("s")), ["B"]);
            }
        }

        // Claimed at the same moment, the id decides.
        let rows = [held("B", &["A"], &[], first), held("A", &["B"], &[], first)];
        assert_eq!(ids(&TaskTree::new(&rows, NOW).focuses("s")), ["A"]);

        // A held task above a loop is the only focus, however late its claim.
        let rows = [
            held("A", &["B", "TOP"], &[], first),
            held("B", &["A"], &[], first),
            held("TOP", &[], &[], second),
        ];
        assert_eq!(ids(&TaskTree::new(&rows, NOW).focuses("s")), ["TOP"]);

        // A task that is its own parent and its own blocker.
        let rows = [held("A", &["A"], &["A"], first)];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(ids(&tree.focuses("s")), ["A"]);
        assert!(tree.unfinished_subtasks("A").is_empty());

        let rows = [
            row("P", &[], &[], "open", None),
            row("Q", &[], &[], "open", None),
            row("T", &["P", "Q"], &[], "open", None),
        ];
        let tree = TaskTree::new(&rows, NOW);
        assert!(tree.contains("P", "T") && tree.contains("Q", "T"));
        assert!(!tree.contains("P", "Q"));
    }

    #[test]
    fn the_refusal_names_every_focus_and_what_to_do() {
        let held = |id: &str, title: &str| {
            let mut held = row(id, &[], &[], "in_progress", Some("s"));
            held.payload.content = title.into();
            held
        };
        let rows = [held("a-1", "A"), row("e-1", &[], &[], "open", None)];
        let tree = TaskTree::new(&rows, NOW);
        assert_eq!(
            tree.focus_verdict(Some("s"), "e-1").refusal().unwrap(),
            "ERROR: this session is working on 'A' (a-1). File the new work with \
             neurostrata_task_create and carry on. If this task cannot be finished without it, \
             list it in that task's blocked_by, then claim it. To change tasks, save a handoff \
             and release this one first: neurostrata_task_update with status 'open' and a note \
             that says why."
        );
        for allowed in [
            tree.focus_verdict(Some("s"), "a-1"),
            tree.focus_verdict(Some("idle"), "e-1"),
            tree.focus_verdict(None, "e-1"),
        ] {
            assert_eq!(allowed.refusal(), None);
        }

        let two = [
            held("a-1", "A"),
            held("b-1", "B"),
            row("e-1", &[], &[], "open", None),
        ];
        assert_eq!(
            TaskTree::new(&two, NOW)
                .focus_verdict(Some("s"), "e-1")
                .refusal()
                .unwrap(),
            "ERROR: this session is working on 'A' (a-1) and 'B' (b-1). File the new work with \
             neurostrata_task_create and carry on. If this task cannot be finished without it, \
             list it in that task's blocked_by, then claim it. To change tasks, save a handoff \
             and release them first: neurostrata_task_update with status 'open' and a note \
             that says why."
        );

        let three = [held("a-1", "A"), held("b-1", "B"), held("c-1", "C")];
        let refusal = TaskTree::new(&three, NOW)
            .focus_verdict(Some("s"), "e-1")
            .refusal()
            .unwrap();
        assert!(
            refusal.contains("working on 'A' (a-1), 'B' (b-1) and 'C' (c-1). File"),
            "{refusal}"
        );
    }
}
