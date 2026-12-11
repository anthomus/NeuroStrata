//! One send-once rule for every reply that carries memories: a row the
//! session's context already holds this epoch is named, not sent again.
//! Callers parse the session once (`delivery_from_args`), split their rows
//! (`split_owed`) and record what actually went out (`record_sent`).

use serde_json::Value;

use super::delivered::{delivery_key, DeliveredLedger, EpochStart, Hold, SessionScope};

/// A session's delivery state for one reply. Absent (`None` at the call
/// sites) means fail open: send everything.
pub struct Delivery<'a> {
    pub ledger: &'a DeliveredLedger,
    pub scope: SessionScope,
    /// The epoch the reply is planned in; a clear or compact ending it
    /// makes the record a no-op.
    pub epoch: u64,
    pub request: Option<String>,
    /// How what the reply records counts: at once, once the guard allowed
    /// the call (`pending`), or once the plugin showed it (Golden Rules).
    pub hold: Hold,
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
        hold: if args.get("pending").and_then(Value::as_bool) == Some(true) {
            Hold::Guard
        } else {
            Hold::Settled
        },
    })
}

/// The delivery for Golden Rules a plugin shows in a hook reply (session
/// start, `/context/owed`): the scope (`session_id`, `agent_id`; none when
/// `stateless`) and its epoch. Request ids, settlements and give-backs the
/// body carries are ignored: the daemon mints the request
/// ([`crate::context::owed::deliver_rules`]) and the plugin reports it
/// shown through `POST /context/shown`.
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
        hold: Hold::UntilShown,
    })
}

/// The delivery for an MCP reply the agent reads directly (claim, create,
/// get, snapshot). A harness plugin that can tell the agent got the reply
/// names it with `request_id` and marks the call `reply_confirmed: true`:
/// what it sends then counts only once the plugin reports that request
/// shown with the hash of the reply it got (`POST /context/shown`; the
/// tool dispatch records the hash of the text it emitted), so a reply lost
/// to a timeout, cut or cancelled leaves its rules and memories owed.
/// Without the mark the request id
/// is dropped and what the reply sends counts at once, as before: an id an
/// agent made up could never be settled. The give-back, settlement and
/// guard fields would change the ledger in ways these callers never meant;
/// they are dropped before parsing.
pub fn delivery_from_route_args<'a>(
    args: &Value,
    namespace: &str,
    ledger: &'a DeliveredLedger,
) -> Option<Delivery<'a>> {
    let mut args = args.clone();
    let confirmed = args.get("reply_confirmed").and_then(Value::as_bool) == Some(true);
    if let Some(map) = args.as_object_mut() {
        for key in ["forget_request", "settled", "pending"] {
            map.remove(key);
        }
        if !confirmed {
            map.remove("request_id");
        }
    }
    let mut d = delivery_from_args(&args, namespace, ledger)?;
    if d.request.is_some() {
        d.hold = Hold::UntilShown;
    }
    Some(d)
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
    d.ledger
        .record_held(&d.scope, Some(d.epoch), d.request.as_deref(), d.hold, keys);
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
    /// and give-backs a body carries are ignored, so a rules record it makes
    /// directly (no request) could never be settled and records nothing.
    #[test]
    fn a_rules_delivery_ignores_plugin_requests() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "rule")];
        let first = json!({"session_id": "s1", "request_id": "r1"});
        let d = rules_delivery_from_args(&first, "ns", &ledger).unwrap();
        assert!(d.request.is_none());
        assert_eq!(d.hold, Hold::UntilShown);
        record_sent(Some(&d), &sent);
        let settle = json!({"session_id": "s1", "settled": ["r1"]});
        let d = rules_delivery_from_args(&settle, "ns", &ledger);
        assert!(split_owed(d.as_ref(), sent.to_vec(), |r| r.clone())
            .1
            .is_empty());
        let stateless = json!({"session_id": "s1", "stateless": true});
        assert!(rules_delivery_from_args(&stateless, "ns", &ledger).is_none());
        assert!(rules_delivery_from_args(&json!({}), "ns", &ledger).is_none());
    }

    /// A task reply named by `request_id` counts only once the plugin
    /// reports it shown; one never reported stays owed. Without a request
    /// id it counts at once, and the give-back and settlement fields it
    /// carries change nothing.
    #[test]
    fn a_route_reply_with_a_request_counts_once_settled() {
        let ledger = DeliveredLedger::new(8);
        let sent = [row("a", "rule")];
        let held = |a: Value| {
            let d = delivery_from_args(&a, "ns", &ledger);
            split_owed(d.as_ref(), sent.to_vec(), |r| r.clone()).1
        };
        let first = json!({"session_id": "s1", "request_id": "r1", "reply_confirmed": true});
        record_sent(
            delivery_from_route_args(&first, "ns", &ledger).as_ref(),
            &sent,
        );
        assert!(held(json!({"session_id": "s1"})).is_empty(), "not got yet");
        let lost = json!({"session_id": "s1", "request_id": "r2", "reply_confirmed": true, "settled": ["r1"]});
        let d = delivery_from_route_args(&lost, "ns", &ledger);
        assert!(
            split_owed(d.as_ref(), sent.to_vec(), |r| r.clone())
                .1
                .is_empty(),
            "a route reply settles nothing"
        );
        assert!(ledger.shown("r1", None, None));
        assert_eq!(held(json!({"session_id": "s1"})), vec!["a".to_string()]);
        // Without the plugin's mark the request id is dropped: counts at once.
        let unmarked = json!({"session_id": "s3", "request_id": "r3"});
        record_sent(
            delivery_from_route_args(&unmarked, "ns", &ledger).as_ref(),
            &sent,
        );
        assert_eq!(held(json!({"session_id": "s3"})), vec!["a".to_string()]);
        let plain = json!({"session_id": "s2", "pending": true});
        record_sent(
            delivery_from_route_args(&plain, "ns", &ledger).as_ref(),
            &sent,
        );
        assert_eq!(held(json!({"session_id": "s2"})), vec!["a".to_string()]);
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
