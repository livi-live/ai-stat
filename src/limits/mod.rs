//! The plan-limit view: collect readings, turn them into warnings and table
//! rows, and print them.

mod agent;
mod bar;
mod query;

use crate::accounts::{self, Tool};
use crate::agent::{Code, Warning};
use crate::cli::LimitsArgs;
use crate::reserves::{self, Reserves};
use crate::util::{self, capitalize, js_round, json_num, round1};
use crate::{settings, time};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;

/// One limit window as reported by a tool.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub plan: String,
    pub window: String,
    /// Percent used. `None` means not reported, never zero.
    pub used: Option<f64>,
    pub resets_at: Option<Timestamp>,
    pub stale: bool,
    pub paid_cents: f64,
    pub login: String,
    pub per_token: String,
    pub source: String,
    /// The model or quota bucket, for a limit that is not the general one.
    pub scope: Option<String>,
    /// The window's length, when it is a fixed one.
    pub window_minutes: Option<f64>,
    /// When a stale reading was taken.
    pub observed_at: Option<Timestamp>,
    /// Unused reset credits. They are only ever counted.
    pub banked_resets: Option<u64>,
    /// When the ones listed expire, soonest first.
    pub banked_expiry: Vec<Timestamp>,
}

/// What checking an account led to. An `enum` carries different data per case,
/// and `match` makes the compiler check that every case is handled.
#[derive(Debug)]
// A run makes only a handful of these, so boxing the reading would gain nothing.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    NotInstalled,
    NotSignedIn,
    /// Signed in (or unknown) but no numbers; the code and text say why.
    Problem(Code, String),
    /// A warning about an account that may also have readings. The account's
    /// name is put in front of its text.
    Note(Warning),
    /// Something worth knowing but not worth a warning: shown under `-v` only,
    /// after the account's name.
    Detail(String),
    /// The vendor's own command that would sign this account in. Set only when
    /// it is not signed in, or the CLI said the login failed.
    SignIn(String),
    Limit(Reading),
}

#[derive(Debug)]
pub struct Row {
    pub outcome: Outcome,
}

impl Row {
    fn limit(reading: Reading) -> Row {
        Row {
            outcome: Outcome::Limit(reading),
        }
    }
}

/// One line of the table, and one element of `limits` in `--json`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    tool: &'static str,
    plan: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    window: String,
    #[serde(serialize_with = "number")]
    left_percent: Option<f64>,
    /// Both only with reserves set; `usablePercent` is `null` where
    /// `leftPercent` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    reserve_percent: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usable_percent: Option<Value>,
    #[serde(serialize_with = "number")]
    hours_to_reset: Option<f64>,
    resets_at: Option<String>,
    stale: bool,
    #[serde(serialize_with = "number")]
    paid_cents: Option<f64>,
    #[serde(serialize_with = "number")]
    used: Option<f64>,
    login: String,
    per_token: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<String>,
    #[serde(skip)]
    window_minutes: Option<f64>,
    #[serde(skip)]
    banked_resets: Option<u64>,
    #[serde(skip)]
    banked_expiry: Vec<Timestamp>,
    /// `name` without the scope.
    #[serde(skip)]
    account_name: String,
    /// The reset instant, for printing in local time.
    #[serde(skip)]
    reset: Option<Timestamp>,
    /// Which of the checked accounts this row came from.
    #[serde(skip)]
    owner: usize,
}

fn number<S: serde::Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    v.map_or(Value::Null, json_num).serialize(s)
}

/// How to recover from a missing or expired login.
#[derive(Debug, Serialize)]
struct Hint {
    tool: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    hint: String,
    /// A login that stopped working, not one that was never made.
    #[serde(skip)]
    expired: bool,
}

#[derive(Default)]
struct Report {
    hints: Vec<Hint>,
    warnings: Vec<Warning>,
    not_in_use: Vec<String>,
    /// The same accounts, named briefly for `--agent`.
    not_in_use_short: Vec<String>,
    items: Vec<Item>,
    /// Quiet `-v` lines.
    details: Vec<String>,
    style: Style,
    /// One tool was asked for by name.
    named: bool,
    /// `accounts.conf` has errors, so an account may not have been checked.
    bad_accounts: bool,
    /// `none`, `set` or `error`, with the fingerprint when set.
    reserves: (&'static str, Option<String>),
    /// The rules that matched no limit, as `--oneline` names them.
    unmatched: Vec<String>,
}

impl Report {
    fn has_reserves(&self) -> bool {
        self.reserves.1.is_some()
    }
}

/// What is left above a reserve, never below zero.
fn usable(left: f64, reserve: f64) -> f64 {
    round1((left - reserve).max(0.0))
}

/// Give every limit its reserve and what is usable above it, and say which rules
/// match none. `only` is the tool asked for: other tools' rules are not judged.
fn apply_reserves(report: &mut Report, reserves: &Reserves, only: Option<Tool>) {
    report.reserves = (reserves.state(), reserves.fingerprint());
    let rules = reserves.rules();
    if rules.is_empty() {
        return;
    }
    let mut matched = vec![false; rules.len()];
    for item in report.items.iter_mut().filter(|i| i.note.is_none()) {
        let mut best: Option<(u8, f64)> = None;
        for (rule, matched) in rules.iter().zip(&mut matched) {
            let closeness = (rule.tool.name() == item.tool)
                .then(|| rule.matches(&item.window, item.scope.as_deref()))
                .flatten();
            let Some(closeness) = closeness else { continue };
            *matched = true;
            if best.is_none_or(|(had, _)| closeness > had) {
                best = Some((closeness, rule.percent));
            }
        }
        let reserve = best.map_or(0.0, |(_, percent)| percent);
        item.reserve_percent = Some(json_num(reserve));
        // An old reading does not say what can be used now.
        item.usable_percent = Some(
            item.left_percent
                .filter(|_| !item.stale)
                .map_or(Value::Null, |left| json_num(usable(left, reserve))),
        );
    }
    for (rule, _) in rules.iter().zip(matched).filter(|(_, matched)| !matched) {
        if only.is_some_and(|tool| tool != rule.tool) {
            continue;
        }
        report.unmatched.push(rule.short_name());
        let read = report
            .items
            .iter()
            .any(|i| i.note.is_none() && i.tool == rule.tool.name());
        let why = if read {
            String::new()
        } else {
            format!(" ({} gave no readings)", rule.tool.name())
        };
        report.warnings.push(Warning::new(
            Code::ReserveUnmatched,
            format!(
                "Reserve rule {} matches no reported limit{why}",
                rule.name()
            ),
        ));
    }
}

/// Changes to the table. The default is the plain table.
#[derive(Clone, Copy, Default)]
struct Style {
    /// Resets as `6d 21h` or `12m`.
    human: bool,
    pace: bool,
    /// Progress bars, and how to draw them. On unless turned off.
    bars: Option<bar::Glyphs>,
    /// A line in each bar at the share of the window still left.
    time_marker: bool,
    /// The width of the output, if known.
    columns: Option<usize>,
}

pub const PACE_CAVEAT: &str = "Pace is a rough linear guess from the rate so far in this window, \
                               not a prediction; bursty use will make it wrong.";

/// "12m", "4h 30m" or "6d 21h".
fn span_text(minutes: i64) -> String {
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{}d {}h", minutes / (24 * 60), minutes % (24 * 60) / 60)
    }
}

/// Whole minutes until `reset`, rounded up, never below zero.
fn minutes_until(reset: Timestamp, now: Timestamp) -> i64 {
    let seconds = (reset.as_second() - now.as_second()).max(0);
    (seconds + 59) / 60
}

/// The share of a window still left before its reset, for the marker in its bar.
/// `None` when that cannot be said: a stale reading, no reset or length, or a
/// reset that has passed or lies further off than the window is long.
fn time_left(item: &Item, now: Timestamp) -> Option<f64> {
    let (length, reset) = (item.window_minutes?, item.reset?);
    let remaining = (reset.as_second() - now.as_second()) as f64 / 60.0;
    if item.stale || length <= 0.0 || remaining <= 0.0 || remaining > length {
        return None;
    }
    // The whole minutes `--agent` gives as `minutesToReset`.
    Some((minutes_until(reset, now) as f64 / length).min(1.0))
}

/// The used share of a limit beside the passed share of its window.
struct Pace {
    used_percent: f64,
    elapsed_percent: f64,
    /// Elapsed less used, in whole percentage points: above zero is spare.
    spare_points: f64,
}

/// How what is left compares with spending a window evenly. `None` when that
/// cannot be said: unused, stale, past its reset, or of unknown length.
fn pace(item: &Item, now: Timestamp) -> Option<Pace> {
    let (left, length, reset) = (item.left_percent?, item.window_minutes?, item.reset?);
    let remaining = (reset.as_second() - now.as_second()) as f64 / 60.0;
    if item.stale || left >= 100.0 || length <= 0.0 || remaining <= 0.0 || remaining > length {
        return None;
    }
    Some(Pace {
        used_percent: round1(100.0 - left),
        elapsed_percent: round1(100.0 - 100.0 * remaining / length),
        spare_points: js_round(left - 100.0 * remaining / length),
    })
}

fn pace_text(item: &Item, now: Timestamp) -> Option<String> {
    let difference = pace(item, now)?.spare_points;
    Some(if difference > 0.0 {
        format!("{difference}pp spare")
    } else if difference < 0.0 {
        format!("{}pp over", -difference)
    } else {
        "even".to_string()
    })
}

/// The checked account: tool, optional label, and its rows.
type Checked<'a> = (Tool, Option<&'a str>, &'a [Row]);

fn build_report(checked: &[Checked], now: Timestamp) -> Report {
    let mut report = Report::default();
    let mut unknown_percent = Vec::new();
    for (owner, &(tool, label, rows)) in checked.iter().enumerate() {
        let suffix = label.map_or(String::new(), |l| format!(" ({l})"));
        // The long names the Node version uses in messages.
        let long = match tool {
            Tool::Claude => "Claude Code",
            Tool::Codex => "Codex",
            Tool::Grok => "Grok CLI",
        };
        for row in rows {
            let short = match row.outcome {
                Outcome::NotInstalled => Some(tool.name().to_string()),
                Outcome::NotSignedIn => Some(format!("{}{suffix}", tool.name())),
                _ => None,
            };
            if let Some(short) = short {
                if !report.not_in_use_short.contains(&short) {
                    report.not_in_use_short.push(short);
                }
            }
            match &row.outcome {
                Outcome::NotInstalled => {
                    let line = format!("{long} (not installed)");
                    if !report.not_in_use.contains(&line) {
                        report.not_in_use.push(line);
                    }
                }
                Outcome::NotSignedIn => report
                    .not_in_use
                    .push(format!("{long}{suffix} (not signed in)")),
                Outcome::Problem(code, why) => {
                    let mut warning = Warning::new(*code, format!("{long}{suffix}: {why}"));
                    if tool == Tool::Grok && *code == Code::QueryFailed {
                        warning.brief = Some(format!("{long}{suffix}: n/a (grok usage failed)"));
                    }
                    report.warnings.push(warning);
                }
                Outcome::Note(note) => report.warnings.push(Warning {
                    text: format!("{long}{suffix}: {}", note.text),
                    ..note.clone()
                }),
                Outcome::Detail(text) => {
                    let line = format!("{}{suffix}: {text}", tool.name());
                    if !report.details.contains(&line) {
                        report.details.push(line);
                    }
                }
                Outcome::SignIn(command) => report.hints.push(Hint {
                    tool: tool.name(),
                    account: label.map(str::to_string),
                    hint: command.clone(),
                    expired: !rows
                        .iter()
                        .any(|r| matches!(r.outcome, Outcome::NotSignedIn)),
                }),
                Outcome::Limit(reading) => {
                    let name = tool.name();
                    let (r, doubts) = checked_reading(reading, now);
                    let r = &r;
                    for (code, doubt) in doubts {
                        let text = format!("{name}{suffix} ({}): {doubt}", r.window);
                        report.warnings.push(Warning::new(code, text));
                    }
                    let mut warn =
                        |code, text: String| report.warnings.push(Warning::new(code, text));
                    if r.paid_cents > 0.0 {
                        let dollars = r.paid_cents / 100.0;
                        warn(
                            Code::PaidUsage,
                            format!("PAID USAGE: {name}{suffix} pay-as-you-go ${dollars:.2} this period"),
                        );
                    } else if r.per_token.starts_with("YES") || r.per_token.starts_with("CHECK") {
                        let code = if r.per_token.starts_with("YES") {
                            Code::PaidUsage
                        } else {
                            Code::BillingUnknown
                        };
                        let text = format!("{name}{suffix} per-token billing: {}", r.per_token);
                        warn(code, text);
                    }
                    if r.stale {
                        let window = match &r.scope {
                            Some(scope) => format!("{} {scope}", r.window),
                            None => r.window.clone(),
                        };
                        let age = r.observed_at.map_or("age unknown".to_string(), |at| {
                            let minutes = (now.as_second() - at.as_second()).max(0) / 60;
                            format!("read {} ago", span_text(minutes))
                        });
                        let passed = if r.resets_at.is_some_and(|reset| reset <= now) {
                            "; its reset time has passed, which does not show that the \
                             limit has reset"
                        } else {
                            ""
                        };
                        // A Codex fallback comes from logs, which do not say
                        // who was signed in.
                        let whose = if tool == Tool::Codex {
                            "; the reading may be from a different login"
                        } else {
                            ""
                        };
                        warn(
                            Code::Stale,
                            format!(
                                "{long} ({window}){suffix} numbers are stale (live query \
                                 failed), {age}{passed}{whose}"
                            ),
                        );
                    }
                    if r.used.is_none() {
                        unknown_percent.push(Warning::new(
                            Code::UnknownUsage,
                            format!(
                                "{name}{suffix} ({}) usage percentage is unavailable",
                                r.window
                            ),
                        ));
                    }
                    report.items.push(Item {
                        owner,
                        ..item(tool, label, r, now)
                    });
                }
            }
        }
    }
    report.warnings.append(&mut unknown_percent);
    // Each window of an account can raise the same warning.
    let mut said = std::collections::HashSet::new();
    report
        .warnings
        .retain(|w| said.insert((w.code, w.text.clone(), w.scope.clone(), w.stale)));
    add_grok_placeholders(&mut report.items);
    report
}

/// The reading without values that cannot be right, and what is doubtful about
/// it. A reset time of zero and a negative percentage are dropped, not shown.
fn checked_reading(reading: &Reading, now: Timestamp) -> (Reading, Vec<(Code, String)>) {
    let mut r = reading.clone();
    let mut doubts = Vec::new();
    if let Some(used) = r.used.filter(|&u| u < 0.0) {
        r.used = None;
        doubts.push((
            Code::InvalidReading,
            format!("the reported usage of {used}% is not possible"),
        ));
    }
    if r.resets_at.is_some_and(|t| t <= Timestamp::UNIX_EPOCH) {
        r.resets_at = None;
        doubts.push((
            Code::InvalidReading,
            "the reported reset time is not a real time".to_string(),
        ));
    }
    // An old reading already says so in its own warning.
    if !r.stale && r.resets_at.is_some_and(|t| t <= now) {
        doubts.push((
            Code::ResetPassed,
            "the reported reset time has already passed, so this reading may be out of date"
                .to_string(),
        ));
    }
    (r, doubts)
}

/// Every account's 5-hour and weekly limit readings, as the providers gave them,
/// for a job record.
pub fn snapshot() -> Vec<Value> {
    let (extras, _) = accounts::load();
    let accounts = query::accounts(&extras, None);
    let answers = query::query_all(&accounts);
    let checked: Vec<Checked> = accounts
        .iter()
        .zip(&answers)
        .map(|(a, rows)| (a.tool, a.label.as_deref(), rows.as_slice()))
        .collect();
    raw_readings(&checked)
}

fn raw_readings(checked: &[Checked]) -> Vec<Value> {
    let mut out = Vec::new();
    for &(tool, label, rows) in checked {
        let cached = rows
            .iter()
            .any(|r| matches!(&r.outcome, Outcome::Note(w) if w.code == Code::PossiblyCached));
        for row in rows {
            let mut entry = match &row.outcome {
                Outcome::Limit(r) if r.window == "5-hour" || r.window.starts_with("weekly") => {
                    let mut entry = serde_json::json!({"window": r.window,
                        "usedPercent": r.used, "resetsAt": r.resets_at.map(time::iso)});
                    if let Some(scope) = &r.scope {
                        entry["scope"] = scope.as_str().into();
                    }
                    if r.stale {
                        entry["stale"] = true.into();
                        entry["observedAt"] = r.observed_at.map(time::iso).into();
                    }
                    if cached {
                        entry["possiblyCached"] = true.into();
                    }
                    entry
                }
                // The reason is not stored: it may quote another program.
                Outcome::Problem(code, _) => serde_json::json!({ "unavailable": code }),
                _ => continue,
            };
            entry["tool"] = tool.name().into();
            if let Some(label) = label {
                entry["account"] = label.into();
            }
            out.push(entry);
        }
    }
    out
}

/// Warn about every window at or below `percent` left.
fn warn_below(report: &mut Report, percent: f64) {
    let low = report.items.iter().filter_map(|i| {
        let left = i.left_percent.filter(|&left| left <= percent)?;
        Some(Warning::new(
            Code::LowAllowance,
            format!(
                "{} ({}) has {}% left (warning at {percent}%)",
                i.name,
                i.window,
                js_round(left)
            ),
        ))
    });
    let low: Vec<Warning> = low.collect();
    report.warnings.extend(low);
}

/// Should `--strict` fail? Paid use is not a failure; anything that leaves a
/// limit unknown, doubtful or low is.
fn strict_failure(report: &Report, selected: bool) -> bool {
    // A tool asked for by name has to be there.
    (selected && !report.not_in_use_short.is_empty())
        // An account that could not be listed was never checked.
        || report.bad_accounts
        // Reserves were asked for and are not applied.
        || report.reserves.0 == "error"
        || report.warnings.iter().any(|w| {
            matches!(
                w.code,
                Code::QueryFailed
                    | Code::NoLimits
                    | Code::GrokUnsupported
                    | Code::Stale
                    | Code::UnknownUsage
                    | Code::FieldMissing
                    | Code::BillingUnknown
                    | Code::UsageRestricted
                    | Code::LowAllowance
                    | Code::InvalidReading
                    | Code::ResetPassed
                    | Code::PossiblyCached
            )
        })
}

/// A plan without the product's name before it: "ChatGPT plus" -> "plus".
fn plan_name(plan: &str) -> &str {
    match plan.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("chatgpt") => plan[7..].trim_start(),
        _ => plan,
    }
}

fn item(tool: Tool, label: Option<&str>, r: &Reading, now: Timestamp) -> Item {
    let plan = plan_name(&r.plan).to_string();
    let mut name = tool.name().to_string();
    if !plan.is_empty() {
        name = format!("{name} {}", capitalize(&plan));
    }
    if let Some(label) = label {
        name = format!("{name} ({label})");
    }
    let account_name = util::printable(&name);
    if let Some(scope) = &r.scope {
        name = format!("{name} · {scope}");
    }
    let hours = r.resets_at.map(|reset| {
        let ms = reset.as_millisecond() - now.as_millisecond();
        round1((ms as f64 / 3_600_000.0).max(0.0))
    });
    Item {
        tool: tool.name(),
        plan: util::printable(&plan),
        name: util::printable(&name),
        account: label.map(str::to_string),
        window: r.window.clone(),
        left_percent: r.used.map(|u| round1((100.0 - u).max(0.0))),
        reserve_percent: None,
        usable_percent: None,
        hours_to_reset: hours,
        resets_at: r.resets_at.map(time::iso),
        stale: r.stale,
        paid_cents: Some(r.paid_cents),
        used: r.used.map(round1),
        login: r.login.clone(),
        per_token: r.per_token.clone(),
        source: r.source.clone(),
        note: None,
        scope: r.scope.clone(),
        observed_at: r.observed_at.map(time::iso),
        window_minutes: r.window_minutes,
        banked_resets: r.banked_resets,
        banked_expiry: r.banked_expiry.clone(),
        account_name,
        reset: r.resets_at,
        owner: 0,
    }
}

/// Grok has no 5-hour limit; a placeholder row makes that visible.
fn add_grok_placeholders(items: &mut Vec<Item>) {
    let grok = Tool::Grok.name();
    let mut extra: Vec<Item> = Vec::new();
    for g in items.iter().filter(|i| i.tool == grok) {
        let covered = items
            .iter()
            .chain(&extra)
            .any(|i| i.tool == grok && i.account == g.account && i.window == "5-hour");
        if !covered {
            extra.push(Item {
                tool: grok,
                plan: g.plan.clone(),
                name: g.name.clone(),
                account: g.account.clone(),
                window: "5-hour".to_string(),
                left_percent: None,
                reserve_percent: None,
                usable_percent: None,
                hours_to_reset: None,
                resets_at: None,
                stale: false,
                paid_cents: g.paid_cents,
                used: None,
                login: g.login.clone(),
                per_token: g.per_token.clone(),
                source: "no 5-hour limit".to_string(),
                note: Some("no 5-hour limit"),
                scope: None,
                observed_at: None,
                window_minutes: None,
                banked_resets: None,
                banked_expiry: Vec::new(),
                account_name: g.account_name.clone(),
                reset: None,
                owner: g.owner,
            });
        }
    }
    items.append(&mut extra);
}

fn hours_text(hours: Option<f64>) -> String {
    match hours {
        None => "n/a".to_string(),
        Some(h) if h < 10.0 => format!("{h:.1}h"),
        Some(h) => format!("{}h", js_round(h)),
    }
}

fn percent_text(v: Option<f64>) -> String {
    v.map_or("n/a".to_string(), |v| format!("{}%", js_round(v)))
}

/// The groups (window names) in display order.
fn groups(items: &[Item]) -> Vec<&str> {
    const ORDER: [&str; 5] = [
        "5-hour",
        "weekly",
        "weekly Opus",
        "weekly Sonnet",
        "monthly",
    ];
    let mut groups: Vec<&str> = Vec::new();
    for i in items {
        if !groups.contains(&i.window.as_str()) {
            groups.push(&i.window);
        }
    }
    // Stable sort: windows we do not know keep their order, at the end.
    groups.sort_by_key(|g| ORDER.iter().position(|o| o == g).unwrap_or(ORDER.len()));
    groups
}

fn render(report: &Report, verbose: bool, host: &str, now: Timestamp) -> String {
    let mut out = vec![format!(
        "AI usage · {host} · {}",
        time::short_with_zone(now)
    )];
    for w in report.warnings.iter().filter(|w| needs_attention(w)) {
        out.push(format!("\x1b[1;31m!! {}\x1b[0m", util::printable(&w.text)));
    }
    out.extend(report.hints.iter().filter(|h| h.expired).map(hint_line));
    let name_width = report
        .items
        .iter()
        .map(|i| i.name.chars().count())
        .fold(12, usize::max);
    let barred = |window: &str| window == "5-hour" || window.starts_with("weekly");
    // Bars are for the plain table only, at the far right. All rows have them or
    // none does, and they are left out where they would make a row wrap.
    let reset = if report.style.human { 7 } else { 6 };
    let pace_width = if report.style.pace { 12 } else { 0 };
    let reserved = report.has_reserves();
    let usable_width = if reserved { 8 } else { 0 };
    let row = name_width + 8 + usable_width + reset + pace_width + bar::WIDTH + 2;
    let usable = |i: &Item| percent_text(i.usable_percent.as_ref().and_then(Value::as_f64));
    let bars = report
        .style
        .bars
        .filter(|_| !verbose && bar::fits(report.style.columns, row));
    // The marker takes one column more. Where only that is missing, the bars
    // stay and the marker goes.
    let marked = report.style.time_marker && bar::fits(report.style.columns, row + 1);
    for group in groups(&report.items) {
        let mut rows: Vec<&Item> = report.items.iter().filter(|i| i.window == group).collect();
        // Soonest reset first, by the exact time; rows without one go last.
        rows.sort_by_key(|i| (i.reset.is_none(), i.reset));
        out.push(String::new());
        let title = group.to_uppercase();
        let resets = |i: &Item| match (report.style.human, i.reset) {
            (true, Some(reset)) => span_text(minutes_until(reset, now)),
            _ => hours_text(i.hours_to_reset),
        };
        let pace = |i: &Item| pace_text(i, now).unwrap_or_else(|| "-".to_string());
        // Nothing where there is no percentage, and in other windows.
        let drawn = |i: &Item| {
            let left = i.left_percent.filter(|_| barred(&i.window));
            let glyphs = bars?;
            let drawn = Some(bar::draw(glyphs, left)).filter(|b| !b.is_empty())?;
            Some(match time_left(i, now) {
                _ if !marked => drawn,
                Some(share) => bar::mark(glyphs, &drawn, share),
                // As wide as the marked ones.
                None => format!("{drawn} "),
            })
        };
        if !verbose {
            let width = rows
                .iter()
                .map(|i| resets(i).chars().count())
                .fold(6, usize::max);
            let column = if reserved { "  Usable" } else { "" };
            let mut header = format!("{title:<name_width$}  Left{column}  {:<width$}", "Resets");
            if report.style.pace {
                header.push_str("  Pace");
            }
            out.push(header.trim_end().to_string());
            let pace_column = rows
                .iter()
                .map(|i| pace(i).chars().count())
                .fold(4, usize::max);
            for i in rows {
                let column = match reserved {
                    true => format!("  {:>6}", usable(i)),
                    false => String::new(),
                };
                let mut line = format!(
                    "{:<name_width$}  {:>4}{column}  {:>width$}",
                    i.name,
                    percent_text(i.left_percent),
                    resets(i),
                );
                let bar = drawn(i);
                if report.style.pace {
                    // Padded only where a bar follows.
                    let column = bar.as_ref().map_or(0, |_| pace_column);
                    line.push_str(&format!("  {:<column$}", pace(i)));
                }
                if let Some(bar) = bar {
                    line.push_str(&format!("  {bar}"));
                }
                out.push(line);
            }
        } else {
            let mut header = vec![
                title.as_str(),
                "Left",
                "Used",
                "Resets",
                "Resets at",
                "Login",
                "Per-token billing",
                "Source",
            ];
            if report.style.pace {
                header.push("Pace");
            }
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|i| {
                    let mut row = vec![
                        i.name.clone(),
                        percent_text(i.left_percent),
                        percent_text(i.used),
                        resets(i),
                        i.reset.map_or("n/a".to_string(), time::short_with_zone),
                        i.login.clone(),
                        i.per_token.clone(),
                        i.source.clone(),
                    ];
                    if report.style.pace {
                        row.push(pace(i));
                    }
                    row
                })
                .collect();
            let mut cells = cells;
            let mut right = vec![1, 2, 3];
            if reserved {
                header.splice(2..2, ["Usable", "Reserve"]);
                for (row, i) in cells.iter_mut().zip(&rows) {
                    let reserve = i.reserve_percent.as_ref().and_then(Value::as_f64);
                    let reserve = reserve.map_or("-".to_string(), |r| format!("{r}%"));
                    row.splice(2..2, [usable(i), reserve]);
                }
                right = vec![1, 2, 3, 4, 5];
            }
            out.push(util::table(&header, &cells, &right));
        }
    }
    if report.style.pace {
        out.push(String::new());
        out.push(PACE_CAVEAT.to_string());
    }
    if verbose {
        let mut banked: Vec<(usize, &str, u64, &[Timestamp])> = report
            .items
            .iter()
            .filter_map(|i| {
                let name = i.account_name.as_str();
                Some((i.owner, name, i.banked_resets?, i.banked_expiry.as_slice()))
            })
            .collect();
        banked.sort_by_key(|b| b.0);
        banked.dedup_by_key(|b| b.0);
        if !banked.is_empty() || !report.details.is_empty() {
            out.push(String::new());
        }
        for (_, name, count, expiry) in banked {
            // The count is the reply's; its list of dates may be shorter.
            let dated: Vec<String> = expiry
                .iter()
                .take(usize::try_from(count).unwrap_or(usize::MAX))
                .map(|&at| time::short_with_zone(at))
                .collect();
            let expires = match dated.is_empty() {
                true => String::new(),
                false => format!(
                    ", expir{} {}",
                    if count == 1 { "es" } else { "ing" },
                    dated.join("; ")
                ),
            };
            out.push(format!(
                "{name}: {count} banked reset{}{expires} (ai-stat never uses them)",
                if count == 1 { "" } else { "s" }
            ));
        }
        out.extend(report.details.iter().map(|d| util::printable(d)));
    }
    if verbose {
        let quiet: Vec<String> = report
            .warnings
            .iter()
            .filter(|w| !needs_attention(w))
            .map(|w| util::printable(&w.text))
            .collect();
        if !quiet.is_empty() {
            out.push(String::new());
            out.extend(quiet);
        }
    }
    if let Some(line) = not_in_use_line(report, verbose) {
        out.push(String::new());
        out.push(line);
        // Signing in is only worth a line where the tool is said to be missing.
        out.extend(report.hints.iter().filter(|h| !h.expired).map(hint_line));
    }
    out.join("\n")
}

fn hint_line(hint: &Hint) -> String {
    let account = hint
        .account
        .as_ref()
        .map_or(String::new(), |a| format!(" ({a})"));
    let again = if hint.expired { " again" } else { "" };
    util::printable(&format!(
        "To sign in{again} to {}{account}: {}",
        hint.tool, hint.hint
    ))
}

/// Paid use that is only possible, with nothing spent, is not worth a red line
/// on every run. (Spending has its own code, `PaidUsage`.)
fn needs_attention(w: &Warning) -> bool {
    w.code != Code::PaidFallback
}

/// Which tools are missing. Shown when asked for more detail, when the missing
/// tool was named, or when there would otherwise be nothing to show.
fn not_in_use_line(report: &Report, verbose: bool) -> Option<String> {
    let wanted = verbose || report.named || report.items.is_empty();
    (wanted && !report.not_in_use.is_empty())
        .then(|| format!("Not in use here: {}", report.not_in_use.join(", ")))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonReport<'a> {
    host: &'a str,
    checked_at: String,
    /// Left out when no reserves are configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    reserves: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reserves_fingerprint: Option<&'a str>,
    warnings: &'a [&'a str],
    not_in_use: &'a [String],
    #[serde(skip_serializing_if = "<[Hint]>::is_empty")]
    hints: &'a [Hint],
    limits: &'a [Item],
}

/// Everything on one line: each account's windows and what is left of them.
fn oneline(report: &Report) -> String {
    let mut accounts: Vec<(usize, String)> = Vec::new();
    for i in report.items.iter().filter(|i| i.note.is_none()) {
        let window = match i.window.as_str() {
            "5-hour" => "5h".to_string(),
            "weekly" => "wk".to_string(),
            "monthly" => "mo".to_string(),
            other => other.replace("weekly ", "wk "),
        };
        let scope = i.scope.as_ref().map_or(String::new(), |s| format!(" {s}"));
        let stale = if i.stale { " (stale)" } else { "" };
        let part = format!("{window}{scope} {}{stale}", percent_text(i.left_percent));
        match accounts.iter_mut().find(|(owner, _)| *owner == i.owner) {
            Some((_, text)) => {
                text.push_str(", ");
                text.push_str(&part);
            }
            None => accounts.push((i.owner, format!("{} {part}", i.account_name))),
        }
    }
    let mut parts: Vec<String> = accounts.into_iter().map(|(_, text)| text).collect();
    if parts.is_empty() {
        parts.push("no limit readings".to_string());
    }
    parts.extend(not_in_use_line(report, false));
    let mut codes: Vec<String> = Vec::new();
    for w in report.warnings.iter().filter(|w| needs_attention(w)) {
        let code = serde_json::to_value(w.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let code = match w.code {
            Code::ReserveUnmatched => format!("{code} ({})", report.unmatched.join(", ")),
            _ => code,
        };
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    if !codes.is_empty() {
        parts.push(format!("!! {}", codes.join(", ")));
    }
    format!("Left: {}", parts.join(" | "))
}

/// Which of the outputs was asked for.
#[derive(Clone, Copy)]
pub enum Mode {
    Table { verbose: bool },
    Json,
    Agent,
    Oneline,
}

impl Mode {
    /// The command line rejects `json` together with `agent`.
    pub fn new(json: bool, verbose: bool, agent: bool) -> Mode {
        if agent {
            Mode::Agent
        } else if json {
            Mode::Json
        } else {
            Mode::Table { verbose }
        }
    }
}

/// What to print, and the exit code. Only `--agent` reports a failed check by
/// the code.
fn output(report: &Report, mode: Mode, host: &str, now: Timestamp) -> (String, u8) {
    match mode {
        Mode::Table { verbose } => (render(report, verbose, host, now), 0),
        Mode::Json => {
            let warnings: Vec<&str> = report.warnings.iter().map(|w| w.text.as_str()).collect();
            let json = util::json_pretty(&JsonReport {
                host,
                checked_at: time::iso(now),
                reserves: Some(report.reserves.0).filter(|s| !matches!(*s, "" | "none")),
                reserves_fingerprint: report.reserves.1.as_deref(),
                warnings: &warnings,
                not_in_use: &report.not_in_use,
                hints: &report.hints,
                limits: &report.items,
            });
            (json, 0)
        }
        Mode::Agent => (agent::render(report, now), agent::exit_code(report)),
        Mode::Oneline => (oneline(report), 0),
    }
}

/// `--strict` exit codes: no usable reading, or something doubtful or low.
fn strict_code(report: &Report, selected: bool) -> u8 {
    match agent::exit_code(report) {
        0 if strict_failure(report, selected) => STRICT_FAILURE,
        code => code,
    }
}

const STRICT_FAILURE: u8 = 4;

/// Run the whole plan-limit command. Returns the exit code.
pub fn run(args: &LimitsArgs) -> u8 {
    let (extras, mut config_errors) = accounts::load();
    let bad_accounts = !config_errors.is_empty();
    let settings = settings::load(&mut config_errors);
    let reserves = reserves::load();
    config_errors.extend(reserves.errors().iter().cloned());
    let accounts = query::accounts(&extras, args.tool);
    let answers = query::query_all(&accounts);

    let checked: Vec<Checked> = accounts
        .iter()
        .zip(&answers)
        .map(|(a, rows)| (a.tool, a.label.as_deref(), rows.as_slice()))
        .collect();
    // Times are measured from after the queries, which take a few seconds.
    let now = Timestamp::now();
    let mut report = build_report(&checked, now);
    report.bad_accounts = bad_accounts;
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    present(
        args,
        report,
        config_errors,
        &settings,
        &reserves,
        &host,
        now,
    )
}

/// `ai-stat --demo`: made-up readings, with no settings or accounts read.
pub fn demo(args: &LimitsArgs, reserves: &Reserves) -> u8 {
    let now = Timestamp::now();
    let sample: Vec<(Tool, Vec<Row>)> = query::sample(now)
        .into_iter()
        .filter(|(tool, _)| args.tool.is_none_or(|wanted| wanted == *tool))
        .collect();
    let checked: Vec<Checked> = sample
        .iter()
        .map(|(tool, rows)| (*tool, None, rows.as_slice()))
        .collect();
    let report = build_report(&checked, now);
    let settings = settings::Settings::default();
    present(
        args,
        report,
        Vec::new(),
        &settings,
        reserves,
        "demo-host",
        now,
    )
}

/// Add what the command line and the settings ask for, and print.
fn present(
    args: &LimitsArgs,
    mut report: Report,
    config_errors: Vec<String>,
    settings: &settings::Settings,
    reserves: &Reserves,
    host: &str,
    now: Timestamp,
) -> u8 {
    let mode = if args.oneline {
        Mode::Oneline
    } else {
        Mode::new(args.json, args.verbose, args.agent)
    };
    let config_warnings = config_errors
        .into_iter()
        .map(|text| Warning::new(Code::Config, text));
    report.warnings.splice(0..0, config_warnings);
    report.named = args.tool.is_some();
    apply_reserves(&mut report, reserves, args.tool);
    if let Some(percent) = args.warn_below {
        warn_below(&mut report, percent);
    }
    report.style = Style {
        // The flag wins over the settings file.
        human: args.human_resets.unwrap_or(settings.human_resets),
        pace: args.pace,
        bars: args.bars.unwrap_or(!settings.no_bars).then(bar::glyphs),
        time_marker: args.time_marker.unwrap_or(!settings.no_time_marker),
        columns: bar::columns(),
    };

    let (text, code) = output(&report, mode, host, now);
    util::say(&text);
    if args.strict {
        strict_code(&report, args.tool.is_some())
    } else {
        code
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn limit(plan: &str, window: &str, used: f64, reset: &str) -> Row {
        Row::limit(Reading {
            plan: plan.into(),
            window: window.into(),
            used: Some(used),
            resets_at: time::parse_iso(reset),
            per_token: "no (subscription)".into(),
            ..Reading::default()
        })
    }

    /// Two windows, three tools, sorted by soonest reset.
    #[test]
    fn renders_the_grouped_table() {
        let now = ts("2026-12-29T21:30:00Z");
        let claude = [
            limit("pro", "5-hour", 0.0, "2026-12-30T00:12:00Z"),
            limit("pro", "weekly", 0.0, "2027-01-03T00:30:00Z"),
        ];
        let codex = [
            limit("plus", "5-hour", 3.0, "2026-12-29T23:42:00Z"),
            limit("plus", "weekly", 0.0, "2027-01-05T18:30:00Z"),
        ];
        let grok = [limit("Premium", "weekly", 46.0, "2026-12-30T18:30:00Z")];
        let report = build_report(
            &[
                (Tool::Claude, None, &claude),
                (Tool::Codex, None, &codex),
                (Tool::Grok, None, &grok),
            ],
            now,
        );
        assert!(report.warnings.is_empty());
        let expected = "\
AI usage · my-laptop · Tue Dec 29, 4:30 PM EST

5-HOUR        Left  Resets
Codex Plus     97%    2.2h
Claude Pro    100%    2.7h
Grok Premium   n/a     n/a

WEEKLY        Left  Resets
Grok Premium   54%     21h
Claude Pro    100%     99h
Codex Plus    100%    165h";
        assert_eq!(render(&report, false, "my-laptop", now), expected);
    }

    #[test]
    fn bars_show_what_is_left_beside_the_two_limits() {
        let now = ts("2026-12-29T21:30:00Z");
        let claude = [
            limit("pro", "5-hour", 28.0, "2026-12-30T00:12:00Z"),
            limit("pro", "monthly", 10.0, "2027-01-03T00:30:00Z"),
        ];
        let grok = [limit("Premium", "weekly", 46.0, "2026-12-30T18:30:00Z")];
        let mut report = build_report(
            &[(Tool::Claude, None, &claude), (Tool::Grok, None, &grok)],
            now,
        );
        report.style.bars = Some(bar::Glyphs::Dots);
        let expected = "\
AI usage · my-laptop · Tue Dec 29, 4:30 PM EST

5-HOUR        Left  Resets
Claude Pro     72%    2.7h  ●●●●●●●○○○
Grok Premium   n/a     n/a

WEEKLY        Left  Resets
Grok Premium   54%     21h  ●●●●●○○○○○

MONTHLY       Left  Resets
Claude Pro     90%     99h";
        assert_eq!(render(&report, false, "my-laptop", now), expected);

        // After the pace column too, and never with -v.
        report.style.pace = true;
        let paced = render(&report, false, "h", now);
        let row = paced.lines().find(|l| l.contains("72%")).unwrap();
        assert!(row.ends_with("  ●●●●●●●○○○"), "{paced}");
        report.style.pace = false;
        assert!(!render(&report, true, "h", now).contains('●'));
        report.style.bars = Some(bar::Glyphs::Ascii);
        let ascii = render(&report, false, "h", now);
        assert!(ascii.contains("2.7h  #######---"), "{ascii}");

        for narrow in [30, 59] {
            report.style.columns = Some(narrow);
            assert!(!render(&report, false, "h", now).contains("###"));
        }
        report.style.columns = Some(60);
        assert!(render(&report, false, "h", now).contains("###"));

        // Never outside the table.
        report.style.columns = None;
        for mode in [Mode::Json, Mode::Agent, Mode::Oneline] {
            let (text, _) = output(&report, mode, "h", now);
            assert!(!text.contains("###"), "{text}");
        }
    }

    #[test]
    fn bars_carry_a_time_left_marker_where_the_reset_can_be_used() {
        let now = ts("2026-12-29T21:30:00Z");
        let row = |plan: &str, used: Option<f64>, reset: &str, minutes: Option<f64>, stale| {
            Row::limit(Reading {
                plan: plan.into(),
                window: "5-hour".into(),
                used,
                resets_at: time::parse_iso(reset),
                window_minutes: minutes,
                stale,
                ..Reading::default()
            })
        };
        let five = Some(300.0);
        // 177 and 37.5 minutes of 300 left: 59% and 12.5%.
        let rows = [
            row("a", Some(31.0), "2026-12-30T00:27:00Z", five, false),
            row("b", Some(46.0), "2026-12-29T22:07:30Z", five, false),
            row("full", Some(46.0), "2026-12-30T02:30:00Z", five, false),
            row("stale", Some(46.0), "2026-12-30T00:27:00Z", five, true),
            row("passed", Some(46.0), "2026-12-29T21:30:00Z", five, false),
            row("far", Some(46.0), "2026-12-30T02:31:00Z", five, false),
            row("noreset", Some(46.0), "", five, false),
            row("nolength", Some(46.0), "2026-12-30T00:27:00Z", None, false),
            row("unknown", None, "2026-12-30T00:27:00Z", five, false),
        ];
        let mut report = build_report(&[(Tool::Codex, None, &rows)], now);
        report.style.bars = Some(bar::Glyphs::Dots);
        report.style.time_marker = true;
        let text = render(&report, false, "h", now);
        let line = |plan: &str| {
            let start = format!("Codex {} ", capitalize(plan));
            text.lines().find(|l| l.starts_with(&start)).unwrap()
        };
        assert!(line("a").ends_with("  ●●●●●●│●○○○"), "{text}");
        assert!(line("b").ends_with("  ●│●●●●○○○○○"), "{text}");
        assert!(line("full").ends_with("  ●●●●●○○○○○│"), "{text}");
        for plan in ["stale", "passed", "far", "noreset", "nolength"] {
            assert!(line(plan).ends_with("  ●●●●●○○○○○ "), "{plan}: {text}");
        }
        assert!(!line("unknown").contains(['●', '│']), "{text}");
        // Every bar starts in the same column and takes the same room.
        let widths: Vec<usize> = text
            .lines()
            .filter(|l| l.contains('●'))
            .map(|l| l.chars().count())
            .collect();
        assert!(widths.iter().all(|&w| w == widths[0]), "{text}");

        // With the pace column before it, and in ASCII.
        report.style.pace = true;
        assert!(render(&report, false, "h", now).contains("●●●●●●│●○○○"));
        report.style.pace = false;
        report.style.bars = Some(bar::Glyphs::Ascii);
        assert!(render(&report, false, "h", now).contains("######|#---"));

        // One column short of the marker, with a name long enough for that to
        // happen above 60 columns: the plain bar stays.
        let long = "x".repeat(40);
        let wide_row = [row(&long, Some(31.0), "2026-12-30T00:27:00Z", five, false)];
        let mut wide = build_report(&[(Tool::Codex, None, &wide_row)], now);
        wide.style = report.style;
        let full = render(&wide, false, "h", now);
        let width = full.lines().find(|l| l.contains('|')).unwrap().len();
        wide.style.columns = Some(width);
        assert!(render(&wide, false, "h", now).contains("######|#---"));
        wide.style.columns = Some(width - 1);
        let tight = render(&wide, false, "h", now);
        assert!(
            tight.contains("#######---") && !tight.contains('|'),
            "{tight}"
        );

        // Opted out: exactly the plain bar, with no padding.
        report.style.time_marker = false;
        let plain = render(&report, false, "h", now);
        assert!(
            !plain.contains('|') && !plain.lines().any(|l| l.ends_with(' ')),
            "{plain}"
        );

        // Never outside the plain table.
        report.style.time_marker = true;
        assert!(!render(&report, true, "h", now).contains("|#"));
        for mode in [Mode::Json, Mode::Agent, Mode::Oneline] {
            let (out, _) = output(&report, mode, "h", now);
            // `--oneline` has bars of its own between accounts, so look for cells.
            assert!(!out.contains("###") && !out.contains("|#"), "{out}");
        }
    }

    #[test]
    fn verbose_dates_the_banked_resets_listed() {
        let now = ts("2026-12-29T21:30:00Z");
        let mut row = halfway(50.0, false);
        if let Outcome::Limit(r) = &mut row.outcome {
            r.banked_resets = Some(2);
            r.banked_expiry = vec![ts("2027-01-10T17:00:00Z")];
        }
        let report = build_report(&[(Tool::Codex, None, &[row])], now);
        let text = render(&report, true, "h", now);
        assert!(
            text.contains("2 banked resets, expiring Sun Jan 10, 12:00 PM EST (ai-stat"),
            "{text}"
        );
    }

    #[test]
    fn warnings_and_not_in_use() {
        let now = ts("2026-12-29T21:30:00Z");
        let grok = [Row::limit(Reading {
            window: "weekly".into(),
            paid_cents: 150.0,
            per_token: "YES ($1.50 spent)".into(),
            ..Reading::default()
        })];
        let claude = [Row {
            outcome: Outcome::NotSignedIn,
        }];
        let codex = [Row {
            outcome: Outcome::Problem(Code::NoLimits, "n/a (no limit windows returned)".into()),
        }];
        let report = build_report(
            &[
                (Tool::Claude, None, &claude),
                (Tool::Codex, Some("work"), &codex),
                (Tool::Grok, None, &grok),
            ],
            now,
        );
        assert_eq!(report.not_in_use, ["Claude Code (not signed in)"]);
        let texts: Vec<&str> = report.warnings.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Codex (work): n/a (no limit windows returned)",
                "PAID USAGE: Grok pay-as-you-go $1.50 this period",
                "Grok (weekly) usage percentage is unavailable",
            ]
        );
        // Weekly reading plus the 5-hour placeholder, both n/a.
        assert_eq!(report.items.len(), 2);
        let text = render(&report, true, "h", now);
        assert!(text.contains("Not in use here: Claude Code (not signed in)"));
        assert!(!text.contains("100%"));
    }

    #[test]
    fn labels_and_plan_names() {
        let now = ts("2026-12-29T21:30:00Z");
        let Outcome::Limit(r) = limit("ChatGPT plus", "weekly", 1.0, "").outcome else {
            panic!()
        };
        let item = item(Tool::Codex, Some("work"), &r, now);
        assert_eq!(item.name, "Codex Plus (work)");
        assert_eq!(item.hours_to_reset, None);
    }

    /// A weekly window with `left`% and half its week to go.
    fn halfway(left: f64, stale: bool) -> Row {
        Row::limit(Reading {
            plan: "pro".into(),
            window: "weekly".into(),
            used: Some(100.0 - left),
            resets_at: time::parse_iso("2027-01-02T09:30:00Z"),
            window_minutes: Some(10_080.0),
            per_token: "no (subscription)".into(),
            stale,
            ..Reading::default()
        })
    }

    fn one(row: Row) -> Report {
        build_report(&[(Tool::Claude, None, &[row])], ts("2026-12-29T21:30:00Z"))
    }

    #[test]
    fn resets_stay_in_hours_unless_asked() {
        let now = ts("2026-12-29T21:30:00Z");
        let rows = [
            limit("pro", "weekly", 1.0, "2027-01-05T18:30:00Z"),
            limit("pro", "5-hour", 1.0, "2026-12-29T21:42:00Z"),
        ];
        let mut report = build_report(&[(Tool::Claude, None, &rows)], now);
        let plain = render(&report, false, "h", now);
        assert!(plain.contains("165h") && plain.contains("0.2h"), "{plain}");
        report.style.human = true;
        let human = render(&report, false, "h", now);
        assert!(human.contains("6d 21h") && human.contains("12m"), "{human}");
        assert_eq!(span_text(270), "4h 30m");
    }

    #[test]
    fn pace_needs_a_used_fresh_window_of_known_length() {
        let now = ts("2026-12-29T21:30:00Z");
        for (left, want) in [(20.0, "30pp over"), (70.0, "20pp spare"), (50.0, "even")] {
            let report = one(halfway(left, false));
            assert_eq!(pace_text(&report.items[0], now).as_deref(), Some(want));
        }
        for row in [
            halfway(100.0, false),
            halfway(20.0, true),
            limit("pro", "weekly", 1.0, "2027-01-02T09:30:00Z"),
        ] {
            assert_eq!(pace_text(&one(row).items[0], now), None);
        }
        let mut report = one(halfway(20.0, false));
        assert!(!render(&report, false, "h", now).contains("Pace"));
        report.style.pace = true;
        let text = render(&report, false, "h", now);
        assert!(
            text.contains("30pp over") && text.ends_with(PACE_CAVEAT),
            "{text}"
        );
    }

    #[test]
    fn stale_readings_say_their_age_and_never_assume_a_reset() {
        let row = Row::limit(Reading {
            window: "weekly".into(),
            used: Some(90.0),
            resets_at: time::parse_iso("2026-12-29T20:00:00Z"),
            observed_at: time::parse_iso("2026-12-29T18:30:00Z"),
            stale: true,
            per_token: "no (subscription)".into(),
            ..Reading::default()
        });
        let report = one(row);
        assert_eq!(report.items[0].left_percent, Some(10.0));
        let text = &report.warnings[0].text;
        assert!(text.contains("read 3h 0m ago"), "{text}");
        assert!(
            text.contains("does not show that the limit has reset"),
            "{text}"
        );
    }

    #[test]
    fn a_stored_reading_keeps_that_it_may_be_cached() {
        let reading = || {
            Row::limit(Reading {
                window: "weekly".into(),
                ..Reading::default()
            })
        };
        let cached = Row {
            outcome: Outcome::Note(Warning::new(Code::PossiblyCached, "cached")),
        };
        let (flagged, live) = ([reading(), cached], [reading()]);
        let stored = raw_readings(&[(Tool::Claude, None, &flagged), (Tool::Codex, None, &live)]);
        assert_eq!(stored[0]["possiblyCached"], true);
        assert!(stored[1].get("possiblyCached").is_none());
    }

    #[test]
    fn low_allowance_and_strict() {
        let mut report = one(halfway(20.0, false));
        warn_below(&mut report, 19.0);
        assert!(report.warnings.is_empty());
        assert_eq!(strict_code(&report, false), 0);
        warn_below(&mut report, 20.0);
        assert_eq!(report.warnings[0].code, Code::LowAllowance);
        assert_eq!(strict_code(&report, false), STRICT_FAILURE);

        assert_eq!(strict_code(&one(halfway(20.0, true)), false), 3);
        let absent = [Row {
            outcome: Outcome::NotInstalled,
        }];
        let fresh = [halfway(50.0, false)];
        let both = build_report(
            &[(Tool::Claude, None, &fresh), (Tool::Grok, None, &absent)],
            ts("2026-12-29T21:30:00Z"),
        );
        assert_eq!(strict_code(&both, false), 0);
        assert_eq!(strict_code(&both, true), STRICT_FAILURE);
    }

    #[test]
    fn readings_that_cannot_be_right_are_dropped_and_flagged() {
        let now = ts("2026-12-29T21:30:00Z");
        let rows = [
            limit("pro", "5-hour", -3.0, "1970-01-01T00:00:00Z"),
            limit("pro", "weekly", 1.0, "2026-12-29T21:00:00Z"),
        ];
        let report = build_report(&[(Tool::Claude, None, &rows)], now);
        let codes: Vec<Code> = report.warnings.iter().map(|w| w.code).collect();
        assert_eq!(
            codes,
            [
                Code::InvalidReading,
                Code::InvalidReading,
                Code::ResetPassed,
                Code::UnknownUsage
            ]
        );
        assert_eq!(
            (report.items[0].left_percent, report.items[0].reset),
            (None, None)
        );
        assert_eq!(strict_code(&report, false), STRICT_FAILURE);
    }

    #[test]
    fn rows_are_sorted_by_the_exact_reset_time() {
        let now = ts("2026-12-29T21:30:00Z");
        // Both round to the same number of hours.
        let claude = [limit("pro", "weekly", 1.0, "2026-12-30T21:31:00Z")];
        let codex = [limit("plus", "weekly", 1.0, "2026-12-30T21:30:00Z")];
        let report = build_report(
            &[(Tool::Claude, None, &claude), (Tool::Codex, None, &codex)],
            now,
        );
        let text = render(&report, false, "h", now);
        assert!(text.find("Codex") < text.find("Claude"), "{text}");
    }

    #[test]
    fn details_and_banked_resets_show_in_verbose_only() {
        let now = ts("2026-12-29T21:30:00Z");
        let mut row = halfway(50.0, false);
        if let Outcome::Limit(r) = &mut row.outcome {
            r.banked_resets = Some(0);
        }
        let rows = [
            row,
            Row {
                outcome: Outcome::Detail("a quiet fact".into()),
            },
        ];
        let report = build_report(&[(Tool::Codex, None, &rows)], now);
        let verbose = render(&report, true, "h", now);
        assert!(verbose.contains("0 banked resets"), "{verbose}");
        assert!(verbose.contains("Codex: a quiet fact"), "{verbose}");
        let plain = render(&report, false, "h", now);
        assert!(!plain.contains("banked") && !plain.contains("quiet"));
        assert!(!output(&report, Mode::Agent, "h", now).0.contains("quiet"));
        assert_eq!(strict_code(&report, false), 0);
    }

    #[test]
    fn job_readings_are_raw_and_only_the_two_limits() {
        let rows = [
            limit("pro", "5-hour", 12.34, "2026-12-30T00:00:00Z"),
            limit("pro", "monthly", 1.0, ""),
            Row {
                outcome: Outcome::Problem(Code::QueryFailed, "private words".into()),
            },
        ];
        let got = raw_readings(&[(Tool::Claude, Some("work"), &rows)]);
        assert_eq!(
            got,
            [
                serde_json::json!({"window": "5-hour", "usedPercent": 12.34,
                    "resetsAt": "2026-12-30T00:00:00.000Z", "tool": "Claude", "account": "work"}),
                serde_json::json!({"unavailable": "query_failed", "tool": "Claude",
                    "account": "work"}),
            ]
        );
    }

    #[test]
    fn unspent_paid_use_is_a_plain_note_in_verbose_only() {
        let now = ts("2026-12-29T21:30:00Z");
        let rows = [
            halfway(50.0, false),
            Row {
                outcome: Outcome::Note(Warning::new(
                    Code::PaidFallback,
                    "credits are available; $0.00 spent",
                )),
            },
        ];
        let report = build_report(&[(Tool::Codex, None, &rows)], now);
        let text = "Codex: credits are available; $0.00 spent";
        assert_eq!(report.warnings[0].text, text);
        let plain = render(&report, false, "h", now);
        assert!(!plain.contains("!!") && !plain.contains(text), "{plain}");
        let verbose = render(&report, true, "h", now);
        assert!(
            !verbose.contains("!!") && verbose.contains(text),
            "{verbose}"
        );
        assert!(!oneline(&report).contains("paid_fallback"));
        let (agent, _) = output(&report, Mode::Agent, "h", now);
        let (json, _) = output(&report, Mode::Json, "h", now);
        assert!(agent.contains("paid_fallback") && json.contains("$0.00 spent"));
        assert_eq!(strict_code(&report, false), 0);
    }

    #[test]
    fn a_named_tool_that_is_missing_is_said_so() {
        let now = ts("2026-12-29T21:30:00Z");
        let absent = [Row {
            outcome: Outcome::NotInstalled,
        }];
        let mut report = build_report(&[(Tool::Grok, None, &absent)], now);
        report.named = true;
        let line = "Not in use here: Grok CLI (not installed)";
        assert!(render(&report, false, "h", now).ends_with(line));
        assert_eq!(
            oneline(&report),
            format!("Left: no limit readings | {line}")
        );
        // Without a name it is still said when there is nothing else.
        report.named = false;
        assert!(render(&report, false, "h", now).ends_with(line));
    }

    #[test]
    fn strict_fails_on_an_account_that_could_not_be_listed() {
        let mut report = one(halfway(50.0, false));
        // A settings typo only changes the display.
        report
            .warnings
            .push(Warning::new(Code::Config, "settings.conf line 1"));
        assert_eq!(strict_code(&report, false), 0);
        report.bad_accounts = true;
        assert_eq!(strict_code(&report, false), STRICT_FAILURE);
    }

    #[test]
    fn one_line_summary() {
        let mut report = one(halfway(20.0, false));
        assert_eq!(oneline(&report), "Left: Claude Pro wk 20%");
        warn_below(&mut report, 50.0);
        assert_eq!(
            oneline(&report),
            "Left: Claude Pro wk 20% | !! low_allowance"
        );
    }

    /// Claude weekly with a model limit, and Grok weekly.
    fn three_limits() -> Report {
        let now = ts("2026-12-29T21:30:00Z");
        let mut fable = limit("pro", "weekly", 90.0, "2027-01-03T00:30:00Z");
        if let Outcome::Limit(r) = &mut fable.outcome {
            r.scope = Some("Fable".into());
        }
        let claude = [limit("pro", "weekly", 45.5, "2027-01-03T00:30:00Z"), fable];
        let grok = [limit("Premium", "weekly", 46.0, "2026-12-30T18:30:00Z")];
        build_report(
            &[(Tool::Claude, None, &claude), (Tool::Grok, None, &grok)],
            now,
        )
    }

    fn outputs(report: &Report) -> Vec<String> {
        let now = ts("2026-12-29T21:30:00Z");
        [
            Mode::Table { verbose: false },
            Mode::Table { verbose: true },
            Mode::Json,
            Mode::Agent,
            Mode::Oneline,
        ]
        .into_iter()
        .map(|mode| output(report, mode, "h", now).0)
        .collect()
    }

    #[test]
    fn without_rules_nothing_changes() {
        let plain = outputs(&three_limits());
        for text in ["", "# only a comment\n[reserves.claude]\n"] {
            let mut report = three_limits();
            apply_reserves(&mut report, &reserves::parse(text), None);
            let got = outputs(&report);
            assert_eq!(got, plain);
        }
        assert!(plain[3].starts_with(r#"{"schemaVersion":1,"reserves":"none","accounts":["#));
        for text in &plain {
            let text = text.to_lowercase();
            assert!(!text.contains("usable") && !text.contains("reservep"));
        }
        assert!(!plain[2].contains("reserve"), "{}", plain[2]);
    }

    #[test]
    fn usable_is_what_is_left_above_the_reserve() {
        assert_eq!(usable(54.5, 30.0), 24.5);
        assert_eq!(usable(10.0, 30.0), 0.0);
        assert_eq!(usable(100.0, 0.0), 100.0);

        let mut report = three_limits();
        let rules = "[reserves.claude]\nweekly = 30\nfable = 50\n";
        apply_reserves(&mut report, &reserves::parse(rules), None);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let now = ts("2026-12-29T21:30:00Z");

        let table = render(&report, false, "h", now);
        let row = |start: &str| {
            let line = table.lines().find(|l| l.starts_with(start)).unwrap();
            line.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(row("WEEKLY"), "WEEKLY Left Usable Resets");
        assert_eq!(row("Claude Pro  "), "Claude Pro 55% 25% 99h");
        let verbose = render(&report, true, "h", now);
        assert!(
            verbose.contains("Usable") && verbose.contains("Reserve"),
            "{verbose}"
        );

        let agent: Value = serde_json::from_str(&output(&report, Mode::Agent, "h", now).0).unwrap();
        assert_eq!(agent["reserves"], "set");
        assert_eq!(agent["reservesFingerprint"].as_str().unwrap().len(), 16);
        let figures = |window: &Value| {
            ["leftPercent", "reservePercent", "usablePercent"].map(|k| window[k].as_f64().unwrap())
        };
        let claude = &agent["accounts"][0]["windows"];
        assert_eq!(figures(&claude[0]), [54.5, 30.0, 24.5]);
        assert_eq!(figures(&claude[1]), [10.0, 50.0, 0.0]);
        // A limit with no rule keeps nothing back.
        assert_eq!(
            figures(&agent["accounts"][1]["windows"][0]),
            [54.0, 0.0, 54.0]
        );

        let json: Value = serde_json::from_str(&output(&report, Mode::Json, "h", now).0).unwrap();
        assert_eq!(json["reserves"], "set");
        assert_eq!(json["limits"][0]["usablePercent"], 24.5);
        assert_eq!(json["limits"][0]["reservePercent"], 30);
    }

    #[test]
    fn a_stale_reading_has_no_usable_figure() {
        let now = ts("2026-12-29T21:30:00Z");
        // Before its reset, and after it.
        for resets in ["2027-01-03T00:30:00Z", "2026-12-29T00:30:00Z"] {
            let mut old = limit("pro", "weekly", 45.5, resets);
            if let Outcome::Limit(r) = &mut old.outcome {
                r.stale = true;
            }
            let mut report = build_report(&[(Tool::Claude, None, &[old])], now);
            let rules = "[reserves.claude]\nweekly = 30\n";
            apply_reserves(&mut report, &reserves::parse(rules), None);

            let json: Value =
                serde_json::from_str(&output(&report, Mode::Json, "h", now).0).unwrap();
            assert_eq!(json["limits"][0]["usablePercent"], Value::Null);
            assert_eq!(json["limits"][0]["reservePercent"], 30);
            let agent: Value =
                serde_json::from_str(&output(&report, Mode::Agent, "h", now).0).unwrap();
            let window = &agent["accounts"][0]["windows"][0];
            assert_eq!(window["stale"], true);
            assert_eq!(window["reservePercent"], 30);
            assert!(window.get("usablePercent").is_none(), "{window}");
            let table = render(&report, false, "h", now);
            let row = table.lines().find(|l| l.starts_with("Claude Pro")).unwrap();
            assert!(row.contains("n/a") && !row.contains("25%"), "{table}");
        }
    }

    #[test]
    fn a_rule_that_matches_no_limit_is_named() {
        let rules = "[reserves.claude]\n5-hour = 10\n[reserves.codex]\nweekly = 5\n\
                     [reserves.grok]\n5-hour = 1\n";
        let warned = |only| {
            let mut report = three_limits();
            apply_reserves(&mut report, &reserves::parse(rules), only);
            report
                .warnings
                .iter()
                .map(|w| {
                    assert_eq!(w.code, Code::ReserveUnmatched);
                    w.text.clone()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            warned(None),
            [
                "Reserve rule [reserves.claude] 5-hour = 10 matches no reported limit",
                "Reserve rule [reserves.codex] weekly = 5 matches no reported limit \
                 (Codex gave no readings)",
                // The table's Grok 5-hour placeholder is not a limit.
                "Reserve rule [reserves.grok] 5-hour = 1 matches no reported limit",
            ]
        );
        assert_eq!(warned(Some(Tool::Claude)).len(), 1);
    }

    #[test]
    fn one_line_names_the_rules_that_match_no_limit() {
        let mut report = three_limits();
        let plain = oneline(&report);
        let rules = "[reserves.claude]\nweekly = 30\n\"weekly Sonet\" = 5\n\
                     [reserves.grok]\n5-hour = 1\n";
        apply_reserves(&mut report, &reserves::parse(rules), None);
        assert_eq!(
            oneline(&report),
            format!("{plain} | !! reserve_unmatched (claude weekly Sonet, grok 5-hour)")
        );
    }

    #[test]
    fn a_bad_reserves_file_is_not_read_as_none() {
        let mut report = three_limits();
        let bad = reserves::parse("[reserves.claude]\nweekly = lots\n");
        apply_reserves(&mut report, &bad, None);
        let now = ts("2026-12-29T21:30:00Z");
        let agent = output(&report, Mode::Agent, "h", now).0;
        assert!(agent.contains(r#""reserves":"error""#), "{agent}");
        assert!(!agent.contains("usablePercent"), "{agent}");
        assert_eq!(strict_code(&report, false), STRICT_FAILURE);
    }

    #[test]
    fn a_missing_or_expired_login_names_the_vendors_command() {
        let now = ts("2026-12-29T21:30:00Z");
        let sign_in = |command: &str| Row {
            outcome: Outcome::SignIn(command.into()),
        };
        let claude = [
            Row {
                outcome: Outcome::NotSignedIn,
            },
            sign_in("claude auth login"),
        ];
        let codex = [
            Row {
                outcome: Outcome::Problem(Code::QueryFailed, "n/a (why)".into()),
            },
            sign_in("codex login"),
        ];
        let report = build_report(
            &[
                (Tool::Claude, None, &claude),
                (Tool::Codex, Some("work"), &codex),
            ],
            now,
        );
        let plain = render(&report, false, "h", now);
        assert!(
            plain.contains("To sign in again to Codex (work): codex login"),
            "{plain}"
        );
        // Nothing else to show, so the missing tool and how to sign in are said.
        assert!(
            plain.ends_with("To sign in to Claude: claude auth login"),
            "{plain}"
        );
        for mode in [Mode::Json, Mode::Agent] {
            let out: Value = serde_json::from_str(&output(&report, mode, "h", now).0).unwrap();
            assert_eq!(
                out["hints"],
                serde_json::json!([
                    {"tool": "Claude", "hint": "claude auth login"},
                    {"tool": "Codex", "account": "work", "hint": "codex login"},
                ])
            );
        }
        assert!(!oneline(&report).contains("login"));
    }

    #[test]
    fn hour_and_percent_text() {
        assert_eq!(hours_text(Some(2.0)), "2.0h");
        assert_eq!(hours_text(Some(21.4)), "21h");
        assert_eq!(hours_text(None), "n/a");
        assert_eq!(percent_text(Some(96.5)), "97%");
        assert_eq!(percent_text(None), "n/a");
    }
}
