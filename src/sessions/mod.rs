//! `ai-stat sessions` and `ai-stat jobs`: after-the-fact token totals by
//! project folder and time range. Only reads the logs the agent CLIs write.

mod agent;
mod claude;
mod codex;
mod cost;
mod dedupe;
mod demo;
mod fork;
mod grok;
mod groups;
mod ledger;
mod model;
mod recount;
mod report;
mod summary;
mod tracked;

pub use codex::rollouts as codex_rollouts;
pub use demo::{jobs as demo_jobs, sessions as demo};
pub use ledger::jobs;
pub use tracked::run as job;

use crate::accounts::{self, Extra, Tool};
use crate::agent::{Code, Warning};
use crate::cli::SessionsArgs;
use crate::process::{self, Launch};
use crate::{logs, paths, time, util};
use jiff::Timestamp;
use model::{OtherCopy, Session, Tokens};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Add one data folder's sessions to `all`. Account folders may hold copies of
/// each other's logs (or link to the same place): a session read from two
/// folders is kept once, from the copy with more in it, with the summaries of
/// both. `earlier` is where each id is, for one tool.
fn merge(all: &mut Vec<Session>, earlier: &mut HashMap<String, usize>, found: Vec<Session>) {
    let first_new = all.len();
    for mut session in found {
        match earlier.get(&session.id) {
            Some(&i) if i < first_new => {
                if session.totals().total > all[i].totals().total {
                    std::mem::swap(&mut all[i], &mut session);
                }
                let kept = &mut all[i];
                summary::adopt(kept, &session);
                merge_state(kept, &mut session);
                for link in session.fork_links.drain(..) {
                    if !kept.fork_links.contains(&link) {
                        kept.fork_links.push(link);
                    }
                }
                kept.trails.append(&mut session.trails);
                kept.recorded |= session.recorded;
                kept.other_copies.append(&mut session.other_copies);
                kept.other_copies.push(OtherCopy {
                    start: session.start,
                    end: session.end,
                    whole: !session.damaged && !session.incomplete,
                    cwds: session.cwds,
                });
            }
            _ => {
                earlier.insert(session.id.clone(), all.len());
                all.push(session);
            }
        }
    }
}

/// Whether `a` has every message `b` has, and got as far in the conversation.
fn covers(a: &Session, b: &Session) -> bool {
    let keys: HashSet<&str> = a.events.iter().filter_map(|e| e.key.as_deref()).collect();
    let mut wanted = b.events.iter().filter_map(|e| e.key.as_deref());
    wanted.all(|k| keys.contains(k)) && b.last_turn.iter().all(|t| a.turn_ids.contains(t))
}

/// Whether the session finished, going by two copies of it: a finished copy
/// speaks for one that did not only if it got as far.
fn merge_state(kept: &mut Session, other: &mut Session) {
    match (covers(other, kept), covers(kept, other)) {
        (true, true) => kept.unfinished &= other.unfinished,
        (true, false) => {
            kept.unfinished = other.unfinished;
            kept.last_turn = other.last_turn.take();
        }
        (false, true) => {}
        // Each went its own way, so either one's open end is still open.
        (false, false) => kept.unfinished |= other.unfinished,
    }
    kept.turn_ids.extend(other.turn_ids.drain());
}

/// What is done once every folder has been read.
fn finish(all: &mut [Session]) {
    // Forks first lose what they inherited, so that only their own work is left
    // to compare with their summaries.
    let mut forks = fork::prepare(all);
    // Compared with the messages as logged, so before copies are removed.
    summary::reconcile(all);
    // Also before copies are removed: usage counted under another session was
    // still recorded by this one.
    mark(all);
    fork::tag(all, &mut forks);
    // Copies made by forks and subagents count once.
    dedupe::dedupe(all);
    fork::inherit(all, &forks);
}

/// Note the sessions that recorded no tokens, and the Claude sessions that did
/// not finish. Both are judged by session id, over every
/// copy there is of it.
fn mark(all: &mut [Session]) {
    let parents = report::parents(all);
    let mut used: HashSet<(Tool, String)> = HashSet::new();
    let mut unfinished: HashSet<(Tool, String)> = HashSet::new();
    for s in all.iter() {
        if s.tool == Tool::Claude && !s.subagent && s.unfinished {
            unfinished.insert((s.tool, s.id.clone()));
        }
        let mut snapshots = s.snapshots.iter().flat_map(|x| &x.models);
        if !s.events.is_empty() || snapshots.any(|(_, b)| b.iter().any(|&n| n > 0)) {
            // A session whose helpers did the work was not an empty one.
            let mut at = Some(s.id.clone());
            while let Some(id) = at {
                if !used.insert((s.tool, id.clone())) {
                    break;
                }
                at = parents.get(&(s.tool, id)).cloned();
            }
        }
    }
    for s in all {
        let key = (s.tool, s.id.clone());
        let others = std::mem::take(&mut s.other_copies);
        // A damaged or incomplete log may simply have lost its tokens.
        let whole = !s.damaged && !s.incomplete && others.iter().all(|c| c.whole);
        s.empty = whole && !s.recorded && !used.contains(&key);
        // With no tokens to count, every copy says where and when it ran.
        if s.empty && !others.is_empty() {
            for copy in others {
                s.saw(copy.start);
                s.saw(copy.end);
                s.cwds.extend(copy.cwds);
            }
            s.cwds.sort();
            s.cwds.dedup();
        }
        s.no_summary = !s.subagent && unfinished.contains(&key);
        // A helper of a session that did not finish may be cut off too, unless
        // its own note says it finished. One that says it did not is cut off.
        let parent = s.parent.clone().filter(|_| s.subagent);
        let cut_off = match s.finished {
            Some(finished) => !finished,
            None => parent.is_some_and(|p| unfinished.contains(&(s.tool, p))),
        };
        if s.no_summary || cut_off {
            for e in &mut s.events {
                e.tokens.estimated = true;
            }
            s.tally();
        }
    }
}

/// Every session from every data folder of every tool. Problems finding a folder
/// are added to `notes`. First prompts are read only when `prompts` is set.
fn collect(extras: &[Extra], notes: &mut Vec<String>, prompts: bool) -> Vec<Session> {
    let mut all: Vec<Session> = Vec::new();
    for tool in Tool::ALL {
        let read: fn(&Path, bool) -> Vec<Session> = match tool {
            Tool::Claude => claude::sessions,
            Tool::Codex => codex::sessions,
            Tool::Grok => grok::sessions,
        };
        let mut earlier: HashMap<String, usize> = HashMap::new();
        // The same account lookup as the plan limits.
        let selected = match accounts::switched_home(tool) {
            Some(Ok(home)) => Some(PathBuf::from(home)),
            Some(Err(())) => {
                notes.push(format!(
                    "could not ask Omarchy for the selected {} account; its sessions may be missing",
                    tool.name()
                ));
                None
            }
            None => None,
        };
        for home in accounts::session_homes(tool, extras, selected.as_deref()) {
            let found = read(&home, prompts);
            // No path here: `--agent` passes notes on.
            if logs::take_unreadable(&home) {
                notes.push(format!(
                    "a {} log folder could not be read; its sessions may be missing",
                    tool.name()
                ));
            }
            merge(&mut all, &mut earlier, found);
        }
    }
    finish(&mut all);
    all
}

/// The sessions `--id` names, as (tool, id). `wanted` may be a whole id, the
/// start of one, or a Claude subagent's short id.
fn select_id(
    all: &[Session],
    wanted: &str,
    include_children: bool,
) -> Result<HashSet<(Tool, String)>, String> {
    let exact = |s: &&Session| s.id == wanted || s.agent_id.as_deref() == Some(wanted);
    let mut found: Vec<&Session> = all.iter().filter(exact).collect();
    if found.is_empty() {
        found = all.iter().filter(|s| s.id.starts_with(wanted)).collect();
        // The start of a session id also starts its subagents' ids.
        if found.iter().any(|s| !s.id.contains('/')) {
            found.retain(|s| !s.id.contains('/'));
        }
    }
    let ids: HashSet<(Tool, String)> = found.iter().map(|s| (s.tool, s.id.clone())).collect();
    match ids.len() {
        0 => return Err(format!("No session with id \"{wanted}\".")),
        1 => {}
        n => {
            return Err(format!(
                "\"{wanted}\" matches {n} sessions; give more of the id."
            ))
        }
    }
    let mut ids = ids;
    if include_children {
        add_descendants(all, &mut ids);
    }
    Ok(ids)
}

/// Add subagents, and theirs, until there is nothing more to add.
fn add_descendants(all: &[Session], ids: &mut HashSet<(Tool, String)>) {
    loop {
        let more: Vec<(Tool, String)> = all
            .iter()
            .filter(|s| {
                s.parent
                    .as_ref()
                    .is_some_and(|p| ids.contains(&(s.tool, p.clone())))
                    && !ids.contains(&(s.tool, s.id.clone()))
            })
            .map(|s| (s.tool, s.id.clone()))
            .collect();
        if more.is_empty() {
            return;
        }
        ids.extend(more);
    }
}

/// The folders from `git worktree list --porcelain`.
fn parse_worktrees(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(str::to_string)
        .collect()
}

/// Every worktree of the repository holding `folder`. Only lists them.
fn worktrees_of(folder: &Path) -> Result<Vec<String>, String> {
    let program = process::find_program("git").ok_or("--worktrees needs git on PATH")?;
    let launch = Launch {
        program,
        env: Vec::new(),
    };
    let folder = folder.to_string_lossy();
    let args = ["-C", &folder, "worktree", "list", "--porcelain"];
    let out = process::run(&launch, &args, Duration::from_secs(10));
    let trees = parse_worktrees(&out.stdout);
    if !out.success || trees.is_empty() {
        return Err("--worktrees needs a folder inside a git repository".to_string());
    }
    Ok(trees)
}

/// Share the matched sessions' usage out among the worktrees it was recorded
/// in. A worktree may lie inside another, so the longest match wins. A session
/// that worked in several is in each.
fn by_worktree(matched: &[Session], trees: &[String]) -> Vec<report::Worktree> {
    let mut roots: Vec<(String, &String)> = trees
        .iter()
        .map(|t| (paths::normalize(t.as_ref()), t))
        .collect();
    roots.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
    let mut sums: Vec<(u64, Tokens)> = vec![Default::default(); roots.len()];
    for s in matched {
        // Usage with no folder of its own goes to one the session worked in.
        let whole = roots.iter().position(|(n, _)| report::works_in(s, n));
        let mut own: Vec<Option<Tokens>> = vec![None; roots.len()];
        let mut add = |root: Option<usize>, tokens: Tokens| {
            if let Some(i) = root {
                *own[i].get_or_insert_default() += tokens;
            }
        };
        if s.events.is_empty() {
            add(whole, s.totals());
        }
        for e in s.events.iter().filter(|e| e.tokens.total > 0) {
            let root = match &e.folder {
                Some(folder) => {
                    let folder = paths::normalize(folder.as_ref());
                    roots.iter().position(|(n, _)| paths::is_within(&folder, n))
                }
                None => whole,
            };
            add(root, e.tokens);
        }
        for (sum, tokens) in sums.iter_mut().zip(own) {
            if let Some(tokens) = tokens {
                sum.0 += 1;
                sum.1 += tokens;
            }
        }
    }
    let mut out: Vec<report::Worktree> = roots
        .into_iter()
        .zip(sums)
        .filter(|(_, (sessions, _))| *sessions > 0)
        .map(|((_, folder), (sessions, tokens))| report::Worktree {
            folder: folder.clone(),
            sessions,
            tokens,
        })
        .collect();
    out.sort_by_key(|w| std::cmp::Reverse(w.tokens.total));
    out
}

/// Read the time options. `now` is passed in so tests are repeatable.
fn time_range(args: &SessionsArgs, now: Timestamp) -> Result<(Timestamp, Timestamp), String> {
    let mut since = Timestamp::UNIX_EPOCH;
    let mut until = now;
    if args.today {
        since = time::today_start(now).ok_or("Invalid time range")?;
    }
    if let Some(value) = &args.since {
        since = time::parse_when(value, now)?.at;
    }
    if let Some(value) = &args.until {
        let when = time::parse_when(value, now)?;
        until = if when.date_only {
            // "--until 2026-12-29" includes all of that day.
            time::shift_days(when.at, 1)
                .and_then(|next| next.checked_sub(jiff::SignedDuration::from_millis(1)).ok())
                .ok_or("Invalid time range")?
        } else {
            when.at
        };
    }
    if args.save.as_deref() == Some("") {
        return Err("--save needs a job name".to_string());
    }
    if since > until {
        return Err("The start of the time range is after its end".to_string());
    }
    Ok((since, until))
}

/// Run `ai-stat sessions`. Returns the exit code.
pub fn run(args: &SessionsArgs) -> u8 {
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("Cannot read the current directory: {e}");
            return 1;
        }
    };
    let folder = paths::resolve(
        &cwd,
        Path::new(
            args.folder
                .as_deref()
                .filter(|f| !f.is_empty())
                .unwrap_or("."),
        ),
    );
    if !folder.exists() {
        // `--agent` keeps paths out of what an agent reads.
        let named = if args.agent {
            String::new()
        } else {
            format!(": {}", folder.display())
        };
        eprintln!(
            "Note: folder does not exist on this PC{named} (matching by recorded path anyway)"
        );
    }
    let (since, until) = match time_range(args, Timestamp::now()) {
        Ok(range) => range,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };

    let trees = if args.worktrees {
        match worktrees_of(&folder) {
            Ok(trees) => Some(trees),
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        }
    } else {
        None
    };

    let (extras, mut notes) = accounts::load();
    let mut range = report::Range {
        folder: folder.to_string_lossy().into_owned(),
        since,
        until,
    };
    let config_notes = notes.len();
    // Only these two outputs show a session's first prompt.
    let sessions = collect(&extras, &mut notes, args.list || args.json);
    let report = match build(args, &mut range, sessions, notes, trees.as_deref()) {
        Ok(report) => report,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    print(args, &report, &range, config_notes);

    if let Some(name) = &args.save {
        let file = paths::ledger_file();
        // How the sessions were chosen, where a folder and range do not say.
        let selection = if args.id.is_some() {
            Some(serde_json::json!({"id": true, "folder": args.folder.is_some()}))
        } else {
            trees.map(|t| serde_json::json!({ "worktrees": t }))
        };
        if let Err(e) = ledger::save(&file, name, &report, &range, selection) {
            eprintln!("Could not save the job: {e}");
            return 1;
        }
        // The JSON outputs stay one JSON value.
        if !args.json && !args.agent {
            util::say(&format!(
                "\nSaved job \"{name}\" to {}",
                paths::tilde(&file.to_string_lossy())
            ));
        }
    }
    0
}

/// The report of the sessions that `args` asks for.
fn build(
    args: &SessionsArgs,
    range: &mut report::Range,
    sessions: Vec<Session>,
    notes: Vec<String>,
    trees: Option<&[String]>,
) -> Result<report::Report, String> {
    let mut breakdown_of = None;
    let mut report = if let Some(wanted) = &args.id {
        let ids = select_id(&sessions, wanted, args.include_children)?;
        // Without FOLDER the session is found wherever it ran, and the report
        // is headed with its own folder.
        let only = args
            .folder
            .as_ref()
            .map(|_| paths::normalize(range.folder.as_ref()));
        if only.is_none() {
            let root = sessions
                .iter()
                .find(|s| ids.contains(&(s.tool, s.id.clone())));
            if let Some(cwd) = root.and_then(|s| s.cwds.first()) {
                range.folder = cwd.clone();
            }
        }
        if args.include_children {
            // Only links inside the selection, so the chosen session heads it.
            let mut parents = report::parents(&sessions);
            parents.retain(|(tool, _), parent| ids.contains(&(*tool, parent.clone())));
            breakdown_of = Some(parents);
        }
        let folders = only.map(|f| report::Folders::new(vec![f]));
        let folders = folders.as_ref();
        report::build_where(sessions, range, notes, folders, |s| {
            ids.contains(&(s.tool, s.id.clone())) && folders.is_none_or(|f| f.matches(s))
        })
    } else if let Some(trees) = trees {
        let roots = trees.iter().map(|t| paths::normalize(t.as_ref())).collect();
        let folders = report::Folders::new(roots);
        report::build_where(sessions, range, notes, Some(&folders), |s| {
            folders.matches(s)
        })
    } else {
        report::build(sessions, range, notes)
    };
    if args.by_day {
        let days = report::by_day(&report.matched, range);
        if days.iter().any(|d| d.date == report::UNDATED) {
            report.warnings.push(Warning::new(
                Code::IncompleteUsage,
                "some usage has no date; it is shown as \"undated\", not on a day",
            ));
        }
        report.days = Some(days);
    }
    if let Some(parents) = &breakdown_of {
        report.breakdown = Some(report::tree(&report.matched, parents));
    }
    if let Some(trees) = trees {
        report.worktrees = Some(by_worktree(&report.matched, trees));
    }
    report.listed = args.list;
    Ok(report)
}

fn print(args: &SessionsArgs, report: &report::Report, range: &report::Range, config_notes: usize) {
    if args.agent {
        let line = agent::render(report, range, config_notes);
        util::say(&match args.cost {
            true => with_cost(&line, report, false),
            false => line,
        });
    } else if args.json {
        let full = util::json_pretty(&report::to_json(report, range));
        util::say(&match args.cost {
            true => with_cost(&full, report, true),
            false => full,
        });
    } else {
        util::say(&report::render(report, range, args.list));
        if args.cost {
            let costs = cost::Costs::of(&report.matched);
            util::say(&format!("\n{}", costs.render(args.verbose)));
        }
    }
}

/// A JSON object with `cost` added as its last member. Spliced into the text so
/// that the members before it keep their order.
fn with_cost(object: &str, report: &report::Report, pretty: bool) -> String {
    let cost = cost::Costs::of(&report.matched).to_json();
    let head = object.trim_end();
    let head = head.strip_suffix('}').unwrap_or(head).trim_end();
    if pretty {
        let cost = util::json_pretty(&cost).replace('\n', "\n  ");
        format!("{head},\n  \"cost\": {cost}\n}}")
    } else {
        format!("{head},\"cost\":{cost}}}")
    }
}

/// Throw-away log folders for tests.
#[cfg(test)]
pub(crate) mod testing {
    use serde_json::Value;
    use std::path::{Path, PathBuf};

    /// Removed again when it goes out of scope (`Drop`).
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("ai-stat-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn raw(&self, file: &str, content: &str) {
            let file = self.0.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }

        /// Write one JSON value per line.
        pub fn lines(&self, file: &str, values: &[Value]) {
            let text: String = values.iter().map(|v| format!("{v}\n")).collect();
            self.raw(file, &text);
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(since: Option<&str>, until: Option<&str>) -> SessionsArgs {
        SessionsArgs {
            since: since.map(str::to_string),
            until: until.map(str::to_string),
            ..SessionsArgs::default()
        }
    }

    #[test]
    fn ranges() {
        let now: Timestamp = "2026-12-29T21:30:00Z".parse().unwrap();
        let (since, until) = time_range(&args(None, None), now).unwrap();
        assert_eq!((since, until), (Timestamp::UNIX_EPOCH, now));

        let (since, until) =
            time_range(&args(Some("2026-12-01"), Some("2026-12-01")), now).unwrap();
        assert_eq!(time::iso(since), "2026-12-01T05:00:00.000Z");
        assert_eq!(time::iso(until), "2026-12-02T04:59:59.999Z");

        let reversed = time_range(&args(Some("1h"), Some("2h")), now).unwrap_err();
        assert!(reversed.contains("after its end"));

        let today = SessionsArgs {
            today: true,
            ..SessionsArgs::default()
        };
        assert_eq!(
            time::iso(time_range(&today, now).unwrap().0),
            "2026-12-29T05:00:00.000Z"
        );
    }

    fn session(id: &str, parent: Option<&str>, cwd: &str) -> Session {
        let mut s = Session::new(Tool::Claude, id.to_string());
        s.parent = parent.map(str::to_string);
        s.cwds = vec![cwd.to_string()];
        s.add_model(Some("m"), Tokens::new(1, 0, 0));
        s
    }

    #[test]
    fn selects_one_session_and_optionally_its_children() {
        let all = [
            session("abc111", None, "/p"),
            session("abc111/agent-x", Some("abc111"), "/p"),
            session("abc222", None, "/p"),
        ];
        let ids = |wanted: &str, children| {
            let mut ids: Vec<String> = select_id(&all, wanted, children)?
                .into_iter()
                .map(|(_, id)| id)
                .collect();
            ids.sort();
            Ok::<_, String>(ids)
        };
        assert_eq!(ids("abc1", false).unwrap(), ["abc111"]);
        assert_eq!(ids("abc111", true).unwrap(), ["abc111", "abc111/agent-x"]);
        assert!(ids("abc", false).unwrap_err().contains("matches 2"));
        assert!(ids("zzz", false).unwrap_err().contains("No session"));
    }

    #[cfg(unix)]
    #[test]
    fn groups_sessions_by_worktree() {
        let trees = parse_worktrees(
            "worktree /r\nHEAD 1\nbranch refs/heads/main\n\nworktree /r/trees/a\nHEAD 2\n",
        );
        assert_eq!(trees, ["/r", "/r/trees/a"]);
        let matched = [
            session("1", None, "/r/src"),
            session("2", None, "/r/trees/a/src"),
            session("3", None, "/r/trees/a"),
        ];
        let groups = by_worktree(&matched, &trees);
        let got: Vec<(&str, u64)> = groups
            .iter()
            .map(|g| (g.folder.as_str(), g.sessions))
            .collect();
        assert_eq!(got, [("/r/trees/a", 2), ("/r", 1)]);
    }

    #[test]
    fn a_session_that_moves_between_worktrees_is_split_among_them() {
        let trees = ["/r".to_string(), "/r/trees/a".to_string()];
        let mut moved = session("1", None, "/r");
        moved.cwds.push("/r/trees/a".to_string());
        for (folder, input) in [("/r", 1), ("/r/trees/a/src", 2), ("/r/src", 4)] {
            moved.push_event(model::Event {
                tokens: Tokens::new(input, 0, 0),
                folder: Some(folder.to_string()),
                ..model::Event::default()
            });
        }
        moved.tally();
        let groups = by_worktree(&[moved], &trees);
        let got: Vec<(&str, u64, u64)> = groups
            .iter()
            .map(|g| (g.folder.as_str(), g.sessions, g.tokens.total))
            .collect();
        assert_eq!(got, [("/r", 1, 5), ("/r/trees/a", 1, 2)]);
    }

    /// Git prints forward slashes on Windows too. Nothing here needs the folders
    /// to exist, so this runs on every system.
    #[test]
    fn groups_drive_letter_worktrees() {
        let trees = parse_worktrees(
            "worktree C:/repo\nHEAD 1\nbranch refs/heads/main\n\nworktree C:/repo/trees/a\n",
        );
        assert_eq!(trees, ["C:/repo", "C:/repo/trees/a"]);
        let matched = [
            session("1", None, "C:/repo/src"),
            session("2", None, "C:/repo/trees/a/src"),
            session("3", None, "C:/repo-other"),
        ];
        let groups = by_worktree(&matched, &trees);
        let mut got: Vec<(&str, u64)> = groups
            .iter()
            .map(|g| (g.folder.as_str(), g.sessions))
            .collect();
        got.sort_unstable();
        assert_eq!(got, [("C:/repo", 1), ("C:/repo/trees/a", 1)]);
        // On Windows the logs write the same folder with backslashes.
        if cfg!(windows) {
            let native = [session("4", None, r"c:\Repo\trees\A\src")];
            assert_eq!(by_worktree(&native, &trees)[0].folder, "C:/repo/trees/a");
        }
    }

    #[test]
    fn today_counts_only_usage_since_midnight() {
        use serde_json::json;
        let dir = testing::TempDir::new("today");
        let reply = |id: &str, at: &str| {
            json!({"type": "assistant", "cwd": "/p", "timestamp": at, "message": {"id": id,
                "model": "m", "usage": {"input_tokens": 1}}})
        };
        // 04:59 UTC is still the day before in the test zone.
        dir.lines(
            "projects/-p/s.jsonl",
            &[
                reply("a", "2026-12-29T04:59:00Z"),
                reply("b", "2026-12-29T05:00:00Z"),
                reply("c", "2026-12-29T12:00:00Z"),
            ],
        );
        let now: Timestamp = "2026-12-29T21:30:00Z".parse().unwrap();
        let today = SessionsArgs {
            today: true,
            ..SessionsArgs::default()
        };
        let (since, until) = time_range(&today, now).unwrap();
        let range = report::Range {
            folder: "/p".to_string(),
            since,
            until,
        };
        let report = report::build(claude::sessions(dir.path(), false), &range, Vec::new());
        assert_eq!(report.total.total, 2);
    }

    fn whole_day(since: &str) -> report::Range {
        report::Range {
            folder: "/p".to_string(),
            since: since.parse().unwrap(),
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        }
    }

    fn outputs(report: &report::Report, range: &report::Range) -> [serde_json::Value; 2] {
        let brief = serde_json::from_str(&agent::render(report, range, 0)).unwrap();
        let full = serde_json::to_value(report::to_json(report, range)).unwrap();
        [brief, full]
    }

    #[test]
    fn empty_sessions_are_noted_but_not_counted() {
        use serde_json::json;
        let dir = testing::TempDir::new("no-output");
        let prompt = |hour: u8| {
            json!({"type": "user", "cwd": "/p",
                "timestamp": format!("2026-12-29T{hour:02}:00:00Z"),
                "message": {"content": "hello"}})
        };
        let reply = |id: &str, hour: u8| {
            json!({"type": "assistant", "cwd": "/p",
                "timestamp": format!("2026-12-29T{hour:02}:01:00Z"),
                "message": {"id": id, "model": "m", "usage": {"input_tokens": 5}}})
        };
        let write = |name: &str, lines: &[serde_json::Value]| {
            dir.lines(&format!("claude/projects/-p/{name}.jsonl"), lines);
        };
        write("stopped", &[prompt(10)]);
        // Its usage is all outside the range asked for below.
        write("earlier", &[reply("a", 8), prompt(11)]);
        // Only copied usage, counted under `earlier`.
        write("copy", &[reply("a", 8), prompt(11)]);
        write("busy", &[reply("b", 11)]);
        // The helper did the work.
        write("lead", &[prompt(11)]);
        write("lead/subagents/agent-w", &[reply("c", 11)]);
        dir.lines(
            "codex/sessions/2026/12/29/rollout-x.jsonl",
            &[
                json!({"timestamp": "2026-12-29T11:00:00Z", "type": "session_meta",
                "payload": {"id": "cx", "cwd": "/p"}}),
            ],
        );
        dir.raw(
            "grok/agent-host/sessions/gk/meta.json",
            r#"{"workspacePaths": ["/p"], "createdAtMs": "2026-12-29T11:00:00Z"}"#,
        );
        let collected = || {
            let mut all = claude::sessions(&dir.path().join("claude"), false);
            all.extend(codex::sessions(&dir.path().join("codex"), false));
            all.extend(grok::sessions(&dir.path().join("grok"), false));
            finish(&mut all);
            all
        };

        let range = whole_day("2026-12-29T09:00:00Z");
        let mut report = report::build(collected(), &range, Vec::new());
        let empty: Vec<&str> = report.empty.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(empty, ["stopped", "cx", "gk"]);
        assert_eq!((report.matched.len(), report.total.total), (2, 10));

        let text = report::render(&report, &range, false);
        assert!(
            text.contains("3 sessions had no output (canceled or empty)"),
            "{text}"
        );
        assert!(!text.contains("First prompt"), "{text}");
        let [brief, full] = outputs(&report, &range);
        assert_eq!(brief["noOutputSessions"], 3);
        assert_eq!(full["noOutputSessions"], 3);
        assert_eq!(full["sessions"], 2);
        assert_eq!(full["sessionList"].as_array().unwrap().len(), 2);

        report.listed = true;
        let text = report::render(&report, &range, true);
        let marked = text.lines().filter(|l| l.ends_with("no output"));
        assert_eq!(marked.count(), 3, "{text}");
        let [_, full] = outputs(&report, &range);
        let list = full["sessionList"].as_array().unwrap();
        assert_eq!(list.len(), 5);
        assert_eq!(list.iter().filter(|s| s["noOutput"] == true).count(), 3);

        // Nothing but empty sessions.
        let late = whole_day("2026-12-29T09:00:00Z");
        let only = report::build_where(collected(), &late, Vec::new(), None, |s| s.id == "stopped");
        let text = report::render(&only, &late, false);
        assert!(text.contains("(no usage recorded"), "{text}");
        assert!(
            text.contains("1 session had no output (canceled or empty)"),
            "{text}"
        );

        // None at all: no note and no count.
        let none = report::build_where(collected(), &range, Vec::new(), None, |s| s.id == "busy");
        assert!(!report::render(&none, &range, true).contains("no output"));
        let [brief, full] = outputs(&none, &range);
        assert!(brief.get("noOutputSessions").is_none());
        assert_eq!(full["noOutputSessions"], 0);
    }

    /// Two account folders hold a finished session; one copy was then resumed
    /// and cut off before any reply.
    #[test]
    fn a_resumed_copy_cut_off_after_a_prompt_stays_unfinished() {
        use serde_json::json;
        let done = [
            json!({"type": "assistant", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                "uuid": "r", "message": {"id": "1", "model": "m", "usage": {"input_tokens": 5}}}),
            json!({"type": "cost-state", "sessionId": "s",
                "modelUsage": {"m": {"inputTokens": 5}}}),
        ];
        let prompt = json!({"type": "user", "uuid": "u", "parentUuid": "r", "cwd": "/p",
            "timestamp": "2026-12-29T10:05:00Z", "message": {"content": "go on"}});
        let result = json!({"type": "user", "uuid": "t", "parentUuid": "r", "cwd": "/p",
            "timestamp": "2026-12-29T10:05:00Z",
            "message": {"content": [{"type": "tool_result", "content": "ok"}]}});
        for extra in [prompt, result] {
            let resumed = [done[0].clone(), done[1].clone(), extra];
            for homes in [["a", "b"], ["b", "a"]] {
                let dir = testing::TempDir::new("resumed-copy");
                dir.lines("a/projects/-p/s.jsonl", &done);
                dir.lines("b/projects/-p/s.jsonl", &resumed);
                let mut all = Vec::new();
                let mut earlier = HashMap::new();
                for home in homes {
                    let found = claude::sessions(&dir.path().join(home), false);
                    merge(&mut all, &mut earlier, found);
                }
                finish(&mut all);
                assert!(all[0].unfinished && all[0].no_summary, "{homes:?}");
            }
        }
    }

    #[test]
    fn claude_sessions_without_their_own_summary_are_noted() {
        use serde_json::json;
        let dir = testing::TempDir::new("no-summary");
        let reply = |id: &str| {
            json!({"type": "assistant", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                "message": {"id": id, "model": "m", "usage": {"input_tokens": 5}}})
        };
        let summary = |sid: &str| {
            json!({"type": "cost-state", "sessionId": sid,
                "modelUsage": {"m": {"inputTokens": 5}}})
        };
        let write = |name: &str, lines: &[serde_json::Value]| {
            dir.lines(name, lines);
        };
        write("a/projects/-p/done.jsonl", &[reply("1"), summary("done")]);
        write("a/projects/-p/open.jsonl", &[reply("2"), summary("done")]);
        write("a/projects/-p/open/subagents/agent-h.jsonl", &[reply("3")]);
        write(
            "a/projects/-p/idle.jsonl",
            &[json!({"cwd": "/p",
            "type": "user", "timestamp": "2026-12-29T10:00:00Z"})],
        );
        // The longer copy has no summary, the other account folder's has.
        write("a/projects/-p/two.jsonl", &[reply("4"), reply("5")]);
        write("b/projects/-p/two.jsonl", &[reply("4"), summary("two")]);
        // Here the copy that finished has every message.
        write("a/projects/-p/same.jsonl", &[reply("6")]);
        write("b/projects/-p/same.jsonl", &[reply("6"), summary("same")]);
        let mut all = Vec::new();
        let mut earlier = HashMap::new();
        for home in ["a", "b"] {
            let found = claude::sessions(&dir.path().join(home), false);
            merge(&mut all, &mut earlier, found);
        }
        finish(&mut all);

        let range = whole_day("2026-12-29T09:00:00Z");
        let mut report = report::build(all, &range, Vec::new());
        report.listed = true;
        assert_eq!((report.matched.len(), report.total.total), (5, 30));
        assert_eq!(report.empty.len(), 1);
        report.days = Some(report::by_day(&report.matched, &range));
        let text = report::render(&report, &range, true);
        assert!(text.ends_with("no output"), "{text}");
        assert_eq!(text.matches(report::UNFINISHED_NOTE).count(), 1, "{text}");
        assert!(!text.contains("undercounted"), "{text}");
        // The model and TOTAL rows, the day, and the rows of `open`, its
        // helper and `two`, plus the footnote's own.
        assert_eq!(text.matches('*').count(), 7, "{text}");
        assert!(text.contains("2026-12-29"), "{text}");
        let [brief, full] = outputs(&report, &range);
        assert_eq!(brief["noEndSummarySessions"], 2);
        assert_eq!(full["noEndSummarySessions"], 2);
        for out in [&brief, &full] {
            assert_eq!(out["total"]["estimated"], true, "{out}");
            assert_eq!(out["days"][0]["estimated"], true, "{out}");
        }
        assert_eq!(brief["totals"][0]["estimated"], true);
        assert_eq!(full["summary"][0]["estimated"], true);
        let marked = |key: &str| {
            let mut ids: Vec<&str> = full["sessionList"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s[key] == true)
                .filter_map(|s| s["id"].as_str())
                .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(marked("noEndSummary"), ["open", "two"]);
        assert_eq!(marked("estimated"), ["open", "open/agent-h", "two"]);

        report
            .matched
            .retain(|s| ["done", "same"].contains(&s.id.as_str()));
        report.total.estimated = false;
        report.summary.clear();
        report.days = None;
        let text = report::render(&report, &range, true);
        assert!(!text.contains('*'), "{text}");
        let [brief, full] = outputs(&report, &range);
        assert!(brief.get("noEndSummarySessions").is_none());
        assert!(full["total"].get("estimated").is_none());
        assert!(full["sessionList"][0].get("estimated").is_none());
    }

    #[test]
    fn inherited_codex_counters_do_not_make_a_session_empty() {
        use serde_json::json;
        let dir = testing::TempDir::new("codex-inherited");
        let zero = json!({"input_tokens": 0, "output_tokens": 0});
        for (id, mut meta) in [
            ("fork", json!({"forked_from_id": "gone"})),
            ("sub", json!({"parent_thread_id": "gone"})),
        ] {
            meta["id"] = json!(id);
            meta["cwd"] = json!("/p");
            dir.lines(
                &format!("sessions/2026/12/29/rollout-{id}.jsonl"),
                &[
                    json!({"timestamp": "2026-12-29T11:00:00Z", "type": "session_meta",
                        "payload": meta}),
                    json!({"timestamp": "2026-12-29T11:01:00Z", "type": "event_msg",
                        "payload": {"type": "token_count", "info": {
                        "total_token_usage": {"input_tokens": 100, "output_tokens": 9},
                        "last_token_usage": zero}}}),
                ],
            );
        }
        let mut all = codex::sessions(dir.path(), false);
        finish(&mut all);
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|s| s.recorded && !s.empty));
        let range = whole_day("2026-12-29T09:00:00Z");
        let report = report::build(all, &range, Vec::new());
        assert!(report.empty.is_empty());
        assert_eq!(report.total.total, 0);
    }

    #[test]
    fn empty_account_copies_are_combined_whatever_their_order() {
        use serde_json::json;
        let dir = testing::TempDir::new("empty-copies");
        let prompt = |cwd: &str, hour: u8| {
            json!({"type": "user", "cwd": cwd,
                "timestamp": format!("2026-12-29T{hour:02}:00:00Z"),
                "message": {"content": "hello"}})
        };
        dir.lines("a/projects/-p/c.jsonl", &[prompt("/old", 8)]);
        dir.lines(
            "b/projects/-p/c.jsonl",
            &[prompt("/old", 8), prompt("/p", 11)],
        );
        for order in [["a", "b"], ["b", "a"]] {
            let mut all = Vec::new();
            let mut earlier = HashMap::new();
            for home in order {
                let found = claude::sessions(&dir.path().join(home), false);
                merge(&mut all, &mut earlier, found);
            }
            finish(&mut all);
            assert_eq!(all[0].cwds, ["/old", "/p"]);
            let range = whole_day("2026-12-29T09:00:00Z");
            let report = report::build(all, &range, Vec::new());
            assert_eq!(report.empty.len(), 1, "{order:?}");
            assert_eq!(report.total.total, 0);
        }
    }

    #[test]
    fn a_summary_without_a_readable_count_is_no_summary() {
        use serde_json::json;
        let dir = testing::TempDir::new("unusable-summary");
        for (id, counts) in [
            ("blank", json!({})),
            ("junk", json!({"inputTokens": "5", "outputTokens": -1})),
            ("zero", json!({"inputTokens": 0})),
        ] {
            dir.lines(
                &format!("projects/-p/{id}.jsonl"),
                &[
                    json!({"type": "assistant", "cwd": "/p",
                        "timestamp": "2026-12-29T10:00:00Z", "message": {"id": id,
                        "model": "m", "usage": {"input_tokens": 5}}}),
                    json!({"type": "cost-state", "sessionId": id,
                        "modelUsage": {"m": counts}}),
                ],
            );
        }
        let mut all = claude::sessions(dir.path(), false);
        finish(&mut all);
        let mut noted: Vec<&str> = all
            .iter()
            .filter(|s| s.no_summary)
            .map(|s| s.id.as_str())
            .collect();
        noted.sort_unstable();
        assert_eq!(noted, ["blank", "junk"]);
        assert_eq!(all.iter().map(|s| s.totals().total).sum::<u64>(), 15);
    }

    #[test]
    fn claude_cache_lifetimes_and_searches_are_priced_and_checked() {
        use serde_json::json;
        let dir = testing::TempDir::new("claude-prices");
        dir.lines(
            "projects/-p/s.jsonl",
            &[
                json!({"type": "assistant", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                    "message": {"id": "1", "model": "claude-opus-5-6", "usage": {
                        "input_tokens": 1_000_000, "cache_creation_input_tokens": 3_000_000,
                        "cache_creation": {"ephemeral_5m_input_tokens": 1_000_000,
                            "ephemeral_1h_input_tokens": 2_000_000},
                        "server_tool_use": {"web_search_requests": 1}}}}),
                // Two more searches that no message records.
                json!({"type": "cost-state", "sessionId": "s", "modelUsage": {
                    "claude-opus-5-6": {"inputTokens": 1_000_000,
                        "cacheCreationInputTokens": 3_000_000,
                        "cacheCreationEphemeral1hInputTokens": 2_000_000,
                        "webSearchRequests": 3, "costUSD": 25.5}}}),
            ],
        );
        let mut all = claude::sessions(dir.path(), false);
        finish(&mut all);
        let money = all[0].costs[0].1;
        // Claude's figure is shown; the table says 4 + 5 + 2 * 8 + 3 * 0.01.
        assert_eq!(money.total(), 255_000_000_000);
        assert_eq!(money.checked_table, 250_300_000_000);
        assert_eq!(money.source("claude"), "claude");
    }

    /// A helper's own note says whether it finished and which model it used.
    #[test]
    fn a_helpers_note_settles_whether_it_finished() {
        use serde_json::json;
        let dir = testing::TempDir::new("helper-note");
        let reply = |id: &str| {
            json!({"type": "assistant", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                "message": {"id": id, "usage": {"input_tokens": 5}}})
        };
        // The parent has no end summary.
        dir.lines("projects/-p/s.jsonl", &[reply("main")]);
        for (name, finished) in [("done", true), ("cut", false)] {
            dir.lines(
                &format!("projects/-p/s/subagents/agent-{name}.jsonl"),
                &[reply(name)],
            );
            dir.lines(
                &format!("projects/-p/s/subagents/agent-{name}.meta.json"),
                &[json!({"finished": finished, "model": "claude-haiku-5-5"})],
            );
        }
        let mut all = claude::sessions(dir.path(), false);
        finish(&mut all);
        let found = |end: &str| all.iter().find(|s| s.id.ends_with(end)).unwrap();
        assert!(!found("done").totals().estimated);
        assert!(found("cut").totals().estimated);
        assert_eq!(found("done").model_names(), ["claude-haiku-5-5"]);
    }

    #[test]
    fn sessions_without_tokens_are_only_ever_listed() {
        use serde_json::{json, Value};

        let dir = testing::TempDir::new("zero-tokens");
        let prompt = |text: &str| {
            json!({"type": "user", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                "message": {"content": text}})
        };
        let reply = |id: &str, model: Option<&str>, input: u64, cached: u64| {
            json!({"type": "assistant", "cwd": "/p", "timestamp": "2026-12-29T10:01:00Z",
                "message": {"id": id, "model": model, "usage": {"input_tokens": input,
                "cache_read_input_tokens": cached}}})
        };
        let write = |name: &str, lines: &[Value]| {
            dir.lines(&format!("projects/-p/{name}.jsonl"), lines);
        };
        // Stopped right after starting: no reply, then an empty one.
        write("stopped", &[prompt("zero-prompt")]);
        write(
            "empty",
            &[prompt("zero-prompt"), reply("e", Some("none"), 0, 0)],
        );
        write("cached", &[reply("c", Some("m1"), 0, 7)]);
        write("unnamed", &[reply("u", None, 5, 0)]);
        // A parent without usage keeps its subagent's, and the other way round.
        write("idle-parent", &[prompt("zero-prompt")]);
        write(
            "idle-parent/subagents/agent-busy",
            &[reply("h", Some("m1"), 3, 0)],
        );
        write("busy-parent", &[reply("p", Some("m1"), 2, 0)]);
        write("busy-parent/subagents/agent-idle", &[prompt("zero-prompt")]);

        let range = report::Range {
            folder: "/p".to_string(),
            since: Timestamp::UNIX_EPOCH,
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let mut all = claude::sessions(dir.path(), true);
        finish(&mut all);
        let mut report = report::build(all, &range, Vec::new());

        let mut empty: Vec<&str> = report.empty.iter().map(|s| s.id.as_str()).collect();
        empty.sort_unstable();
        assert_eq!(empty, ["busy-parent/agent-idle", "empty", "stopped"]);
        let mut ids: Vec<&str> = report.matched.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            ["busy-parent", "cached", "idle-parent/agent-busy", "unnamed"]
        );
        assert_eq!((report.main, report.subagents), (3, 1));
        assert_eq!(report.total.total, 17);

        for list in [false, true] {
            report.listed = list;
            let text = report::render(&report, &range, list);
            assert!(text.contains("4 sessions (3 main + 1 subagent)"), "{text}");
            assert!(text.contains("unknown"), "{text}");
            assert!(!text.contains("none"), "{text}");
            let shown = if list { 3 } else { 0 };
            assert_eq!(text.matches("zero-prompt").count(), shown, "{text}");
        }
        let listed = serde_json::to_value(report::to_json(&report, &range)).unwrap();
        let entries = listed["sessionList"].as_array().unwrap();
        assert_eq!((listed["sessions"].as_u64(), entries.len()), (Some(4), 7));
        assert_eq!(entries.iter().filter(|s| s["noOutput"] == true).count(), 3);
        report.listed = false;

        let full = serde_json::to_value(report::to_json(&report, &range)).unwrap();
        assert_eq!(full["sessions"], 4);
        assert_eq!(full["sessionList"].as_array().unwrap().len(), 4);

        let brief: Value = serde_json::from_str(&agent::render(&report, &range, 0)).unwrap();
        assert_eq!(brief["total"]["sessions"], 4);
        assert_eq!(brief["total"]["total"], 17);

        let file = dir.path().join("jobs.jsonl");
        ledger::save(&file, "job", &report, &range, None).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved["sessions"], 4);
        assert_eq!(saved["sessionIds"].as_array().unwrap().len(), 4);

        for output in [&full, &brief, &saved] {
            let text = output.to_string();
            assert!(!text.contains("none") && !text.contains("zero-prompt"));
        }
    }
}
