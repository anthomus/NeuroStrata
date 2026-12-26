use super::{NEAREST_CLAIMS_POOL, NEAREST_CLAIMS_POOL_MAX};
use crate::traits::VectorStore;
use std::cmp::Ordering;
use std::sync::Arc;

/// What one nearest-rows lookup asks for.
pub(crate) struct NearestRowsQuery<'a, F: Fn(&crate::traits::RawDistanceCandidate) -> bool> {
    pub scope: crate::traits::DedupCandidateScope,
    /// Eligible rows a page needs before the pool stops growing.
    pub target: usize,
    /// Pure: no counting, no I/O.
    pub eligible: F,
    /// With a stopping distance, a page that the store ran dry on, or whose
    /// farthest row lies past it, also ends the growth and proves the
    /// lookup complete. `None` keeps the rule and fact behavior: only the
    /// target and the pool cap end it, and exhaustion is ignored.
    pub stop_distance: Option<f32>,
    /// Ids that are never offered.
    pub exclude: &'a [&'a str],
    /// A row this returns true for breaks the store's contract for the
    /// caller: the lookup stops at once, lists nothing, and names the row in
    /// `aborted_on`. `None` for the rule and fact callers.
    pub abort_on: Option<fn(&crate::traits::RawDistanceCandidate) -> bool>,
    /// With a retry, each page read is repeated while the store turn is busy
    /// before dispatch, inside the retry's window. `None` for the rule and
    /// fact callers: a busy read reports the error at once.
    pub retry: Option<crate::store::ladybug::BusyRetry>,
}

/// The answer of `nearest_rows`.
pub(crate) struct NearestRows {
    /// Eligible rows of the final pages, merged across vectors, nearest first
    /// then by id.
    pub rows: Vec<crate::traits::RawDistanceCandidate>,
    /// The final page of the last vector read, unfiltered, so a caller can
    /// count rows its own limits cut.
    pub last_page: Vec<crate::traits::RawDistanceCandidate>,
    /// A stopping distance was set and every vector's final page was either
    /// exhausted or reached past it.
    pub proven_complete: bool,
    /// The failed read's outermost text, which the rule/fact replies show.
    pub lookup_error: Option<String>,
    /// The same failure with its cause chain, for logs.
    pub lookup_error_chain: Option<String>,
    /// The id of the row `abort_on` stopped the lookup at.
    pub aborted_on: Option<String>,
}

/// The nearest rows to one or more vectors through the dedup candidate seam.
/// A row found by several vectors keeps its smallest distance. The store
/// filters after its own limit, so a page with fewer than `target` eligible
/// rows is read again, five times larger, up to NEAREST_CLAIMS_POOL_MAX rows;
/// with a stopping distance a page that proves nothing further can lie within
/// it ends the growth early. Each read replaces the one before it, so a row
/// retired or restricted between two reads is not listed from the older one.
/// One failed query keeps what the others found and reports the error.
pub(crate) async fn nearest_rows<F>(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    vectors: Vec<Vec<f32>>,
    q: NearestRowsQuery<'_, F>,
) -> NearestRows
where
    F: Fn(&crate::traits::RawDistanceCandidate) -> bool,
{
    let offered = |c: &crate::traits::RawDistanceCandidate| {
        !q.exclude.contains(&c.id.as_str()) && (q.eligible)(c)
    };
    let mut candidates: Vec<crate::traits::RawDistanceCandidate> = Vec::new();
    let mut lookup_error = None;
    let mut lookup_error_chain = None;
    let mut last_page: Vec<crate::traits::RawDistanceCandidate> = Vec::new();
    let mut proven_complete = q.stop_distance.is_some();
    let mut aborted_on = None;
    'vectors: for vector in vectors {
        let mut limit = NEAREST_CLAIMS_POOL;
        let mut page: Vec<crate::traits::RawDistanceCandidate> = Vec::new();
        let mut proven = false;
        loop {
            let read_page = || {
                store.nearest_page_by_raw_distance(
                    namespace,
                    vector.clone(),
                    crate::traits::RawDistanceQuery {
                        limit,
                        scope: q.scope.clone(),
                    },
                )
            };
            let found = match q.retry {
                Some(retry) => retry.read("reading the nearest rows", read_page).await,
                None => read_page().await,
            };
            match found {
                Ok(read) => {
                    if let Some(bad) = q
                        .abort_on
                        .and_then(|abort| read.rows.iter().find(|c| abort(c)))
                    {
                        aborted_on = Some(bad.id.clone());
                        candidates.clear();
                        last_page.clear();
                        proven_complete = false;
                        break 'vectors;
                    }
                    proven = q.stop_distance.is_some_and(|stop| {
                        read.exhausted || read.rows.iter().any(|c| c.raw_distance > stop)
                    });
                    page = read.rows;
                }
                Err(e) => {
                    // The failed read replaces the older page too: a row
                    // retired or restricted since it was read must not be
                    // listed from it.
                    page.clear();
                    proven = false;
                    lookup_error = Some(e.to_string());
                    lookup_error_chain = Some(format!("{e:#}"));
                    break;
                }
            }
            // A short page proves nothing without a stopping distance: the
            // store drops retired, archived and ingested rows after its SQL
            // cap, so only the cap stops this.
            let enough = page.iter().filter(|c| offered(c)).count() >= q.target;
            if enough || proven || limit >= NEAREST_CLAIMS_POOL_MAX {
                break;
            }
            limit = (limit * 5).min(NEAREST_CLAIMS_POOL_MAX);
        }
        proven_complete &= proven;
        last_page = page.clone();
        for c in page {
            match candidates.iter_mut().find(|seen| seen.id == c.id) {
                Some(seen) => {
                    seen.raw_distance = seen.raw_distance.min(c.raw_distance);
                    seen.payload = c.payload;
                    seen.stored_norm = c.stored_norm;
                }
                None => candidates.push(c),
            }
        }
    }
    let mut rows: Vec<crate::traits::RawDistanceCandidate> =
        candidates.into_iter().filter(|c| offered(c)).collect();
    rows.sort_by(|a, b| {
        a.raw_distance
            .partial_cmp(&b.raw_distance)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    NearestRows {
        rows,
        last_page,
        proven_complete,
        lookup_error,
        lookup_error_chain,
        aborted_on,
    }
}

/// `lookup_effective_row`, also reporting the physical id of the row that
/// answered (it differs from the spelling when the store resolved a qualified
/// id to a bare legacy row). Returns (spelling, physical id, vector, payload).
pub(crate) async fn lookup_effective_row_resolved(
    store: &dyn VectorStore,
    namespace: &str,
    id: &str,
) -> anyhow::Result<Option<(String, String, Vec<f32>, crate::traits::MemoryPayload)>> {
    let canonical = crate::domain::canonicalize_id_for_namespace(id, namespace)
        .unwrap_or_else(|_| id.to_string());
    if let Some((physical, vector, payload)) = store.get_resolved(namespace, &canonical).await? {
        return Ok(Some((canonical, physical, vector, payload)));
    }
    if canonical != id {
        if let Some((physical, vector, payload)) = store.get_resolved(namespace, id).await? {
            return Ok(Some((id.to_string(), physical, vector, payload)));
        }
    }
    Ok(None)
}
