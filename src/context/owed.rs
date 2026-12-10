//! Which Golden Rules a session (and agent) still owes its context, from the
//! daemon's own current rules. Session start (`attach_golden_rules`) and the
//! tool hooks' `/context/owed` both go through [`current_golden_rules`] and
//! [`deliver_rules`], so both key the same text and a rule reworded
//! mid-session reaches every live scope whole, once.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::delivered::DeliveredLedger;
use super::send_once::{delivery_from_args, record_sent, split_owed, Delivery};

/// How long a namespace's rules are served from memory. A rule changed in
/// the store reaches the tool hooks within this time.
pub const GOLDEN_RULES_TTL: Duration = Duration::from_secs(60);

type Rules = Vec<(String, String)>;

/// Per-namespace cache of the current Golden Rules as `(id, content)`.
#[derive(Clone, Default)]
pub struct GoldenRuleCache {
    entries: Arc<Mutex<HashMap<String, (Instant, Rules)>>>,
}

impl GoldenRuleCache {
    /// The cached rules of `namespace` while younger than `ttl`, else what
    /// `load` returns (cached from `now`). A failed load is returned as the
    /// error and not cached, so the next call reads again. The lock is not
    /// held across `load`.
    pub async fn get_or_load<F, Fut>(
        &self,
        namespace: &str,
        now: Instant,
        ttl: Duration,
        load: F,
    ) -> Result<Rules, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Rules, String>>,
    {
        let fresh = self
            .entries
            .lock()
            .ok()
            .and_then(|e| e.get(namespace).cloned())
            .filter(|(at, _)| now.saturating_duration_since(*at) < ttl);
        if let Some((_, rules)) = fresh {
            return Ok(rules);
        }
        let rules = load().await?;
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(namespace.to_string(), (now, rules.clone()));
        }
        Ok(rules)
    }
}

/// The current Golden Rules of `namespace` (already resolved), whole. `Err`
/// when a store read failed: nothing is cached then, and callers send no
/// rules rather than a partial list.
pub async fn current_golden_rules(
    store: &Arc<dyn crate::traits::VectorStore>,
    cache: &GoldenRuleCache,
    namespace: &str,
) -> Result<Rules, String> {
    cache
        .get_or_load(namespace, Instant::now(), GOLDEN_RULES_TTL, || async {
            let (rows, failed) =
                crate::task::collect_golden_rules_checked(store, namespace, None).await;
            if failed {
                return Err(format!("could not read the Golden Rules of '{namespace}'"));
            }
            Ok(rows
                .into_iter()
                .map(|r| (r.id, r.payload.content))
                .collect())
        })
        .await
}

/// Splits `rules` into those the delivery's scope is owed and the ids it
/// holds, records the owed ones as sent, and returns `([{id, content}],
/// [id])` for a reply. Without a delivery every rule is owed and nothing is
/// recorded.
pub fn deliver_rules(delivery: Option<&Delivery>, rules: Rules) -> (Vec<Value>, Vec<String>) {
    let (owed, held) = split_owed(delivery, rules, |r| r.clone());
    record_sent(delivery, &owed);
    let owed = owed
        .iter()
        .map(|(id, content)| json!({ "id": id, "content": content }))
        .collect();
    (owed, held)
}

/// `{namespace, session_id, agent_id?}` in; the reply of `/context/owed`
/// out: `{golden_rules: [{id, content}], already_delivered: [id], epoch}`.
/// `namespace` is the resolved one and `rules` its current rules. `Err` is a
/// body that names no tracked session; the plugin then sends no rules block.
pub fn owed_reply(
    body: &Value,
    namespace: &str,
    rules: Rules,
    ledger: &DeliveredLedger,
) -> Result<Value, String> {
    // This route has no guard step and no give-backs: those fields would
    // change the ledger in ways its caller never meant, so they are dropped.
    let mut args = body.clone();
    if let Some(map) = args.as_object_mut() {
        for key in ["forget_request", "settled", "request_id", "pending"] {
            map.remove(key);
        }
    }
    let delivery =
        delivery_from_args(&args, namespace, ledger).ok_or("a tracked session_id is required")?;
    let (owed, held) = deliver_rules(Some(&delivery), rules);
    Ok(json!({
        "golden_rules": owed,
        "already_delivered": held,
        "epoch": delivery.epoch,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn rules(rows: &[(&str, &str)]) -> Rules {
        rows.iter()
            .map(|(i, c)| (i.to_string(), c.to_string()))
            .collect()
    }

    fn call(
        ledger: &DeliveredLedger,
        session: &str,
        agent: Option<&str>,
        rows: &[(&str, &str)],
    ) -> Vec<String> {
        let mut body = json!({"namespace": "ns", "session_id": session});
        if let Some(a) = agent {
            body["agent_id"] = json!(a);
        }
        let reply = owed_reply(&body, "ns", rules(rows), ledger).unwrap();
        reply["golden_rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn owed_returns_each_rule_once_per_scope() {
        let ledger = DeliveredLedger::new(8);
        let rows = [("a", "one"), ("b", "two")];
        assert_eq!(call(&ledger, "s1", None, &rows), vec!["a", "b"]);
        assert!(call(&ledger, "s1", None, &rows).is_empty());
    }

    #[test]
    fn owed_treats_an_edited_rule_as_new() {
        let ledger = DeliveredLedger::new(8);
        call(&ledger, "s1", None, &[("a", "one"), ("b", "two")]);
        let again = call(&ledger, "s1", None, &[("a", "one, reworded"), ("b", "two")]);
        assert_eq!(again, vec!["a"]);
    }

    #[test]
    fn owed_sends_a_reworded_rule_whole_once() {
        let ledger = DeliveredLedger::new(8);
        call(&ledger, "s1", None, &[("a", "one")]);
        let body = json!({"namespace": "ns", "session_id": "s1"});
        let v2 = rules(&[("a", "one, reworded in full")]);
        let reply = owed_reply(&body, "ns", v2.clone(), &ledger).unwrap();
        assert_eq!(
            reply["golden_rules"],
            json!([{"id": "a", "content": "one, reworded in full"}])
        );
        let again = owed_reply(&body, "ns", v2, &ledger).unwrap();
        assert_eq!(again["golden_rules"], json!([]));
        assert_eq!(again["already_delivered"], json!(["a"]));
    }

    #[test]
    fn owed_scopes_are_per_session_and_agent() {
        let ledger = DeliveredLedger::new(8);
        let rows = [("a", "one")];
        call(&ledger, "s1", None, &rows);
        assert_eq!(call(&ledger, "s2", None, &rows), vec!["a"]);
        assert_eq!(call(&ledger, "s1", Some("sub"), &rows), vec!["a"]);
        assert!(call(&ledger, "s1", Some("sub"), &rows).is_empty());
        assert!(call(&ledger, "s1", None, &rows).is_empty());
    }

    #[test]
    fn owed_ignores_give_backs_and_pending_flags() {
        let ledger = DeliveredLedger::new(8);
        let body = json!({
            "namespace": "ns", "session_id": "s1", "pending": true,
            "request_id": "r1", "forget_request": "r1", "settled": ["r1"],
        });
        let first = owed_reply(&body, "ns", rules(&[("a", "one")]), &ledger).unwrap();
        assert_eq!(first["golden_rules"][0]["id"], json!("a"));
        // Recorded as settled despite `pending`, and not given back.
        assert!(call(&ledger, "s1", None, &[("a", "one")]).is_empty());
    }

    #[test]
    fn owed_rejects_a_body_without_a_tracked_session() {
        let ledger = DeliveredLedger::new(8);
        let body = json!({"namespace": "ns"});
        assert!(owed_reply(&body, "ns", rules(&[]), &ledger).is_err());
    }

    #[tokio::test]
    async fn current_golden_rules_caches_for_the_ttl() {
        let cache = GoldenRuleCache::default();
        let loads = AtomicUsize::new(0);
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);
        let load = |text: &'static str| {
            let loads = &loads;
            move || async move {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(rules(&[("a", text)]))
            }
        };
        let first = cache.get_or_load("ns", t0, ttl, load("v1")).await;
        let cached = cache
            .get_or_load("ns", t0 + Duration::from_secs(59), ttl, load("v2"))
            .await;
        assert_eq!(first, cached);
        assert_eq!(first, Ok(rules(&[("a", "v1")])));
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        let reloaded = cache
            .get_or_load("ns", t0 + Duration::from_secs(61), ttl, load("v2"))
            .await;
        assert_eq!(reloaded, Ok(rules(&[("a", "v2")])));
        assert_eq!(loads.load(Ordering::SeqCst), 2);
        // Another namespace has its own entry.
        cache.get_or_load("other", t0, ttl, load("v1")).await;
        assert_eq!(loads.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_failed_load_is_not_cached() {
        let cache = GoldenRuleCache::default();
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);
        let failed = cache
            .get_or_load("ns", t0, ttl, || async { Err("busy".to_string()) })
            .await;
        assert_eq!(failed, Err("busy".to_string()));
        let next = cache
            .get_or_load("ns", t0, ttl, || async { Ok(rules(&[("a", "v1")])) })
            .await;
        assert_eq!(next, Ok(rules(&[("a", "v1")])));
    }
}
