//! `ai-stat sessions --agent`: totals only. No sessions, ids, folders or
//! prompts.

use super::model::Tokens;
use super::report::{self, Day, Node, Range, Report};
use crate::agent::{self, Code, Warning, SCHEMA_VERSION};
use crate::time;
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Output<'a> {
    schema_version: u32,
    since: String,
    until: String,
    totals: Vec<Model<'a>>,
    total: Total,
    /// Tokens of `total` that are from Claude's session summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    from_session_summary: Option<u64>,
    /// Sessions that had no output; not part of `total`.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_output_sessions: Option<usize>,
    /// Claude sessions of `total` with no end summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_end_summary_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    days: Option<&'a [Day]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    breakdown: Option<Vec<Node>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<Warning>,
}

#[derive(Serialize)]
pub(super) struct Model<'a> {
    pub tool: &'a str,
    pub model: &'a str,
    #[serde(flatten)]
    pub total: Total,
}

#[derive(Serialize)]
pub(super) struct Total {
    pub sessions: u64,
    #[serde(flatten)]
    pub tokens: Tokens,
}

/// The first `config_notes` of the report's notes are about `accounts.conf`;
/// the rest are about sessions that may be missing.
pub(super) fn render(report: &Report, range: &Range, config_notes: usize) -> String {
    let notes = report.notes.iter().enumerate().map(|(i, note)| {
        let code = if i < config_notes {
            Code::Config
        } else {
            Code::SessionsMissing
        };
        Warning::new(code, note.as_str())
    });
    let warnings = notes.chain(report.warnings.iter().cloned());
    let totals = report.summary.iter().map(|row| Model {
        tool: &row.tool,
        model: &row.model,
        total: Total {
            sessions: row.sessions,
            tokens: row.tokens(),
        },
    });
    agent::line(&Output {
        schema_version: SCHEMA_VERSION,
        since: time::iso_seconds(range.since),
        until: time::iso_seconds(range.until),
        totals: totals.collect(),
        total: Total {
            sessions: report.matched.len() as u64,
            tokens: report.total,
        },
        from_session_summary: Some(report.from_summary.total).filter(|&n| n > 0),
        no_output_sessions: Some(report.empty.len()).filter(|&n| n > 0),
        no_end_summary_sessions: Some(report::no_summary(report)).filter(|&n| n > 0),
        days: report.days.as_deref(),
        breakdown: report.breakdown.as_deref().map(report::without_ids),
        warnings: warnings.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::report::{self, tests::session};
    use super::*;
    use crate::accounts::Tool;
    use serde_json::{json, Value};

    #[test]
    fn totals_only_without_prompts_ids_or_folders() {
        let range = Range {
            folder: "/nowhere/proj".to_string(),
            since: "2026-12-29T11:00:00.250Z".parse().unwrap(),
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let mut first = session(Tool::Claude, "secret-id", "/nowhere/proj", 12, "opus", 500);
        first.prompt = "secret prompt".to_string();
        let second = session(Tool::Claude, "other-id", "/nowhere/proj", 12, "opus", 1);
        let notes = vec!["bad line".to_string(), "not asked".to_string()];
        let built = report::build(vec![first, second], &range, notes);

        let text = render(&built, &range, 1);
        assert!(!text.contains('\n'), "{text}");
        for hidden in ["secret", "nowhere", "other-id"] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({
                "schemaVersion": 1,
                "since": "2026-12-29T11:00:00Z",
                "until": "2026-12-29T13:00:00Z",
                "totals": [{"tool": "Claude", "model": "opus", "sessions": 2,
                    "input": 2000, "output": 501, "cached": 0, "total": 2501}],
                "total": {"sessions": 2,
                    "input": 2000, "output": 501, "cached": 0, "total": 2501},
                "warnings": [
                    {"code": "config", "text": "bad line"},
                    {"code": "sessions_missing", "text": "not asked"}]
            })
        );
    }

    #[test]
    fn days_appear_only_when_asked_for() {
        let range = Range {
            folder: "/nowhere".to_string(),
            since: jiff::Timestamp::UNIX_EPOCH,
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let one = session(Tool::Claude, "a", "/nowhere", 12, "opus", 1);
        let mut built = report::build(vec![one], &range, Vec::new());
        assert!(!render(&built, &range, 0).contains("\"days\""));
        built.days = Some(report::by_day(&built.matched, &range));
        let out: Value = serde_json::from_str(&render(&built, &range, 0)).unwrap();
        assert_eq!(out["days"][0]["date"], "2026-12-29");
        assert_eq!(out["days"][0]["total"], 1001);
    }

    #[test]
    fn nothing_found() {
        let range = Range {
            folder: "/nowhere".to_string(),
            since: jiff::Timestamp::UNIX_EPOCH,
            until: "2026-12-29T13:00:00Z".parse().unwrap(),
        };
        let empty = report::build(Vec::new(), &range, Vec::new());
        assert_eq!(
            render(&empty, &range, 0),
            concat!(
                r#"{"schemaVersion":1,"since":"1970-01-01T00:00:00Z","until":"2026-12-29T13:00:00Z","#,
                r#""totals":[],"total":{"sessions":0,"input":0,"output":0,"cached":0,"total":0}}"#
            )
        );
    }
}
