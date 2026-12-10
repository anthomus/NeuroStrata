//! Which Golden Rules a tool hook still owes a session. The plugin names the
//! rules its context should hold; the ledger answers which of them this
//! session (and agent) has not been sent in this epoch, and records them as
//! sent. No store access: the plugin already holds the rule text.

use serde_json::{json, Value};

use super::delivered::DeliveredLedger;
use super::send_once::{delivery_from_args, record_sent, split_owed, text_arg};

/// `{namespace, session_id, agent_id?, rules: [{id, content}]}` in, `{owed:
/// [id], epoch}` out. `Err` is a malformed body; the plugin then sends the
/// rules as it would with the daemon away.
pub fn owed_rules(body: &Value, ledger: &DeliveredLedger) -> Result<Value, String> {
    let namespace = text_arg(body, "namespace").ok_or("namespace is required")?;
    let rules = body
        .get("rules")
        .and_then(Value::as_array)
        .ok_or("rules must be an array")?
        .iter()
        .map(
            |r| match (text_arg(r, "id"), r.get("content").and_then(Value::as_str)) {
                (Some(id), Some(content)) => Ok((id.to_string(), content.to_string())),
                _ => Err("each rule needs an id and a content".to_string()),
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    // A stateless call or one without a session cannot be tracked: the
    // plugin sends everything then, so there is nothing to answer.
    let delivery =
        delivery_from_args(body, namespace, ledger).ok_or("a tracked session_id is required")?;
    let (owed, _held) = split_owed(Some(&delivery), rules, |r| r.clone());
    record_sent(Some(&delivery), &owed);
    let mut ids: Vec<String> = Vec::new();
    for (id, _) in owed {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(json!({"owed": ids, "epoch": delivery.epoch}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(
        ledger: &DeliveredLedger,
        session: &str,
        agent: Option<&str>,
        rules: &[(&str, &str)],
    ) -> Vec<String> {
        let mut body = json!({
            "namespace": "ns",
            "session_id": session,
            "rules": rules.iter().map(|(i, c)| json!({"id": i, "content": c})).collect::<Vec<_>>(),
        });
        if let Some(a) = agent {
            body["agent_id"] = json!(a);
        }
        let reply = owed_rules(&body, ledger).unwrap();
        serde_json::from_value(reply["owed"].clone()).unwrap()
    }

    #[test]
    fn owed_returns_each_rule_once_per_scope() {
        let ledger = DeliveredLedger::new(8);
        let rules = [("a", "one"), ("b", "two")];
        assert_eq!(call(&ledger, "s1", None, &rules), vec!["a", "b"]);
        assert!(call(&ledger, "s1", None, &rules).is_empty());
    }

    #[test]
    fn owed_treats_an_edited_rule_as_new() {
        let ledger = DeliveredLedger::new(8);
        call(&ledger, "s1", None, &[("a", "one"), ("b", "two")]);
        let again = call(&ledger, "s1", None, &[("a", "one, reworded"), ("b", "two")]);
        assert_eq!(again, vec!["a"]);
    }

    #[test]
    fn owed_scopes_are_per_session_and_agent() {
        let ledger = DeliveredLedger::new(8);
        let rules = [("a", "one")];
        call(&ledger, "s1", None, &rules);
        assert_eq!(call(&ledger, "s2", None, &rules), vec!["a"]);
        assert_eq!(call(&ledger, "s1", Some("sub"), &rules), vec!["a"]);
        assert!(call(&ledger, "s1", Some("sub"), &rules).is_empty());
        assert!(call(&ledger, "s1", None, &rules).is_empty());
    }

    #[test]
    fn owed_rejects_a_body_it_cannot_track() {
        let ledger = DeliveredLedger::new(8);
        let no_session = json!({"namespace": "ns", "rules": []});
        assert!(owed_rules(&no_session, &ledger).is_err());
        let bad_rule = json!({"namespace": "ns", "session_id": "s", "rules": [{"id": "a"}]});
        assert!(owed_rules(&bad_rule, &ledger).is_err());
    }
}
