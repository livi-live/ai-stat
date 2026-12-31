//! Made-up sessions, saved reports and a started job for `--demo`. Nothing
//! here reads or writes a file.

use super::model::{Event, Session, Tokens};
use super::report::{self, Range};
use super::{ledger, tracked};
use crate::accounts::Tool;
use crate::cli::{JobsArgs, SessionsArgs};
use crate::{prices, time};
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};

const PROJECT: &str = "/demo/webshop";
const WORKTREE: &str = "/demo/webshop-checkout";
/// The session `--id` shows, whatever id is given.
const MAIN: &str = "7f3a1c52-demo";

fn ago(now: Timestamp, minutes: i64) -> Timestamp {
    now.checked_sub(SignedDuration::from_mins(minutes))
        .unwrap_or(now)
}

/// One session whose usage is `requests`: minutes before now, then input,
/// output, cache read and cache write tokens.
fn session(
    now: Timestamp,
    (tool, id, model): (Tool, &str, &str),
    (folder, prompt): (&str, &str),
    requests: &[(i64, [u64; 4])],
) -> Session {
    let mut s = Session::new(tool, id.to_string());
    s.cwds = vec![folder.to_string()];
    s.prompt = prompt.to_string();
    for &(minutes, [input, output, read, write]) in requests {
        let at = ago(now, minutes);
        s.saw(Some(at));
        s.push_event(Event {
            at: Some(at),
            model: Some(model.to_string()),
            tokens: Tokens::split_cache(input, output, read, write),
            folder: Some(folder.to_string()),
            ..Event::default()
        });
    }
    s.tally();
    s
}

fn main_session(now: Timestamp) -> Session {
    session(
        now,
        (Tool::Claude, MAIN, "claude-opus-5-6"),
        (PROJECT, "Retry failed card payments without charging twice"),
        &[
            (190, [3_200, 4_100, 41_000, 9_500]),
            (120, [1_800, 6_300, 68_000, 4_200]),
            (45, [2_400, 5_200, 83_000, 3_100]),
        ],
    )
}

fn helper(now: Timestamp) -> Session {
    let mut s = session(
        now,
        (Tool::Claude, "7f3a1c52-demo/agent-b41e", "claude-haiku-5-5"),
        (PROJECT, "Find every caller of the payment client"),
        &[(110, [5_100, 1_900, 37_000, 6_000])],
    );
    s.subagent = true;
    s.parent = Some(MAIN.to_string());
    s.agent_id = Some("b41e".to_string());
    s
}

fn codex_session(now: Timestamp) -> Session {
    session(
        now,
        (Tool::Codex, "c94d0e17-demo", "gpt-6.2-sol"),
        (PROJECT, "Add filters to the product search"),
        &[
            (1_620, [12_000, 5_800, 72_000, 0]),
            (1_560, [9_400, 7_100, 81_000, 0]),
            (95, [6_200, 2_600, 54_000, 0]),
        ],
    )
}

fn grok_session(now: Timestamp) -> Session {
    let mut s = session(
        now,
        (Tool::Grok, "5b2e88a0-demo", "grok-4.7"),
        (PROJECT, "Round checkout totals the same way everywhere"),
        &[
            (3_010, [7_800, 3_400, 46_000, 0]),
            (2_950, [4_100, 2_200, 58_000, 0]),
        ],
    );
    // Used with an API key, so there is a charge to show.
    for e in &mut s.events {
        e.billed = Some(prices::TICKS_PER_USD / 20);
        e.charged = true;
    }
    s.tally();
    s
}

fn worktree_session(now: Timestamp) -> Session {
    session(
        now,
        (Tool::Claude, "a08f6d33-demo", "claude-sonnet-5-6"),
        (WORKTREE, "Write tests for the new checkout page"),
        &[(75, [2_900, 3_800, 29_000, 7_400])],
    )
}

fn all_sessions(now: Timestamp) -> Vec<Session> {
    vec![
        grok_session(now),
        codex_session(now),
        main_session(now),
        helper(now),
        worktree_session(now),
    ]
}

/// `ai-stat sessions --demo`. FOLDER and the id of `--id` are not looked at.
pub fn sessions(args: &SessionsArgs) -> u8 {
    let now = Timestamp::now();
    let (since, until) = match super::time_range(args, now) {
        Ok(range) => range,
        Err(message) => {
            eprintln!("{message}");
            return 2;
        }
    };
    let args = SessionsArgs {
        id: args.id.as_ref().map(|_| MAIN.to_string()),
        folder: None,
        ..args.clone()
    };
    let trees = args
        .worktrees
        .then(|| vec![PROJECT.to_string(), WORKTREE.to_string()]);
    let mut range = Range {
        folder: PROJECT.to_string(),
        since,
        until,
    };
    let found = all_sessions(now);
    match super::build(&args, &mut range, found, Vec::new(), trees.as_deref()) {
        Ok(report) => {
            super::print(&args, &report, &range, 0);
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

fn saved(now: Timestamp, name: &str, sessions: Vec<Session>) -> Value {
    let range = Range {
        folder: PROJECT.to_string(),
        since: ago(now, 5_000),
        until: now,
    };
    let report = report::build(sessions, &range, Vec::new());
    ledger::record(name, "demo-host", &report, &range)
}

fn limit_readings(five_hour: u64, weekly: u64) -> Value {
    json!([
        {"window": "5-hour", "usedPercent": five_hour, "tool": "Claude"},
        {"window": "weekly", "usedPercent": weekly, "tool": "Claude"},
    ])
}

/// `ai-stat jobs --demo`.
pub fn jobs(args: &JobsArgs) -> u8 {
    let now = Timestamp::now();
    let records = vec![
        saved(now, "Checkout rounding", vec![grok_session(now)]),
        saved(now, "Search filters", vec![codex_session(now)]),
    ];
    let log = [
        json!({"event": "start", "name": "Payment retries", "folder": PROJECT,
            "at": time::iso(ago(now, 240)), "allowance": 50_000,
            "limits": limit_readings(4, 27)}),
        json!({"event": "stop", "name": "Payment retries", "at": time::iso(ago(now, 20)),
            "limits": limit_readings(18, 31)}),
    ];
    ledger::present(args, &records, &tracked::fold(&log), || tracked::Found {
        sessions: all_sessions(now),
        ..tracked::Found::default()
    })
}
