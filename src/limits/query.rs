//! Asking each CLI about one account. Nothing here ever sends a prompt.

use super::{Outcome, Reading, Row};
use crate::accounts::{self, Extra, Tool};
use crate::agent::{Code, Warning};
use crate::process::{self, Launch};
use crate::{json, paths, time};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);

/// One account to check.
pub struct Account {
    pub tool: Tool,
    /// Set for accounts named in `accounts.conf`.
    pub label: Option<String>,
    /// Data folder, used for the Grok login check and Codex session logs.
    home: PathBuf,
    /// Variables the child process needs to use this account.
    env: Vec<(&'static str, Option<OsString>)>,
}

/// The rows for an account that has only one thing to say.
fn only(outcome: Outcome) -> Vec<Row> {
    vec![Row { outcome }]
}

/// The account a tool uses when nobody says otherwise: the environment
/// variable, then Omarchy's account switcher (Linux), then the built-in folder.
fn default_account(tool: Tool) -> Account {
    let mut account = Account {
        tool,
        label: None,
        home: tool.env_home(),
        env: Vec::new(),
    };
    // Said outright even where the child would inherit it, so that a login hint
    // names the account. The CLI runs in another folder, so a relative value
    // needs its absolute form; an absolute one is passed on as written.
    if let Some(value) = paths::env_var(tool.home_env()) {
        let value = if Path::new(&value).is_relative() {
            account.home.clone().into()
        } else {
            value
        };
        account.env = vec![(tool.home_env(), Some(value))];
    }
    if let Some(Ok(home)) = accounts::switched_home(tool) {
        account.env = vec![(tool.home_env(), Some(home.clone().into()))];
        account.home = PathBuf::from(home);
    }
    account
}

/// An account listed in `accounts.conf`.
fn extra_account(extra: &Extra) -> Account {
    let tool = extra.tool;
    let folder = paths::normalize(&extra.folder);
    let env = if folder == paths::normalize(&tool.builtin_home()) {
        // The main account must stay implicit: Claude keeps its login in a
        // different file when CLAUDE_CONFIG_DIR is set, even to ~/.claude.
        // The second variable tells Omarchy's launcher not to switch accounts.
        let pin = match tool {
            Tool::Claude => "OMARCHY_AGENT_CLAUDE_HOME",
            Tool::Codex => "OMARCHY_AGENT_CODEX_HOME",
            Tool::Grok => "OMARCHY_AGENT_GROK_HOME",
        };
        vec![(tool.home_env(), None), (pin, Some(OsString::new()))]
    } else {
        vec![(tool.home_env(), Some(extra.folder.clone().into()))]
    };
    Account {
        tool,
        label: Some(extra.label.clone()),
        home: extra.folder.clone(),
        env,
    }
}

/// All accounts, default one first for each tool. A listed folder that is
/// already the default just gives the default its label; missing folders are
/// skipped. With `only`, the other tools are not even looked up.
pub fn accounts(extras: &[Extra], only: Option<Tool>) -> Vec<Account> {
    let tools: Vec<Tool> = Tool::ALL
        .into_iter()
        .filter(|&t| only.is_none_or(|wanted| wanted == t))
        .collect();
    with_extras(&tools, default_account, extras)
}

/// The list-building part of `accounts`. Taking the lookup of the default
/// account as a function lets the tests supply their own.
fn with_extras(
    tools: &[Tool],
    default_of: impl Fn(Tool) -> Account,
    extras: &[Extra],
) -> Vec<Account> {
    let mut all = Vec::new();
    for &tool in tools {
        let mut default = default_of(tool);
        let default_folder = paths::normalize(&default.home);
        let mut seen = vec![default_folder.clone()];
        let mut others = Vec::new();
        for extra in extras
            .iter()
            .filter(|e| e.tool == tool && e.folder.is_dir())
        {
            let folder = paths::normalize(&extra.folder);
            if folder == default_folder && default.label.is_none() {
                default.label = Some(extra.label.clone());
            } else if !seen.contains(&folder) {
                seen.push(folder);
                others.push(extra_account(extra));
            }
        }
        all.push(default);
        all.append(&mut others);
    }
    all
}

/// Check one account.
pub fn query(account: &Account) -> Vec<Row> {
    let Some(program) = process::find_program(account.tool.command()) else {
        return only(Outcome::NotInstalled);
    };
    let launch = Launch {
        program,
        env: account.env.clone(),
    };
    match account.tool {
        Tool::Claude => claude(account, &launch),
        Tool::Codex => codex(account, &launch),
        Tool::Grok => grok(account, &launch),
    }
}

// ------------------------------------------------------------------- logins

/// The vendor's own command that signs this account in.
fn sign_in(account: &Account) -> Row {
    let command = match account.tool {
        Tool::Claude => "claude auth login",
        Tool::Codex => "codex login",
        Tool::Grok => "grok login",
    };
    let variable = account.tool.home_env();
    // With the variable set or removed for the query, the plain command in
    // another shell could sign in a different account.
    let chosen = account.env.iter().any(|(name, _)| *name == variable);
    let command = if chosen {
        in_environment(command, &account.env, cfg!(windows))
    } else if account.tool == Tool::Claude {
        format!("{command} (or /login inside Claude Code)")
    } else {
        command.to_string()
    };
    Row {
        outcome: Outcome::SignIn(command),
    }
}

/// `command` with the variables the query ran with: a POSIX shell line, or on
/// Windows, where shells differ, words. The Omarchy variables are Linux only.
/// A path is given exactly or not at all.
fn in_environment(command: &str, env: &[(&str, Option<OsString>)], windows: bool) -> String {
    let (mut unset, mut set, mut words) = (String::new(), String::new(), Vec::new());
    for (name, value) in env {
        let exact = |v: &OsString| {
            v.to_str()
                .filter(|v| !v.chars().any(char::is_control))
                .map(str::to_string)
        };
        let value = match value.as_ref().map(exact) {
            // Not text that can be printed as it is, so no line to paste.
            Some(None) => {
                return format!("with {name} set to this account's folder, run {command}")
            }
            value => value.flatten(),
        };
        if windows {
            if !name.starts_with("OMARCHY_") {
                words.push(match value {
                    Some(value) => format!("{name} set to {value}"),
                    None => format!("{name} unset"),
                });
            }
            continue;
        }
        match value {
            Some(value) if value.is_empty() => set.push_str(&format!("{name}= ")),
            Some(value) => set.push_str(&format!("{name}={} ", shell_word(&value))),
            None => unset.push_str(&format!("-u {name} ")),
        }
    }
    if windows {
        return format!("{command}, with {}", words.join(" and "));
    }
    if !unset.is_empty() {
        unset = format!("env {unset}");
    }
    format!("{unset}{set}{command}")
}

/// A path as one shell word. One under the home folder starts with a `~` that
/// the shell expands, so it must stay outside any quotes.
fn shell_word(path: &str) -> String {
    let home = paths::home();
    let short = paths::tilde(path);
    let path = match home.to_str() {
        Some(home) if path == home => return "~".to_string(),
        // Only a whole folder name may stand behind the tilde.
        _ if short.starts_with("~/") => short.as_str(),
        _ => path,
    };
    let plain = |s: &str| s.chars().all(|c| c.is_alphanumeric() || "/._-".contains(c));
    let quoted = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    match path.strip_prefix("~/") {
        Some(rest) if plain(rest) => path.to_string(),
        Some(rest) => format!("~/{}", quoted(rest)),
        None if plain(path) => path.to_string(),
        None => quoted(path),
    }
}

fn not_signed_in(account: &Account) -> Vec<Row> {
    let mut rows = only(Outcome::NotSignedIn);
    rows.push(sign_in(account));
    rows
}

/// Whether a CLI's error text says the login is missing or no longer works.
/// Only what the CLI printed or replied is looked at.
fn login_failed(text: &str) -> bool {
    login_failed_so_far(text, false)
}

/// `login_failed` for a text that may be cut off, when `more` of it follows: a
/// match that the next characters could undo waits for them.
fn login_failed_so_far(text: &str, more: bool) -> bool {
    const SIGNS: [&str; 19] = [
        "login expired",
        "authentication_error",
        "authentication required",
        "authentication failed",
        "not logged in",
        "not signed in",
        "log in again",
        "sign in again",
        "login again",
        "please log in",
        "please sign in",
        "please run /login",
        "token has expired",
        "token expired",
        "token_expired",
        "session expired",
        "session has expired",
        "login has expired",
        "invalid_grant",
    ];
    let text = text.to_ascii_lowercase();
    SIGNS.iter().any(|sign| text.contains(sign))
        || says_401(&text, more)
        || says_to_sign_in(&text, more)
}

/// `login_failed` for an error reply. It is looked at whole, for codes and
/// numbers, and string by string: written out as JSON, a quote or line break in
/// a message is escaped, which hides an instruction.
fn error_says_login_failed(error: &Value) -> bool {
    fn in_strings(value: &Value) -> bool {
        match value {
            Value::String(text) => login_failed(text),
            Value::Array(items) => items.iter().any(in_strings),
            Value::Object(fields) => fields.values().any(in_strings),
            _ => false,
        }
    }
    login_failed(&error.to_string()) || in_strings(error)
}

/// An instruction to run a vendor's login command. The command's name alone
/// also turns up in complaints about other things.
fn says_to_sign_in(text: &str, more: bool) -> bool {
    const COMMANDS: [&str; 3] = ["claude auth login", "codex login", "grok login"];
    const BEFORE: [&str; 3] = ["run", "sign in with", "log in with"];
    COMMANDS.iter().any(|command| {
        text.match_indices(command).any(|(at, _)| {
            // A backslash is left where a line of JSON escapes a quote.
            let before =
                text[..at].trim_end_matches(|c: char| c.is_whitespace() || ":`'\"\\".contains(c));
            // `codex login status` checks a login; it does not make one.
            let after = &text[at + command.len()..];
            !after.starts_with(" status")
                && !(more && " status".starts_with(after))
                && BEFORE.iter().any(|words| before.ends_with(words))
        })
    })
}

/// The HTTP status 401, as a whole number and said to be a status: not part of
/// 4010, and not a count or an id that happens to be 401.
fn says_401(text: &str, more: bool) -> bool {
    const BEFORE: [&str; 6] = [
        "http",
        "http/1.1",
        "http/2",
        "status",
        "status code",
        "status_code",
    ];
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    text.match_indices("401").any(|(at, code)| {
        let (before, after) = (&text[..at], &text[at + code.len()..]);
        // The next character may make it a longer number.
        let unfinished = more && after.is_empty();
        if unfinished || digit(before.chars().last()) || digit(after.chars().next()) {
            return false;
        }
        let before = before.trim_end_matches([' ', ':', '=', '"']);
        after.starts_with(" unauthorized") || BEFORE.iter().any(|word| before.ends_with(word))
    })
}

// ------------------------------------------------------------------ Claude

const FIVE_HOURS: f64 = 300.0;
const WEEK: f64 = 10_080.0;

/// Reply key, window name, window length in minutes.
const CLAUDE_WINDOWS: [(&str, &str, f64); 4] = [
    ("five_hour", "5-hour", FIVE_HOURS),
    ("seven_day", "weekly", WEEK),
    ("seven_day_opus", "weekly Opus", WEEK),
    ("seven_day_sonnet", "weekly Sonnet", WEEK),
];

/// A warning about the account as a whole, not one window.
fn note(code: Code, text: impl Into<String>) -> Row {
    Row {
        outcome: Outcome::Note(Warning::new(code, text)),
    }
}

/// Something a reply should have held and did not. `field` is its name there.
fn missing(what: &str, field: &str, scope: Option<&str>) -> Row {
    let text = format!("the reply has no {what} (field {field}), which ai-stat expects");
    Row {
        outcome: Outcome::Note(Warning {
            scope: scope.map(str::to_string),
            ..Warning::new(Code::FieldMissing, text)
        }),
    }
}

/// Something a reply holds in a form that cannot be read.
fn unreadable(what: &str, field: &str, scope: Option<&str>) -> Row {
    let text = format!("the reply's {what} (field {field}) cannot be read");
    Row {
        outcome: Outcome::Note(Warning {
            scope: scope.map(str::to_string),
            ..Warning::new(Code::InvalidReading, text)
        }),
    }
}

/// For a value that could not be used: `raw` says whether the reply left it out
/// (or sent null) or sent something else.
fn lacking(raw: &Value, what: &str, field: &str, scope: Option<&str>) -> Row {
    if raw.is_null() {
        missing(what, field, scope)
    } else {
        unreadable(what, field, scope)
    }
}

/// Claude's percentage may go by any of `names`: the first that holds a number,
/// with the name it went by. Failing that, the first that holds anything, so
/// that a diagnostic names what was actually sent.
fn percentage<'a>(w: &'a Value, names: &[&'static str]) -> (Option<f64>, &'static str, &'a Value) {
    let sent = |name: &&'static str| (json::number(&w[*name]), *name, &w[*name]);
    let all = || names.iter().map(sent);
    all()
        .find(|(number, ..)| number.is_some())
        .or_else(|| all().find(|(.., raw)| !raw.is_null()))
        .unwrap_or_else(|| sent(&names[0]))
}

/// A per-model weekly limit: the model's name, the percentage as `percentage`
/// gives it, and the reset time as sent.
struct Scoped {
    name: String,
    used: Option<f64>,
    field: &'static str,
    raw_used: Value,
    raw_reset: Value,
}

/// The per-model weekly limits, from either place Claude puts them.
fn claude_scoped(data: &Value) -> Vec<Scoped> {
    let limits = &data["rateLimits"];
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let named = list(&limits["model_scoped"])
        .into_iter()
        .map(|w| (w["display_name"].clone(), w));
    let listed = list(&limits["limits"])
        .into_iter()
        .chain(list(&data["limits"]))
        .filter(|w| w["kind"] == "weekly_scoped")
        .map(|w| (w["scope"]["model"]["display_name"].clone(), w));
    let mut found: Vec<Scoped> = Vec::new();
    for (name, w) in named.chain(listed) {
        let Some(name) = json::text(&name).map(crate::util::printable) else {
            continue;
        };
        if found.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let (used, field, raw_used) =
            percentage(&w, &["utilization", "used_percentage", "percent"]);
        found.push(Scoped {
            name,
            used,
            field,
            raw_used: raw_used.clone(),
            raw_reset: w["resets_at"].clone(),
        });
    }
    found
}

fn claude(account: &Account, launch: &Launch) -> Vec<Row> {
    let out = process::run(launch, &["auth", "status", "--json"], STATUS_TIMEOUT);
    let has_key = |o: &Value| o.get("loggedIn").is_some();
    let status = json::extract_object(&out.stdout, has_key)
        .or_else(|| json::extract_object(&out.stderr, has_key));
    if status
        .as_ref()
        .is_some_and(|s| !json::truthy(&s["loggedIn"]))
    {
        return not_signed_in(account);
    }
    // Whether either status command or anything in the exchange said the login
    // is refused. A status that reports a login does not settle it.
    let mut refused = login_failed(&out.combined());
    let usage = claude_usage(launch, &mut refused);

    // "Login method: Claude Pro account" is the only part of the text status we
    // use; everything else in it (email, organisation) is never shown.
    let login = status.as_ref().and_then(|_| {
        let out = process::run(launch, &["auth", "status", "--text"], STATUS_TIMEOUT);
        refused |= login_failed(&out.combined());
        line_after(&out.combined(), "Login method:")
    });
    let mut rows = claude_rows(usage, login);
    flag_cached(&mut rows, paths::env_var(NO_NONESSENTIAL));
    // A reading in the end means whatever was refused earlier has recovered.
    if refused && !has_reading(&rows) {
        rows.push(sign_in(account));
    }
    rows
}

/// A percentage read just now: an empty reply or a logged figure is no proof
/// that the login works.
fn has_reading(rows: &[Row]) -> bool {
    rows.iter()
        .any(|r| matches!(&r.outcome, Outcome::Limit(x) if x.used.is_some() && !x.stale))
}

const NO_NONESSENTIAL: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";

/// With that variable set, Claude Code may answer from what it fetched earlier.
fn flag_cached(rows: &mut Vec<Row>, variable: Option<OsString>) {
    let set = variable.is_some_and(|v| {
        let v = v.to_string_lossy().trim().to_ascii_lowercase();
        !["", "0", "false", "no", "off"].contains(&v.as_str())
    });
    let mut read = false;
    for row in rows.iter_mut() {
        if let Outcome::Limit(r) = &mut row.outcome {
            if set {
                r.source = "Claude Code get_usage, possibly cached".to_string();
                read = true;
            }
        }
    }
    if read {
        rows.push(note(
            Code::PossiblyCached,
            format!("{NO_NONESSENTIAL} is set, so these numbers may be cached"),
        ));
    }
}

/// A quiet line for `-v`.
fn detail(text: impl Into<String>) -> Row {
    Row {
        outcome: Outcome::Detail(text.into()),
    }
}

/// Credits Claude reports beside its limits. It has no field for reset grants
/// (see docs/DESIGN.md). Both of these were empty when looked at, so only the
/// balance in the same shape as `spend.used` is read as a figure.
fn claude_credits(limits: &Value) -> Vec<Row> {
    let mut rows = Vec::new();
    if json::truthy(&limits["promo_credits"]) {
        rows.push(detail("reports promotional credits"));
    }
    let balance = &limits["spend"]["balance"];
    if !balance.is_null() {
        let money = json::number(&balance["amount_minor"]).zip(balance["exponent"].as_u64());
        let figure = match (money, json::text(&balance["currency"])) {
            (Some((minor, exponent @ 0..=4)), Some(currency)) => format!(
                " of {:.*} {}",
                exponent as usize,
                minor / 10f64.powi(exponent as i32),
                crate::util::printable(currency)
            ),
            _ => String::new(),
        };
        rows.push(detail(format!("reports a usage credit balance{figure}")));
    }
    rows
}

fn claude_rows(usage: Option<Value>, login: Option<String>) -> Vec<Row> {
    let ok = usage.as_ref().is_some_and(|u| json::truthy(&u["ok"]));
    let data = usage.unwrap_or(Value::Null);
    let subscription = json::text(&data["subscriptionType"]).map(str::to_string);
    let login = login.unwrap_or_else(|| "n/a".to_string());
    let plan = subscription.clone().unwrap_or_else(|| login.clone());

    let limits = &data["rateLimits"];
    let available = json::truthy(&data["rateLimitsAvailable"]);
    if !(ok && available && limits.is_object()) {
        let (code, why) = if !ok {
            (
                Code::QueryFailed,
                "n/a (Claude Code usage query failed)".to_string(),
            )
        } else if available {
            // Limits apply to this login, so their absence is a failed fetch.
            (
                Code::QueryFailed,
                "n/a (Claude Code could not fetch the plan limits; if \
                 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set, unset it)"
                    .to_string(),
            )
        } else {
            (
                Code::NoLimits,
                format!("n/a (Claude Code reports no plan limits for this login: {plan})"),
            )
        };
        return only(Outcome::Problem(code, why));
    }
    let extra = if limits["extra_usage"].is_object() {
        &limits["extra_usage"]
    } else {
        &data["extraUsage"]
    };
    let extra_on = json::truthy(&extra["is_enabled"]);
    let extra_spent = extra_on && json::number(&extra["used_credits"]).is_some_and(|c| c > 0.0);
    let per_token = if extra_spent {
        "YES (extra usage credits have been used)"
    } else if subscription.is_some() {
        "no (subscription)"
    } else {
        "CHECK (no subscription seen)"
    };
    let reading = |window: &str, used, resets_at, minutes| Reading {
        plan: plan.clone(),
        window: window.to_string(),
        used,
        resets_at,
        window_minutes: Some(minutes),
        login: login.clone(),
        per_token: per_token.to_string(),
        source: "Claude Code get_usage, live".to_string(),
        ..Reading::default()
    };
    let mut rows = Vec::new();
    let mut windows = Vec::new();
    let mut gaps = Vec::new();
    // These plans have both general limits. Others are not known to.
    let has_both = subscription
        .as_deref()
        .is_some_and(|s| ["pro", "max", "team"].contains(&s.to_ascii_lowercase().as_str()));
    for (key, window, minutes) in CLAUDE_WINDOWS {
        let w = &limits[key];
        if !w.is_object() {
            // The per-model windows are there only on some plans.
            let expected = has_both && ["five_hour", "seven_day"].contains(&key);
            if expected || !w.is_null() {
                let what = format!("{window} limit");
                gaps.push(lacking(w, &what, &format!("rate_limits.{key}"), None));
            }
            continue;
        }
        let (used, field, raw_used) = percentage(w, &["utilization", "used_percentage"]);
        let resets_at = iso_field(&w["resets_at"]);
        if used.is_none() {
            let what = format!("percentage for the {window} limit");
            let field = format!("rate_limits.{key}.{field}");
            gaps.push(lacking(raw_used, &what, &field, None));
        }
        // An unused window has no reset time yet.
        if resets_at.is_none() && (used > Some(0.0) || !w["resets_at"].is_null()) {
            let what = format!("reset time for the {window} limit");
            let field = format!("rate_limits.{key}.resets_at");
            gaps.push(lacking(&w["resets_at"], &what, &field, None));
        }
        windows.push(window.to_ascii_lowercase());
        rows.push(Row::limit(reading(window, used, resets_at, minutes)));
    }
    for scoped in claude_scoped(&data) {
        let Scoped {
            name,
            used,
            field,
            raw_used,
            raw_reset,
        } = scoped;
        // Opus and Sonnet may also have their old fixed window.
        let fixed = format!("weekly {}", name.to_ascii_lowercase());
        if windows.contains(&fixed) {
            continue;
        }
        let resets_at = iso_field(&raw_reset);
        if used.is_none() {
            let what = format!("percentage for the weekly {name} limit");
            gaps.push(lacking(&raw_used, &what, field, Some(&name)));
        }
        if resets_at.is_none() && !raw_reset.is_null() {
            let what = format!("reset time for the weekly {name} limit");
            gaps.push(unreadable(&what, "resets_at", Some(&name)));
        }
        rows.push(Row::limit(Reading {
            scope: Some(name),
            ..reading("weekly", used, resets_at, WEEK)
        }));
    }
    if rows.is_empty() {
        rows.push(no_windows());
    }
    rows.extend(gaps);
    rows.extend(claude_credits(limits));
    if extra_on && !extra_spent {
        rows.push(note(
            Code::PaidFallback,
            "extra usage is switched on: past a plan limit, Claude Code continues at \
             pay-as-you-go prices",
        ));
    }
    rows
}

/// The reply was fine but listed no window.
fn no_windows() -> Row {
    Row {
        outcome: Outcome::Problem(
            Code::NoLimits,
            "n/a (no limit windows returned)".to_string(),
        ),
    }
}

/// Keep this check out of the session history, and skip hooks, plugins and MCP
/// servers: none of them is needed to read the limits.
const ISOLATION: [&str; 2] = ["--no-session-persistence", "--safe-mode"];

/// Whether a line of stderr says that one of `ISOLATION` is not known.
fn rejects_isolation(line: &str, _more: bool) -> bool {
    const SIGNS: [&str; 8] = [
        "unknown option",
        "unknown argument",
        "unknown flag",
        "unrecognized option",
        "unrecognized argument",
        "unsupported option",
        "unsupported flag",
        "unexpected argument",
    ];
    let line = line.to_ascii_lowercase();
    // The flag must be the thing rejected: named right after the error phrase,
    // with no more than a plural, a colon and quotes in between.
    SIGNS.iter().any(|sign| {
        line.match_indices(sign).any(|(at, _)| {
            let rest = &line[at + sign.len()..];
            let rest = rest.strip_prefix('s').unwrap_or(rest);
            let rest = rest.trim_start_matches([' ', ':', '\'', '"', '`', '‘', '“']);
            ISOLATION.iter().any(|flag| {
                rest.strip_prefix(flag)
                    .is_some_and(|end| !end.starts_with(|c: char| c == '-' || c.is_alphanumeric()))
            })
        })
    })
}

/// Ask over Claude Code's control channel. `None` if it never answered.
/// `refused` is set if an error reply or stderr says the login is refused.
fn claude_usage(launch: &Launch, refused: &mut bool) -> Option<Value> {
    let (reply, rejected) = claude_ask(launch, &ISOLATION, refused);
    // An older Claude Code exits on a flag it does not know: only then is it
    // asked again without them. Any other failure is left as a failure, as the
    // flags are what keep hooks, plugins and MCP servers from running.
    if reply.is_none() && rejected {
        return claude_ask(launch, &[], refused).0;
    }
    reply
}

/// One exchange. The flag says that stderr rejected an isolation flag.
fn claude_ask(launch: &Launch, extra: &[&str], refused: &mut bool) -> (Option<Value>, bool) {
    let request = |id: &str, subtype: &str| json!({"type": "control_request", "request_id": id, "request": {"subtype": subtype}});
    // `skip_behaviors` saves Claude Code a scan of local transcripts, whose
    // result is not used here. A version that does not know it ignores it.
    let quick = json!({"type": "control_request", "request_id": "u1",
        "request": {"subtype": "get_usage", "skip_behaviors": true}});
    let mut account_type = Value::Null;
    let args = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ];
    let args: Vec<&str> = args.iter().chain(extra).copied().collect();
    let (reply, [complained, rejected]) = process::converse(
        launch,
        &args,
        QUERY_TIMEOUT,
        &request("init1", "initialize"),
        [login_failed_so_far, rejects_isolation],
        |message, stdin| {
            if message["type"] != "control_response" {
                return None;
            }
            let response = &message["response"];
            let body = &response["response"];
            if response["subtype"] == "error" {
                *refused |= error_says_login_failed(&response["error"]);
            }
            match response["request_id"].as_str() {
                Some("init1") => {
                    account_type = body["account"]["subscriptionType"].clone();
                    stdin.send(&quick);
                    None
                }
                // Should a version reject the extra field, ask plainly.
                Some("u1") if response["subtype"] == "error" => {
                    stdin.send(&request("u2", "get_usage"));
                    None
                }
                Some("u1" | "u2") => {
                    let mut subscription = &body["subscription_type"];
                    if !json::truthy(subscription) {
                        subscription = &account_type;
                    }
                    Some(json!({
                        "ok": response["subtype"] == "success",
                        "rateLimitsAvailable": json::truthy(&body["rate_limits_available"]),
                        "rateLimits": body["rate_limits"],
                        "limits": body["limits"],
                        "extraUsage": body["extra_usage"],
                        "subscriptionType": subscription,
                    }))
                }
                _ => None,
            }
        },
    );
    *refused |= complained;
    (reply, rejected)
}

// ------------------------------------------------------------------- Codex

fn codex(account: &Account, launch: &Launch) -> Vec<Row> {
    let status = process::run(launch, &["login", "status"], STATUS_TIMEOUT).combined();
    let signed_in = status.contains("Logged in");
    if !signed_in && status.contains("Not logged in") {
        return not_signed_in(account);
    }
    // Codex prints part of an API key in this line; replace the whole thing.
    let mut login = line_after(&status, "Logged in using ").unwrap_or_else(|| "n/a".to_string());
    if login.to_ascii_lowercase().contains("api key") {
        login = "API key".to_string();
    }
    let per_token = if login == "API key" {
        "YES (API key login)"
    } else {
        "no (subscription)"
    };
    let mut refused = login_failed(&status);
    let (live, source) = if signed_in {
        let live = codex_limits(launch, &mut refused);
        (live, "account/rateLimits/read, live")
    } else {
        (None, "")
    };

    let base = Reading {
        login,
        per_token: per_token.to_string(),
        source: source.to_string(),
        ..Reading::default()
    };
    let has_limits = |d: &Value| {
        json::truthy(&d["rateLimits"])
            || d["rateLimitsByLimitId"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
    };
    let rows = match live.filter(|d| json::truthy(&d["ok"]) && has_limits(d)) {
        Some(data) => live_rows(&data, &base),
        None => codex_fallback(account, &base),
    };
    let mut rows = rows;
    if refused && !has_reading(&rows) {
        rows.push(sign_in(account));
    }
    rows
}

/// The rows when the live query gave nothing to show: what Codex last wrote in
/// its logs.
fn codex_fallback(account: &Account, base: &Reading) -> Vec<Row> {
    let rows = snapshot_rows(&latest_snapshots(&account.home), base);
    if !rows.iter().any(|r| matches!(r.outcome, Outcome::Limit(_))) {
        return only(Outcome::Problem(
            Code::QueryFailed,
            "n/a (live query failed and no local snapshot)".to_string(),
        ));
    }
    rows
}

/// Restrictions a bucket reports, whatever its percentage says. `scope` is the
/// bucket's name unless it is the general one; `stale` marks a logged reading.
fn bucket_notes(
    scope: Option<&str>,
    stale: bool,
    spend_control: &Value,
    reached: &Value,
) -> Vec<Row> {
    let when = if stale {
        "the last logged Codex reading says"
    } else {
        "Codex reports"
    };
    let bucket = scope.map_or(String::new(), |s| format!(" for {s}"));
    let restricted = |text| Row {
        outcome: Outcome::Note(Warning {
            scope: scope.map(str::to_string),
            stale,
            ..Warning::new(Code::UsageRestricted, text)
        }),
    };
    let mut notes = Vec::new();
    if spend_control == &Value::Bool(true) {
        notes.push(restricted(format!(
            "{when} a spend control has been reached{bucket}"
        )));
    }
    if let Some(kind) = json::text(reached) {
        let kind = crate::util::printable(kind);
        notes.push(restricted(format!(
            "{when} a limit has been reached{bucket} ({kind})"
        )));
    }
    notes
}

/// Credits can be spent once the plan limit is reached.
fn credits_note(has: &Value, unlimited: &Value, balance: &Value) -> Option<Row> {
    let unlimited = json::truthy(unlimited);
    if !json::truthy(has) && !unlimited {
        return None;
    }
    let balance = match json::text(balance) {
        _ if unlimited => " (unlimited)".to_string(),
        Some(b) => format!(" (balance {})", crate::util::printable(b)),
        None => String::new(),
    };
    Some(note(
        Code::PaidFallback,
        format!("credits are available{balance} and can be used past the plan limit"),
    ))
}

/// The general bucket from the two places a reply may hold it: `rateLimits`,
/// and the entry of the same id in `rateLimitsByLimitId`. The first wins, but a
/// windows are matched by length, whichever place each stands in: one it lacks
/// or gives no percentage for is taken from the second. A restriction or credit
/// either one reports counts.
fn general_bucket(own: &Value, listed: &Value) -> Value {
    let (Some(mine), true) = (own.as_object(), listed.is_object()) else {
        return if own.is_object() || !listed.is_object() {
            own.clone()
        } else {
            listed.clone()
        };
    };
    let mut merged = listed.clone();
    for (key, value) in mine {
        if !value.is_null() {
            merged[key.as_str()] = value.clone();
        }
    }
    merged[MERGED_WINDOWS] = merged_windows(own, listed);
    let either = |key: &str, value: bool| [own, listed].iter().any(|v| v[key] == value);
    if either("spendControlReached", true) {
        merged["spendControlReached"] = true.into();
    }
    for key in ["ordinaryUsageAllowed", "allowed"] {
        if either(key, false) {
            merged[key] = false.into();
        }
    }
    // An empty name is not a reading of either.
    for key in ["planType", "rateLimitReachedType"] {
        if json::text(&merged[key]).is_none() {
            merged[key] = listed[key].clone();
        }
    }
    let credits = [own, listed].into_iter().map(|v| &v["credits"]);
    if let Some(found) = credits
        .into_iter()
        .find(|c| json::truthy(&c["hasCredits"]) || json::truthy(&c["unlimited"]))
    {
        merged["credits"] = found.clone();
    }
    merged
}

/// The two places a Codex bucket has for windows.
const PLACES: [&str; 2] = ["primary", "secondary"];

/// Where `general_bucket` puts the windows of both sources, which can be more
/// than there are places.
const MERGED_WINDOWS: &str = "mergedWindows";

/// A live bucket's windows, each with the place it came from.
fn windows(bucket: &Value) -> Vec<(&str, &Value)> {
    match bucket[MERGED_WINDOWS].as_array() {
        Some(list) => list
            .iter()
            .filter_map(|w| Some((w[0].as_str()?, &w[1])))
            .collect(),
        None => PLACES
            .iter()
            .map(|&place| (place, &bucket[place]))
            .collect(),
    }
}

/// Every window of `own`, then those only `listed` has. Two are the same window
/// if their lengths agree; where a length is unknown, only the place can tell.
fn merged_windows(own: &Value, listed: &Value) -> Value {
    let usable = |w: &Value| json::number(&w["usedPercent"]).is_some();
    let length = |w: &Value| json::number(&w["windowDurationMins"]);
    let mut all: Vec<(&str, Value)> = PLACES
        .iter()
        .filter(|&&place| !own[place].is_null())
        .map(|&place| (place, own[place].clone()))
        .collect();
    let held = all.len();
    for place in PLACES {
        let other = &listed[place];
        if other.is_null() {
            continue;
        }
        let minutes = length(other);
        let mine = &all[..held];
        let same = mine
            .iter()
            .position(|(_, w)| minutes.is_some() && length(w) == minutes)
            .or_else(|| {
                mine.iter()
                    .position(|(at, w)| *at == place && (minutes.is_none() || length(w).is_none()))
            });
        match same {
            Some(i) if usable(other) && !usable(&all[i].1) => all[i] = (place, other.clone()),
            Some(_) => {}
            None => all.push((place, other.clone())),
        }
    }
    json!(all)
}

/// The rows for a live `account/rateLimits/read` reply: the general bucket
/// first, then every other bucket under its own name.
fn live_rows(data: &Value, base: &Reading) -> Vec<Row> {
    let empty = serde_json::Map::new();
    let by_id = data["rateLimitsByLimitId"].as_object().unwrap_or(&empty);
    let general_id = json::text(&data["rateLimits"]["limitId"])
        .unwrap_or("codex")
        .to_string();
    let listed = by_id.get(&general_id).unwrap_or(&Value::Null);
    let general = general_bucket(&data["rateLimits"], listed);
    let general = &general;
    let plan = json::text(&general["planType"])
        .or_else(|| json::text(&data["planType"]))
        .unwrap_or_default()
        .to_string();
    let banked = data["rateLimitResetCredits"]["availableCount"].as_u64();
    let credits = data["rateLimitResetCredits"]["credits"].as_array();
    let mut expiry: Vec<Timestamp> = credits
        .into_iter()
        .flatten()
        // One already used or expired is not among the available ones.
        .filter(|c| json::text(&c["status"]).is_none_or(|s| s.eq_ignore_ascii_case("available")))
        .filter_map(|c| unix_field(&c["expiresAt"]))
        .collect();
    expiry.sort();

    let mut buckets: Vec<(Option<String>, &Value)> = vec![(None, general)];
    for (key, bucket) in by_id {
        let id = json::text(&bucket["limitId"]).unwrap_or(key);
        if *key != general_id && id != general_id {
            let name = json::text(&bucket["limitName"]).unwrap_or(key);
            buckets.push((Some(crate::util::printable(name)), bucket));
        }
    }

    let mut rows = Vec::new();
    let mut notes = codex_gaps(&plan, &buckets);
    for (scope, bucket) in buckets {
        for (_, w) in windows(bucket) {
            if !json::truthy(w) {
                continue;
            }
            let minutes = json::number(&w["windowDurationMins"]);
            rows.push(Row::limit(Reading {
                plan: plan.clone(),
                window: window_name(minutes),
                window_minutes: minutes,
                scope: scope.clone(),
                used: json::number(&w["usedPercent"]),
                resets_at: unix_field(&w["resetsAt"]),
                banked_resets: banked,
                banked_expiry: expiry.clone(),
                ..base.clone()
            }));
        }
        notes.extend(bucket_notes(
            scope.as_deref(),
            false,
            &bucket["spendControlReached"],
            &bucket["rateLimitReachedType"],
        ));
    }
    if rows.is_empty() {
        rows.push(no_windows());
    } else if !rows.iter().any(
        |r| matches!(&r.outcome, Outcome::Limit(x) if x.scope.is_none() && x.window == "5-hour"),
    ) {
        rows.push(detail("reports no 5-hour limit window"));
    }
    // Only an explicit "no" counts; a missing value says nothing.
    let refused = [data, general].iter().any(|v| {
        ["ordinaryUsageAllowed", "allowed"]
            .iter()
            .any(|k| v[*k] == Value::Bool(false))
    });
    if refused {
        rows.push(note(
            Code::UsageRestricted,
            "Codex says included usage is not allowed right now, whatever percentage is left",
        ));
    }
    let credits = &general["credits"];
    rows.extend(credits_note(
        &credits["hasCredits"],
        &credits["unlimited"],
        &credits["balance"],
    ));
    rows.extend(notes);
    rows
}

/// What a live reply lacks. The general bucket is the first of `buckets`.
fn codex_gaps(plan: &str, buckets: &[(Option<String>, &Value)]) -> Vec<Row> {
    let mut gaps = Vec::new();
    for (scope, bucket) in buckets {
        let scope = scope.as_deref();
        let mut lengths = Vec::new();
        for (key, w) in windows(bucket) {
            if w.is_null() {
                continue;
            }
            let of = scope.map_or(String::new(), |s| format!(" of {s}"));
            if !w.is_object() {
                // A window of unknown length, as far as can be told.
                lengths.push(None);
                gaps.push(unreadable(&format!("{key} window{of}"), key, scope));
                continue;
            }
            let minutes = json::number(&w["windowDurationMins"]);
            let used = json::number(&w["usedPercent"]);
            lengths.push(minutes);
            let limit = format!("{} limit{of}", window_name(minutes));
            let mut lacks = |what: &str, field: &str| {
                let what = format!("{what} for the {limit}");
                let path = format!("{key}.{field}");
                gaps.push(lacking(&w[field], &what, &path, scope));
            };
            if minutes.is_none() {
                lacks("length", "windowDurationMins");
            }
            if used.is_none() {
                lacks("percentage", "usedPercent");
            }
            let reset = &w["resetsAt"];
            if unix_field(reset).is_none() && (used > Some(0.0) || !reset.is_null()) {
                lacks("reset time", "resetsAt");
            }
        }
        // These plans have a general weekly limit. A 5-hour one comes and goes,
        // and a window of unknown length may be the weekly one.
        // An empty or absent general bucket lacks it too.
        let name = super::plan_name(plan).to_ascii_lowercase();
        let weekly_expected = scope.is_none() && ["plus", "pro"].contains(&name.as_str());
        if weekly_expected && !lengths.iter().any(|&m| m.is_none() || m == Some(WEEK)) {
            gaps.push(missing("weekly limit", "rateLimits", None));
        }
    }
    gaps
}

/// The newest logged reading of one bucket.
struct Snapshot {
    limits: Value,
    at: Option<Timestamp>,
}

/// Rows from logged readings, all marked stale. The general bucket comes first.
fn snapshot_rows(snapshots: &[Snapshot], base: &Reading) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    for snapshot in snapshots {
        let limits = &snapshot.limits;
        let plan = json::text(&limits["plan_type"]).unwrap_or_default();
        let id = bucket_id(limits);
        let scope = (id != "codex")
            .then(|| crate::util::printable(json::text(&limits["limit_name"]).unwrap_or(&id)));
        for w in ["primary", "secondary"].map(|k| &limits[k]) {
            if !json::truthy(w) {
                continue;
            }
            let minutes = json::number(&w["window_minutes"]);
            rows.push(Row::limit(Reading {
                plan: plan.to_string(),
                window: window_name(minutes),
                window_minutes: minutes,
                scope: scope.clone(),
                used: json::number(&w["used_percent"]),
                resets_at: unix_field(&w["resets_at"]),
                observed_at: snapshot.at,
                stale: true,
                source: "local session log (stale)".to_string(),
                ..base.clone()
            }));
        }
        notes.extend(bucket_notes(
            scope.as_deref(),
            true,
            &limits["spend_control_reached"],
            &limits["rate_limit_reached_type"],
        ));
        let credits = &limits["credits"];
        notes.extend(credits_note(
            &credits["has_credits"],
            &credits["unlimited"],
            &credits["balance"],
        ));
    }
    rows.extend(notes);
    rows
}

fn bucket_id(limits: &Value) -> String {
    json::text(&limits["limit_id"])
        .unwrap_or("codex")
        .to_string()
}

/// Ask `codex app-server` over JSON-RPC. `None` if it never answered.
/// `refused` is set if an error reply or stderr says the login is refused.
fn codex_limits(launch: &Launch, refused: &mut bool) -> Option<Value> {
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": {"name": "ai-stat-checker", "title": "AI Stat Checker", "version": env!("CARGO_PKG_VERSION")}}});
    // Replies 2 and 3 may arrive in either order.
    let (mut limits, mut account) = (None, None);
    let (reply, [complained]) = process::converse(
        launch,
        &["app-server"],
        QUERY_TIMEOUT,
        &initialize,
        [login_failed_so_far],
        |message, stdin| {
            // Requests from the server also carry ids, but they have a method.
            if message.get("method").is_some() {
                return None;
            }
            if let Some(error) = message.get("error") {
                *refused |= error_says_login_failed(error);
            }
            match message["id"].as_u64() {
                // `account/rateLimitResetCredit/consume` must never be sent.
                Some(1) => {
                    if !json::truthy(&message["result"]) {
                        return Some(json!({"ok": false}));
                    }
                    stdin.send(&json!({"jsonrpc": "2.0", "method": "initialized"}));
                    stdin.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "account/rateLimits/read", "params": {}}));
                    stdin.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "account/read", "params": {"refreshToken": false}}));
                }
                Some(2) => limits = Some(message["result"].clone()),
                Some(3) => account = Some(message["result"].clone()),
                _ => {}
            }
            let (limits, account) = (limits.as_ref()?, account.as_ref()?);
            let mut reply = limits.clone();
            if reply.is_object() {
                reply["ok"] = Value::Bool(true);
                // An account reply without a plan leaves the one already there.
                if let Some(plan) = json::text(&account["account"]["planType"]) {
                    reply["planType"] = plan.into();
                }
            } else {
                reply = json!({"ok": false});
            }
            Some(reply)
        },
    );
    *refused |= complained;
    reply
}

/// Rollouts always looked at, and the most looked at while the general bucket
/// has not turned up.
const RECENT_ROLLOUTS: usize = 5;
const MOST_ROLLOUTS: usize = 50;

/// The newest `rate_limits` record with a window of each bucket in the most
/// recent rollouts, by the time written in the record. The general bucket comes
/// first. A record without a window never replaces one with; it is added after
/// them when newer, for the restrictions and credits it may report.
fn latest_snapshots(home: &Path) -> Vec<Snapshot> {
    let mut files: Vec<_> =
        crate::sessions::codex_rollouts(home, &["sessions", "archived_sessions"])
            .into_iter()
            .map(|p| (fs::metadata(&p).and_then(|m| m.modified()).ok(), p))
            .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0)); // newest first
    files.truncate(MOST_ROLLOUTS);
    let mut newest: BTreeMap<(bool, String), Snapshot> = BTreeMap::new();
    let mut windowless: BTreeMap<(bool, String), Snapshot> = BTreeMap::new();
    let general = (false, "codex".to_string());
    for (n, (_, file)) in files.iter().enumerate() {
        if n >= RECENT_ROLLOUTS && newest.contains_key(&general) {
            break;
        }
        // Newest file first, so on equal times only a later line of the same
        // file replaces what is there.
        let mut here = std::collections::BTreeSet::new();
        crate::logs::for_each_object_where(
            file,
            |line| line.contains("\"rate_limits\""),
            |mut record| {
                let at = record["timestamp"].as_str().and_then(time::parse_iso);
                let Some(limits) = record
                    .get_mut("payload")
                    .and_then(|p| p.get_mut("rate_limits"))
                    .map(Value::take)
                    .filter(json::truthy)
                else {
                    return;
                };
                let id = bucket_id(&limits);
                let key = (id != "codex", id);
                if !["primary", "secondary"]
                    .iter()
                    .any(|k| json::truthy(&limits[*k]))
                {
                    if windowless.get(&key).is_none_or(|old| at > old.at) {
                        windowless.insert(key, Snapshot { limits, at });
                    }
                    return;
                }
                if newest
                    .get(&key)
                    .is_none_or(|old| at > old.at || (at == old.at && here.contains(&key)))
                {
                    here.insert(key.clone());
                    newest.insert(key, Snapshot { limits, at });
                }
            },
        );
    }
    windowless.retain(|key, bare| newest.get(key).is_none_or(|full| bare.at > full.at));
    newest
        .into_values()
        .chain(windowless.into_values())
        .collect()
}

// -------------------------------------------------------------------- Grok

fn grok(account: &Account, launch: &Launch) -> Vec<Row> {
    // Only the size of the login file is looked at, never its contents. Without
    // it `grok` is not run at all: what it does when signed out is not known.
    // The file proves nothing about the login, so it earns no hint.
    match fs::metadata(account.home.join("auth.json")) {
        Ok(file) if file.len() > 2 => {}
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            let why = format!("n/a (could not check for a Grok login: {})", e.kind());
            return only(Outcome::Problem(Code::QueryFailed, why));
        }
        _ => return only(Outcome::NotSignedIn),
    }
    let out = process::run(launch, &["usage", "--json"], STATUS_TIMEOUT);
    let ok = |o: &Value| o["status"] == "ok";
    match json::extract_object(&out.stdout, ok).or_else(|| json::extract_object(&out.stderr, ok)) {
        Some(usage) => {
            let mut rows = vec![grok_row(&usage)];
            rows.extend(grok_gaps(&usage));
            rows.extend(grok_mode(&usage["payAsYouGo"]));
            rows
        }
        None => {
            let (code, why) = grok_problem(&out.stdout, &out.stderr);
            let mut rows = only(Outcome::Problem(code, why));
            if login_failed(&out.stderr) || login_failed(&out.stdout) {
                rows.push(sign_in(account));
            }
            rows
        }
    }
}

/// Why `grok usage --json` gave no numbers, from what it printed.
fn grok_problem(stdout: &str, stderr: &str) -> (Code, String) {
    // The stock ("stable") edition has the command but not the feature. The
    // apostrophe is left out of the match, as it may be typeset either way.
    let unsupported = [stderr, stdout]
        .iter()
        .any(|text| text.contains("show your plan") && text.contains("usage here yet"));
    if unsupported {
        let why = "n/a (this Grok edition can't report plan usage; install the unified \
                   Grok build: https://docs.grok.com/build/overview)";
        return (Code::GrokUnsupported, why.to_string());
    }
    // What it wrote is never repeated: an error may quote a token or key.
    let why = if stderr.trim().is_empty() {
        "n/a (grok usage --json returned no usage data)"
    } else {
        "n/a (grok usage failed)"
    };
    (Code::QueryFailed, why.to_string())
}

/// The pay-as-you-go mode, as a neutral fact. What the labels mean is not
/// documented, so none of them raises a warning; only money spent does.
fn grok_mode(paid: &Value) -> Option<Row> {
    json::text(&paid["mode"]).map(|mode| {
        detail(format!(
            "pay-as-you-go mode \"{}\"",
            crate::util::printable(mode)
        ))
    })
}

/// What a reply lacks or holds unreadably. Grok leaves the percentage out while
/// nothing is used, so that is only `unknown_usage`, and it has no 5-hour limit
/// to miss.
fn grok_gaps(usage: &Value) -> Vec<Row> {
    let mut gaps = Vec::new();
    let period = &usage["period"];
    if !matches!(period.as_str(), Some("weekly" | "monthly")) {
        gaps.push(lacking(period, "limit period", "period", None));
    }
    let reset = &usage["resetsAt"];
    if iso_field(reset).is_none() {
        gaps.push(lacking(reset, "reset time", "resetsAt", None));
    }
    let used = &usage["usedPercent"];
    if json::number(used).is_none() && !used.is_null() {
        gaps.push(unreadable("percentage", "usedPercent", None));
    }
    gaps
}

fn grok_row(usage: &Value) -> Row {
    let plan = usage["plan"].as_str().unwrap_or_default().to_string();
    let spent = json::number(&usage["payAsYouGo"]["usedCents"]);
    let paid_cents = spent.unwrap_or(0.0);
    Row::limit(Reading {
        window: match usage["period"].as_str() {
            Some(period @ ("weekly" | "monthly")) => period.to_string(),
            _ => "unknown".to_string(),
        },
        // A month's length varies, and an unnamed period's is not known.
        window_minutes: (usage["period"] == "weekly").then_some(WEEK),
        used: json::number(&usage["usedPercent"]),
        resets_at: iso_field(&usage["resetsAt"]),
        paid_cents,
        login: format!("Grok {plan}"),
        per_token: match spent {
            Some(c) if c > 0.0 => format!("YES (${:.2} spent)", c / 100.0),
            Some(_) => "no ($0.00 spent)".to_string(),
            None => "unknown (spending not reported)".to_string(),
        },
        source: "grok usage --json, live".to_string(),
        plan,
        ..Reading::default()
    })
}

// ------------------------------------------------------------------ sample

/// Made-up replies for `--demo`, read the way real ones are.
pub(super) fn sample(now: Timestamp) -> Vec<(Tool, Vec<Row>)> {
    let at = |minutes: i64| {
        let later = jiff::SignedDuration::from_mins(minutes);
        now.checked_add(later).unwrap_or(now)
    };
    let window =
        |used: u64, minutes: i64| json!({"utilization": used, "resets_at": time::iso(at(minutes))});
    let claude = json!({"ok": true, "rateLimitsAvailable": true, "subscriptionType": "pro",
        "rateLimits": {"five_hour": window(18, 162), "seven_day": window(31, 5940),
            "model_scoped": [{"display_name": "Fable", "utilization": 55,
                "resets_at": time::iso(at(5940))}]}});
    let bucket = |used: u64, length: u64, minutes: i64| {
        json!({"usedPercent": used, "windowDurationMins": length,
            "resetsAt": at(minutes).as_second()})
    };
    let codex = json!({"rateLimits": {"planType": "plus",
        "primary": bucket(3, 300, 132), "secondary": bucket(22, 10_080, 6900)}});
    let login = Reading {
        login: "ChatGPT".to_string(),
        per_token: "no (subscription)".to_string(),
        source: "account/rateLimits/read, live".to_string(),
        ..Reading::default()
    };
    let grok = json!({"status": "ok", "plan": "Premium", "period": "weekly",
        "usedPercent": 46, "resetsAt": time::iso(at(1260)),
        "payAsYouGo": {"usedCents": 0}});
    vec![
        (
            Tool::Claude,
            claude_rows(Some(claude), Some("Claude Pro account".to_string())),
        ),
        (Tool::Codex, live_rows(&codex, &login)),
        (Tool::Grok, vec![grok_row(&grok)]),
    ]
}

// ----------------------------------------------------------------- helpers

fn iso_field(v: &Value) -> Option<Timestamp> {
    json::text(v).and_then(time::parse_iso)
}

/// Codex gives reset times in Unix seconds.
fn unix_field(v: &Value) -> Option<Timestamp> {
    json::number(v).and_then(time::from_unix_secs)
}

/// The rest of the line following `marker`.
fn line_after(text: &str, marker: &str) -> Option<String> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let line = rest.trim_start().lines().next()?.trim();
    (!line.is_empty()).then(|| crate::util::printable(line))
}

fn window_name(minutes: Option<f64>) -> String {
    match minutes {
        None => "window".to_string(),
        Some(300.0) => "5-hour".to_string(),
        Some(10080.0) => "weekly".to_string(),
        Some(m) if m % 1440.0 == 0.0 => format!("{}-day", m / 1440.0),
        Some(m) if m % 60.0 == 0.0 => format!("{}-hour", m / 60.0),
        Some(m) => format!("{m}-min"),
    }
}

/// Query every account at once, one thread each. Scoped threads may borrow
/// `accounts`, because the scope ends before it does.
pub fn query_all(accounts: &[Account]) -> Vec<Vec<Row>> {
    thread::scope(|scope| {
        let running: Vec<_> = accounts
            .iter()
            .map(|a| scope.spawn(move || query(a)))
            .collect();
        running
            .into_iter()
            .map(|t| {
                t.join().unwrap_or_else(|_| {
                    let why = "n/a (query crashed)".to_string();
                    only(Outcome::Problem(Code::QueryFailed, why))
                })
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readings(rows: &[Row]) -> Vec<&Reading> {
        rows.iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Limit(x) => Some(x),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn extra_accounts_become_their_own_rows() {
        use crate::sessions::testing::TempDir;
        let dir = TempDir::new("accounts");
        dir.raw("main/x", "");
        dir.raw("work/x", "");
        let extra = |label: &str, folder: &str| Extra {
            tool: Tool::Codex,
            label: label.to_string(),
            folder: dir.path().join(folder),
        };
        let default_of = |tool: Tool| Account {
            tool,
            label: None,
            home: dir.path().join("main"),
            env: Vec::new(),
        };
        let listed = [
            extra("gone", "missing"),
            extra("work", "work"),
            extra("again", "work"),
            extra("mine", "main"),
        ];
        let only = with_extras(&[Tool::Codex], default_of, &listed);
        assert!(only.len() == 2 && only.iter().all(|a| a.tool == Tool::Codex));

        let all = with_extras(&Tool::ALL, default_of, &listed);
        let codex: Vec<_> = all.iter().filter(|a| a.tool == Tool::Codex).collect();
        // Default (now labelled) plus one extra; missing and repeated skipped.
        assert_eq!(all.len(), 4);
        assert_eq!(codex.len(), 2);
        assert_eq!(codex[0].label.as_deref(), Some("mine"));
        assert_eq!(codex[1].label.as_deref(), Some("work"));
        assert_eq!(
            codex[1].env,
            [("CODEX_HOME", Some(dir.path().join("work").into()))]
        );
    }

    #[test]
    fn listing_the_builtin_folder_keeps_it_implicit() {
        let extra = Extra {
            tool: Tool::Claude,
            label: "main".to_string(),
            folder: Tool::Claude.builtin_home(),
        };
        let account = extra_account(&extra);
        assert!(account.env.contains(&("CLAUDE_CONFIG_DIR", None)));
        assert!(account
            .env
            .contains(&("OMARCHY_AGENT_CLAUDE_HOME", Some(OsString::new()))));
    }

    #[cfg(unix)]
    #[test]
    fn an_older_claude_without_the_new_flags_still_answers() {
        use crate::sessions::testing::TempDir;
        use std::os::unix::fs::PermissionsExt;
        // Stands in for `claude`: rejects the flags, otherwise answers.
        let script = r#"#!/bin/sh
case "$*" in *--safe-mode*) echo "error: unknown option '--safe-mode'" >&2; exit 1 ;; esac
read x
echo '{"type":"control_response","response":{"request_id":"init1","response":{}}}'
read x
echo '{"type":"control_response","response":{"request_id":"u1","subtype":"success","response":{}}}'
"#;
        let dir = TempDir::new("old-claude");
        dir.raw("claude", script);
        let program = dir.path().join("claude");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let launch = Launch {
            program,
            env: Vec::new(),
        };
        let entry = claude_usage(&launch, &mut false).expect("answered on the second try");
        assert_eq!(entry["ok"], true);
    }

    #[test]
    fn only_a_rejected_isolation_flag_counts() {
        for line in [
            "error: unknown option '--safe-mode'",
            "error: unexpected argument '--no-session-persistence' found",
            "claude: unrecognized option `--safe-mode`",
            "Unknown argument: --safe-mode",
            "error: unrecognized arguments: --no-session-persistence --safe-mode",
        ] {
            assert!(rejects_isolation(line, false), "{line}");
        }
        for line in [
            "error: unknown option '--verbose' (given with --safe-mode)",
            "--safe-mode: unknown option '--verbose'",
            "error: unknown option '--safe-mode-level'",
        ] {
            assert!(!rejects_isolation(line, false), "{line}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_is_not_asked_without_isolation_after_another_failure() {
        use crate::sessions::testing::TempDir;
        for (name, complaint) in [
            ("silent", ""),
            ("network", "network unreachable"),
            ("auth", "Please run /login"),
            ("other-flag", "error: unknown option '--verbose'"),
            ("mention", "crashed while applying --safe-mode"),
            (
                "both-on-a-line",
                "error: unknown option '--verbose' (given with --safe-mode)",
            ),
        ] {
            let dir = TempDir::new(&format!("claude-fails-{name}"));
            let asked = dir.path().join("asked");
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\necho \"{complaint}\" >&2\nexit 1\n",
                asked.display()
            );
            let (_, launch) = stand_in_cli(&dir, Tool::Claude, &script);
            assert_eq!(claude_usage(&launch, &mut false), None);
            let calls = fs::read_to_string(asked).unwrap();
            assert_eq!(calls.lines().count(), 1, "{name}: {calls}");
            assert!(calls.contains("--safe-mode"), "{calls}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_skip_behaviors_is_asked_again_without_it() {
        use crate::sessions::testing::TempDir;
        use std::os::unix::fs::PermissionsExt;
        // Stands in for `claude`: refuses the extra field, answers the plain
        // request under the id u2.
        let script = r#"#!/bin/sh
read x
echo '{"type":"control_response","response":{"request_id":"init1","response":{}}}'
read x
case "$x" in *skip_behaviors*) ;; *) exit 1 ;; esac
echo '{"type":"control_response","response":{"request_id":"u1","subtype":"error","error":"unknown field"}}'
read x
case "$x" in *skip_behaviors*) exit 1 ;; *'"u2"'*) ;; *) exit 1 ;; esac
echo '{"type":"control_response","response":{"request_id":"u2","subtype":"success","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":7}}}}}'
"#;
        let dir = TempDir::new("strict-claude");
        dir.raw("claude", script);
        let program = dir.path().join("claude");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let launch = Launch {
            program,
            env: Vec::new(),
        };
        let rows = claude_rows(claude_usage(&launch, &mut false), None);
        assert_eq!(readings(&rows)[0].used, Some(7.0));
    }

    #[test]
    fn restrictions_name_their_bucket_and_age() {
        let restrictions = |rows: &[Row]| -> Vec<(Option<String>, bool)> {
            rows.iter()
                .filter_map(|r| match &r.outcome {
                    Outcome::Note(w) if w.code == Code::UsageRestricted => {
                        Some((w.scope.clone(), w.stale))
                    }
                    _ => None,
                })
                .collect()
        };
        let window = json!({"usedPercent": 100, "windowDurationMins": 300});
        let live = json!({"rateLimits": {"limitId": "codex", "primary": window,
                "rateLimitReachedType": "primary"},
            "rateLimitsByLimitId": {"spark": {"limitId": "spark", "limitName": "Spark",
                "primary": window, "spendControlReached": true}}});
        assert_eq!(
            restrictions(&live_rows(&live, &codex_base())),
            [(None, false), (Some("Spark".to_string()), false)]
        );
        let logged = Snapshot {
            limits: json!({"limit_id": "codex", "rate_limit_reached_type": "primary"}),
            at: None,
        };
        assert_eq!(
            restrictions(&snapshot_rows(&[logged], &codex_base())),
            [(None, true)]
        );
    }

    #[test]
    fn claude_reply_to_rows() {
        let usage = json!({"ok": true, "rateLimitsAvailable": true, "subscriptionType": "pro",
            "rateLimits": {
                "five_hour": {"utilization": 0, "resets_at": "2026-12-29T23:00:00.000+00:00"},
                "seven_day": {"used_percentage": 12.5, "resets_at": null},
                "seven_day_opus": null}});
        let rows = claude_rows(Some(usage), Some("Claude Pro account".into()));
        let r = readings(&rows);
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].window.as_str(), r[0].used), ("5-hour", Some(0.0)));
        assert_eq!((r[1].used, r[1].resets_at), (Some(12.5), None));
        assert_eq!(r[0].per_token, "no (subscription)");

        let failed = claude_rows(None, None);
        assert!(
            matches!(&failed[0].outcome, Outcome::Problem(Code::QueryFailed, p) if p.contains("failed"))
        );
    }

    fn notes(rows: &[Row]) -> Vec<Code> {
        rows.iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Note(w) => Some(w.code),
                _ => None,
            })
            .collect()
    }

    fn claude_data(rate_limits: Value) -> Value {
        json!({"ok": true, "rateLimitsAvailable": true, "subscriptionType": "pro",
            "rateLimits": rate_limits})
    }

    #[test]
    fn claude_per_model_limits_from_both_places() {
        let rows = claude_rows(
            Some(claude_data(json!({
                "seven_day_opus": {"utilization": 1},
                "model_scoped": [{"display_name": "Fable", "utilization": 92},
                    {"display_name": "Opus", "utilization": 1}],
                "limits": [
                    {"kind": "weekly_scoped", "percent": 92,
                        "scope": {"model": {"display_name": "Fable"}}},
                    {"kind": "weekly_scoped", "percent": 40,
                        "resets_at": "2026-12-29T23:00:00Z",
                        "scope": {"model": {"display_name": "Haiku"}}},
                    {"kind": "weekly_all", "percent": 3}]}))),
            None,
        );
        let got: Vec<_> = readings(&rows)
            .iter()
            .map(|r| (r.window.clone(), r.scope.clone(), r.used))
            .collect();
        let scoped = |name: &str, used| ("weekly".to_string(), Some(name.to_string()), Some(used));
        assert_eq!(
            got,
            [
                ("weekly Opus".to_string(), None, Some(1.0)),
                scoped("Fable", 92.0),
                scoped("Haiku", 40.0),
            ]
        );
    }

    /// A used window as Claude gives it, with its reset time.
    fn used_window(used: u64) -> Value {
        json!({"utilization": used, "resets_at": "2026-12-29T23:00:00Z"})
    }

    fn missing_fields(rows: &[Row]) -> Vec<&str> {
        rows.iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Note(w) if w.code == Code::FieldMissing => w
                    .text
                    .split_once("(field ")
                    .and_then(|(_, rest)| rest.split_once(')'))
                    .map(|(field, _)| field),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_missing_claude_limit_or_field_is_named() {
        let fields = |plan: &str, limits: Value| {
            let usage = json!({"ok": true, "rateLimitsAvailable": true,
                "subscriptionType": plan, "rateLimits": limits});
            let rows = claude_rows(Some(usage), None);
            missing_fields(&rows).join(" ")
        };
        let whole = json!({"five_hour": {"utilization": 0, "resets_at": null},
            "seven_day": used_window(3), "seven_day_opus": null});
        assert_eq!(fields("max", whole), "");
        assert_eq!(
            fields("pro", json!({"seven_day": used_window(3)})),
            "rate_limits.five_hour"
        );
        assert_eq!(
            fields(
                "pro",
                json!({"five_hour": {"resets_at": null}, "seven_day": {"utilization": 4},
                    "model_scoped": [{"display_name": "Fable"}]})
            ),
            "rate_limits.five_hour.utilization rate_limits.seven_day.resets_at utilization"
        );
        // A plan not known to have both limits is not held to it.
        assert_eq!(
            fields("enterprise", json!({"seven_day": used_window(3)})),
            ""
        );
    }

    #[test]
    fn a_missing_codex_or_grok_field_is_named() {
        let codex = |plan: &str, primary: Value| {
            let data = json!({"rateLimits": {"planType": plan, "primary": primary}});
            missing_fields(&live_rows(&data, &codex_base())).join(" ")
        };
        let week = json!({"usedPercent": 5, "windowDurationMins": 10080, "resetsAt": 3600});
        assert_eq!(codex("plus", week), "");
        let short = json!({"usedPercent": 0, "windowDurationMins": 300});
        assert_eq!(codex("plus", short.clone()), "rateLimits");
        assert_eq!(codex("free", short), "");
        assert_eq!(
            codex("plus", json!({"usedPercent": 5})),
            "primary.windowDurationMins primary.resetsAt"
        );
        assert_eq!(
            codex("plus", json!({"windowDurationMins": 10080})),
            "primary.usedPercent"
        );

        // Grok has no 5-hour limit and drops an unused percentage.
        let whole = json!({"status": "ok", "period": "weekly",
            "resetsAt": "2026-12-29T23:00:00Z"});
        assert!(missing_fields(&grok_gaps(&whole)).is_empty());
        assert_eq!(
            missing_fields(&grok_gaps(&json!({"status": "ok"}))),
            ["period", "resetsAt"]
        );
    }

    /// Each note as its code and the field it names.
    fn named(rows: &[Row]) -> Vec<(Code, &str)> {
        rows.iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Note(w) => w
                    .text
                    .split_once("(field ")
                    .and_then(|(_, rest)| rest.split_once(')'))
                    .map(|(field, _)| (w.code, field)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_field_that_cannot_be_read_is_not_called_missing() {
        use Code::{FieldMissing, InvalidReading};
        let claude = claude_rows(
            Some(claude_data(json!({
                "five_hour": {"utilization": "lots", "resets_at": "soon"},
                "seven_day": {"utilization": 4, "resets_at": null},
                "seven_day_opus": "closed",
                "model_scoped": [{"display_name": "Fable", "utilization": [], "resets_at": 5}]}))),
            None,
        );
        assert_eq!(
            named(&claude),
            [
                (InvalidReading, "rate_limits.five_hour.utilization"),
                (InvalidReading, "rate_limits.five_hour.resets_at"),
                (FieldMissing, "rate_limits.seven_day.resets_at"),
                (InvalidReading, "rate_limits.seven_day_opus"),
                (InvalidReading, "utilization"),
                (InvalidReading, "resets_at"),
            ]
        );
        let data = json!({"rateLimits": {"planType": "plus",
            "primary": {"usedPercent": "x", "windowDurationMins": 10080, "resetsAt": "soon"},
            "secondary": "gone"}});
        assert_eq!(
            named(&live_rows(&data, &codex_base())),
            [
                (InvalidReading, "primary.usedPercent"),
                (InvalidReading, "primary.resetsAt"),
                (InvalidReading, "secondary"),
            ]
        );
        let grok = json!({"period": "daily", "resetsAt": "soon", "usedPercent": "x"});
        assert_eq!(
            named(&grok_gaps(&grok)),
            [
                (InvalidReading, "period"),
                (InvalidReading, "resetsAt"),
                (InvalidReading, "usedPercent"),
            ]
        );
        let nulls = json!({"period": null, "resetsAt": null, "usedPercent": null});
        assert_eq!(
            named(&grok_gaps(&nulls)),
            [(FieldMissing, "period"), (FieldMissing, "resetsAt")]
        );
    }

    #[test]
    fn an_empty_or_absent_general_codex_bucket_lacks_the_weekly_limit() {
        use super::super::{build_report, strict_failure};
        let spark = json!({"limitId": "spark", "limitName": "Spark", "primary":
            {"usedPercent": 5, "windowDurationMins": 10080, "resetsAt": 4_000_000_000u64}});
        for general in [json!({"limitId": "codex"}), Value::Null] {
            let data = json!({"planType": "plus", "rateLimits": general,
                "rateLimitsByLimitId": {"spark": spark}});
            let rows = live_rows(&data, &codex_base());
            assert_eq!(missing_fields(&rows), ["rateLimits"], "{general}");
            let report = build_report(&[(Tool::Codex, None, &rows)], Timestamp::UNIX_EPOCH);
            assert!(strict_failure(&report, false), "{general}");
        }
        // A general window of unknown length may be the weekly one.
        let data = json!({"rateLimits": {"planType": "plus",
            "primary": {"usedPercent": 0}}});
        assert!(!missing_fields(&live_rows(&data, &codex_base())).contains(&"rateLimits"));
    }

    #[test]
    fn claude_extra_usage_and_a_failed_fetch() {
        let window = used_window(1);
        let on = claude_rows(
            Some(claude_data(
                json!({"five_hour": window, "seven_day": window,
                "extra_usage": {"is_enabled": true, "used_credits": 0}}),
            )),
            None,
        );
        assert_eq!(notes(&on), [Code::PaidFallback]);
        assert_eq!(readings(&on)[0].per_token, "no (subscription)");
        let spent = claude_rows(
            Some(claude_data(json!({"five_hour": window,
                "extra_usage": {"is_enabled": true, "used_credits": 250}}))),
            None,
        );
        assert!(readings(&spent)[0].per_token.starts_with("YES"));

        let failed = claude_rows(Some(claude_data(Value::Null)), None);
        assert!(matches!(
            &failed[0].outcome,
            Outcome::Problem(Code::QueryFailed, why) if why.contains("could not fetch")
        ));
    }

    fn codex_base() -> Reading {
        Reading {
            login: "ChatGPT".into(),
            per_token: "no (subscription)".into(),
            ..Reading::default()
        }
    }

    #[test]
    fn codex_buckets_credits_resets_and_restrictions() {
        let window =
            |used: u64| json!({"usedPercent": used, "windowDurationMins": 10080, "resetsAt": 3600});
        let general = json!({"limitId": "codex", "primary": window(10), "planType": "plus",
            "credits": {"hasCredits": true, "unlimited": false, "balance": "12"}});
        let data = json!({"ok": true, "ordinaryUsageAllowed": false, "rateLimits": general,
            "rateLimitsByLimitId": {"codex": general,
                "spark": {"limitId": "spark", "limitName": "Spark", "primary": window(70)}},
            "rateLimitResetCredits": {"availableCount": 2, "credits": [
                {"status": "available", "expiresAt": 7200},
                {"status": "redeemed", "expiresAt": 1},
                {"expiresAt": 3600}, {"status": "available", "expiresAt": null}]}});
        let rows = live_rows(&data, &codex_base());
        let got = readings(&rows);
        let want = [3600.0, 7200.0].map(|s| time::from_unix_secs(s).unwrap());
        assert_eq!(got[0].banked_expiry, want);
        assert_eq!(got.len(), 2, "the general bucket is not repeated");
        assert_eq!((got[0].scope.as_deref(), got[0].used), (None, Some(10.0)));
        assert_eq!(got[1].scope.as_deref(), Some("Spark"));
        assert_eq!(got[1].banked_resets, Some(2));
        assert_eq!(notes(&rows), [Code::UsageRestricted, Code::PaidFallback]);

        // Nothing said is not a restriction.
        let quiet = json!({"ok": true, "ordinaryUsageAllowed": null,
            "rateLimits": {"primary": window(10)}});
        assert!(notes(&live_rows(&quiet, &codex_base())).is_empty());
    }

    #[test]
    fn newest_logged_reading_wins_from_plain_or_compressed_logs() {
        use crate::sessions::testing::TempDir;
        let dir = TempDir::new("snapshots");
        let record = |at: &str, id: &str, used: u64| {
            json!({"timestamp": at, "payload": {"rate_limits": {"limit_id": id,
                "primary": {"used_percent": used, "window_minutes": 300}}}})
        };
        dir.lines(
            "sessions/rollout-new.jsonl",
            &[record("2026-12-29T10:00:00Z", "codex", 10)],
        );
        let older_file = format!(
            "{}\n{}\n",
            record("2026-12-29T11:00:00Z", "codex", 20),
            record("2026-12-29T09:00:00Z", "spark", 30)
        );
        std::fs::create_dir_all(dir.path().join("archived_sessions")).unwrap();
        std::fs::write(
            dir.path().join("archived_sessions/rollout-old.jsonl.zst"),
            crate::logs::zstd_frame(older_file.as_bytes()),
        )
        .unwrap();

        let rows = snapshot_rows(&latest_snapshots(dir.path()), &codex_base());
        let got = readings(&rows);
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].used, got[0].stale), (Some(20.0), true));
        assert_eq!(got[0].observed_at, time::parse_iso("2026-12-29T11:00:00Z"));
        assert_eq!(got[1].scope.as_deref(), Some("spark"));
    }

    #[test]
    fn only_money_spent_makes_a_grok_warning() {
        use super::super::build_report;
        let warnings = |cents: u64| {
            let paid = json!({"mode": "unlimited", "usedCents": cents});
            let usage = json!({"status": "ok", "period": "weekly", "usedPercent": 1,
                "payAsYouGo": paid});
            let mut rows = vec![grok_row(&usage)];
            rows.extend(grok_mode(&paid));
            let report = build_report(&[(Tool::Grok, None, &rows)], Timestamp::UNIX_EPOCH);
            assert_eq!(report.details, ["Grok: pay-as-you-go mode \"unlimited\""]);
            report.warnings.iter().map(|w| w.code).collect::<Vec<_>>()
        };
        assert_eq!(warnings(0), []);
        assert_eq!(warnings(1), [Code::PaidUsage]);
    }

    #[test]
    fn an_unnamed_grok_period_is_not_called_weekly() {
        for usage in [json!({}), json!({"period": "daily"})] {
            assert_eq!(readings(&[grok_row(&usage)])[0].window, "unknown");
        }
    }

    #[test]
    fn a_missing_codex_five_hour_window_is_noted() {
        let details = |minutes: u64| {
            let data = json!({"rateLimits": {"primary":
                {"usedPercent": 1, "windowDurationMins": minutes}}});
            live_rows(&data, &codex_base())
                .iter()
                .filter(|r| matches!(r.outcome, Outcome::Detail(_)))
                .count()
        };
        assert_eq!((details(10080), details(300)), (1, 0));
    }

    #[test]
    fn claude_is_flagged_when_fetching_is_switched_off() {
        let flagged = |value: Option<&str>| {
            let limits = json!({"five_hour": used_window(1), "seven_day": used_window(1)});
            let mut rows = claude_rows(Some(claude_data(limits)), None);
            flag_cached(&mut rows, value.map(OsString::from));
            notes(&rows) == [Code::PossiblyCached]
        };
        assert!(flagged(Some("1")) && flagged(Some("true")));
        assert!(!flagged(None) && !flagged(Some("0")) && !flagged(Some("")));
    }

    #[test]
    fn claude_credits_are_shown_only_when_reported() {
        assert!(
            claude_credits(&json!({"promo_credits": null, "spend": {"balance": null}})).is_empty()
        );
        let rows = claude_credits(&json!({"spend":
            {"balance": {"amount_minor": 1250, "currency": "USD", "exponent": 2}}}));
        assert!(
            matches!(&rows[0].outcome, Outcome::Detail(t) if t.ends_with("balance of 12.50 USD"))
        );
    }

    #[test]
    fn a_reading_is_found_past_the_five_newest_rollouts() {
        use crate::sessions::testing::TempDir;
        let dir = TempDir::new("snapshots-deep");
        let record = json!({"timestamp": "2026-12-29T10:00:00Z", "payload": {"rate_limits":
            {"primary": {"used_percent": 7, "window_minutes": 300}}}});
        dir.lines("sessions/rollout-0.jsonl", &[record]);
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        fs::File::options()
            .write(true)
            .open(dir.path().join("sessions/rollout-0.jsonl"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        for n in 1..=8 {
            dir.lines(&format!("sessions/rollout-{n}.jsonl"), &[json!({})]);
        }
        assert_eq!(latest_snapshots(dir.path()).len(), 1);
    }

    #[test]
    fn a_newer_record_without_windows_does_not_hide_a_reading() {
        use crate::sessions::testing::TempDir;
        let dir = TempDir::new("snapshots-empty");
        let record =
            |at: &str, limits: Value| json!({"timestamp": at, "payload": {"rate_limits": limits}});
        let older = record(
            "2026-12-29T10:00:00Z",
            json!({"limit_id": "codex", "primary": {"used_percent": 7, "window_minutes": 300}}),
        );
        dir.lines("sessions/rollout-0.jsonl", &[older]);
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        fs::File::options()
            .write(true)
            .open(dir.path().join("sessions/rollout-0.jsonl"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        // Enough newer files that the scan would stop if these counted.
        for n in 1..=8 {
            let empty = record(
                "2026-12-29T11:00:00Z",
                json!({"limit_id": "codex", "primary": null, "secondary": null,
                    "rate_limit_reached_type": "primary"}),
            );
            dir.lines(&format!("sessions/rollout-{n}.jsonl"), &[empty]);
        }
        let rows = snapshot_rows(&latest_snapshots(dir.path()), &codex_base());
        assert_eq!(readings(&rows)[0].used, Some(7.0));
        assert_eq!(notes(&rows), [Code::UsageRestricted]);
    }

    #[test]
    fn grok_missing_spending() {
        let row = grok_row(&json!({"status": "ok", "period": "weekly"}));
        assert_eq!(
            readings(&[row])[0].per_token,
            "unknown (spending not reported)"
        );
    }

    #[test]
    fn grok_reply_to_row() {
        let row = grok_row(
            &json!({"status": "ok", "plan": "Premium", "period": "weekly",
            "payAsYouGo": {"usedCents": 250}}),
        );
        let Outcome::Limit(r) = row.outcome else {
            panic!()
        };
        assert_eq!(r.used, None, "a missing percentage is not zero");
        assert_eq!(r.per_token, "YES ($2.50 spent)");
    }

    #[test]
    fn classifies_grok_messages() {
        let stock = "grok usage can't show your plan's usage here yet. \
                     Run /usage inside grok instead.\n";
        for (stdout, stderr) in [("", stock), (stock, "")] {
            let (code, why) = grok_problem(stdout, stderr);
            assert_eq!(code, Code::GrokUnsupported);
            assert!(why.contains("this Grok edition can't report"), "{why}");
            assert!(why.contains("unified"), "{why}");
        }
        assert_eq!(
            grok_problem("", "Error: rejected token sk-secret\nmore detail\n").1,
            "n/a (grok usage failed)"
        );
        assert_eq!(
            grok_problem("", " \n").1,
            "n/a (grok usage --json returned no usage data)"
        );
    }

    #[test]
    fn login_failures_are_told_from_other_errors() {
        for text in [
            "Error: 401 Unauthorized",
            "codex account authentication required to read rate limits",
            "OAuth token has expired. Please run /login",
            "You are not signed in. Run `grok login`.",
            "Your login expired",
            "HTTP 401",
            "HTTP/1.1 401",
            "status: 401",
            "request failed with status code 401",
            r#"{"status":401}"#,
            "Please run `codex login`",
            "to continue, run: grok login",
            "Run claude auth login again",
            // A line of JSON on stderr, taken as it is written.
            r#"{"level":"error","msg":"run \"codex login\""}"#,
        ] {
            assert!(login_failed(text), "{text}");
        }
        for text in [
            "",
            "network unreachable",
            "request 4010 timed out",
            "HTTP 4010",
            "status 4012",
            "read 401 files",
            "request id 24015",
            "codex login status: failed to parse configuration",
            "failed to run codex login status",
            "unknown key in grok login settings",
            "claude auth login: could not read the proxy settings",
            "429 Too Many Requests",
            "grok usage can't show your plan's usage here yet",
        ] {
            assert!(!login_failed(text), "{text}");
        }
    }

    #[test]
    fn a_cut_off_match_waits_for_what_follows() {
        for text in [
            "status 401",
            "please run codex login",
            "run codex login sta",
        ] {
            assert!(!login_failed_so_far(text, true), "{text}");
            assert!(login_failed(text), "{text}");
        }
        for text in ["status 401 ", "HTTP 401: no", "please run codex login\n"] {
            assert!(login_failed_so_far(text, true), "{text}");
        }
    }

    #[test]
    fn an_empty_or_partial_general_bucket_is_filled_from_the_listed_one() {
        let base = Reading::default();
        let week =
            json!({"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 4000000000u64});
        let hours = json!({"usedPercent": 5, "windowDurationMins": 300, "resetsAt": 4000000000u64});
        let listed = json!({"limitId": "codex", "primary": hours, "secondary": week,
            "spendControlReached": true, "credits": {"hasCredits": true}});
        for general in [
            json!({}),
            json!({"planType": "plus"}),
            json!({"primary": hours, "spendControlReached": false}),
            json!({"primary": {"windowDurationMins": 300}, "secondary": null}),
        ] {
            let data = json!({"planType": "plus", "rateLimits": general,
                "rateLimitsByLimitId": {"codex": listed}});
            let rows = live_rows(&data, &base);
            let used: Vec<_> = readings(&rows).iter().map(|r| r.used).collect();
            assert_eq!(used, [Some(5.0), Some(40.0)], "{data}");
            let codes: Vec<_> = rows
                .iter()
                .filter_map(|r| match &r.outcome {
                    Outcome::Note(w) => Some(w.code),
                    _ => None,
                })
                .collect();
            assert_eq!(codes, [Code::PaidFallback, Code::UsageRestricted], "{data}");
        }
    }

    #[test]
    fn an_empty_plan_name_does_not_replace_the_listed_one() {
        let hours = json!({"usedPercent": 5, "windowDurationMins": 300, "resetsAt": 4000000000u64});
        for empty in [json!(""), json!(null), json!(7)] {
            let data = json!({"rateLimits": {"planType": empty, "primary": hours},
                "rateLimitsByLimitId": {"codex": {"planType": "plus"}}});
            let rows = live_rows(&data, &Reading::default());
            assert_eq!(readings(&rows)[0].plan, "plus", "{data}");
            // The plan is what says a weekly limit should be there.
            assert!(
                rows.iter().any(|r| matches!(&r.outcome,
                    Outcome::Note(w) if w.code == Code::FieldMissing)),
                "{data}"
            );
        }
    }

    #[test]
    fn general_windows_are_matched_by_length_wherever_they_stand() {
        let window = |used: u32, minutes: u32| json!({"usedPercent": used, "windowDurationMins": minutes, "resetsAt": 4000000000u64});
        let used = |own: Value, listed: Value| {
            let data = json!({"planType": "plus", "rateLimits": own,
                "rateLimitsByLimitId": {"codex": listed}});
            let rows = live_rows(&data, &Reading::default());
            readings(&rows).iter().map(|r| r.used).collect::<Vec<_>>()
        };
        // Weekly first in one, second in the other: once, beside the 5-hour one.
        let listed = json!({"primary": window(5, 300), "secondary": window(41, 10_080)});
        let own = json!({"primary": window(40, 10_080)});
        assert_eq!(used(own, listed.clone()), [Some(40.0), Some(5.0)]);
        // Both places taken in `rateLimits`: nothing distinct is left out.
        let own = json!({"primary": window(1, 60), "secondary": window(2, 1440)});
        assert_eq!(
            used(own, listed.clone()),
            [Some(1.0), Some(2.0), Some(5.0), Some(41.0)]
        );
        // A window without a percentage is filled from its twin in either place.
        let own = json!({"primary": {"windowDurationMins": 10_080}});
        assert_eq!(used(own, listed), [Some(41.0), Some(5.0)]);
    }

    #[test]
    fn a_claude_percentage_is_taken_from_whichever_name_holds_a_number() {
        let usage = json!({"ok": true, "rateLimitsAvailable": true, "rateLimits": {
            "five_hour": {"utilization": "unavailable", "used_percentage": 7},
            "seven_day": {"used_percentage": "soon"},
            "model_scoped": [
                {"display_name": "A", "utilization": "unavailable", "used_percentage": 42},
                {"display_name": "B", "percent": "soon"},
                {"display_name": "C"}]}});
        let rows = claude_rows(Some(usage), None);
        let used: Vec<_> = readings(&rows).iter().map(|r| r.used).collect();
        assert_eq!(used, [Some(7.0), None, Some(42.0), None, None]);
        let said: Vec<_> = rows
            .iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Note(w) if w.text.contains("percentage") => Some((w.code, &w.text)),
                _ => None,
            })
            .collect();
        let expected = [
            (
                Code::InvalidReading,
                "rate_limits.seven_day.used_percentage",
            ),
            (Code::InvalidReading, "field percent)"),
            (Code::FieldMissing, "field utilization)"),
        ];
        assert_eq!(said.len(), expected.len(), "{said:?}");
        for ((code, text), (want, field)) in said.iter().zip(expected) {
            assert!(*code == want && text.contains(field), "{text}");
        }
    }

    #[test]
    fn a_login_hint_names_the_account_that_was_asked() {
        let set = [("CODEX_HOME", Some(OsString::from("/srv/work")))];
        let unset = [
            ("CODEX_HOME", None),
            ("OMARCHY_AGENT_CODEX_HOME", Some(OsString::new())),
        ];
        let line = |env| in_environment("codex login", env, false);
        assert_eq!(line(&set), "CODEX_HOME=/srv/work codex login");
        assert_eq!(
            line(&unset),
            "env -u CODEX_HOME OMARCHY_AGENT_CODEX_HOME= codex login"
        );
        let words = |env| in_environment("codex login", env, true);
        assert_eq!(words(&set), "codex login, with CODEX_HOME set to /srv/work");
        assert_eq!(words(&unset), "codex login, with CODEX_HOME unset");

        let hint = |tool, env| {
            let account = Account {
                tool,
                label: None,
                home: PathBuf::from("/nowhere"),
                env,
            };
            match sign_in(&account).outcome {
                Outcome::SignIn(command) => command,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(hint(Tool::Codex, Vec::new()), "codex login");
        assert_eq!(
            hint(Tool::Claude, Vec::new()),
            "claude auth login (or /login inside Claude Code)"
        );

        let home = paths::home();
        let under = |name: &str| home.join(name).display().to_string();
        if cfg!(unix) {
            assert_eq!(shell_word("~/.codex-work"), "~/.codex-work");
            assert_eq!(shell_word("~/it's here"), r"~/'it'\''s here'");
            assert_eq!(shell_word("/a b/$x"), "'/a b/$x'");
            let env = vec![("CODEX_HOME", Some(under("work").into()))];
            assert_eq!(hint(Tool::Codex, env), "CODEX_HOME=~/work codex login");
            let env = vec![("CODEX_HOME", Some(home.clone().into()))];
            assert_eq!(hint(Tool::Codex, env), "CODEX_HOME=~ codex login");
        }
        // On Windows a variable does not expand `~`, so the path is whole.
        let folder = under(".codex-work");
        let env = [("CODEX_HOME", Some(folder.clone().into()))];
        assert_eq!(
            in_environment("codex login", &env, true),
            format!("codex login, with CODEX_HOME set to {folder}")
        );
        let env = [("CODEX_HOME", Some("/a\nb".into()))];
        for windows in [false, true] {
            assert_eq!(
                in_environment("codex login", &env, windows),
                "with CODEX_HOME set to this account's folder, run codex login"
            );
        }
    }

    /// What a shell makes of the word is the path it was made from.
    #[cfg(unix)]
    #[test]
    fn a_shell_reads_a_hint_path_back_exactly() {
        let home = paths::home().display().to_string();
        let shell = Launch {
            program: "/bin/sh".into(),
            env: Vec::new(),
        };
        for path in [
            home.clone(),
            format!("{home}/"),
            format!("{home}/it's $here"),
            "/a b/~".to_string(),
        ] {
            let script = format!("X={}; printf %s \"$X\"", shell_word(&path));
            let out = process::run(&shell, &["-c", &script], STATUS_TIMEOUT);
            assert_eq!(out.stdout, path, "{script}");
        }
    }

    /// A shell script standing in for a CLI, and the account it is asked about.
    #[cfg(unix)]
    fn stand_in_cli(
        dir: &crate::sessions::testing::TempDir,
        tool: Tool,
        script: &str,
    ) -> (Account, Launch) {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;
        let probe = "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\n";
        dir.raw("cli", &script.replacen("#!/bin/sh\n", probe, 1));
        let program = dir.path().join("cli");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        // A test starting a process elsewhere can leave the new file briefly
        // "busy", which would look like a CLI that says nothing.
        let ready = Launch {
            program: program.clone(),
            env: Vec::new(),
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !process::run(&ready, &["--probe"], STATUS_TIMEOUT).success {
            assert!(Instant::now() < deadline, "the stand-in does not run");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let account = Account {
            tool,
            label: None,
            home: dir.path().join("home"),
            env: Vec::new(),
        };
        let launch = Launch {
            program,
            env: Vec::new(),
        };
        (account, launch)
    }

    #[cfg(unix)]
    fn hinted(rows: &[Row]) -> bool {
        rows.iter().any(|r| matches!(r.outcome, Outcome::SignIn(_)))
    }

    #[cfg(unix)]
    #[test]
    fn codex_auth_errors_are_kept_from_anywhere_in_the_exchange() {
        use crate::sessions::testing::TempDir;
        let ask = |name: &str, server: &str| {
            let dir = TempDir::new(name);
            let script = format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = login ]; then echo 'Logged in using ChatGPT'; exit 0; fi\n\
                 {server}\n"
            );
            let (account, launch) = stand_in_cli(&dir, Tool::Codex, &script);
            hinted(&codex(&account, &launch))
        };
        let started = "read x\necho '{\"id\":1,\"result\":{\"a\":1}}'\nread x\nread x\nread x";
        // The limits request is refused, and the CLI exits before the account
        // request is answered.
        let early = format!(
            "{started}\necho '{{\"id\":2,\"error\":{{\"message\":\"401 Unauthorized\"}}}}'"
        );
        assert!(ask("codex-early", &early));
        let init = "read x\necho '{\"id\":1,\"error\":{\"message\":\"Not logged in\"}}'";
        assert!(ask("codex-init", init));
        assert!(ask("codex-stderr", "echo 'refresh token has expired' >&2"));
        assert!(!ask("codex-other", "echo 'network unreachable' >&2"));
        // Refused once, then answered.
        let recovered = format!(
            "echo 'access token has expired, refreshing' >&2\n{started}\n\
             echo '{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":{{\"usedPercent\":1}}}}}}}}'\n\
             echo '{{\"id\":3,\"result\":{{}}}}'"
        );
        assert!(!ask("codex-recovered", &recovered));
        // A reply that succeeds but holds no reading recovers nothing.
        let empty = format!(
            "echo 'access token has expired' >&2\n{started}\n\
             echo '{{\"id\":2,\"result\":{{\"rateLimits\":{{}}}}}}'\n\
             echo '{{\"id\":3,\"result\":{{}}}}'"
        );
        assert!(ask("codex-empty", &empty));
        // Quotes and line breaks are escaped in the JSON as it is sent.
        let quoted = format!(
            "{started}\nprintf '%s\\n' {}",
            r#"'{"id":2,"error":{"message":"Please run \"codex login\""}}'"#
        );
        assert!(ask("codex-quoted", &quoted));
        let nested = format!(
            "{started}\nprintf '%s\\n' {}",
            r#"'{"id":2,"error":{"data":{"hint":["Run:\ncodex login"]}}}'"#
        );
        assert!(ask("codex-nested", &nested));
    }

    #[cfg(unix)]
    #[test]
    fn a_status_that_reports_a_login_can_still_carry_the_refusal() {
        use crate::sessions::testing::TempDir;
        let ask = |name: &str, tool, script: &str| {
            let dir = TempDir::new(name);
            let (account, launch) = stand_in_cli(&dir, tool, script);
            hinted(&match tool {
                Tool::Claude => claude(&account, &launch),
                _ => codex(&account, &launch),
            })
        };
        let codex_says = "#!/bin/sh\n[ \"$1\" = login ] || exit 1\n\
            echo 'Logged in using ChatGPT'\necho 'token has expired' >&2\n";
        assert!(ask("status-codex", Tool::Codex, codex_says));
        let with_json = "#!/bin/sh\n[ \"$1\" = auth ] || exit 1\n\
            echo '{\"loggedIn\":true}'\n[ \"$3\" = --json ] && echo 'token has expired' >&2\n";
        assert!(ask("status-json", Tool::Claude, with_json));
        let with_text = "#!/bin/sh\n[ \"$1\" = auth ] || exit 1\n\
            [ \"$3\" = --json ] && echo '{\"loggedIn\":true}' && exit 0\n\
            echo 'Please run /login'\n";
        assert!(ask("status-text", Tool::Claude, with_text));
    }

    #[cfg(unix)]
    #[test]
    fn claude_auth_errors_are_kept_from_anywhere_in_the_exchange() {
        use crate::sessions::testing::TempDir;
        let ask = |name: &str, status: &str, server: &str| {
            let dir = TempDir::new(name);
            let script = format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = auth ]; then {status}; exit 0; fi\n\
                 {server}\n"
            );
            let (account, launch) = stand_in_cli(&dir, Tool::Claude, &script);
            hinted(&claude(&account, &launch))
        };
        let ok = "echo '{\"loggedIn\":true}'";
        let init = "read x\necho '{\"type\":\"control_response\",\"response\":{\"request_id\":\"init1\",\"subtype\":\"error\",\"error\":\"OAuth token has expired\"}}'";
        assert!(ask("claude-init", ok, init));
        assert!(ask("claude-stderr", ok, "echo 'Please run /login' >&2"));
        assert!(ask("claude-status", "echo 'Not logged in' >&2", "exit 1"));
        assert!(!ask("claude-other", ok, "echo 'network unreachable' >&2"));
        let recovered = "echo 'token has expired, refreshing' >&2\n\
            read x\necho '{\"type\":\"control_response\",\"response\":{\"request_id\":\"init1\",\"response\":{}}}'\n\
            read x\necho '{\"type\":\"control_response\",\"response\":{\"request_id\":\"u1\",\"subtype\":\"success\",\"response\":{\"rate_limits_available\":true,\"rate_limits\":{\"five_hour\":{\"utilization\":7}}}}}'";
        assert!(!ask("claude-recovered", ok, recovered));
        let quoted = r#"read x
printf '%s\n' '{"type":"control_response","response":{"request_id":"init1","subtype":"error","error":"Please run \"claude auth login\""}}'"#;
        assert!(ask("claude-quoted", ok, quoted));
    }

    #[test]
    fn names_windows_and_reads_lines() {
        assert_eq!(window_name(Some(300.0)), "5-hour");
        assert_eq!(window_name(Some(10080.0)), "weekly");
        assert_eq!(window_name(Some(2880.0)), "2-day");
        assert_eq!(window_name(Some(90.0)), "90-min");
        assert_eq!(window_name(None), "window");
        assert_eq!(
            line_after("x\nLogin method: Claude Pro account\ny", "Login method:").as_deref(),
            Some("Claude Pro account")
        );
        assert_eq!(unix_field(&json!(3600)), time::from_unix_secs(3600.0));
    }
}
