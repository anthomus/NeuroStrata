//! The Golden Rule re-read that runs before the shared session file is saved,
//! and the order of those re-reads. The re-read happens before
//! `SESSION_FILE_LOCK` (no store read under the lock, #517), so two refreshes
//! can reach the lock out of order; the ticket taken before each re-read lets
//! the later re-read's list win.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use super::qualifies_as_golden_rule;
use crate::traits::{MemoryPayload, SearchResult, VectorStore};

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);

/// The newest re-read list saved for each session file (project root and
/// namespace), with its ticket.
type NewestByFile = HashMap<(PathBuf, String), (u64, Vec<SearchResult>)>;

static NEWEST_SAVED: LazyLock<Mutex<NewestByFile>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Taken just before a refresh re-reads the rules: a later ticket means a
/// later re-read.
pub(super) fn take_ticket() -> u64 {
    NEXT_TICKET.fetch_add(1, Ordering::SeqCst)
}

/// Under `SESSION_FILE_LOCK`: the rules this refresh should write. When a
/// refresh with a later ticket has already reached the lock for this file,
/// its list is returned instead of this refresh's older one; otherwise this
/// list is recorded as the newest and returned.
pub(super) fn newest(
    project_root: &Path,
    namespace: &str,
    ticket: u64,
    rules: Vec<SearchResult>,
) -> Vec<SearchResult> {
    let mut saved = NEWEST_SAVED.lock().unwrap_or_else(|e| e.into_inner());
    let key = (project_root.to_path_buf(), namespace.to_string());
    match saved.get(&key) {
        Some((newer, list)) if *newer > ticket => list.clone(),
        _ => {
            saved.insert(key, (ticket, rules.clone()));
            rules
        }
    }
}

/// Re-read the Golden Rule rows just before the shared session file is
/// saved: a rule restricted, retired or no longer qualifying since it was
/// collected must not be written into `.NeuroStrata/active_session.json`.
/// `None` when a read fails: the caller leaves the file as it is, because
/// every hook and the OpenCode prefix read their rules from it (rule 361a8ae3).
pub(super) async fn revalidate_public_golden_rules(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    golden_rules: &[SearchResult],
) -> Option<Vec<SearchResult>> {
    if golden_rules.is_empty() {
        return Some(Vec::new());
    }
    let ids: Vec<String> = golden_rules.iter().map(|r| r.id.clone()).collect();
    let mut kept: std::collections::HashMap<String, MemoryPayload> =
        std::collections::HashMap::new();
    let mut namespaces: Vec<&str> = vec!["global"];
    if namespace != "global" {
        namespaces.push(namespace);
    }
    for ns in namespaces {
        match store.get_many(&[ns], &ids).await {
            Ok(rows) => {
                for (id, payload) in rows {
                    if !kept.contains_key(&id)
                        && qualifies_as_golden_rule(ns, &payload)
                        && !crate::rebac::is_restricted(&payload.metadata)
                    {
                        kept.insert(id, payload);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    namespace = %namespace,
                    error = %err,
                    "could not re-verify Golden Rules; leaving the session file as it is"
                );
                return None;
            }
        }
    }
    Some(
        golden_rules
            .iter()
            .filter_map(|r| {
                let payload = kept.get(&r.id)?;
                Some(SearchResult {
                    id: r.id.clone(),
                    score: r.score,
                    payload: payload.clone(),
                    evidence: None,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(id: &str) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            score: 1.0,
            payload: MemoryPayload {
                content: format!("rule {id}"),
                user_id: "owner".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            },
            evidence: None,
        }
    }

    fn ids(rules: &[SearchResult]) -> Vec<&str> {
        rules.iter().map(|r| r.id.as_str()).collect()
    }

    /// Refresh A re-reads first and stalls; the rule retires; refresh B
    /// re-reads and saves. When A reaches the lock it writes B's list, not
    /// the retired rule.
    #[test]
    fn an_older_reread_writes_the_newer_list() {
        let root = Path::new("/tmp/rule-reread-older");
        let a = take_ticket();
        let b = take_ticket();
        assert_eq!(ids(&newest(root, "ns", b, vec![rule("kept")])), ["kept"]);
        let written = newest(root, "ns", a, vec![rule("retired"), rule("kept")]);
        assert_eq!(ids(&written), ["kept"]);
    }

    /// In order, each refresh writes its own list; other files are apart.
    #[test]
    fn refreshes_in_order_write_their_own_lists() {
        let root = Path::new("/tmp/rule-reread-in-order");
        let a = take_ticket();
        assert_eq!(ids(&newest(root, "ns", a, vec![rule("one")])), ["one"]);
        let b = take_ticket();
        assert_eq!(ids(&newest(root, "ns", b, vec![rule("two")])), ["two"]);
        let c = take_ticket();
        let other = Path::new("/tmp/rule-reread-other");
        assert_eq!(ids(&newest(other, "ns", c, vec![rule("own")])), ["own"]);
        assert_eq!(ids(&newest(root, "other-ns", a, vec![rule("x")])), ["x"]);
    }
}
