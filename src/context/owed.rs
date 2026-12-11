//! Which Golden Rules a session (and agent) still owes its context, from the
//! daemon's own current rules. Session start (`attach_golden_rules`) and the
//! tool hooks' `/context/owed` both go through [`current_golden_rules`] and
//! [`deliver_rules`], so both key the same whole text and a rule reworded
//! mid-session reaches every live scope once. Both fit what they send to
//! the limits the plugin renders with ([`RuleFit`]): a hook shows each rule
//! cut, its id the pointer to the whole text.
//!
//! A rule counts as delivered only once the plugin showed it: both routes
//! record what they send under the caller's `request_id` as unshown
//! ([`rules_delivery_from_args`]), and the plugin settles that request on its
//! next call, only after the rules went out in a hook reply. A request never
//! settled (a lost reply, a timeout, a reply no hook showed) leaves its rules
//! owed.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::delivered::{cut_delivery_key, delivery_key, DeliveredLedger};
use super::send_once::{record_keys, rules_delivery_from_args, split_owed_keyed, Delivery};

/// How long a namespace's rules are served from memory. A rule changed in
/// the store reaches the tool hooks within this time.
pub const GOLDEN_RULES_TTL: Duration = Duration::from_secs(60);

type Rules = Vec<(String, String)>;

/// What a rule line costs in a hook reply beyond its id and text: the
/// plugin renders each as `  - {id} | {text}\n`.
const RULE_LINE_OVERHEAD: usize = 8;

/// One namespace's cached rules: when they were read, and the ticket of the
/// load that read them (loads take tickets in the order they start).
struct Entry {
    at: Instant,
    ticket: u64,
    rules: Rules,
}

#[derive(Default)]
struct Entries {
    next_ticket: u64,
    by_namespace: HashMap<String, Entry>,
}

/// Per-namespace cache of the current Golden Rules as `(id, content)`.
#[derive(Clone, Default)]
pub struct GoldenRuleCache {
    entries: Arc<Mutex<Entries>>,
}

impl GoldenRuleCache {
    /// The cached rules of `namespace` while younger than `ttl`, else what
    /// `load` returns (cached from `now`). A failed load is returned as the
    /// error and not cached, so the next call reads again. The lock is not
    /// held across `load`, so loads overlap: one that started before the
    /// cached entry's load does not replace it (it may have read older
    /// rules).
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
        let ticket = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = entries
                .by_namespace
                .get(namespace)
                .filter(|e| now.saturating_duration_since(e.at) < ttl)
            {
                return Ok(entry.rules.clone());
            }
            entries.next_ticket += 1;
            entries.next_ticket
        };
        let rules = load().await?;
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let newer_cached = entries
            .by_namespace
            .get(namespace)
            .is_some_and(|e| e.ticket > ticket);
        if !newer_cached {
            entries.by_namespace.insert(
                namespace.to_string(),
                Entry {
                    at: now,
                    ticket,
                    rules: rules.clone(),
                },
            );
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

/// The limits a hook renders Golden Rules with, as the plugin names them in
/// its request: the bytes its rules block has for rule lines (`block`), and
/// the bytes of each rule's text it shows (`per_rule`; the rest is cut, and
/// the line's id points to the whole text). The daemon fits rules to the
/// plugin's own limits, so what it records is what the hook shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleFit {
    pub block: usize,
    pub per_rule: Option<usize>,
}

/// The limits a body names: `block_key` for the block, `rule_max_bytes` for
/// each rule. None without a block limit (every owed rule is sent).
pub fn rule_fit_arg(body: &Value, block_key: &str) -> Option<RuleFit> {
    max_bytes_arg(body, block_key).map(|block| RuleFit {
        block,
        per_rule: max_bytes_arg(body, "rule_max_bytes"),
    })
}

/// The whitespace JavaScript's `String.prototype.trim` removes: Unicode
/// White_Space without U+0085, plus U+FEFF.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// The bytes of `text` once the plugin escaped it: it writes each `%`, `[`,
/// `]`, CR and LF as a three-byte `%XX` (`wsEscapeFrameToken`), so rule text
/// cannot forge a frame line.
fn escaped_len(text: &str) -> usize {
    text.len()
        + 2 * text
            .bytes()
            .filter(|b| matches!(b, b'%' | b'[' | b']' | b'\r' | b'\n'))
            .count()
}

/// The bytes of one rule's line as the plugin renders it in a hook's rules
/// block: the text with CRLF made LF and trimmed, cut to `per_rule` bytes on
/// a character boundary, then the id and the text escaped. This is the cost
/// side of the plugin's rule line (`wsRuleLine` in plugins/core); a test
/// there checks that a rendered block never passes the limit it asked for.
fn rule_line_bytes(id: &str, content: &str, per_rule: Option<usize>) -> usize {
    let normalized = content.replace("\r\n", "\n");
    let text = js_trim(&normalized);
    let shown = match per_rule {
        Some(max) if text.len() > max => {
            let mut end = 0;
            for (at, c) in text.char_indices() {
                if at + c.len_utf8() > max {
                    break;
                }
                end = at + c.len_utf8();
            }
            &text[..end]
        }
        _ => text,
    };
    RULE_LINE_OVERHEAD + escaped_len(id) + escaped_len(shown)
}

/// Whether a hook shows `content` cut: its trimmed text is longer than the
/// plugin's per-rule limit, as [`rule_line_bytes`] cuts it.
fn shown_cut(content: &str, per_rule: Option<usize>) -> bool {
    per_rule.is_some_and(|max| js_trim(&content.replace("\r\n", "\n")).len() > max)
}

/// The rules a reply sends now: as many of `owed` as fit the plugin's `fit`,
/// each costing its line as the hook renders it, in order, skipping one that
/// does not fit for a later one that does. A rule that does not fit is not
/// sent: it stays owed, its id returned for a later reply. Without `fit`
/// every owed rule is sent.
fn fit_rules(owed: Rules, fit: Option<RuleFit>) -> (Rules, Vec<String>) {
    let Some(fit) = fit else {
        return (owed, Vec::new());
    };
    let mut used = 0usize;
    let mut sent = Rules::new();
    let mut left_out = Vec::new();
    for (id, content) in owed {
        let cost = rule_line_bytes(&id, &content, fit.per_rule);
        if used + cost <= fit.block {
            used += cost;
            sent.push((id, content));
        } else {
            left_out.push(id);
        }
    }
    (sent, left_out)
}

/// The rules a reply carries: `golden_rules` (`[{id, content}]`, the whole
/// text; the hook shows each cut to the plugin's per-rule limit),
/// `already_delivered` (ids the scope holds) and `left_out` (ids still owed
/// that did not fit; the next reply sends them).
pub struct RuleReply {
    pub golden_rules: Vec<Value>,
    pub already_delivered: Vec<String>,
    pub left_out: Vec<String>,
}

/// Splits `rules` into those the delivery's scope is owed and the ids it
/// holds, keeps the owed ones that fit `fit`, and records those as sent.
/// Without a delivery every rule is owed and nothing is recorded. A rule the
/// hook shows cut is recorded under [`cut_delivery_key`]: hooks hold it as
/// shown, while task replies still owe it whole.
pub fn deliver_rules(delivery: Option<&Delivery>, rules: Rules, fit: Option<RuleFit>) -> RuleReply {
    let (owed, mut held) =
        split_owed_keyed(delivery, rules, |(id, c)| (id.clone(), delivery_key(id, c)));
    let (owed, held_cut) = split_owed_keyed(delivery, owed, |(id, c)| {
        (id.clone(), cut_delivery_key(id, c))
    });
    for id in held_cut {
        if !held.contains(&id) {
            held.push(id);
        }
    }
    let (sent, left_out) = fit_rules(owed, fit);
    let per_rule = fit.and_then(|f| f.per_rule);
    let keys: Vec<String> = sent
        .iter()
        .map(|(id, c)| {
            if shown_cut(c, per_rule) {
                cut_delivery_key(id, c)
            } else {
                delivery_key(id, c)
            }
        })
        .collect();
    record_keys(delivery, &keys);
    RuleReply {
        golden_rules: sent
            .iter()
            .map(|(id, content)| json!({ "id": id, "content": content }))
            .collect(),
        already_delivered: held,
        left_out,
    }
}

/// The byte budget a body asks for (`max_bytes`), if any.
pub fn max_bytes_arg(body: &Value, key: &str) -> Option<usize> {
    body.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

/// `{namespace, session_id, agent_id?, request_id, settled?, max_bytes?,
/// rule_max_bytes?}` in (`max_bytes` and `rule_max_bytes` are the plugin's
/// rules-block and per-rule limits, see [`RuleFit`]); the reply of `/context/owed` out: `{golden_rules: [{id, content}],
/// already_delivered: [id], left_out: [id], epoch}`. `namespace` is the
/// resolved one and `rules` its current rules. What goes out counts once the
/// plugin settles `request_id`. `Err` is a body that names no tracked
/// session; the plugin then sends the frame's own rules.
pub fn owed_reply(
    body: &Value,
    namespace: &str,
    rules: Rules,
    ledger: &DeliveredLedger,
) -> Result<Value, String> {
    let delivery = rules_delivery_from_args(body, namespace, ledger)
        .ok_or("a tracked session_id is required")?;
    let reply = deliver_rules(Some(&delivery), rules, rule_fit_arg(body, "max_bytes"));
    Ok(json!({
        "golden_rules": reply.golden_rules,
        "already_delivered": reply.already_delivered,
        "left_out": reply.left_out,
        "epoch": delivery.epoch,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::delivered::SessionScope;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn rules(rows: &[(&str, &str)]) -> Rules {
        rows.iter()
            .map(|(i, c)| (i.to_string(), c.to_string()))
            .collect()
    }

    fn ids(reply: &Value, key: &str) -> Vec<String> {
        reply[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.get("id").unwrap_or(r).as_str().unwrap().to_string())
            .collect()
    }

    fn body(session: &str, agent: Option<&str>, request: &str) -> Value {
        let mut body = json!({"namespace": "ns", "session_id": session, "request_id": request});
        if let Some(a) = agent {
            body["agent_id"] = json!(a);
        }
        body
    }

    /// One hook call whose reply the plugin showed: the ids it got. The
    /// plugin settles the request on its next call; settled here at once.
    fn call(
        ledger: &DeliveredLedger,
        session: &str,
        agent: Option<&str>,
        rows: &[(&str, &str)],
    ) -> Vec<String> {
        let request = uuid::Uuid::new_v4().to_string();
        let reply = owed_reply(&body(session, agent, &request), "ns", rules(rows), ledger).unwrap();
        ledger.settle(&SessionScope::new("ns", session, agent), &request);
        ids(&reply, "golden_rules")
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
        let v2 = rules(&[("a", "one, reworded in full")]);
        let reply = owed_reply(&body("s1", None, "r2"), "ns", v2.clone(), &ledger).unwrap();
        assert_eq!(
            reply["golden_rules"],
            json!([{"id": "a", "content": "one, reworded in full"}])
        );
        let mut next = body("s1", None, "r3");
        next["settled"] = json!(["r2"]);
        let again = owed_reply(&next, "ns", v2, &ledger).unwrap();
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

    /// A reply the plugin never showed (it timed out, or the hook dropped
    /// it) is never settled: the next call gets the rules again, whole.
    #[test]
    fn owed_rules_count_only_once_the_plugin_settles_them() {
        let ledger = DeliveredLedger::new(8);
        let rows = rules(&[("a", "one")]);
        let lost = owed_reply(&body("s1", None, "r1"), "ns", rows.clone(), &ledger).unwrap();
        assert_eq!(ids(&lost, "golden_rules"), vec!["a"]);
        // The plugin timed out on r1 and never settles it.
        let next = owed_reply(&body("s1", None, "r2"), "ns", rows.clone(), &ledger).unwrap();
        assert_eq!(ids(&next, "golden_rules"), vec!["a"], "{next}");
        // r2 was shown: the plugin settles it on its next call.
        let mut settle = body("s1", None, "r3");
        settle["settled"] = json!(["r2"]);
        let after = owed_reply(&settle, "ns", rows.clone(), &ledger).unwrap();
        assert!(ids(&after, "golden_rules").is_empty(), "{after}");
        // A body without a request id records nothing: the rules stay owed.
        let ledger = DeliveredLedger::new(8);
        let plain = json!({"namespace": "ns", "session_id": "s1"});
        owed_reply(&plain, "ns", rows.clone(), &ledger).unwrap();
        let again = owed_reply(&plain, "ns", rows, &ledger).unwrap();
        assert_eq!(ids(&again, "golden_rules"), vec!["a"]);
    }

    /// Rules go out within the plugin's block; the rest stay owed, named in
    /// `left_out`, and the next reply sends them. Only what was sent is
    /// recorded. A rule that does not fit is not sent, not even alone.
    #[test]
    fn owed_splits_an_oversize_rule_set_across_replies() {
        let ledger = DeliveredLedger::new(8);
        let (a, b, c) = ("a".repeat(100), "b".repeat(100), "c".repeat(100));
        let rows = rules(&[("a", &a), ("b", &b), ("c", &c)]);
        let mut first = body("s1", None, "r1");
        first["max_bytes"] = json!(230);
        let reply = owed_reply(&first, "ns", rows.clone(), &ledger).unwrap();
        assert_eq!(ids(&reply, "golden_rules"), vec!["a", "b"], "{reply}");
        assert_eq!(reply["golden_rules"][0]["content"], json!(a), "whole");
        assert_eq!(reply["left_out"], json!(["c"]));
        let mut second = body("s1", None, "r2");
        second["settled"] = json!(["r1"]);
        second["max_bytes"] = json!(230);
        let reply = owed_reply(&second, "ns", rows.clone(), &ledger).unwrap();
        assert_eq!(ids(&reply, "golden_rules"), vec!["c"], "{reply}");
        assert_eq!(reply["left_out"], json!([]));
        assert_eq!(reply["already_delivered"], json!(["a", "b"]));
        let mut tiny = body("s2", None, "r1");
        tiny["max_bytes"] = json!(10);
        let reply = owed_reply(&tiny, "ns", rows, &ledger).unwrap();
        assert!(ids(&reply, "golden_rules").is_empty(), "{reply}");
        assert_eq!(reply["left_out"], json!(["a", "b", "c"]));
    }

    /// The fit counts each rule as the hook shows it: cut to the plugin's
    /// per-rule bytes, and with `%`, `[` and `]` escaped to three bytes.
    #[test]
    fn owed_fits_rules_as_the_hook_renders_them() {
        // Cut: a 3,000-byte rule costs its first 512 bytes plus the line.
        assert_eq!(
            rule_line_bytes("r", &"x".repeat(3000), Some(512)),
            8 + 1 + 512
        );
        assert_eq!(rule_line_bytes("r", &"x".repeat(3000), None), 8 + 1 + 3000);
        // Trimmed and CRLF made LF before the cut, as the plugin does; the LF
        // left inside is then escaped to three bytes.
        assert_eq!(rule_line_bytes("r", "\u{feff} a\r\nb \n", None), 8 + 1 + 5);
        // A multi-byte character is never split by the cut.
        assert_eq!(rule_line_bytes("r", "aé", Some(2)), 8 + 1 + 1);
        // Escaped: each % [ ] costs three bytes, in the id and the text.
        assert_eq!(rule_line_bytes("[r]", "100% [x]", None), 8 + 7 + 14);
        // A line break inside a rule is escaped to three bytes too; a lone CR
        // survives the CRLF step and is escaped the same way.
        assert_eq!(rule_line_bytes("r", "a\nb", None), 8 + 1 + 5);
        assert_eq!(rule_line_bytes("r", "a\r\nb\rc", None), 8 + 1 + 9);
        let ledger = DeliveredLedger::new(8);
        let marks = "%[]".repeat(170);
        let rows = rules(&[("a", &marks), ("b", &marks), ("c", &marks)]);
        let mut fit = body("s1", None, "r1");
        fit["max_bytes"] = json!(2000);
        fit["rule_max_bytes"] = json!(512);
        let reply = owed_reply(&fit, "ns", rows, &ledger).unwrap();
        // Each line is 8 + 1 + 510 * 3 = 1,539 bytes: one fits in 2,000.
        assert_eq!(ids(&reply, "golden_rules"), vec!["a"], "{reply}");
        assert_eq!(reply["left_out"], json!(["b", "c"]));
        assert_eq!(reply["golden_rules"][0]["content"], json!(marks), "whole");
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
        let _ = cache.get_or_load("other", t0, ttl, load("v1")).await;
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

    /// A load that started first but finished last (it may have read the
    /// rules before an edit) does not replace the entry a later load cached.
    #[tokio::test]
    async fn a_slow_older_load_does_not_overwrite_a_fresher_entry() {
        let cache = GoldenRuleCache::default();
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let slow = cache.get_or_load("ns", t0, ttl, || async move {
            let _ = wait.await;
            Ok(rules(&[("a", "v1")]))
        });
        let fresh = async {
            tokio::task::yield_now().await;
            let got = cache
                .get_or_load("ns", t0, ttl, || async { Ok(rules(&[("a", "v2")])) })
                .await;
            let _ = release.send(());
            got
        };
        let (slow, fresh) = tokio::join!(slow, fresh);
        assert_eq!(slow, Ok(rules(&[("a", "v1")])));
        assert_eq!(fresh, Ok(rules(&[("a", "v2")])));
        let cached = cache
            .get_or_load("ns", t0, ttl, || async { Err("not cached".to_string()) })
            .await;
        assert_eq!(cached, Ok(rules(&[("a", "v2")])));
    }
}
