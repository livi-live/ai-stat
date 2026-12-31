//! Public API list prices, for what usage is "valued at (API prices)". Never a
//! bill. A built-in table, optionally overridden by a file that only
//! `ai-stat prices --refresh` writes, and that command is the only thing here
//! that uses the network.
//!
//! Money is in ticks, 10^10 to the US dollar (the unit Grok reports), so that
//! every list price is a whole number of ticks per token.

use crate::cli::PricesArgs;
use crate::process::{self, Launch};
use crate::util::{self, printable, table};
use crate::{files, logs, paths, time};
use jiff::Timestamp;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

pub const TICKS_PER_USD: u64 = 10_000_000_000;
/// The date the built-in prices were checked.
pub const BUILT_IN_DATE: &str = "2026-12-30";
pub const REFRESH_HINT: &str = "refresh with: ai-stat prices --refresh";
const SOURCE_URL: &str = "https://openrouter.ai/api/v1/models";
/// One cent per Claude web search.
const CLAUDE_SEARCH: u64 = TICKS_PER_USD / 100;

/// Ticks per token.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rates {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    /// Claude's 5-minute and OpenAI's 30-minute writes. `None`: as input.
    pub cache_write: Option<u64>,
    /// Claude's 1-hour and OpenAI's 12-hour writes.
    pub write_long: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Price {
    pub model: String,
    pub short: Rates,
    /// The smallest prompt, in tokens, that costs the second set of rates.
    pub long: Option<(u64, Rates)>,
    /// Ticks per web search.
    pub web_search: u64,
    /// Taken from the refreshed file.
    pub refreshed: bool,
    /// Listed by the source of the last refresh.
    pub listed: bool,
    /// The rates a refresh did not give, so they are older than the table.
    pub kept: Kept,
    /// Added by a refresh, which gives no long-prompt rate: whether there is
    /// one is not known.
    pub long_unknown: bool,
}

/// Which of a price's rates are from an earlier date than the table's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kept {
    /// Every one of them: the refresh did not list the model.
    pub all: bool,
    pub read: bool,
    pub write: bool,
    pub write_long: bool,
    pub long: bool,
    pub search: bool,
    /// The date of the oldest of them.
    pub from: String,
}

impl Kept {
    /// The names used in the saved file.
    fn names(&self) -> Vec<&'static str> {
        [
            ("all", self.all),
            ("cacheRead", self.read),
            ("cacheWrite", self.write),
            ("cacheWriteLong", self.write_long),
            ("long", self.long),
            ("webSearch", self.search),
        ]
        .into_iter()
        .filter_map(|(name, kept)| kept.then_some(name))
        .collect()
    }

    fn from_json(v: &Value) -> Kept {
        let has = |name: &str| {
            v["kept"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == name))
        };
        Kept {
            all: has("all"),
            read: has("cacheRead"),
            write: has("cacheWrite"),
            write_long: has("cacheWriteLong"),
            long: has("long"),
            search: has("webSearch"),
            from: v["keptFrom"].as_str().map(printable).unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Table {
    pub as_of: String,
    /// The override file in use.
    pub file: Option<String>,
    /// The override file is there but unusable.
    pub broken: bool,
    pub prices: Vec<Price>,
}

/// USD per million tokens to ticks per token.
fn per_million(usd: f64) -> u64 {
    (usd * (TICKS_PER_USD / 1_000_000) as f64).round() as u64
}

fn rates(input: f64, output: f64, cache_read: f64) -> Rates {
    Rates {
        input: per_million(input),
        output: per_million(output),
        cache_read: per_million(cache_read),
        cache_write: None,
        write_long: None,
    }
}

impl Rates {
    fn writes(self, short: f64, long: Option<f64>) -> Rates {
        Rates {
            cache_write: Some(per_million(short)),
            write_long: long.map(per_million),
            ..self
        }
    }
}

fn entry(model: &str, short: Rates, long: Option<(u64, Rates)>) -> Price {
    Price {
        model: model.to_string(),
        short,
        long,
        web_search: 0,
        refreshed: false,
        listed: false,
        kept: Kept::default(),
        long_unknown: false,
    }
}

/// Anthropic list prices, checked 2026-12-30:
/// <https://platform.claude.com/docs/en/about-claude/pricing>.
/// Web search is $10 per 1,000 searches.
fn anthropic(out: &mut Vec<Price>) {
    let claude =
        |i: f64, o: f64, read: f64, w5: f64, w1: f64| rates(i, o, read).writes(w5, Some(w1));
    let mut add = |models: &[&str], short: Rates, long: Option<(u64, Rates)>| {
        for model in models {
            out.push(Price {
                web_search: CLAUDE_SEARCH,
                ..entry(model, short, long)
            });
        }
    };
    add(
        &["claude-opus-5-6", "claude-opus-5-5"],
        claude(4.0, 20.0, 0.20, 5.0, 8.0),
        None,
    );
    add(
        &["claude-sonnet-5-6", "claude-sonnet-5-5"],
        claude(2.0, 10.0, 0.10, 2.50, 4.0),
        None,
    );
    // The higher rates apply past 100,000 prompt tokens in one request.
    add(
        &["claude-haiku-5-5"],
        claude(0.10, 0.50, 0.01, 0.125, 0.20),
        Some((100_001, claude(0.50, 2.50, 0.05, 0.625, 1.0))),
    );
    add(
        &["claude-fable-5-2"],
        claude(8.0, 40.0, 0.20, 10.0, 16.0),
        None,
    );
    add(
        &[
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-opus-4-5",
        ],
        claude(5.0, 25.0, 0.50, 6.25, 10.0),
        None,
    );
    add(
        &["claude-sonnet-5"],
        claude(2.0, 10.0, 0.20, 2.50, 4.0),
        None,
    );
    add(
        &["claude-sonnet-4-6", "claude-sonnet-4-5", "claude-sonnet-4"],
        claude(3.0, 15.0, 0.30, 3.75, 6.0),
        None,
    );
    add(
        &["claude-haiku-4-5"],
        claude(1.0, 5.0, 0.10, 1.25, 2.0),
        None,
    );
}

/// OpenAI Standard tier list prices, checked 2026-12-30:
/// <https://developers.openai.com/api/docs/pricing>.
fn openai(out: &mut Vec<Price>) {
    const LONG: u64 = 272_000;
    let r = rates;
    out.push(entry(
        "gpt-6.3-astra",
        r(8.0, 40.0, 0.40).writes(10.0, Some(20.0)),
        Some((LONG, r(16.0, 60.0, 0.80).writes(20.0, Some(40.0)))),
    ));
    out.push(entry(
        "gpt-6.2-astra",
        r(8.0, 40.0, 0.40).writes(10.0, None),
        Some((LONG, r(16.0, 60.0, 0.80).writes(20.0, None))),
    ));
    out.push(entry(
        "gpt-6.2-sol",
        r(2.0, 10.0, 0.10).writes(2.50, Some(5.0)),
        Some((LONG, r(4.0, 15.0, 0.20).writes(5.0, Some(10.0)))),
    ));
    out.push(entry(
        "gpt-6.1-terra",
        r(1.0, 5.0, 0.05).writes(1.25, Some(2.50)),
        Some((LONG, r(2.0, 7.50, 0.10).writes(2.50, Some(5.0)))),
    ));
    out.push(entry(
        "gpt-6-luna",
        r(0.10, 0.50, 0.01).writes(0.125, Some(0.25)),
        Some((LONG, r(0.20, 0.75, 0.02).writes(0.25, Some(0.50)))),
    ));
    out.push(entry(
        "gpt-5.4",
        r(2.50, 15.0, 0.25),
        Some((LONG, r(5.0, 22.50, 0.50))),
    ));
    out.push(entry("gpt-5.4-mini", r(0.75, 4.50, 0.075), None));
    out.push(entry("gpt-5.4-nano", r(0.20, 1.25, 0.02), None));
    for model in ["gpt-5.3-codex", "gpt-5.2-codex", "gpt-5.2"] {
        out.push(entry(model, r(1.75, 14.0, 0.175), None));
    }
    for model in ["gpt-5.1-codex", "gpt-5.1"] {
        out.push(entry(model, r(1.25, 10.0, 0.125), None));
    }
}

/// xAI list prices, checked 2026-12-30:
/// <https://x.ai/docs/developers/pricing>. A request of 200,000 prompt tokens or
/// more bills all its tokens at the second rates.
fn xai(out: &mut Vec<Price>) {
    const LONG: u64 = 200_000;
    let mut add = |model: &str, short: (f64, f64, f64), long: (f64, f64, f64)| {
        out.push(entry(
            model,
            rates(short.0, short.2, short.1),
            Some((LONG, rates(long.0, long.2, long.1))),
        ));
    };
    // (input, cache read, output)
    add("grok-4.7", (2.0, 0.50, 6.0), (4.0, 1.0, 12.0));
    add("grok-4.6", (2.0, 0.50, 6.0), (4.0, 1.0, 12.0));
    add("grok-4.5", (2.0, 0.30, 6.0), (4.0, 0.60, 12.0));
    add("grok-4.3", (1.25, 0.20, 2.50), (2.50, 0.40, 5.0));
}

pub fn built_in() -> Table {
    let mut prices = Vec::new();
    anthropic(&mut prices);
    openai(&mut prices);
    xai(&mut prices);
    Table {
        as_of: BUILT_IN_DATE.to_string(),
        file: None,
        broken: false,
        prices,
    }
}

/// A model id in the form two spellings of one model share: no vendor prefix, no
/// `[...]` suffix or date, dots as hyphens. Different models stay different.
pub fn normalize(model: &str) -> String {
    let model = model.trim().to_ascii_lowercase();
    let model = model.rsplit('/').next().unwrap_or_default();
    let model = model.split('[').next().unwrap_or_default();
    let mut parts: Vec<&str> = model.split(['-', '.']).collect();
    let digits = |p: &str, n: usize| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
    let n = parts.len();
    if n > 1 && digits(parts[n - 1], 8) && parts[n - 1].starts_with("20") {
        parts.truncate(n - 1);
    } else if n > 3 && digits(parts[n - 3], 4) && digits(parts[n - 2], 2) && digits(parts[n - 1], 2)
    {
        parts.truncate(n - 3);
    }
    parts.join("-")
}

impl Table {
    /// The price of exactly this model, never of one like it.
    pub fn price(&self, model: &str) -> Option<&Price> {
        let wanted = normalize(model);
        self.prices.iter().find(|p| normalize(&p.model) == wanted)
    }

    pub fn source(&self) -> &'static str {
        if self.file.is_some() {
            "refreshed"
        } else {
            "built-in"
        }
    }
}

fn rates_json(r: Rates) -> Value {
    let usd = |ticks: u64| ticks as f64 / (TICKS_PER_USD / 1_000_000) as f64;
    let mut out = json!({"input": usd(r.input), "output": usd(r.output),
        "cacheRead": usd(r.cache_read)});
    if let Some(w) = r.cache_write {
        out["cacheWrite"] = json!(usd(w));
    }
    if let Some(w) = r.write_long {
        out["cacheWriteLong"] = json!(usd(w));
    }
    out
}

fn rates_from(v: &Value) -> Option<Rates> {
    let price = |key: &str| {
        v[key]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0 && *n < 1e6)
            .map(per_million)
    };
    Some(Rates {
        input: price("input")?,
        output: price("output")?,
        cache_read: price("cacheRead")?,
        cache_write: price("cacheWrite"),
        write_long: price("cacheWriteLong"),
    })
}

fn price_json(p: &Price) -> Value {
    let mut out = rates_json(p.short);
    if let Some((from, long)) = p.long {
        out["longFromPromptTokens"] = json!(from);
        out["long"] = rates_json(long);
    }
    if p.web_search > 0 {
        out["webSearchUsd"] = json!(p.web_search as f64 / TICKS_PER_USD as f64);
    }
    out
}

fn price_from(model: &str, v: &Value) -> Option<Price> {
    let long = v["longFromPromptTokens"]
        .as_u64()
        .zip(rates_from(&v["long"]));
    let search = v["webSearchUsd"].as_f64().unwrap_or(0.0).max(0.0);
    Some(Price {
        web_search: (search * TICKS_PER_USD as f64).round() as u64,
        refreshed: true,
        listed: v["listed"] == true,
        kept: Kept::from_json(v),
        ..entry(model, rates_from(v)?, long)
    })
}

/// The built-in table with the override file, if there is a usable one, on top.
fn load(file: &Path) -> Table {
    let mut out = built_in();
    let (saved, unreadable) = logs::read_json(file);
    if saved.is_null() {
        out.broken = unreadable;
        return out;
    }
    let (Some(as_of), Some(models)) = (saved["asOf"].as_str(), saved["models"].as_object()) else {
        out.broken = true;
        return out;
    };
    for (model, v) in models {
        let Some(mut price) = price_from(model, v) else {
            out.broken = true;
            continue;
        };
        complete(&mut price, v);
        match out
            .prices
            .iter_mut()
            .find(|p| normalize(&p.model) == normalize(model))
        {
            Some(old) => *old = price,
            None => out.prices.push(price),
        }
    }
    out.as_of = printable(as_of);
    for price in &mut out.prices {
        if !price.refreshed {
            price.kept = Kept {
                all: true,
                from: BUILT_IN_DATE.to_string(),
                ..Kept::default()
            };
        }
        // Rates of the table's own date are not older than it.
        if price.kept.from == out.as_of {
            price.kept = Kept::default();
        }
    }
    out.file = Some(file.to_string_lossy().into_owned());
    out
}

/// Fill in what a saved price does not say itself.
fn complete(price: &mut Price, saved: &Value) {
    match built_in().price(&price.model) {
        Some(built) => {
            // A refresh never gets these two.
            price.kept.long |= price.long.is_some();
            price.kept.search |= price.web_search > 0;
            // A file from before this was recorded: a rate equal to the
            // built-in one is taken to be that one.
            if saved.get("kept").is_none() {
                let (now, old) = (price.short, built.short);
                price.kept.write = now.cache_write.is_some() && now.cache_write == old.cache_write;
                price.kept.write_long =
                    now.write_long.is_some() && now.write_long == old.write_long;
            }
            if price.kept.from.is_empty() {
                price.kept.from = BUILT_IN_DATE.to_string();
            }
        }
        None => {
            price.long_unknown = price.long.is_none();
            if price.web_search == 0 && normalize(&price.model).starts_with("claude-") {
                price.web_search = CLAUDE_SEARCH;
            }
        }
    }
}

static ACTIVE: OnceLock<Table> = OnceLock::new();

/// Use the built-in table without looking for a saved one (`--demo`). Has to
/// be called before the table is first asked for.
pub fn use_built_in() {
    let _ = ACTIVE.set(built_in());
}

/// The table in use, read once.
pub fn active() -> &'static Table {
    // Unit tests must not depend on a file of the person running them.
    ACTIVE.get_or_init(|| {
        if cfg!(test) {
            built_in()
        } else {
            load(&paths::prices_file())
        }
    })
}

// ------------------------------------------------------------------- refresh

/// OpenRouter's USD-per-token text as ticks per token.
fn per_token(v: &Value) -> Option<u64> {
    let usd = crate::json::number(v).filter(|&n| (0.0..1.0).contains(&n))?;
    Some((usd * TICKS_PER_USD as f64).round() as u64)
}

/// The plain (not `:batch` and such) Claude, GPT and Grok models of a reply.
/// Only token prices are taken: the long-prompt, long-lived cache write and web
/// search prices OpenRouter does not give stay as they are.
fn listing(reply: &Value, current: &Table) -> Vec<Price> {
    let mut out: Vec<Price> = Vec::new();
    for m in reply["data"].as_array().into_iter().flatten() {
        let Some(id) = m["id"].as_str() else {
            continue;
        };
        let Some((vendor, name)) = id.split_once('/') else {
            continue;
        };
        if !["anthropic", "openai", "x-ai"].contains(&vendor) || name.contains(':') {
            continue;
        }
        let p = &m["pricing"];
        let (Some(input), Some(output)) = (per_token(&p["prompt"]), per_token(&p["completion"]))
        else {
            continue;
        };
        // A free or unpriced entry is no list price.
        if input == 0 && output == 0 {
            continue;
        }
        let known = current.price(name);
        if out.iter().any(|x| normalize(&x.model) == normalize(name)) {
            continue;
        }
        let mut price = known.cloned().unwrap_or_else(|| Price {
            web_search: if vendor == "anthropic" {
                CLAUDE_SEARCH
            } else {
                0
            },
            long_unknown: true,
            ..entry(&printable(name), Rates::default(), None)
        });
        let old = price.short;
        price.short = Rates {
            input,
            output,
            // With no read price given, reads cost what input does.
            cache_read: per_token(&p["input_cache_read"]).unwrap_or(if known.is_some() {
                old.cache_read
            } else {
                input
            }),
            cache_write: per_token(&p["input_cache_write"])
                .filter(|&w| w > 0)
                .or(old.cache_write),
            write_long: per_token(&p["input_cache_write_1h"])
                .filter(|&w| w > 0)
                .or(old.write_long),
        };
        price.listed = true;
        price.kept = kept_by(p, known, current);
        out.push(price);
    }
    out
}

/// What a refreshed price of a `known` model keeps from before, given the
/// `pricing` the list has for it.
fn kept_by(pricing: &Value, known: Option<&Price>, current: &Table) -> Kept {
    let Some(known) = known else {
        return Kept::default();
    };
    let given = |key: &str| per_token(&pricing[key]).is_some_and(|n| n > 0);
    let built = built_in().price(&known.model).is_some();
    let mut kept = Kept {
        all: false,
        read: per_token(&pricing["input_cache_read"]).is_none(),
        write: known.short.cache_write.is_some() && !given("input_cache_write"),
        write_long: known.short.write_long.is_some() && !given("input_cache_write_1h"),
        long: built && known.long.is_some(),
        search: built && known.web_search > 0,
        from: String::new(),
    };
    if !kept.names().is_empty() {
        kept.from = if !known.kept.from.is_empty() {
            known.kept.from.clone()
        } else if known.refreshed {
            current.as_of.clone()
        } else {
            BUILT_IN_DATE.to_string()
        };
    }
    kept
}

struct Diff<'a> {
    checked: usize,
    changed: Vec<(Rates, &'a Price)>,
    new: Vec<&'a Price>,
    removed: Vec<String>,
}

fn diff<'a>(current: &Table, listed: &'a [Price]) -> Diff<'a> {
    let mut out = Diff {
        checked: listed.len(),
        changed: Vec::new(),
        new: Vec::new(),
        removed: Vec::new(),
    };
    for p in listed {
        match current.price(&p.model) {
            Some(old) if old.short != p.short => out.changed.push((old.short, p)),
            Some(_) => {}
            None => out.new.push(p),
        }
    }
    // Only what an earlier refresh found there can have been removed.
    out.removed = current
        .prices
        .iter()
        .filter(|p| p.listed)
        .filter(|p| {
            !listed
                .iter()
                .any(|x| normalize(&x.model) == normalize(&p.model))
        })
        .map(|p| p.model.clone())
        .collect();
    out
}

/// A price in USD per million tokens, without trailing zeros past the cents.
fn money(ticks: u64) -> String {
    let mut s = format!("{:.4}", ticks as f64 / (TICKS_PER_USD / 1_000_000) as f64);
    while s.ends_with('0') && s.split('.').nth(1).is_some_and(|d| d.len() > 2) {
        s.pop();
    }
    format!("${s}")
}

fn rates_text(r: Rates) -> String {
    let mut out = format!(
        "in {} out {} read {}",
        money(r.input),
        money(r.output),
        money(r.cache_read)
    );
    if let Some(w) = r.cache_write {
        out.push_str(&format!(" write {}", money(w)));
    }
    if let Some(w) = r.write_long {
        out.push_str(&format!(" long-lived write {}", money(w)));
    }
    out
}

fn diff_text(d: &Diff) -> String {
    if d.changed.is_empty() && d.new.is_empty() && d.removed.is_empty() {
        return format!("No price changes, all {} models match", d.checked);
    }
    let mut out = vec![format!(
        "Checked {} models: {} changed, {} new, {} removed",
        d.checked,
        d.changed.len(),
        d.new.len(),
        d.removed.len()
    )];
    for (old, new) in &d.changed {
        out.push(format!(
            "  changed {}: {} -> {}",
            new.model,
            rates_text(*old),
            rates_text(new.short)
        ));
    }
    for p in &d.new {
        out.push(format!("  new     {}: {}", p.model, rates_text(p.short)));
    }
    for model in &d.removed {
        out.push(format!("  removed {model}"));
    }
    out.push(
        "Long-prompt and web search prices are not listed there and stay as they were.".to_string(),
    );
    out.join("\n")
}

/// The override file for a refresh of `current`.
fn saved_file(current: &Table, listed: &[Price], removed: &[String], date: &str) -> Value {
    let mut models = Map::new();
    let row = |p: &Price| {
        let mut v = price_json(p);
        v["listed"] = json!(p.listed);
        v["kept"] = json!(p.kept.names());
        if !p.kept.from.is_empty() {
            v["keptFrom"] = json!(p.kept.from);
        }
        v
    };
    // Earlier refreshes' prices stay, except of models no longer listed.
    for p in current.prices.iter().filter(|p| p.refreshed) {
        if !removed.contains(&p.model) {
            // Replaced below if this refresh lists it.
            let mut old = p.clone();
            old.kept.all = true;
            if old.kept.from.is_empty() {
                old.kept.from = current.as_of.clone();
            }
            models.insert(p.model.clone(), row(&old));
        }
    }
    for p in listed {
        let name = current.price(&p.model).map_or(&p.model, |old| &old.model);
        models.insert(name.clone(), row(p));
    }
    json!({"asOf": date, "source": SOURCE_URL, "models": models})
}

/// Fetch the public model list with `curl`, which Linux, macOS and Windows have.
/// `-q` keeps the user's `.curlrc` out of it.
fn fetch() -> Result<Value, String> {
    let program = process::find_program("curl").ok_or("prices --refresh needs curl on PATH")?;
    let launch = Launch {
        program,
        env: Vec::new(),
    };
    let args = [
        "-q",
        "-fsS",
        "--proto",
        "=https",
        "--max-time",
        "60",
        SOURCE_URL,
    ];
    let out = process::run(&launch, &args, Duration::from_secs(70));
    if !out.success {
        // What curl wrote is not repeated: it may name a proxy and its login.
        return Err(format!("Could not fetch prices from {SOURCE_URL}"));
    }
    serde_json::from_str(&out.stdout).map_err(|_| format!("{SOURCE_URL} did not return JSON"))
}

fn save(file: &Path, content: &Value) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    files::refuse_link(file)?;
    // Written beside and renamed, so a crash cannot leave half a file.
    let part = file.with_extension(format!("json.part-{}", std::process::id()));
    // Removes a leftover of this name, or a link itself, never its target.
    let _ = std::fs::remove_file(&part);
    let mut staged = files::open(&part, OpenOptions::new().write(true).create_new(true))?;
    let done = staged
        .write_all(format!("{}\n", util::json_pretty(content)).as_bytes())
        .and_then(|()| staged.sync_all())
        .and_then(|()| {
            drop(staged);
            std::fs::rename(&part, file)
        });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

fn refresh(yes: bool) -> u8 {
    let current = active();
    let reply = match fetch() {
        Ok(reply) => reply,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let listed = listing(&reply, current);
    if listed.is_empty() {
        eprintln!("The reply listed no Claude, GPT or Grok prices; nothing changed.");
        return 1;
    }
    let d = diff(current, &listed);
    util::say(&diff_text(&d));
    if d.changed.is_empty() && d.new.is_empty() && d.removed.is_empty() {
        return 0;
    }
    if !yes {
        let interactive = std::io::stdin().is_terminal();
        let mut answer = String::new();
        if interactive {
            let _ = write!(std::io::stdout(), "Save refreshed prices? [y/N] ");
            let _ = std::io::stdout().flush();
            let _ = std::io::stdin().lock().read_line(&mut answer);
        }
        if !["y", "yes"].contains(&answer.trim().to_ascii_lowercase().as_str()) {
            util::say(if interactive {
                "Not saved."
            } else {
                "Not saved: there is no one to ask. Use --yes to save."
            });
            return 0;
        }
    }
    let file = paths::prices_file();
    let content = saved_file(
        current,
        &listed,
        &d.removed,
        &time::date_text(Timestamp::now()),
    );
    if let Err(e) = save(&file, &content) {
        eprintln!("Could not save the prices: {e}");
        return 1;
    }
    util::say(&format!(
        "Saved to {}",
        paths::tilde(&file.to_string_lossy())
    ));
    0
}

// ------------------------------------------------------------------ printing

fn to_json(t: &Table) -> Value {
    let models: Vec<Value> = t
        .prices
        .iter()
        .map(|p| {
            let mut v = price_json(p);
            v["model"] = json!(p.model);
            v["source"] = json!(if p.refreshed { "refreshed" } else { "table" });
            v
        })
        .collect();
    json!({"pricesAsOf": t.as_of, "source": t.source(), "file": t.file,
        "currency": "USD", "unit": "per 1M tokens", "models": models})
}

fn render(t: &Table) -> String {
    let file = t.file.as_deref().map_or(String::new(), |f| {
        format!(" from {}", printable(&paths::tilde(f)))
    });
    let mut out = vec![
        format!(
            "API prices · USD per 1M tokens · prices as of {} · {}{file}",
            t.as_of,
            t.source()
        ),
        "Used to work out what usage is valued at (API prices), never as a bill.".to_string(),
        String::new(),
    ];
    let optional = |r: Option<u64>| r.map_or("-".to_string(), money);
    let mut cells = Vec::new();
    for p in &t.prices {
        let mut row = |name: String, r: Rates| {
            cells.push(vec![
                name,
                money(r.input),
                money(r.output),
                money(r.cache_read),
                optional(r.cache_write),
                optional(r.write_long),
                if p.refreshed { "refreshed" } else { "table" }.to_string(),
            ]);
        };
        row(printable(&p.model), p.short);
        if let Some((from, long)) = p.long {
            // "More than 100k" starts at 100,001; the others start at the
            // round figure itself.
            let over = if from % 1000 == 1 { ">" } else { "≥" };
            let from = util::human(from - from % 1000);
            row(printable(&format!("  prompt {over}{from}")), long);
        }
    }
    out.push(table(
        &[
            "Model",
            "Input",
            "Output",
            "Cache read",
            "Cache write",
            "Long-lived write",
            "Source",
        ],
        &cells,
        &[1, 2, 3, 4, 5],
    ));
    out.push(String::new());
    out.push("Claude web searches: $0.01 each. A model not listed has no price here.".to_string());
    out.push(REFRESH_HINT.to_string());
    out.join("\n")
}

/// Run `ai-stat prices`. Returns the exit code.
pub fn run(args: &PricesArgs) -> u8 {
    let t = active();
    if t.broken {
        eprintln!(
            "Warning: {} could not be read in full; built-in prices are used where it fails.",
            paths::tilde(&paths::prices_file().to_string_lossy())
        );
    }
    if args.refresh {
        return refresh(args.yes);
    }
    if args.json {
        util::say(&util::json_pretty(&to_json(t)));
    } else {
        util::say(&render(t));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;

    #[test]
    fn the_same_model_under_other_spellings_and_never_another() {
        let t = built_in();
        for same in [
            "claude-sonnet-5.6",
            "claude-sonnet-5-6-20260101",
            "anthropic/claude-sonnet-5-6",
            "claude-sonnet-5-6[1m]",
        ] {
            assert_eq!(t.price(same).unwrap().model, "claude-sonnet-5-6", "{same}");
        }
        assert_eq!(t.price("gpt-5-4-mini").unwrap().model, "gpt-5.4-mini");
        assert_eq!(t.price("gpt-5.4-2026-03-05").unwrap().model, "gpt-5.4");
        for unknown in [
            "claude-sonnet-5-7",
            "claude-sonnet",
            "gpt-6.3",
            "gpt-5.4-pro",
            "grok-4",
            "unknown",
            "",
        ] {
            assert!(t.price(unknown).is_none(), "{unknown}");
        }
    }

    #[test]
    fn prices_are_whole_ticks() {
        let t = built_in();
        let haiku = t.price("claude-haiku-5-5").unwrap();
        assert_eq!(haiku.short.cache_write, Some(1250));
        assert_eq!(haiku.long.unwrap().0, 100_001);
        assert_eq!(haiku.web_search, TICKS_PER_USD / 100);
        assert_eq!(t.price("gpt-5.4-mini").unwrap().short.cache_read, 750);
        let grok = t.price("grok-4.5").unwrap();
        assert_eq!((grok.short.cache_read, grok.short.output), (3000, 60_000));
        assert_eq!(grok.long.unwrap().1.cache_read, 6000);
    }

    fn reply() -> Value {
        let model = |id: &str, prompt: &str, completion: &str, read: &str| {
            json!({"id": id, "pricing": {"prompt": prompt, "completion": completion,
                "input_cache_read": read}})
        };
        json!({"data": [
            model("anthropic/claude-sonnet-5.6", "0.000002", "0.00001", "0.0000001"),
            model("anthropic/claude-sonnet-5.6:batch", "0.000001", "0.000005", "0.00000005"),
            model("openai/gpt-5.4", "0.000003", "0.000015", "0.00000025"),
            model("x-ai/grok-9", "0.000001", "0.000002", "0.0000005"),
            model("other/claude-sonnet-5.6", "1", "1", "1"),
            model("openai/gpt-free", "0", "0", "0"),
            model("openai/gpt-variable", "-1", "-1", "-1"),
        ]})
    }

    #[test]
    fn a_refresh_says_what_changes_and_overrides_the_table() {
        let current = built_in();
        let listed = listing(&reply(), &current);
        let d = diff(&current, &listed);
        assert_eq!(
            (d.checked, d.changed.len(), d.new.len(), d.removed.len()),
            (3, 1, 1, 0)
        );
        let text = diff_text(&d);
        assert!(text.starts_with("Checked 3 models: 1 changed, 1 new, 0 removed"));
        assert!(
            text.contains("changed gpt-5.4: in $2.50") && text.contains("-> in $3.00"),
            "{text}"
        );
        assert!(!text.contains("batch"), "{text}");

        let dir = TempDir::new("prices");
        let file = dir.path().join("sub").join("prices.json");
        save(
            &file,
            &saved_file(&current, &listed, &d.removed, "2027-01-02"),
        )
        .unwrap();
        let t = load(&file);
        assert_eq!(
            (t.as_of.as_str(), t.source(), t.broken),
            ("2027-01-02", "refreshed", false)
        );
        let gpt = t.price("gpt-5.4").unwrap();
        assert_eq!(gpt.short.input, per_million(3.0));
        assert!(gpt.refreshed && gpt.long.is_some(), "the long rates stay");
        assert!(!t.price("claude-opus-5-6").unwrap().refreshed);
        assert_eq!(t.price("grok-9").unwrap().short.output, per_million(2.0));

        // The same reply again changes nothing.
        let again = listing(&reply(), &t);
        assert_eq!(
            diff_text(&diff(&t, &again)),
            "No price changes, all 3 models match"
        );
        // A model that is no longer listed is removed.
        let fewer = &again[..2];
        let d = diff(&t, fewer);
        assert_eq!(d.removed, ["grok-9"]);
        save(&file, &saved_file(&t, fewer, &d.removed, "2027-01-03")).unwrap();
        assert!(load(&file).price("grok-9").is_none());
    }

    #[test]
    fn a_refresh_marks_the_rates_it_keeps_and_completes_new_claude_models() {
        let current = built_in();
        let reply = json!({"data": [
            {"id": "anthropic/claude-opus-5.6", "pricing": {"prompt": "0.000005",
                "completion": "0.00002", "input_cache_read": "0.0000002",
                "input_cache_write": "0.000005"}},
            {"id": "anthropic/claude-nova-9", "pricing": {"prompt": "0.000001",
                "completion": "0.000002"}},
        ]});
        let listed = listing(&reply, &current);
        let dir = TempDir::new("prices-kept");
        let file = dir.path().join("prices.json");
        save(&file, &saved_file(&current, &listed, &[], "2027-01-02")).unwrap();
        let t = load(&file);

        let opus = &t.price("claude-opus-5-6").unwrap().kept;
        assert!(opus.write_long && opus.search && !opus.write && !opus.read && !opus.all);
        assert_eq!(opus.from, BUILT_IN_DATE);
        let other = &t.price("gpt-5.4").unwrap().kept;
        assert!(other.all && other.from == BUILT_IN_DATE);
        let new = t.price("claude-nova-9").unwrap();
        assert_eq!(new.web_search, CLAUDE_SEARCH);
        assert!(new.long_unknown && new.short.write_long.is_none());
        assert_eq!(new.kept, Kept::default());

        // Checked on the built-in date, nothing is older than the table.
        save(&file, &saved_file(&current, &listed, &[], BUILT_IN_DATE)).unwrap();
        assert_eq!(load(&file).price("gpt-5.4").unwrap().kept, Kept::default());
    }

    #[cfg(unix)]
    #[test]
    fn saving_never_writes_through_a_link() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new("prices-link");
        dir.raw("target", "mine");
        let target = dir.path().join("target");
        let file = dir.path().join("prices.json");

        // A link planted where the file is staged is replaced, not written to.
        for part in [
            "prices.json.part".to_string(),
            format!("prices.json.part-{}", std::process::id()),
        ] {
            symlink(&target, dir.path().join(part)).unwrap();
        }
        save(&file, &json!({"a": 1})).unwrap();
        assert!(std::fs::symlink_metadata(&file).unwrap().is_file());

        std::fs::remove_file(&file).unwrap();
        symlink(&target, &file).unwrap();
        assert!(save(&file, &json!({"a": 1})).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "mine");
    }

    #[test]
    fn a_damaged_file_leaves_the_built_in_prices() {
        let dir = TempDir::new("prices-bad");
        dir.raw("p.json", "{not json");
        let t = load(&dir.path().join("p.json"));
        assert!(t.broken && t.file.is_none() && t.as_of == BUILT_IN_DATE);
        assert!(!load(&dir.path().join("missing.json")).broken);
    }
}
