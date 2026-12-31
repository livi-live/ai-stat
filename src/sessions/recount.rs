//! The version of the counting rules, and `ai-stat jobs --recount`, which the
//! user runs to count records made under older rules again from the session
//! logs. Nothing else rewrites `jobs.jsonl` or `job-log.jsonl`.
//! `docs/DESIGN.md` has the rules.

use super::cost::Stamp;
use super::model::Session;
use super::report::{self, Folders, Range};
use super::tracked::{self, Found, Job};
use super::{ledger, paths};
use crate::accounts::Tool;
use crate::util::{self, human, printable, table};
use crate::{json, time};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Bump this whenever a change can give the same logs other figures. It is not
/// the JSON `schemaVersion`. Records without it were counted under version 1.
pub const COUNTING_RULES: u64 = 2;
/// The stamp on a saved report and on a job's stop record.
pub const STAMP: &str = "countingRules";
/// Why a recount left a record's figures as they were.
pub const KEPT: &str = "notRecounted";
/// On a job's stop record that a recount counted again.
pub const RECOUNTED: &str = "recounted";

const LOGS_GONE: &str = "logs_gone";
const SELECTION: &str = "selection_unknown";
const ID_OR_FOLDER: &str = "id_or_folder";
const UNREADABLE: &str = "record_unreadable";

pub fn rules_of(record: &Value) -> u64 {
    record[STAMP].as_u64().unwrap_or(1)
}

fn explain(reason: &str) -> &'static str {
    match reason {
        LOGS_GONE => "its logs are gone, in part or in full",
        SELECTION => "it does not say how its sessions were chosen",
        ID_OR_FOLDER => {
            "it could have been saved with --id alone or limited to its folder, and the two \
             give different figures"
        }
        _ => "the record could not be read in full",
    }
}

/// Whether older rules may have counted too much in a saved record. They took
/// whole sessions for a folder; a report known to be of `--id` without FOLDER
/// is meant to hold the whole session.
fn could_be_high(record: &Value) -> bool {
    let selection = &record["selection"];
    selection["id"] != true || selection["folder"] == true
}

/// A record counted under older rules.
pub struct Older<'a> {
    /// Why a recount has already had to keep its figures, if one did.
    pub kept: Option<&'a str>,
    /// Whether the older rules could have counted too much.
    high: bool,
}

impl<'a> Older<'a> {
    pub fn record(record: &'a Value) -> Option<Older<'a>> {
        (rules_of(record) < COUNTING_RULES).then(|| Older {
            kept: record[KEPT].as_str(),
            high: could_be_high(record),
        })
    }

    pub fn job(job: &'a Job) -> Option<Older<'a>> {
        job.older().map(|kept| Older { kept, high: true })
    }

    /// Kept for want of logs, and maybe too high.
    pub fn possibly_too_high(&self) -> bool {
        self.high && self.kept == Some(LOGS_GONE)
    }
}

/// How a figure kept for want of logs is labelled.
fn label(high: bool) -> &'static str {
    match high {
        true => "counted with older rules and possibly too high",
        false => "counted with older rules",
    }
}

/// What is said of a job of which only some stretches could be counted again.
pub fn partly(stretches: usize) -> String {
    let (kept, their) = match stretches {
        1 => ("1 stretch kept an older figure".to_string(), "its"),
        n => (format!("{n} stretches kept older figures"), "their"),
    };
    format!(
        "partly recounted: {kept}, {}, as {their} logs are gone, in part or in full",
        label(true)
    )
}

/// The one line about records counted under older rules.
pub fn notice(older: &[Older]) -> Option<String> {
    let kept: Vec<&str> = older.iter().filter_map(|o| o.kept).collect();
    let high = older.iter().filter(|o| o.possibly_too_high()).count();
    let mut all = match older.len() {
        0 => return None,
        1 => "1 record was counted with older rules".to_string(),
        n => format!("{n} records were counted with older rules"),
    };
    all.push_str(&match (older.len(), high) {
        (_, 0) => String::new(),
        (1, _) => " and is possibly too high".to_string(),
        (n, h) if n == h => " and are possibly too high".to_string(),
        (_, h) => format!(" ({h} possibly too high)"),
    });
    Some(match (older.len(), kept.len()) {
        (1, 1) => format!("{all}; its figures were kept, as {}.", explain(kept[0])),
        (n, k) if n == k => {
            format!("{all}; their figures were kept, as they could not be recounted.")
        }
        (_, 0) => format!("{all}; `ai-stat jobs --recount` recounts them."),
        (_, k) => format!(
            "{all}; `ai-stat jobs --recount` recounts them ({k} could not be recounted before)."
        ),
    })
}

/// A file of one JSON record per line. Lines are kept byte for byte unless set.
struct Lines {
    file: PathBuf,
    original: Vec<u8>,
    lines: Vec<Vec<u8>>,
    changed: bool,
}

impl Lines {
    fn read(file: &Path) -> io::Result<Lines> {
        let original = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let lines = original.split_inclusive(|&b| b == b'\n');
        Ok(Lines {
            file: file.to_path_buf(),
            lines: lines.map(<[u8]>::to_vec).collect(),
            original,
            changed: false,
        })
    }

    /// The records, each with its line number.
    fn records(&self) -> Vec<(usize, Value)> {
        let parsed = self.lines.iter().enumerate().filter_map(|(i, line)| {
            let record: Value = serde_json::from_slice(line).ok()?;
            record.is_object().then_some((i, record))
        });
        parsed.collect()
    }

    fn set(&mut self, line: usize, record: &Value) {
        self.lines[line] = format!("{record}\n").into_bytes();
        self.changed = true;
    }

    /// A copy of the file as read, beside it. Never replaces one.
    fn back_up(&self, stamp: &str) -> io::Result<PathBuf> {
        let name = self.file.file_name().unwrap_or_default().to_string_lossy();
        let mut n = 1;
        loop {
            let suffix = if n == 1 {
                String::new()
            } else {
                format!("-{n}")
            };
            let to = self
                .file
                .with_file_name(format!("{name}.bak-{stamp}{suffix}"));
            match write_new(&to, &self.original, &self.file) {
                Ok(()) => return Ok(to),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Write a new file and rename it into place. Fails, leaving the file as it
    /// is, if something was added to it since it was read.
    fn save(&self) -> io::Result<()> {
        // Through a link, so that the link stays.
        let target = std::fs::canonicalize(&self.file)?;
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let new = target.with_file_name(format!("{name}.new-{}", std::process::id()));
        let _ = std::fs::remove_file(&new);
        let done = write_new(&new, &self.lines.concat(), &target).and_then(|()| {
            if std::fs::read(&target)? != self.original {
                return Err(io::Error::other(
                    "the file changed while recounting; run it again",
                ));
            }
            std::fs::rename(&new, &target)
        });
        if done.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        done
    }
}

/// Create `file` with `content` and the permissions of `like`.
fn write_new(file: &Path, content: &[u8], like: &Path) -> io::Result<()> {
    let mut handle = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)?;
    handle.set_permissions(std::fs::metadata(like)?.permissions())?;
    handle.write_all(content)?;
    handle.sync_all()
}

type Id = (Tool, String);

fn id_of(v: &Value) -> Option<Id> {
    let tool = Tool::ALL.into_iter().find(|t| v["tool"] == t.name())?;
    Some((tool, v["id"].as_str()?.to_string()))
}

/// Whether the logs still hold what was stored: every session in `ids`, and for
/// each tool and model in `stored` at least as many tokens, in any folder.
fn still_logged(
    sessions: &[Session],
    ids: &HashSet<Id>,
    stored: &HashMap<(String, String), u64>,
    range: Option<(Timestamp, Timestamp)>,
) -> bool {
    let chosen: Vec<&Session> = sessions
        .iter()
        .filter(|s| ids.contains(&(s.tool, s.id.clone())))
        .collect();
    let found: HashSet<Id> = chosen.iter().map(|s| (s.tool, s.id.clone())).collect();
    if found.len() < ids.len() {
        return false;
    }
    let mut held: HashMap<(String, String), u64> = HashMap::new();
    let mut shared = HashSet::new();
    for s in chosen {
        for e in s.events.iter().chain(&s.inherited) {
            let outside = |(since, until)| e.at.is_some_and(|at| at < since || at > until);
            if range.is_some_and(outside) || e.share.is_some_and(|id| !shared.insert(id)) {
                continue;
            }
            let model = e.model.as_deref().filter(|m| !m.is_empty());
            let key = (
                s.tool.name().to_string(),
                model.unwrap_or("unknown").to_string(),
            );
            let sum = held.entry(key).or_default();
            *sum = sum.saturating_add(e.tokens.total);
        }
    }
    stored
        .iter()
        .all(|(key, &tokens)| held.get(key).is_some_and(|&n| n >= tokens) || tokens == 0)
}

/// What `--id` could have named, if the listed sessions are one session or one
/// family: the session at its head, or the unlisted parent they share.
fn one_family(listed: &[Value], sessions: &[Session]) -> Option<HashSet<Id>> {
    let ids: HashSet<Id> = listed.iter().filter_map(id_of).collect();
    let with_parent = |v: &Value| {
        let (tool, id) = id_of(v)?;
        let logged = || {
            let found = sessions.iter().find(|s| s.tool == tool && s.id == id);
            found.and_then(|s| s.parent.clone())
        };
        let parent = v["parent"].as_str().map(str::to_string).or_else(logged);
        Some(((tool, id), parent.map(|p| (tool, p))))
    };
    let tops: Vec<(Id, Option<Id>)> = listed
        .iter()
        .filter_map(with_parent)
        .filter(|(_, parent)| parent.as_ref().is_none_or(|p| !ids.contains(p)))
        .collect();
    match tops.as_slice() {
        [(top, parent)] => Some(parent.iter().chain([top]).cloned().collect()),
        [(_, Some(shared)), rest @ ..] if rest.iter().all(|t| t.1.as_ref() == Some(shared)) => {
            Some(HashSet::from([shared.clone()]))
        }
        _ => None,
    }
}

/// Whether a report of `folder` over the same time would have listed a session
/// that is not in `ids`, going by dated messages from before it was saved.
fn leaves_out(
    record: &Value,
    sessions: &[Session],
    ids: &HashSet<Id>,
    folder: &str,
    (since, until): (Timestamp, Timestamp),
) -> bool {
    let saved = record["savedAt"].as_str().and_then(time::parse_iso);
    let until = saved.map_or(until, |at| at.min(until));
    sessions.iter().any(|s| {
        !ids.contains(&(s.tool, s.id.clone()))
            && report::works_in(s, folder)
            && s.events.iter().any(|e| {
                !e.from_summary
                    && e.tokens.total > 0
                    && e.at.is_some_and(|at| at >= since && at <= until)
            })
    })
}

/// A saved report counted again: the sessions it lists, under current rules.
fn recount_saved(record: &Value, sessions: &[Session]) -> Result<Value, &'static str> {
    let at = |key: &str| record[key].as_str().and_then(time::parse_iso);
    let (Some(since), Some(until), Some(folder), Some(listed), Some(rows)) = (
        at("since"),
        at("until"),
        record["folder"].as_str(),
        record["sessionIds"].as_array(),
        record["summary"].as_array(),
    ) else {
        return Err(UNREADABLE);
    };
    let ids: HashSet<Id> = listed.iter().filter_map(id_of).collect();
    let mut stored = HashMap::new();
    for row in rows {
        let text = |k: &str| row[k].as_str().unwrap_or_default().to_string();
        *stored.entry((text("tool"), text("model"))).or_insert(0) += json::count(&row["total"]);
    }
    if ids.is_empty() && stored.values().any(|&n| n > 0) {
        return Err(UNREADABLE);
    }
    // Before `accounting`, a session was counted whole whatever the range.
    let ranged = record["accounting"].is_u64().then_some((since, until));
    if !still_logged(sessions, &ids, &stored, ranged) {
        return Err(LOGS_GONE);
    }
    let chosen: Vec<Session> = sessions
        .iter()
        .filter(|s| ids.contains(&(s.tool, s.id.clone())))
        .cloned()
        .collect();

    let selection = &record["selection"];
    let normal = |f: &str| paths::normalize(f.as_ref());
    let header = normal(folder);
    let range = Range {
        folder: folder.to_string(),
        since,
        until,
    };
    // The figures counting only what was used in `roots`, or everything.
    let count = |roots: Option<Vec<String>>| {
        let folders = roots.map(Folders::new);
        let all = chosen.clone();
        let report = report::build_where(all, &range, Vec::new(), folders.as_ref(), |_| true);
        ledger::figures(&report, &range)
    };
    let in_folder = || count(Some(vec![header.clone()]));
    let mut found_to_be_id = false;
    let figures = if let Some(trees) = selection["worktrees"].as_array() {
        let roots = trees.iter().filter_map(Value::as_str).map(normal);
        count(Some(roots.collect()))
    } else if selection["id"] == true {
        count((selection["folder"] == true).then(|| vec![header.clone()]))
    } else {
        // An older record does not say how its sessions were chosen. Limited to
        // its folder: a folder report, or `--id` with FOLDER. Whole: `--id`
        // alone. `--worktrees` may hold sessions from elsewhere.
        let limited = chosen.iter().all(|s| report::works_in(s, &header));
        // `--id` alone headed the report with the named session's first folder.
        let whole = one_family(listed, &chosen).is_some_and(|named| {
            sessions
                .iter()
                .filter(|s| named.contains(&(s.tool, s.id.clone())))
                .any(|s| s.cwds.first().is_none_or(|c| normal(c) == header))
        });
        match (limited, whole) {
            (true, false) => in_folder(),
            (true, true) => {
                let limited = in_folder();
                if limited != count(None) {
                    return Err(ID_OR_FOLDER);
                }
                limited
            }
            // Not a folder report. If one would have listed more than this, it
            // is not of worktrees holding the folder either.
            (false, true) if leaves_out(record, sessions, &ids, &header, (since, until)) => {
                found_to_be_id = true;
                count(None)
            }
            _ => return Err(SELECTION),
        }
    };

    let mut out = record.clone();
    if let Some(out) = out.as_object_mut() {
        out.remove(KEPT);
        out.remove("fromSessionSummary");
        out.extend(figures);
        if found_to_be_id {
            out.insert(
                "selection".to_string(),
                json!({"id": true, "folder": false}),
            );
        }
    }
    Ok(out)
}

/// The stored rows of a stretch and their tokens.
fn stored_total(usage: &Value) -> u64 {
    let rows = usage.as_array().into_iter().flatten();
    rows.flat_map(|row| row["models"].as_array().into_iter().flatten())
        .fold(0, |n, m| n.saturating_add(json::count(&m["total"])))
}

/// Whether the logs still hold everything a stop stored for a stretch.
fn stretch_logged(usage: &Value, sessions: &[Session], span: (Timestamp, Timestamp)) -> bool {
    let mut ids = HashSet::new();
    let mut stored = HashMap::new();
    for row in usage.as_array().into_iter().flatten() {
        // A fork can only be told apart from a parent that is still there.
        if let Some(parent) = row["forkOf"].as_str() {
            let there = |s: &Session| s.id == parent && row["tool"] == s.tool.name();
            if !sessions.iter().any(there) {
                return false;
            }
        }
        let mut used = false;
        for m in row["models"].as_array().into_iter().flatten() {
            let tokens = json::count(&m["total"]);
            used |= tokens > 0;
            let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
            *stored
                .entry((text(&row["tool"]), text(&m["model"])))
                .or_insert(0) += tokens;
        }
        if let Some(id) = id_of(row).filter(|_| used) {
            ids.insert(id);
        }
    }
    still_logged(sessions, &ids, &stored, Some(span))
}

/// What a recount did, or would do, to one record.
struct Record {
    name: String,
    kind: String,
    /// Tokens before and after, or why the figures were kept.
    result: Result<(u64, u64), &'static str>,
    /// For a job counted only in part, the stretches that kept their figures.
    partly: Option<usize>,
    /// Whether the older rules could have counted too much.
    high: bool,
}

/// Put the new figures of the saved reports into `file`.
fn plan_saved(file: &mut Lines, sessions: &[Session], done: &mut Vec<Record>) {
    for (line, record) in file.records() {
        if rules_of(&record) >= COUNTING_RULES {
            continue;
        }
        let saved = record["savedAt"].as_str().and_then(time::parse_iso);
        let kind = saved.map_or("saved report".to_string(), |at| {
            format!("saved {}", time::list_local(at))
        });
        let total = |r: &Value| json::count(&r["total"]["total"]);
        let result = match recount_saved(&record, sessions) {
            Ok(new) => {
                file.set(line, &new);
                Ok((total(&record), total(&new)))
            }
            Err(reason) => {
                if record[KEPT] != reason {
                    let mut marked = record.clone();
                    marked[KEPT] = json!(reason);
                    file.set(line, &marked);
                }
                Err(reason)
            }
        };
        done.push(Record {
            name: record["name"].as_str().unwrap_or_default().to_string(),
            kind,
            result,
            partly: None,
            high: could_be_high(&record),
        });
    }
}

/// Put the new figures of one started job's older stretches into `file`: each
/// stretch that the logs still hold is counted again, the others keep theirs.
fn plan_job(
    file: &mut Lines,
    records: &[(usize, Value)],
    job: &Job,
    sessions: &[Session],
) -> Option<Record> {
    let mut older = Vec::new();
    let (mut before, mut after) = (0u64, 0u64);
    let mut recounted_before = false;
    for (number, stretch) in job.stretches.iter().enumerate() {
        let (Some((line, record)), Some(end)) =
            (stretch.stop_record.map(|i| &records[i]), stretch.end)
        else {
            continue;
        };
        if !record["usage"].is_array() {
            continue;
        }
        before = before.saturating_add(stored_total(&record["usage"]));
        recounted_before |= record[RECOUNTED] == true;
        if rules_of(record) < COUNTING_RULES {
            older.push((number, *line, record, (stretch.start, end)));
        } else {
            after = after.saturating_add(stored_total(&record["usage"]));
        }
    }
    if older.is_empty() {
        return None;
    }
    // What a stop would store now, so that usage which the logs of one stretch
    // have lost is not counted again in another.
    let mut now = tracked::logged_usage(job, sessions);
    let (mut recounted, mut kept) = (0, 0);
    for (number, line, record, span) in older {
        let mut new = record.clone();
        if stretch_logged(&record["usage"], sessions, span) {
            let usage = std::mem::take(&mut now[number]);
            after = after.saturating_add(stored_total(&usage));
            let stamp = Stamp::current();
            new["usage"] = usage;
            new["forksApart"] = json!(true);
            new["asOf"] = json!(stamp.as_of);
            new["source"] = json!(stamp.source);
            new[STAMP] = json!(COUNTING_RULES);
            new[RECOUNTED] = json!(true);
            if let Some(new) = new.as_object_mut() {
                new.remove(KEPT);
            }
            recounted += 1;
        } else {
            after = after.saturating_add(stored_total(&record["usage"]));
            kept += 1;
            if record[KEPT] == LOGS_GONE {
                continue;
            }
            new[KEPT] = json!(LOGS_GONE);
        }
        file.set(line, &new);
    }
    let partly = (kept > 0 && (recounted > 0 || recounted_before)).then_some(kept);
    Some(Record {
        name: job.name.clone(),
        kind: "started job".to_string(),
        result: match recounted == 0 && partly.is_none() {
            true => Err(LOGS_GONE),
            false => Ok((before, after)),
        },
        partly,
        high: true,
    })
}

fn summary(done: &[Record], dry_run: bool) -> Vec<String> {
    let plural = |n: usize| if n == 1 { "record" } else { "records" };
    let partial = done.iter().filter(|r| r.partly.is_some()).count();
    let kept = done.iter().filter(|r| r.result.is_err()).count();
    let recounted = done.len() - partial - kept;
    if done.is_empty() {
        return vec!["Nothing to recount: no record was counted with older rules.".to_string()];
    }
    let in_part = match (partial, dry_run) {
        (0, _) => String::new(),
        (n, true) => format!("; {n} only in part"),
        (n, false) => format!("; {n} partly recounted"),
    };
    let mut out = vec![match dry_run {
        true => format!(
            "Dry run, nothing written. Would recount {recounted} {}{in_part}; {kept} would keep \
             old figures.",
            plural(recounted),
        ),
        false => format!(
            "Recounted {recounted} {}{in_part}; {kept} kept old figures.",
            plural(recounted),
        ),
    }];
    for r in done {
        let why = match (r.partly, r.result) {
            (Some(stretches), _) => partly(stretches),
            (None, Err(LOGS_GONE)) => format!("{}: {}", explain(LOGS_GONE), label(r.high)),
            (None, Err(reason)) => explain(reason).to_string(),
            (None, Ok(_)) => continue,
        };
        let name = printable(&r.name);
        out.push(format!("  \"{name}\" ({}): {why}", r.kind));
    }
    let changed: Vec<Vec<String>> = done
        .iter()
        .filter_map(|r| {
            let (before, after) = r.result.ok().filter(|(a, b)| a != b)?;
            Some(vec![
                printable(&r.name),
                r.kind.clone(),
                human(before),
                human(after),
            ])
        })
        .collect();
    if !changed.is_empty() {
        out.push(String::new());
        out.push(table(
            &["Changed", "Record", "Tokens before", "Tokens after"],
            &changed,
            &[2, 3],
        ));
    } else if recounted + partial > 0 {
        out.push("No token total changed.".to_string());
    }
    out
}

/// Recount what is in the two files. `found` is read only if there is a record
/// to recount.
pub fn recount(
    ledger_file: &Path,
    job_log_file: &Path,
    found: impl FnOnce() -> Found,
    dry_run: bool,
) -> io::Result<String> {
    let mut saved = Lines::read(ledger_file)?;
    let mut log = Lines::read(job_log_file)?;
    let records = log.records();
    let values: Vec<Value> = records.iter().map(|r| r.1.clone()).collect();
    let jobs = tracked::fold(&values);
    let older = saved
        .records()
        .iter()
        .any(|(_, r)| rules_of(r) < COUNTING_RULES)
        || jobs.iter().any(|j| j.older().is_some());

    let mut done = Vec::new();
    let mut out = Vec::new();
    if older {
        let found = found();
        out.extend(found.notes.iter().map(|n| format!("!! {}", printable(n))));
        plan_saved(&mut saved, &found.sessions, &mut done);
        for job in &jobs {
            done.extend(plan_job(&mut log, &records, job, &found.sessions));
        }
    }
    out.extend(summary(&done, dry_run));

    if !dry_run && (saved.changed || log.changed) {
        let now = time::file_stamp(Timestamp::now());
        let mut backups = Vec::new();
        // Both are copied before either is written.
        for file in [&saved, &log] {
            if !file.original.is_empty() {
                backups.push(file.back_up(&now)?);
            }
        }
        for file in [&saved, &log] {
            if file.changed {
                file.save()?;
            }
        }
        out.push(String::new());
        out.extend(backups.iter().map(|b| {
            let shown = paths::tilde(&b.to_string_lossy());
            format!("Backup: {}", printable(&shown))
        }));
    }
    Ok(out.join("\n"))
}

/// Run `ai-stat jobs --recount`. Returns the exit code.
pub fn run(dry_run: bool) -> u8 {
    let found = tracked::sessions_now;
    match recount(
        &paths::ledger_file(),
        &paths::job_log_file(),
        found,
        dry_run,
    ) {
        Ok(text) => {
            util::say(&text);
            0
        }
        Err(e) => {
            eprintln!("Could not recount: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::TempDir;
    use super::*;

    /// A session that used 200 output tokens in /nowhere/q, then 10 in
    /// /nowhere/p, with a helper that used 5 in /nowhere/p. As it started in
    /// /nowhere/q, a report headed /nowhere/p was not saved with `--id` alone.
    fn logs(dir: &TempDir, helper: bool) {
        let reply = |id: &str, cwd: &str, minute: u8, output: u64| {
            json!({"type": "assistant", "cwd": cwd,
                "timestamp": format!("2026-12-29T10:{minute:02}:00Z"),
                "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}})
        };
        dir.lines(
            "claude/projects/-p/s.jsonl",
            &[
                reply("b", "/nowhere/q", 1, 200),
                reply("a", "/nowhere/p", 2, 10),
            ],
        );
        let file = "claude/projects/-p/s/subagents/agent-h.jsonl";
        if helper {
            dir.lines(file, &[reply("h", "/nowhere/p", 3, 5)]);
        } else {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
    }

    fn found(dir: &TempDir) -> Found {
        let mut sessions = super::super::claude::sessions(&dir.path().join("claude"), false);
        super::super::finish(&mut sessions);
        Found {
            sessions,
            ..Found::default()
        }
    }

    fn row(id: &str, subagent: bool, output: u64) -> Value {
        json!({"tool": "Claude", "id": id, "parent": subagent.then_some("s"),
            "subagent": subagent, "models": [{"model": "m", "input": 0, "output": output,
            "cached": 0, "total": output}]})
    }

    /// Records as 0.1.11 wrote them: the whole of both sessions.
    fn old_records(dir: &TempDir) {
        let saved = json!({"name": "report", "savedAt": "2026-12-29T12:00:00.000Z",
            "folder": "/nowhere/p", "since": "1970-01-01T00:00:00.000Z",
            "until": "2026-12-29T12:00:00.000Z", "sessions": 2, "accounting": 2,
            "summary": [{"tool": "Claude", "model": "m", "sessions": 2, "output": 215,
                "total": 215}],
            "total": {"input": 0, "output": 215, "cached": 0, "total": 215},
            "sessionIds": [{"tool": "Claude", "id": "s"}, {"tool": "Claude", "id": "s/agent-h"}]});
        dir.raw("data/jobs.jsonl", &format!("{saved}\nnot json\n"));
        dir.lines(
            "data/job-log.jsonl",
            &[
                json!({"event": "start", "name": "j", "at": "2026-12-29T10:00:00Z",
                    "folder": "/nowhere/p"}),
                json!({"event": "stop", "name": "j", "at": "2026-12-29T11:00:00Z",
                    "usage": [row("s", false, 210), row("s/agent-h", true, 5)]}),
                json!({"event": "start", "name": "j", "at": "2026-12-29T11:30:00Z"}),
            ],
        );
    }

    fn files(dir: &TempDir) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = std::fs::read_dir(dir.path().join("data"))
            .unwrap()
            .map(|e| {
                let path = e.unwrap().path();
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read_to_string(path).unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    }

    fn run_on(dir: &TempDir, dry_run: bool) -> String {
        let data = dir.path().join("data");
        recount(
            &data.join("jobs.jsonl"),
            &data.join("job-log.jsonl"),
            || found(dir),
            dry_run,
        )
        .unwrap()
    }

    fn stored(dir: &TempDir) -> (Value, Value) {
        let read = |name: &str, line: usize| {
            let text = std::fs::read_to_string(dir.path().join("data").join(name)).unwrap();
            serde_json::from_str::<Value>(text.lines().nth(line).unwrap()).unwrap()
        };
        (read("jobs.jsonl", 0), read("job-log.jsonl", 1))
    }

    fn job_log(dir: &TempDir) -> Vec<Value> {
        let mut records = Vec::new();
        crate::logs::for_each_object(&dir.path().join("data/job-log.jsonl"), |r| records.push(r));
        records
    }

    fn evening() -> Timestamp {
        "2026-12-29T20:00:00Z".parse().unwrap()
    }

    #[test]
    fn unstamped_records_are_older() {
        assert_eq!(rules_of(&json!({"accounting": 2})), 1);
        assert_eq!(rules_of(&json!({"countingRules": 2})), 2);
        let jobs =
            tracked::fold(&[json!({"event": "start", "name": "j", "at": "2026-12-29T10:00:00Z"})]);
        assert!(jobs[0].older().is_none(), "nothing stored yet");
        assert!(notice(&[]).is_none());
        let older = || Older {
            kept: None,
            high: true,
        };
        let line = notice(&[older(), older()]).unwrap();
        assert!(
            line.starts_with("2 records were") && line.contains("jobs --recount"),
            "{line}"
        );
        assert!(!line.contains("too high"), "{line}");
        assert!(!line.to_lowercase().contains("update"));
    }

    #[test]
    fn a_figure_kept_for_want_of_logs_is_labelled() {
        let older = |kept, high| Older { kept, high };
        let gone = || older(Some(LOGS_GONE), true);
        assert_eq!(
            notice(&[gone()]).unwrap(),
            "1 record was counted with older rules and is possibly too high; its figures were \
             kept, as its logs are gone, in part or in full."
        );
        let line = notice(&[gone(), gone()]).unwrap();
        assert!(
            line.contains("older rules and are possibly too high;"),
            "{line}"
        );
        let line = notice(&[gone(), older(None, true)]).unwrap();
        assert!(
            line.contains("older rules (1 possibly too high);"),
            "{line}"
        );
        // Not for another reason, nor where the whole session was asked for.
        for one in [older(Some(SELECTION), true), older(Some(LOGS_GONE), false)] {
            let line = notice(&[one]).unwrap();
            assert!(!line.contains("too high"), "{line}");
        }
        let alone = json!({"selection": {"id": true, "folder": false}, "notRecounted": LOGS_GONE});
        assert!(!Older::record(&alone).unwrap().possibly_too_high());
        for selection in [Value::Null, json!({"id": true, "folder": true})] {
            let record = json!({"selection": selection, "notRecounted": LOGS_GONE});
            assert!(Older::record(&record).unwrap().possibly_too_high());
        }
        assert_eq!(
            partly(1),
            "partly recounted: 1 stretch kept an older figure, counted with older rules and \
             possibly too high, as its logs are gone, in part or in full"
        );
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let dir = TempDir::new("recount-dry");
        logs(&dir, true);
        old_records(&dir);
        let before = files(&dir);
        let text = run_on(&dir, true);
        assert!(
            text.starts_with("Dry run, nothing written. Would recount 2"),
            "{text}"
        );
        assert!(text.contains("215") && text.contains("15"), "{text}");
        assert_eq!(files(&dir), before);
    }

    #[test]
    fn a_recount_counts_from_the_logs_after_a_backup() {
        let dir = TempDir::new("recount-logs");
        logs(&dir, true);
        old_records(&dir);
        let before = files(&dir);
        let text = run_on(&dir, false);
        assert!(text.starts_with("Recounted 2 records; 0 kept"), "{text}");
        let (saved, stop) = stored(&dir);
        assert_eq!(saved["total"]["total"], 15);
        assert_eq!(saved["summary"][0]["total"], 15);
        assert_eq!(saved["name"], "report");
        assert_eq!(rules_of(&saved), COUNTING_RULES);
        assert_eq!(stored_total(&stop["usage"]), 15);
        assert_eq!(rules_of(&stop), COUNTING_RULES);

        let after = files(&dir);
        assert_eq!(after.len(), 4, "two files and their backups");
        for (name, content) in &before {
            let backup = after
                .iter()
                .find(|(n, _)| n.starts_with(&format!("{name}.bak-")))
                .unwrap();
            assert_eq!(&backup.1, content);
        }
        let ledger = &after.iter().find(|f| f.0 == "jobs.jsonl").unwrap().1;
        assert!(ledger.ends_with("\nnot json\n"), "other lines are kept");

        // Once is enough.
        let text = run_on(&dir, false);
        assert!(text.starts_with("Nothing to recount"), "{text}");
        assert_eq!(files(&dir), after);
    }

    #[test]
    fn a_figure_stays_and_is_marked_when_logs_are_gone() {
        let dir = TempDir::new("recount-gone");
        logs(&dir, false);
        old_records(&dir);
        let (saved_before, stop_before) = stored(&dir);
        let text = run_on(&dir, false);
        assert!(text.contains("2 kept old figures"), "{text}");
        let why = "its logs are gone, in part or in full: counted with older rules and \
                   possibly too high";
        assert_eq!(text.matches(why).count(), 2, "{text}");
        let (saved, stop) = stored(&dir);
        for (new, old) in [(&saved, &saved_before), (&stop, &stop_before)] {
            assert_eq!(new[KEPT], LOGS_GONE);
            assert_eq!(rules_of(new), 1);
            assert_eq!(new["usage"], old["usage"]);
            assert_eq!(new["total"], old["total"]);
        }
        // Marked once: nothing more to write. With the logs back, it recounts.
        let after = files(&dir);
        run_on(&dir, false);
        assert_eq!(files(&dir), after);
        logs(&dir, true);
        run_on(&dir, false);
        let (saved, stop) = stored(&dir);
        assert!(saved.get(KEPT).is_none() && stop.get(KEPT).is_none());
        assert_eq!(saved["total"]["total"], 15);
    }

    #[test]
    fn a_record_of_unknown_selection_keeps_its_figure() {
        let dir = TempDir::new("recount-selection");
        logs(&dir, true);
        old_records(&dir);
        let (mut saved, _) = stored(&dir);
        // As `--worktrees` could save it: no session worked in the folder.
        saved["folder"] = json!("/nowhere/other");
        assert_eq!(recount_saved(&saved, &found(&dir).sessions), Err(SELECTION));
        // Recorded now, the worktrees count.
        saved["selection"] = json!({"worktrees": ["/nowhere/other", "/nowhere/q"]});
        let new = recount_saved(&saved, &found(&dir).sessions).unwrap();
        assert_eq!(new["total"]["total"], 200);
    }

    /// Two stretches of one job, each with one session, and only the first
    /// session's log left.
    #[test]
    fn a_job_is_recounted_stretch_by_stretch() {
        let dir = TempDir::new("recount-partly");
        let reply = |id: &str, cwd: &str, output: u64| {
            json!({"type": "assistant", "cwd": cwd, "timestamp": "2026-12-29T10:30:00Z",
                "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}})
        };
        dir.lines(
            "claude/projects/-p/a.jsonl",
            &[
                reply("a1", "/nowhere/p", 10),
                reply("a2", "/nowhere/q", 200),
            ],
        );
        let stop = |hour: u8, id: &str, output: u64| {
            json!({"event": "stop", "name": "j", "at": format!("2026-12-29T{hour}:00:00Z"),
                "usage": [row(id, false, output)]})
        };
        let start = |hour: u8| {
            json!({"event": "start", "name": "j", "at": format!("2026-12-29T{hour}:00:00Z"),
                "folder": "/nowhere/p"})
        };
        dir.lines(
            "data/job-log.jsonl",
            &[start(10), stop(11, "a", 210), start(12), stop(13, "b", 40)],
        );

        let dry = run_on(&dir, true);
        assert!(
            dry.starts_with("Dry run, nothing written. Would recount 0 records; 1 only in part;"),
            "{dry}"
        );
        let text = run_on(&dir, false);
        assert!(
            text.starts_with("Recounted 0 records; 1 partly recounted; 0 kept old figures."),
            "{text}"
        );
        let line = format!("\"j\" (started job): {}", partly(1));
        assert!(text.contains(&line), "{text}");
        assert!(text.contains("250") && text.contains("50"), "{text}");

        let after = job_log(&dir);
        assert_eq!(rules_of(&after[1]), COUNTING_RULES);
        assert_eq!(stored_total(&after[1]["usage"]), 10);
        assert_eq!(
            (rules_of(&after[3]), &after[3][KEPT]),
            (1, &json!(LOGS_GONE))
        );
        assert_eq!(stored_total(&after[3]["usage"]), 40);

        let jobs = tracked::fold(&after);
        let counted = tracked::count(&jobs[0], &found(&dir), evening());
        assert_eq!(counted.report.total.output, 50);
        let shown = tracked::show(&jobs[0], &counted, false);
        let listed = tracked::list(&jobs, &[counted.costs()]);
        for text in [shown, listed] {
            assert!(text.contains(&partly(1)), "{text}");
        }
        for out in [
            tracked::to_json(&jobs[0], Some(&counted)),
            tracked::to_agent(&jobs[0], None),
        ] {
            assert_eq!(out["partlyRecounted"], true, "{out}");
            assert_eq!(out["olderStretches"], 1, "{out}");
            assert_eq!(out["possiblyTooHigh"], true, "{out}");
        }

        // Again: nothing to write, and it is still counted only in part.
        let before = files(&dir);
        let text = run_on(&dir, false);
        assert!(text.contains("1 partly recounted; 0 kept"), "{text}");
        assert_eq!(files(&dir), before);
    }

    /// A helper's log goes; the main session's summary, in a later stretch,
    /// still includes what it used.
    #[test]
    fn a_partial_recount_counts_no_usage_twice() {
        let dir = TempDir::new("recount-twice");
        let at = |hour: u8, minute: u8| format!("2026-12-29T{hour}:{minute:02}:00Z");
        let ms = |t: String| t.parse::<Timestamp>().unwrap().as_millisecond();
        let started = ms(at(10, 0));
        dir.lines(
            "claude/projects/-p/s.jsonl",
            &[
                json!({"type": "assistant", "cwd": "/nowhere/p", "timestamp": at(13, 10),
                    "message": {"id": "a", "model": "m", "usage": {"output_tokens": 10}}}),
                json!({"type": "cost-state", "sessionId": "s", "startTime": started,
                    "totalDuration": ms(at(13, 20)) - started,
                    "modelUsage": {"m": {"outputTokens": 40}}}),
            ],
        );
        let event = |event: &str, hour: u8, usage: Value| {
            json!({"event": event, "name": "j", "at": at(hour, 0), "folder": "/nowhere/p",
                "usage": usage})
        };
        dir.lines(
            "data/job-log.jsonl",
            &[
                event("start", 10, Value::Null),
                event("stop", 11, json!([row("s/agent-h", true, 30)])),
                event("start", 13, Value::Null),
                event("stop", 14, json!([row("s", false, 10)])),
            ],
        );
        let text = run_on(&dir, false);
        assert!(text.contains("1 partly recounted"), "{text}");
        let records = job_log(&dir);
        assert_eq!(stored_total(&records[3]["usage"]), 10);
        let jobs = tracked::fold(&records);
        let counted = tracked::count(&jobs[0], &found(&dir), evening());
        assert_eq!(counted.report.total.output, 40);
    }

    /// `--id` reports as 0.1.11 saved them, which say nothing about `--id`.
    #[test]
    fn an_old_report_of_a_session_is_recounted_by_its_id() {
        let dir = TempDir::new("recount-id");
        logs(&dir, true);
        let report = |folder: &str, ids: &[&str]| {
            let ids: Vec<Value> = ids
                .iter()
                .map(|id| {
                    let parent = id.contains('/').then_some("s");
                    json!({"tool": "Claude", "id": id, "parent": parent})
                })
                .collect();
            json!({"name": "r", "savedAt": "2026-12-29T12:00:00.000Z", "folder": folder,
                "since": "1970-01-01T00:00:00.000Z", "until": "2026-12-29T12:00:00.000Z",
                "accounting": 2, "summary": [], "sessionIds": ids})
        };
        let total = |record: &Value| {
            recount_saved(record, &found(&dir).sessions)
                .map(|new| (new["total"]["total"].as_u64(), new["selection"].clone()))
        };
        // Headed by the first folder of `s`: `--id` alone would count 210, the
        // folder 10.
        assert_eq!(total(&report("/nowhere/q", &["s"])), Err(ID_OR_FOLDER));
        // Headed by another: only the folder can have been meant.
        assert_eq!(total(&report("/nowhere/p", &["s"])).unwrap().0, Some(10));
        // Both ways count the helper's 5, so it does not matter which it was.
        assert_eq!(
            total(&report("/nowhere/p", &["s/agent-h"])).unwrap().0,
            Some(5)
        );

        // With a helper that never worked where `s` started, and a folder report
        // of that folder would have listed no more: it may be of worktrees.
        let family = report("/nowhere/q", &["s", "s/agent-h"]);
        assert_eq!(total(&family), Err(SELECTION));
        // It would have listed `other` too: this was `--id`, counted whole.
        dir.lines(
            "claude/projects/-p/other.jsonl",
            &[json!({"type": "assistant", "cwd": "/nowhere/q",
                "timestamp": "2026-12-29T10:05:00Z",
                "message": {"id": "o", "model": "m", "usage": {"output_tokens": 1000}}})],
        );
        let (tokens, selection) = total(&family).unwrap();
        assert_eq!(tokens, Some(215));
        assert_eq!(selection, json!({"id": true, "folder": false}));
    }
}
