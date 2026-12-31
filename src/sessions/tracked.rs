//! Jobs the user starts and stops. `job start` and `job stop` each append one
//! line to `job-log.jsonl`, beside the saved reports; only `jobs --recount`
//! rewrites it.
//! A job's tokens are those recorded in its folder inside its stretches, each
//! from one start to the next stop.

use super::cost::{self, Costs, Money, Stamp};
use super::model::{Event, Session, Tokens};
use super::recount::{self, Older, COUNTING_RULES, KEPT, RECOUNTED, STAMP};
use super::report::{self, Node, Range, Report};
use super::summary::{base_model, buckets, Buckets};
use crate::accounts::{self, Tool};
use crate::agent::{Code, Warning};
use crate::cli::JobAction;
use crate::util::{self, human, printable, table};
use crate::{files, limits, logs, paths, prices, time};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub struct Stretch {
    pub start: Timestamp,
    /// `None` while the job is running.
    pub end: Option<Timestamp>,
    /// Limit readings as the providers gave them. Only ever stored and shown.
    start_limits: Value,
    stop_limits: Value,
    /// What had been used when the job was stopped, kept in case the session
    /// logs are cleared later.
    stored: Value,
    /// The price table behind the costs in `stored`.
    stored_prices: Stamp,
    /// Whether `stored` was counted with forks' inherited usage told apart.
    forks_apart: bool,
    /// The counting rules `stored` was counted under.
    rules: u64,
    /// Why a recount kept `stored`, if one did.
    kept: Option<String>,
    /// Whether a recount counted `stored` again.
    recounted: bool,
    /// Which of the log's records is its stop.
    pub stop_record: Option<usize>,
}

pub struct Job {
    pub name: String,
    pub folder: String,
    /// Output tokens. Never enforced.
    pub allowance: Option<u64>,
    pub stretches: Vec<Stretch>,
}

impl Job {
    pub fn running(&self) -> bool {
        self.stretches.last().is_some_and(|s| s.end.is_none())
    }

    /// Whether a stop stored figures counted under older rules, and if so why a
    /// recount kept them, if one did.
    pub fn older(&self) -> Option<Option<&str>> {
        let mut older = self
            .stretches
            .iter()
            .filter(|s| s.stored.is_array() && s.rules < COUNTING_RULES)
            .peekable();
        older.peek()?;
        Some(older.find_map(|s| s.kept.as_deref()))
    }

    /// For a job that a recount could count only in part, how many stretches
    /// kept their older figures.
    pub fn partly_recounted(&self) -> Option<usize> {
        let kept = self
            .stretches
            .iter()
            .filter(|s| s.rules < COUNTING_RULES && s.kept.is_some())
            .count();
        (kept > 0 && self.stretches.iter().any(|s| s.recounted)).then_some(kept)
    }
}

/// Put the log lines together. A start of a running job, or a stop of one that
/// is not running, changes nothing.
pub fn fold(records: &[Value]) -> Vec<Job> {
    let mut jobs: Vec<Job> = Vec::new();
    for (number, r) in records.iter().enumerate() {
        let (Some(name), Some(at)) = (
            r["name"].as_str(),
            r["at"].as_str().and_then(time::parse_iso),
        ) else {
            continue;
        };
        let found = jobs.iter().position(|j| j.name == name);
        match r["event"].as_str() {
            Some("start") => {
                let i = found.unwrap_or_else(|| {
                    jobs.push(Job {
                        name: name.to_string(),
                        folder: r["folder"].as_str().unwrap_or_default().to_string(),
                        allowance: None,
                        stretches: Vec::new(),
                    });
                    jobs.len() - 1
                });
                let job = &mut jobs[i];
                if !job.running() {
                    job.allowance = r["allowance"].as_u64().or(job.allowance);
                    job.stretches.push(Stretch {
                        start: at,
                        end: None,
                        start_limits: r["limits"].clone(),
                        stop_limits: Value::Null,
                        stored: Value::Null,
                        stored_prices: Stamp::stored(&Value::Null),
                        forks_apart: false,
                        rules: COUNTING_RULES,
                        kept: None,
                        recounted: false,
                        stop_record: None,
                    });
                }
            }
            Some("stop") => {
                let open = found
                    .and_then(|i| jobs[i].stretches.last_mut())
                    .filter(|s| s.end.is_none());
                if let Some(stretch) = open {
                    stretch.end = Some(at.max(stretch.start));
                    stretch.stop_limits = r["limits"].clone();
                    stretch.stored = r["usage"].clone();
                    stretch.stored_prices = Stamp::stored(r);
                    stretch.forks_apart = r["forksApart"] == true;
                    stretch.rules = recount::rules_of(r);
                    stretch.kept = r[KEPT].as_str().map(str::to_string);
                    stretch.recounted = r[RECOUNTED] == true;
                    stretch.stop_record = Some(number);
                }
            }
            _ => {}
        }
    }
    jobs
}

pub fn load(file: &Path) -> Vec<Job> {
    let mut records = Vec::new();
    if logs::for_each_object(file, |r| records.push(r)) {
        eprintln!("Warning: part of the job log could not be read.");
    }
    fold(&records)
}

/// The job with exactly this name, else the only one differing in case.
pub fn find<'a>(jobs: &'a [Job], name: &str) -> Option<&'a Job> {
    jobs.iter().find(|j| j.name == name).or_else(|| {
        let lower = name.to_lowercase();
        let mut same = jobs.iter().filter(|j| j.name.to_lowercase() == lower);
        same.next().filter(|_| same.next().is_none())
    })
}

fn append(file: &Path, record: &Value) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut handle = files::open_to_write(
        file,
        OpenOptions::new().read(true).append(true).create(true),
    )?;
    // A line cut off by an earlier crash must not swallow this one.
    let mut line = String::new();
    if handle.seek(SeekFrom::End(0))? > 0 {
        handle.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        handle.read_exact(&mut last)?;
        if last != *b"\n" {
            line.push('\n');
        }
    }
    line.push_str(&format!("{record}\n"));
    handle.write_all(line.as_bytes())
}

// ------------------------------------------------------------------- counting

/// What one session used.
#[derive(Clone)]
struct Used {
    tool: Tool,
    id: String,
    parent: Option<String>,
    subagent: bool,
    models: Vec<(String, Tokens)>,
    /// What that usage costs at API prices, per model.
    costs: Vec<(String, Money)>,
    /// The price tables behind `costs`; empty when all were worked out now.
    priced: Vec<Stamp>,
    /// The part of `models` from Claude's session summary.
    from_summary: Tokens,
    /// The same part per model. Read from the logs only, never stored.
    summary: Vec<(String, Tokens)>,
    /// The parent whose usage was taken off a fork's figure, or its helper's.
    fork_of: Option<String>,
}

impl Used {
    fn model(&self, name: &str) -> Buckets {
        let found = self.models.iter().find(|(m, _)| m == name);
        found.map_or(Buckets::default(), |(_, t)| buckets(*t))
    }

    /// The session it belongs to: its parent, or itself.
    fn family(&self) -> (Tool, String) {
        (self.tool, self.parent.as_ref().unwrap_or(&self.id).clone())
    }

    /// Take `cut` off what the summary added for `model`.
    fn discount(&mut self, model: &str, cut: Buckets) {
        let less = |t: &mut Tokens| {
            let mut left = buckets(*t);
            for (a, b) in left.iter_mut().zip(cut) {
                *a = a.saturating_sub(b);
            }
            let [input, output, read, write] = left;
            *t = Tokens {
                estimated: t.estimated,
                ..Tokens::split_cache(input, output, read, write)
            };
        };
        if let Some((_, tokens)) = self.models.iter_mut().find(|(m, _)| m == model) {
            let (before, whole) = (buckets(*tokens), tokens.total);
            less(tokens);
            let after = buckets(*tokens);
            let [input, output, read, write] =
                std::array::from_fn(|k| before[k].saturating_sub(after[k]));
            let removed = Tokens::split_cache(input, output, read, write);
            if let Some((_, money)) = self.costs.iter_mut().find(|(m, _)| m == model) {
                money.less_usage(prices::active().price(model), removed, whole);
            }
        }
        less(&mut self.from_summary);
        self.models.retain(|(_, t)| t.total > 0);
    }

    fn total(&self) -> u64 {
        self.models
            .iter()
            .fold(0, |n, (_, t)| n.saturating_add(t.total))
    }

    fn to_json(&self) -> Value {
        let mut models: Vec<Value> = self
            .models
            .iter()
            .map(|(model, tokens)| {
                let mut row = json!(tokens);
                row["model"] = json!(model);
                if let Some((_, money)) = self.costs.iter().find(|(m, _)| m == model) {
                    row["cost"] = json!(money);
                }
                row
            })
            .collect();
        // A cost with no tokens of its own.
        for (model, money) in &self.costs {
            if !self.models.iter().any(|(m, _)| m == model) {
                let mut row = json!(Tokens::default());
                row["model"] = json!(model);
                row["cost"] = json!(money);
                models.push(row);
            }
        }
        let mut out = json!({"tool": self.tool.name(), "id": self.id, "parent": self.parent,
            "subagent": self.subagent, "models": models});
        if self.from_summary.total > 0 {
            out["fromSessionSummary"] = json!(self.from_summary);
        }
        if let Some(parent) = &self.fork_of {
            out["forkOf"] = json!(parent);
        }
        out
    }

    /// `stored_prices` is the table behind the costs stored with `v`.
    fn from_json(v: &Value, stored_prices: &Stamp) -> Option<Used> {
        let table = prices::active();
        let mut models = Vec::new();
        let mut costs = Vec::new();
        let mut priced = Vec::new();
        for m in v["models"].as_array()? {
            let (Some(model), Ok(tokens)) = (
                m["model"].as_str(),
                serde_json::from_value::<Tokens>(m.clone()),
            ) else {
                continue;
            };
            // Stored by an older version: priced from the totals.
            let (money, stamp) = match serde_json::from_value(m["cost"].clone()) {
                Ok(money) => (money, stored_prices.clone()),
                Err(_) => (cost::of_totals(table, model, tokens), Stamp::current()),
            };
            if !priced.contains(&stamp) {
                priced.push(stamp);
            }
            costs.push((model.to_string(), money));
            if tokens.total > 0 {
                models.push((model.to_string(), tokens));
            }
        }
        Some(Used {
            tool: Tool::ALL.into_iter().find(|t| v["tool"] == t.name())?,
            id: v["id"].as_str()?.to_string(),
            parent: v["parent"].as_str().map(str::to_string),
            subagent: v["subagent"] == true,
            models,
            costs,
            priced,
            from_summary: serde_json::from_value(v["fromSessionSummary"].clone())
                .unwrap_or_default(),
            summary: Vec::new(),
            fork_of: v["forkOf"].as_str().map(str::to_string),
        })
    }
}

/// What the sessions working in `folder` used there from `start` to `end`. Usage
/// without a time counts only when its whole session lies inside; otherwise the
/// session is added to `unplaced`.
fn used_between(
    sessions: &[Session],
    folder: &str,
    span: (Timestamp, Timestamp),
    unplaced: &mut HashSet<(Tool, String)>,
) -> Vec<Used> {
    let folders = report::Folders::new(vec![folder.to_string()]);
    used_in(sessions, Some(&folders), span, unplaced)
}

/// `used_between`, or in every folder with `folders` `None`.
fn used_in(
    sessions: &[Session],
    folders: Option<&report::Folders>,
    (start, end): (Timestamp, Timestamp),
    unplaced: &mut HashSet<(Tool, String)>,
) -> Vec<Used> {
    let inside = |at: Timestamp| at >= start && at <= end;
    let mut found = Vec::new();
    let counts = |e: &Event| folders.is_none_or(|f| f.counts(e));
    let here: Vec<&Session> = sessions
        .iter()
        .filter(|s| folders.is_none_or(|f| f.matches(s)))
        .collect();
    // What a fork inherited counts once: under its parent if that is here too,
    // else under one of the forks.
    let mut shared: HashSet<u64> = here
        .iter()
        .flat_map(|s| &s.events)
        .filter(|e| counts(e))
        .filter_map(|e| e.share)
        .collect();
    for s in here {
        let (Some(first), Some(last)) = (s.start.or(s.end), s.end.or(s.start)) else {
            continue;
        };
        if last < start || first > end {
            continue;
        }
        let contained = inside(first) && inside(last);
        let mut counted = Session::new(s.tool, s.id.clone());
        let mut added = Session::new(s.tool, s.id.clone());
        let mut skipped = false;
        let inherited = s
            .inherited
            .iter()
            .filter(|e| counts(e) && e.share.is_none_or(|id| shared.insert(id)));
        let own = s.events.iter().filter(|e| counts(e));
        for event in own.chain(inherited) {
            let belongs = match event.at {
                Some(at) => inside(at),
                None => {
                    skipped |= !contained;
                    contained
                }
            };
            if belongs {
                counted.push_event(event.clone());
                if event.from_summary && event.tokens.total > 0 {
                    added.add_model(event.model.as_deref(), event.tokens);
                }
            }
        }
        counted.tally();
        if skipped {
            unplaced.insert((s.tool, s.id.clone()));
        }
        // A fork is noted even with nothing of its own to count here, so that
        // it is not counted afresh once its parent's log is gone.
        let charged = counted.costs.iter().any(|(_, m)| m.total() > 0);
        if !counted.models.is_empty() || charged || s.fork_of.is_some() {
            found.push(Used {
                tool: s.tool,
                id: s.id.clone(),
                parent: s.parent.clone(),
                subagent: s.subagent,
                models: counted.models,
                costs: counted.costs,
                priced: Vec::new(),
                from_summary: added.totals(),
                summary: added.models,
                fork_of: s.fork_of.clone(),
            });
        }
    }
    found
}

/// Once a helper's log is gone, the session summary has no messages to compare
/// its usage with, and reports it again as the main session's addition. So what
/// stops stored and the logs no longer hold is taken off such additions, in
/// whichever stretch they are. It errs on the low side. `held` is what the logs
/// hold of each stretch as its stop counted it: in any folder, where it was
/// counted under rules that took every folder.
fn discount_removed(live: &mut [Vec<Used>], held: &[Vec<Used>], stored: &[Vec<Used>]) {
    let same = |a: &Used, b: &Used| a.tool == b.tool && a.id == b.id;
    let mut lost: HashMap<((Tool, String), String), Buckets> = HashMap::new();
    for (held, stored) in held.iter().zip(stored) {
        for old in stored {
            let now = held.iter().find(|u| same(u, old));
            for (model, tokens) in &old.models {
                let have = now.map_or(Buckets::default(), |u| u.model(model));
                let key = (old.family(), base_model(model).to_string());
                let sum = lost.entry(key).or_default();
                for ((sum, was), have) in sum.iter_mut().zip(buckets(*tokens)).zip(have) {
                    *sum = sum.saturating_add(was.saturating_sub(have));
                }
            }
        }
    }
    for (live, stored) in live.iter_mut().zip(stored) {
        for now in live.iter_mut() {
            let old = stored.iter().find(|u| same(u, now));
            for (model, added) in now.summary.clone() {
                // Only what is beyond the stored count can be a second one.
                let had = old.map_or(Buckets::default(), |u| u.model(&model));
                let mut excess = buckets(added);
                for ((excess, have), had) in excess.iter_mut().zip(now.model(&model)).zip(had) {
                    *excess = (*excess).min(have.saturating_sub(had));
                }
                // A helper message naming no model may have been any model.
                for name in [base_model(&model), "unknown"] {
                    let Some(lost) = lost.get_mut(&(now.family(), name.to_string())) else {
                        continue;
                    };
                    let mut cut = Buckets::default();
                    for k in 0..cut.len() {
                        cut[k] = excess[k].min(lost[k]);
                        excess[k] -= cut[k];
                        lost[k] -= cut[k];
                    }
                    now.discount(&model, cut);
                }
            }
        }
        live.retain(|u| !u.models.is_empty());
    }
}

/// What each stretch of a job used: what the logs hold, else what its stop
/// stored.
fn stretch_usage(
    job: &Job,
    sessions: &[Session],
    now: Timestamp,
    unplaced: &mut HashSet<(Tool, String)>,
    cut_short: &mut HashSet<(Tool, String)>,
) -> Vec<Vec<Used>> {
    let (mut live, stored) = read_stretches(job, sessions, now, unplaced, cut_short);
    for (live, stored) in live.iter_mut().zip(stored) {
        keep_stored(live, stored);
    }
    live
}

/// What a stop would store for each stretch of a job now, going by the logs,
/// less what they have lost of another stretch and report again in this one.
pub fn logged_usage(job: &Job, sessions: &[Session]) -> Vec<Value> {
    let now = Timestamp::now();
    let none = &mut HashSet::new();
    let (live, _) = read_stretches(job, sessions, now, &mut HashSet::new(), none);
    let rows = |used: Vec<Used>| used.iter().map(Used::to_json).collect::<Vec<_>>();
    live.into_iter().map(|used| rows(used).into()).collect()
}

/// For each stretch, what the logs hold and what its stop stored.
fn read_stretches(
    job: &Job,
    sessions: &[Session],
    now: Timestamp,
    unplaced: &mut HashSet<(Tool, String)>,
    cut_short: &mut HashSet<(Tool, String)>,
) -> (Vec<Vec<Used>>, Vec<Vec<Used>>) {
    let folder = paths::normalize(job.folder.as_ref());
    let log = |tool: Tool, id: &str| sessions.iter().find(|s| s.tool == tool && s.id == id);
    let mut live = Vec::new();
    let mut stored = Vec::new();
    let mut held = Vec::new();
    for stretch in &job.stretches {
        let span = (stretch.start, stretch.end.unwrap_or(now));
        live.push(used_between(sessions, &folder, span, unplaced));
        held.push(match stretch.rules < COUNTING_RULES {
            true => used_in(sessions, None, span, &mut HashSet::new()),
            false => live.last().cloned().unwrap_or_default(),
        });
        let rows = stretch.stored.as_array().map(Vec::as_slice);
        let rows = rows.unwrap_or_default().iter();
        let mut rows: Vec<Used> = rows
            .filter_map(|v| Used::from_json(v, &stretch.stored_prices))
            .collect();
        // Stored before forks were told apart, a fork's figure may repeat its
        // parent's: what the logs hold now replaces it, if they hold it all.
        if !stretch.forks_apart {
            let now: &[Used] = live.last().map_or(&[], Vec::as_slice);
            rows.retain(|u| {
                let Some(s) = log(u.tool, &u.id).filter(|s| s.fork_of.is_some()) else {
                    return true;
                };
                // A log with its end summary is whole. Else it must still
                // have as much as was stored, counting what an old figure may
                // have repeated: all it inherited but the copied messages.
                let have = now.iter().find(|n| n.tool == u.tool && n.id == u.id);
                let repeated = s.inherited.iter().map(|e| e.tokens.total).sum::<u64>();
                let repeated = repeated.saturating_sub(s.copied_tokens);
                let own = have.map_or(0, Used::total);
                let whole = !s.no_summary || (own > 0 && own + repeated >= u.total());
                if !whole {
                    cut_short.insert((u.tool, u.id.clone()));
                }
                !whole
            });
        }
        // A fork whose parent's log has gone since the stop can no longer be
        // told apart from it: the stored figure stands.
        let gone: Vec<&Used> = rows
            .iter()
            .filter(|u| {
                let parent = u.fork_of.as_deref();
                parent.is_some_and(|p| log(u.tool, p).is_none())
            })
            .collect();
        if let Some(now) = live.last_mut() {
            for old in gone {
                now.retain(|n| n.tool != old.tool || n.id != old.id);
                now.push(old.clone());
            }
        }
        stored.push(rows);
    }
    discount_removed(&mut live, &held, &stored);
    (live, stored)
}

/// The rows with anything to count.
fn counting(used: Vec<Used>) -> impl Iterator<Item = Used> {
    used.into_iter().filter(|u| !u.models.is_empty())
}

/// Where the logs no longer hold what was stored at `job stop`, use that. The
/// stretch is compared as a whole first: copies can move usage from one session
/// to another after the stop, and it must not be counted under both.
fn keep_stored(live: &mut Vec<Used>, stored: Vec<Used>) {
    let sum = |used: &[Used]| used.iter().fold(0u64, |n, u| n.saturating_add(u.total()));
    if sum(live) >= sum(&stored) {
        return;
    }
    for old in stored {
        match live
            .iter_mut()
            .find(|u| u.tool == old.tool && u.id == old.id)
        {
            Some(now) if now.total() >= old.total() => {}
            Some(now) => *now = old,
            None => live.push(old),
        }
    }
}

/// A job's usage, ready to print.
pub struct Counted {
    pub report: Report,
    pub breakdown: Vec<Node>,
    /// How many of the report's first notes are about `accounts.conf`.
    config_notes: usize,
}

impl Counted {
    pub fn costs(&self) -> Costs {
        Costs::of(&self.report.matched)
    }
}

/// Count a job from every session found.
pub fn count(job: &Job, found: &Found, now: Timestamp) -> Counted {
    let sessions = &found.sessions[..];
    let notes = found.notes.clone();
    let folder = paths::normalize(job.folder.as_ref());
    let mut unplaced = HashSet::new();
    let mut parents: HashMap<(Tool, String), String> = report::parents(sessions);
    let mut by_session: BTreeMap<(Tool, String), Session> = BTreeMap::new();
    let mut cut_short = HashSet::new();
    let usage = stretch_usage(job, sessions, now, &mut unplaced, &mut cut_short);
    for (stretch, used) in job.stretches.iter().zip(usage) {
        for u in counting(used) {
            if let Some(parent) = &u.parent {
                parents.insert((u.tool, u.id.clone()), parent.clone());
            }
            let session = by_session.entry((u.tool, u.id.clone())).or_insert_with(|| {
                let mut s = Session::new(u.tool, u.id.clone());
                s.parent = u.parent.clone();
                s.subagent = u.subagent;
                s.cwds = vec![job.folder.clone()];
                s.saw(Some(stretch.start));
                if let Some(live) = sessions.iter().find(|x| x.tool == u.tool && x.id == u.id) {
                    s.incomplete = live.incomplete;
                    s.uncounted = live.uncounted;
                    s.no_summary = live.no_summary;
                }
                s
            });
            session.from_summary += u.from_summary;
            if !u.costs.is_empty() {
                let priced = match u.priced.is_empty() {
                    true => vec![Stamp::current()],
                    false => u.priced,
                };
                for stamp in priced {
                    if !session.priced.contains(&stamp) {
                        session.priced.push(stamp);
                    }
                }
            }
            for (model, money) in u.costs {
                session.add_cost(&model, money);
            }
            for (model, tokens) in u.models {
                session.add_model(Some(&model), tokens);
            }
        }
    }

    let range = Range {
        folder: job.folder.clone(),
        since: Timestamp::UNIX_EPOCH,
        until: now,
    };
    // A stored count from a summary shows there was one, even if the log has
    // since lost it.
    for stretch in &job.stretches {
        let rows = stretch.stored.as_array().into_iter().flatten();
        for u in rows.filter_map(|v| Used::from_json(v, &stretch.stored_prices)) {
            // Only where the log now holds less than was stored: a session
            // resumed since may rightly have no end summary.
            let lost = || {
                let live = sessions.iter().find(|s| s.tool == u.tool && s.id == u.id);
                live.map_or(0, |s| s.totals().total) < u.total()
            };
            if u.from_summary.total > 0 && lost() {
                if let Some(session) = by_session.get_mut(&(u.tool, u.id)) {
                    session.no_summary = false;
                }
            }
        }
    }

    let counted: Vec<Session> = by_session.into_values().collect();
    // `counted` holds only what was used in the job's folder.
    let mut report = report::build_where(counted, &range, notes, None, |_| true);
    let in_a_stretch = |s: &Session| {
        job.stretches.iter().any(|x| {
            // A single known time is both ends.
            s.end.or(s.start).is_none_or(|end| end >= x.start)
                && s.start
                    .or(s.end)
                    .is_none_or(|start| start <= x.end.unwrap_or(now))
        })
    };
    // Empty sessions have no usage to be counted by, so they are picked from the
    // logs.
    for s in sessions {
        let same = |x: &Session| x.tool == s.tool && x.id == s.id;
        if s.empty
            && (s.start.is_some() || s.end.is_some())
            && report::works_in(s, &folder)
            && in_a_stretch(s)
            && !report.matched.iter().chain(&report.empty).any(same)
        {
            // A `Session` is not `Clone`; these are all the outputs need.
            let mut empty = Session::new(s.tool, s.id.clone());
            empty.empty = true;
            report.empty.push(empty);
        }
    }
    let forks = sessions.iter().filter(|s| {
        report
            .matched
            .iter()
            .any(|m| m.tool == s.tool && m.id == s.id)
    });
    report.warnings.extend(report::fork_warnings(forks));
    report.warnings.extend(report::count_by_tool(
        sessions,
        |s| cut_short.contains(&(s.tool, s.id.clone())),
        "a fork's log no longer holds all that an older job stored for it; the stored figure \
         is kept and may repeat its parent's",
    ));
    report.warnings.extend(report::count_by_tool(
        sessions,
        |s| s.damaged && (s.cwds.is_empty() || report::works_in(s, &folder)) && in_a_stretch(s),
        "a session log is damaged or could not be read in full; totals may be low",
    ));
    report.warnings.extend(report::count_by_tool(
        sessions,
        |s| unplaced.contains(&(s.tool, s.id.clone())),
        "some usage has no time, so it cannot be placed inside the job and may be missing from \
         the totals",
    ));
    let breakdown = report::tree(&report.matched, &parents);
    Counted {
        report,
        breakdown,
        config_notes: found.config_notes,
    }
}

// ------------------------------------------------------------------- printing

/// "Allowance: used 320k of 500k output tokens, under by 180k"
fn allowance_line(allowance: u64, used: u64) -> String {
    let side = if used > allowance { "over" } else { "under" };
    format!(
        "Allowance: used {} of {} output tokens, {side} by {}",
        human(used),
        human(allowance),
        human(used.abs_diff(allowance))
    )
}

/// Stored limit readings as they are, one per line. No sums are done on them.
fn reading_lines(label: &str, limits: &Value) -> Vec<String> {
    let mut out = vec![format!("     {label}:")];
    for r in limits.as_array().into_iter().flatten() {
        let text = |k: &str| r[k].as_str().unwrap_or_default();
        let mut who = text("tool").to_string();
        if !text("account").is_empty() {
            who = format!("{who} ({})", text("account"));
        }
        if !text("unavailable").is_empty() {
            out.push(printable(&format!("       {who}: not available")));
            continue;
        }
        let scope = match text("scope") {
            "" => String::new(),
            scope => format!(" · {scope}"),
        };
        let used = r["usedPercent"]
            .as_f64()
            .map_or("n/a".to_string(), |u| format!("{u}%"));
        let resets = r["resetsAt"]
            .as_str()
            .and_then(time::parse_iso)
            .map_or("n/a".to_string(), time::short_with_zone);
        let stale = if r["stale"] == true { " (stale)" } else { "" };
        let cached = if r["possiblyCached"] == true {
            " (possibly cached)"
        } else {
            ""
        };
        out.push(printable(&format!(
            "       {who} {} limit{scope}: used {used}, resets {resets}{stale}{cached}",
            text("window")
        )));
    }
    if out.len() == 1 {
        out.push("       (none recorded)".to_string());
    }
    out
}

fn status(job: &Job) -> &'static str {
    if job.running() {
        "running"
    } else {
        "stopped"
    }
}

fn stretches_text(n: usize) -> String {
    format!("{n} stretch{}", if n == 1 { "" } else { "es" })
}

/// The full report of `jobs NAME`.
pub fn show(job: &Job, counted: &Counted, verbose: bool) -> String {
    let report = &counted.report;
    let mut out = vec![
        format!(
            "Job: {} · {} · {}",
            printable(&job.name),
            status(job),
            stretches_text(job.stretches.len())
        ),
        format!("Folder: {}", printable(&paths::tilde(&job.folder))),
    ];
    if let Some(stretches) = job.partly_recounted() {
        out.push(format!("!! This job is {}", recount::partly(stretches)));
    }
    for (i, s) in job.stretches.iter().enumerate() {
        out.push(format!(
            "  {}. {} → {}",
            i + 1,
            time::short_with_zone(s.start),
            s.end.map_or("now".to_string(), time::short_with_zone)
        ));
        if verbose {
            out.extend(reading_lines("limit readings at start", &s.start_limits));
            if s.end.is_some() {
                out.extend(reading_lines("limit readings at stop", &s.stop_limits));
            }
        }
    }
    let warnings = report.warnings.iter().map(|w| &w.text);
    out.extend(
        report
            .notes
            .iter()
            .chain(warnings)
            .map(|n| format!("!! {}", printable(n))),
    );
    out.push(String::new());
    if report.summary.is_empty() {
        out.push("(no usage recorded in this job's folder during its stretches)".to_string());
    } else {
        let line = |tool: &str, model: &str, main: u64, sub: u64, t: Tokens| {
            vec![
                printable(tool),
                printable(model),
                format!("{} ({main}+{sub})", main + sub),
                human(t.output),
                report::count_cell(t, report.total.estimated),
                human(t.input),
                human(t.cached),
            ]
        };
        let mut cells: Vec<Vec<String>> = report
            .summary
            .iter()
            .map(|r| line(&r.tool, &r.model, r.main, r.subagents, r.tokens()))
            .collect();
        cells.push(line(
            "TOTAL",
            "",
            report.main,
            report.subagents,
            report.total,
        ));
        out.push(table(
            &[
                "Tool",
                "Model",
                "Sessions (main+sub)",
                "Output",
                "Total",
                "Input",
                "Cached",
            ],
            &cells,
            &[2, 3, 4, 5, 6],
        ));
        let total = report.total;
        if total.cache_read > 0 || total.cache_write > 0 {
            out.push(format!(
                "Claude cached: {} read, {} written",
                human(total.cache_read),
                human(total.cache_write)
            ));
        }
        out.extend(report::summary_note(report.from_summary));
        out.push(String::new());
        out.push(report::tree_table(&counted.breakdown));
    }
    out.extend(report::session_notes(report, !counted.breakdown.is_empty()));
    if !report.summary.is_empty() {
        out.push(String::new());
        out.push(counted.costs().render(verbose));
    }
    if let Some(allowance) = job.allowance {
        out.push(String::new());
        let mut line = allowance_line(allowance, report.total.output);
        if report.total.estimated {
            line = line.replacen(" of ", "* of ", 1);
        }
        out.push(line);
    }
    out.join("\n")
}

/// The table `jobs` adds for started jobs, with what each is valued at so far
/// in `costs`, one per job.
pub fn list(jobs: &[Job], costs: &[Costs]) -> String {
    let billed = costs.iter().any(|c| c.total().billed.is_some());
    // The title above gives today's table; say where a job's is another.
    let today = Costs::new(Vec::new()).dates;
    let dated = costs.iter().any(|c| c.dates != today);
    let cells: Vec<Vec<String>> = jobs
        .iter()
        .zip(costs)
        .map(|(j, c)| {
            let mut row = vec![
                printable(&j.name),
                status(j).to_string(),
                j.stretches.len().to_string(),
                j.stretches
                    .last()
                    .map_or("n/a".to_string(), |s| time::list_local(s.start)),
                j.allowance.map_or("-".to_string(), human),
                c.amount(),
            ];
            if billed {
                row.push(c.total().billed.map_or("-".to_string(), cost::usd));
            }
            if dated {
                row.push(c.as_of.clone());
            }
            row.push(printable(&paths::tilde(&j.folder)));
            row
        })
        .collect();
    let mut header = vec![
        "Started job",
        "Status",
        "Stretches",
        "Last start (local)",
        "Allowance",
        "Valued at (API prices)",
    ];
    if billed {
        header.push("Cost");
    }
    let right: Vec<usize> = [2, 4].into_iter().chain(5..header.len()).collect();
    if dated {
        header.push("Prices as of");
    }
    header.push("Folder");
    let mut out = table(&header, &cells, &right);
    for job in jobs {
        if let Some(stretches) = job.partly_recounted() {
            let name = printable(&job.name);
            let partly = recount::partly(stretches);
            out.push_str(&format!("\n\"{name}\" is {partly}"));
        }
    }
    // Every `*` in the table has its note.
    let totals = || costs.iter().map(Costs::total);
    if totals().any(|m| m.minimum && !m.uncovered) {
        out.push('\n');
        out.push_str(report::UNFINISHED_NOTE);
    }
    if totals().any(|m| m.uncovered) {
        out.push('\n');
        out.push_str(cost::UNCOVERED_NOTE);
    }
    out
}

fn allowance_json(allowance: u64, used: u64) -> Value {
    let mut out = json!({"outputTokens": allowance, "used": used});
    let side = if used > allowance { "over" } else { "under" };
    out[side] = json!(used.abs_diff(allowance));
    out
}

/// What `--json` and `--agent` say about figures counted under older rules.
fn mark_older(job: &Job, out: &mut Value) {
    let Some(older) = Older::job(job) else { return };
    out["olderRules"] = json!(true);
    if older.possibly_too_high() {
        out["possiblyTooHigh"] = json!(true);
    }
    if let Some(stretches) = job.partly_recounted() {
        out["partlyRecounted"] = json!(true);
        out["olderStretches"] = json!(stretches);
    }
}

/// `--json`: everything, including the stored limit readings.
pub fn to_json(job: &Job, counted: Option<&Counted>) -> Value {
    let stretches: Vec<Value> = job
        .stretches
        .iter()
        .map(|s| {
            json!({"start": time::iso(s.start), "end": s.end.map(time::iso),
                "startLimits": s.start_limits, "stopLimits": s.stop_limits})
        })
        .collect();
    let mut out = json!({"kind": "job", "name": job.name, "folder": job.folder,
        "running": job.running(), "stretches": stretches});
    if let Some(allowance) = job.allowance {
        out["allowanceOutputTokens"] = json!(allowance);
    }
    mark_older(job, &mut out);
    let Some(c) = counted else { return out };
    let warnings = c.report.warnings.iter().map(|w| &w.text);
    out["sessions"] = json!(c.report.matched.len());
    out["mainSessions"] = json!(c.report.main);
    out["subagentSessions"] = json!(c.report.subagents);
    out["noOutputSessions"] = json!(c.report.empty.len());
    out["noEndSummarySessions"] = json!(report::no_summary(&c.report));
    out["summary"] = json!(c.report.summary);
    out["total"] = json!(c.report.total);
    if c.report.from_summary.total > 0 {
        out["fromSessionSummary"] = json!(c.report.from_summary);
    }
    out["breakdown"] = json!(c.breakdown);
    out["cost"] = c.costs().to_json();
    out["notes"] = json!(c.report.notes.iter().chain(warnings).collect::<Vec<_>>());
    if let Some(allowance) = job.allowance {
        out["allowance"] = allowance_json(allowance, c.report.total.output);
    }
    out
}

/// `--agent`: no folders, ids, computer names or limit readings.
pub fn to_agent(job: &Job, counted: Option<&Counted>) -> Value {
    let mut out = json!({"name": job.name, "running": job.running(),
        "stretches": job.stretches.len()});
    if let Some(first) = job.stretches.first() {
        out["since"] = json!(time::iso_seconds(first.start));
    }
    if let Some(end) = job.stretches.last().and_then(|s| s.end) {
        out["until"] = json!(time::iso_seconds(end));
    }
    mark_older(job, &mut out);
    let Some(c) = counted else {
        if let Some(allowance) = job.allowance {
            out["allowanceOutputTokens"] = json!(allowance);
        }
        return out;
    };
    out["sessions"] = json!(c.report.matched.len());
    if let (Value::Object(out), Value::Object(total)) = (&mut out, json!(c.report.total)) {
        out.extend(total);
    }
    if c.report.from_summary.total > 0 {
        out["fromSessionSummary"] = json!(c.report.from_summary.total);
    }
    for (key, n) in [
        ("noOutputSessions", c.report.empty.len()),
        ("noEndSummarySessions", report::no_summary(&c.report)),
    ] {
        if n > 0 {
            out[key] = json!(n);
        }
    }
    out["totals"] = c
        .report
        .summary
        .iter()
        .map(|r| {
            let mut row = json!(r.tokens());
            row["tool"] = json!(r.tool);
            row["model"] = json!(r.model);
            row["sessions"] = json!(r.sessions);
            row
        })
        .collect();
    out["breakdown"] = json!(report::without_ids(&c.breakdown));
    out["cost"] = c.costs().to_json();
    if let Some(allowance) = job.allowance {
        out["allowance"] = allowance_json(allowance, c.report.total.output);
    }
    // As `sessions --agent` does: problems in `accounts.conf` come first, then
    // folders or accounts whose sessions may be left out.
    let notes = c.report.notes.iter().enumerate().map(|(i, note)| {
        let code = if i < c.config_notes {
            Code::Config
        } else {
            Code::SessionsMissing
        };
        Warning::new(code, note.as_str())
    });
    let warnings: Vec<Warning> = notes.chain(c.report.warnings.iter().cloned()).collect();
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    out
}

/// The sessions there are to count from, and the problems finding them.
#[derive(Default)]
pub struct Found {
    pub sessions: Vec<Session>,
    pub notes: Vec<String>,
    /// How many of the first notes are about `accounts.conf`.
    pub config_notes: usize,
}

/// Every session of every tool, without prompts.
pub fn sessions_now() -> Found {
    let (extras, mut notes) = accounts::load();
    let config_notes = notes.len();
    let sessions = super::collect(&extras, &mut notes, false);
    Found {
        sessions,
        notes,
        config_notes,
    }
}

// -------------------------------------------------------------- start and stop

/// Which running job `job stop` means.
fn to_stop<'a>(jobs: &'a [Job], name: Option<&str>, cwd: &str) -> Result<&'a Job, String> {
    if let Some(name) = name {
        return match find(jobs, name) {
            Some(job) if job.running() => Ok(job),
            Some(job) => Err(format!("Job \"{}\" is not running.", job.name)),
            None => Err(format!("No running job named \"{name}\".")),
        };
    }
    let running: Vec<&Job> = jobs.iter().filter(|j| j.running()).collect();
    match running.as_slice() {
        [] => Err("No running job: there is a stop without a start.".to_string()),
        [only] => Ok(only),
        several => {
            // This folder itself, else the closest one holding it.
            let holding: Vec<(&Job, usize)> = several
                .iter()
                .filter_map(|&j| {
                    let folder = paths::normalize(j.folder.as_ref());
                    paths::is_within(cwd, &folder).then_some((j, folder.len()))
                })
                .collect();
            let closest = holding.iter().map(|h| h.1).max();
            let here: Vec<&Job> = holding
                .iter()
                .filter(|h| Some(h.1) == closest)
                .map(|h| h.0)
                .collect();
            match here.as_slice() {
                [only] => Ok(only),
                _ => {
                    let names: Vec<String> = several
                        .iter()
                        .map(|j| format!("\"{}\"", printable(&j.name)))
                        .collect();
                    Err(format!(
                        "Several jobs are running: {}. Give the name: ai-stat job stop \"NAME\"",
                        names.join(", ")
                    ))
                }
            }
        }
    }
}

/// Check a start against what is there. Returns the name to record.
fn may_start(jobs: &[Job], name: &str, folder: &str) -> Result<String, String> {
    let Some(job) = find(jobs, name) else {
        return Ok(name.to_string());
    };
    if job.running() {
        return Err(format!("Job \"{}\" is already running.", job.name));
    }
    if paths::normalize(job.folder.as_ref()) != paths::normalize(folder.as_ref()) {
        return Err(format!(
            "Job \"{}\" belongs to the folder {}. Run this there or give that folder, \
             or use another name.",
            job.name,
            paths::tilde(&job.folder)
        ));
    }
    Ok(job.name.clone())
}

fn missed_readings(readings: &[Value]) -> &'static str {
    if readings.iter().any(|r| r.get("unavailable").is_some()) {
        "\nSome limit readings were not available."
    } else {
        ""
    }
}

fn start(
    file: &Path,
    cwd: &Path,
    name: &str,
    folder: Option<&str>,
    allowance: Option<u64>,
) -> Result<String, String> {
    let at = Timestamp::now();
    let folder = paths::resolve(cwd, Path::new(folder.unwrap_or(".")));
    if !folder.is_dir() {
        return Err(format!("Not a folder: {}", folder.display()));
    }
    let folder = folder.to_string_lossy().into_owned();
    may_start(&load(file), name, &folder)?;
    let readings = limits::snapshot();
    // Asking takes a few seconds, so look again before writing.
    let jobs = load(file);
    let name = may_start(&jobs, name, &folder)?;
    let mut record = json!({"event": "start", "name": name, "at": time::iso(at),
        "folder": folder, "limits": readings});
    if let Some(allowance) = allowance {
        record["allowance"] = json!(allowance);
    }
    append(file, &record).map_err(|e| format!("Could not start the job: {e}"))?;

    let before = find(&jobs, &name);
    let mut out = format!(
        "Started job \"{}\" in {} (stretch {}).",
        printable(&name),
        printable(&paths::tilde(&folder)),
        before.map_or(0, |j| j.stretches.len()) + 1
    );
    if let Some(allowance) = allowance.or_else(|| before.and_then(|j| j.allowance)) {
        out.push_str(&format!(
            "\nAllowance: {} output tokens (not enforced).",
            human(allowance)
        ));
    }
    out.push_str(missed_readings(&readings));
    Ok(out)
}

fn stop(file: &Path, cwd: &Path, name: Option<&str>) -> Result<String, String> {
    let at = Timestamp::now();
    let cwd = paths::normalize(cwd);
    let name = to_stop(&load(file), name, &cwd)?.name.clone();
    let readings = limits::snapshot();
    let sessions = sessions_now().sessions;
    let jobs = load(file);
    let job = to_stop(&jobs, Some(&name), &cwd)?;
    // Counted as `jobs` does, so that a helper log removed before this stop is
    // not stored a second time. The running stretch is the last one.
    let used = stretch_usage(job, &sessions, at, &mut HashSet::new(), &mut HashSet::new())
        .pop()
        .unwrap_or_default();
    let record = json!({"event": "stop", "name": name, "at": time::iso(at), "limits": readings,
        "usage": used.iter().map(Used::to_json).collect::<Vec<_>>(), "forksApart": true,
        "asOf": Stamp::current().as_of, "source": Stamp::current().source,
        STAMP: COUNTING_RULES});
    append(file, &record).map_err(|e| format!("Could not stop the job: {e}"))?;
    let shown = printable(&name);
    Ok(format!(
        "Stopped job \"{shown}\" (stretch {}). See it with: ai-stat jobs \"{shown}\"{}",
        job.stretches.len(),
        missed_readings(&readings)
    ))
}

/// Run `ai-stat job start|stop`. Returns the exit code.
pub fn run(action: &JobAction) -> u8 {
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("Cannot read the current directory: {e}");
            return 1;
        }
    };
    let file = paths::job_log_file();
    let done = match action {
        JobAction::Start {
            name,
            folder,
            allowance,
        } => start(&file, &cwd, name, folder.as_deref(), *allowance),
        JobAction::Stop { name } => stop(&file, &cwd, name.as_deref()),
    };
    match done {
        Ok(text) => {
            util::say(&text);
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;

    fn at(hour: u8, minute: u8) -> Timestamp {
        format!("2026-12-29T{hour:02}:{minute:02}:00Z")
            .parse()
            .unwrap()
    }

    fn event(event: &str, name: &str, hour: u8, extra: Value) -> Value {
        let mut record = json!({"event": event, "name": name, "at": time::iso(at(hour, 0)),
            "folder": "/nowhere/p"});
        for (k, v) in extra.as_object().unwrap() {
            record[k] = v.clone();
        }
        record
    }

    /// A session with one request of `output` tokens at each time.
    fn session(id: &str, parent: Option<&str>, model: &str, at: &[(Timestamp, u64)]) -> Session {
        let mut s = Session::new(Tool::Claude, id.to_string());
        s.cwds = vec!["/nowhere/p".to_string()];
        s.parent = parent.map(str::to_string);
        s.subagent = parent.is_some();
        for &(when, output) in at {
            s.saw(Some(when));
            s.push_event(Event {
                at: Some(when),
                model: Some(model.to_string()),
                tokens: Tokens::split_cache(10, output, 100, 5),
                ..Event::default()
            });
        }
        s.tally();
        s
    }

    fn found(sessions: Vec<Session>) -> Found {
        Found {
            sessions,
            ..Found::default()
        }
    }

    fn two_stretches(allowance: u64) -> Vec<Job> {
        fold(&[
            event("start", "j", 10, json!({ "allowance": allowance })),
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({})),
            event("stop", "j", 11, json!({})),
            event("start", "j", 13, json!({})),
            event("stop", "j", 14, json!({})),
        ])
    }

    #[test]
    fn counts_only_inside_the_stretches_with_helpers_under_their_parent() {
        let jobs = two_stretches(500);
        assert_eq!((jobs.len(), jobs[0].stretches.len()), (1, 2));
        let all = vec![
            session(
                "secret-root",
                None,
                "big",
                &[
                    (at(9, 59), 1000),
                    (at(10, 30), 100),
                    (at(12, 0), 1000),
                    (at(13, 30), 200),
                ],
            ),
            session(
                "secret-root/agent-a",
                Some("secret-root"),
                "small",
                &[(at(10, 40), 20)],
            ),
        ];
        let counted = count(&jobs[0], &found(all), at(20, 0));
        assert_eq!(counted.report.total.output, 320);
        assert_eq!((counted.report.main, counted.report.subagents), (1, 1));
        let root = &counted.breakdown[0];
        assert_eq!((root.tokens.output, root.helpers.len()), (300, 1));
        assert_eq!(root.helpers[0].tokens.output, 20);

        let text = show(&jobs[0], &counted, false);
        assert!(text.contains("2 stretches"), "{text}");
        assert!(text.contains("helper a"), "{text}");
        assert!(
            text.ends_with("Allowance: used 320 of 500 output tokens, under by 180"),
            "{text}"
        );
        let agent = to_agent(&jobs[0], Some(&counted)).to_string();
        for hidden in ["nowhere", "secret", "agent-a", "\"id\"", "Limits"] {
            assert!(!agent.contains(hidden), "{agent}");
        }
        assert!(agent.contains("\"helpers\""), "{agent}");
    }

    #[test]
    fn a_job_ignores_what_a_session_used_in_another_folder() {
        let dir = TempDir::new("job-two-folders");
        let reply = |id: &str, cwd: &str, minute: u8, output: u64| {
            json!({"type": "assistant", "cwd": cwd, "timestamp": time::iso(at(10, minute)),
                "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}})
        };
        dir.lines(
            "projects/-p/s.jsonl",
            &[
                reply("a", "/nowhere/p", 1, 10),
                reply("b", "/nowhere/q", 2, 200),
                reply("c", "/nowhere/p/sub", 3, 5),
            ],
        );
        let mut all = super::super::claude::sessions(dir.path(), false);
        super::super::finish(&mut all);
        let jobs = two_stretches(500);
        let report = count(&jobs[0], &found(all), at(20, 0)).report;
        assert_eq!((report.total.output, report.matched.len()), (15, 1));
    }

    /// Its first stretch was stopped under the old rules, which took the whole
    /// session. What the running one counts, and what its stop stores, follow the
    /// current rules.
    #[test]
    fn a_running_job_counts_new_stretches_under_the_current_rules() {
        let dir = TempDir::new("job-running-rules");
        let reply = |id: &str, hour: u8, cwd: &str, output: u64| {
            json!({"type": "assistant", "cwd": cwd, "timestamp": time::iso(at(hour, 10)),
                "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}})
        };
        let started = at(10, 0).as_millisecond();
        let summary = json!({"type": "cost-state", "sessionId": "s", "startTime": started,
            "totalDuration": at(13, 20).as_millisecond() - started,
            "modelUsage": {"m": {"outputTokens": 260}}});
        dir.lines(
            "projects/-p/s.jsonl",
            &[
                reply("a", 10, "/nowhere/p", 10),
                reply("b", 10, "/nowhere/q", 200),
                reply("c", 13, "/nowhere/p", 20),
                // 30 more than the messages.
                summary,
            ],
        );
        let mut all = super::super::claude::sessions(dir.path(), false);
        super::super::finish(&mut all);
        let whole = json!([{"tool": "Claude", "id": "s", "parent": null, "subagent": false,
            "models": [{"model": "m", "input": 0, "output": 210, "cached": 0, "total": 210}]}]);
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({ "usage": whole })),
            event("start", "j", 13, json!({})),
        ]);
        assert!(jobs[0].older().is_some());

        let none = &mut HashSet::new();
        let running = stretch_usage(&jobs[0], &all, at(14, 0), &mut HashSet::new(), none).pop();
        let running: u64 = running.unwrap().iter().map(Used::total).sum();
        assert_eq!(running, 50, "the old whole figure takes nothing off it");
        // The stored stretch stays as stored until a recount.
        let report = count(&jobs[0], &found(all), at(14, 0)).report;
        assert_eq!(report.total.output, 260);
    }

    #[test]
    fn allowance_over_and_under() {
        assert_eq!(
            allowance_line(500_000, 320_000),
            "Allowance: used 320k of 500k output tokens, under by 180k"
        );
        assert_eq!(
            allowance_line(500_000, 620_000),
            "Allowance: used 620k of 500k output tokens, over by 120k"
        );
        assert_eq!(allowance_json(10, 12)["over"], 2);
    }

    #[test]
    fn a_later_allowance_replaces_the_earlier_one() {
        let jobs = fold(&[
            event("start", "j", 10, json!({"allowance": 5})),
            event("stop", "j", 11, json!({})),
            event("start", "j", 12, json!({"allowance": 9})),
        ]);
        assert_eq!(jobs[0].allowance, Some(9));
        assert!(jobs[0].running());
    }

    #[test]
    fn stored_usage_survives_cleared_logs() {
        let used = used_between(
            &[session("s", None, "m", &[(at(10, 30), 100)])],
            &paths::normalize("/nowhere/p".as_ref()),
            (at(10, 0), at(11, 0)),
            &mut HashSet::new(),
        );
        let stored: Vec<Value> = used.iter().map(Used::to_json).collect();
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({ "usage": stored })),
        ]);
        let counted = count(&jobs[0], &Found::default(), at(20, 0));
        assert_eq!(counted.report.total, Tokens::split_cache(10, 100, 100, 5));
    }

    #[test]
    fn usage_without_a_time_is_not_guessed_into_a_job() {
        let mut whole = session("s", None, "m", &[(at(10, 30), 100)]);
        whole.events[0].at = None;
        whole.saw(Some(at(8, 0)));
        let jobs = two_stretches(1);
        let counted = count(&jobs[0], &found(vec![whole]), at(20, 0));
        assert_eq!(counted.report.total.output, 0);
        assert!(counted.report.warnings[0].text.contains("may be missing"));
    }

    /// A helper works in the first stretch. The main session's summary, written
    /// in the second, includes it.
    #[test]
    fn a_removed_helper_log_is_not_counted_again_from_the_summary() {
        let dir = TempDir::new("job-helper-removed");
        let reply = |id: &str, hour: u8, output: u64| {
            json!({"type": "assistant", "cwd": "/nowhere/p",
                "timestamp": time::iso(at(hour, 10)), "message": {"id": id, "model": "m",
                "usage": {"output_tokens": output}}})
        };
        let started = at(10, 0).as_millisecond();
        let summary = json!({"type": "cost-state", "sessionId": "s", "startTime": started,
            "totalDuration": at(13, 20).as_millisecond() - started,
            "modelUsage": {"m": {"outputTokens": 50}}});
        dir.lines("projects/-p/s.jsonl", &[reply("a", 13, 10), summary]);
        let helper = "projects/-p/s/subagents/agent-h.jsonl";
        let logs = |with_helper: bool| {
            if with_helper {
                dir.lines(helper, &[reply("h", 10, 30)]);
            } else {
                let _ = std::fs::remove_file(dir.path().join(helper));
            }
            let mut all = super::super::claude::sessions(dir.path(), false);
            super::super::finish(&mut all);
            all
        };
        let records = |first: &Value, second: &Value| {
            fold(&[
                event("start", "j", 10, json!({})),
                event("stop", "j", 11, json!({ "usage": first })),
                event("start", "j", 13, json!({})),
                event("stop", "j", 14, json!({ "usage": second })),
            ])
        };
        // What `job stop` stores for the last stretch.
        let stop = |job: &Job, sessions: &[Session], hour: u8| {
            let none = &mut HashSet::new();
            let used = stretch_usage(job, sessions, at(hour, 0), &mut HashSet::new(), none).pop();
            Value::from(used.unwrap().iter().map(Used::to_json).collect::<Vec<_>>())
        };
        let total = |job: &Job, sessions: Vec<Session>| {
            count(job, &found(sessions), at(20, 0)).report.total.output
        };

        let open = fold(&[event("start", "j", 10, json!({}))]);
        let first = stop(&open[0], &logs(true), 11);
        // The second stretch running, the first stopped.
        let running = fold(&[
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({ "usage": &first })),
            event("start", "j", 13, json!({})),
        ]);
        let second = stop(&running[0], &logs(true), 14);
        let job = &records(&first, &second)[0];
        assert_eq!(total(job, logs(true)), 50);
        assert_eq!(total(job, logs(false)), 50);

        // Removed between the two stops.
        let second = stop(&running[0], &logs(false), 14);
        assert_eq!(total(&records(&first, &second)[0], logs(false)), 50);

        // As 0.1.6 stored it: messages only, without the summary.
        let old = json!([{"tool": "Claude", "id": "s", "parent": null, "subagent": false,
            "models": [{"model": "m", "input": 0, "output": 10, "cached": 0, "total": 10}]}]);
        let job = &records(&first, &old)[0];
        assert_eq!(total(job, logs(true)), 50);
        assert_eq!(total(job, logs(false)), 50);
    }

    /// Logs of `a` (10, 25 more only in its first summary, then 7) and its fork
    /// `b`, which copied the first turn and did 2 of its own. `cut` leaves only
    /// the copied turn in `b`.
    fn fork_logs(dir: &TempDir, parent: bool, cut: bool) -> Vec<Session> {
        let ask = |uuid: &str, up: &str, minute: u8| {
            json!({"type": "user", "uuid": uuid, "parentUuid": up, "cwd": "/nowhere/p",
                "timestamp": time::iso(at(10, minute)), "message": {"content": "go on"}})
        };
        let answer = |uuid: &str, up: &str, minute: u8, output: u64| {
            json!({"type": "assistant", "uuid": uuid, "parentUuid": up, "cwd": "/nowhere/p",
                "timestamp": time::iso(at(10, minute)), "requestId": uuid,
                "message": {"id": uuid, "model": "m", "usage": {"output_tokens": output}}})
        };
        let summary = |sid: &str, output: u64| {
            json!({"type": "cost-state", "sessionId": sid,
                "modelUsage": {"m": {"outputTokens": output}}})
        };
        let first = [ask("u1", "", 1), answer("a1", "u1", 3, 10)];
        let mut lines = first.to_vec();
        lines.push(summary("a", 35));
        lines.extend([ask("u2", "a1", 20), answer("a2", "u2", 21, 7)]);
        lines.push(summary("a", 42));
        if parent {
            dir.lines("projects/-p/a.jsonl", &lines);
        } else {
            let _ = std::fs::remove_file(dir.path().join("projects/-p/a.jsonl"));
        }
        let mut lines = vec![json!({"type": "derived-from", "v": 1, "sessionId": "b",
            "sessions": [{"type": "claude_code_session", "id": "a", "via": "fork"}]})];
        lines.extend(first);
        if !cut {
            lines.extend([ask("u3", "a1", 30), answer("b1", "u3", 31, 2)]);
            lines.push(summary("b", 37));
        }
        dir.lines("projects/-p/b.jsonl", &lines);
        let mut all = super::super::claude::sessions(dir.path(), false);
        super::super::finish(&mut all);
        all
    }

    fn output_of(job: &Job, sessions: Vec<Session>) -> (u64, Vec<String>) {
        let report = count(job, &found(sessions), at(20, 0)).report;
        let warnings = report.warnings.into_iter().map(|w| w.text).collect();
        (report.total.output, warnings)
    }

    #[test]
    fn a_stopped_fork_is_not_counted_again_when_its_parents_log_goes() {
        let dir = TempDir::new("job-fork-parent-gone");
        let open = fold(&[event("start", "j", 10, json!({}))]);
        let none = &mut HashSet::new();
        let all = fork_logs(&dir, true, false);
        let used = stretch_usage(&open[0], &all, at(11, 0), &mut HashSet::new(), none).pop();
        let stored: Vec<Value> = used.unwrap().iter().map(Used::to_json).collect();
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event(
                "stop",
                "j",
                11,
                json!({"usage": stored, "forksApart": true}),
            ),
        ]);
        assert_eq!(output_of(&jobs[0], all).0, 44);
        assert_eq!(output_of(&jobs[0], fork_logs(&dir, false, false)).0, 44);
    }

    /// A job stopped by a version that did not tell forks apart.
    #[test]
    fn an_older_stored_fork_figure_stays_while_the_log_holds_less() {
        let dir = TempDir::new("job-fork-cut");
        let row = |id: &str, output: u64| {
            json!({"tool": "Claude", "id": id, "parent": null, "subagent": false,
                "models": [{"model": "m", "input": 0, "output": output, "cached": 0,
                    "total": output}]})
        };
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event(
                "stop",
                "j",
                11,
                json!({"usage": [row("a", 42), row("b", 20)]}),
            ),
        ]);
        // The whole log replaces the old figure.
        let (total, warnings) = output_of(&jobs[0], fork_logs(&dir, true, false));
        assert_eq!(total, 44, "{warnings:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
        let (total, warnings) = output_of(&jobs[0], fork_logs(&dir, true, true));
        assert_eq!(total, 62);
        assert!(
            warnings.iter().any(|w| w.contains("no longer holds")),
            "{warnings:?}"
        );
    }

    /// A session and its fork share a request. Whichever ends first owns it, so
    /// the owner changes when the original is continued after the stop.
    #[test]
    fn usage_that_changes_owner_after_the_stop_counts_once() {
        let request = |when: Timestamp, key: &str, output: u64| Event {
            at: Some(when),
            model: Some("m".to_string()),
            tokens: Tokens::new(0, output, 0),
            key: Some(key.to_string()),
            ..Event::default()
        };
        let logs = |continued: bool| {
            let make = |id: &str, events: Vec<Event>| {
                let mut s = session(id, None, "m", &[]);
                for event in events {
                    s.saw(event.at);
                    s.push_event(event);
                }
                s.tally();
                s
            };
            let shared = || request(at(10, 0), "shared", 100);
            let mut original = vec![shared()];
            if continued {
                original.push(request(at(12, 0), "later", 1));
            }
            let fork = vec![shared(), request(at(10, 20), "own", 10)];
            let mut all = vec![make("original", original), make("fork", fork)];
            super::super::dedupe::dedupe(&mut all);
            all
        };
        let folder = paths::normalize("/nowhere/p".as_ref());
        let used = used_between(
            &logs(false),
            &folder,
            (at(10, 0), at(11, 0)),
            &mut HashSet::new(),
        );
        assert_eq!((used[0].id.as_str(), used[0].total()), ("original", 100));
        let stored: Vec<Value> = used.iter().map(Used::to_json).collect();
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({ "usage": stored })),
        ]);
        let counted = count(&jobs[0], &found(logs(true)), at(20, 0));
        assert_eq!(counted.report.total.output, 110);
    }

    #[test]
    fn job_notes_keep_their_agent_codes() {
        let jobs = two_stretches(1);
        let found = Found {
            notes: vec!["bad line".to_string(), "no logs".to_string()],
            config_notes: 1,
            ..Found::default()
        };
        let agent = to_agent(&jobs[0], Some(&count(&jobs[0], &found, at(20, 0))));
        assert_eq!(agent["warnings"][0]["code"], "config");
        assert_eq!(agent["warnings"][1]["code"], "sessions_missing");
    }

    #[test]
    fn job_reports_carry_the_session_notes() {
        let jobs = two_stretches(500);
        let mut open = session("open", None, "m", &[(at(10, 30), 100)]);
        open.no_summary = true;
        open.fork_problem = Some(super::super::model::ForkProblem::MissingParent);
        for e in &mut open.events {
            e.tokens.estimated = true;
        }
        open.tally();
        let mut idle = session("idle", None, "m", &[]);
        idle.empty = true;
        idle.saw(Some(at(10, 40)));
        // Between the two stretches, so not part of the job.
        let mut between = session("between", None, "m", &[]);
        between.empty = true;
        between.saw(Some(at(12, 0)));

        let counted = count(&jobs[0], &found(vec![open, idle, between]), at(20, 0));
        assert_eq!(counted.report.total.output, 100);
        let text = show(&jobs[0], &counted, false);
        assert!(text.contains("1 session had no output"), "{text}");
        assert!(text.contains(report::UNFINISHED_NOTE), "{text}");
        assert!(text.contains("used 100* of 500"), "{text}");
        let agent = to_agent(&jobs[0], Some(&counted));
        assert_eq!(agent["noOutputSessions"], 1);
        assert_eq!(agent["noEndSummarySessions"], 1);
        assert_eq!(agent["estimated"], true);
        assert_eq!(agent["totals"][0]["estimated"], true);
        assert_eq!(agent["warnings"][0]["code"], "possible_double_count");
        let full = to_json(&jobs[0], Some(&counted));
        assert_eq!(full["total"]["estimated"], true);

        let plain = session("done", None, "m", &[(at(10, 30), 100)]);
        let counted = count(&jobs[0], &found(vec![plain]), at(20, 0));
        let text = show(&jobs[0], &counted, false);
        assert!(
            !text.contains("session had") && !text.contains('*'),
            "{text}"
        );
        let agent = to_agent(&jobs[0], Some(&counted));
        assert!(agent.get("estimated").is_none());
        assert!(agent.get("noOutputSessions").is_none());
        assert!(agent.get("noEndSummarySessions").is_none());
        assert!(agent.get("warnings").is_none());
    }

    #[test]
    fn an_empty_session_with_only_a_start_is_not_part_of_a_later_job() {
        let jobs = two_stretches(1);
        let mut old = session("old", None, "m", &[]);
        old.empty = true;
        old.start = Some(at(8, 0));
        let counted = count(&jobs[0], &found(vec![old]), at(20, 0));
        assert!(counted.report.empty.is_empty());
    }

    #[test]
    fn a_stored_summary_count_means_there_was_a_summary() {
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event(
                "stop",
                "j",
                11,
                json!({"usage": [{"tool": "Claude", "id": "s", "parent": null,
                    "subagent": false, "fromSessionSummary": Tokens::new(0, 40, 0),
                    "models": [{"model": "m", "input": 0, "output": 50, "cached": 500,
                    "total": 550}]}]}),
            ),
        ]);
        // What a truncated log still holds.
        let mut left = session("s", None, "m", &[(at(10, 30), 1)]);
        left.no_summary = true;
        let counted = count(&jobs[0], &found(vec![left]), at(20, 0));
        assert_eq!(counted.report.total.output, 50);
        assert_eq!(report::no_summary(&counted.report), 0);
    }

    /// Output costs 100 times what cache reads do, so taking dollars off by
    /// share of tokens would leave most of the lost helper's cost in.
    #[test]
    fn a_removed_output_heavy_helpers_dollars_are_not_counted_twice() {
        let dir = TempDir::new("job-helper-dollars");
        let reply = |id: &str, hour: u8, output: u64, read: u64| {
            json!({"type": "assistant", "cwd": "/nowhere/p",
                "timestamp": time::iso(at(hour, 10)), "message": {"id": id,
                "model": "claude-opus-5-6",
                "usage": {"output_tokens": output, "cache_read_input_tokens": read}}})
        };
        let started = at(10, 0).as_millisecond();
        let summary = json!({"type": "cost-state", "sessionId": "s", "startTime": started,
            "totalDuration": at(13, 20).as_millisecond() - started,
            "modelUsage": {"claude-opus-5-6": {"outputTokens": 100_000,
                "cacheReadInputTokens": 10_000_000, "costUSD": 4.0}}});
        dir.lines(
            "projects/-p/s.jsonl",
            &[reply("a", 13, 50_000, 10_000_000), summary],
        );
        let helper = "projects/-p/s/subagents/agent-h.jsonl";
        dir.lines(helper, &[reply("h", 10, 50_000, 0)]);
        let logs = || {
            let mut all = super::super::claude::sessions(dir.path(), false);
            super::super::finish(&mut all);
            all
        };
        let open = fold(&[event("start", "j", 10, json!({}))]);
        let none = &mut HashSet::new();
        let used = stretch_usage(&open[0], &logs(), at(11, 0), &mut HashSet::new(), none).pop();
        let stored: Vec<Value> = used.unwrap().iter().map(Used::to_json).collect();
        let jobs = fold(&[
            event("start", "j", 10, json!({})),
            event("stop", "j", 11, json!({ "usage": stored })),
            event("start", "j", 13, json!({})),
        ]);
        let total = || {
            let counted = count(&jobs[0], &found(logs()), at(14, 0));
            (counted.report.total.output, counted.costs().total().total())
        };
        let four = 4 * prices::TICKS_PER_USD;
        assert_eq!(total(), (100_000, four));
        std::fs::remove_file(dir.path().join(helper)).unwrap();
        assert_eq!(total(), (100_000, four));
    }

    #[test]
    fn stored_costs_keep_their_price_date() {
        let row = |id: &str| {
            json!([{"tool": "Claude", "id": id, "parent": null, "subagent": false,
                "models": [{"model": "m", "input": 0, "output": 1, "cached": 0, "total": 1,
                    "cost": {"table": 20_000_000_000u64, "fromTable": true}}]}])
        };
        let dates = |first: Value, second: Value| {
            let jobs = fold(&[
                event("start", "j", 10, json!({})),
                event("stop", "j", 11, first),
                event("start", "j", 13, json!({})),
                event("stop", "j", 14, second),
            ]);
            count(&jobs[0], &Found::default(), at(20, 0)).costs()
        };
        let old = json!({"usage": row("a"), "asOf": "2026-01-02", "source": "refreshed"});
        let new = json!({"usage": row("b"), "asOf": "2026-03-04", "source": "built-in"});

        let one = dates(old.clone(), json!({}));
        assert_eq!(
            (one.as_of.as_str(), one.price_source.as_str()),
            ("2026-01-02", "refreshed")
        );
        assert_eq!(one.to_json()["pricesAsOf"], "2026-01-02");

        let mixed = dates(old, new);
        assert_eq!(mixed.as_of, "mixed");
        assert_eq!(mixed.price_source, "built-in+refreshed");
        assert!(mixed
            .title()
            .contains("mixed dates: 2026-01-02, 2026-03-04"));
        assert_eq!(
            mixed.to_json()["priceDates"],
            json!(["2026-01-02", "2026-03-04"])
        );
        // A grouped entry says which dates "mixed" stands for.
        let entry = crate::sessions::groups::by_model(&[], &mixed).remove(0);
        assert_eq!(entry["pricesAsOf"], "mixed");
        assert_eq!(entry["priceDates"], mixed.to_json()["priceDates"]);
        let listed = list(&two_stretches(1), std::slice::from_ref(&mixed));
        assert!(
            listed.contains("Prices as of") && listed.contains("mixed"),
            "{listed}"
        );

        // Stored by 0.1.9: with a cost, but not the date of its prices.
        let undated = dates(json!({"usage": row("a")}), json!({}));
        assert_eq!(undated.as_of, "unknown");
    }

    #[test]
    fn every_minimum_cost_in_the_list_is_explained() {
        let mut open = session("open", None, "claude-opus-5-6", &[(at(10, 30), 100)]);
        for e in &mut open.events {
            e.tokens.estimated = true;
        }
        open.tally();
        let jobs = two_stretches(1);
        let costs = count(&jobs[0], &found(vec![open]), at(20, 0)).costs();
        let text = list(&jobs, &[costs]);
        assert!(
            text.contains('*') && text.ends_with(report::UNFINISHED_NOTE),
            "{text}"
        );
    }

    #[test]
    fn choosing_what_to_stop_and_start() {
        let jobs = fold(&[
            event("start", "a", 10, json!({})),
            event("start", "b", 10, json!({"folder": "/nowhere/q"})),
            event("start", "c", 10, json!({})),
            event("stop", "c", 11, json!({})),
        ]);
        let folder = |name: &str| paths::normalize(name.as_ref());
        let chosen = to_stop(&jobs, None, &folder("/nowhere/q/sub"));
        assert_eq!(chosen.ok().map(|j| j.name.as_str()), Some("b"));
        let error = |result: Result<&Job, String>| result.err().unwrap();
        assert!(error(to_stop(&jobs, None, &folder("/else"))).contains("Give the name"));
        assert!(error(to_stop(&jobs, Some("c"), "")).contains("not running"));
        assert!(error(to_stop(&jobs, Some("zz"), "")).contains("No running job"));
        assert!(error(to_stop(&[], None, "")).contains("stop without a start"));
        assert!(may_start(&jobs, "a", "/nowhere/p")
            .unwrap_err()
            .contains("already running"));
        assert!(may_start(&jobs, "c", "/nowhere/q")
            .unwrap_err()
            .contains("belongs to"));
        assert_eq!(may_start(&jobs, "C", "/nowhere/p").unwrap(), "c");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_job_log_is_not_appended_to_and_a_new_one_is_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new("job-log-link");
        dir.raw("target", "mine");
        let link = dir.path().join("job-log.jsonl");
        symlink(dir.path().join("target"), &link).unwrap();
        let record = event("start", "j", 10, json!({}));
        assert!(append(&link, &record).is_err());
        let target = dir.path().join("target");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "mine");

        let new = dir.path().join("new.jsonl");
        append(&new, &record).unwrap();
        let mode = std::fs::metadata(new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_cut_off_line_does_not_swallow_the_next() {
        let dir = TempDir::new("job-log");
        dir.raw("job-log.jsonl", "{\"event\":");
        let file = dir.path().join("job-log.jsonl");
        append(&file, &event("start", "j", 10, json!({}))).unwrap();
        let mut records = Vec::new();
        logs::for_each_object(&file, |r| records.push(r));
        assert_eq!(fold(&records).len(), 1);
    }
}
