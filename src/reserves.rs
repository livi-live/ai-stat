//! Reserves: shares of a plan limit to keep back, listed by hand in
//! `config.toml` in the settings folder. Opt-in, read-only, and never enforced:
//! the figures are only reported.
//!
//! The file is a small part of TOML, read here without a library:
//!
//! ```toml
//! [reserves.claude]
//! weekly = 30          # percent of the limit to keep
//! "weekly Fable" = 20
//! [reserves.grok]
//! weekly = 0
//! ```
//!
//! What it takes is narrower than TOML: plain decimal percentages with at most
//! one decimal place, and names without escapes. Anything else is an error, so
//! a rule is never read as something other than what was written.

use crate::accounts::Tool;
use crate::agent::{self, Code, Warning, SCHEMA_VERSION};
use crate::cli::ReservesArgs;
use crate::util::{self, json_num, printable};
use crate::{paths, util::capitalize};
use serde_json::{json, Value};

#[derive(Debug)]
pub struct Rule {
    pub tool: Tool,
    /// As written, with runs of spaces made one. Compared ignoring case.
    pub limit: String,
    /// From 0 to 100.
    pub percent: f64,
}

/// The form in which limit names are compared: runs of spaces made one, case
/// ignored. A vendor's names get the same treatment as the file's.
fn canonical(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl Rule {
    fn key(&self) -> String {
        canonical(&self.limit)
    }

    /// How the rule is named in messages.
    pub fn name(&self) -> String {
        printable(&format!(
            "[reserves.{}] {} = {}",
            self.tool.command(),
            self.limit,
            self.percent
        ))
    }

    /// The tool and limit alone, for where there is little room.
    pub fn short_name(&self) -> String {
        printable(&format!("{} {}", self.tool.command(), self.limit))
    }

    /// How closely the rule names a limit: 2 for the window (and model), 1 for
    /// the model alone, `None` if it is another limit. `window` and `scope` are
    /// as a reading gives them.
    pub fn matches(&self, window: &str, scope: Option<&str>) -> Option<u8> {
        let (key, window) = (self.key(), canonical(window));
        match scope.map(canonical) {
            Some(scope) if key == format!("{window} {scope}") => Some(2),
            Some(scope) => (key == scope).then_some(1),
            // `weekly Opus` is a window of its own, and names a model.
            None if key == window => Some(2),
            None => (window.strip_prefix("weekly ") == Some(key.as_str())).then_some(1),
        }
    }
}

/// What the file says.
#[derive(Debug, Default)]
pub enum Reserves {
    /// No file, or no rule in it.
    #[default]
    None,
    /// Sorted, so that the order in the file does not matter.
    Set(Vec<Rule>),
    /// The file has errors, so none of it is applied.
    Error(Vec<String>),
}

impl Reserves {
    pub fn rules(&self) -> &[Rule] {
        match self {
            Reserves::Set(rules) => rules,
            _ => &[],
        }
    }

    /// `none`, `set` or `error`.
    pub fn state(&self) -> &'static str {
        match self {
            Reserves::None => "none",
            Reserves::Set(_) => "set",
            Reserves::Error(_) => "error",
        }
    }

    /// A short name for these rules, the same however they are written and
    /// different for different rules.
    pub fn fingerprint(&self) -> Option<String> {
        if self.rules().is_empty() {
            return None;
        }
        // FNV-1a: stable across versions and platforms, unlike the standard
        // library's hasher.
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for rule in self.rules() {
            let line = format!(
                "{}\t{}\t{}\n",
                rule.tool.command(),
                rule.key(),
                rule.percent
            );
            for byte in line.bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
        }
        Some(format!("{hash:016x}"))
    }

    pub fn errors(&self) -> &[String] {
        match self {
            Reserves::Error(errors) => errors,
            _ => &[],
        }
    }
}

/// The line without its comment. `#` inside quotes is part of a name.
fn without_comment(line: &str) -> &str {
    let mut quote = None;
    for (at, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..at],
            None => {}
        }
    }
    line
}

/// The tool of a `[reserves.TOOL]` line.
fn header(line: &str) -> Option<Tool> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let (table, tool) = inner.split_once('.')?;
    let tool = tool.trim();
    (table.trim() == "reserves")
        .then(|| Tool::ALL.into_iter().find(|t| t.command() == tool))
        .flatten()
}

/// A percentage written as TOML writes a plain number: no leading zeros, and
/// digits on both sides of a point.
fn percentage(text: &str) -> Result<f64, &'static str> {
    const RANGE: &str = "the percentage must be a number from 0 to 100, without %";
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let leading_zero = whole.len() > 1 && whole.starts_with('0');
    if !digits(whole) || leading_zero || !fraction.is_none_or(digits) {
        return Err(RANGE);
    }
    // Figures are shown to one decimal place, so a rule may not hold more.
    if fraction.is_some_and(|f| f.trim_end_matches('0').len() > 1) {
        return Err("the percentage can have at most one decimal place, such as 12.5");
    }
    let percent: f64 = text.parse().map_err(|_| RANGE)?;
    if !(0.0..=100.0).contains(&percent) {
        return Err(RANGE);
    }
    // -0 is 0.
    Ok(percent + 0.0)
}

/// `name = number`. A name with a space or a dot has to be quoted.
fn entry(line: &str) -> Result<(String, f64), &'static str> {
    const SHAPE: &str = "expected LIMIT = PERCENT, such as weekly = 30";
    let quoted = line.chars().next().filter(|&c| c == '"' || c == '\'');
    let (name, rest) = match quoted {
        Some(q) => line[1..].split_once(q).ok_or("a quote is not closed")?,
        None => {
            let end = line
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(line.len());
            line.split_at(end)
        }
    };
    // In double quotes TOML reads `\` as an escape, which is not done here.
    if quoted == Some('"') && name.contains('\\') {
        return Err("escapes are not supported in a name; write it in single quotes");
    }
    if name.chars().any(|c| c.is_control() && c != '\t') {
        return Err("a name cannot hold control characters");
    }
    let value = rest.trim_start().strip_prefix('=').ok_or(match quoted {
        Some(_) => SHAPE,
        None => "expected LIMIT = PERCENT; quote a name with spaces or dots, as \"weekly Opus\"",
    })?;
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(SHAPE);
    }
    Ok((name, percentage(value.trim())?))
}

pub fn parse(text: &str) -> Reserves {
    let mut rules: Vec<Rule> = Vec::new();
    let mut errors = Vec::new();
    let mut tool = None;
    let mut seen = Vec::new();
    let mut headed = false;
    // Windows editors may start the file with a byte order mark.
    for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = without_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        let mut wrong = |why: &str| errors.push(format!("config.toml line {}: {why}", number + 1));
        if line.starts_with('[') {
            headed = true;
            tool = header(line);
            match tool {
                None => wrong("expected [reserves.claude], [reserves.codex] or [reserves.grok]"),
                Some(t) if seen.contains(&t) => wrong("this table is already above"),
                Some(t) => seen.push(t),
            }
            continue;
        }
        let Some(tool) = tool else {
            // Below a bad header, that line's message is enough.
            if !headed {
                wrong("a rule goes under [reserves.claude], [reserves.codex] or [reserves.grok]");
            }
            continue;
        };
        match entry(line) {
            Err(why) => wrong(why),
            Ok((limit, percent)) => {
                let rule = Rule {
                    tool,
                    limit,
                    percent,
                };
                if rules
                    .iter()
                    .any(|r| r.tool == tool && r.key() == rule.key())
                {
                    wrong("this limit already has a rule");
                } else {
                    rules.push(rule);
                }
            }
        }
    }
    if !errors.is_empty() {
        return Reserves::Error(errors);
    }
    rules.sort_by_key(|r| (r.tool.command(), r.key()));
    if rules.is_empty() {
        Reserves::None
    } else {
        Reserves::Set(rules)
    }
}

/// A missing file means no reserves.
pub fn load() -> Reserves {
    match std::fs::read_to_string(paths::config_file()) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Reserves::None,
        Err(e) => Reserves::Error(vec![format!("could not read config.toml: {e}")]),
    }
}

fn to_json(reserves: &Reserves) -> Value {
    let mut out = json!({"schemaVersion": SCHEMA_VERSION, "reserves": reserves.state()});
    if let Some(fingerprint) = reserves.fingerprint() {
        out["reservesFingerprint"] = json!(fingerprint);
        out["rules"] = reserves
            .rules()
            .iter()
            .map(|r| {
                json!({"tool": capitalize(r.tool.command()), "limit": r.limit,
                    "reservePercent": json_num(r.percent)})
            })
            .collect();
    }
    if !reserves.errors().is_empty() {
        let warnings: Vec<Warning> = reserves
            .errors()
            .iter()
            .map(|e| Warning::new(Code::Config, e.as_str()))
            .collect();
        out["warnings"] = json!(warnings);
    }
    out
}

fn text(reserves: &Reserves, file: &str) -> String {
    match reserves {
        Reserves::None => format!("Reserves: none\nAdd rules in {file}"),
        Reserves::Error(errors) => errors.join("\n"),
        Reserves::Set(rules) => {
            let mut out = vec![format!(
                "Reserves: set · fingerprint {}",
                reserves.fingerprint().unwrap_or_default()
            )];
            out.extend(rules.iter().map(|r| format!("  {}", r.name())));
            out.push(format!("From {file}"));
            out.join("\n")
        }
    }
}

/// `ai-stat reserves`: the rules, without asking any vendor. Writes nothing.
/// Exit code 1 if the file has errors.
pub fn run(args: &ReservesArgs) -> u8 {
    let file = paths::tilde(&paths::config_file().to_string_lossy());
    show(args, &load(), &file)
}

/// Print rules read from `file`. Returns the exit code.
pub fn show(args: &ReservesArgs, reserves: &Reserves, file: &str) -> u8 {
    let failed = !reserves.errors().is_empty();
    if args.agent {
        util::say(&agent::line(&to_json(reserves)));
    } else if args.json {
        util::say(&util::json_pretty(&to_json(reserves)));
    } else if failed {
        eprintln!("{}", text(reserves, file));
    } else {
        util::say(&text(reserves, file));
    }
    u8::from(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(text: &str) -> String {
        parse(text).fingerprint().unwrap()
    }

    #[test]
    fn reads_rules() {
        let text = "\u{feff}# mine\n[reserves.grok]\nweekly = 0\n\n\
                    [ reserves.claude ]\n\"weekly  Fable\" = 12.5 # a model\n5-hour=10\n\
                    'GPT-5.3 #x' = 100\n";
        let Reserves::Set(rules) = parse(text) else {
            panic!("{:?}", parse(text))
        };
        let got: Vec<_> = rules
            .iter()
            .map(|r| (r.tool.command(), r.limit.as_str(), r.percent))
            .collect();
        assert_eq!(
            got,
            [
                ("claude", "5-hour", 10.0),
                ("claude", "GPT-5.3 #x", 100.0),
                ("claude", "weekly Fable", 12.5),
                ("grok", "weekly", 0.0),
            ]
        );
        for empty in ["", "# nothing\n", "[reserves.claude]\n"] {
            assert!(matches!(parse(empty), Reserves::None), "{empty}");
        }
    }

    #[test]
    fn the_same_rules_however_written_have_one_fingerprint() {
        let one = print(
            "[reserves.claude]\nweekly = 30\n\"weekly Fable\" = 20\n[reserves.grok]\nweekly = 0\n",
        );
        let other = print(
            "# other order, spacing and case\n  [reserves.grok]\n  Weekly=0.0\n\
             [reserves.claude]\n  'WEEKLY   fable'  =  20.00\n\"weekly\"   =   30 # x\n",
        );
        assert_eq!(one, other);
        assert_eq!(one.len(), 16);
        // Pinned: it must not change from one version to the next.
        assert_eq!(print("[reserves.grok]\nweekly = 0\n"), "f1dadfa00e43fb17");
        for different in [
            "[reserves.claude]\nweekly = 31\n\"weekly Fable\" = 20\n[reserves.grok]\nweekly = 0\n",
            "[reserves.claude]\nweekly = 30\nFable = 20\n[reserves.grok]\nweekly = 0\n",
            "[reserves.claude]\nweekly = 30\n\"weekly Fable\" = 20\n[reserves.codex]\nweekly = 0\n",
            "[reserves.claude]\nweekly = 30\n\"weekly Fable\" = 20\n",
        ] {
            assert_ne!(print(different), one, "{different}");
        }
    }

    #[test]
    fn bad_files_say_what_is_wrong_and_apply_nothing() {
        for (text, line, says) in [
            ("weekly = 3", 1, "goes under"),
            ("[reserve.claude]\nweekly = 3", 1, "expected [reserves."),
            ("[reserves.gemini]", 1, "expected [reserves."),
            ("[reserves.claude]\nweekly 3", 2, "LIMIT = PERCENT"),
            ("[reserves.claude]\nweekly Opus = 3", 2, "quote"),
            ("[reserves.claude]\n\"weekly = 3", 2, "not closed"),
            ("[reserves.claude]\nweekly = 30%", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = 101", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = -1", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = nan", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = 01", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = .5", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = 20.", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = 1e1", 2, "0 to 100"),
            ("[reserves.claude]\nweekly = 30.04", 2, "one decimal place"),
            ("[reserves.claude]\nweekly = 99.95", 2, "one decimal place"),
            (
                "[reserves.claude]\n\"weekly\\u0020Fable\" = 3",
                2,
                "escapes",
            ),
            ("[reserves.claude]\n\"week\u{1}ly\" = 3", 2, "control"),
            ("[reserves.claude]\n\"a  b\" = 1\n\"A B\" = 2", 3, "already"),
            ("[reserves.claude]\nweekly = 1\nWeekly = 2", 3, "already"),
            ("[reserves.claude]\n[reserves.claude]", 2, "already"),
        ] {
            let got = parse(text);
            let errors = got.errors();
            assert_eq!(errors.len(), 1, "{text}: {errors:?}");
            assert!(
                errors[0].starts_with(&format!("config.toml line {line}: "))
                    && errors[0].contains(says),
                "{text}: {errors:?}"
            );
            assert!(got.rules().is_empty() && got.fingerprint().is_none());
        }
    }

    #[test]
    fn a_rule_names_a_general_or_a_model_limit() {
        let rule = |limit: &str| Rule {
            tool: Tool::Claude,
            limit: limit.to_string(),
            percent: 1.0,
        };
        for (limit, window, scope, want) in [
            ("weekly", "weekly", None, Some(2)),
            ("Weekly", "weekly", None, Some(2)),
            ("weekly", "weekly", Some("Fable"), None),
            ("weekly", "weekly Opus", None, None),
            ("5-hour", "5-hour", Some("Spark"), None),
            ("fable", "weekly", Some("Fable"), Some(1)),
            ("weekly fable", "weekly", Some("Fable"), Some(2)),
            ("5-hour fable", "weekly", Some("Fable"), None),
            ("opus", "weekly Opus", None, Some(1)),
            ("weekly Opus", "weekly Opus", None, Some(2)),
            ("weekly Opus", "weekly", Some("Opus"), Some(2)),
            // A vendor's spacing does not stop a rule from matching.
            ("gpt big", "weekly", Some("GPT  Big "), Some(1)),
            ("weekly gpt big", "weekly", Some(" GPT\tBig"), Some(2)),
            ("weekly Opus", "weekly  Opus", None, Some(2)),
        ] {
            assert_eq!(rule(limit).matches(window, scope), want, "{limit} {window}");
        }
    }
}
