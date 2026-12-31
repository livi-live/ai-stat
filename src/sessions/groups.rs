//! What past jobs used, by tool, then billing, then model, for `jobs --agent`
//! and `--json`. Figures only: nothing is ranked or summed across jobs, which
//! may share sessions.

use super::cost::{self, Costs, Money};
use super::report::Summary;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// How the usage was billed, as far as the figures show. API-key billing is
/// shown only where the vendor's charges for this model cover all `tokens` of
/// it. No log or record says that a subscription covered some usage, so
/// anything else is unknown.
fn billing(money: Money, tokens: u64) -> &'static str {
    if money.own > 0 && money.own_tokens >= tokens {
        "api_key"
    } else {
        "unknown"
    }
}

/// Whether part of a vendor's charge is not shown to be one model's.
fn unsplit_charge(money: Money) -> bool {
    money.billed.is_some_and(|billed| billed > money.own)
}

/// One entry per model of one job: its tokens and what they are valued at.
pub fn by_model(summary: &[Summary], costs: &Costs) -> Vec<Value> {
    // The models with tokens, then any with a cost only.
    let mut models: Vec<(&str, &str)> = summary
        .iter()
        .map(|r| (r.tool.as_str(), r.model.as_str()))
        .collect();
    for row in &costs.rows {
        let key = (row.tool.as_str(), row.model.as_str());
        if !models.contains(&key) {
            models.push(key);
        }
    }
    models
        .into_iter()
        .map(|(tool, model)| {
            let used = summary.iter().find(|r| r.tool == tool && r.model == model);
            let tokens = used.map(Summary::tokens).unwrap_or_default();
            let money = costs
                .rows
                .iter()
                .find(|r| r.tool == tool && r.model == model)
                .map_or_else(Money::default, |r| r.all());
            let mut out = json!({"tool": tool, "model": model,
                "billing": billing(money, tokens.total),
                "input": tokens.input, "output": tokens.output, "cached": tokens.cached});
            // A split of `cached` is shown only if it accounts for all of it.
            let split = [
                (tokens.cache_read, tokens.cache_write),
                (money.cache_read, money.cache_write),
            ]
            .into_iter()
            .find(|(read, write)| read.checked_add(*write) == Some(tokens.cached));
            match split {
                Some((read, write)) => {
                    out["cacheRead"] = json!(read);
                    out["cacheWrite"] = json!(write);
                }
                None => out["cacheSplit"] = json!("unavailable"),
            }
            if money.priced() {
                out["apiPriceUsd"] = json!(cost::decimal(money.total()));
                out["pricesAsOf"] = json!(costs.as_of);
                // The dates are the job's; which are this model's is not kept.
                if costs.dates.len() > 1 {
                    out["priceDates"] = json!(costs.dates);
                }
            }
            // This model's own charge, or a reported zero.
            if money.own > 0 || money.billed == Some(0) {
                out["billedUsd"] = json!(cost::decimal(money.own));
            }
            // The amount is in the job's `cost`, not split here.
            if costs
                .rows
                .iter()
                .any(|r| r.tool == tool && unsplit_charge(r.all()))
            {
                out["chargeNotByModel"] = json!(true);
            }
            if money.billed_partial {
                out["billedPartial"] = json!(true);
            }
            if money.unpriced > 0 {
                out["unpricedTokens"] = json!(money.unpriced);
            }
            if money.minimum || tokens.estimated {
                out["minimum"] = json!(true);
            }
            out
        })
        .collect()
}

/// What says which job an entry is, and how far to trust it.
const ABOUT_THE_JOB: [&str; 9] = [
    "name",
    "kind",
    "savedAt",
    "since",
    "until",
    "running",
    "olderRules",
    "possiblyTooHigh",
    "partlyRecounted",
];

/// `jobs` pairs each job's description with its `by_model` entries. The result
/// has one group per tool, billing and model, in that order, with the jobs in
/// the order given.
pub fn grouped(jobs: &[(Value, Vec<Value>)]) -> Vec<Value> {
    let mut groups: BTreeMap<(String, String, String), Vec<Value>> = BTreeMap::new();
    for (job, models) in jobs {
        for entry in models {
            let mut entry = entry.clone();
            let Some(fields) = entry.as_object_mut() else {
                continue;
            };
            let mut take = |key: &str| {
                let value = fields.shift_remove(key);
                value
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let key = (take("tool"), take("billing"), take("model"));
            let mut row = json!({});
            for name in ABOUT_THE_JOB {
                if let Some(value) = job.get(name) {
                    row[name] = value.clone();
                }
            }
            if let Some(row) = row.as_object_mut() {
                row.extend(std::mem::take(fields));
            }
            groups.entry(key).or_default().push(row);
        }
    }
    groups
        .into_iter()
        .map(|((tool, billing, model), jobs)| {
            json!({"tool": tool, "billing": billing, "model": model, "jobs": jobs})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::cost::Row;
    use super::*;

    fn used(tool: &str, model: &str, input: u64, cached: u64, read: u64) -> Summary {
        serde_json::from_value(json!({"tool": tool, "model": model, "sessions": 1,
            "input": input, "output": 2, "cached": cached, "cacheRead": read,
            "cacheWrite": if read > 0 { cached - read } else { 0 },
            "total": input + 2 + cached}))
        .unwrap()
    }

    fn costs(rows: Value) -> Costs {
        let rows: Vec<Row> = serde_json::from_value(rows).unwrap();
        let stamp = cost::Stamp {
            as_of: "2026-01-02".into(),
            source: "built-in".into(),
        };
        Costs::priced_from(rows, vec![stamp])
    }

    #[test]
    fn groups_by_tool_billing_and_model_keeping_each_jobs_own_figures() {
        let ticks = 20_000_000_000u64;
        let one = by_model(
            &[
                used("Grok", "g", 5, 7, 0),
                used("Claude", "big", 10, 100, 90),
                used("Claude", "small", 1, 0, 0),
            ],
            &costs(json!([
                {"tool": "Claude", "model": "big", "main": {"table": ticks, "fromTable": true}},
                {"tool": "Claude", "model": "small", "main": {"unpriced": 3}},
                {"tool": "Grok", "model": "g",
                    "main": {"table": ticks, "fromTable": true, "billed": ticks,
                        "own": ticks, "ownTokens": 14}},
            ])),
        );
        let two = by_model(
            &[used("Claude", "big", 20, 0, 0)],
            &costs(json!([{"tool": "Claude", "model": "big",
                "main": {"table": ticks, "fromTable": true, "billed": 0}}])),
        );
        let got = grouped(&[
            (
                json!({"name": "first", "kind": "saved", "folder": "/x"}),
                one,
            ),
            (
                json!({"name": "second", "kind": "started", "running": true}),
                two,
            ),
        ]);
        let keys: Vec<_> = got
            .iter()
            .map(|g| {
                ["tool", "billing", "model"]
                    .map(|k| g[k].as_str().unwrap())
                    .join(" ")
            })
            .collect();
        // A reported zero does not show how it was billed.
        assert_eq!(
            keys,
            [
                "Claude unknown big",
                "Claude unknown small",
                "Grok api_key g"
            ]
        );
        assert_eq!(
            got[0]["jobs"],
            json!([
                {"name": "first", "kind": "saved", "input": 10, "output": 2, "cached": 100,
                    "cacheRead": 90, "cacheWrite": 10, "apiPriceUsd": "2.0",
                    "pricesAsOf": "2026-01-02"},
                {"name": "second", "kind": "started", "running": true, "input": 20, "output": 2,
                    "cached": 0, "cacheRead": 0, "cacheWrite": 0, "apiPriceUsd": "2.0",
                    "pricesAsOf": "2026-01-02", "billedUsd": "0.0"},
            ])
        );
        let small = &got[1]["jobs"][0];
        assert_eq!(small["unpricedTokens"], 3);
        assert!(small.get("apiPriceUsd").is_none() && small.get("pricesAsOf").is_none());
        // Only the sum of Grok's cached tokens is known.
        let grok = &got[2]["jobs"][0];
        assert_eq!(grok["cached"], 7);
        assert!(grok.get("cacheRead").is_none() && grok.get("folder").is_none());
        assert_eq!(grok["cacheSplit"], "unavailable");
        assert_eq!(grok["billedUsd"], "2.0");
        assert!(grok.get("chargeNotByModel").is_none());
    }

    #[test]
    fn a_cache_split_is_shown_only_when_it_accounts_for_all_of_cached() {
        let one = |read: u64, write: u64| {
            by_model(
                &[used("Codex", "c", 5, 100, 0)],
                &costs(json!([{"tool": "Codex", "model": "c",
                    "main": {"cacheRead": read, "cacheWrite": write}}])),
            )
            .remove(0)
        };
        let whole = one(80, 20);
        assert_eq!(
            (&whole["cacheRead"], &whole["cacheWrite"]),
            (&json!(80), &json!(20))
        );
        assert!(whole.get("cacheSplit").is_none());
        // Some of the usage had no split.
        let part = one(60, 20);
        assert_eq!(part["cacheSplit"], "unavailable");
        assert!(part.get("cacheRead").is_none() && part.get("cacheWrite").is_none());
    }

    #[test]
    fn a_charge_covering_only_part_of_a_models_usage_is_not_api_key_billing() {
        let one = |own_tokens: u64, billed: u64, own: u64| {
            by_model(
                &[used("Grok", "g", 5, 0, 0)],
                &costs(json!([{"tool": "Grok", "model": "g", "main":
                    {"billed": billed, "own": own, "ownTokens": own_tokens}}])),
            )
            .remove(0)
        };
        assert_eq!(one(7, 3, 3)["billing"], "api_key");
        let part = one(4, 3, 3);
        assert_eq!(part["billing"], "unknown");
        assert_eq!(part["billedUsd"], "0.0000000003");
        // A charge with no evidence of whose it is, as older jobs hold.
        let old = one(0, 3, 0);
        assert_eq!(old["billing"], "unknown");
        assert!(old.get("billedUsd").is_none());
        assert_eq!(old["chargeNotByModel"], true);
    }
}
