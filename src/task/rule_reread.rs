//! The Golden Rule re-read just before the shared session file is saved.

use super::qualifies_as_golden_rule;
use crate::traits::{MemoryPayload, SearchResult, VectorStore};
use std::sync::Arc;

/// Re-read the Golden Rule rows just before the shared session file is
/// saved: a rule restricted, retired or no longer qualifying since it was
/// collected must not be written into `.NeuroStrata/active_session.json`.
/// A rule whose namespace cannot be re-read keeps the version just collected,
/// so a failed read never writes the file with no rules (every hook and the
/// OpenCode prefix read their rules from it, rule 361a8ae3); a rule that a
/// read which did succeed shows retired or restricted is still dropped.
pub(super) async fn revalidate_public_golden_rules(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    golden_rules: &[SearchResult],
) -> Vec<SearchResult> {
    if golden_rules.is_empty() {
        return Vec::new();
    }
    let ids: Vec<String> = golden_rules.iter().map(|r| r.id.clone()).collect();
    let mut kept: std::collections::HashMap<String, MemoryPayload> =
        std::collections::HashMap::new();
    let mut dropped: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failed: Vec<&str> = Vec::new();
    let mut namespaces: Vec<&str> = vec!["global"];
    if namespace != "global" {
        namespaces.push(namespace);
    }
    for ns in namespaces {
        match store.get_many(&[ns], &ids).await {
            Ok(rows) => {
                for (id, payload) in rows {
                    if qualifies_as_golden_rule(ns, &payload)
                        && !crate::rebac::is_restricted(&payload.metadata)
                    {
                        kept.entry(id).or_insert(payload);
                    } else {
                        dropped.insert(id);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    namespace = %ns,
                    error = %err,
                    "could not re-verify Golden Rules; keeping the rules just collected"
                );
                failed.push(ns);
            }
        }
    }
    // A collected rule the reads did not return is kept unverified only when
    // a namespace it can count in failed: a project Golden Rule is pinned, so
    // an unpinned rule comes from `global` alone.
    let unverified = |r: &SearchResult| {
        !dropped.contains(&r.id)
            && failed
                .iter()
                .any(|ns| qualifies_as_golden_rule(ns, &r.payload))
    };
    let mut kept_unverified: Vec<&str> = Vec::new();
    let rules = golden_rules
        .iter()
        .filter_map(|r| match kept.get(&r.id) {
            Some(payload) => Some(SearchResult {
                id: r.id.clone(),
                score: r.score,
                payload: payload.clone(),
                evidence: None,
            }),
            None if unverified(r) => {
                kept_unverified.push(&r.id);
                Some(r.clone())
            }
            None => None,
        })
        .collect();
    if !kept_unverified.is_empty() {
        tracing::warn!(ids = ?kept_unverified, "Golden Rules kept without a re-read");
    }
    rules
}
