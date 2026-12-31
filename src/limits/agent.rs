//! `ai-stat --agent`: the plan limits grouped by account, with only what is
//! needed to decide.

use super::{minutes_until, pace, Hint, Item, Report};
use crate::accounts::Tool;
use crate::agent::{self, Warning, SCHEMA_VERSION};
use crate::time;
use crate::util::json_num;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;

/// Exit code when no limit reading is usable.
const NO_READING: u8 = 3;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Output<'a> {
    schema_version: u32,
    /// Always here, so that an agent can tell at once whether to look further.
    reserves: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reserves_fingerprint: Option<&'a str>,
    accounts: Vec<Account<'a>>,
    #[serde(skip_serializing_if = "<[Warning]>::is_empty")]
    warnings: Vec<Warning>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    not_in_use: &'a [String],
    #[serde(skip_serializing_if = "<[Hint]>::is_empty")]
    hints: &'a [Hint],
}

#[derive(Serialize)]
struct Account<'a> {
    tool: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<&'a str>,
    billing: Billing,
    #[serde(rename = "bankedResets", skip_serializing_if = "Option::is_none")]
    banked_resets: Option<u64>,
    windows: Vec<Window<'a>>,
    /// Which of the checked accounts this is; two may share a label.
    #[serde(skip)]
    owner: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Billing {
    Sub,
    Paid,
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Window<'a> {
    window: &'a str,
    /// The model or quota bucket, when not the general limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<&'a str>,
    /// Left out when unknown, so that it can never be read as zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    left_percent: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reserve_percent: Option<&'a Value>,
    /// Left out when unknown, as `leftPercent` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    usable_percent: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resets_at: Option<String>,
    /// Rounded up. Left out once the reset time has passed.
    #[serde(rename = "minutesToReset", skip_serializing_if = "Option::is_none")]
    minutes_to_reset: Option<i64>,
    /// The window's length, where it is a fixed one.
    #[serde(rename = "windowMinutes", skip_serializing_if = "Option::is_none")]
    window_minutes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<PaceFacts>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stale: bool,
    #[serde(rename = "observedAt", skip_serializing_if = "Option::is_none")]
    observed_at: Option<&'a str>,
}

/// What `--pace` compares, as figures.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaceFacts {
    used_percent: Value,
    elapsed_percent: Value,
    spare_points: Value,
}

fn billing(item: &Item) -> Billing {
    if item.paid_cents.is_some_and(|c| c > 0.0) || item.per_token.starts_with("YES") {
        Billing::Paid
    } else if !item.per_token.starts_with("no") {
        Billing::Unknown
    } else if item.tool == Tool::Codex.name()
        && !item.login.to_ascii_lowercase().contains("chatgpt")
    {
        // The table calls anything but an API key a subscription. Only a
        // ChatGPT login is known to be one.
        Billing::Unknown
    } else {
        Billing::Sub
    }
}

/// The Grok "no 5-hour limit" row is for the table only.
fn readings(report: &Report) -> impl Iterator<Item = &Item> {
    report.items.iter().filter(|i| i.note.is_none())
}

pub(super) fn render(report: &Report, now: Timestamp) -> String {
    let mut accounts: Vec<Account> = Vec::new();
    for item in readings(report) {
        if accounts.last().is_none_or(|a| a.owner != item.owner) {
            accounts.push(Account {
                tool: item.tool,
                plan: Some(item.plan.as_str()).filter(|p| !p.is_empty() && *p != "n/a"),
                account: item.account.as_deref(),
                billing: billing(item),
                banked_resets: item.banked_resets.filter(|&n| n > 0),
                windows: Vec::new(),
                owner: item.owner,
            });
        }
        if let Some(account) = accounts.last_mut() {
            account.windows.push(Window {
                window: &item.window,
                scope: item.scope.as_deref(),
                left_percent: item.left_percent.map(json_num),
                reserve_percent: item.reserve_percent.as_ref(),
                usable_percent: item.usable_percent.as_ref().filter(|v| !v.is_null()),
                resets_at: item.reset.map(time::iso_seconds),
                minutes_to_reset: item
                    .reset
                    .filter(|&reset| reset > now)
                    .map(|reset| minutes_until(reset, now)),
                window_minutes: item.window_minutes.map(json_num),
                pace: pace(item, now).map(|p| PaceFacts {
                    used_percent: json_num(p.used_percent),
                    elapsed_percent: json_num(p.elapsed_percent),
                    spare_points: json_num(p.spare_points),
                }),
                stale: item.stale,
                observed_at: item.observed_at.as_deref(),
            });
        }
    }
    agent::line(&Output {
        schema_version: SCHEMA_VERSION,
        // A report that reserves were never applied to has none.
        reserves: match report.reserves.0 {
            "" => "none",
            state => state,
        },
        reserves_fingerprint: report.reserves.1.as_deref(),
        accounts,
        // Another program's error text stays out of what an agent reads.
        warnings: report
            .warnings
            .iter()
            .map(|w| Warning {
                text: w.brief.clone().unwrap_or_else(|| w.text.clone()),
                ..w.clone()
            })
            .collect(),
        not_in_use: &report.not_in_use_short,
        hints: &report.hints,
    })
}

/// 0 if there is at least one fresh percentage to go by. A stale one does not
/// count: its live query failed.
pub(super) fn exit_code(report: &Report) -> u8 {
    if readings(report).any(|i| !i.stale && i.left_percent.is_some()) {
        0
    } else {
        NO_READING
    }
}

#[cfg(test)]
mod tests {
    use super::super::{build_report, output, Checked, Mode, Outcome, Reading, Row};
    use super::*;
    use crate::agent::Code;
    use jiff::Timestamp;
    use serde_json::json;

    fn now() -> Timestamp {
        "2026-12-29T21:30:00Z".parse().unwrap()
    }

    fn reading(window: &str, used: Option<f64>, per_token: &str) -> Reading {
        Reading {
            window: window.into(),
            used,
            login: "ChatGPT".into(),
            per_token: per_token.into(),
            source: "somewhere".into(),
            ..Reading::default()
        }
    }

    fn row(plan: &str, window: &str, used: Option<f64>, per_token: &str) -> Row {
        Row::limit(Reading {
            plan: plan.into(),
            resets_at: time::parse_iso("2026-12-29T23:42:00.500Z"),
            ..reading(window, used, per_token)
        })
    }

    fn problem(code: Code) -> Row {
        Row {
            outcome: Outcome::Problem(code, "n/a (why)".into()),
        }
    }

    fn parsed(report: &Report) -> Value {
        let text = render(report, now());
        assert!(!text.contains('\n') && !text.contains("null"), "{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn each<'a>(out: &'a Value, list: &str, key: &str) -> Vec<&'a str> {
        out[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x[key].as_str().unwrap())
            .collect()
    }

    #[test]
    fn groups_by_account_and_omits_what_is_missing() {
        let claude = [
            row("pro", "5-hour", Some(18.0), "no (subscription)"),
            row("pro", "weekly", None, "no (subscription)"),
        ];
        let codex = [Row::limit(Reading {
            stale: true,
            ..reading("weekly", Some(100.0), "no (subscription)")
        })];
        let grok = [row("Premium", "weekly", Some(46.0), "no ($0.00 spent)")];
        let checked: [Checked; 3] = [
            (Tool::Claude, None, &claude),
            (Tool::Codex, Some("work"), &codex),
            (Tool::Grok, None, &grok),
        ];
        let report = build_report(&checked, now());
        let reset = "2026-12-29T23:42:00Z";
        assert_eq!(
            parsed(&report),
            json!({
                "schemaVersion": 1,
                "reserves": "none",
                "accounts": [
                    {"tool": "Claude", "plan": "pro", "billing": "sub", "windows": [
                        {"window": "5-hour", "leftPercent": 82, "resetsAt": reset,
                         "minutesToReset": 132},
                        {"window": "weekly", "resetsAt": reset, "minutesToReset": 132}]},
                    {"tool": "Codex", "account": "work", "billing": "sub", "windows": [
                        {"window": "weekly", "leftPercent": 0, "stale": true}]},
                    {"tool": "Grok", "plan": "Premium", "billing": "sub", "windows": [
                        {"window": "weekly", "leftPercent": 54, "resetsAt": reset,
                         "minutesToReset": 132}]}
                ],
                "warnings": [
                    {"code": "stale",
                     "text": "Codex (weekly) (work) numbers are stale (live query failed), age unknown; the reading may be from a different login"},
                    {"code": "unknown_usage",
                     "text": "Claude (weekly) usage percentage is unavailable"}
                ]
            })
        );
        // The table's Grok 5-hour placeholder is not in the agent output.
        assert!(report.items.iter().any(|i| i.note.is_some()));
        assert!(!render(&report, now()).contains("no 5-hour limit"));
        assert_eq!(exit_code(&report), 0);
    }

    #[test]
    fn pace_is_given_as_figures_only_where_it_can_be_said() {
        let first = |used: f64, stale, window_minutes, reset: &str| {
            let rows = [Row::limit(Reading {
                stale,
                window_minutes,
                resets_at: time::parse_iso(reset),
                ..reading("weekly", Some(used), "no (subscription)")
            })];
            let report = build_report(&[(Tool::Claude, None, &rows)], now());
            parsed(&report)["accounts"][0]["windows"][0].clone()
        };
        let (week, soon) = (Some(10_080.0), "2027-01-02T09:30:00Z");
        let got = first(80.0, false, week, soon);
        assert_eq!(got["windowMinutes"], 10_080);
        assert_eq!(got["minutesToReset"], 5040);
        assert_eq!(
            got["pace"],
            json!({"usedPercent": 80, "elapsedPercent": 50, "sparePoints": -30})
        );
        // Unused, stale, past its reset, of unknown length.
        let past = "2026-12-29T21:00:00Z";
        for window in [
            first(0.0, false, week, soon),
            first(80.0, true, week, soon),
            first(80.0, false, week, past),
            first(80.0, false, None, soon),
        ] {
            assert!(window.get("pace").is_none(), "{window}");
        }
        let passed = first(80.0, false, week, past);
        assert!(passed.get("minutesToReset").is_none());
    }

    #[test]
    fn billing_and_warning_codes() {
        let claude = [row(
            "x",
            "weekly",
            Some(1.0),
            "CHECK (no subscription seen)",
        )];
        let codex = [row("plus", "weekly", Some(1.0), "YES (API key login)")];
        let grok = [Row::limit(Reading {
            paid_cents: 150.0,
            ..reading("weekly", Some(1.0), "YES ($1.50 spent)")
        })];
        let other = [
            problem(Code::GrokUnsupported),
            problem(Code::NoLimits),
            problem(Code::QueryFailed),
        ];
        let checked: [Checked; 4] = [
            (Tool::Claude, None, &claude),
            (Tool::Codex, None, &codex),
            (Tool::Grok, None, &grok),
            (Tool::Grok, Some("old"), &other),
        ];
        let out = parsed(&build_report(&checked, now()));
        assert_eq!(
            each(&out, "accounts", "billing"),
            ["unknown", "paid", "paid"]
        );
        assert_eq!(
            each(&out, "warnings", "code"),
            [
                "billing_unknown",
                "paid_usage",
                "paid_usage",
                "grok_unsupported",
                "no_limits",
                "query_failed"
            ]
        );
    }

    #[test]
    fn grok_error_text_is_not_passed_to_agents() {
        let grok = [Row {
            outcome: Outcome::Problem(Code::QueryFailed, "n/a (grok usage: secret detail)".into()),
        }];
        let report = build_report(&[(Tool::Grok, None, &grok)], now());
        let out = parsed(&report);
        assert_eq!(
            out["warnings"][0]["text"],
            "Grok CLI: n/a (grok usage failed)"
        );
        let (table, _) = output(&report, Mode::new(false, false, false), "h", now());
        assert!(table.contains("secret detail"), "{table}");
    }

    #[test]
    fn an_unrecognized_codex_login_has_unknown_billing() {
        let codex = [Row::limit(Reading {
            login: "n/a".into(),
            ..reading("weekly", Some(1.0), "no (subscription)")
        })];
        let out = parsed(&build_report(&[(Tool::Codex, None, &codex)], now()));
        assert_eq!(out["accounts"][0]["billing"], "unknown");
    }

    #[test]
    fn exit_3_only_in_agent_mode_when_no_reading_is_usable() {
        let claude = [problem(Code::QueryFailed)];
        let codex = [Row::limit(Reading {
            stale: true,
            ..reading("weekly", Some(5.0), "no (subscription)")
        })];
        let grok = [Row {
            outcome: Outcome::NotInstalled,
        }];
        let checked: [Checked; 3] = [
            (Tool::Claude, None, &claude),
            (Tool::Codex, None, &codex),
            (Tool::Grok, None, &grok),
        ];
        let report = build_report(&checked, now());
        let code = |mode| output(&report, mode, "h", now()).1;
        assert_eq!(code(Mode::new(false, false, false)), 0);
        assert_eq!(code(Mode::new(false, true, false)), 0);
        assert_eq!(code(Mode::new(true, false, false)), 0);
        assert_eq!(code(Mode::new(false, false, true)), 3);
        assert_eq!(parsed(&report)["notInUse"], json!(["Grok"]));

        let empty = build_report(&[(Tool::Grok, None, &grok)], now());
        assert_eq!(exit_code(&empty), 3);
        assert_eq!(
            render(&empty, now()),
            r#"{"schemaVersion":1,"reserves":"none","accounts":[],"notInUse":["Grok"]}"#
        );
    }
}
