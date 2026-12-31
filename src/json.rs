//! Lenient reading of JSON written by other programs.
//!
//! The logs and replies are not ours and change between CLI versions, so we walk
//! `serde_json::Value` instead of declaring strict structs: a surprising field
//! then costs one value, not the whole record. Indexing a `Value` with a key it
//! lacks yields `null`, never a panic.

use serde_json::Value;

/// JavaScript truthiness, which the Node version relies on throughout.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// The value as text, if it is a non-empty string.
pub fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// A token count: missing, negative or non-numeric values count as zero.
pub fn count(v: &Value) -> u64 {
    v.as_u64()
        .unwrap_or_else(|| v.as_f64().map_or(0, |f| f.max(0.0) as u64))
}

/// A finite number, also accepting numeric text. `None` means "not reported",
/// which must stay different from zero.
pub fn number(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

/// The most bytes `extract_object` scans, counting each as often as it is seen.
const SCAN_BUDGET: usize = 32 << 20;

/// Find one JSON object in CLI output that may have warnings around it.
pub fn extract_object(output: &str, accept: impl Fn(&Value) -> bool) -> Option<Value> {
    let output = output.trim();
    let parse = |s: &str| {
        serde_json::from_str::<Value>(s)
            .ok()
            .filter(|v| v.is_object() && accept(v))
    };
    if let Some(v) = parse(output) {
        return Some(v);
    }
    // Try each '{' and find its matching '}', ignoring braces inside strings.
    // All the bytes we look for are ASCII, so slicing stays on char boundaries.
    let bytes = output.as_bytes();
    // Many unmatched braces would make this quadratic, so the bytes looked at
    // are limited in all. Real output holds a few braces around one object.
    let mut budget = SCAN_BUDGET;
    for start in (0..bytes.len()).filter(|&i| bytes[i] == b'{') {
        let (mut depth, mut in_string, mut escaped) = (0u32, false, false);
        for (i, &c) in bytes.iter().enumerate().skip(start) {
            budget = budget.checked_sub(1)?;
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    in_string = false;
                }
                continue;
            }
            match c {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(v) = parse(&output[start..=i]) {
                            return Some(v);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_json_among_warnings() {
        let out = "warn {not json}\n{\"other\":1}\n{\"status\":\"ok\",\"s\":\"a}b\\\"{\"} done";
        let v = extract_object(out, |o| o["status"] == "ok").unwrap();
        assert_eq!(v["s"], "a}b\"{");
        assert!(extract_object("", |_| true).is_none());
        assert!(extract_object("[1]", |_| true).is_none());
    }

    #[test]
    fn gives_up_on_a_flood_of_braces() {
        // Unbounded, this would be some 500 billion steps.
        let flood = "{".repeat(1 << 20) + "\n{\"a\":1}";
        assert!(extract_object(&flood, |_| true).is_none());
        let noisy = "{".repeat(20) + "\n{\"a\":1}";
        assert!(extract_object(&noisy, |_| true).is_some());
    }

    #[test]
    fn missing_is_not_zero() {
        assert_eq!(number(&json!(0)), Some(0.0));
        assert_eq!(number(&json!("12.5")), Some(12.5));
        for v in [json!(null), json!(""), json!(true), json!("x")] {
            assert_eq!(number(&v), None, "{v}");
        }
        assert!(!truthy(&json!(0)) && truthy(&json!({})));
        assert_eq!(count(&json!(-5)), 0);
        assert_eq!(count(&json!(7)), 7);
    }
}
