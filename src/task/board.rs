//! A project's tasks as one read-only page for its user, and as text.
//!
//! The board is computed from the task rows and nothing is stored, so it
//! cannot disagree with them. Titles and questions are the only free text on
//! it; sessions, agents, assignees, branches and worktrees stay out.

use super::claim;
use super::gate;
use super::machine::Status;
use super::tree::TaskTree;
use super::{
    committed_follow_ups, follow_up_is_staged, history_entry_time, is_link_note, is_ready,
    priority_of, stamp_time, task_parents, task_statuses, unfinished_blocked_by, upstream_number,
    PrState, Upstream,
};
use crate::formal_kernel::KernelClaimState;
use crate::lexical::archived_flag;
use crate::rdf::taxonomy::is_public_access_policy;
use crate::traits::SearchResult;
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

const DONE_SHOWN_SECS: i64 = 7 * 24 * 60 * 60;
/// A subtask filed together with its parent, or right after the claim, is
/// part of the work as it was started.
const ADDED_AFTER_SECS: i64 = 60;
/// Blocked starts closed above this many rows.
const BLOCKED_OPEN_MAX: usize = 8;
const TEXT_TITLE_CHARS: usize = 60;
const RESTRICTED: &str = "a task with restricted access";
const MISSING: &str = "a task that no longer exists";
const NO_QUESTION: &str = "Nothing waits for you.";
const NO_WORK: &str = "Nothing is being worked on.";
const PAGE: &str = include_str!("board.html");

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Board {
    pub(crate) namespace: String,
    pub(crate) needs_you: Vec<Question>,
    pub(crate) working: Vec<Card>,
    pub(crate) blocked: Vec<Card>,
    pub(crate) open: Vec<Card>,
    pub(crate) done: Vec<Card>,
    /// Restricted tasks, which are counted and not shown.
    pub(crate) hidden: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Question {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) question: String,
    pub(crate) asked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Card {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) priority: i64,
    pub(crate) state: CardState,
    /// Title of the parent, when the parent is not shown above this card.
    pub(crate) part_of: Option<String>,
    pub(crate) waits_for: Vec<String>,
    /// For a subtask, only when another session holds it than the card above.
    pub(crate) hold: Hold,
    /// When a subtask came in after the work had started.
    pub(crate) added_at: Option<i64>,
    /// Not set on a subtask: its card lists what is done without the time.
    pub(crate) done_at: Option<i64>,
    pub(crate) upstream: Option<Upstream>,
    pub(crate) labels: Vec<String>,
    /// Every subtask at any depth, in one list.
    pub(crate) subtasks: Vec<Card>,
}

/// In the order in which subtasks are listed: the next steps at the end.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CardState {
    Done,
    Working,
    Blocked,
    Next,
    Waiting,
}

impl CardState {
    fn word(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Next => "next",
            Self::Waiting => "waiting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Hold {
    None,
    Held { seen_at: Option<i64>, stale: bool },
    Ended,
}

/// The board of `rows`, the task rows of `namespace`.
pub(crate) fn build(namespace: &str, rows: &[SearchResult], now: i64) -> Board {
    let tasks = Tasks::new(rows, now);
    let (mut shown, restricted): (Vec<_>, Vec<_>) = rows
        .iter()
        .filter(|r| tasks.is_current(r))
        .partition(|r| is_public_access_policy(&r.payload.metadata));
    shown.sort_by_cached_key(|r| order(r));
    let shown_ids: HashSet<&str> = shown.iter().map(|r| r.id.as_str()).collect();

    let mut placed: HashSet<&str> = HashSet::new();
    let mut working = Vec::new();
    for top in tasks.tops(&shown) {
        let mut below: Vec<&SearchResult> = top
            .tree
            .iter()
            .copied()
            .filter(|r| r.id != top.row.id && shown_ids.contains(r.id.as_str()))
            .filter(|r| placed.insert(&r.id))
            .collect();
        below.sort_by_cached_key(|r| (tasks.state(r) as u8, order(r)));
        let mut card = tasks.card(top.row, None);
        card.subtasks = below.iter().map(|r| tasks.card(r, Some(&top))).collect();
        working.push(card);
    }

    let rest = |status: Status| {
        let cards = shown
            .iter()
            .filter(|r| gate::task_status(r) == status && !placed.contains(r.id.as_str()))
            .map(|r| tasks.card(r, None));
        let mut cards: Vec<Card> = cards.collect();
        // What can be started comes before what waits.
        cards.sort_by_key(|c| c.state as u8);
        cards
    };
    let mut done = finished(&tasks, &shown, now);
    done.sort_by_key(|c| Reverse(c.done_at));
    Board {
        namespace: namespace.to_string(),
        needs_you: shown.iter().filter_map(|r| question_of(r)).collect(),
        working,
        blocked: rest(Status::Blocked),
        open: rest(Status::Open),
        done,
        hidden: restricted.len(),
    }
}

/// Done tasks of the last days, also those listed in a card under Working, and
/// older ones whose PR is not through.
fn finished(tasks: &Tasks, shown: &[&SearchResult], now: i64) -> Vec<Card> {
    shown
        .iter()
        .filter(|r| gate::task_status(r) == Status::Done)
        .filter(|r| done_lately(done_at(r), now) || pr_is_pending(r))
        .map(|r| tasks.card(r, None))
        .collect()
}

fn done_lately(done_at: Option<i64>, now: i64) -> bool {
    done_at.is_some_and(|at| now.saturating_sub(at) <= DONE_SHOWN_SECS)
}

/// Whether the task's PR is still open, or is merged and not installed yet.
fn pr_is_pending(row: &SearchResult) -> bool {
    upstream_of(row).is_some_and(|u| match u.pr_state {
        Some(PrState::Draft | PrState::Open) => true,
        Some(PrState::Merged) => u.installed != Some(true),
        Some(PrState::Closed) | None => false,
    })
}

fn done_heading(done: &[Card], now: i64) -> &'static str {
    if done.iter().all(|c| done_lately(c.done_at, now)) {
        "Done, last 7 days"
    } else {
        "Done"
    }
}

fn upstream_of(row: &SearchResult) -> Option<Upstream> {
    Upstream::read(task_of(row)?.get("upstream")?)
}

/// What the rows say about each other.
struct Tasks<'a> {
    tree: TaskTree<'a>,
    by_id: HashMap<&'a str, &'a SearchResult>,
    statuses: HashMap<String, Status>,
    committed: HashSet<String>,
    now: i64,
}

/// A task in progress with its subtasks at any depth.
struct Top<'a> {
    row: &'a SearchResult,
    /// Nearest first, beginning with `row`.
    tree: Vec<&'a SearchResult>,
    ids: HashSet<&'a str>,
}

impl<'a> Tasks<'a> {
    fn new(rows: &'a [SearchResult], now: i64) -> Self {
        Self {
            tree: TaskTree::new(rows, now),
            by_id: rows
                .iter()
                .filter(|r| gate::is_task(r))
                .map(|r| (r.id.as_str(), r))
                .collect(),
            statuses: task_statuses(rows, now),
            committed: committed_follow_ups(rows),
            now,
        }
    }

    /// A task, and neither history nor the follow-up of a completion that has
    /// not been saved.
    fn is_current(&self, row: &SearchResult) -> bool {
        gate::is_task(row)
            && !gate::is_retired(&row.payload.metadata, self.now)
            && !archived_flag(&row.payload.metadata)
            && (!follow_up_is_staged(&row.payload) || self.committed.contains(&row.id))
    }

    /// The tasks that get a card under Working, in its order: each session's
    /// focuses, what is in progress without a session, and what a session
    /// holds only because its focus is blocked by it. One that is below
    /// another is shown there. Of those in a parent loop, the first stands
    /// for all.
    ///
    /// Current work comes first: a card is live when any task held in it is,
    /// since another session can work on a subtask of a stale one.
    fn tops(&self, shown: &[&'a SearchResult]) -> Vec<Top<'a>> {
        let in_progress = || {
            shown
                .iter()
                .copied()
                .filter(|r| gate::task_status(r) == Status::InProgress)
        };
        let sessions: BTreeSet<String> = in_progress()
            .filter_map(|r| claim::holding_session(task_of(r)))
            .collect();
        let focuses: HashSet<&str> = sessions
            .iter()
            .flat_map(|s| self.tree.focuses(s))
            .map(|r| r.id.as_str())
            .collect();
        let (focused, others): (Vec<_>, Vec<_>) =
            in_progress().partition(|r| focuses.contains(r.id.as_str()));
        let mut found: Vec<Top> = focused
            .into_iter()
            .chain(others)
            .map(|row| {
                let tree = self.tree.at_or_below(&row.id);
                let ids = tree.iter().map(|r| r.id.as_str()).collect();
                Top { row, tree, ids }
            })
            .collect();
        let live: Vec<&str> = found
            .iter()
            .filter(|t| matches!(self.hold(t.row), Hold::Held { stale: false, .. }))
            .map(|t| t.row.id.as_str())
            .collect();
        let below = |top: usize, task: usize| found[top].ids.contains(found[task].row.id.as_str());
        let is_top: Vec<bool> = (0..found.len())
            .map(|task| {
                (0..found.len()).all(|other| {
                    other == task || !below(other, task) || (below(task, other) && task < other)
                })
            })
            .collect();
        let mut is_top = is_top.into_iter();
        found.retain(|_| is_top.next() == Some(true));
        found.sort_by_cached_key(|top| {
            let rank = if live.iter().any(|id| top.ids.contains(id)) {
                0
            } else if self.hold(top.row) != Hold::Ended {
                1
            } else {
                2
            };
            (rank, order(top.row))
        });
        found
    }

    /// `above` is the task whose card lists this one, if any.
    fn card(&self, row: &SearchResult, above: Option<&Top>) -> Card {
        let state = self.state(row);
        let session = |r: &SearchResult| claim::holding_session(task_of(r));
        let held_with_card = above.is_some_and(|top| session(top.row) == session(row));
        Card {
            id: row.id.clone(),
            title: clean(&row.payload.content),
            priority: priority_of(&row.payload),
            state,
            part_of: self.part_of(row, above.map(|top| top.row)),
            waits_for: match state {
                CardState::Blocked | CardState::Waiting => self.waits_for(row),
                _ => Vec::new(),
            },
            hold: match state {
                CardState::Working if !held_with_card => self.hold(row),
                _ => Hold::None,
            },
            added_at: above.and_then(|top| self.added_at(row, top)),
            done_at: match (state, above) {
                (CardState::Done, None) => done_at(row),
                _ => None,
            },
            upstream: upstream_of(row),
            labels: labels_of(row),
            subtasks: Vec::new(),
        }
    }

    fn state(&self, row: &SearchResult) -> CardState {
        match gate::task_status(row) {
            Status::Done => CardState::Done,
            Status::InProgress => CardState::Working,
            Status::Blocked => CardState::Blocked,
            Status::Open if is_ready(&row.id, &row.payload, &self.statuses, &self.committed) => {
                CardState::Next
            }
            Status::Open => CardState::Waiting,
        }
    }

    fn part_of(&self, row: &SearchResult, above: Option<&SearchResult>) -> Option<String> {
        let parents: Vec<&str> = task_parents(&row.payload)
            .into_iter()
            .map(|id| self.tree.current(id))
            .collect();
        if above.is_some_and(|top| parents.contains(&top.id.as_str())) {
            return None;
        }
        parents
            .into_iter()
            .filter(|id| *id != row.id)
            .filter_map(|id| self.by_id.get(id))
            .find(|r| is_public_access_policy(&r.payload.metadata))
            .map(|r| clean(&r.payload.content))
    }

    fn waits_for(&self, row: &SearchResult) -> Vec<String> {
        unfinished_blocked_by(&row.payload, &self.statuses)
            .into_iter()
            .map(|id| match self.by_id.get(self.tree.current(id)) {
                None => MISSING.to_string(),
                Some(r) if !is_public_access_policy(&r.payload.metadata) => RESTRICTED.to_string(),
                Some(r) => clean(&r.payload.content),
            })
            .collect()
    }

    /// Who holds a task in progress.
    fn hold(&self, row: &SearchResult) -> Hold {
        let task = task_of(row);
        if claim::holding_session(task).is_none() {
            return Hold::Ended;
        }
        let claim = task.and_then(claim::read_claim);
        let updated_at = claim::updated_at_of(task, self.now);
        Hold::Held {
            seen_at: claim::last_sign(claim.as_ref(), updated_at),
            stale: claim::liveness(claim.as_ref(), updated_at, self.now) != KernelClaimState::Live,
        }
    }

    /// When `row` came into the tree of `top`, if that was after the work on
    /// `top` had started. A move from one parent in the tree to another is not
    /// coming in.
    fn added_at(&self, row: &SearchResult, top: &Top) -> Option<i64> {
        let claim = task_of(top.row).and_then(claim::read_claim)?;
        let started = claim::held_since(&claim).filter(|_| claim.ended.is_none())?;
        let inside = |id: &str| top.ids.contains(self.tree.current(id));
        let moved_in = history(row).rev().find(|entry| {
            let note = entry.get("note").and_then(Value::as_str).unwrap_or("");
            is_link_note(note)
                && note
                    .strip_prefix("parent: ")
                    .and_then(|n| n.split_once(" -> "))
                    .is_some_and(|(old, new)| inside(new) && !old.split(", ").any(inside))
        });
        let moved_in = moved_in.and_then(history_entry_time).map(|t| t.timestamp());
        let came = created_at(row).max(moved_in)?;
        (came.saturating_sub(started) > ADDED_AFTER_SECS).then_some(came)
    }
}

fn task_of(row: &SearchResult) -> Option<&Value> {
    row.payload.metadata.get("task")
}

fn history(row: &SearchResult) -> impl DoubleEndedIterator<Item = &Value> {
    task_of(row)
        .and_then(|t| t.get("history"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The time stored under `key` of `task`, in Unix seconds.
fn time_at(task: &Value, key: &str) -> Option<i64> {
    Some(stamp_time(task.get(key)?)?.timestamp())
}

fn created_at(row: &SearchResult) -> Option<i64> {
    time_at(task_of(row)?, "created_at")
}

/// When the task was finished. A note on a done task writes an entry from
/// `done` to `done`, which is not another finish.
fn done_at(row: &SearchResult) -> Option<i64> {
    let is = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str) == Some("done");
    history(row)
        .rev()
        .find(|entry| is(entry, "to") && !is(entry, "from"))
        .and_then(history_entry_time)
        .map(|t| t.timestamp())
        .or_else(|| time_at(task_of(row)?, "updated_at"))
}

/// Priority, then age. A task without a creation time comes last.
fn order(row: &SearchResult) -> (i64, i64, String) {
    (
        priority_of(&row.payload),
        created_at(row).unwrap_or(i64::MAX),
        row.id.clone(),
    )
}

fn question_of(row: &SearchResult) -> Option<Question> {
    if gate::task_status(row) == Status::Done {
        return None;
    }
    let asked = task_of(row)?.get("needs_user")?;
    let question = clean(asked.get("question")?.as_str()?);
    (!question.is_empty()).then(|| Question {
        id: row.id.clone(),
        title: clean(&row.payload.content),
        question,
        asked_at: time_at(asked, "asked_at"),
    })
}

/// Free text from a row as one line. Rows from before redaction may hold a
/// secret, and a control character could change what a terminal shows.
fn clean(text: &str) -> String {
    let (scrubbed, _) = crate::secrets::redact(text);
    let spaced = scrubbed.replace(char::is_control, " ");
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a card says beside its title, for both outputs.
enum Detail<'a> {
    Words(String),
    /// Words that lead to an address, if there is one.
    Link(String, Option<&'a str>),
    Names(&'static str, Vec<&'a str>),
    Ago(&'static str, i64),
    Seen {
        at: Option<i64>,
        stale: bool,
    },
}

fn details(card: &Card) -> Vec<Detail<'_>> {
    let mut details = Vec::new();
    if let Some(parent) = &card.part_of {
        details.push(Detail::Names("part of", vec![parent.as_str()]));
    }
    if !card.waits_for.is_empty() {
        let names = card.waits_for.iter().map(String::as_str).collect();
        details.push(Detail::Names("waits for", names));
    }
    if !card.subtasks.is_empty() {
        let subtasks = card.subtasks.iter();
        let done = subtasks.filter(|c| c.state == CardState::Done).count();
        details.push(Detail::Words(format!(
            "{done} of {} done",
            card.subtasks.len()
        )));
    }
    details.extend(card.added_at.map(|at| Detail::Ago("added", at)));
    details.extend(card.done_at.map(|at| Detail::Ago("done", at)));
    match card.hold {
        Hold::None => {}
        Hold::Held { seen_at, stale } => details.push(Detail::Seen { at: seen_at, stale }),
        Hold::Ended => details.push(Detail::Words("no session".to_string())),
    }
    if let Some(upstream) = &card.upstream {
        details.extend(upstream_details(upstream));
    }
    if !card.labels.is_empty() {
        let labels = card.labels.iter().map(String::as_str).collect();
        details.push(Detail::Names("labels", labels));
    }
    details
}

fn labels_of(row: &SearchResult) -> Vec<String> {
    let Some(labels) = task_of(row).and_then(|t| t.get("labels")?.as_array()) else {
        return Vec::new();
    };
    let labels = labels.iter().filter_map(|l| l.as_str()).map(clean);
    labels.filter(|l| !l.is_empty()).collect()
}

fn upstream_details(upstream: &Upstream) -> Vec<Detail<'_>> {
    let state = upstream.pr_state.map(|s| format!(" {}", s.word()));
    let mut details = Vec::new();
    for (label, link, state) in [
        ("PR", &upstream.pr, state.unwrap_or_default()),
        ("issue", &upstream.issue, String::new()),
    ] {
        let Some(link) = link else { continue };
        let Some(number) = upstream_number(link) else {
            continue;
        };
        // A row that no tool checked may hold a secret in the address.
        let address = Some(link.as_str()).filter(|l| l.starts_with("https://") && clean(l) == *l);
        details.push(Detail::Link(format!("{label} #{number}{state}"), address));
    }
    details.extend(upstream.installed.map(|yes| {
        let words = if yes { "installed" } else { "not installed" };
        Detail::Words(words.to_string())
    }));
    details
}

/// The script in `board.html` has the same words, to keep them right while
/// the page is open.
fn ago(at: i64, now: i64) -> String {
    match now.saturating_sub(at) {
        s if s < 60 => "just now".to_string(),
        s if s < 2 * 3600 => format!("{} min ago", s / 60),
        s if s < 2 * 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

const DATED: &str = "%b %-d, %H:%M";

/// `at` on the clock of `now`.
fn local(at: i64, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
    Some(DateTime::from_timestamp(at, 0)?.with_timezone(&now.timezone()))
}

/// The clock time, with the day when it is not today.
fn clock(at: i64, now: DateTime<FixedOffset>) -> String {
    let Some(at) = local(at, now) else {
        return String::new();
    };
    let today = at.date_naive() == now.date_naive();
    at.format(if today { "%H:%M" } else { DATED }).to_string()
}

/// A clock time on the page. A board that does not change is not written
/// again, so the script shows the day once this is no longer today.
fn clock_html(at: i64, now: DateTime<FixedOffset>) -> String {
    let Some(local) = local(at, now) else {
        return String::new();
    };
    format!(
        "<time data-at=\"{at}\" data-kind=\"clock\" data-dated=\"{}\" title=\"{}\">{}</time>",
        local.format(DATED),
        local.format("%B %-d, %Y, %H:%M"),
        clock(at, now)
    )
}

fn hidden_note(hidden: usize) -> Option<String> {
    match hidden {
        0 => None,
        1 => Some("1 task has restricted access and is not shown.".to_string()),
        n => Some(format!(
            "{n} tasks have restricted access and are not shown."
        )),
    }
}

/// For every value from a row, in text and in attributes.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// `now` carries the offset that clock times are shown in.
pub(crate) fn render_html(board: &Board, now: DateTime<FixedOffset>) -> String {
    let secs = now.timestamp();
    let mut body = format!(
        "<h1>{}</h1>\n<p class=\"quiet\">Updated {}</p>\n",
        escape(&board.namespace),
        clock_html(secs, now)
    );

    let asks: String = board.needs_you.iter().map(|q| ask_html(q, now)).collect();
    body += &section_html("Needs you", board.needs_you.len(), &asks, NO_QUESTION);
    let cards = |cards: &[Card]| -> String { cards.iter().map(|c| card_html(c, secs)).collect() };
    body += &section_html(
        "Working",
        board.working.len(),
        &rows_html(&cards(&board.working)),
        NO_WORK,
    );

    let few_blocked = board.blocked.len() <= BLOCKED_OPEN_MAX;
    for (id, heading, list, open) in [
        ("s-blocked", "Blocked", &board.blocked, few_blocked),
        ("s-open", "Open", &board.open, false),
        (
            "s-done",
            done_heading(&board.done, secs),
            &board.done,
            false,
        ),
    ] {
        if !list.is_empty() {
            body += &format!(
                "<details class=\"section\" id=\"{id}\"{}><summary><h2>{heading} ({})</h2></summary>{}</details>\n",
                if open { " open" } else { "" },
                list.len(),
                rows_html(&cards(list))
            );
        }
    }
    if let Some(note) = hidden_note(board.hidden) {
        body += &format!("<p class=\"section quiet\">{note}</p>\n");
    }

    // The page is cut at the body's place and the title goes in last, so
    // nothing looks for a placeholder in text that came from a row.
    let (head, tail) = PAGE.split_once("{{body}}").unwrap_or((PAGE, ""));
    let head = head
        .replacen("{{stale_after}}", &gate::STALE_AFTER_SECS.to_string(), 1)
        .replacen("{{title}}", &escape(&board.namespace), 1);
    format!("{head}{body}{tail}")
}

fn section_html(heading: &str, count: usize, rows: &str, none: &str) -> String {
    let content = if count == 0 {
        format!("<p class=\"quiet\">{none}</p>")
    } else {
        rows.to_string()
    };
    format!("<section class=\"section\"><h2>{heading} ({count})</h2>{content}</section>\n")
}

fn rows_html(rows: &str) -> String {
    format!("<ul class=\"rows\">\n{rows}</ul>")
}

fn tag_html(priority: i64, id: &str) -> String {
    format!("<span class=\"tag\">P{priority} · {}</span>", escape(id))
}

fn ask_html(q: &Question, now: DateTime<FixedOffset>) -> String {
    let asked = q
        .asked_at
        .map(|at| format!("<span class=\"info\">asked {}</span>", clock_html(at, now)))
        .unwrap_or_default();
    format!(
        "<div class=\"ask\"><p class=\"question\">{}</p><div class=\"row\">\
         <span class=\"title\">{}</span>{asked}<span class=\"tag\">{}</span></div></div>\n",
        escape(&q.question),
        escape(&q.title),
        escape(&q.id)
    )
}

fn card_html(card: &Card, now: i64) -> String {
    let row = row_html(card, now);
    if card.subtasks.is_empty() {
        return format!("<li><div class=\"row\">{row}</div></li>\n");
    }
    let subtasks: String = card
        .subtasks
        .iter()
        .map(|c| {
            let word = c.state.word();
            format!(
                "<li class=\"row\"><span class=\"state {word}\">{word}</span>{}</li>\n",
                row_html(c, now)
            )
        })
        .collect();
    format!(
        "<li><details id=\"t-{}\" open><summary class=\"row\">{row}</summary>\
         <ul class=\"sub\">\n{subtasks}</ul></details></li>\n",
        escape(&card.id)
    )
}

fn row_html(card: &Card, now: i64) -> String {
    // Titles of other tasks can be long, so they get lines of their own.
    let (names, short): (Vec<_>, Vec<_>) = details(card)
        .into_iter()
        .partition(|d| matches!(d, Detail::Names(..)));
    let html = |list: &[Detail]| -> String { list.iter().map(|d| detail_html(d, now)).collect() };
    let names = html(&names);
    let info = if short.is_empty() {
        String::new()
    } else {
        format!("<span class=\"info\">{}</span>", html(&short))
    };
    format!(
        "<span class=\"title\">{}</span>{names}{info}{}",
        escape(&card.title),
        tag_html(card.priority, &card.id)
    )
}

fn detail_html(detail: &Detail, now: i64) -> String {
    let time = |at: i64| {
        format!(
            "<time data-at=\"{at}\" data-kind=\"ago\">{}</time>",
            ago(at, now)
        )
    };
    match detail {
        Detail::Words(words) | Detail::Link(words, None) => {
            format!("<span>{}</span>", escape(words))
        }
        // In a new tab, so that the board stays open.
        Detail::Link(words, Some(address)) => format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">{}</a>",
            escape(address),
            escape(words)
        ),
        Detail::Names(label, names) => {
            let names = escape(&names.join("; "));
            format!("<span class=\"names\">{label}: {names}</span>")
        }
        Detail::Ago(label, at) => format!("<span>{label} {}</span>", time(*at)),
        // The word is there from the start, so that the script can show it
        // when the claim goes stale while the page is open.
        Detail::Seen { at, stale } => format!(
            "<span class=\"held\">{}<b class=\"stale\"{}>STALE</b></span>",
            at.map(|at| format!("seen {} ", time(at)))
                .unwrap_or_default(),
            if *stale { "" } else { " hidden" }
        ),
    }
}

/// `now` carries the offset that clock times are shown in.
pub(crate) fn render_text(board: &Board, now: DateTime<FixedOffset>) -> String {
    let secs = now.timestamp();
    let asks = board.needs_you.iter().map(|q| {
        let asked = q.asked_at.map(|at| format!("asked {}", clock(at, now)));
        let right = asked.into_iter().chain([q.id.clone()]);
        (
            format!("  {}", q.question),
            right.collect::<Vec<_>>().join("   "),
        )
    });
    let mut sections = vec![
        format!("Updated {}\n", now.format(DATED)),
        section_text(
            "Needs you",
            board.needs_you.len(),
            asks.collect(),
            NO_QUESTION,
        ),
        section_text(
            "Working",
            board.working.len(),
            lines_text(&board.working, secs),
            NO_WORK,
        ),
    ];
    for (heading, list) in [
        ("Blocked", &board.blocked),
        ("Open", &board.open),
        (done_heading(&board.done, secs), &board.done),
    ] {
        if !list.is_empty() {
            sections.push(section_text(
                heading,
                list.len(),
                lines_text(list, secs),
                "",
            ));
        }
    }
    sections.extend(hidden_note(board.hidden).map(|note| format!("{note}\n")));
    sections.join("\n")
}

/// One line for each card and each of its subtasks: the part that is padded
/// to one width in a section, and what follows it.
fn lines_text(cards: &[Card], now: i64) -> Vec<(String, String)> {
    let line = |start: String, card: &Card| {
        let details = details(card);
        let right = details
            .iter()
            .map(|d| detail_text(d, now))
            .chain([card.id.clone()]);
        (
            format!("{start}{}", cut(&card.title)),
            right.collect::<Vec<_>>().join("   "),
        )
    };
    let mut lines = Vec::new();
    for card in cards {
        lines.push(line("  ".to_string(), card));
        for subtask in &card.subtasks {
            lines.push(line(format!("    {:<9}", subtask.state.word()), subtask));
        }
    }
    lines
}

fn detail_text(detail: &Detail, now: i64) -> String {
    match detail {
        Detail::Words(words) | Detail::Link(words, _) => words.clone(),
        Detail::Names(label, names) => {
            let names: Vec<String> = names.iter().map(|n| cut(n)).collect();
            format!("{label}: {}", names.join("; "))
        }
        Detail::Ago(label, at) => format!("{label} {}", ago(*at, now)),
        Detail::Seen { at, stale } => at
            .map(|at| format!("seen {}", ago(at, now)))
            .into_iter()
            .chain(stale.then(|| "STALE".to_string()))
            .collect::<Vec<_>>()
            .join("   "),
    }
}

fn section_text(heading: &str, count: usize, lines: Vec<(String, String)>, none: &str) -> String {
    let mut out = format!("{} ({count})\n", heading.to_uppercase());
    if lines.is_empty() {
        out += &format!("  {none}\n");
    }
    let width = lines.iter().map(|(left, _)| left.chars().count()).max();
    let width = width.unwrap_or_default();
    for (left, right) in lines {
        out += &format!("{left:<width$}   {right}\n");
    }
    out
}

fn cut(title: &str) -> String {
    if title.chars().count() <= TEXT_TITLE_CHARS {
        return title.to_string();
    }
    let start: String = title.chars().take(TEXT_TITLE_CHARS - 1).collect();
    format!("{}…", start.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MemoryPayload;
    use serde_json::json;
    use std::path::Path;

    /// 14:03 on December 14, 2026, one hour east of UTC.
    const NOW: i64 = 1_797_253_380;
    const DAY: i64 = 86_400;

    fn local_now() -> DateTime<FixedOffset> {
        let offset = FixedOffset::east_opt(3600).unwrap();
        DateTime::from_timestamp(NOW, 0)
            .unwrap()
            .with_timezone(&offset)
    }

    /// The stamp of `seconds` ago.
    fn stamp(seconds: i64) -> Value {
        json!(DateTime::from_timestamp(NOW - seconds, 0)
            .unwrap()
            .to_rfc3339())
    }

    /// A task row titled `Title ID`, two days old. A session's claim is an
    /// hour old and was last seen a minute ago.
    fn row(
        id: &str,
        parents: &[&str],
        blocked_by: &[&str],
        status: &str,
        session: Option<&str>,
    ) -> SearchResult {
        let mut task = json!({
            "status": status,
            "blocked_by": blocked_by,
            "priority": 1,
            "created_at": stamp(2 * DAY),
            "updated_at": stamp(60),
        });
        if let Some(s) = session {
            task["session_id"] = json!(s);
            task["claim"] = json!({
                "holder": { "session_id": s },
                "claimed_at": stamp(3600),
                "seen_at": stamp(60),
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

    fn titled(mut row: SearchResult, title: &str) -> SearchResult {
        row.payload.content = title.into();
        row
    }

    fn with(mut row: SearchResult, key: &str, value: Value) -> SearchResult {
        row.payload.metadata[key] = value;
        row
    }

    fn with_task(mut row: SearchResult, key: &str, value: Value) -> SearchResult {
        row.payload.metadata["task"][key] = value;
        row
    }

    fn seen(mut row: SearchResult, seconds: i64) -> SearchResult {
        row.payload.metadata["task"]["claim"]["seen_at"] = stamp(seconds);
        row
    }

    fn restricted(row: SearchResult) -> SearchResult {
        with(row, "visible_to", json!(["alice"]))
    }

    fn asks(row: SearchResult, question: &str) -> SearchResult {
        let asked = json!({ "question": question, "asked_at": stamp(60) });
        with_task(row, "needs_user", asked)
    }

    fn finished_at(row: SearchResult, seconds: i64) -> SearchResult {
        let entry = json!({ "from": "in_progress", "to": "done", "at": stamp(seconds) });
        with_task(row, "history", json!([entry]))
    }

    fn board(rows: &[SearchResult]) -> Board {
        build("example-project", rows, NOW)
    }

    fn both(board: &Board) -> [String; 2] {
        [
            render_html(board, local_now()),
            render_text(board, local_now()),
        ]
    }

    fn ids(cards: &[Card]) -> Vec<&str> {
        cards.iter().map(|c| c.id.as_str()).collect()
    }

    /// The design's example, without the queue that comes later.
    fn sketch_rows() -> Vec<SearchResult> {
        let keeps = "OpenCode keeps the Golden Rules";
        let sub = |id: &str, status: &str, session, title: &str| {
            titled(row(id, &["example-a"], &[], status, session), title)
        };
        vec![
            titled(row("example-a", &[], &[], "in_progress", Some("s1")), keeps),
            sub("example-a4", "open", None, "Run on all three harnesses"),
            sub(
                "example-a3",
                "in_progress",
                Some("s1"),
                "Fix review comments",
            ),
            finished_at(
                sub("example-a2", "done", None, "Write the failing test"),
                3600,
            ),
            finished_at(
                sub(
                    "example-a1",
                    "done",
                    None,
                    "Find where the rules are dropped",
                ),
                7200,
            ),
            seen(
                titled(
                    row("example-b", &[], &[], "in_progress", Some("s2")),
                    "Shorter store reads",
                ),
                70 * 60,
            ),
            titled(
                row("example-b1", &["example-b"], &[], "open", None),
                "Measure the reads",
            ),
            titled(
                row("example-b2", &["example-b"], &["example-b1"], "open", None),
                "Shorten the longest one",
            ),
            asks(
                titled(
                    row("example-c", &[], &[], "blocked", None),
                    "Try the release candidate",
                ),
                "Install build RC18?",
            ),
            titled(
                row("example-d", &[], &[], "open", None),
                "Marking a task blocked releases its claim",
            ),
            titled(
                row("example-e", &[], &["example-a"], "open", None),
                "Handoffs replace each other",
            ),
            finished_at(
                titled(
                    row("example-f", &[], &[], "done", None),
                    "The session start says which handoff is the latest, and from when it is",
                ),
                3 * DAY,
            ),
        ]
    }

    #[test]
    fn the_sketch_renders_as_text() {
        let expected = "\
Updated Dec 14, 14:03

NEEDS YOU (1)
  Install build RC18?   asked 14:02   example-c

WORKING (2)
  OpenCode keeps the Golden Rules               2 of 4 done   seen 1 min ago   example-a
    done     Find where the rules are dropped   example-a1
    done     Write the failing test             example-a2
    working  Fix review comments                example-a3
    next     Run on all three harnesses         example-a4
  Shorter store reads                           0 of 2 done   seen 70 min ago   STALE   example-b
    next     Measure the reads                  example-b1
    waiting  Shorten the longest one            waits for: Measure the reads   example-b2

BLOCKED (1)
  Try the release candidate   example-c

OPEN (2)
  Marking a task blocked releases its claim   example-d
  Handoffs replace each other                 waits for: OpenCode keeps the Golden Rules   example-e

DONE, LAST 7 DAYS (3)
  Write the failing test                                         part of: OpenCode keeps the Golden Rules   done 60 min ago   example-a2
  Find where the rules are dropped                               part of: OpenCode keeps the Golden Rules   done 2 h ago   example-a1
  The session start says which handoff is the latest, and fro…   done 3 days ago   example-f
";
        assert_eq!(render_text(&board(&sketch_rows()), local_now()), expected);
    }

    #[test]
    fn every_unfinished_task_has_one_card() {
        let rows = [
            row("A", &[], &["D"], "in_progress", Some("s1")),
            row("B", &["A"], &[], "open", None),
            row("C", &["B"], &[], "blocked", None),
            // Held by a second session, inside the first one's tree.
            row("S", &["B"], &[], "in_progress", Some("s2")),
            // In the focus's tree as a blocker, not as a subtask.
            row("D", &[], &[], "in_progress", Some("s1")),
            row("L1", &["L2"], &[], "open", None),
            row("L2", &["L1"], &[], "open", None),
            row("M1", &["M2"], &[], "in_progress", Some("s3")),
            row("M2", &["M1"], &[], "in_progress", Some("s3")),
            row("N1", &["N2"], &[], "in_progress", None),
            row("N2", &["N1"], &[], "in_progress", Some("s4")),
            row("P", &[], &[], "in_progress", Some("s5")),
            row("Q", &[], &[], "in_progress", Some("s6")),
            row("T", &["P", "Q"], &[], "open", None),
            row("X", &["X"], &["X", "gone"], "open", None),
            row("Y", &["gone"], &[], "blocked", None),
            row("Z", &["A"], &[], "done", None),
        ];
        let board = board(&rows);
        let mut cards: Vec<&str> = [&board.working, &board.blocked, &board.open]
            .into_iter()
            .flatten()
            .flat_map(|c| std::iter::once(c).chain(&c.subtasks))
            .filter(|c| c.state != CardState::Done)
            .map(|c| c.id.as_str())
            .collect();
        cards.sort_unstable();
        let unfinished = rows.iter().filter(|r| r.id != "Z");
        let mut expected: Vec<&str> = unfinished.map(|r| r.id.as_str()).collect();
        expected.sort_unstable();
        assert_eq!(cards, expected);

        // A session's focus stands for its loop.
        assert_eq!(ids(&board.working), ["A", "D", "M1", "N2", "P", "Q"]);
        let a = &board.working[0];
        assert_eq!(ids(&a.subtasks), ["Z", "S", "C", "B"]);
        let other_session = Hold::Held {
            seen_at: Some(NOW - 60),
            stale: false,
        };
        assert_eq!(a.subtasks[1].hold, other_session);
        assert_eq!(a.subtasks[1].part_of.as_deref(), Some("Title B"));
        assert_eq!(a.subtasks[3].part_of, None);
        both(&board);
    }

    #[test]
    fn a_subtask_of_an_unheld_epic_names_the_epic() {
        let rows = [
            row("E", &[], &[], "open", None),
            row("F", &["E"], &[], "in_progress", Some("s")),
            row("G", &["E"], &[], "open", None),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.working), ["F"]);
        assert_eq!(board.working[0].part_of.as_deref(), Some("Title E"));
        assert_eq!(ids(&board.open), ["E", "G"]);
        assert_eq!(board.open[1].part_of.as_deref(), Some("Title E"));
        for page in both(&board) {
            assert!(page.contains("part of: Title E"), "{page}");
        }
    }

    #[test]
    fn an_ended_claim_is_shown_as_no_session() {
        let mut ended = row("A", &[], &[], "in_progress", Some("s"));
        let task = &mut ended.payload.metadata["task"];
        task["claim"]["ended"] = json!({ "reason": "session_ended", "at": stamp(30) });
        task["session_id"] = Value::Null;
        let rows = [
            ended,
            row("B", &["A"], &[], "in_progress", None),
            seen(row("C", &[], &[], "in_progress", Some("old")), 2 * DAY),
            row("D", &[], &[], "in_progress", Some("live")),
        ];
        let board = board(&rows);
        assert_eq!(
            ids(&board.working),
            ["D", "C", "A"],
            "live, stale, no session"
        );
        assert_eq!(board.working[2].hold, Hold::Ended);
        for page in both(&board) {
            let shown = page.matches("no session").count();
            assert_eq!(shown, 1, "once for the card and its subtask: {page}");
        }
    }

    #[test]
    fn a_stale_card_with_live_work_below_it_comes_first() {
        let stale = |id: &str, session| {
            let row = row(id, &[], &[], "in_progress", Some(session));
            with_task(seen(row, 2 * DAY), "priority", json!(0))
        };
        let rows = [
            stale("urgent", "s1"),
            with_task(stale("parent", "s2"), "priority", json!(2)),
            row("middle", &["parent"], &[], "open", None),
            row("current", &["middle"], &[], "in_progress", Some("s3")),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.working), ["parent", "urgent"]);
        let parent = &board.working[0];
        let held = |seconds: i64, stale: bool| Hold::Held {
            seen_at: Some(NOW - seconds),
            stale,
        };
        assert_eq!(parent.hold, held(2 * DAY, true), "its own time stays");
        assert_eq!(ids(&parent.subtasks), ["current", "middle"]);
        assert_eq!(parent.subtasks[0].hold, held(60, false));
    }

    #[test]
    fn tasks_come_by_priority_then_age_then_id() {
        let task = |id: &str, priority: i64, created: Value| {
            let row = with_task(row(id, &[], &[], "open", None), "priority", json!(priority));
            with_task(row, "created_at", created)
        };
        let rows = [
            task("a-undated", 1, Value::Null),
            task("c", 1, stamp(DAY)),
            task("b", 1, stamp(DAY)),
            task("d-older", 1, stamp(3 * DAY)),
            task("e-urgent", 0, stamp(60)),
        ];
        let expected = ["e-urgent", "d-older", "b", "c", "a-undated"];
        assert_eq!(ids(&board(&rows).open), expected);
    }

    #[test]
    fn a_claim_is_stale_after_the_shared_limit() {
        assert_eq!(gate::STALE_AFTER_SECS, 3600);
        for (age, is_stale) in [(3600, false), (3601, true)] {
            let rows = [seen(row("A", &[], &[], "in_progress", Some("s")), age)];
            let board = board(&rows);
            let hold = Hold::Held {
                seen_at: Some(NOW - age),
                stale: is_stale,
            };
            assert_eq!(board.working[0].hold, hold);
            let [html, text] = both(&board);
            assert_eq!(text.contains("STALE"), is_stale, "{text}");
            let hidden = html.contains("<b class=\"stale\" hidden>STALE</b>");
            assert_eq!(hidden, !is_stale, "{html}");
            assert!(html.contains("data-stale-after=\"3600\""), "{html}");
        }
    }

    #[test]
    fn a_subtask_added_after_the_claim_is_marked() {
        let created = |id: &str, seconds: i64| {
            let sub = row(id, &["A"], &[], "open", None);
            with_task(sub, "created_at", stamp(seconds))
        };
        let moved = |id: &str, note: &str| {
            let entry = json!({ "from": "open", "to": "open", "note": note, "at": stamp(600) });
            with_task(
                row(id, &["A"], &[], "open", None),
                "history",
                json!([entry]),
            )
        };
        let mut rows = vec![
            row("A", &[], &[], "in_progress", Some("new")),
            created("early", 2 * DAY),
            created("right-after", 3600 - 60),
            created("later", 3600 - 61),
            moved("moved-in", "parent: none -> A"),
            moved("moved-within", "parent: early -> A"),
            moved("talked-about", "parent: none -> A, as agreed"),
        ];
        let added = |rows: &[SearchResult]| -> Vec<(String, i64)> {
            let board = board(rows);
            let marked = board.working[0].subtasks.iter();
            let mut marked: Vec<_> = marked
                .filter_map(|c| Some((c.id.clone(), NOW - c.added_at?)))
                .collect();
            marked.sort();
            marked
        };
        let expected = [("later".to_string(), 3539), ("moved-in".to_string(), 600)];
        assert_eq!(added(&rows), expected);
        let [html, text] = both(&board(&rows));
        assert!(text.contains("added 58 min ago"), "{text}");
        assert!(html.contains("added <time"), "{html}");

        // `/clear` handed the claim on an hour ago; the work began before.
        let claim = &mut rows[0].payload.metadata["task"]["claim"];
        claim["history"] = json!([{
            "holder": { "session_id": "old" },
            "claimed_at": stamp(5000),
            "ended": { "reason": "handed_over", "at": stamp(3600) },
        }]);
        rows.push(created("before-clear", 4970));
        rows.push(created("after-start", 4000));
        let marked = added(&rows);
        assert!(marked.iter().all(|(id, _)| id != "before-clear"));
        assert!(marked.contains(&("after-start".into(), 4000)));
    }

    #[test]
    fn waiting_tasks_name_what_they_wait_for() {
        let rows = [
            row("A", &[], &["B", "gone", "R", "F"], "open", None),
            row("B", &[], &[], "open", None),
            restricted(row("R", &[], &[], "open", None)),
            row("F", &[], &[], "done", None),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.open), ["B", "A"], "ready tasks come first");
        assert_eq!(board.open[0].state, CardState::Next);
        let waiting = &board.open[1];
        assert_eq!(waiting.state, CardState::Waiting);
        assert_eq!(waiting.waits_for, ["Title B", MISSING, RESTRICTED]);
        for page in both(&board) {
            let names =
                "waits for: Title B; a task that no longer exists; a task with restricted access";
            assert!(page.contains(names), "{page}");
        }
    }

    #[test]
    fn restricted_tasks_are_counted_and_not_shown() {
        let secret = |id: &str, parents: &[&str], status: &str, session| {
            let row = titled(row(id, parents, &[], status, session), "Hush");
            restricted(asks(row, "Hush?"))
        };
        let rows = [
            row("A", &[], &["R1"], "in_progress", Some("s1")),
            secret("R1", &["A"], "open", None),
            row("B", &["R1"], &["R1"], "open", None),
            secret("R2", &[], "in_progress", Some("s2")),
            row("C", &["R2"], &[], "in_progress", Some("s2")),
            row("D", &["R2"], &["R2"], "open", None),
            secret("R3", &[], "done", None),
        ];
        let board = board(&rows);
        assert_eq!(board.hidden, 3);
        assert_eq!(ids(&board.working), ["A", "C"]);
        assert_eq!(
            ids(&board.working[0].subtasks),
            ["B"],
            "a restricted task in the middle does not cut the tree"
        );
        assert_eq!(ids(&board.open), ["D"]);
        assert!(board.needs_you.is_empty());
        for page in both(&board) {
            for hidden in ["Hush", "R1", "R2", "R3"] {
                assert!(!page.contains(hidden), "{hidden}: {page}");
            }
            assert!(
                page.contains("3 tasks have restricted access and are not shown."),
                "{page}"
            );
        }
    }

    #[test]
    fn a_task_restricted_by_its_access_policy_is_not_shown() {
        let policy = |id: &str, policy: Value| {
            let row = asks(titled(row(id, &[], &[], "open", None), id), id);
            with(row, "access_policy", policy)
        };
        let rows = [
            policy("for-alice", json!({ "allowed_users": ["alice"] })),
            policy("for-admins", json!({ "allowed_roles": ["admin"] })),
            policy("for-all", json!({ "public": true })),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.open), ["for-all"]);
        assert_eq!(board.needs_you.len(), 1);
        assert_eq!(board.hidden, 2);
        for page in both(&board) {
            assert!(!page.contains("for-alice"), "{page}");
            assert!(!page.contains("for-admins"), "{page}");
        }
    }

    #[test]
    fn retired_archived_and_staged_tasks_are_left_out() {
        let staged = |id: &str| {
            let row = with_task(
                row(id, &[], &[], "done", None),
                "follow_up_staged",
                json!(true),
            );
            with_task(row, "spawned_from", json!("F"))
        };
        let mut rule = row("rule", &[], &[], "open", None);
        rule.payload.memory_type = "rule".into();
        let rows = [
            with(
                row("retired", &["F"], &[], "in_progress", Some("s")),
                "valid_to",
                json!(NOW - 10),
            ),
            with(
                asks(row("archived", &["F"], &[], "open", None), "Archived?"),
                "archived",
                json!(true),
            ),
            staged("staged"),
            staged("committed"),
            rule,
            with_task(
                row("F", &[], &[], "in_progress", Some("s")),
                "committed_follow_ups",
                json!(["committed"]),
            ),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.working), ["F"]);
        assert!(board.working[0].subtasks.is_empty());
        assert_eq!(ids(&board.done), ["committed"]);
        assert!(board.open.is_empty() && board.blocked.is_empty());
        assert!(board.needs_you.is_empty());
        assert_eq!(board.hidden, 0);
    }

    #[test]
    fn done_tasks_stay_for_seven_days() {
        let done = |id: &str, seconds: i64| finished_at(row(id, &[], &[], "done", None), seconds);
        let mut noted = done("noted", 8 * DAY);
        let history = noted.payload.metadata["task"]["history"].as_array_mut();
        history
            .unwrap()
            .push(json!({ "from": "done", "to": "done", "note": "late", "at": stamp(5) }));
        let rows = [
            done("just-in", 7 * DAY),
            done("just-out", 7 * DAY + 1),
            with_task(done("dropped", DAY), "resolution", json!("wont_do")),
            noted,
            // No history: the last update counts.
            row("imported", &[], &[], "done", None),
        ];
        let board = board(&rows);
        assert_eq!(ids(&board.done), ["imported", "dropped", "just-in"]);
        assert_eq!(board.done[1].done_at, Some(NOW - DAY));
    }

    #[test]
    fn an_older_done_task_stays_until_its_pr_is_through() {
        let done = |id: &str, days: i64, upstream: Value| {
            let row = finished_at(row(id, &[], &[], "done", None), days * DAY);
            with_task(row, "upstream", upstream)
        };
        let pr = |state: &str| json!({ "pr": "#1", "pr_state": state });
        let merged =
            |installed: bool| json!({ "pr": "#1", "pr_state": "merged", "installed": installed });
        let recent = done("recent", 1, Value::Null);
        for (upstream, stays) in [
            (pr("draft"), true),
            (pr("open"), true),
            (pr("merged"), true),
            (merged(false), true),
            (merged(true), false),
            (pr("closed"), false),
            (json!({ "pr": "#1" }), false),
            (json!({ "issue": "#1", "installed": false }), false),
            (Value::Null, false),
            (json!({ "pr": "#1", "pr_state": "lost" }), false),
        ] {
            let rows = [done("old", 30, upstream.clone()), recent.clone()];
            let board = board(&rows);
            let expected: &[&str] = if stays {
                &["recent", "old"]
            } else {
                &["recent"]
            };
            assert_eq!(ids(&board.done), expected, "{upstream}");
            let [html, text] = both(&board);
            let heading = if stays {
                "Done (2)"
            } else {
                "Done, last 7 days (1)"
            };
            assert!(html.contains(&format!("<h2>{heading}</h2>")), "{html}");
            let heading = format!("\n{}\n", heading.to_uppercase());
            assert!(text.contains(&heading), "{text}");
        }
    }

    #[test]
    fn the_board_shows_upstream_and_links_only_https() {
        let secret = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let task = |id: &str, upstream: Value| {
            with_task(row(id, &[], &[], "open", None), "upstream", upstream)
        };
        let shown = |upstream: Value| both(&board(&[task("A", upstream)]));

        let [html, text] = shown(json!({
            "issue": "#12", "pr": "https://example.com/a?b=\"&c/34",
            "pr_state": "open", "installed": false,
        }));
        let link = "<a href=\"https://example.com/a?b=&quot;&amp;c/34\" target=\"_blank\" \
                    rel=\"noreferrer\">PR #34 open</a>";
        assert!(html.contains(link), "{html}");
        assert!(html.contains("<span>issue #12</span><span>not installed</span>"));
        assert!(text.contains("PR #34 open   issue #12   not installed   A"));

        let [html, text] = shown(json!({ "pr": "#34", "pr_state": "merged", "installed": true }));
        assert!(html.contains("<span>PR #34 merged</span><span>installed</span>"));
        assert!(text.contains("PR #34 merged   installed   A"), "{text}");
        assert!(!html.contains("<a "), "{html}");

        // Rows that no tool checked.
        for address in ["javascript:alert(1)//34", "http://example.com/34"] {
            for page in shown(json!({ "pr": address })) {
                assert!(!page.contains("PR #"), "{address}: {page}");
                assert!(!page.contains("<a "), "{address}: {page}");
            }
        }
        for page in shown(json!({ "pr": format!("https://example.com/{secret}/34") })) {
            assert!(page.contains("PR #34"), "{page}");
            assert!(!page.contains(&secret), "{page}");
        }
    }

    #[test]
    fn the_board_shows_labels() {
        let labels = json!(["rc20b", "upstream-pr", "", 7, "<b>"]);
        let task = with_task(row("A", &[], &[], "open", None), "labels", labels);
        let [html, text] = both(&board(&[task]));
        let names = "<span class=\"names\">labels: rc20b; upstream-pr; &lt;b&gt;</span>";
        assert!(html.contains(names), "{html}");
        assert!(text.contains("labels: rc20b; upstream-pr; <b>"), "{text}");

        let [html, text] = both(&board(&[row("B", &[], &[], "open", None)]));
        assert!(!html.contains("labels:") && !text.contains("labels:"));
    }

    #[test]
    fn titles_and_questions_are_escaped() {
        let script = "</li><script>alert(1)</script>";
        let image = "\"><img src=x onerror=1>";
        let rows = [
            asks(titled(row("A", &[], &[], "open", None), script), image),
            titled(row("B", &["A"], &["A"], "open", None), image),
            titled(
                row("C'\"><i>", &["B"], &[], "in_progress", Some("s")),
                "{{body}} {{title}}",
            ),
            row("D", &["C'\"><i>"], &[], "open", None),
        ];
        let html = render_html(&build("{{body}}<b>", &rows, NOW), local_now());
        for raw in ["<script>alert", "<img", "<i>", "<b>", "onerror=1>"] {
            assert!(!html.contains(raw), "{raw}: {html}");
        }
        for text in [
            "&lt;/li&gt;&lt;script&gt;alert(1)&lt;/script&gt;",
            "&quot;&gt;&lt;img src=x onerror=1&gt;",
            "id=\"t-C&#39;&quot;&gt;&lt;i&gt;\"",
            "<title>{{body}}&lt;b&gt;: tasks</title>",
            "{{body}} {{title}}",
        ] {
            assert!(html.contains(text), "{text}: {html}");
        }
        assert_eq!(html.matches("<h1>").count(), 1, "the body is there once");
    }

    #[test]
    fn a_secret_in_an_old_row_is_redacted_and_text_stays_on_one_line() {
        let secret = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let title = format!("Use {secret}\n  now\u{1b}[2J");
        let rows = [asks(
            titled(row("A", &[], &[], "open", None), &title),
            &title,
        )];
        for page in both(&board(&rows)) {
            assert!(!page.contains(&secret), "{page}");
            assert!(page.contains("[REDACTED:"), "{page}");
            assert!(!page.contains('\u{1b}'), "{page}");
        }
        let line = &board(&rows).open[0].title;
        assert!(line.ends_with("] now [2J"), "{line}");
    }

    #[test]
    fn no_session_id_appears() {
        let mut held = row("A", &[], &[], "in_progress", Some("the-session"));
        let task = &mut held.payload.metadata["task"];
        task["assignee"] = json!("the-assignee");
        task["branch"] = json!("the-branch");
        task["worktree"] = json!("/the-worktree");
        task["claim"]["holder"]["agent_id"] = json!("the-agent");
        task["claim"]["branch"] = json!("the-branch");
        task["claim"]["worktree"] = json!("/the-worktree");
        held.payload.agent_name = Some("the-agent".into());
        let rows = [
            held,
            row("B", &["A"], &[], "in_progress", Some("the-other-session")),
        ];
        for page in both(&board(&rows)) {
            for private in ["session", "assignee", "branch", "worktree", "agent"] {
                let name = format!("the-{private}");
                assert!(!page.contains(&name), "{name}: {page}");
            }
            assert!(!page.contains("the-other-session"), "{page}");
        }
    }

    #[test]
    fn the_page_loads_nothing() {
        for placeholder in ["{{title}}", "{{stale_after}}", "{{body}}"] {
            assert_eq!(PAGE.matches(placeholder).count(), 1, "{placeholder}");
        }
        let html = render_html(&board(&sketch_rows()), local_now());
        for load in ["src=", "<link", "@import", "url(", "http://", "https://"] {
            assert!(!html.contains(load), "{load}");
        }
        let policy = "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
                      style-src 'unsafe-inline'; script-src 'unsafe-inline'\">";
        assert!(html.contains(policy));
        assert!(!html.contains("{{"), "a placeholder was left");
    }

    #[test]
    fn an_empty_project_has_a_calm_page() {
        let [html, text] = both(&board(&[]));
        assert_eq!(
            text,
            "Updated Dec 14, 14:03\n\n\
             NEEDS YOU (0)\n  Nothing waits for you.\n\n\
             WORKING (0)\n  Nothing is being worked on.\n"
        );
        assert!(html.contains(NO_QUESTION) && html.contains(NO_WORK));
        assert!(!html.contains("<details"), "{html}");
        assert!(!html.contains("<ul"), "{html}");
    }

    #[test]
    fn blocked_starts_closed_above_eight_rows() {
        for (count, opening) in [
            (8, "id=\"s-blocked\" open>"),
            (9, "id=\"s-blocked\"><summary>"),
        ] {
            let rows: Vec<_> = (0..count)
                .map(|i| row(&format!("b{i}"), &[], &[], "blocked", None))
                .collect();
            let html = render_html(&board(&rows), local_now());
            assert!(html.contains(opening), "{count}");
        }
    }

    #[test]
    fn a_time_from_another_day_names_the_day() {
        assert_eq!(clock(NOW, local_now()), "14:03");
        assert_eq!(clock(NOW - 15 * 3600, local_now()), "Dec 13, 23:03");
    }

    #[test]
    fn the_page_says_when_it_was_written() {
        let html = render_html(&board(&[]), local_now());
        let updated = "Updated <time data-at=\"1797253380\" data-kind=\"clock\" \
                       data-dated=\"Dec 14, 14:03\" title=\"December 14, 2026, 14:03\">14:03</time>";
        assert!(html.contains(updated), "{html}");
    }

    #[test]
    fn an_old_page_names_the_day_of_a_question() {
        let asked = |id: &str, seconds: i64| {
            let question = json!({ "question": "Which one?", "asked_at": stamp(seconds) });
            with_task(row(id, &[], &[], "open", None), "needs_user", question)
        };
        let rows = [asked("A", 60), asked("B", 15 * 3600)];
        let html = render_html(&board(&rows), local_now());
        for time in [
            "asked <time data-at=\"1797253320\" data-kind=\"clock\" \
             data-dated=\"Dec 14, 14:02\" title=\"December 14, 2026, 14:02\">14:02</time>",
            "asked <time data-at=\"1797199380\" data-kind=\"clock\" \
             data-dated=\"Dec 13, 23:03\" title=\"December 13, 2026, 23:03\">Dec 13, 23:03</time>",
        ] {
            assert!(html.contains(time), "{time}: {html}");
        }
    }

    #[test]
    fn four_hundred_tasks_stay_small() {
        let rows: Vec<_> = (0..400)
            .map(|i| {
                titled(
                    row(&format!("example-{i:04}"), &[], &[], "open", None),
                    &"t".repeat(80),
                )
            })
            .collect();
        let html = render_html(&board(&rows), local_now());
        assert!(html.len() < 400 * 1000, "{} bytes", html.len());
    }

    /// Whether the preview may open `copy`: opening a store writes to it, so it
    /// must not be the store at `live`, however the two paths are written.
    fn may_open(copy: &Path, live: &Path) -> Result<(), String> {
        let resolved = std::fs::canonicalize(copy)
            .map_err(|e| format!("{} cannot be resolved: {e}", copy.display()))?;
        if !resolved.is_file() {
            return Err(format!("{} is not a database file", copy.display()));
        }
        match std::fs::canonicalize(live) {
            Ok(live) if live == resolved => {
                Err(format!("{} is the live store; name a copy", copy.display()))
            }
            Ok(_) => Ok(()),
            // No live store, so nothing to protect.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{} cannot be resolved: {e}", live.display())),
        }
    }

    #[test]
    fn the_preview_opens_a_copy_and_never_the_live_store() {
        // Tests run in the package folder, so this file has a relative name.
        let live = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(may_open(&live, &live).is_err());
        assert!(may_open(Path::new("Cargo.toml"), &live).is_err());
        assert!(may_open(&live, Path::new("src/../Cargo.toml")).is_err());
        #[cfg(windows)]
        assert!(may_open(Path::new("CARGO.toml"), &live).is_err());

        let folder = tempfile::tempdir().unwrap();
        let copy = folder.path().join("ladybug.db");
        assert!(may_open(&copy, &live).is_err(), "a missing copy");
        std::fs::copy(&live, &copy).unwrap();
        assert_eq!(may_open(&copy, &live), Ok(()));
        assert!(may_open(folder.path(), &live).is_err(), "a folder");
        let none = folder.path().join("none.db");
        assert_eq!(may_open(&copy, &none), Ok(()), "no live store");
    }

    /// Writes a board to look at. Without `NEUROSTRATA_BOARD_DB` it shows the
    /// design's example. A copy of a store comes from `neurostrata-mcp backup`.
    ///
    /// ```text
    /// NEUROSTRATA_BOARD_DB=<copy of ladybug.db> NEUROSTRATA_BOARD_NAMESPACE=<project> \
    /// NEUROSTRATA_BOARD_OUT=<folder> \
    ///   cargo test --release --bin neurostrata-mcp -- --ignored --nocapture preview_a_board
    /// ```
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs NEUROSTRATA_BOARD_OUT, and NEUROSTRATA_BOARD_DB (a copy of a real store)"]
    async fn preview_a_board() {
        use crate::traits::VectorStore;
        use std::time::Instant;

        let out = std::env::var("NEUROSTRATA_BOARD_OUT").expect("NEUROSTRATA_BOARD_OUT: a folder");
        let out = Path::new(&out);
        let reading = Instant::now();
        let (namespace, rows, now) = match std::env::var("NEUROSTRATA_BOARD_DB") {
            Err(_) => ("example-project".to_string(), sketch_rows(), local_now()),
            Ok(db) => {
                let config = crate::config::Config::load()
                    .expect("the config says which store is the live one");
                may_open(Path::new(&db), &config.db_path).expect("a copy of the store");
                let dims = crate::embed::configured_dimensions().expect("the embedding width");
                let namespace = std::env::var("NEUROSTRATA_BOARD_NAMESPACE")
                    .expect("NEUROSTRATA_BOARD_NAMESPACE: the project");
                let store: std::sync::Arc<dyn VectorStore> = std::sync::Arc::new(
                    crate::store::LadybugStore::new(db.as_str(), dims).expect("open the copy"),
                );
                let rows = crate::task::task_rows(&store, &namespace).await;
                let now = chrono::Local::now().fixed_offset();
                (namespace, rows.expect("read the task rows"), now)
            }
        };
        let reading = reading.elapsed();
        let building = Instant::now();
        let board = build(&namespace, &rows, now.timestamp());
        let building = building.elapsed();
        let rendering = Instant::now();
        let (html, text) = (render_html(&board, now), render_text(&board, now));
        let rendering = rendering.elapsed();
        std::fs::create_dir_all(out).expect("create the folder");
        std::fs::write(out.join("board.html"), &html).expect("write the page");
        std::fs::write(out.join("board.txt"), &text).expect("write the text");
        eprintln!(
            "{} rows, {} bytes of HTML; read {reading:?}, built {building:?}, rendered {rendering:?}",
            rows.len(),
            html.len()
        );
    }
}
