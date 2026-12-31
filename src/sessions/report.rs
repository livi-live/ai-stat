//! Choosing the matching sessions, summing them and printing the result.

use super::model::{Event, ForkProblem, Session, Tokens};
use crate::accounts::Tool;
use crate::agent::{Code, Warning};
use crate::util::{self, human, printable, short_id, snippet, table};
use crate::{paths, time};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub struct Range {
    pub folder: String,
    pub since: Timestamp,
    pub until: Timestamp,
}

/// One table row. Also the shape stored in the job ledger, hence
/// `Deserialize` with defaults for tolerance of older records.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Summary {
    pub tool: String,
    pub model: String,
    pub sessions: u64,
    pub main: u64,
    pub subagents: u64,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub total: u64,
    /// The two parts of `cached`, Claude only.
    #[serde(rename = "cacheRead", skip_serializing_if = "is_zero")]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite", skip_serializing_if = "is_zero")]
    pub cache_write: u64,
    /// Includes a session that did not finish.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Summary {
    pub fn tokens(&self) -> Tokens {
        Tokens {
            input: self.input,
            output: self.output,
            cached: self.cached,
            total: self.total,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            estimated: self.estimated,
        }
    }
}

/// Added to a count that includes a session that did not finish.
pub const UNFINISHED_NOTE: &str = "* Session did not finish (no end summary); count is a minimum.";

/// A token count in a table column. `any` says whether the column has a marked
/// count, so that the unmarked ones stay lined up with it.
pub fn count_cell(t: Tokens, any: bool) -> String {
    let mark = match (t.estimated, any) {
        (true, _) => "*",
        (false, true) => " ",
        (false, false) => "",
    };
    format!("{}{mark}", human(t.total))
}

/// One local calendar day of `--by day`.
#[derive(Debug, Serialize)]
pub struct Day {
    pub date: String,
    pub sessions: u64,
    #[serde(flatten)]
    pub tokens: Tokens,
}

/// One worktree of `--worktrees`.
#[derive(Debug, Serialize)]
pub struct Worktree {
    pub folder: String,
    pub sessions: u64,
    #[serde(flatten)]
    pub tokens: Tokens,
}

pub struct Report {
    pub matched: Vec<Session>,
    /// Sessions that recorded no tokens. In no count or total.
    pub empty: Vec<Session>,
    /// `--list` was given: show the empty sessions one by one too.
    pub listed: bool,
    pub summary: Vec<Summary>,
    pub main: u64,
    pub subagents: u64,
    pub total: Tokens,
    /// The part of `total` from Claude's session summaries.
    pub from_summary: Tokens,
    /// Problems finding settings or account folders.
    pub notes: Vec<String>,
    /// Reasons the totals may be off.
    pub warnings: Vec<Warning>,
    /// Filled in when asked for.
    pub days: Option<Vec<Day>>,
    pub worktrees: Option<Vec<Worktree>>,
    /// Sessions with their helpers under them.
    pub breakdown: Option<Vec<Node>>,
}

/// One session in the parent and helper breakdown.
#[derive(Clone, Debug, Serialize)]
pub struct Node {
    pub tool: &'static str,
    /// Left out of `--agent`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub models: Vec<String>,
    #[serde(flatten)]
    pub tokens: Tokens,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<Node>,
}

/// Which session each session was started by.
pub fn parents(sessions: &[Session]) -> HashMap<(Tool, String), String> {
    sessions
        .iter()
        .filter_map(|s| Some(((s.tool, s.id.clone()), s.parent.clone()?)))
        .collect()
}

/// The sessions of `matched`, each helper (and helper of a helper) listed under
/// the session at the top of its chain. A top session with no usage of its own
/// still gets a line, with zeros.
pub fn tree(matched: &[Session], parents: &HashMap<(Tool, String), String>) -> Vec<Node> {
    let top = |tool: Tool, id: &str| {
        let mut at = id.to_string();
        let mut seen = HashSet::from([at.clone()]);
        while let Some(up) = parents.get(&(tool, at.clone())) {
            if !seen.insert(up.clone()) {
                break;
            }
            at = up.clone();
        }
        at
    };
    let node = |s: &Session| Node {
        tool: s.tool.name(),
        id: Some(s.id.clone()),
        models: s.model_names().into_iter().map(str::to_string).collect(),
        tokens: s.full_totals(),
        helpers: Vec::new(),
    };
    let mut roots: Vec<Node> = Vec::new();
    let mut at: HashMap<(Tool, String), usize> = HashMap::new();
    for s in matched {
        let root = top(s.tool, &s.id);
        let i = *at.entry((s.tool, root.clone())).or_insert_with(|| {
            roots.push(Node {
                tool: s.tool.name(),
                id: Some(root.clone()),
                models: Vec::new(),
                tokens: Tokens::default(),
                helpers: Vec::new(),
            });
            roots.len() - 1
        });
        if root == s.id {
            let helpers = std::mem::take(&mut roots[i].helpers);
            roots[i] = Node { helpers, ..node(s) };
        } else {
            roots[i].helpers.push(node(s));
        }
    }
    roots
}

pub fn without_ids(nodes: &[Node]) -> Vec<Node> {
    nodes
        .iter()
        .map(|n| Node {
            id: None,
            helpers: without_ids(&n.helpers),
            ..n.clone()
        })
        .collect()
}

/// The breakdown as a table: a session per line, its helpers indented below.
pub fn tree_table(nodes: &[Node]) -> String {
    let any = nodes
        .iter()
        .flat_map(|n| std::iter::once(n).chain(&n.helpers))
        .any(|n| n.tokens.estimated);
    let line = |n: &Node, helper: bool| {
        let id = n.id.as_deref().unwrap_or_default();
        let short = short_id(
            id.rsplit('/')
                .next()
                .unwrap_or_default()
                .trim_start_matches("agent-"),
        );
        let models = if n.models.is_empty() {
            "-".to_string()
        } else {
            n.models.join(",")
        };
        vec![
            n.tool.to_string(),
            printable(&if helper {
                format!("  helper {short}")
            } else {
                short
            }),
            printable(&models),
            human(n.tokens.output),
            count_cell(n.tokens, any),
            human(n.tokens.input),
            human(n.tokens.cached),
        ]
    };
    let mut cells = Vec::new();
    for root in nodes {
        cells.push(line(root, false));
        cells.extend(root.helpers.iter().map(|h| line(h, true)));
    }
    table(
        &[
            "Tool", "Session", "Model", "Output", "Total", "Input", "Cached",
        ],
        &cells,
        &[3, 4, 5, 6],
    )
}

/// Is one of the session's working directories inside `folder` (normalized)?
pub fn works_in(s: &Session, folder: &str) -> bool {
    s.cwds
        .iter()
        .any(|c| paths::is_within(&paths::normalize(c.as_ref()), folder))
}

/// The folders a report is limited to.
pub struct Folders {
    /// Normalized.
    roots: Vec<String>,
    /// Whether a recorded folder is inside one, as normalizing reads the disk.
    seen: RefCell<HashMap<String, bool>>,
}

impl Folders {
    pub fn new(roots: Vec<String>) -> Folders {
        Folders {
            roots,
            seen: RefCell::default(),
        }
    }

    fn holds(&self, cwd: &str) -> bool {
        if let Some(&known) = self.seen.borrow().get(cwd) {
            return known;
        }
        let normal = paths::normalize(cwd.as_ref());
        let inside = self.roots.iter().any(|r| paths::is_within(&normal, r));
        self.seen.borrow_mut().insert(cwd.to_string(), inside);
        inside
    }

    /// Whether usage of a session that `matches` counts here.
    pub fn counts(&self, e: &Event) -> bool {
        e.folder.as_deref().is_none_or(|f| self.holds(f))
    }

    /// Whether the session worked here, or has usage recorded here.
    pub fn matches(&self, s: &Session) -> bool {
        s.cwds.iter().any(|c| self.holds(c))
            || s.events
                .iter()
                .chain(&s.inherited)
                .any(|e| e.folder.as_deref().is_some_and(|f| self.holds(f)))
    }
}

/// The sessions of `range.folder`, counting what was used there in the time
/// range.
pub fn build(all: Vec<Session>, range: &Range, notes: Vec<String>) -> Report {
    let folders = Folders::new(vec![paths::normalize(range.folder.as_ref())]);
    build_where(all, range, notes, Some(&folders), |s| folders.matches(s))
}

/// How many sessions of each tool `wanted` picks, as warnings.
pub fn count_by_tool(
    sessions: &[Session],
    wanted: impl Fn(&Session) -> bool,
    what: &str,
) -> Vec<Warning> {
    Tool::ALL
        .into_iter()
        .filter_map(|tool| {
            let n = sessions
                .iter()
                .filter(|s| s.tool == tool && wanted(s))
                .count();
            (n > 0).then(|| {
                let s = if n == 1 { "" } else { "s" };
                Warning::new(
                    Code::IncompleteUsage,
                    format!("{}: {what} ({n} session{s})", tool.name()),
                )
            })
        })
        .collect()
}

/// Warn about forks among `sessions` whose inherited usage could not be told
/// apart.
pub fn fork_warnings<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> Vec<Warning> {
    let problems: Vec<ForkProblem> = sessions
        .into_iter()
        .filter_map(|s| s.fork_problem)
        .collect();
    [
        (
            ForkProblem::MissingParent,
            "the parent session of a fork was not found, so overlap could not be removed; \
             the fork is counted in full",
        ),
        (
            ForkProblem::MissingSummary,
            "no parent summary matches the point where a fork was taken, so inherited usage \
             may be counted twice",
        ),
        (
            ForkProblem::AmbiguousSummary,
            "several parent summaries fit the point where a fork was taken; the latest was \
             used, so the fork's own usage may be low",
        ),
    ]
    .into_iter()
    .filter_map(|(problem, text)| {
        let n = problems.iter().filter(|&&p| p == problem).count();
        let s = if n == 1 { "" } else { "s" };
        (n > 0).then(|| {
            Warning::new(
                Code::PossibleDoubleCount,
                format!("Claude: {text} ({n} fork{s})"),
            )
        })
    })
    .collect()
}

/// The quiet notes on sessions that had no output, inherited usage counted
/// once, and the footnote for marked counts. `rows` is whether a row per
/// session is shown: a fork's own can be a minimum when the total is not.
pub fn session_notes(report: &Report, rows: bool) -> Vec<String> {
    let mut out = Vec::new();
    match report.empty.len() {
        0 => {}
        1 => out.push("1 session had no output (canceled or empty)".to_string()),
        n => out.push(format!("{n} sessions had no output (canceled or empty)")),
    }
    let mut repeated = Tokens::default();
    for e in report.matched.iter().flat_map(|s| &s.repeated) {
        repeated += e.tokens;
    }
    if repeated.total > 0 {
        out.push(format!(
            "Forks: {} inherited tokens are part of a fork's own figure and counted once in totals",
            human(repeated.total)
        ));
    }
    if report.total.estimated || (rows && any_row_marked(report)) {
        out.push(UNFINISHED_NOTE.to_string());
    }
    out
}

fn any_row_marked(report: &Report) -> bool {
    report.matched.iter().any(|s| s.full_totals().estimated)
}

/// How many counted sessions have no end summary.
pub fn no_summary(report: &Report) -> usize {
    report.matched.iter().filter(|s| s.no_summary).count()
}

/// `build` with its own choice of sessions. `folders` also limits which of
/// their usage counts.
pub fn build_where(
    all: Vec<Session>,
    range: &Range,
    notes: Vec<String>,
    folders: Option<&Folders>,
    in_scope: impl Fn(&Session) -> bool,
) -> Report {
    let overlaps = |s: &Session| {
        let (Some(start), Some(end)) = (s.start.or(s.end), s.end.or(s.start)) else {
            return false;
        };
        end >= range.since && start <= range.until
    };
    // A damaged log may have lost its folder or its times, so those still count.
    let mut warnings = count_by_tool(
        &all,
        |s| s.damaged && (s.cwds.is_empty() || in_scope(s)) && (s.start.is_none() || overlaps(s)),
        "a session log is damaged or could not be read in full; totals may be low",
    );

    let mut matched: Vec<Session> = Vec::new();
    let mut empty: Vec<Session> = Vec::new();
    for mut s in all.into_iter().filter(|s| overlaps(s) && in_scope(s)) {
        // Only what was used inside the range, in the report's folders, counts.
        // A total without a time cannot be divided, so it stays.
        let within = |e: &Event| {
            e.at.is_none_or(|at| at >= range.since && at <= range.until)
                && folders.is_none_or(|f| f.counts(e))
        };
        s.inherited.retain(within);
        if !s.events.is_empty() {
            s.events.retain(within);
            s.tally();
        }
        matched.push(s);
    }
    count_inherited_once(&mut matched);
    // A session with no tokens here is in no count or total. Each is judged
    // alone, so a subagent keeps its usage when its parent has none. Only one
    // that never recorded any is reported as empty.
    for s in std::mem::take(&mut matched) {
        if s.full_totals().total > 0 {
            matched.push(s);
        } else if s.empty && !empty.iter().any(|e| (e.tool, &e.id) == (s.tool, &s.id)) {
            empty.push(s);
        }
    }
    matched.sort_by_key(|s| s.start);
    empty.sort_by_key(|s| s.start);

    warnings.extend(count_by_tool(
        &matched,
        |s| s.incomplete,
        "the tool marked its usage incomplete; totals may be low",
    ));
    warnings.extend(count_by_tool(
        &matched,
        |s| s.uncounted,
        "some logged requests, such as compaction, may be missing from the running \
         total used here; totals may be low",
    ));
    warnings.extend(count_by_tool(
        &matched,
        |s| {
            s.events.iter().any(|e| e.at.is_none())
                && (s.start.is_some_and(|t| t < range.since)
                    || s.end.is_some_and(|t| t > range.until))
        },
        "only a total for the whole session is logged, so it is counted whole, \
         including usage outside the time range",
    ));
    warnings.extend(fork_warnings(&matched));

    let mut summary: Vec<Summary> = Vec::new();
    let (mut main, mut subagents, mut total) = (0, 0, Tokens::default());
    let mut from_summary = Tokens::default();
    for s in &matched {
        let primary = s.primary_model();
        for model in s.model_names() {
            let tool = s.tool.name();
            let at = summary
                .iter()
                .position(|r| r.tool == tool && r.model == model)
                .unwrap_or_else(|| {
                    summary.push(Summary {
                        tool: tool.to_string(),
                        model: model.to_string(),
                        ..Summary::default()
                    });
                    summary.len() - 1
                });
            let row = &mut summary[at];
            if let Some((_, t)) = s.models.iter().find(|(m, _)| m == model) {
                row.input = row.input.saturating_add(t.input);
                row.output = row.output.saturating_add(t.output);
                row.cached = row.cached.saturating_add(t.cached);
                row.total = row.total.saturating_add(t.total);
                row.cache_read = row.cache_read.saturating_add(t.cache_read);
                row.cache_write = row.cache_write.saturating_add(t.cache_write);
                row.estimated |= t.estimated;
            }
            // A session using several models is counted once, under the main one.
            if model == primary {
                row.sessions += 1;
                if s.subagent {
                    row.subagents += 1;
                } else {
                    row.main += 1;
                }
            }
        }
        if s.subagent {
            subagents += 1;
        } else {
            main += 1;
        }
        total += s.totals();
        from_summary += s.from_summary;
    }
    summary.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.tool.cmp(&b.tool)));
    Report {
        matched,
        empty,
        listed: false,
        summary,
        main,
        subagents,
        total,
        from_summary,
        notes,
        warnings,
        days: None,
        worktrees: None,
        breakdown: None,
    }
}

/// Add each fork's inherited usage to what it counts, unless a session of the
/// report already counts it: the parent, or a fork before this one. The rest is
/// kept for the fork's own figure.
fn count_inherited_once(sessions: &mut [Session]) {
    let mut counted: HashSet<u64> = sessions
        .iter()
        .flat_map(|s| &s.events)
        .filter_map(|e| e.share)
        .collect();
    // Which of two forks counts it should not depend on the order read.
    let mut forks: Vec<&mut Session> = sessions
        .iter_mut()
        .filter(|s| !s.inherited.is_empty())
        .collect();
    forks.sort_by(|a, b| (a.start, &a.id).cmp(&(b.start, &b.id)));
    for s in forks {
        for e in std::mem::take(&mut s.inherited) {
            if e.share.is_none_or(|id| counted.insert(id)) {
                s.events.push(e);
            } else {
                s.repeated.push(e);
            }
        }
        s.tally();
    }
}

/// The `--by day` row for usage that cannot be put on a day.
pub const UNDATED: &str = "undated";

/// The day for usage without a time: the only day the range covers, else the
/// only day the session's part of the range covers, else none.
fn undated_day(s: &Session, range: &Range) -> Option<String> {
    let one = |from: Timestamp, to: Timestamp| {
        let day = time::date_text(from);
        (day == time::date_text(to)).then_some(day)
    };
    one(range.since, range.until).or_else(|| {
        let (start, end) = (s.start.or(s.end)?, s.end.or(s.start)?);
        one(start.max(range.since), end.min(range.until))
    })
}

/// Tokens per local calendar day. Days are dates, not 24-hour blocks, so a
/// daylight saving change needs no care.
pub fn by_day(matched: &[Session], range: &Range) -> Vec<Day> {
    let mut days: std::collections::BTreeMap<String, (HashSet<usize>, Tokens)> = Default::default();
    for (i, s) in matched.iter().enumerate() {
        let mut add = |at: Option<Timestamp>, tokens: Tokens| {
            let date = at
                .map(time::date_text)
                .or_else(|| undated_day(s, range))
                .unwrap_or_else(|| UNDATED.to_string());
            let day = days.entry(date).or_default();
            day.0.insert(i);
            day.1 += tokens;
        };
        if s.events.is_empty() && s.totals().total > 0 {
            add(None, s.totals());
        }
        for e in &s.events {
            add(e.at, e.tokens);
        }
    }
    days.into_iter()
        .map(|(date, (sessions, tokens))| Day {
            date,
            sessions: sessions.len() as u64,
            tokens,
        })
        .collect()
}

/// A table of tokens with a name and a session count per row.
fn grouped_table(title: &str, rows: impl Iterator<Item = (String, u64, Tokens)>) -> String {
    let rows: Vec<(String, u64, Tokens)> = rows.collect();
    let any = rows.iter().any(|r| r.2.estimated);
    let cells: Vec<Vec<String>> = rows
        .into_iter()
        .map(|(name, sessions, t)| {
            vec![
                printable(&name),
                sessions.to_string(),
                human(t.input),
                human(t.output),
                human(t.cached),
                count_cell(t, any),
            ]
        })
        .collect();
    table(
        &[title, "Sessions", "Input", "Output", "Cached", "Total"],
        &cells,
        &[1, 2, 3, 4, 5],
    )
}

/// "AI sessions · ~/x · all time → Tue Dec 29, 3:30 PM EST · 2 sessions (…)"
pub fn header(range: &Range, sessions: u64, main: u64, subagents: u64) -> String {
    let zone = time::zone_name(range.until);
    let since = if range.since == Timestamp::UNIX_EPOCH {
        "all time".to_string()
    } else if time::zone_name(range.since) == zone {
        time::short_local(range.since)
    } else {
        // The range crosses a daylight saving change: name both zones.
        time::short_with_zone(range.since)
    };
    format!(
        "AI sessions · {} · {since} → {} {zone} · {sessions} session{} ({main} main + {subagents} subagent)",
        printable(&paths::tilde(&range.folder)),
        time::short_local(range.until),
        if sessions == 1 { "" } else { "s" },
    )
}

/// The per-model table with its TOTAL row.
pub fn summary_table(rows: &[Summary], main: u64, subagents: u64, total: Tokens) -> String {
    let line = |tool: &str, model: &str, main: u64, sub: u64, t: Tokens| {
        vec![
            printable(tool),
            printable(model),
            format!("{} ({main}+{sub})", main + sub),
            human(t.input),
            human(t.output),
            human(t.cached),
            count_cell(t, total.estimated),
        ]
    };
    let mut cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| line(&r.tool, &r.model, r.main, r.subagents, r.tokens()))
        .collect();
    cells.push(line("TOTAL", "", main, subagents, total));
    let mut out = table(
        &[
            "Tool",
            "Model",
            "Sessions (main+sub)",
            "Input",
            "Output",
            "Cached",
            "Total",
        ],
        &cells,
        &[2, 3, 4, 5, 6],
    );
    if total.cache_read > 0 || total.cache_write > 0 {
        out.push_str(&format!(
            "\nClaude cached: {} read, {} written",
            human(total.cache_read),
            human(total.cache_write)
        ));
    }
    out
}

/// Says where tokens beyond the messages came from. Not a warning.
pub fn summary_note(from_summary: Tokens) -> Option<String> {
    (from_summary.total > 0).then(|| {
        format!(
            "Includes {} tokens from Claude's session summary that are not in individual messages",
            human(from_summary.total)
        )
    })
}

pub fn render(report: &Report, range: &Range, list: bool) -> String {
    let mut out = vec![header(
        range,
        report.matched.len() as u64,
        report.main,
        report.subagents,
    )];
    out.extend(report.notes.iter().map(|n| format!("!! {}", printable(n))));
    out.extend(
        report
            .warnings
            .iter()
            .map(|w| format!("!! {}", printable(&w.text))),
    );
    out.push(String::new());
    if report.summary.is_empty() {
        let what = if report.empty.is_empty() {
            "sessions found"
        } else {
            "usage recorded"
        };
        out.push(format!("(no {what} for this folder and time range)"));
    } else {
        out.push(summary_table(
            &report.summary,
            report.main,
            report.subagents,
            report.total,
        ));
        out.extend(summary_note(report.from_summary));
    }
    let breakdown = report.breakdown.as_ref().is_some_and(|b| !b.is_empty());
    out.extend(session_notes(report, list || breakdown));
    if let Some(days) = report.days.as_ref().filter(|d| !d.is_empty()) {
        out.push(String::new());
        let rows = days.iter().map(|d| (d.date.clone(), d.sessions, d.tokens));
        out.push(grouped_table("Day (local)", rows));
    }
    if let Some(trees) = report.worktrees.as_ref().filter(|t| !t.is_empty()) {
        out.push(String::new());
        let rows = trees
            .iter()
            .map(|w| (paths::tilde(&w.folder), w.sessions, w.tokens));
        out.push(grouped_table("Worktree", rows));
    }
    if let Some(breakdown) = report.breakdown.as_ref().filter(|b| !b.is_empty()) {
        out.push(String::new());
        out.push(tree_table(breakdown));
    }
    if list && !(report.matched.is_empty() && report.empty.is_empty()) {
        let any = report.total.estimated || any_row_marked(report);
        let cells: Vec<Vec<String>> = all_sessions(report, true)
            .map(|s| list_row(s, any))
            .collect();
        out.push(String::new());
        out.push(table(
            &[
                "Start (local)",
                "Tool",
                "Session",
                "Model(s)",
                "Total",
                "First prompt",
            ],
            &cells,
            &[4],
        ));
    }
    out.join("\n")
}

/// The counted sessions, with the empty ones among them when asked, by start.
fn all_sessions(report: &Report, with_empty: bool) -> impl Iterator<Item = &Session> {
    let empty = report.empty.iter().filter(move |_| with_empty);
    let mut all: Vec<&Session> = report.matched.iter().chain(empty).collect();
    all.sort_by_key(|s| s.start);
    all.into_iter()
}

fn list_row(s: &Session, any_marked: bool) -> Vec<String> {
    let session = if s.subagent {
        let parent = s.parent.as_deref().map_or("?".to_string(), short_id);
        let own = s
            .agent_id
            .as_deref()
            .unwrap_or_else(|| s.id.rsplit('/').next().unwrap_or_default());
        format!("sub of {parent} {}", short_id(own))
    } else {
        format!("main {}", short_id(&s.id))
    };
    vec![
        s.start.map_or("n/a".to_string(), time::list_local),
        s.tool.name().to_string(),
        printable(&session),
        // An empty session used no model.
        if s.empty && s.full_totals().total == 0 {
            "-".to_string()
        } else {
            printable(&s.model_names().join(","))
        },
        match s.full_totals() {
            t if t.total == 0 => "no output".to_string(),
            t => count_cell(t, any_marked),
        },
        printable(&snippet(&s.prompt, 60)),
    ]
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsonReport<'a> {
    pub folder: &'a str,
    pub since: String,
    pub until: String,
    pub since_local: String,
    pub until_local: String,
    pub sessions: usize,
    pub main_sessions: u64,
    pub subagent_sessions: u64,
    /// Sessions that had no output; not part of `sessions`.
    no_output_sessions: usize,
    /// Counted Claude sessions with no end summary.
    no_end_summary_sessions: usize,
    pub summary: &'a [Summary],
    pub total: Tokens,
    /// The part of `total` from Claude's session summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_session_summary: Option<Tokens>,
    session_list: Vec<JsonSession<'a>>,
    notes: Vec<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    days: Option<&'a [Day]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktrees: Option<&'a [Worktree]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    breakdown: Option<&'a [Node]>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSession<'a> {
    tool: &'static str,
    id: &'a str,
    kind: &'static str,
    parent: Option<&'a str>,
    start: Option<String>,
    end: Option<String>,
    cwd: Option<&'a str>,
    models: Vec<&'a str>,
    #[serde(flatten)]
    tokens: Tokens,
    first_prompt: String,
    notes: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    from_session_summary: Option<Tokens>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    no_output: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    no_end_summary: bool,
    /// The part of this session's figure that the totals count under another.
    #[serde(skip_serializing_if = "Option::is_none")]
    counted_elsewhere: Option<Tokens>,
}

fn some_tokens(t: Tokens) -> Option<Tokens> {
    (t.total > 0).then_some(t)
}

/// The result borrows from `report` and `range` (the `'a` lifetime) rather than
/// copying every string, since it is serialized and dropped straight away.
pub fn to_json<'a>(report: &'a Report, range: &'a Range) -> JsonReport<'a> {
    JsonReport {
        folder: &range.folder,
        since: time::iso(range.since),
        until: time::iso(range.until),
        since_local: time::short_with_zone(range.since),
        until_local: time::short_with_zone(range.until),
        sessions: report.matched.len(),
        main_sessions: report.main,
        subagent_sessions: report.subagents,
        no_output_sessions: report.empty.len(),
        no_end_summary_sessions: no_summary(report),
        summary: &report.summary,
        total: report.total,
        from_session_summary: some_tokens(report.from_summary),
        // Empty sessions are listed only with `--list`, so that the list
        // otherwise matches `sessions`.
        session_list: all_sessions(report, report.listed)
            .map(|s| JsonSession {
                tool: s.tool.name(),
                id: &s.id,
                kind: s.kind(),
                parent: s.parent.as_deref(),
                start: s.start.map(time::iso),
                end: s.end.map(time::iso),
                cwd: s.cwds.first().map(String::as_str),
                models: if s.full_totals().total > 0 {
                    s.model_names()
                } else {
                    Vec::new()
                },
                tokens: s.full_totals(),
                first_prompt: util::snippet(&s.prompt, 60),
                notes: &s.notes,
                from_session_summary: some_tokens(s.full_from_summary()),
                no_output: s.full_totals().total == 0,
                no_end_summary: s.no_summary && s.full_totals().total > 0,
                counted_elsewhere: some_tokens(s.repeated.iter().fold(
                    Tokens::default(),
                    |mut sum, e| {
                        sum += e.tokens;
                        sum
                    },
                )),
            })
            .collect(),
        notes: report
            .notes
            .iter()
            .map(String::as_str)
            .chain(report.warnings.iter().map(|w| w.text.as_str()))
            .collect(),
        days: report.days.as_deref(),
        worktrees: report.worktrees.as_deref(),
        breakdown: report.breakdown.as_deref(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn session(tool: Tool, id: &str, cwd: &str, hour: u8, model: &str, output: u64) -> Session {
        let mut s = Session::new(tool, id.to_string());
        s.cwds = vec![cwd.to_string()];
        s.saw(format!("2026-12-29T{hour:02}:00:00Z").parse().ok());
        s.add_model(Some(model), Tokens::new(1000, output, 0));
        s
    }

    #[cfg(unix)]
    #[test]
    fn matches_folder_and_time_and_sums() {
        let range = Range {
            folder: "/nowhere/proj".to_string(),
            since: "2026-12-29T11:00:00Z".parse().unwrap(),
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let mut long = session(
            Tool::Claude,
            "long-session",
            "/nowhere/proj",
            9,
            "opus",
            500,
        );
        long.saw("2026-12-29T11:30:00Z".parse().ok()); // ends inside the range
        let mut sub = session(Tool::Codex, "b", "/nowhere/proj/sub", 12, "gpt", 2_000_000);
        sub.subagent = true;
        sub.parent = Some("long-session".to_string());
        sub.add_model(Some("mini"), Tokens::new(1, 1, 1));
        let report = build(
            vec![
                sub,
                long,
                session(Tool::Grok, "other-folder", "/nowhere/projx", 12, "g", 1),
                session(Tool::Grok, "too-late", "/nowhere/proj", 14, "g", 1),
            ],
            &range,
            Vec::new(),
        );
        assert_eq!(report.matched.len(), 2);
        assert_eq!((report.main, report.subagents), (1, 1));
        assert_eq!(report.total.total, 1500 + 2_001_000 + 3);
        let order: Vec<_> = report
            .summary
            .iter()
            .map(|r| (r.model.as_str(), r.sessions))
            .collect();
        assert_eq!(order, [("gpt", 1), ("opus", 1), ("mini", 0)]);

        let text = render(&report, &range, true);
        assert!(text.starts_with(
            "AI sessions · /nowhere/proj · Tue Dec 29, 6:00 AM → Tue Dec 29, 8:00 AM EST · 2 sessions (1 main + 1 subagent)"
        ), "{text}");
        let summer = Range {
            folder: range.folder.clone(),
            since: "2026-07-01T16:00:00Z".parse().unwrap(),
            until: range.until,
        };
        assert!(
            header(&summer, 0, 0, 0).contains("Wed Jul 1, 12:00 PM EDT → Tue Dec 29, 8:00 AM EST")
        );
        assert!(text.contains("TOTAL"));
        assert!(text.contains("sub of long-ses b"), "{text}");

        let json = serde_json::to_value(to_json(&report, &range)).unwrap();
        assert_eq!(json["sinceLocal"], "Tue Dec 29, 6:00 AM EST");
        assert_eq!(json["sessionList"][0]["firstPrompt"], "");
        assert_eq!(json["sessionList"][0]["total"], 1500);
    }

    /// A session with one request at each of the given instants.
    #[cfg(unix)]
    fn dated(id: &str, at: &[&str]) -> Session {
        let mut s = Session::new(Tool::Claude, id.to_string());
        s.cwds = vec!["/nowhere".to_string()];
        for t in at {
            let at: Option<Timestamp> = t.parse().ok();
            s.saw(at);
            s.push_event(Event {
                at,
                model: Some("m".into()),
                tokens: Tokens::new(1, 0, 0),
                ..Event::default()
            });
        }
        s.tally();
        s
    }

    #[cfg(unix)]
    fn range(since: &str, until: &str) -> Range {
        Range {
            folder: "/nowhere".to_string(),
            since: since.parse().unwrap(),
            until: until.parse().unwrap(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn counts_only_what_falls_in_the_range_and_splits_by_local_day() {
        // Local midnight in the test zone (New York) is 05:00 UTC in winter,
        // 04:00 in summer; March 8 2026 has 23 hours and November 1 has 25.
        let at = [
            "2026-03-08T04:59:00Z",
            "2026-03-08T05:00:00Z",
            "2026-03-09T03:59:00Z",
            "2026-03-09T04:00:00Z",
            "2026-11-02T04:59:00Z",
            "2026-11-02T05:00:00Z",
        ];
        let all = range("2026-01-01T00:00:00Z", "2026-12-31T00:00:00Z");
        let report = build(vec![dated("a", &at)], &all, Vec::new());
        let days: Vec<(String, u64)> = by_day(&report.matched, &all)
            .into_iter()
            .map(|d| (d.date, d.tokens.total))
            .collect();
        let want = [
            ("2026-03-07", 1),
            ("2026-03-08", 2),
            ("2026-03-09", 1),
            ("2026-11-01", 1),
            ("2026-11-02", 1),
        ];
        assert_eq!(days, want.map(|(d, n)| (d.to_string(), n)));

        let one_day = range("2026-03-08T05:00:00Z", "2026-03-09T03:59:59Z");
        let report = build(vec![dated("a", &at)], &one_day, Vec::new());
        assert_eq!(report.total.total, 2);
        assert!(report.warnings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn warns_about_damage_and_totals_that_cannot_be_split() {
        let mut whole = dated("whole", &["2026-12-29T10:00:00Z"]);
        whole.events[0].at = None;
        whole.saw("2026-12-29T14:00:00Z".parse().ok());
        whole.incomplete = true;
        let mut broken = Session::new(Tool::Codex, "broken".into());
        broken.damaged = true;
        let report = build(
            vec![whole, broken],
            &range("2026-12-29T12:00:00Z", "2026-12-29T15:00:00Z"),
            Vec::new(),
        );
        assert_eq!(report.total.total, 1, "counted whole");
        assert_eq!(report.warnings.len(), 3, "{:?}", report.warnings);
        assert!(report
            .warnings
            .iter()
            .all(|w| w.code == Code::IncompleteUsage));
    }

    #[test]
    fn undated_usage_goes_on_a_day_only_when_there_is_one_choice() {
        let span = |since: &str, until: &str| Range {
            folder: "/nowhere".to_string(),
            since: since.parse().unwrap(),
            until: until.parse().unwrap(),
        };
        let mut long = session(Tool::Grok, "g", "/nowhere", 12, "m", 1);
        long.saw("2026-12-27T12:00:00Z".parse().ok());
        let all = span("2026-12-01T00:00:00Z", "2026-12-31T00:00:00Z");
        let days = by_day(std::slice::from_ref(&long), &all);
        assert_eq!(days[0].date, UNDATED);
        let one = span("2026-12-28T05:00:00Z", "2026-12-28T20:00:00Z");
        let days = by_day(std::slice::from_ref(&long), &one);
        assert_eq!(days[0].date, "2026-12-28");
    }

    #[test]
    fn helpers_are_listed_under_the_top_session() {
        let with_parent = |id: &str, parent: Option<&str>, output| {
            let mut s = session(Tool::Codex, id, "/p", 10, "m", output);
            s.parent = parent.map(str::to_string);
            s
        };
        let matched = [
            with_parent("grandchild", Some("child"), 3),
            with_parent("child", Some("root"), 2),
            with_parent("root", None, 1),
            with_parent("orphan", Some("gone"), 4),
        ];
        let nodes = tree(&matched, &parents(&matched));
        assert_eq!(nodes.len(), 2);
        assert_eq!((nodes[0].tokens.output, nodes[0].helpers.len()), (1, 2));
        assert_eq!((nodes[1].tokens.total, nodes[1].helpers.len()), (0, 1));
        let text = tree_table(&nodes);
        assert!(text.contains("  helper grandchi"), "{text}");
        assert!(without_ids(&nodes)[0].helpers[0].id.is_none());
    }

    #[test]
    fn empty_report() {
        let range = Range {
            folder: "/nowhere".to_string(),
            since: Timestamp::UNIX_EPOCH,
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let text = render(&build(Vec::new(), &range, Vec::new()), &range, true);
        assert!(text.contains("all time →"));
        assert!(text.contains("0 sessions (0 main + 0 subagent)"));
        assert!(text.ends_with("(no sessions found for this folder and time range)"));
    }

    fn folder_report(all: Vec<Session>, folder: &str) -> Report {
        let range = Range {
            folder: folder.to_string(),
            since: "2026-12-29T09:00:00Z".parse().unwrap(),
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        build(all, &range, Vec::new())
    }

    #[test]
    fn a_claude_session_that_changes_folder_counts_each_part_where_it_was() {
        use crate::sessions::testing::TempDir;
        use serde_json::json;

        let dir = TempDir::new("claude-two-folders");
        let reply = |id: &str, cwd: &str, minute: u8, output: u64| {
            json!({"type": "assistant", "cwd": cwd,
                "timestamp": format!("2026-12-29T10:{minute:02}:00Z"),
                "message": {"id": id, "model": "m", "usage": {"output_tokens": output}}})
        };
        dir.lines(
            "projects/-p/s.jsonl",
            &[
                // Worked here too, but used nothing.
                json!({"type": "user", "cwd": "/nowhere/idle",
                    "timestamp": "2026-12-29T10:00:00Z", "message": {"content": "hi"}}),
                reply("a", "/nowhere/p", 1, 10),
                reply("b", "/nowhere/q", 3, 20),
                reply("c", "/nowhere/p/sub", 5, 5),
                // 100 more than the messages and the helper's: the last folder's.
                json!({"type": "cost-state", "sessionId": "s",
                    "modelUsage": {"m": {"outputTokens": 142}}}),
            ],
        );
        // No folder of its own: the parent's at the time.
        let mut helper = reply("h", "", 4, 7);
        helper.as_object_mut().unwrap().remove("cwd");
        dir.lines("projects/-p/s/subagents/agent-x.jsonl", &[helper]);
        let load = || {
            let mut all = crate::sessions::claude::sessions(dir.path(), false);
            crate::sessions::finish(&mut all);
            all
        };

        for (folder, output, sessions) in [
            ("/nowhere/p", 115, 1),
            ("/nowhere/p/sub", 105, 1),
            ("/nowhere/q", 27, 2),
            ("/nowhere", 142, 2),
            ("/nowhere/idle", 0, 0),
        ] {
            let report = folder_report(load(), folder);
            assert_eq!(report.total.output, output, "{folder}");
            assert_eq!(report.matched.len(), sessions, "{folder}");
            assert!(report.empty.is_empty(), "{folder}");
        }
    }

    #[test]
    fn a_codex_session_that_changes_folder_counts_each_part_where_it_was() {
        use crate::sessions::testing::TempDir;
        use serde_json::{json, Value};

        let turn = |cwd: &str| json!({"type": "turn_context", "payload": {"cwd": cwd}});
        let total = |output: u64| {
            json!({"type": "event_msg", "timestamp": "2026-12-29T10:01:00Z", "payload":
                {"type": "token_count", "info": {"total_token_usage": {"output_tokens": output}}}})
        };
        let record = |output: u64| {
            json!({"type": "token_usage_record", "timestamp": "2026-12-29T10:01:00Z", "payload":
                {"response_id": format!("r{output}"), "usage": {"output_tokens": output}}})
        };
        // Once from the running total, once from per response records.
        let logs: [[Value; 2]; 2] = [[total(10), total(30)], [record(10), record(20)]];
        for [first, second] in logs {
            let dir = TempDir::new("codex-two-folders");
            dir.lines(
                "sessions/2026/12/29/rollout-x.jsonl",
                &[
                    json!({"type": "session_meta", "timestamp": "2026-12-29T10:00:00Z",
                        "payload": {"id": "cx", "cwd": "/nowhere/p"}}),
                    turn("/nowhere/p"),
                    first,
                    turn("/nowhere/q"),
                    second,
                ],
            );
            for (folder, output) in [("/nowhere/p", 10), ("/nowhere/q", 20)] {
                let mut all = crate::sessions::codex::sessions(dir.path(), false);
                crate::sessions::finish(&mut all);
                let report = folder_report(all, folder);
                assert_eq!(report.total.output, output, "{folder}");
                assert_eq!(report.matched.len(), 1, "{folder}");
            }
        }
    }

    // Documents current behavior, a known limitation: Grok records no folder
    // per turn, so a multi-folder session can't be split.
    #[test]
    fn multi_folder_grok_session_counts_in_full_in_each_folder() {
        use crate::sessions::testing::TempDir;
        use serde_json::json;

        let dir = TempDir::new("grok-multi-folder");
        let meta = |folders: serde_json::Value| {
            dir.lines(
                "agent-host/sessions/s/meta.json",
                &[json!({"sessionId": "s", "workspacePaths": folders,
                    "createdAtMs": "2026-12-29T11:00:00Z"})],
            );
        };
        dir.lines(
            "agent-host/sessions/s/usage.json",
            &[json!({"turns": [
                {"turnId": "t1", "endedAt": "2026-12-29T11:10:00Z", "primaryModelId": "g",
                    "inputTokens": 100, "outputTokens": 10},
                {"turnId": "t2", "endedAt": "2026-12-29T11:20:00Z", "primaryModelId": "g",
                    "inputTokens": 200, "outputTokens": 20}
            ]})],
        );
        let load = || {
            let mut all = crate::sessions::grok::sessions(dir.path(), false);
            crate::sessions::finish(&mut all);
            all
        };

        let full = Tokens::new(300, 30, 0);
        for folder in ["/a", "/b"] {
            let range = Range {
                folder: folder.to_string(),
                since: "2026-12-29T11:00:00Z".parse().unwrap(),
                until: "2026-12-29T13:00:00Z".parse().unwrap(),
            };
            meta(json!(["/a", "/b"]));
            let all = load();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].cwds, ["/a", "/b"]);
            assert_eq!(all[0].totals(), full);

            let report = build(all, &range, Vec::new());
            assert_eq!(report.matched.len(), 1, "{folder}");
            assert_eq!(report.matched[0].id, "s", "{folder}");
            assert_eq!(report.matched[0].totals(), full, "{folder}");
            assert_eq!(report.total, full, "{folder}");

            assert!(
                report.warnings.is_empty(),
                "{folder}: {:?}",
                report.warnings
            );
            assert!(report.notes.is_empty(), "{folder}: {:?}", report.notes);
            assert!(report.matched[0].notes.is_empty(), "{folder}");
            assert!(session_notes(&report, true).is_empty(), "{folder}");

            // The printed report is the same as for a single-folder session.
            meta(json!([folder]));
            let single = build(load(), &range, Vec::new());
            for list in [false, true] {
                assert_eq!(render(&report, &range, list), render(&single, &range, list));
            }
        }
    }
}
