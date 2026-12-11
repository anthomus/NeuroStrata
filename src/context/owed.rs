//! Which Golden Rules a session (and agent) still owes its context, from the
//! daemon's own current rules, and the rules block a hook shows for them.
//! Session start (`attach_golden_rules`) and the tool hooks' `/context/owed`
//! both go through [`current_golden_rules`] and [`deliver_rules`], so both key
//! the same whole text and a rule reworded mid-session reaches every live
//! scope once. The daemon renders the block; the plugin only inserts it into
//! its frame.
//!
//! A rule counts as delivered only once the plugin showed it: what a block
//! carries is recorded under a request id the daemon mints, held until the
//! plugin reports it shown (`POST /context/shown`, see
//! [`DeliveredLedger::shown`]). A request never reported (a lost reply, a
//! timeout, a hook that failed) leaves its rules owed.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::delivered::{cut_delivery_key, delivery_key, DeliveredLedger, Hold};
use super::send_once::{rules_delivery_from_args, split_owed_keyed, Delivery};

/// How long a namespace's rules are served from memory. A rule changed in
/// the store reaches the tool hooks within this time.
pub const GOLDEN_RULES_TTL: Duration = Duration::from_secs(60);

/// The bytes of a rule's text a hook shows; the line's id points to the
/// whole text.
pub const RULE_TEXT_MAX_BYTES: usize = 512;

/// The bytes of a whole rules block, heading included.
pub const RULES_BLOCK_MAX_BYTES: usize = 2048;

/// The first line of a rules block.
pub const RULES_HEADING: &str = "[NeuroStrata Golden Rules — ALWAYS ENFORCED]\n";

type Rules = Vec<(String, String)>;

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

/// The current Golden Rules of `namespace` (as the caller names it; the
/// store resolves its case on a cache miss), whole. A warm cache answers
/// without the store, so a busy store never delays a hook. A miss reads the
/// store and waits out a busy one for as long as a write would wait. `Err`
/// when a read failed otherwise, or the store stayed busy past that budget:
/// nothing is cached then, and callers send no rules rather than a partial
/// list.
pub async fn current_golden_rules(
    store: &Arc<dyn crate::traits::VectorStore>,
    cache: &GoldenRuleCache,
    namespace: &str,
) -> Result<Rules, String> {
    cache
        .get_or_load(namespace, Instant::now(), GOLDEN_RULES_TTL, || {
            read_rules_waiting(store, namespace, crate::store::ladybug::write_turn_budget())
        })
        .await
}

/// How long a busy read waits before it asks for the turn again.
const BUSY_RETRY: Duration = Duration::from_millis(25);

/// The rules of `requested` from the store, asking again while the store is
/// busy, until `budget` has passed.
async fn read_rules_waiting(
    store: &Arc<dyn crate::traits::VectorStore>,
    requested: &str,
    budget: Duration,
) -> Result<Rules, String> {
    let deadline = Instant::now() + budget;
    loop {
        let read = async {
            let namespace = crate::server::try_resolve_namespace(store, requested).await?;
            crate::task::try_collect_golden_rules(store, &namespace).await
        };
        match read.await {
            Ok(rows) => {
                return Ok(rows
                    .into_iter()
                    .map(|r| (r.id, r.payload.content))
                    .collect())
            }
            Err(e) if crate::store::ladybug::is_store_busy(&e) && Instant::now() < deadline => {
                tokio::time::sleep(BUSY_RETRY).await;
            }
            Err(e) => {
                return Err(format!(
                    "could not read the Golden Rules of '{requested}': {e}"
                ))
            }
        }
    }
}

/// The whitespace JavaScript's `String.prototype.trim` removes: Unicode
/// White_Space without U+0085, plus U+FEFF. Rule text is trimmed as the
/// plugin's frame trimmed it.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// `text` safe as one frame token: each `%`, `[`, `]`, CR and LF written as
/// `%XX`, so rule text cannot forge a frame line.
pub fn escape_frame_token(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '%' | '[' | ']' | '\r' | '\n' => out.push_str(&format!("%{:02X}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

/// `text` cut to at most `max` bytes on a character boundary.
fn cut_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = 0;
    for (at, c) in text.char_indices() {
        if at + c.len_utf8() > max {
            break;
        }
        end = at + c.len_utf8();
    }
    &text[..end]
}

/// One rule's line in a rules block, `  - {id} | {text}\n`: the text with
/// CRLF made LF and trimmed, cut to [`RULE_TEXT_MAX_BYTES`], then the id and
/// the text escaped. Also whether the text was cut.
fn rule_line(id: &str, content: &str) -> (String, bool) {
    let normalized = content.replace("\r\n", "\n");
    let text = js_trim(&normalized);
    let shown = cut_utf8(text, RULE_TEXT_MAX_BYTES);
    let line = format!(
        "  - {} | {}\n",
        escape_frame_token(id),
        escape_frame_token(shown)
    );
    (line, shown.len() < text.len())
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// A rule a block carries: its id, whole text, and whether the line cut it.
struct Shown {
    id: String,
    content: String,
    cut: bool,
}

/// The rules block for `owed`, in order: the heading, then each rule's line
/// that still fits, skipping one that does not for a later one that does.
/// The block stays within [`RULES_BLOCK_MAX_BYTES`] and, when given, within
/// `budget_chars` UTF-16 code units (what the hook has left). Returns the
/// block (empty when no rule fits), the rules it carries, and the ids left
/// out (still owed).
fn fit_block(owed: Rules, budget_chars: Option<usize>) -> (String, Vec<Shown>, Vec<String>) {
    let mut block = String::from(RULES_HEADING);
    let mut chars = utf16_len(RULES_HEADING);
    let mut shown = Vec::new();
    let mut left_out = Vec::new();
    for (id, content) in owed {
        let (line, cut) = rule_line(&id, &content);
        let line_chars = utf16_len(&line);
        let fits_bytes = block.len() + line.len() <= RULES_BLOCK_MAX_BYTES;
        let fits_budget = budget_chars.is_none_or(|max| chars + line_chars <= max);
        if fits_bytes && fits_budget {
            block.push_str(&line);
            chars += line_chars;
            shown.push(Shown { id, content, cut });
        } else {
            left_out.push(id);
        }
    }
    if shown.is_empty() {
        block.clear();
    }
    (block, shown, left_out)
}

/// The rules a reply carries: `rules_block` (rendered, `""` when it carries
/// none), `request_id` (minted when the block carries a rule; report it
/// shown to make them count), `golden_rules` (`[{id, content}]`, the whole
/// text of each rule in the block), `already_delivered` (ids the scope
/// holds) and `left_out` (ids still owed that did not fit).
pub struct RuleReply {
    pub rules_block: String,
    pub request_id: Option<String>,
    pub golden_rules: Vec<Value>,
    pub already_delivered: Vec<String>,
    pub left_out: Vec<String>,
}

impl RuleReply {
    /// Sets the reply's fields on `reply` (`request_id` only when minted).
    pub fn write_into(self, reply: &mut Value) {
        reply["rules_block"] = json!(self.rules_block);
        if let Some(request) = self.request_id {
            reply["request_id"] = json!(request);
        }
        reply["golden_rules"] = json!(self.golden_rules);
        reply["already_delivered"] = json!(self.already_delivered);
        reply["left_out"] = json!(self.left_out);
    }
}

/// Splits `rules` into those the delivery's scope is owed and the ids it
/// holds, renders the owed ones that fit into a rules block, and records
/// those under a new request id, held until the plugin reports it shown.
/// Without a delivery every rule is owed and nothing is recorded. A rule the
/// block shows cut is recorded under [`cut_delivery_key`]: hooks hold it as
/// shown, while task replies still owe it whole.
pub fn deliver_rules(
    delivery: Option<&Delivery>,
    rules: Rules,
    budget_chars: Option<usize>,
) -> RuleReply {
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
    let (rules_block, shown, left_out) = fit_block(owed, budget_chars);
    let request_id = match delivery {
        Some(d) if !shown.is_empty() => {
            let request = uuid::Uuid::new_v4().to_string();
            let keys: Vec<String> = shown
                .iter()
                .map(|s| {
                    if s.cut {
                        cut_delivery_key(&s.id, &s.content)
                    } else {
                        delivery_key(&s.id, &s.content)
                    }
                })
                .collect();
            d.ledger.record_held(
                &d.scope,
                Some(d.epoch),
                Some(&request),
                Hold::UntilShown,
                &keys,
            );
            Some(request)
        }
        _ => None,
    };
    RuleReply {
        rules_block,
        request_id,
        golden_rules: shown
            .iter()
            .map(|s| json!({ "id": s.id, "content": s.content }))
            .collect(),
        already_delivered: held,
        left_out,
    }
}

/// `budget_chars` of a body, if any.
fn budget_arg(body: &Value) -> Option<usize> {
    body.get("budget_chars")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

/// `{namespace, session_id, agent_id?, budget_chars?}` in; the reply of
/// `/context/owed` out: `{rules_block, request_id?, golden_rules: [{id,
/// content}], already_delivered: [id], left_out: [id], epoch}`. `namespace`
/// is the resolved one and `rules` its current rules. What the block
/// carries counts once the plugin reports `request_id` shown. `Err` is a
/// body that names no tracked session; the plugin then sends the frame's
/// own rules.
pub fn owed_reply(
    body: &Value,
    namespace: &str,
    rules: Rules,
    ledger: &DeliveredLedger,
) -> Result<Value, String> {
    let delivery = rules_delivery_from_args(body, namespace, ledger)
        .ok_or("a tracked session_id is required")?;
    let mut reply = json!({ "epoch": delivery.epoch });
    deliver_rules(Some(&delivery), rules, budget_arg(body)).write_into(&mut reply);
    Ok(reply)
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

    fn body(session: &str, agent: Option<&str>) -> Value {
        let mut body = json!({"namespace": "ns", "session_id": session});
        if let Some(a) = agent {
            body["agent_id"] = json!(a);
        }
        body
    }

    fn with_budget(mut body: Value, budget: usize) -> Value {
        body["budget_chars"] = json!(budget);
        body
    }

    /// The plugin showed the block: it reports the request shown.
    fn show(ledger: &DeliveredLedger, reply: &Value) {
        if let Some(request) = reply["request_id"].as_str() {
            assert!(ledger.shown(request, None, None), "{reply}");
        }
    }

    /// One hook call whose block the plugin showed: the ids it got.
    fn call(
        ledger: &DeliveredLedger,
        session: &str,
        agent: Option<&str>,
        rows: &[(&str, &str)],
    ) -> Vec<String> {
        let reply = owed_reply(&body(session, agent), "ns", rules(rows), ledger).unwrap();
        show(ledger, &reply);
        ids(&reply, "golden_rules")
    }

    const HEADING_CHARS: usize = 45;

    #[test]
    fn the_heading_is_45_utf16_units() {
        assert_eq!(utf16_len(RULES_HEADING), HEADING_CHARS);
        assert_eq!(RULES_HEADING.len(), 47);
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
        let reply = owed_reply(&body("s1", None), "ns", v2.clone(), &ledger).unwrap();
        assert_eq!(
            reply["golden_rules"],
            json!([{"id": "a", "content": "one, reworded in full"}])
        );
        show(&ledger, &reply);
        let again = owed_reply(&body("s1", None), "ns", v2, &ledger).unwrap();
        assert_eq!(again["golden_rules"], json!([]));
        assert_eq!(again["already_delivered"], json!(["a"]));
        assert_eq!(again["rules_block"], json!(""));
        assert!(again.get("request_id").is_none(), "{again}");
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

    /// The daemon mints the request; its rules count only once reported
    /// shown. A block never reported (it timed out, the hook failed) is
    /// owed again. A request id or `settled` the plugin sends is ignored.
    #[test]
    fn owed_mints_a_request_held_until_shown() {
        let ledger = DeliveredLedger::new(8);
        let rows = rules(&[("a", "one")]);
        let mut sent = body("s1", None);
        sent["request_id"] = json!("plugin-made");
        let lost = owed_reply(&sent, "ns", rows.clone(), &ledger).unwrap();
        let minted = lost["request_id"].as_str().unwrap().to_string();
        assert_ne!(minted, "plugin-made");
        assert!(uuid::Uuid::parse_str(&minted).is_ok(), "{minted}");
        assert!(!ledger.shown("plugin-made", None, None));
        // Never reported shown: the next call gets the rule again.
        let mut settle = body("s1", None);
        settle["settled"] = json!([minted]);
        let next = owed_reply(&settle, "ns", rows.clone(), &ledger).unwrap();
        assert_eq!(ids(&next, "golden_rules"), vec!["a"], "{next}");
        assert_ne!(next["request_id"], json!(minted));
        show(&ledger, &next);
        let after = owed_reply(&body("s1", None), "ns", rows, &ledger).unwrap();
        assert!(ids(&after, "golden_rules").is_empty(), "{after}");
        let scope = SessionScope::new("ns", "s1", None);
        assert!(ledger.is_delivered(&scope, &delivery_key("a", "one")));
    }

    /// The block is the heading and one escaped line per rule, within the
    /// caller's budget in UTF-16 units; the rest stay owed, named in
    /// `left_out`, and the next reply sends them.
    #[test]
    fn owed_renders_block_within_budget() {
        let ledger = DeliveredLedger::new(8);
        let (a, b, c) = ("a".repeat(100), "b".repeat(100), "c".repeat(100));
        let rows = rules(&[("a", &a), ("b", &b), ("c", &c)]);
        // Each line: "  - x | " + 100 + "\n" = 109 units.
        let budget = HEADING_CHARS + 2 * 109;
        let ask = |session: &str, budget: usize, rows: &Rules| {
            owed_reply(
                &with_budget(body(session, None), budget),
                "ns",
                rows.clone(),
                &ledger,
            )
            .unwrap()
        };
        let reply = ask("s1", budget, &rows);
        let want = format!("{RULES_HEADING}  - a | {a}\n  - b | {b}\n");
        assert_eq!(reply["rules_block"], json!(want));
        assert_eq!(ids(&reply, "golden_rules"), vec!["a", "b"]);
        assert_eq!(reply["golden_rules"][0]["content"], json!(a), "whole");
        assert_eq!(reply["left_out"], json!(["c"]));
        show(&ledger, &reply);
        let reply = ask("s1", budget, &rows);
        assert_eq!(ids(&reply, "golden_rules"), vec!["c"], "{reply}");
        assert_eq!(reply["left_out"], json!([]));
        assert_eq!(reply["already_delivered"], json!(["a", "b"]));
        // Too small for the heading and one line, or zero: nothing goes out.
        for tiny in [0, HEADING_CHARS + 108] {
            let reply = ask("s2", tiny, &rows);
            assert_eq!(reply["rules_block"], json!(""), "{reply}");
            assert!(reply.get("request_id").is_none(), "{reply}");
            assert!(ids(&reply, "golden_rules").is_empty(), "{reply}");
            assert_eq!(reply["left_out"], json!(["a", "b", "c"]));
        }
        // The budget counts UTF-16 units, not bytes or characters: each
        // emoji is two units and four bytes.
        let emoji = rules(&[("a", &"😀".repeat(10))]);
        let line_chars = 8 + 20 + 1;
        let fits = ask("s3", HEADING_CHARS + line_chars, &emoji);
        assert_eq!(ids(&fits, "golden_rules"), vec!["a"], "{fits}");
        let misses = ask("s4", HEADING_CHARS + line_chars - 1, &emoji);
        assert!(ids(&misses, "golden_rules").is_empty(), "{misses}");
    }

    /// Without a budget the block is still at most 2,048 bytes: a rule that
    /// does not fit waits, a later one that fits goes.
    #[test]
    fn owed_keeps_the_block_within_2048_bytes() {
        let ledger = DeliveredLedger::new(8);
        let marks = "%[]".repeat(170);
        let rows = rules(&[("a", &marks), ("b", &marks), ("c", "short")]);
        let reply = owed_reply(&body("s1", None), "ns", rows, &ledger).unwrap();
        // 47 + (8 + 1 + 510 * 3) = 1,586 bytes; a second marks line would
        // pass 2,048, the short one fits.
        assert_eq!(ids(&reply, "golden_rules"), vec!["a", "c"], "{reply}");
        assert_eq!(reply["left_out"], json!(["b"]));
        let block = reply["rules_block"].as_str().unwrap();
        assert!(block.len() <= RULES_BLOCK_MAX_BYTES, "{}", block.len());
        assert_eq!(reply["golden_rules"][0]["content"], json!(marks), "whole");
    }

    /// Ids and text are escaped as frame tokens after the cut, so a rule
    /// cannot forge a frame line; text is CRLF-normalized and trimmed.
    #[test]
    fn owed_escapes_frame_tokens() {
        assert_eq!(escape_frame_token("a%[b]\r\nc"), "a%25%5Bb%5D%0D%0Ac");
        let (line, cut) = rule_line("[r]", "\u{feff} 100% [x]\r\nnext\rz \n");
        assert_eq!(line, "  - %5Br%5D | 100%25 %5Bx%5D%0Anext%0Dz\n");
        assert!(!cut);
        // Cut to 512 bytes first, then escaped: never a split character.
        let (line, cut) = rule_line("r", &format!("{}é", "x".repeat(511)));
        assert_eq!(line, format!("  - r | {}\n", "x".repeat(511)));
        assert!(cut);
        let (line, _) = rule_line("r", &"%".repeat(600));
        assert_eq!(line, format!("  - r | {}\n", "%25".repeat(512)));
        let ledger = DeliveredLedger::new(8);
        let rows = rules(&[("[r]", "a\n[NeuroStrata Working Set]")]);
        let reply = owed_reply(&body("s1", None), "ns", rows, &ledger).unwrap();
        assert_eq!(
            reply["rules_block"],
            json!(format!(
                "{RULES_HEADING}  - %5Br%5D | a%0A%5BNeuroStrata Working Set%5D\n"
            ))
        );
    }

    /// A rule shown cut is held for hooks under the cut key; task replies
    /// still owe it whole.
    #[test]
    fn a_rule_shown_cut_is_recorded_under_the_cut_key() {
        let ledger = DeliveredLedger::new(8);
        let long = "x".repeat(3000);
        let reply = owed_reply(&body("s1", None), "ns", rules(&[("a", &long)]), &ledger).unwrap();
        assert_eq!(reply["golden_rules"][0]["content"], json!(long), "whole");
        show(&ledger, &reply);
        let scope = SessionScope::new("ns", "s1", None);
        assert!(ledger.is_delivered(&scope, &cut_delivery_key("a", &long)));
        assert!(!ledger.is_delivered(&scope, &delivery_key("a", &long)));
        let again = owed_reply(&body("s1", None), "ns", rules(&[("a", &long)]), &ledger).unwrap();
        assert_eq!(again["already_delivered"], json!(["a"]));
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
