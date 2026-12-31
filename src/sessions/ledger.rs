//! The job ledger: one saved report per line in `jobs.jsonl`. Prompts are never
//! stored. The format is the Node version's, so both can read it.

use super::cost::{self, Costs, Money, Row, Stamp};
use super::groups;
use super::model::Tokens;
use super::recount::{self, Older, COUNTING_RULES, STAMP};
use super::report::{self, Range, Report, Summary};
use super::tracked;
use crate::agent::{self, SCHEMA_VERSION};
use crate::cli::JobsArgs;
use crate::util::{self, human, printable, table};
use crate::{files, logs, paths, prices, time};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

/// Saved with each job. From 2 on, only usage inside the range is counted and
/// sessions with undated usage are marked. Jobs without it promise neither.
const ACCOUNTING: u64 = 2;

/// What a saved record says was counted. `jobs --recount` replaces these.
pub fn figures(report: &Report, range: &Range) -> Map<String, Value> {
    let full = report::to_json(report, range);
    let mut record = json!({
        "sessions": full.sessions,
        "mainSessions": full.main_sessions,
        "subagentSessions": full.subagent_sessions,
        "summary": full.summary,
        "total": full.total,
        "sessionIds": report
            .matched
            .iter()
            .map(|s| {
                let mut id = json!({"tool": s.tool.name(), "id": s.id, "kind": s.kind(),
                    "parent": s.parent});
                // Counted whole, whatever the range.
                if s.events.iter().any(|e| e.at.is_none()) {
                    id["undated"] = Value::Bool(true);
                }
                id
            })
            .collect::<Vec<_>>(),
        "accounting": ACCOUNTING,
        STAMP: COUNTING_RULES,
    });
    if report.from_summary.total > 0 {
        record["fromSessionSummary"] = json!(report.from_summary);
    }
    let costs = Costs::of(&report.matched);
    record["cost"] = json!({"asOf": costs.as_of, "source": costs.price_source,
        "rows": costs.rows});
    match record {
        Value::Object(record) => record,
        _ => Map::new(),
    }
}

/// A report as the ledger stores it.
pub fn record(name: &str, host: &str, report: &Report, range: &Range) -> Value {
    let mut record = json!({
        "name": name,
        "savedAt": time::iso(Timestamp::now()),
        "host": host,
        "folder": range.folder,
        "since": time::iso(range.since),
        "until": time::iso(range.until),
    });
    if let Some(record) = record.as_object_mut() {
        record.extend(figures(report, range));
    }
    record
}

/// Append `report` under `name`. `selection` says how its sessions were chosen,
/// if not by folder alone.
pub fn save(
    file: &Path,
    name: &str,
    report: &Report,
    range: &Range,
    selection: Option<Value>,
) -> io::Result<()> {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    let mut record = record(name, &host, report, range);
    if let Some(selection) = selection {
        record["selection"] = selection;
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut handle = files::open_to_write(file, OpenOptions::new().append(true).create(true))?;
    // `?` returns early with the error; one write keeps the line whole.
    handle.write_all(format!("{record}\n").as_bytes())
}

fn read(file: &Path) -> Vec<Value> {
    let mut records = Vec::new();
    if logs::for_each_object(file, |r| records.push(r)) {
        eprintln!("Warning: part of the saved jobs could not be read.");
    }
    records
}

fn stamp(v: &Value) -> Option<Timestamp> {
    v.as_str().and_then(time::parse_iso)
}

fn list_time(v: &Value) -> String {
    stamp(v).map_or("n/a".to_string(), time::list_local)
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn summary_of(record: &Value) -> Vec<Summary> {
    serde_json::from_value(record["summary"].clone()).unwrap_or_default()
}

/// A saved report's figures model by model.
fn models_of(record: &Value) -> Vec<Value> {
    groups::by_model(&summary_of(record), &costs_of(record))
}

/// What a saved job cost, at the prices of the day it was saved. A job saved
/// without costs is priced now, from its totals.
fn costs_of(record: &Value) -> Costs {
    let stored = &record["cost"];
    if let Ok(rows) = serde_json::from_value::<Vec<Row>>(stored["rows"].clone()) {
        return Costs::priced_from(rows, vec![Stamp::stored(stored)]);
    }
    let summary = summary_of(record);
    let table = prices::active();
    let rows = summary
        .iter()
        .map(|r| {
            let money = cost::of_totals(table, &r.model, r.tokens());
            let mut row = Row {
                tool: r.tool.clone(),
                model: r.model.clone(),
                ..Row::default()
            };
            // The summary says which sessions used a model, not how much each.
            match (r.main, r.subagents) {
                (_, 0) if r.main > 0 => row.main = money,
                (0, _) if r.subagents > 0 => row.helpers = money,
                _ => row.unsplit = money,
            }
            row
        })
        .collect();
    Costs::new(rows)
}

/// A saved record for `--json`, with its cost as the other outputs give it.
fn full_record(record: &Value) -> Value {
    let mut out = record.clone();
    out["cost"] = costs_of(record).to_json();
    out["byModel"] = json!(models_of(record));
    if let Some(older) = Older::record(record) {
        out["olderRules"] = json!(true);
        if older.possibly_too_high() {
            out["possiblyTooHigh"] = json!(true);
        }
    }
    out
}

/// A time in the list of saved jobs. A range with no start is "all time", not
/// the first instant there is, which west of Greenwich reads as December 31.
fn since_time(v: &Value) -> String {
    if stamp(v) == Some(Timestamp::UNIX_EPOCH) {
        "all time".to_string()
    } else {
        list_time(v)
    }
}

fn list(records: &[Value]) -> String {
    let costs: Vec<Costs> = records.iter().map(costs_of).collect();
    let billed = costs.iter().any(|c| c.total().billed.is_some());
    let any = records.iter().any(|r| total_of(r).estimated);
    let cells: Vec<Vec<String>> = records
        .iter()
        .zip(&costs)
        .map(|(r, c)| {
            let mut row = vec![
                list_time(&r["savedAt"]),
                printable(str_of(&r["name"])),
                printable(&paths::tilde(str_of(&r["folder"]))),
                format!("{} → {}", since_time(&r["since"]), list_time(&r["until"])),
                crate::json::count(&r["sessions"]).to_string(),
                report::count_cell(total_of(r), any),
                c.amount(),
                c.as_of.clone(),
            ];
            if billed {
                row.push(c.total().billed.map_or("-".to_string(), cost::usd));
            }
            row
        })
        .collect();
    let mut header = vec![
        "Saved (local)",
        "Job",
        "Folder",
        "Range (local)",
        "Sessions",
        "Total tokens",
        "Valued at (API prices)",
        "Prices as of",
    ];
    if billed {
        header.push("Cost");
    }
    let right: Vec<usize> = [4, 5, 6].into_iter().chain((billed).then_some(8)).collect();
    let mut out = table(&header, &cells, &right);
    if any {
        out.push('\n');
        out.push_str(report::UNFINISHED_NOTE);
    }
    out
}

/// One saved job, reprinted from the stored numbers.
fn show(record: &Value, verbose: bool) -> String {
    let range = Range {
        folder: str_of(&record["folder"]).to_string(),
        since: stamp(&record["since"]).unwrap_or(Timestamp::UNIX_EPOCH),
        until: stamp(&record["until"]).unwrap_or(Timestamp::UNIX_EPOCH),
    };
    let count = |k: &str| crate::json::count(&record[k]);
    let (main, subagents) = (count("mainSessions"), count("subagentSessions"));
    let summary: Vec<Summary> =
        serde_json::from_value(record["summary"].clone()).unwrap_or_default();
    let total: Tokens = serde_json::from_value(record["total"].clone()).unwrap_or_default();

    let host = str_of(&record["host"]);
    let mut out = vec![
        format!(
            "Job: {} · saved {}{}",
            printable(str_of(&record["name"])),
            stamp(&record["savedAt"]).map_or("n/a".to_string(), time::short_with_zone),
            if host.is_empty() {
                String::new()
            } else {
                format!(" on {}", printable(host))
            }
        ),
        report::header(&range, count("sessions"), main, subagents),
        String::new(),
    ];
    if summary.is_empty() {
        out.push("(no sessions)".to_string());
    } else {
        out.push(report::summary_table(&summary, main, subagents, total));
        let added = serde_json::from_value(record["fromSessionSummary"].clone());
        out.extend(report::summary_note(added.unwrap_or_default()));
        if total.estimated {
            out.push(report::UNFINISHED_NOTE.to_string());
        }
        out.push(String::new());
        out.push(costs_of(record).render(verbose));
    }
    let ids: Vec<String> = record["sessionIds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|x| {
            let sub = if x["kind"] == "subagent" { "sub " } else { "" };
            printable(&format!("{} {sub}{}", str_of(&x["tool"]), str_of(&x["id"])))
        })
        .collect();
    if !ids.is_empty() {
        out.push(String::new());
        out.push(format!("Sessions: {}", ids.join(", ")));
    }
    out.join("\n")
}

/// Jobs with exactly this name, else ignoring case.
fn find<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    let exact: Vec<&Value> = records.iter().filter(|r| r["name"] == name).collect();
    if !exact.is_empty() {
        return exact;
    }
    let lower = name.to_lowercase();
    records
        .iter()
        .filter(|r| str_of(&r["name"]).to_lowercase() == lower)
        .collect()
}

/// A saved job as an agent needs it: no computer name, folders or session ids.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentJob {
    name: String,
    saved_at: String,
    since: String,
    until: String,
    sessions: u64,
    #[serde(flatten)]
    total: Tokens,
    /// The part of `total` from Claude's session summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    from_session_summary: Option<u64>,
    /// By tool and model, for jobs asked for by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    totals: Vec<Value>,
    /// What the usage is valued at (API prices).
    cost: Value,
    /// Counted under older rules than this version's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    older_rules: bool,
    /// Kept by a recount for want of logs.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    possibly_too_high: bool,
}

fn agent_job(record: &Value, detail: bool) -> AgentJob {
    let text = |k: &str| str_of(&record[k]).to_string();
    let summary: Vec<Summary> =
        serde_json::from_value(record["summary"].clone()).unwrap_or_default();
    let totals = summary
        .iter()
        .filter(|_| detail)
        .map(|r| {
            let mut row = json!({"tool": r.tool, "model": r.model, "sessions": r.sessions});
            if let (Value::Object(row), Ok(Value::Object(tokens))) =
                (&mut row, serde_json::to_value(r.tokens()))
            {
                row.extend(tokens);
            }
            row
        })
        .collect();
    AgentJob {
        name: text("name"),
        saved_at: text("savedAt"),
        since: text("since"),
        until: text("until"),
        sessions: crate::json::count(&record["sessions"]),
        total: total_of(record),
        from_session_summary: Some(crate::json::count(&record["fromSessionSummary"]["total"]))
            .filter(|&n| n > 0),
        totals,
        cost: costs_of(record).to_json(),
        older_rules: Older::record(record).is_some(),
        possibly_too_high: Older::record(record).is_some_and(|o| o.possibly_too_high()),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentJobs {
    schema_version: u32,
    jobs: Vec<Value>,
    /// The same jobs by tool, billing and model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<Value>,
}

/// A started job's description and its figures model by model.
fn started_entry(job: &tracked::Job, counted: &tracked::Counted) -> (Value, Vec<Value>) {
    let mut about = tracked::to_agent(job, None);
    about["kind"] = json!("started");
    if !job.running() {
        if let Some(about) = about.as_object_mut() {
            about.shift_remove("running");
        }
    }
    let models = groups::by_model(&counted.report.summary, &counted.costs());
    (about, models)
}

/// A saved job's description and its figures model by model.
fn saved_entry(record: &Value) -> (Value, Vec<Value>) {
    let mut about = json!(agent_job(record, false));
    about["kind"] = json!("saved");
    (about, models_of(record))
}

/// `jobs --json --grouped`: the grouping on its own, so that what `--json`
/// prints without it keeps its shape.
fn grouped_json(mut started: Vec<(Value, Vec<Value>)>, records: &[&Value]) -> String {
    started.extend(records.iter().map(|r| saved_entry(r)));
    util::json_pretty(
        &json!({"schemaVersion": SCHEMA_VERSION, "groups": groups::grouped(&started)}),
    )
}

/// Started jobs first, then saved reports. `started` pairs each of `jobs` with
/// what it used.
fn agent_jobs(
    records: &[&Value],
    mut jobs: Vec<Value>,
    mut started: Vec<(Value, Vec<Value>)>,
    detail: bool,
) -> String {
    jobs.extend(records.iter().map(|r| json!(agent_job(r, detail))));
    started.extend(records.iter().map(|r| saved_entry(r)));
    agent::line(&AgentJobs {
        schema_version: SCHEMA_VERSION,
        jobs,
        groups: groups::grouped(&started),
    })
}

fn total_of(record: &Value) -> Tokens {
    serde_json::from_value(record["total"].clone()).unwrap_or_default()
}

/// `tool` and id of every session in a saved job.
fn session_keys(record: &Value) -> HashSet<(String, String)> {
    record["sessionIds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|x| (str_of(&x["tool"]).to_string(), str_of(&x["id"]).to_string()))
        .collect()
}

/// "-24%", "+5%", or "n/a" when there is nothing to compare with.
fn change(a: u64, b: u64) -> String {
    if a == 0 {
        return if b == 0 { "0%" } else { "n/a" }.to_string();
    }
    let percent = util::js_round((b as f64 - a as f64) / a as f64 * 100.0);
    format!("{}{percent}%", if percent > 0.0 { "+" } else { "" })
}

/// Whether the two jobs counted some of the same usage.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Sharing {
    /// No session is in both.
    None,
    /// Shared sessions, and the time ranges intersect.
    Overlap,
    /// Shared sessions whose usage cannot be placed in time.
    MayOverlap,
    /// Shared sessions, counted over separate times.
    DifferentRanges,
}

fn overlap(a: &Value, b: &Value) -> Sharing {
    let (in_a, in_b) = (session_keys(a), session_keys(b));
    let shared: HashSet<_> = in_a.intersection(&in_b).collect();
    if shared.is_empty() {
        return Sharing::None;
    }
    let undated = |record: &Value| {
        record["accounting"].as_u64() < Some(ACCOUNTING)
            || record["sessionIds"].as_array().is_some_and(|ids| {
                ids.iter().any(|x| {
                    let key = (str_of(&x["tool"]).to_string(), str_of(&x["id"]).to_string());
                    crate::json::truthy(&x["undated"]) && shared.contains(&key)
                })
            })
    };
    let range = |r: &Value| Some((stamp(&r["since"])?, stamp(&r["until"])?));
    match (range(a), range(b)) {
        _ if undated(a) || undated(b) => Sharing::MayOverlap,
        (Some(a), Some(b)) if a.0 <= b.1 && b.0 <= a.1 => Sharing::Overlap,
        (Some(_), Some(_)) => Sharing::DifferentRanges,
        _ => Sharing::MayOverlap,
    }
}

/// The dollar lines of `--compare`: by model, main sessions and helpers apart,
/// then what it is all valued at and, where a vendor reported it, the cost.
fn cost_rows(a: &Costs, b: &Costs) -> Vec<Vec<String>> {
    fn part<'a>(costs: &'a Costs, tool: &str, model: &str) -> Option<&'a Row> {
        costs
            .rows
            .iter()
            .find(|r| r.tool == tool && r.model == model)
    }
    let line = |label: String, x: Money, y: Money| {
        // A change between amounts with usage missing says nothing.
        let moved = match x.unpriced > 0 || y.unpriced > 0 {
            true => "n/a".to_string(),
            false => change(x.total(), y.total()),
        };
        vec![label, Costs::cell(x), Costs::cell(y), moved]
    };
    let mut models: Vec<(&str, &str)> = Vec::new();
    for r in a.rows.iter().chain(&b.rows) {
        let key = (r.tool.as_str(), r.model.as_str());
        if !models.contains(&key) {
            models.push(key);
        }
    }
    let mut out = Vec::new();
    for (tool, model) in models {
        let (x, y) = (part(a, tool, model), part(b, tool, model));
        let of = |row: Option<&Row>| {
            row.map_or([Money::default(); 3], |r| [r.main, r.helpers, r.unsplit])
        };
        let parts = ["main", "helpers", "unsplit"].into_iter();
        for ((name, x), y) in parts.zip(of(x)).zip(of(y)) {
            if x != Money::default() || y != Money::default() {
                let label = printable(&format!("$ {tool} {model}, {name}"));
                out.push(line(label, x, y));
            }
        }
    }
    let (x, y) = (a.total(), b.total());
    out.push(line("Valued at (API prices)".to_string(), x, y));
    if x.billed.is_some() || y.billed.is_some() {
        let billed = |m: Money| m.billed.map_or("-".to_string(), cost::usd);
        let moved = match (x.billed, y.billed) {
            (Some(x), Some(y)) => change(x, y),
            _ => "n/a".to_string(),
        };
        out.push(vec!["Cost".to_string(), billed(x), billed(y), moved]);
    }
    out
}

/// Where one side of `--compare` got its figures, and what is wrong with them.
fn cost_notes(name: &str, costs: &Costs) -> Vec<String> {
    let mut out = Vec::new();
    let sources: Vec<String> = costs
        .rows
        .iter()
        .map(|r| {
            let source = r.all().source(&r.tool.to_ascii_lowercase());
            printable(&format!("{} {}: {source}", r.tool, r.model))
        })
        .collect();
    if !sources.is_empty() {
        out.push(format!(
            "\"{name}\" valued at (API prices), sources: {}",
            sources.join(", ")
        ));
    }
    let warnings = costs.warnings().into_iter();
    out.extend(warnings.map(|w| format!("\"{name}\": {w}")));
    out
}

/// The latest job saved under each of two names, side by side.
fn compare(a: &Value, b: &Value, json: bool, agent: bool) -> String {
    let shared = session_keys(a).intersection(&session_keys(b)).count();
    let overlap = overlap(a, b);
    let in_both = format!(
        "{shared} session{} in both jobs",
        if shared == 1 { " is" } else { "s are" }
    );
    let warning = match overlap {
        Sharing::None => None,
        Sharing::Overlap => Some(format!("!! {in_both}; their totals overlap")),
        Sharing::MayOverlap => Some(format!("!! {in_both}; their totals may overlap")),
        Sharing::DifferentRanges => Some(format!(
            "{in_both}: same session{}, different time ranges",
            if shared == 1 { "" } else { "s" }
        )),
    };
    if json || agent {
        let value = json!({
            "schemaVersion": SCHEMA_VERSION,
            "jobs": [agent_job(a, true), agent_job(b, true)],
            "sharedSessions": shared,
            "overlap": overlap,
        });
        return if agent {
            value.to_string()
        } else {
            util::json_pretty(&value)
        };
    }
    let (ta, tb) = (total_of(a), total_of(b));
    let count = |r: &Value| crate::json::count(&r["sessions"]);
    let row = |label: &str, x: u64, y: u64, shown: fn(u64) -> String| {
        vec![label.to_string(), shown(x), shown(y), change(x, y)]
    };
    let mut cells = vec![
        row("Input", ta.input, tb.input, human),
        row("Output", ta.output, tb.output, human),
        row("Cached", ta.cached, tb.cached, human),
        row("Total", ta.total, tb.total, human),
        row("Sessions", count(a), count(b), |n| n.to_string()),
    ];
    let marked = ta.estimated || tb.estimated;
    if marked {
        cells[3][1] = report::count_cell(ta, marked);
        cells[3][2] = report::count_cell(tb, marked);
    }
    let (ca, cb) = (costs_of(a), costs_of(b));
    cells.extend(cost_rows(&ca, &cb));
    let names = [a, b].map(|r| printable(str_of(&r["name"])));
    let mut out = Vec::new();
    out.extend(warning);
    out.push(ca.title());
    if (&ca.dates, &ca.price_source) != (&cb.dates, &cb.price_source) {
        out.push(format!(
            "!! \"{}\" is priced as of {} ({}), so part of a change in what it is valued at \
             (API prices) may come from the prices",
            names[1],
            cb.dates.join(", "),
            cb.price_source
        ));
    }
    out.push(table(
        &["", &names[0], &names[1], "Change"],
        &cells,
        &[1, 2, 3],
    ));
    let unfinished = |c: &Costs| c.total().minimum && !c.total().uncovered;
    if marked || unfinished(&ca) || unfinished(&cb) {
        out.push(report::UNFINISHED_NOTE.to_string());
    }
    out.extend(cost_notes(&names[0], &ca));
    out.extend(cost_notes(&names[1], &cb));
    out.join("\n")
}

/// Run `ai-stat jobs`. Returns the exit code. Only `--recount` writes.
pub fn jobs(args: &JobsArgs) -> u8 {
    if args.recount {
        return recount::run(args.dry_run);
    }
    let records = read(&paths::ledger_file());
    let started = tracked::load(&paths::job_log_file());
    present(args, &records, &started, tracked::sessions_now)
}

/// Print what `args` asks about these jobs. `sessions` is called once at most,
/// and only if a started job has to be counted.
pub fn present(
    args: &JobsArgs,
    records: &[Value],
    started: &[tracked::Job],
    sessions: impl Fn() -> tracked::Found,
) -> u8 {
    let (json, agent) = (args.json, args.agent);
    if let Some((a, b)) = &args.compare {
        let latest = |name: &str| {
            let found = find(records, name).pop();
            if found.is_none() {
                if tracked::find(started, name).is_some() {
                    eprintln!("\"{name}\" is a started job; --compare takes saved reports.");
                } else {
                    eprintln!("No saved job named \"{name}\".");
                }
            }
            found
        };
        let (Some(a), Some(b)) = (latest(a), latest(b)) else {
            return 1;
        };
        util::say(&compare(a, b, json, agent));
        return 0;
    }
    let Some(name) = args.name.as_deref().filter(|n| !n.is_empty()) else {
        // Session logs are read once, and only if a job was started.
        let counted: Vec<tracked::Counted> = if started.is_empty() {
            Vec::new()
        } else {
            let found = sessions();
            let now = Timestamp::now();
            started
                .iter()
                .map(|j| tracked::count(j, &found, now))
                .collect()
        };
        let costs: Vec<Costs> = counted.iter().map(tracked::Counted::costs).collect();
        let with_cost = |mut job: Value, costs: &Costs| {
            job["cost"] = costs.to_json();
            job
        };
        if agent {
            let all: Vec<&Value> = records.iter().collect();
            let brief = started
                .iter()
                .zip(&costs)
                .map(|(j, c)| with_cost(tracked::to_agent(j, None), c));
            let entries = started.iter().zip(&counted);
            let entries = entries.map(|(j, c)| started_entry(j, c)).collect();
            util::say(&agent_jobs(&all, brief.collect(), entries, false));
        } else if args.grouped {
            let entries = started.iter().zip(&counted);
            let entries = entries.map(|(j, c)| started_entry(j, c)).collect();
            let all: Vec<&Value> = records.iter().collect();
            util::say(&grouped_json(entries, &all));
        } else if json {
            let mut all: Vec<Value> = records.iter().map(full_record).collect();
            all.extend(started.iter().zip(&counted).map(|(j, c)| {
                let mut out = with_cost(tracked::to_json(j, None), &c.costs());
                out["byModel"] = json!(started_entry(j, c).1);
                out
            }));
            util::say(&util::json_pretty(&all));
        } else if records.is_empty() && started.is_empty() {
            util::say(
                "No jobs yet. Start one with: ai-stat job start \"job name\"\n\
                 Or save a report with: ai-stat sessions FOLDER --since ... --save \"job name\"",
            );
        } else {
            let now = Costs::new(Vec::new());
            let mut tables = vec![now.title()];
            if !started.is_empty() {
                tables.push(tracked::list(started, &costs));
            }
            if !records.is_empty() {
                tables.push(list(records));
            }
            let stale: Vec<Older> = records
                .iter()
                .filter_map(Older::record)
                .chain(started.iter().filter_map(Older::job))
                .collect();
            tables.extend(recount::notice(&stale));
            util::say(&tables.join("\n\n"));
        }
        return 0;
    };
    let mut found = find(records, name);
    let mut running: Vec<&tracked::Job> = tracked::find(started, name).into_iter().collect();
    if found.is_empty() && running.is_empty() && agent {
        // An agent may only remember part of a name.
        let part = name.to_lowercase();
        let holds = |other: &str| other.to_lowercase().contains(&part);
        found = records
            .iter()
            .filter(|r| holds(str_of(&r["name"])))
            .collect();
        running = started.iter().filter(|j| holds(&j.name)).collect();
    }
    if found.is_empty() && running.is_empty() {
        eprintln!("No job named \"{name}\".");
        return 1;
    }
    // Session logs are read only for a started job.
    let counted: Vec<(&tracked::Job, tracked::Counted)> = if running.is_empty() {
        Vec::new()
    } else {
        let found = sessions();
        let now = Timestamp::now();
        running
            .into_iter()
            .map(|j| (j, tracked::count(j, &found, now)))
            .collect()
    };
    if agent {
        let brief = counted.iter().map(|(j, c)| tracked::to_agent(j, Some(c)));
        let entries = counted.iter().map(|(j, c)| started_entry(j, c)).collect();
        util::say(&agent_jobs(&found, brief.collect(), entries, true));
    } else if args.grouped {
        let entries = counted.iter().map(|(j, c)| started_entry(j, c)).collect();
        util::say(&grouped_json(entries, &found));
    } else if json {
        // A single hit prints as an object, several as an array.
        let mut all: Vec<Value> = counted
            .iter()
            .map(|(j, c)| {
                let mut out = tracked::to_json(j, Some(c));
                out["byModel"] = json!(started_entry(j, c).1);
                out
            })
            .collect();
        all.extend(found.into_iter().map(full_record));
        util::say(&match all.as_slice() {
            [only] => util::json_pretty(only),
            several => util::json_pretty(&several),
        });
    } else {
        let mut shown: Vec<String> = counted
            .iter()
            .map(|(j, c)| tracked::show(j, c, args.verbose))
            .collect();
        shown.extend(found.iter().map(|r| show(r, args.verbose)));
        let stale: Vec<Older> = counted
            .iter()
            .filter_map(|(j, _)| Older::job(j))
            .chain(found.iter().filter_map(|r| Older::record(r)))
            .collect();
        shown.extend(recount::notice(&stale));
        util::say(&shown.join("\n\n"));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::Tool;
    use crate::sessions::testing::TempDir;

    #[test]
    fn save_find_and_show() {
        let dir = TempDir::new("ledger");
        let file = dir.path().join("sub").join("jobs.jsonl");
        let range = Range {
            folder: "/nowhere".to_string(),
            since: Timestamp::UNIX_EPOCH,
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let mut session = report::tests::session(Tool::Claude, "abc", "/nowhere", 12, "opus", 500);
        session.prompt = "secret words".to_string();
        let built = report::build(vec![session], &range, Vec::new());
        save(&file, "Big Job", &built, &range, None).unwrap();
        save(&file, "Big Job", &built, &range, None).unwrap();

        let records = read(&file);
        assert_eq!(records.len(), 2);
        assert!(!std::fs::read_to_string(&file).unwrap().contains("secret"));
        assert_eq!(find(&records, "big job").len(), 2);
        assert!(find(&records, "nope").is_empty());

        let text = show(&records[0], false);
        assert!(
            text.contains("Valued at API prices, not a charge"),
            "{text}"
        );
        assert!(text.starts_with("Job: Big Job · saved "));
        assert!(
            text.contains("all time → Tue Dec 29, 8:00 AM EST · 1 session (1 main + 0 subagent)")
        );
        assert!(text.ends_with("Sessions: Claude abc"), "{text}");
        assert!(list(&records).contains("1.5k"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_ledger_is_not_appended_to_and_a_new_one_is_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new("ledger-link");
        dir.raw("target", "mine\n");
        let link = dir.path().join("jobs.jsonl");
        symlink(dir.path().join("target"), &link).unwrap();
        let range = Range {
            folder: "/nowhere".to_string(),
            since: Timestamp::UNIX_EPOCH,
            until: Timestamp::UNIX_EPOCH,
        };
        let built = report::build(Vec::new(), &range, Vec::new());
        assert!(save(&link, "j", &built, &range, None).is_err());
        let target = dir.path().join("target");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "mine\n");

        let new = dir.path().join("new.jsonl");
        save(&new, "j", &built, &range, None).unwrap();
        let mode = std::fs::metadata(new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    fn record(name: &str, total: u64, ids: &[&str]) -> Value {
        json!({"name": name, "host": "my-pc", "folder": "/secret/folder", "sessions": ids.len(),
            "total": {"input": total, "output": 0, "cached": 0, "total": total},
            "summary": [{"tool": "Claude", "model": "m", "sessions": ids.len(),
                "input": total, "total": total}],
            "sessionIds": ids.iter().map(|id| json!({"tool": "Claude", "id": id}))
                .collect::<Vec<_>>()})
    }

    #[test]
    fn agent_output_leaves_out_host_folder_and_session_ids() {
        let a = record("a", 100, &["secret-id"]);
        for (detail, has_rows) in [(false, false), (true, true)] {
            let text = agent_jobs(&[&a], Vec::new(), Vec::new(), detail);
            for hidden in ["my-pc", "secret", "sessionIds"] {
                assert!(!text.contains(hidden), "{text}");
            }
            assert_eq!(text.contains("\"totals\""), has_rows);
        }
    }

    #[test]
    fn agent_output_says_what_came_from_the_session_summary() {
        let old = record("old", 100, &["x"]);
        let mut new = record("new", 100, &["x"]);
        new["fromSessionSummary"] = json!({"input": 40, "output": 0, "cached": 0, "total": 40});
        let brief: Value =
            serde_json::from_str(&agent_jobs(&[&old, &new], Vec::new(), Vec::new(), true)).unwrap();
        assert!(brief["jobs"][0].get("fromSessionSummary").is_none());
        assert_eq!(brief["jobs"][1]["fromSessionSummary"], 40);
    }

    #[test]
    fn compares_two_jobs_and_notices_shared_sessions() {
        let a = record("a", 1000, &["x", "y"]);
        let b = record("b", 760, &["y"]);
        let text = compare(&a, &b, false, false);
        // Saved by 0.1.4: no promise about what was counted.
        assert!(text.starts_with("!! 1 session is in both jobs; their totals may overlap"));
        assert!(text.contains("-24%") && text.contains("-50%"), "{text}");
        let brief: Value = serde_json::from_str(&compare(&a, &b, false, true)).unwrap();
        assert_eq!(brief["sharedSessions"], 1);
        assert_eq!(brief["jobs"][1]["total"], 760);
        assert_eq!(change(0, 5), "n/a");
        assert_eq!(change(100, 105), "+5%");
    }

    #[test]
    fn compare_shows_missing_prices_minimums_sources_and_the_price_date() {
        let priced = |name: &str, rows: Value| {
            let mut r = record(name, 100, &["x"]);
            r["cost"] = json!({"asOf": "2026-01-02", "source": "built-in", "rows": rows});
            r
        };
        let money = json!({"table": 20_000_000_000u64, "fromTable": true, "minimum": true,
            "longPrompt": true});
        let a = priced(
            "a",
            json!([{"tool": "Claude", "model": "m", "main": money}]),
        );
        let b = priced(
            "b",
            json!([{"tool": "Claude", "model": "m", "main": money},
                {"tool": "Claude", "model": "new", "main": {"unpriced": 5}}]),
        );
        let text = compare(&a, &b, false, false);
        // Nothing reported: no cost row at all.
        assert!(!text.lines().any(|l| l.starts_with("Cost ")), "{text}");
        let total = text
            .lines()
            .find(|l| l.starts_with("Valued at (API prices) "))
            .unwrap();
        assert!(
            total.contains("$2.00* + n/a") && total.ends_with("n/a"),
            "{total}"
        );
        for part in [
            "\"a\" valued at (API prices), sources: Claude m: table",
            "Claude new: pricing not available",
            "\"a\": long-prompt rate may apply",
            "\"b\": pricing not available for Claude new",
            report::UNFINISHED_NOTE,
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        for agent in [false, true] {
            let out: Value = serde_json::from_str(&compare(&a, &b, !agent, agent)).unwrap();
            for job in [0, 1] {
                let cost = &out["jobs"][job]["cost"];
                assert_eq!(cost["pricesAsOf"], "2026-01-02");
                assert_eq!(cost["source"], "table");
                assert_eq!(cost["models"][0]["main"]["source"], "table");
            }
        }
    }

    #[test]
    fn a_reported_cost_is_shown_in_the_list_and_compare_even_when_zero() {
        let mut a = record("a", 100, &["x"]);
        a["cost"] = json!({"asOf": "2026-01-02", "source": "built-in", "rows": [
            {"tool": "Grok", "model": "m",
             "main": {"table": 20_000_000_000u64, "fromTable": true, "billed": 0}}]});
        let b = record("b", 100, &["y"]);
        let text = list(&[a.clone(), b.clone()]);
        let header = text.lines().next().unwrap();
        assert!(
            header.contains("Valued at (API prices)") && header.ends_with("Cost"),
            "{header}"
        );
        let text = compare(&a, &b, false, false);
        let cost = text.lines().find(|l| l.starts_with("Cost ")).unwrap();
        assert!(cost.contains("$0.00"), "{cost}");
        assert!(!list(&[b]).contains("Cost"));
    }

    #[test]
    fn an_all_time_range_is_not_listed_as_ending_before_it_starts() {
        let mut r = record("a", 100, &["x"]);
        // As `--save` stores a range with no start.
        r["since"] = json!("1970-01-01T00:00:00.000Z");
        r["until"] = json!("2026-12-29T13:00:00.000Z");
        let text = list(&[r.clone()]);
        assert!(text.contains("all time → Dec 29 08:00"), "{text}");
        assert!(!text.contains("Dec 31"), "{text}");
        assert!(show(&r, false).contains("all time →"));
    }

    #[test]
    fn a_record_without_the_stamp_is_marked_as_older() {
        let old = record("a", 100, &["x"]);
        let mut new = old.clone();
        new[STAMP] = json!(COUNTING_RULES);
        assert_eq!(Older::record(&old).map(|o| o.kept), Some(None));
        assert!(Older::record(&new).is_none());
        let brief: Value =
            serde_json::from_str(&agent_jobs(&[&old, &new], Vec::new(), Vec::new(), false))
                .unwrap();
        assert_eq!(brief["jobs"][0]["olderRules"], true);
        assert!(brief["jobs"][1].get("olderRules").is_none());
        assert_eq!(full_record(&old)["olderRules"], true);
    }

    #[test]
    fn claims_an_overlap_only_when_the_ranges_meet() {
        let job = |day: u8, ids: &[&str]| {
            let mut r = record("j", 1, ids);
            r["accounting"] = json!(ACCOUNTING);
            r["since"] = json!(format!("2026-12-{day:02}T00:00:00Z"));
            r["until"] = json!(format!("2026-12-{day:02}T23:00:00Z"));
            r
        };
        let monday = job(28, &["x"]);
        assert_eq!(overlap(&monday, &job(28, &["x"])), Sharing::Overlap);
        assert_eq!(overlap(&monday, &job(29, &["x"])), Sharing::DifferentRanges);
        assert_eq!(overlap(&monday, &job(28, &["y"])), Sharing::None);
        let text = compare(&monday, &job(29, &["x"]), false, false);
        assert!(text.contains("same session, different time ranges") && !text.contains("!!"));
        let brief = compare(&monday, &job(29, &["x"]), false, true);
        assert!(
            brief.contains("\"overlap\":\"different_ranges\""),
            "{brief}"
        );

        // Undated usage is counted whole in any range.
        let mut undated = job(29, &["x"]);
        undated["sessionIds"][0]["undated"] = json!(true);
        assert_eq!(overlap(&monday, &undated), Sharing::MayOverlap);
    }
}
