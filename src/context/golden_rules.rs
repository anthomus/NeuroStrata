//! The `golden_rules` trigger of `neurostrata_context_plan`: the Golden Rules
//! a calling context is owed, returned whole as JSON data.
//!
//! Every argument is checked before anything is applied, so a refused call
//! never gives back, records or reads anything.

use serde_json::Value;

/// Most entries `forget_request` or `settled` may carry.
#[cfg_attr(not(test), allow(dead_code))] // Wired in by the trigger's dispatch.
pub const GOLDEN_RULES_MAX_CONTROLS: usize = 64;

/// Longest `request_id` or give-back entry, in bytes, after trimming.
#[cfg_attr(not(test), allow(dead_code))] // Wired in by the trigger's dispatch.
pub const GOLDEN_RULES_MAX_ID_BYTES: usize = 128;

/// Largest `max_bytes` a caller may ask for: claim's Golden Rule budget
/// (`TASK_GOLDEN_RULE_MAX_BYTES` in `src/task/mod.rs`, private there).
const GOLDEN_RULES_MAX_BYTES: usize = 6500;

/// Arguments that passed validation.
#[cfg_attr(not(test), allow(dead_code))] // Wired in by the trigger's dispatch.
#[derive(Debug, Clone)]
pub struct GoldenArgs {
    /// The caller's arguments with `request_id`, `forget_request` and
    /// `settled` trimmed, so a give-back matches the id it gives back.
    pub args: Value,
    /// The namespace as the caller spelled it.
    pub namespace: String,
    pub give_back_only: bool,
    pub max_bytes: Option<usize>,
}

/// Validate the trigger's arguments, refusing with a message that names the
/// field. A namespace failure is always the fixed text "namespace is not
/// valid", because the namespace check's own error repeats the input.
#[cfg_attr(not(test), allow(dead_code))] // Wired in by the trigger's dispatch.
pub fn validate_golden_args(raw: &Value) -> Result<GoldenArgs, String> {
    const NAMESPACE_INVALID: &str = "namespace is not valid";
    let Some(object) = raw.as_object() else {
        return Err("arguments must be an object".to_string());
    };
    let namespace = match object.get("namespace") {
        Some(Value::String(ns))
            if !ns.trim().is_empty() && crate::server::check_namespace_arg(ns).is_ok() =>
        {
            ns.clone()
        }
        _ => return Err(NAMESPACE_INVALID.to_string()),
    };
    for field in ["pending", "stateless", "give_back_only"] {
        if object.get(field).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("{field} must be a boolean"));
        }
    }
    if object.get("session_id").is_some_and(|v| !v.is_string()) {
        return Err("session_id must be a string".to_string());
    }
    if let Some(agent) = object.get("agent_id") {
        if !agent.as_str().is_some_and(|s| !s.trim().is_empty()) {
            return Err("agent_id must be a non-blank string".to_string());
        }
    }
    let max_bytes = match object.get("max_bytes") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=GOLDEN_RULES_MAX_BYTES as u64).contains(&n) => Some(n as usize),
            _ => {
                return Err(format!(
                    "max_bytes must be an integer from 1 to {}",
                    GOLDEN_RULES_MAX_BYTES
                ))
            }
        },
    };

    let mut args = raw.clone();
    if let Some(v) = object.get("request_id") {
        args["request_id"] = Value::String(trimmed_id(v, "request_id")?);
    }
    if let Some(v) = object.get("forget_request") {
        args["forget_request"] = match v {
            Value::String(_) => Value::String(trimmed_id(v, "forget_request")?),
            Value::Array(entries) => trimmed_ids(entries, "forget_request")?,
            _ => return Err("forget_request must be a string or an array".to_string()),
        };
    }
    if let Some(v) = object.get("settled") {
        let Value::Array(entries) = v else {
            return Err("settled must be an array".to_string());
        };
        args["settled"] = trimmed_ids(entries, "settled")?;
    }
    let give_back_only = object
        .get("give_back_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(GoldenArgs {
        args,
        namespace,
        give_back_only,
        max_bytes,
    })
}

/// One id trimmed of ASCII spaces and tabs: non-blank printable ASCII, at
/// most [`GOLDEN_RULES_MAX_ID_BYTES`]. ASCII keeps Rust and JavaScript
/// trimming and counting identical. The error never repeats the input.
fn trimmed_id(value: &Value, field: &str) -> Result<String, String> {
    let rule = format!(
        "{field} entries must be non-blank printable ASCII strings of at most \
         {GOLDEN_RULES_MAX_ID_BYTES} bytes"
    );
    let Some(s) = value.as_str() else {
        return Err(rule);
    };
    let id = s.trim_matches(|c| c == ' ' || c == '\t');
    let printable = id.bytes().all(|b| (0x21..=0x7e).contains(&b));
    if id.is_empty() || !printable || id.len() > GOLDEN_RULES_MAX_ID_BYTES {
        return Err(rule);
    }
    Ok(id.to_string())
}

fn trimmed_ids(entries: &[Value], field: &str) -> Result<Value, String> {
    if entries.len() > GOLDEN_RULES_MAX_CONTROLS {
        return Err(format!(
            "{field} must have at most {GOLDEN_RULES_MAX_CONTROLS} entries"
        ));
    }
    entries
        .iter()
        .map(|v| trimmed_id(v, field).map(Value::String))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> Value {
        json!({"trigger": "golden_rules", "namespace": "NeuroStrata"})
    }

    fn with(key: &str, value: Value) -> Value {
        let mut args = base();
        args[key] = value;
        args
    }

    fn refused(args: Value) -> String {
        validate_golden_args(&args).expect_err("arguments should be refused")
    }

    fn assert_refused_naming(args: Value, field: &str) {
        let err = refused(args);
        assert!(err.contains(field), "error {err:?} should name {field}");
    }

    #[test]
    fn golden_rules_args_valid_minimal() {
        let got = validate_golden_args(&base()).expect("valid");
        assert_eq!(got.namespace, "NeuroStrata");
        assert!(!got.give_back_only);
        assert_eq!(got.max_bytes, None);
        assert_eq!(got.args, base());
    }

    #[test]
    fn golden_rules_args_valid_full() {
        let args = json!({
            "trigger": "golden_rules",
            "namespace": "NeuroStrata",
            "session_id": "",
            "agent_id": "sub-1",
            "request_id": "r1",
            "pending": true,
            "stateless": false,
            "give_back_only": true,
            "settled": ["a", "b"],
            "forget_request": ["c"],
            "max_bytes": 6500
        });
        let got = validate_golden_args(&args).expect("valid");
        assert!(got.give_back_only);
        assert_eq!(got.max_bytes, Some(6500));
        assert_eq!(got.args, args);
    }

    #[test]
    fn golden_rules_args_max_bytes_one_ok() {
        let got = validate_golden_args(&with("max_bytes", json!(1))).expect("valid");
        assert_eq!(got.max_bytes, Some(1));
    }

    #[test]
    fn golden_rules_args_not_object_refused() {
        refused(json!(["golden_rules"]));
    }

    #[test]
    fn golden_rules_args_namespace_absent_refused() {
        let err = refused(json!({"trigger": "golden_rules"}));
        assert_eq!(err, "namespace is not valid");
    }

    #[test]
    fn golden_rules_args_namespace_non_string_refused() {
        assert_eq!(
            refused(with("namespace", json!(7))),
            "namespace is not valid"
        );
        assert_eq!(
            refused(with("namespace", Value::Null)),
            "namespace is not valid"
        );
    }

    #[test]
    fn golden_rules_args_namespace_blank_refused() {
        assert_eq!(
            refused(with("namespace", json!(""))),
            "namespace is not valid"
        );
        assert_eq!(
            refused(with("namespace", json!(" \t "))),
            "namespace is not valid"
        );
    }

    #[test]
    fn golden_rules_args_namespace_check_failure_refused() {
        assert!(crate::server::check_namespace_arg("bad/ns").is_err());
        assert_eq!(
            refused(with("namespace", json!("bad/ns"))),
            "namespace is not valid"
        );
    }

    #[test]
    fn golden_rules_args_namespace_error_is_fixed_text() {
        let hostile = "\"\\\n\u{1}<>&".repeat(1500);
        assert!(hostile.len() >= 10 * 1024);
        assert_eq!(
            refused(with("namespace", json!(hostile))),
            "namespace is not valid"
        );
    }

    #[test]
    fn golden_rules_args_pending_non_bool_refused() {
        assert_refused_naming(with("pending", json!("true")), "pending");
    }

    #[test]
    fn golden_rules_args_stateless_non_bool_refused() {
        assert_refused_naming(with("stateless", json!(1)), "stateless");
    }

    #[test]
    fn golden_rules_args_give_back_only_non_bool_refused() {
        assert_refused_naming(with("give_back_only", json!(null)), "give_back_only");
    }

    #[test]
    fn golden_rules_args_session_id_non_string_refused() {
        assert_refused_naming(with("session_id", json!(42)), "session_id");
        assert_refused_naming(with("session_id", json!({})), "session_id");
        assert_refused_naming(with("session_id", json!(["s"])), "session_id");
    }

    #[test]
    fn golden_rules_args_agent_id_non_string_refused() {
        assert_refused_naming(with("agent_id", json!(3)), "agent_id");
    }

    #[test]
    fn golden_rules_args_agent_id_blank_refused() {
        assert_refused_naming(with("agent_id", json!("")), "agent_id");
        assert_refused_naming(with("agent_id", json!("  ")), "agent_id");
    }

    #[test]
    fn golden_rules_args_request_id_non_string_refused() {
        assert_refused_naming(with("request_id", json!(5)), "request_id");
    }

    #[test]
    fn golden_rules_args_blank_request_id_refused() {
        assert_refused_naming(with("request_id", json!("")), "request_id");
        assert_refused_naming(with("request_id", json!(" \t")), "request_id");
    }

    #[test]
    fn golden_rules_args_forget_request_wrong_type_refused() {
        assert_refused_naming(with("forget_request", json!(9)), "forget_request");
        assert_refused_naming(with("forget_request", json!({})), "forget_request");
    }

    #[test]
    fn golden_rules_args_forget_request_bad_entry_refused() {
        assert_refused_naming(with("forget_request", json!(["ok", 1])), "forget_request");
        assert_refused_naming(with("forget_request", json!(["ok", " "])), "forget_request");
        assert_refused_naming(with("forget_request", json!(" ")), "forget_request");
    }

    #[test]
    fn golden_rules_args_settled_not_array_refused() {
        assert_refused_naming(with("settled", json!("r1")), "settled");
    }

    #[test]
    fn golden_rules_args_settled_bad_entry_refused() {
        assert_refused_naming(with("settled", json!([null])), "settled");
        assert_refused_naming(with("settled", json!([""])), "settled");
    }

    #[test]
    fn golden_rules_args_too_many_entries_refused() {
        let max: Vec<String> = (0..GOLDEN_RULES_MAX_CONTROLS)
            .map(|i| format!("r{i}"))
            .collect();
        let over: Vec<String> = (0..=GOLDEN_RULES_MAX_CONTROLS)
            .map(|i| format!("r{i}"))
            .collect();
        validate_golden_args(&with("settled", json!(max))).expect("64 settled ok");
        validate_golden_args(&with("forget_request", json!(max))).expect("64 forget ok");
        assert_refused_naming(with("settled", json!(over)), "settled");
        assert_refused_naming(with("forget_request", json!(over)), "forget_request");
    }

    #[test]
    fn golden_rules_args_max_bytes_not_integer_refused() {
        assert_refused_naming(with("max_bytes", json!("100")), "max_bytes");
        assert_refused_naming(with("max_bytes", json!(100.5)), "max_bytes");
        assert_refused_naming(with("max_bytes", json!(-1)), "max_bytes");
    }

    #[test]
    fn golden_rules_args_max_bytes_out_of_range_refused() {
        assert_refused_naming(with("max_bytes", json!(0)), "max_bytes");
        assert_refused_naming(with("max_bytes", json!(6501)), "max_bytes");
    }

    #[test]
    fn golden_rules_args_trim_ids() {
        let mut args = base();
        args["request_id"] = json!(" r1 ");
        args["settled"] = json!(["\tr1 "]);
        args["forget_request"] = json!([" r1\t"]);
        let got = validate_golden_args(&args).expect("valid");
        assert_eq!(got.args["request_id"], json!("r1"));
        assert_eq!(got.args["settled"], json!(["r1"]));
        assert_eq!(got.args["forget_request"], json!(["r1"]));
    }

    #[test]
    fn golden_rules_args_single_string_forget_request() {
        let got = validate_golden_args(&with("forget_request", json!(" r1 "))).expect("valid");
        assert_eq!(got.args["forget_request"], json!("r1"));
        let long = "x".repeat(GOLDEN_RULES_MAX_ID_BYTES + 1);
        assert_refused_naming(with("forget_request", json!(long)), "forget_request");
    }

    #[test]
    fn golden_rules_args_128_ok_129_refused() {
        let ok = "a".repeat(GOLDEN_RULES_MAX_ID_BYTES);
        let over = "a".repeat(GOLDEN_RULES_MAX_ID_BYTES + 1);
        validate_golden_args(&with("request_id", json!(ok))).expect("128 ok");
        validate_golden_args(&with("request_id", json!(format!("  {ok}\t"))))
            .expect("128 after trimming ok");
        validate_golden_args(&with("settled", json!([ok]))).expect("128 settled ok");
        assert_refused_naming(with("request_id", json!(over)), "request_id");
        assert_refused_naming(with("settled", json!([over])), "settled");
        assert_refused_naming(with("forget_request", json!([over])), "forget_request");
    }

    #[test]
    fn golden_rules_args_non_ascii_refused() {
        assert_refused_naming(with("request_id", json!("r\u{e9}1")), "request_id");
        assert_refused_naming(with("settled", json!(["\u{a0}r1"])), "settled");
        assert_refused_naming(
            with("forget_request", json!(["r\u{2003}"])),
            "forget_request",
        );
    }

    #[test]
    fn golden_rules_args_control_char_refused() {
        assert_refused_naming(with("request_id", json!("r\n1")), "request_id");
        assert_refused_naming(with("request_id", json!("r 1")), "request_id");
        assert_refused_naming(with("request_id", json!("r\u{7f}")), "request_id");
        assert_refused_naming(with("settled", json!(["r\u{0}"])), "settled");
        assert_refused_naming(with("forget_request", json!("\rr1")), "forget_request");
    }
}
