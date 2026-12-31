//! Command-line parsing.
//!
//! Written by hand rather than with `clap`: the options are few, and the error
//! messages and quirks have to match the Node version.

use crate::accounts::Tool;

/// What the command line asks for.
#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    Limits(LimitsArgs),
    Sessions(SessionsArgs),
    SessionsUsage,
    Jobs(JobsArgs),
    Job(JobAction),
    Prices(PricesArgs),
    Reserves(ReservesArgs),
    Migrate { dry_run: bool },
}

#[derive(Debug, Default, PartialEq)]
pub struct ReservesArgs {
    pub json: bool,
    pub agent: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct PricesArgs {
    pub json: bool,
    /// Fetch current prices. The only thing that uses the network itself.
    pub refresh: bool,
    /// Save refreshed prices without asking.
    pub yes: bool,
}

#[derive(Debug, PartialEq)]
pub enum JobAction {
    Start {
        name: String,
        folder: Option<String>,
        /// Output tokens.
        allowance: Option<u64>,
    },
    Stop {
        name: Option<String>,
    },
}

#[derive(Debug, Default, PartialEq)]
pub struct LimitsArgs {
    pub json: bool,
    pub verbose: bool,
    pub agent: bool,
    pub oneline: bool,
    pub strict: bool,
    pub pace: bool,
    /// Check this tool only.
    pub tool: Option<Tool>,
    /// `None` leaves it to the settings file.
    pub human_resets: Option<bool>,
    /// Progress bars in the table; `None` leaves it to the settings file.
    pub bars: Option<bool>,
    /// The time-left marker in those bars; `None` likewise.
    pub time_marker: Option<bool>,
    pub warn_below: Option<f64>,
}

#[derive(Debug, Default, PartialEq)]
pub struct JobsArgs {
    pub name: Option<String>,
    pub json: bool,
    pub agent: bool,
    /// With `json`: only the jobs by tool, billing and model.
    pub grouped: bool,
    pub verbose: bool,
    pub compare: Option<(String, String)>,
    /// Count records made under older rules again. The only option that writes.
    pub recount: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionsArgs {
    pub id: Option<String>,
    pub include_children: bool,
    pub worktrees: bool,
    pub by_day: bool,
    pub folder: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    /// `Some("")` means `--save` was given without a name.
    pub save: Option<String>,
    pub today: bool,
    pub list: bool,
    pub json: bool,
    pub agent: bool,
    /// Show what the usage is valued at (API prices).
    pub cost: bool,
    /// With `cost`, add the cross-check against Claude Code's figures.
    pub verbose: bool,
}

/// A bad command line: what to print, then exit with code 2.
#[derive(Debug, PartialEq)]
pub struct Error {
    pub message: String,
    pub show_sessions_usage: bool,
}

fn error(message: impl Into<String>) -> Error {
    Error {
        message: message.into(),
        show_sessions_usage: false,
    }
}

fn unknown_option(option: &str) -> Error {
    Error {
        message: format!("Unknown option: {option}"),
        show_sessions_usage: true,
    }
}

fn is_help(a: &str) -> bool {
    a == "--help" || a == "-h"
}

/// `args` excludes the program name.
pub fn parse(args: &[String]) -> Result<Command, Error> {
    match args.first().map(String::as_str) {
        Some("help") => Ok(Command::Help),
        Some("sessions") => sessions(&args[1..]),
        Some("jobs") => jobs(&args[1..]),
        Some("job") => job(&args[1..]),
        Some("prices") => prices(&args[1..]),
        Some("reserves") => reserves(&args[1..]),
        Some("migrate") => migrate(&args[1..]),
        _ if args.iter().any(|a| is_help(a)) => Ok(Command::Help),
        _ if args.iter().any(|a| a == "--version" || a == "-V") => Ok(Command::Version),
        _ => limits(args),
    }
}

const AGENT_WITH_JSON: &str = "--agent cannot be used with --json";

fn tool_named(name: &str) -> Option<Tool> {
    Tool::ALL.into_iter().find(|t| t.command() == name)
}

fn unknown_argument(argument: &str) -> Error {
    error(format!(
        "Unknown argument: {argument}\nRun ai-stat --help to see commands and options."
    ))
}

fn limits(args: &[String]) -> Result<Command, Error> {
    let mut out = LimitsArgs::default();
    let mut rest = args.iter().map(String::as_str);
    while let Some(a) = rest.next() {
        let (key, inline) = match a.split_once('=') {
            Some((k @ ("--tool" | "--warn-below" | "--reset-format"), v)) => (k, Some(v)),
            _ => (a, None),
        };
        let mut value = |needs: &str| {
            inline
                .or_else(|| rest.next())
                .ok_or_else(|| error(format!("{key} needs {needs}")))
        };
        let tool = match key {
            "--json" => {
                out.json = true;
                None
            }
            "--verbose" | "-v" => {
                out.verbose = true;
                None
            }
            "--agent" => {
                out.agent = true;
                None
            }
            "--oneline" => {
                out.oneline = true;
                None
            }
            "--strict" => {
                out.strict = true;
                None
            }
            "--pace" => {
                out.pace = true;
                None
            }
            "--bars" | "--no-bars" => {
                out.bars = Some(key == "--bars");
                None
            }
            "--time-marker" | "--no-time-marker" => {
                out.time_marker = Some(key == "--time-marker");
                None
            }
            "--human-resets" => {
                out.human_resets = Some(true);
                None
            }
            "--reset-format" => {
                out.human_resets = match value("human or hours")? {
                    "human" => Some(true),
                    "hours" => Some(false),
                    _ => return Err(error("--reset-format needs human or hours")),
                };
                None
            }
            "--warn-below" => {
                let needs = "a percentage from 0 to 100";
                let percent = value(needs)?
                    .trim_end_matches('%')
                    .parse::<f64>()
                    .ok()
                    .filter(|p| (0.0..=100.0).contains(p))
                    .ok_or_else(|| error(format!("--warn-below needs {needs}")))?;
                out.warn_below = Some(percent);
                None
            }
            "--tool" => {
                let needs = "claude, codex or grok";
                let name = value(needs)?;
                Some(tool_named(name).ok_or_else(|| error(format!("--tool needs {needs}")))?)
            }
            other => Some(tool_named(other).ok_or_else(|| unknown_argument(other))?),
        };
        if let Some(tool) = tool {
            if out.tool.is_some_and(|already| already != tool) {
                return Err(error("Give one tool, or none for all of them."));
            }
            out.tool = Some(tool);
        }
    }
    if out.agent && out.json {
        return Err(error(AGENT_WITH_JSON));
    }
    if out.oneline && (out.json || out.agent || out.verbose) {
        return Err(error("--oneline cannot be used with --json, --agent or -v"));
    }
    if out.pace && (out.json || out.agent || out.oneline) {
        return Err(error(
            "--pace only applies to the table (with or without -v)",
        ));
    }
    Ok(Command::Limits(out))
}

fn sessions(args: &[String]) -> Result<Command, Error> {
    let mut out = SessionsArgs::default();
    let mut rest = args.iter().map(String::as_str);
    // `while let` rather than `for`, so an option can take the next item too.
    while let Some(a) = rest.next() {
        // Accept both "--since X" and "--since=X".
        let (key, inline) = match a.split_once('=') {
            Some((k @ ("--since" | "--until" | "--save" | "--id" | "--by"), v)) => (k, Some(v)),
            _ => (a, None),
        };
        match key {
            "--id" => {
                let value = inline
                    .or_else(|| rest.next())
                    .filter(|v| !v.trim().is_empty() && !v.starts_with('-'))
                    .ok_or_else(|| error("--id needs a session id"))?;
                out.id = Some(value.trim().to_string());
            }
            "--include-children" => out.include_children = true,
            "--worktrees" => out.worktrees = true,
            "--by" => {
                if inline.or_else(|| rest.next()) != Some("day") {
                    return Err(error("--by only takes day"));
                }
                out.by_day = true;
            }
            "--since" | "--until" => {
                let value = inline
                    .or_else(|| rest.next())
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| error(format!("{key} needs a time")))?
                    .to_string();
                if key == "--since" {
                    out.since = Some(value);
                } else {
                    out.until = Some(value);
                }
            }
            "--save" => {
                out.save = Some(
                    inline
                        .or_else(|| rest.next())
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            "--list" => out.list = true,
            "--json" => out.json = true,
            "--agent" => out.agent = true,
            "--today" => out.today = true,
            "--cost" => out.cost = true,
            "--verbose" | "-v" => out.verbose = true,
            "--help" | "-h" => return Ok(Command::SessionsUsage),
            _ if a.starts_with('-') => return Err(unknown_option(a)),
            _ if out.folder.is_none() => out.folder = Some(a.to_string()),
            _ => return Err(error(format!("Unexpected argument: {a}"))),
        }
    }
    if out.agent && out.json {
        return Err(error(AGENT_WITH_JSON));
    }
    if out.agent && out.list {
        return Err(error(
            "--agent cannot be used with --list (--agent prints totals only)",
        ));
    }
    if out.include_children && out.id.is_none() {
        return Err(error("--include-children needs --id"));
    }
    if out.worktrees && out.id.is_some() {
        return Err(error("--worktrees cannot be used with --id"));
    }
    if out.verbose && !out.cost {
        return Err(error("-v with sessions needs --cost"));
    }
    Ok(Command::Sessions(out))
}

fn prices(args: &[String]) -> Result<Command, Error> {
    if args.iter().any(|a| is_help(a)) {
        return Ok(Command::Help);
    }
    let mut out = PricesArgs::default();
    for a in args {
        match a.as_str() {
            "--json" => out.json = true,
            "--refresh" => out.refresh = true,
            "--yes" => out.yes = true,
            other => return Err(unknown_argument(other)),
        }
    }
    if out.json && out.refresh {
        return Err(error("--json cannot be used with prices --refresh"));
    }
    if out.yes && !out.refresh {
        return Err(error("--yes only applies to prices --refresh"));
    }
    Ok(Command::Prices(out))
}

fn reserves(args: &[String]) -> Result<Command, Error> {
    if args.iter().any(|a| is_help(a)) {
        return Ok(Command::Help);
    }
    let mut out = ReservesArgs::default();
    for a in args {
        match a.as_str() {
            "--json" => out.json = true,
            "--agent" => out.agent = true,
            other => return Err(unknown_argument(other)),
        }
    }
    if out.agent && out.json {
        return Err(error(AGENT_WITH_JSON));
    }
    Ok(Command::Reserves(out))
}

fn migrate(args: &[String]) -> Result<Command, Error> {
    if args.iter().any(|a| is_help(a)) {
        return Ok(Command::Help);
    }
    if let Some(other) = args.iter().find(|a| *a != "--dry-run") {
        return Err(unknown_argument(other));
    }
    Ok(Command::Migrate {
        dry_run: !args.is_empty(),
    })
}

fn jobs(args: &[String]) -> Result<Command, Error> {
    if args.iter().any(|a| is_help(a)) {
        return Ok(Command::SessionsUsage);
    }
    let mut out = JobsArgs::default();
    let mut compare = false;
    let mut names = Vec::new();
    for a in args {
        match a.as_str() {
            "--json" => out.json = true,
            "--agent" => out.agent = true,
            "--grouped" => out.grouped = true,
            "--verbose" | "-v" => out.verbose = true,
            "--compare" => compare = true,
            "--recount" => out.recount = true,
            "--dry-run" => out.dry_run = true,
            _ if a.starts_with('-') => return Err(unknown_option(a)),
            _ => names.push(a.clone()),
        }
    }
    let shown = out.json || out.agent || out.grouped || out.verbose;
    if out.recount && (compare || shown || !names.is_empty()) {
        return Err(error("jobs --recount takes only --dry-run"));
    }
    if out.dry_run && !out.recount {
        return Err(error("--dry-run only applies to jobs --recount"));
    }
    if out.agent && out.json {
        return Err(error(AGENT_WITH_JSON));
    }
    if out.grouped && (!out.json || compare) {
        return Err(error("--grouped only applies to jobs --json"));
    }
    let mut names = names.into_iter();
    if compare {
        let (Some(a), Some(b)) = (names.next(), names.next()) else {
            return Err(error("--compare needs two job names"));
        };
        out.compare = Some((a, b));
    } else {
        out.name = names.next();
    }
    if names.next().is_some() {
        return Err(error(
            "Unexpected argument. Quote a job name that contains spaces.",
        ));
    }
    Ok(Command::Jobs(out))
}

/// "500000", "500k", "5M" or "1.5g".
fn token_count(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, size) = match text.char_indices().next_back()? {
        (at, 'k' | 'K') => (&text[..at], 1e3),
        (at, 'm' | 'M') => (&text[..at], 1e6),
        (at, 'g' | 'G') => (&text[..at], 1e9),
        _ => return text.parse().ok().filter(|&n| n > 0),
    };
    if !number.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let tokens = (number.parse::<f64>().ok()? * size).round();
    (1.0..1e18).contains(&tokens).then_some(tokens as u64)
}

fn job(args: &[String]) -> Result<Command, Error> {
    if args.iter().any(|a| is_help(a)) {
        return Ok(Command::SessionsUsage);
    }
    let usage = || {
        error(
            "Use: ai-stat job start \"NAME\" [FOLDER] [--allowance N], or ai-stat job stop [\"NAME\"]",
        )
    };
    let mut rest = args.iter().map(String::as_str);
    let starting = match rest.next() {
        Some("start") => true,
        Some("stop") => false,
        _ => return Err(usage()),
    };
    let mut allowance = None;
    let mut words = Vec::new();
    while let Some(a) = rest.next() {
        let (key, inline) = match a.split_once('=') {
            Some(("--allowance", v)) => ("--allowance", Some(v)),
            _ => (a, None),
        };
        match key {
            "--allowance" if starting => {
                allowance = Some(
                    inline
                        .or_else(|| rest.next())
                        .and_then(token_count)
                        .ok_or_else(|| {
                            error("--allowance needs a number of output tokens, such as 500k or 5M")
                        })?,
                );
            }
            _ if a.starts_with('-') => return Err(unknown_option(a)),
            _ => words.push(a.to_string()),
        }
    }
    if words.len() > if starting { 2 } else { 1 } {
        return Err(error(
            "Unexpected argument. Quote a job name that contains spaces.",
        ));
    }
    let mut words = words.into_iter();
    let name = words.next().map(|n| n.trim().to_string());
    if name
        .as_ref()
        .is_some_and(|n| n.is_empty() || n.chars().any(char::is_control))
    {
        return Err(error("A job name needs at least one visible character"));
    }
    Ok(Command::Job(if starting {
        JobAction::Start {
            name: name.ok_or_else(usage)?,
            folder: words.next(),
            allowance,
        }
    } else {
        JobAction::Stop { name }
    }))
}

pub const SESSIONS_USAGE: &str = r#"Usage:
  ai-stat sessions [FOLDER] [--since WHEN] [--until WHEN] [--today] [--list] [--json] [--agent] [--save "job name"]
                   [--by day] [--worktrees] [--id SESSION_ID [--include-children]] [--cost [-v]]
  ai-stat job start "NAME" [FOLDER] [--allowance N]
  ai-stat job stop ["NAME"]
  ai-stat jobs [NAME] [-v] [--json [--grouped] | --agent]
  ai-stat jobs --compare NAME_A NAME_B [--json | --agent]
  ai-stat jobs --recount [--dry-run]
  ai-stat prices [--json]
  ai-stat prices --refresh [--yes]
  --demo shows made-up sample data and reads and writes nothing. It refuses job start, job stop,
  sessions --save, jobs --recount (even with --dry-run), prices --refresh and migrate.

Nothing is saved unless you ask: only job start, job stop, sessions --save, jobs --recount,
prices --refresh and migrate write anything.
jobs --recount counts records made under older counting rules again from the session logs, after
backing up both job files. A figure whose logs are gone is kept, so a job may be recounted only
in part. --dry-run shows what it would do and writes nothing.
job start/stop mark when a job runs; its report counts only tokens recorded in its folder, or a
folder inside it, between a start and the next stop. Starting a stopped job again adds a stretch. --allowance is a number of
output tokens (500k, 5M) that is reported against, never enforced. -v also shows the plan limit
readings taken at each start and stop. --compare takes saved reports only.
--agent prints one compact JSON line of totals for AI agents; it cannot be used with --list or --json.
jobs --agent also groups past jobs by tool, billing (api_key where a vendor reported a charge,
else unknown) and model, with each job's tokens and what it is valued at (API prices).
jobs --json --grouped prints only that grouping.
--by day adds totals per local calendar day.
--cost adds what the usage is valued at (API prices), by model, main sessions and helpers.
  It is not a charge; a cost is shown only where the vendor reports one.
  Claude Code's own estimate is used where it wrote one (-v compares it with the price table), else
  the price table. jobs always shows this. ai-stat prices prints the table and its date; only
  prices --refresh uses the network, and it saves only after you confirm (or with --yes).
--worktrees includes every git worktree of FOLDER's repository, grouped by worktree (needs git).
--id reports one session (the start of its id is enough), wherever it ran;
  --include-children adds its subagents.

FOLDER defaults to the current directory. Only usage recorded while working in FOLDER or a folder
inside it counts. Grok records no folder per turn: a session of several folders counts in full.
WHEN: "YYYY-MM-DD HH:MM" or "YYYY-MM-DD" (this computer's time zone), or a span back from now like 3h, 90m, 14d, 2w.
Default range: everything up to now. Only tokens recorded inside the range count. Where a log has
only a total for the whole session, it is counted whole and a warning says so.
Usage copied into forks and subagents counts once.
Read-only: only reads the session logs the agent CLIs write.
Logs read: CLAUDE_CONFIG_DIR, CODEX_HOME and GROK_HOME if set, else the usual folders; on Linux
also the account Omarchy has selected; plus extra accounts from the settings file (see ai-stat --help)."#;

/// The general help. A function because the settings file path depends on the
/// computer it runs on.
pub fn help(accounts_file: &str, settings_file: &str, config_file: &str) -> String {
    let pace_caveat = crate::limits::PACE_CAVEAT;
    format!(
        r#"ai-stat - check AI plan limits and session token use (Claude Code, Codex, Grok)

Usage:
  ai-stat                      Plan limits, grouped by 5-hour and weekly windows
  ai-stat --verbose, -v        Same, with used %, reset times, login, per-token billing, source,
                               and tools not signed in or not installed
  ai-stat --json               Machine-readable output for scripts
  ai-stat --agent              One compact JSON line for AI agents, with time to reset,
                               window length and pace; exit code 3 if no limit reading
                               is usable
  ai-stat --oneline            What is left, on one line

  With any of the above:
      claude | codex | grok    Check that tool only (or --tool NAME)
      --warn-below PCT         Warn when a window has PCT percent or less left
      --strict                 Exit 4 if a query fails, a reading is stale or unclear,
                               usage is restricted, a window is low or accounts.conf or
                               config.toml has an error (3 if none is usable)
      --human-resets           Resets as 6d 21h or 12m (or --reset-format human|hours)
      --pace                   Table only: compare what is left with an even use of the
                               window. {pace_caveat}
      --no-bars, --bars        Table only: hide or show the bars of what is left in the
                               5-hour and weekly rows (shown by default, never with -v);
                               filled dots are what is left
      --no-time-marker, --time-marker
                               Table only: hide or show the line in each bar at the share
                               of the window left before reset (shown by default); filled
                               dots past it are spare

  ai-stat sessions [FOLDER]    Tokens used while working in FOLDER (default: current folder)
      --since WHEN             e.g. "2026-12-29 13:00", 2026-12-29, 3h, 90m, 14d, 2w
      --until WHEN             End of the range (default: now)
      --today                  Since midnight
      --list                   Also list each session with start time, model and first prompt
      --json                   Machine-readable output
      --agent                  Totals only, as one compact JSON line (not with --list or --json)
      --save "job name"        Save this report to the job ledger
      --by day                 Add totals per day
      --worktrees              Include the repository's other git worktrees
      --id ID                  One session (--include-children adds its subagents)
      --cost                   Add what the usage is valued at (API prices)
                               (-v: compare with Claude's estimate)
  ai-stat job start "name" [FOLDER] [--allowance N]
                               Start counting a job (allowance: output tokens, not enforced)
  ai-stat job stop ["name"]    Stop it
  ai-stat jobs                 List started and saved jobs, with what each is valued at
                               (API prices)
  ai-stat jobs "job name"      Show one job (-v adds limit readings)
  ai-stat jobs --compare A B   Two saved jobs side by side
  ai-stat jobs --recount       Count jobs made under older rules again from the logs
                               (backs the job files up first; --dry-run writes nothing)
      --agent                 Compact JSON, without computer names, folders or ids
      --json --grouped        Only the jobs grouped by tool, billing and model
  ai-stat reserves [--json | --agent]
                               Your reserve rules and their fingerprint, from
                               config.toml; asks no vendor
  ai-stat prices [--json]      The price table behind "valued at (API prices)", its date
                               and source
      --refresh [--yes]        Fetch current prices from openrouter.ai and ask before saving
                               them (--yes saves without asking)
  ai-stat migrate [--dry-run]  Copy the settings and saved jobs of ai-usage, the old name, to the
                               ai-stat folders. The old files stay, and nothing is overwritten
                               (--dry-run only reads). Until then they are read where they are

  With any command that writes nothing:
      --demo                   Made-up sample data, marked as such: asks no vendor, reads no
                               logs or settings, writes nothing. Refused: job start, job stop,
                               sessions --save, jobs --recount (even with --dry-run),
                               prices --refresh and migrate

  ai-stat --help, -h           This help (ai-stat sessions --help for more on sessions)
  ai-stat --version, -V        Print the version

Extra accounts:
  Add more accounts by hand in this settings file:
    {accounts_file}
  One line per account: tool (claude, codex or grok), label, folder. Quote a label
  that contains spaces; # starts a comment. For example:
    codex work ~/.codex-work
    claude "side project" ~/.claude-side
  Each one is shown as its own row, and its sessions are included in reports.
  CLAUDE_CONFIG_DIR, CODEX_HOME and GROK_HOME are followed automatically when set.
  Folders that do not exist are skipped.

Settings:
  Put these lines, as wanted, in
    {settings_file}
    reset-format = human       # Resets as 6d 21h or 12m (default: hours)
    bars = off                 # No progress bars (default: on)
    time-marker = off          # Bars without the time-left line (default: on)
  The flags above override the file.

Reserves (optional):
  A share of a limit to keep back, in percent, in
    {config_file}
  For example:
    [reserves.claude]
    weekly = 30                # keep 30% of the weekly limit
    "weekly Fable" = 20        # one model's limit, as the table names it
    [reserves.grok]
    weekly = 0
  A limit is 5-hour, weekly, monthly or a model's name (quoted if it has spaces or
  dots). With rules set, the table, --json and --agent also show what is usable
  above the reserve. Nothing is enforced.

Notes:
  Read-only toward the agent tools. Never sends prompts, never prints credentials.
  Nothing is saved unless you ask with job start, job stop, sessions --save,
  jobs --recount, prices --refresh or migrate.
  Usage is "valued at (API prices)", which is not a charge. "Cost" is shown only for what a
  vendor reports.
  Tools that aren't installed or signed in are left out of the normal view.
  A red !! line appears only if something needs attention, like per-token spending."#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Command, Error> {
        parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    fn message(args: &[&str]) -> String {
        run(args).unwrap_err().message
    }

    #[test]
    fn single_tool_and_new_limit_options() {
        let limits = |args: &[&str]| match run(args) {
            Ok(Command::Limits(out)) => out,
            other => panic!("{other:?}"),
        };
        for args in [
            &["codex"][..],
            &["--tool", "codex"],
            &["--tool=codex", "codex"],
        ] {
            assert_eq!(limits(args).tool, Some(Tool::Codex), "{args:?}");
        }
        assert!(message(&["codex", "grok"]).starts_with("Give one tool"));
        assert!(message(&["--tool", "gemini"]).starts_with("--tool needs"));
        assert!(message(&["--tool"]).starts_with("--tool needs"));

        let all = limits(&["--strict", "--warn-below=10", "--pace", "--human-resets"]);
        assert!(all.strict && all.pace);
        assert_eq!((all.warn_below, all.human_resets), (Some(10.0), Some(true)));
        assert_eq!(
            limits(&["--reset-format", "hours"]).human_resets,
            Some(false)
        );
        assert_eq!(limits(&[]).human_resets, None);
        assert_eq!(limits(&[]).bars, None);
        assert_eq!(limits(&["--no-bars"]).bars, Some(false));
        assert_eq!(limits(&["--no-bars", "--bars", "-v"]).bars, Some(true));
        assert_eq!(limits(&[]).time_marker, None);
        assert_eq!(limits(&["--no-time-marker"]).time_marker, Some(false));
        let both = limits(&["--no-time-marker", "--time-marker"]);
        assert_eq!(both.time_marker, Some(true));
        assert!(limits(&["--oneline"]).oneline);
        for bad in [
            &["--warn-below", "101"][..],
            &["--warn-below", "x"],
            &["--reset-format", "days"],
            &["--oneline", "--agent"],
            &["--pace", "--json"],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn new_session_and_job_options() {
        let Ok(Command::Sessions(args)) =
            run(&["sessions", "--id=abc", "--include-children", "--by", "day"])
        else {
            panic!()
        };
        assert_eq!(args.id.as_deref(), Some("abc"));
        assert!(args.include_children && args.by_day && args.folder.is_none());
        let Ok(Command::Sessions(args)) = run(&["sessions", "p", "--worktrees"]) else {
            panic!()
        };
        assert!(args.worktrees);
        for bad in [
            &["sessions", "--id"][..],
            &["sessions", "--by", "week"],
            &["sessions", "--include-children"],
            &["sessions", "--worktrees", "--id", "a"],
            &["jobs", "--compare", "a"],
            &["jobs", "--compare", "a", "b", "c"],
            &["jobs", "--agent", "--json"],
            &["jobs", "--dry-run"],
            &["jobs", "--recount", "name"],
            &["jobs", "--recount", "--agent"],
            &["jobs", "--grouped"],
            &["jobs", "--agent", "--grouped"],
            &["jobs", "--compare", "a", "b", "--json", "--grouped"],
            &["jobs", "--recount", "--grouped"],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
        let Ok(Command::Jobs(args)) = run(&["jobs", "--compare", "a", "b", "--agent"]) else {
            panic!()
        };
        assert_eq!(args.compare, Some(("a".into(), "b".into())));
        assert!(args.agent && args.name.is_none());
        // `sessions codex` is still a folder.
        let Ok(Command::Sessions(args)) = run(&["sessions", "codex"]) else {
            panic!()
        };
        assert_eq!(args.folder.as_deref(), Some("codex"));
    }

    #[test]
    fn limit_options() {
        assert_eq!(
            run(&["-v", "--json"]),
            Ok(Command::Limits(LimitsArgs {
                json: true,
                verbose: true,
                ..LimitsArgs::default()
            }))
        );
        assert_eq!(
            run(&["--agent"]),
            Ok(Command::Limits(LimitsArgs {
                agent: true,
                ..LimitsArgs::default()
            }))
        );
        assert_eq!(message(&["--agent", "--json"]), AGENT_WITH_JSON);
        assert!(message(&["--nope"]).starts_with("Unknown argument: --nope\n"));
        assert!(message(&["--fresh"]).starts_with("Unknown argument: --fresh\n"));
        for help in [&["help"][..], &["-h"], &["--json", "--help"]] {
            assert_eq!(run(help), Ok(Command::Help));
        }
    }

    #[test]
    fn version_option() {
        for args in [&["--version"][..], &["-V"], &["--json", "-V"]] {
            assert_eq!(run(args), Ok(Command::Version));
        }
    }

    #[test]
    fn session_options() {
        let got = run(&[
            "sessions",
            "proj",
            "--since=2d",
            "--until",
            "today",
            "--list",
            "--save",
            "my job",
        ]);
        assert_eq!(
            got,
            Ok(Command::Sessions(SessionsArgs {
                folder: Some("proj".into()),
                since: Some("2d".into()),
                until: Some("today".into()),
                save: Some("my job".into()),
                list: true,
                ..SessionsArgs::default()
            }))
        );
        assert_eq!(run(&["sessions", "--help"]), Ok(Command::SessionsUsage));
        assert_eq!(message(&["sessions", "--since"]), "--since needs a time");
        assert_eq!(message(&["sessions", "--until= "]), "--until needs a time");
        assert_eq!(message(&["sessions", "a", "b"]), "Unexpected argument: b");
        assert!(run(&["sessions", "-x"]).unwrap_err().show_sessions_usage);
        let Ok(Command::Sessions(args)) = run(&["sessions", "--save"]) else {
            panic!()
        };
        assert_eq!(args.save.as_deref(), Some(""));
    }

    #[test]
    fn agent_session_options() {
        let Ok(Command::Sessions(args)) = run(&["sessions", "--agent", "--save", "j"]) else {
            panic!()
        };
        assert!(args.agent && args.save.is_some());
        // A plain message and exit code 2, without the long usage text.
        for bad in ["--list", "--json"] {
            let error = run(&["sessions", "--agent", bad]).unwrap_err();
            assert!(error.message.starts_with("--agent cannot be used with"));
            assert!(!error.show_sessions_usage);
        }
    }

    #[test]
    fn job_start_and_stop() {
        let start = |args: &[&str]| match run(args) {
            Ok(Command::Job(JobAction::Start {
                name,
                folder,
                allowance,
            })) => (name, folder, allowance),
            other => panic!("{other:?}"),
        };
        assert_eq!(start(&["job", "start", "a b"]), ("a b".into(), None, None));
        assert_eq!(
            start(&["job", "start", "n", "dir", "--allowance", "500K"]),
            ("n".into(), Some("dir".into()), Some(500_000))
        );
        for (text, want) in [
            ("7", 7),
            ("5M", 5_000_000),
            ("5m", 5_000_000),
            ("1.5g", 1_500_000_000),
        ] {
            let flag = format!("--allowance={text}");
            assert_eq!(start(&["job", "start", "n", &flag]).2, Some(want), "{text}");
        }
        for bad in ["0", "-1", "k", "5x", "1.5", "infk", ""] {
            assert!(
                run(&["job", "start", "n", "--allowance", bad]).is_err(),
                "{bad}"
            );
        }
        assert_eq!(
            run(&["job", "stop"]),
            Ok(Command::Job(JobAction::Stop { name: None }))
        );
        for bad in [
            &["job"][..],
            &["job", "start"],
            &["job", "start", " "],
            &["job", "pause"],
            &["job", "stop", "a", "b"],
            &["job", "stop", "--allowance", "1"],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn job_options() {
        assert_eq!(
            run(&["jobs", "--json", "x y"]),
            Ok(Command::Jobs(JobsArgs {
                name: Some("x y".into()),
                json: true,
                ..JobsArgs::default()
            }))
        );
        assert!(message(&["jobs", "a", "b"]).starts_with("Unexpected argument."));
        assert_eq!(message(&["jobs", "--list"]), "Unknown option: --list");
        assert_eq!(run(&["jobs", "-h"]), Ok(Command::SessionsUsage));
    }

    #[test]
    fn reserves_options() {
        assert_eq!(
            run(&["reserves", "--agent"]),
            Ok(Command::Reserves(ReservesArgs {
                agent: true,
                json: false,
            }))
        );
        assert_eq!(message(&["reserves", "--agent", "--json"]), AGENT_WITH_JSON);
        assert!(run(&["reserves", "claude"]).is_err());
    }

    #[test]
    fn migrate_options() {
        for (args, dry_run) in [(&["migrate"][..], false), (&["migrate", "--dry-run"], true)] {
            assert_eq!(run(args), Ok(Command::Migrate { dry_run }));
        }
        assert_eq!(run(&["migrate", "--help"]), Ok(Command::Help));
        assert!(run(&["migrate", "--force"]).is_err());
    }

    #[test]
    fn cost_and_price_options() {
        let Ok(Command::Sessions(args)) = run(&["sessions", "--cost", "-v"]) else {
            panic!()
        };
        assert!(args.cost && args.verbose);
        assert_eq!(
            run(&["prices", "--refresh", "--yes"]),
            Ok(Command::Prices(PricesArgs {
                refresh: true,
                yes: true,
                ..PricesArgs::default()
            }))
        );
        for bad in [
            &["sessions", "-v"][..],
            &["prices", "--yes"],
            &["prices", "--refresh", "--json"],
            &["prices", "--all"],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn help_explains_extra_accounts() {
        let text = help("/x/accounts.conf", "/x/settings.conf", "/x/config.toml");
        for needle in [
            "/x/accounts.conf",
            "/x/settings.conf",
            "/x/config.toml",
            "[reserves.claude]",
            "reset-format = human",
            "bars = off",
            "--no-bars",
            "time-marker = off",
            "--no-time-marker",
            "rough linear guess",
            "CLAUDE_CONFIG_DIR",
            "GROK_HOME",
            "are skipped",
        ] {
            assert!(text.contains(needle), "{needle}");
        }
        // The example settings can be copied as they are.
        for start in ["reset-format = human", "bars = off", "time-marker = off"] {
            let line = text.lines().find(|l| l.trim_start().starts_with(start));
            let rest = line.unwrap().trim_start()[start.len()..].trim_start();
            assert!(rest.starts_with('#'), "{rest}");
        }
    }
}
