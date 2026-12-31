//! Small formatting helpers shared by both reports.
//!
//! Most of these reproduce JavaScript behaviour from the Node version, where the
//! Rust default is subtly different (rounding, number printing).

use serde_json::Value;

/// Print a line. `println!` panics when the reader goes away (`ai-stat | head`);
/// here that is simply ignored. Under `--demo` everything printed this way is
/// marked as sample data.
pub fn say(text: &str) {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    let marked = match SAMPLE.load(Ordering::Relaxed) {
        REAL => None,
        state => Some(as_sample(text, state == HEADED)),
    };
    if marked.is_some() && !text.starts_with(['{', '[']) {
        SAMPLE.store(HEADED, Ordering::Relaxed);
    }
    let text = marked.as_deref().unwrap_or(text);
    let _ = writeln!(std::io::stdout(), "{text}");
}

const REAL: u8 = 0;
const UNHEADED: u8 = 1;
/// A text output has had its heading.
const HEADED: u8 = 2;
static SAMPLE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(REAL);

/// From here on, what is printed is made-up data.
pub fn print_as_sample() {
    SAMPLE.store(UNHEADED, std::sync::atomic::Ordering::Relaxed);
}

/// `text` marked as sample data: a `sample` key in JSON (on each element of an
/// array), else words at the start. `headed` leaves a second block as it is.
fn as_sample(text: &str, headed: bool) -> String {
    if let Some(rest) = text.strip_prefix("{\n") {
        return format!("{{\n \"sample\": true,\n{rest}");
    }
    if let Some(rest) = text.strip_prefix('{') {
        return format!("{{\"sample\":true,{rest}");
    }
    if text.starts_with('[') {
        if let Ok(items) = serde_json::from_str::<Vec<Value>>(text) {
            let items: Vec<Value> = items
                .into_iter()
                .map(|item| match item {
                    Value::Object(object) => {
                        let mut marked = serde_json::Map::new();
                        marked.insert("sample".to_string(), Value::Bool(true));
                        marked.extend(object);
                        Value::Object(marked)
                    }
                    other => other,
                })
                .collect();
            return json_pretty(&items);
        }
    }
    if text.starts_with("Left: ") {
        format!("SAMPLE DATA · {text}")
    } else if headed {
        text.to_string()
    } else {
        format!("SAMPLE DATA (--demo): made up, not your usage\n{text}")
    }
}

/// JavaScript's `Math.round`: halves go towards positive infinity.
/// (Rust's `f64::round` sends halves away from zero instead.)
pub fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// Round to one decimal place, `Math.round(x * 10) / 10`.
pub fn round1(x: f64) -> f64 {
    js_round(x * 10.0) / 10.0
}

/// A float as a JSON number the way JavaScript prints it: `54`, not `54.0`.
/// Non-finite values become `null`.
pub fn json_num(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9e15 {
        Value::from(x as i64)
    } else {
        serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
    }
}

/// `JSON.stringify(value, null, 1)`: pretty JSON with a one-space indent.
pub fn json_pretty<T: serde::Serialize>(value: &T) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
    // Writing to a Vec cannot fail, and our types have only string map keys.
    value.serialize(&mut ser).expect("serializing to memory");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// JavaScript's `toFixed(1)`. `format!("{:.1}")` rounds exact ties to even
/// (1.25 -> "1.2"); JavaScript rounds them up ("1.3").
fn to_fixed1(x: f64) -> String {
    let quarters = x * 4.0;
    // Only .25 and .75 are exactly representable ties at one decimal.
    if quarters.fract() == 0.0 && quarters % 2.0 != 0.0 {
        return format!("{:.1}", (x * 10.0).abs().ceil().copysign(x) / 10.0);
    }
    format!("{x:.1}")
}

fn trimmed1(x: f64) -> String {
    let s = to_fixed1(x);
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/// Human-friendly token counts: 950, 3.5k, 15k, 1.2M, 2B.
pub fn human(n: u64) -> String {
    let f = n as f64;
    if n >= 1_000_000_000 {
        format!("{}B", trimmed1(f / 1e9))
    } else if n >= 1_000_000 {
        format!("{}M", trimmed1(f / 1e6))
    } else if n >= 10_000 {
        format!("{}k", js_round(f / 1e3) as u64)
    } else if n >= 1_000 {
        format!("{}k", trimmed1(f / 1e3))
    } else {
        n.to_string()
    }
}

/// Collapse whitespace and cut to at most `max` characters, ending in "…".
pub fn snippet(s: &str, max: usize) -> String {
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() > max {
        let mut cut: String = joined.chars().take(max - 1).collect();
        cut.push('…');
        cut
    } else {
        joined
    }
}

/// First eight characters of an id.
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// First letter upper-cased.
pub fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Lay out an aligned table. `right` lists the right-aligned column numbers.
/// Widths count characters, and trailing spaces are removed from every line.
pub fn table(header: &[&str], rows: &[Vec<String>], right: &[usize]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        cells
            .iter()
            .enumerate()
            .map(|(k, v)| {
                if right.contains(&k) {
                    format!("{v:>w$}", w = widths[k])
                } else {
                    format!("{v:<w$}", w = widths[k])
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let mut out = line(header.to_vec());
    for row in rows {
        out.push('\n');
        out.push_str(&line(row.iter().map(String::as_str).collect()));
    }
    out
}

/// Remove control characters. Model names, prompts and error text come from
/// files and other programs, so they must not be able to drive the terminal.
pub fn printable(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_numbers_match_node() {
        for (n, want) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1k"),
            (1_250, "1.3k"), // exact tie: JavaScript rounds up
            (1_750, "1.8k"),
            (3_500, "3.5k"),
            (9_999, "10k"),
            (15_400, "15k"),
            (15_500, "16k"),
            (1_200_000, "1.2M"),
            (2_000_000, "2M"),
            (2_250_000_000, "2.3B"),
        ] {
            assert_eq!(human(n), want, "human({n})");
        }
    }

    #[test]
    fn rounding_and_json_numbers() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(round1(46.04), 46.0);
        assert_eq!(json_num(54.0).to_string(), "54");
        assert_eq!(json_num(2.2).to_string(), "2.2");
        assert_eq!(json_num(f64::NAN), Value::Null);
    }

    #[test]
    fn snippets_collapse_and_truncate() {
        assert_eq!(snippet("  a \n\t b  ", 60), "a b");
        assert_eq!(snippet("abcdef", 4), "abc…");
        assert_eq!(snippet("abcd", 4), "abcd");
    }

    #[test]
    fn table_aligns_and_trims() {
        let rows = vec![vec!["a".to_string(), "5".to_string(), String::new()]];
        assert_eq!(
            table(&["Name", "Num", "Note"], &rows, &[1]),
            "Name  Num  Note\na       5"
        );
    }

    #[test]
    fn text_helpers() {
        assert_eq!(capitalize("pro"), "Pro");
        assert_eq!(capitalize(""), "");
        assert_eq!(printable("a\x1b[31mb\n"), "a[31mb");
        assert_eq!(short_id("0123456789"), "01234567");
    }
}
