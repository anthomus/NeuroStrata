//! The `neurostrata_session_report` entry: a lifecycle report, then its
//! file-touch recall epoch transition.

use super::*;

/// Starts the session's file-touch recall epoch over when the report says
/// its context was emptied: a start after `startup`, `clear` or `compact`,
/// or a compaction. Everything delivered before is then sent again. A
/// `resume` start, a start without a reason (a new session id has nothing
/// delivered yet) and an end keep it. Every start or compaction also marks
/// the session as reported, so claims, creates and a `task_get` may leave
/// out what it holds, until an end report. It empties the session's set and
/// never marks a memory as delivered; the caller applies it only to a
/// report whose folder check passed (F0374).
/// `namespace` is the report's namespace as the store resolves it, the
/// form a file touch keys its session by.
pub fn begin_recall_epoch(
    ev: &SessionEvent,
    namespace: &str,
    ledger: &crate::context::delivered::DeliveredLedger,
) {
    use crate::context::delivered::{EpochStart, SessionScope};
    let Some(session_id) = &ev.session_id else {
        return;
    };
    let scope = SessionScope::new(namespace, session_id, None);
    let start = match ev.kind {
        Some(SessionEventKind::Compact) => EpochStart::Compact,
        Some(SessionEventKind::Start) => ev
            .reason
            .as_deref()
            .and_then(EpochStart::parse)
            .unwrap_or(EpochStart::Resume),
        Some(SessionEventKind::End) => return ledger.end_session(&scope),
        None => return,
    };
    // The report names no agent: its subagents' scopes start over too.
    ledger.begin_session_epoch(&scope, start);
}

/// Applies one lifecycle report (the `report` argument of
/// `neurostrata_session_report`): the report itself, then the recall epoch
/// reset. The report is read leniently: a value that is not an object reads as
/// `{}`, which is skipped with `missing namespace` and resets nothing, so a
/// malformed report never fails the hook that sent it.
pub(crate) async fn handle_report(
    req: &Value,
    store: Arc<dyn VectorStore>,
    delivered: &crate::context::delivered::DeliveredLedger,
    principal: &str,
) -> Value {
    let now = chrono::Utc::now().timestamp();
    handle_report_at(req, store, delivered, principal, now).await
}

/// [`handle_report`] at a given receipt time.
pub(crate) async fn handle_report_at(
    req: &Value,
    store: Arc<dyn VectorStore>,
    delivered: &crate::context::delivered::DeliveredLedger,
    principal: &str,
    now: i64,
) -> Value {
    let empty = json!({});
    let req = if req.is_object() { req } else { &empty };
    let event = SessionEvent::from_json(req);
    let recall_only = req.get("recall_only").and_then(Value::as_bool) == Some(true);
    if recall_only {
        // A session the plugin does not report on (a child, another folder):
        // its recall epoch starts over and nothing else is applied. The
        // folder check runs first: a report from a folder the namespace does
        // not own neither resets an epoch nor is applied (F0374).
        return match report_namespace_checked(&event, &store).await {
            Ok(resolved_namespace) => {
                // As the caller, like a tool call: both must reach the
                // same scope. Resolved to the stored namespace id so the
                // reset reaches the scope a file touch recorded (#666 V20).
                crate::server::as_principal(principal, || {
                    begin_recall_epoch(&event, &resolved_namespace, delivered)
                });
                json!({"ok": true, "recall_only": true})
            }
            Err(reason) => json!({
                "ok": reason != FOLDER_NOT_AUTHORIZED,
                "did": [],
                "skipped": reason,
                "recall_only": true,
            }),
        };
    }
    let mut replayed_end = false;
    let reply = apply_session_event(
        event.clone(),
        store.clone(),
        principal,
        now,
        &mut replayed_end,
    )
    .await;
    // The reset runs only for a report the daemon did not refuse: a skipped
    // report applies nothing, not even an epoch reset (F0374). Resolve to
    // the stored namespace id so it reaches the scope a file touch recorded
    // (#666 V20). An end the claims took as a replay of one already applied
    // leaves the ledger too: the session may have resumed since, and ending
    // it again would resend everything it holds on every file touch.
    if reply.get("skipped").is_none_or(Value::is_null) && !replayed_end {
        if let Some(namespace) = event
            .namespace
            .as_deref()
            .filter(|ns| crate::server::check_namespace_arg(ns).is_ok())
        {
            let resolved_namespace = crate::server::resolve_namespace(&store, namespace).await;
            crate::server::as_principal(principal, || {
                begin_recall_epoch(&event, &resolved_namespace, delivered)
            });
        }
    }
    reply
}
