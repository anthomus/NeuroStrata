//! One send-once rule for every reply that carries memories: a row the
//! session's context already holds this epoch is named, not sent again.
//! Callers parse the session once (`delivery_from_args`), split their rows
//! (`split_owed`) and record what actually went out (`record_sent`).

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use super::delivered::{delivery_key, DeliveredLedger, EpochStart, SessionScope};

/// Rows a reply with a delivery sent whole, and rows it named by id because
/// the context already held them: the savings send-once pays. Process-wide,
/// reset on restart, read at `/bus/metrics` under `send_once`.
static ROWS_SENT: AtomicU64 = AtomicU64::new(0);
static ROWS_HELD: AtomicU64 = AtomicU64::new(0);

/// `{"rows_sent", "rows_held"}`: the send-once counters.
pub fn metrics_snapshot() -> Value {
    json!({
        "rows_sent": ROWS_SENT.load(Ordering::Relaxed),
        "rows_held": ROWS_HELD.load(Ordering::Relaxed),
    })
}

/// A session's delivery state for one reply. Absent (`None` at the call
/// sites) means fail open: send everything.
pub struct Delivery<'a> {
    pub ledger: &'a DeliveredLedger,
    pub scope: SessionScope,
    /// The epoch the reply is planned in; a clear or compact ending it
    /// makes the record a no-op.
    pub epoch: u64,
    pub request: Option<String>,
    /// The guard may still deny the call: what the reply records counts
    /// once settled, or after the settle window.
    pub pending: bool,
}

pub(crate) fn text_arg<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Reads `session_id`, `agent_id`, `stateless`, `request_id`, `pending`,
/// `forget_request` and `settled`; applies the give-backs and settlements
/// the call carries; and opens the epoch with `Resume` (a new epoch begins
/// with the lifecycle report, not here). `None` without a session id, or
/// when `stateless` (the session is named only to credit the lookup).
pub fn delivery_from_args<'a>(
    args: &Value,
    namespace: &str,
    ledger: &'a DeliveredLedger,
) -> Option<Delivery<'a>> {
    let stateless = args.get("stateless").and_then(Value::as_bool) == Some(true);
    if stateless {
        return None;
    }
    let session_id = text_arg(args, "session_id")?;
    let scope = SessionScope::new(namespace, session_id, text_arg(args, "agent_id"));
    // One request, or several: give-backs that failed earlier are resent
    // together with the next call.
    let given_back: Vec<&str> = match args.get("forget_request") {
        Some(Value::String(r)) => vec![r.as_str()],
        Some(Value::Array(rs)) => rs.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for request in given_back.into_iter().filter(|r| !r.is_empty()) {
        ledger.forget_request(&scope, request);
    }
    // Pending calls the guard allowed: their keys now count.
    if let Some(Value::Array(settled)) = args.get("settled") {
        for request in settled.iter().filter_map(Value::as_str) {
            ledger.settle(&scope, request);
        }
    }
    let epoch = ledger.begin_epoch(&scope, EpochStart::Resume);
    Some(Delivery {
        ledger,
        scope,
        epoch,
        request: text_arg(args, "request_id").map(String::from),
        pending: args.get("pending").and_then(Value::as_bool) == Some(true),
    })
}

/// The delivery for Golden Rules a plugin shows in a hook reply (session
/// start, `/context/owed`): the scope (`session_id`, `agent_id`; none when
/// `stateless`) and its epoch. Request ids, settlements and give-backs the
/// body carries are ignored: what the daemon answers counts at once.
pub fn rules_delivery_from_args<'a>(
    args: &Value,
    namespace: &str,
    ledger: &'a DeliveredLedger,
) -> Option<Delivery<'a>> {
    if args.get("stateless").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let session_id = text_arg(args, "session_id")?;
    let scope = SessionScope::new(namespace, session_id, text_arg(args, "agent_id"));
    let epoch = ledger.begin_epoch(&scope, EpochStart::Resume);
    Some(Delivery {
        ledger,
        scope,
        epoch,
        request: None,
        pending: false,
    })
}

/// The delivery for an MCP reply the agent reads directly (claim, create,
/// get, snapshot): what it sends counts at once. No guard step and nothing
/// to settle, so the request, give-back, settlement and guard fields would
/// change the ledger in ways those callers never meant; they are dropped
/// before parsing.
pub fn delivery_from_route_args<'a>(
    args: &Value,
    namespace: &str,
    ledger: &'a DeliveredLedger,
) -> Option<Delivery<'a>> {
    let mut args = args.clone();
    if let Some(map) = args.as_object_mut() {
        for key in ["forget_request", "settled", "request_id", "pending"] {
            map.remove(key);
        }
    }
    delivery_from_args(&args, namespace, ledger)
}

/// Splits `rows` into those owed whole and the ids already delivered
/// (each once, in first-seen order). `key` gives `(id, content)` as the
/// agent reads it. Without a delivery every row is owed.
pub fn split_owed<T>(
    d: Option<&Delivery>,
    rows: Vec<T>,
    key: impl Fn(&T) -> (String, String),
) -> (Vec<T>, Vec<String>) {
    split_owed_keyed(d, rows, |row| {
        let (id, content) = key(row);
        let k = delivery_key(&id, &content);
        (id, k)
    })
}

/// [`split_owed`] with the ledger key given directly: `key` returns
/// `(id, ledger key)`.
pub fn split_owed_keyed<T>(
    d: Option<&Delivery>,
    rows: Vec<T>,
    key: impl Fn(&T) -> (String, String),
) -> (Vec<T>, Vec<String>) {
    let Some(d) = d else {
        return (rows, Vec::new());
    };
    let before = rows.len();
    let mut owed = Vec::with_capacity(rows.len());
    let mut held: Vec<String> = Vec::new();
    for row in rows {
        let (id, k) = key(&row);
        if d.ledger.is_delivered(&d.scope, &k) {
            if !held.contains(&id) {
                held.push(id);
            }
        } else {
            owed.push(row);
        }
    }
    // Counted per row omitted, duplicate ids included: each was text not sent.
    ROWS_HELD.fetch_add((before - owed.len()) as u64, Ordering::Relaxed);
    ROWS_SENT.fetch_add(owed.len() as u64, Ordering::Relaxed);
    (owed, held)
}

/// Records the `(id, content)` rows that actually went out whole.
pub fn record_sent(d: Option<&Delivery>, sent: &[(String, String)]) {
    let keys: Vec<String> = sent.iter().map(|(id, c)| delivery_key(id, c)).collect();
    record_keys(d, &keys);
}

/// Records ledger `keys` as sent.
pub fn record_keys(d: Option<&Delivery>, keys: &[String]) {
    let Some(d) = d else { return };
    d.ledger.record(
        &d.scope,
        Some(d.epoch),
        d.request.as_deref(),
        d.pending,
        keys,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(id: &str, text: &str) -> (String, String) {
        (id.to_string(), text.to_string())
    }

    fn args() -> Value {
        json!({"session_id": "s1"})
    }

    #[test]
    fn split_owed_sends_all_without_a_scope() {
        let rows = vec![row("a", "x"), row("b", "y")];
        let (owed, held) = split_owed(None, rows.clone(), |r| r.clone());
        assert_eq!(owed, rows);
        assert!(held.is_empty());
    }

    #[test]
    fn split_owed_omits_a_row_already_recorded_this_epoch() {
        let ledger = DeliveredLedger::new(8);
        let a = args();
        let d = delivery_from_args(&a, "ns", &ledger);
        let rows = vec![row("a", "x")];
        let (owed, held) = split_owed(d.as_ref(), rows.clone(), |r| r.clone());
        assert_eq!(owed, rows);
        assert!(held.is_empty());
        record_sent(d.as_ref(), &rows);
        let (owed, held) = split_owed(d.as_ref(), rows, |r| r.clone());
        assert!(owed.is_empty());
        assert_eq!(held, vec!["a".to_string()]);
    }

    /// Every row a delivery holds back moves the `rows_held` counter.
    #[test]
    fn held_rows_are_counted() {
        let ledger = DeliveredLedger::new(8);
        let a = args();
        let d = delivery_from_args(&a, "ns", &ledger);
        let rows = vec![row("a", "x"), row("b", "y")];
        record_sent(d.as_ref(), &rows);
        let held_before = metrics_snapshot()["rows_held"].as_u64().unwrap();
        let (owed, _) = split_owed(d.as_ref(), rows, |r| r.clone());
        assert!(owed.is_empty());
        // Other tests may count concurrently: the counter only grows.
        assert!(metrics_snapshot()["rows_held"].as_u64().unwrap() >= held_before + 2);
    }

    #[test]
    fn a_changed_text_is_owed_again() {
        let ledger = DeliveredLedger::new(8);
        let a = args();
        let d = delivery_from_args(&a, "ns", &ledger);
        record_sent(d.as_ref(), &[row("a", "x")]);
        let (owed, held) = split_owed(d.as_ref(), vec![row("a", "x2")], |r| r.clone());
        assert_eq!(owed, vec![row("a", "x2")]);
        assert!(held.is_empty());
    }

    #[test]
    fn settled_and_forgotten_requests_reach_the_ledger_through_the_arguments() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "x")];
        let first = json!({"session_id": "s1", "request_id": "r1", "pending": true});
        let d = delivery_from_args(&first, "ns", &ledger);
        record_sent(d.as_ref(), &sent);
        let held = |d: &Option<Delivery>| split_owed(d.as_ref(), sent.to_vec(), |r| r.clone()).1;
        // A pending record does not count until settled.
        assert!(held(&d).is_empty());
        let settle = json!({"session_id": "s1", "settled": ["r1"]});
        let d = delivery_from_args(&settle, "ns", &ledger);
        assert_eq!(held(&d), vec!["a".to_string()]);
        // Giving the request back (string form) drops what it recorded.
        let forget = json!({"session_id": "s1", "forget_request": "r1"});
        let d = delivery_from_args(&forget, "ns", &ledger);
        assert!(held(&d).is_empty());
    }

    /// The array form of forget_request, the form the plugin sends, gives
    /// back each request it names.
    #[test]
    fn forget_request_takes_an_array() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "x")];
        for request in ["r1", "r2"] {
            let a = json!({"session_id": "s1", "request_id": request});
            record_sent(delivery_from_args(&a, "ns", &ledger).as_ref(), &sent);
        }
        let forget = json!({"session_id": "s1", "forget_request": ["r1", "r2"]});
        let d = delivery_from_args(&forget, "ns", &ledger);
        assert!(split_owed(d.as_ref(), sent.to_vec(), |r| r.clone())
            .1
            .is_empty());
    }

    /// A rules delivery names the scope only: the request ids, settlements
    /// and give-backs a body carries are ignored, and what it records
    /// counts at once.
    #[test]
    fn a_rules_delivery_ignores_plugin_requests() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "rule")];
        let first = json!({"session_id": "s1", "request_id": "r1", "pending": true});
        let d = rules_delivery_from_args(&first, "ns", &ledger).unwrap();
        assert!(d.request.is_none());
        assert!(!d.pending);
        record_sent(Some(&d), &sent);
        let forget = json!({"session_id": "s1", "forget_request": ["r1"]});
        let d = rules_delivery_from_args(&forget, "ns", &ledger);
        assert_eq!(
            split_owed(d.as_ref(), sent.to_vec(), |r| r.clone()).1,
            vec!["a".to_string()]
        );
        let stateless = json!({"session_id": "s1", "stateless": true});
        assert!(rules_delivery_from_args(&stateless, "ns", &ledger).is_none());
        assert!(rules_delivery_from_args(&json!({}), "ns", &ledger).is_none());
    }

    /// A task reply counts at once: the request, give-back, settlement and
    /// guard fields it carries change nothing, `reply_confirmed` included.
    #[test]
    fn a_route_reply_counts_at_once() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "rule")];
        let held = |a: Value| {
            let d = delivery_from_args(&a, "ns", &ledger);
            split_owed(d.as_ref(), sent.to_vec(), |r| r.clone()).1
        };
        for (session, extra) in [
            ("s1", json!({"request_id": "r1", "reply_confirmed": true})),
            ("s2", json!({"request_id": "r2", "pending": true})),
            ("s3", json!({"forget_request": ["r9"], "settled": ["r9"]})),
        ] {
            let mut args = json!({"session_id": session});
            for (k, v) in extra.as_object().unwrap() {
                args[k] = v.clone();
            }
            let d = delivery_from_route_args(&args, "ns", &ledger).unwrap();
            assert!(d.request.is_none() && !d.pending, "{args}");
            record_sent(Some(&d), &sent);
            assert_eq!(held(json!({"session_id": session})), vec!["a".to_string()]);
        }
    }

    #[test]
    fn delivery_from_args_is_none_when_stateless() {
        let ledger = DeliveredLedger::new(8);
        let a = json!({"session_id": "s1", "stateless": true});
        assert!(delivery_from_args(&a, "ns", &ledger).is_none());
        assert!(delivery_from_args(&json!({}), "ns", &ledger).is_none());
        assert!(delivery_from_args(&args(), "ns", &ledger).is_some());
    }
}
