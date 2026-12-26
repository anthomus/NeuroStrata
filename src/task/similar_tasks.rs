//! The open tasks that look like the same work as a task just created.
//!
//! `task_create` only warns: the new task is always created, and this module
//! answers with the matching open tasks or a short reason it could not look.
//! The cutoff was measured on the built-in model's unit-length embeddings, so
//! detection runs only for that model and only for a unit-length query.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::machine::Status;
use super::typed_reads::AncestorSets;
use super::{claim, gate};
use crate::traits::{
    DedupCandidateScope, MemoryPayload, RawDistanceCandidate, TaskCheckRead, TaskCheckRequest,
    VectorStore, BUILTIN_EMBEDDING_IDENTITY, TASK_LOOKUP_UNSUPPORTED,
};

pub(crate) const MIN_COSINE: f32 = 0.75;
pub(crate) const LISTED: usize = 3;
pub(crate) const CHECKED: usize = 10;
pub(crate) const BYTES: usize = 2048;
pub(crate) const DEADLINE: Duration = Duration::from_secs(2);
pub(crate) const CHANGED_SCORE_EPS: f32 = 1e-4;

const TITLE_BYTES: usize = 240;
const ASSIGNEE_BYTES: usize = 64;
/// The largest stored norm the store's unit tolerance (1e-3) admits.
const NORM_EDGE: f64 = 1.001;
/// The reply object holds the array one level deep, two spaces per level.
const REPLY_INDENT: usize = 2;

const NOTE: &str = "These open tasks look like the same work as the task you just created. Read them with neurostrata_task_get before going on.";
const OTHER_MODEL: &str =
    "the similarity cutoff was measured only for the built-in embedding model";
const UNCALIBRATED: &str = "the similarity cutoff is not calibrated for this embedder";
const TIMED_OUT: &str = "the similar-task search timed out";
/// The walk failed a read or went past `MAX_PARENT_CHAIN`.
const TREE_UNWALKED: &str = "could not walk the new task's parent tree";
const LOOKUP_FAILED: &str = "the similar-task lookup failed";
const LOOKUP_UNSUPPORTED: &str = "this store does not support the similar-task lookup";
const NO_NORMS: &str = "the store did not report the stored vector lengths";
const ROW_UNREADABLE: &str = "could not read a matching task";
const PARENT_UNREADABLE: &str = "could not read a matching task's parent";
const ASSEMBLY_FAILED: &str = "could not assemble the similar-task list";

/// The cosine of a stored row to a unit query, from their Euclidean
/// distance `d` and the row's norm `n`: (1 + n² − d²) / (2n).
pub(crate) fn cosine_from_distance(d: f32, stored_norm: f32) -> f32 {
    let d = f64::from(d);
    let n = f64::from(stored_norm);
    ((1.0 + n * n - d * d) / (2.0 * n)) as f32
}

/// The distance past which no row inside the norm tolerance can reach the
/// cutoff: d² ≤ 1 + n² − 1.5n is largest at the tolerance's upper edge.
pub(crate) fn stop_distance() -> f32 {
    (1.0 + NORM_EDGE * NORM_EDGE - 1.5 * NORM_EDGE).sqrt() as f32
}

/// What detection found: the rows to name, or a short reason it failed.
#[derive(Debug)]
pub(crate) enum SimilarTasks {
    Listed {
        rows: Vec<Value>,
        dropped: usize,
        incomplete: bool,
    },
    /// A short reason with no store internals.
    Failed(String),
}

/// Writes exactly one of `similar_tasks` (with its note, dropped count and
/// incomplete flag when they apply) or `similar_tasks_error` into the reply.
pub(crate) fn insert_into_reply(reply: &mut Value, found: SimilarTasks) {
    let Some(obj) = reply.as_object_mut() else {
        return;
    };
    for key in [
        "similar_tasks",
        "similar_tasks_note",
        "similar_tasks_dropped",
        "similar_tasks_incomplete",
        "similar_tasks_error",
    ] {
        obj.remove(key);
    }
    match found {
        SimilarTasks::Listed {
            rows,
            dropped,
            incomplete,
        } => {
            let named = !rows.is_empty();
            obj.insert("similar_tasks".to_string(), Value::Array(rows));
            if named {
                obj.insert("similar_tasks_note".to_string(), json!(NOTE));
            }
            if dropped > 0 {
                obj.insert("similar_tasks_dropped".to_string(), json!(dropped));
            }
            if incomplete {
                obj.insert("similar_tasks_incomplete".to_string(), json!(true));
            }
        }
        SimilarTasks::Failed(reason) => {
            obj.insert("similar_tasks_error".to_string(), json!(reason));
        }
    }
}

#[cfg(test)]
type RawScoreObserver = Box<dyn Fn(&str, f32) + Send + Sync>;

#[cfg(test)]
static RAW_SCORE_OBSERVER: std::sync::Mutex<Option<RawScoreObserver>> = std::sync::Mutex::new(None);

/// Test-only: sees every candidate's score right after it is computed, before
/// any filter, ranking or rounding.
#[cfg(test)]
pub(crate) fn set_raw_score_observer(f: Box<dyn Fn(&str, f32) + Send + Sync>) {
    *RAW_SCORE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

#[cfg(test)]
pub(crate) fn clear_raw_score_observer() {
    *RAW_SCORE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Test-only: when set, detection returns an empty list without looking, so
/// the live measurement can time `task_create` with and without it.
#[cfg(test)]
pub(crate) static DETECTION_OFF: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test-only: how long each nearest-rows lookup (the store turns) took.
#[cfg(test)]
pub(crate) static LOOKUP_TIMES: std::sync::Mutex<Vec<Duration>> = std::sync::Mutex::new(Vec::new());

/// Test-only: how long each phase of a detection took, by phase name, for the
/// live phase-split measurement.
#[cfg(test)]
pub(crate) static PHASE_TIMES: std::sync::Mutex<Vec<(&'static str, Duration)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn phase_done(label: &'static str, started: std::time::Instant) {
    PHASE_TIMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((label, started.elapsed()));
}

fn observe_raw_score(_id: &str, _score: f32) {
    #[cfg(test)]
    {
        if let Some(f) = RAW_SCORE_OBSERVER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            f(_id, _score);
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Test-only: how long the assembly step sleeps before it works.
    static ASSEMBLY_STALL: Duration;
}

fn assembly_stall() -> Option<Duration> {
    #[cfg(test)]
    {
        ASSEMBLY_STALL.try_with(|d| *d).ok()
    }
    #[cfg(not(test))]
    {
        None
    }
}

fn failed(reason: &str, detail: &str) -> SimilarTasks {
    tracing::warn!("similar-task detection failed: {reason}: {detail}");
    SimilarTasks::Failed(reason.to_string())
}

/// A failure that repeats on every create for a store, such as another
/// embedding model: logged at debug so it does not flood the log.
fn declined(reason: &str, detail: &str) -> SimilarTasks {
    tracing::debug!("similar-task detection declined: {reason}: {detail}");
    SimilarTasks::Failed(reason.to_string())
}

/// A `Task` candidate without its stored norm: the store broke its contract.
fn lacks_stored_norm(c: &RawDistanceCandidate) -> bool {
    c.stored_norm.is_none()
}

/// The open tasks that look like the same work as `new_id`, whose title the
/// store embedded as `vector`. Never fails the caller: a problem comes back as
/// `Failed` with a short reason. One deadline covers all of it.
pub(crate) async fn find_similar_tasks(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    new_id: &str,
    vector: &[f32],
    principal: &str,
) -> SimilarTasks {
    #[cfg(test)]
    if DETECTION_OFF.load(std::sync::atomic::Ordering::SeqCst) {
        return SimilarTasks::Listed {
            rows: Vec::new(),
            dropped: 0,
            incomplete: false,
        };
    }
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let now = chrono::Utc::now().timestamp();
    // One window for every read of this check, equal to the deadline: a read
    // that finds the store turn busy is retried inside it, never past it.
    let retry = crate::store::ladybug::BusyRetry::with_window(DEADLINE);
    let found = match tokio::time::timeout_at(
        deadline,
        search(store, namespace, new_id, vector, principal, now, retry),
    )
    .await
    {
        Err(_) => return failed(TIMED_OUT, "the deadline passed before the checks ended"),
        Ok(Err(failure)) => return failure,
        Ok(Ok(found)) => found,
    };
    #[cfg(test)]
    let started = std::time::Instant::now();
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    let stall = assembly_stall();
    let listed =
        match super::bounded_blocking(left, "assembling the similar-task list", move || {
            if let Some(stall) = stall {
                std::thread::sleep(stall);
            }
            Ok(assemble(found, now))
        })
        .await
        {
            Ok(listed) => listed,
            Err(e) if e.starts_with("timed out") => failed(TIMED_OUT, &e),
            Err(e) => failed(ASSEMBLY_FAILED, &e),
        };
    #[cfg(test)]
    phase_done("assembly", started);
    listed
}

/// The accepted rows, best first, before the byte budget is applied.
struct Found {
    rows: Vec<(String, MemoryPayload, f32)>,
    oversized: usize,
    incomplete: bool,
}

async fn search(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    new_id: &str,
    vector: &[f32],
    principal: &str,
    now: i64,
    retry: crate::store::ladybug::BusyRetry,
) -> Result<Found, SimilarTasks> {
    #[cfg(test)]
    let started = std::time::Instant::now();
    // A failed identity read is a store error, not another model: it is
    // retried like every other read and reported as the lookup failing.
    let identity = retry
        .read("reading the embedding identity", || {
            store.embedding_identity()
        })
        .await
        .map_err(|e| {
            failed(
                LOOKUP_FAILED,
                &format!("reading the embedding identity: {e:#}"),
            )
        })?;
    #[cfg(test)]
    phase_done("identity", started);
    if identity.as_deref() != Some(BUILTIN_EMBEDDING_IDENTITY) {
        return Err(declined(
            OTHER_MODEL,
            &format!("store identity {identity:?}"),
        ));
    }
    let Some(query) = unit_query(vector) else {
        return Err(failed(UNCALIBRATED, "query vector not unit length"));
    };
    #[cfg(test)]
    let started = std::time::Instant::now();
    let ancestors =
        super::typed_reads::task_ancestors_retrying(store, namespace, new_id, Some(retry))
            .await
            .map_err(|e| failed(TREE_UNWALKED, &e))?;
    #[cfg(test)]
    phase_done("ancestors", started);
    let screen = Screen {
        new_id,
        ancestors: &ancestors,
        principal,
        now,
    };
    #[cfg(test)]
    let lookup_started = std::time::Instant::now();
    let nearest = crate::server::nearest_rows(
        store,
        namespace,
        vec![query.clone()],
        crate::server::NearestRowsQuery {
            scope: DedupCandidateScope::Task,
            target: CHECKED,
            eligible: |c: &RawDistanceCandidate| screen.candidate(c) == Verdict::Eligible,
            stop_distance: Some(stop_distance()),
            exclude: &[],
            abort_on: Some(lacks_stored_norm as fn(&RawDistanceCandidate) -> bool),
            retry: Some(retry),
        },
    )
    .await;
    #[cfg(test)]
    {
        LOOKUP_TIMES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(lookup_started.elapsed());
        phase_done("lookup", lookup_started);
    }
    if let Some(id) = nearest.aborted_on {
        return Err(failed(NO_NORMS, &format!("row '{id}' has no stored norm")));
    }
    if let Some(e) = nearest.lookup_error {
        // The trait defaults return exactly this text; `nearest_rows` keeps
        // only the error's text, so it is matched whole.
        let reason = if e == TASK_LOOKUP_UNSUPPORTED {
            LOOKUP_UNSUPPORTED
        } else {
            LOOKUP_FAILED
        };
        return Err(failed(
            reason,
            nearest.lookup_error_chain.as_deref().unwrap_or(&e),
        ));
    }
    for c in &nearest.last_page {
        let Some(norm) = c.stored_norm else {
            return Err(failed(
                NO_NORMS,
                &format!("row '{}' has no stored norm", c.id),
            ));
        };
        observe_raw_score(&c.id, cosine_from_distance(c.raw_distance, norm));
    }
    // Counted once each from the final page, unverified: they never reach
    // the per-row checks.
    let oversized = nearest
        .last_page
        .iter()
        .filter(|c| screen.candidate(c) == Verdict::Oversized)
        .count();
    let mut passing: Vec<(f32, &RawDistanceCandidate)> = nearest
        .rows
        .iter()
        .filter_map(|c| scored_cosine(c).map(|score| (score, c)))
        .collect();
    passing.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    #[cfg(test)]
    let checks_started = std::time::Instant::now();
    let mut rows = Vec::new();
    let mut checked = 0usize;
    while rows.len() < LISTED && checked < CHECKED && checked < passing.len() {
        // With `need` names still open, the one-by-one order reads each of
        // the next `need` rows whatever the rows before it say, so their
        // point reads can share one store turn without reading a row it
        // would not reach.
        let need = (LISTED - rows.len())
            .min(CHECKED - checked)
            .min(passing.len() - checked);
        let chunk = &passing[checked..checked + need];
        let reads = read_ahead(store, namespace, chunk, retry).await?;
        for ((score, c), read) in chunk.iter().zip(reads) {
            checked += 1;
            if let Some(fresh) =
                check(store, namespace, &screen, &query, c, *score, retry, read).await?
            {
                rows.push((c.id.clone(), fresh, *score));
            }
        }
    }
    #[cfg(test)]
    phase_done("checks", checks_started);
    let unchecked_left = passing.len() > checked;
    let incomplete =
        rows.len() < LISTED && ((checked == CHECKED && unchecked_left) || !nearest.proven_complete);
    Ok(Found {
        rows,
        oversized,
        incomplete,
    })
}

/// The query as a copy normalized to exactly unit length, if the raw vector
/// is finite and already unit length within the store's tolerance.
fn unit_query(raw: &[f32]) -> Option<Vec<f32>> {
    if raw.is_empty() || raw.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let norm = raw
        .iter()
        .map(|x| f64::from(*x).powi(2))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || !crate::store::ladybug::is_unit_norm(norm as f32) {
        return None;
    }
    Some(raw.iter().map(|x| (f64::from(*x) / norm) as f32).collect())
}

/// A candidate's cosine from the lookup, if its stored norm is unit length.
fn scored_cosine(c: &RawDistanceCandidate) -> Option<f32> {
    c.stored_norm
        .filter(|n| crate::store::ladybug::is_unit_norm(*n))
        .map(|n| cosine_from_distance(c.raw_distance, n))
}

/// A freshly read row's cosine to the unit query, from its own vector.
fn fresh_cosine(query: &[f32], vector: &[f32]) -> Option<f32> {
    if query.len() != vector.len() {
        return None;
    }
    let norm = vector
        .iter()
        .map(|x| f64::from(*x).powi(2))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || !crate::store::ladybug::is_unit_norm(norm as f32) {
        return None;
    }
    let dot: f64 = query
        .iter()
        .zip(vector)
        .map(|(q, v)| f64::from(*q) * f64::from(*v))
        .sum();
    Some((dot / norm) as f32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Eligible,
    /// Passes every check but is too large to show on its own.
    Oversized,
    Ineligible,
}

/// The checks that read only the candidate's own row. Pure: no I/O, no
/// counting, so the lookup loop may call it as often as it likes.
struct Screen<'a> {
    new_id: &'a str,
    ancestors: &'a AncestorSets,
    principal: &'a str,
    now: i64,
}

impl Screen<'_> {
    fn candidate(&self, c: &RawDistanceCandidate) -> Verdict {
        self.verdict(&c.id, &c.payload, scored_cosine(c))
    }

    fn verdict(&self, id: &str, payload: &MemoryPayload, cosine: Option<f32>) -> Verdict {
        let Some(cosine) = cosine.filter(|c| *c >= MIN_COSINE) else {
            return Verdict::Ineligible;
        };
        // Borrowed, not copied into a search result: the lookup screens up
        // to 500 rows several times each, outside any blocking bound.
        let eligible = gate::is_task_payload(payload)
            && strict_status(payload).is_some_and(|s| s != Status::Done)
            && !gate::is_retired(&payload.metadata, self.now)
            && !crate::lexical::archived_flag(&payload.metadata)
            && crate::rebac::can_read_memory(self.principal, &payload.user_id, &payload.metadata)
            && id != self.new_id
            && !self.ancestors.spellings.contains(id)
            && !self.ancestors.physical.contains(id);
        if !eligible {
            return Verdict::Ineligible;
        }
        if reply_array_bytes(&[entry(id, payload, cosine, self.now)]) > BYTES {
            return Verdict::Oversized;
        }
        Verdict::Eligible
    }
}

/// The stored status, read strictly: a missing, malformed or unknown
/// `task.status` is no status (the default listing reads it as open).
fn strict_status(payload: &MemoryPayload) -> Option<Status> {
    payload
        .metadata
        .get("task")
        .and_then(|t| t.get("status"))
        .and_then(Value::as_str)
        .and_then(Status::parse)
}

/// Whether a candidate's id may be read at all; a row that fails this is
/// skipped without a read.
fn readable_id(id: &str, namespace: &str) -> bool {
    crate::domain::validate_id(id).is_ok()
        && crate::domain::validate_id_for_namespace(id, namespace).is_ok()
}

/// The point reads of the next rows to check, in one store turn when the
/// store can batch them: one entry per row, `None` for a row the check reads
/// itself (an unreadable id, or a store without the batch).
async fn read_ahead(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    chunk: &[(f32, &RawDistanceCandidate)],
    retry: crate::store::ladybug::BusyRetry,
) -> Result<Vec<Option<TaskCheckRead>>, SimilarTasks> {
    let none = || chunk.iter().map(|_| None).collect::<Vec<_>>();
    let requests: Vec<TaskCheckRequest> = chunk
        .iter()
        .filter(|(_, c)| readable_id(&c.id, namespace))
        .map(|(_, c)| TaskCheckRequest {
            id: c.id.clone(),
            spellings: super::typed_reads::task_spellings(namespace, &c.id),
        })
        .collect();
    if requests.is_empty() {
        return Ok(none());
    }
    let batch = match retry
        .read("reading similar tasks", || {
            store.task_check_reads(namespace, &requests)
        })
        .await
    {
        Err(e) => return Err(failed(ROW_UNREADABLE, &format!("{e:#}"))),
        Ok(None) => return Ok(none()),
        Ok(Some(batch)) => batch,
    };
    // A batch cut short by a failed read ends at that row's entry. A row
    // whose read found a busy turn before dispatch (a legacy-alias reload,
    // say) is handed back, so its check reads it under the same retry as the
    // one-by-one reads; the rows after a cut are read the same way.
    let mut batch = batch.into_iter();
    Ok(chunk
        .iter()
        .map(|(_, c)| {
            if readable_id(&c.id, namespace) {
                batch.next().filter(|read| !read_found_busy(read))
            } else {
                None
            }
        })
        .collect())
}

/// Whether one of a batched row's reads met a busy store turn before it
/// was dispatched, which the one-by-one reads would have retried.
fn read_found_busy(read: &TaskCheckRead) -> bool {
    let busy = crate::store::ladybug::is_store_busy_pre_dispatch;
    read.answered.as_ref().err().is_some_and(busy) || matches!(&read.fresh, Some(Err(e)) if busy(e))
}

/// The per-row checks that read the store, the last look at a candidate.
/// `Ok(None)` skips it; a failed read fails detection. `read` holds the
/// row's point reads when they were made ahead; otherwise they are made here.
#[allow(clippy::too_many_arguments)]
async fn check(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    screen: &Screen<'_>,
    query: &[f32],
    c: &RawDistanceCandidate,
    score: f32,
    retry: crate::store::ladybug::BusyRetry,
    read: Option<TaskCheckRead>,
) -> Result<Option<MemoryPayload>, SimilarTasks> {
    let id = c.id.as_str();
    if !readable_id(id, namespace) {
        return Ok(None);
    }
    let (lookup, read_fresh) = match read {
        Some(read) => (
            read.answered.map(super::typed_reads::task_lookup_of),
            read.fresh,
        ),
        None => (
            retry
                .read("reading a similar task", || {
                    super::typed_reads::resolve_task_row_typed(store, namespace, id)
                })
                .await,
            None,
        ),
    };
    match lookup {
        Err(e) => return Err(failed(ROW_UNREADABLE, &format!("{e:#}"))),
        Ok(super::TaskLookup::Found { spelling, .. }) if spelling == id => {}
        Ok(_) => return Ok(None),
    }
    // `task_row_still_eligible` matches the exact id, so a row it returns is
    // the physical row that was scored: an alias answering the same spelling
    // with another row never gets past it.
    let fresh_read = match read_fresh {
        Some(fresh) => fresh,
        None => {
            retry
                .read("rechecking a similar task", || {
                    store.task_row_still_eligible(namespace, id)
                })
                .await
        }
    };
    let (vector, fresh) = match fresh_read {
        // The trait default for a store with the lookup but not this read.
        Err(e) if e.to_string() == TASK_LOOKUP_UNSUPPORTED => {
            return Err(failed(LOOKUP_UNSUPPORTED, &format!("{e:#}")))
        }
        Err(e) => return Err(failed(ROW_UNREADABLE, &format!("{e:#}"))),
        Ok(None) => return Ok(None),
        Ok(Some(row)) => row,
    };
    let fresh_score = fresh_cosine(query, &vector);
    if screen.verdict(id, &fresh, fresh_score) != Verdict::Eligible
        || fresh.content != c.payload.content
        || fresh_score.is_none_or(|f| (f - score).abs() > CHANGED_SCORE_EPS)
    {
        return Ok(None);
    }
    if super::follow_up_is_staged(&fresh) {
        let Some(parent) = super::spawned_from_of(&fresh) else {
            return Ok(None);
        };
        match retry
            .read("reading a follow-up's parent", || {
                super::follow_up_status(store, namespace, id, &parent)
            })
            .await
        {
            Err(e) => return Err(failed(PARENT_UNREADABLE, &format!("{e:#}"))),
            Ok(super::FollowUp::Committed) => {}
            Ok(_) => return Ok(None),
        }
    }
    Ok(Some(fresh))
}

/// One reply row: `{id, title, status, assignee, held, created_at,
/// similarity}`, plus `title_truncated` when the title was cut.
fn entry(id: &str, payload: &MemoryPayload, cosine: f32, now: i64) -> Value {
    let task = payload.metadata.get("task");
    let (title, title_cut) = super::truncate_on_grapheme_boundary(&payload.content, TITLE_BYTES);
    let assignee = claim::legacy_view_of(task).assignee.map(|a| {
        super::truncate_on_grapheme_boundary(a, ASSIGNEE_BYTES)
            .0
            .to_string()
    });
    let view = claim::view_of(task, now);
    let held = !view["holder"].is_null() && view["live"] == json!(true) && view["ended"].is_null();
    let created_at = task
        .and_then(|t| t.get("created_at"))
        .and_then(Value::as_str)
        .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok());
    let similarity = (f64::from(cosine) * 100.0).round() / 100.0;
    let mut row = json!({
        "id": id,
        "title": title,
        "status": strict_status(payload).map(|s| s.as_str()),
        "assignee": assignee,
        "held": held,
        "created_at": created_at,
        "similarity": similarity,
    });
    if title_cut {
        row["title_truncated"] = json!(true);
    }
    row
}

/// The bytes the array takes in the pretty-printed reply, where it sits one
/// level deep: every line after the first carries the reply's indentation.
fn reply_array_bytes(rows: &[Value]) -> usize {
    let text = serde_json::to_string_pretty(rows).unwrap_or_default();
    text.len() + REPLY_INDENT * text.matches('\n').count()
}

/// Builds the reply rows and drops the lowest until the array fits.
fn assemble(found: Found, now: i64) -> SimilarTasks {
    let mut rows: Vec<Value> = found
        .rows
        .iter()
        .map(|(id, payload, score)| entry(id, payload, *score, now))
        .collect();
    let mut dropped = found.oversized;
    while reply_array_bytes(&rows) > BYTES {
        rows.pop();
        dropped += 1;
    }
    SimilarTasks::Listed {
        rows,
        dropped,
        incomplete: found.incomplete,
    }
}

#[cfg(test)]
mod tests;
