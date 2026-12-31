//! What usage is valued at (API prices). An estimate, never a charge.
//!
//! Each event is priced on its own, before anything is added up, because the
//! rate can depend on the size of one request. A vendor's own figure (Claude
//! Code's `costUSD`) is used where there is one, else the price table. What a
//! vendor says it billed (Grok) is kept apart.

use super::model::{Event, Session, Tokens};
use crate::prices::{self, Price, Rates, Table, TICKS_PER_USD};
use crate::util::{printable, table};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// What pricing needs beyond the token counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detail {
    /// Cache writes of a tool that reports them as part of `cached` only.
    pub write: u64,
    /// Cache reads and writes, where `cached` holds only their sum and the log
    /// records the writes. Never used for pricing.
    pub split: Option<[u64; 2]>,
    /// The writes kept for longer (Claude's 1-hour ones).
    pub write_long: u64,
    /// Claude writes whose lifetime the log does not give.
    pub write_unknown: u64,
    pub searches: u64,
    /// Claude's session summary counts less than the messages it covers, so
    /// its cost estimate leaves some of them out.
    pub uncovered: bool,
    /// The usage is one request, so its size decides the rate.
    pub single: bool,
    /// The requests it is made of, when they are known one by one.
    pub calls: Vec<Call>,
}

/// One request of a turn.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Call {
    /// Including what was read from or written to the cache.
    pub input: u64,
    pub output: u64,
    pub read: u64,
    pub write: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A sum of costs, in ticks. Also the shape stored with jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Money {
    /// The vendor's figure, for the usage it covers.
    #[serde(skip_serializing_if = "is_zero")]
    pub vendor: u64,
    /// The table's figure for usage the vendor gave none for.
    #[serde(skip_serializing_if = "is_zero")]
    pub table: u64,
    /// The cross-check: both figures for the usage that has both.
    #[serde(skip_serializing_if = "is_zero")]
    pub checked_vendor: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub checked_table: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub from_vendor: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub from_table: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub from_refreshed: bool,
    /// Tokens of models with no price.
    #[serde(skip_serializing_if = "is_zero")]
    pub unpriced: u64,
    /// What a vendor says was charged. `None` is not reported, never zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed: Option<u64>,
    #[serde(skip_serializing_if = "is_false")]
    pub billed_partial: bool,
    /// The part of `billed` shown to be this model's own. Jobs saved without it
    /// show none.
    #[serde(skip_serializing_if = "is_zero")]
    pub own: u64,
    /// The tokens that charges for this model are shown to cover.
    #[serde(skip_serializing_if = "is_zero")]
    pub own_tokens: u64,
    /// Cache reads and writes of the usage whose split is known.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_read: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_write: u64,
    /// Includes a session that did not finish.
    #[serde(skip_serializing_if = "is_false")]
    pub minimum: bool,
    /// Priced at the standard rate where a longer prompt may cost more.
    #[serde(skip_serializing_if = "is_false")]
    pub long_prompt: bool,
    /// Cache writes of unknown lifetime, priced at the shorter one.
    #[serde(skip_serializing_if = "is_false")]
    pub short_writes: bool,
    /// Priced from stored totals, not request by request.
    #[serde(skip_serializing_if = "is_false")]
    pub from_totals: bool,
    /// Priced with a rate older than the price table's date.
    #[serde(skip_serializing_if = "is_false")]
    pub old_rates: bool,
    /// Long-lived cache writes of a model with no rate for them.
    #[serde(skip_serializing_if = "is_false")]
    pub no_long_write: bool,
    /// Long prompts of a model whose long-prompt rate is not known.
    #[serde(skip_serializing_if = "is_false")]
    pub no_long_tier: bool,
    /// A minimum because Claude's estimate leaves out some messages.
    #[serde(skip_serializing_if = "is_false")]
    pub uncovered: bool,
}

impl std::ops::AddAssign for Money {
    fn add_assign(&mut self, o: Money) {
        self.vendor = self.vendor.saturating_add(o.vendor);
        self.table = self.table.saturating_add(o.table);
        self.checked_vendor = self.checked_vendor.saturating_add(o.checked_vendor);
        self.checked_table = self.checked_table.saturating_add(o.checked_table);
        self.from_vendor |= o.from_vendor;
        self.from_table |= o.from_table;
        self.from_refreshed |= o.from_refreshed;
        self.unpriced = self.unpriced.saturating_add(o.unpriced);
        if let Some(billed) = o.billed {
            self.billed = Some(self.billed.unwrap_or(0).saturating_add(billed));
        }
        self.billed_partial |= o.billed_partial;
        self.own = self.own.saturating_add(o.own);
        self.own_tokens = self.own_tokens.saturating_add(o.own_tokens);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.minimum |= o.minimum;
        self.long_prompt |= o.long_prompt;
        self.short_writes |= o.short_writes;
        self.from_totals |= o.from_totals;
        self.old_rates |= o.old_rates;
        self.no_long_write |= o.no_long_write;
        self.no_long_tier |= o.no_long_tier;
        self.uncovered |= o.uncovered;
    }
}

/// The token counts of one priced piece.
#[derive(Clone, Copy, Debug, Default)]
struct Buckets {
    input: u64,
    output: u64,
    read: u64,
    write: u64,
    write_long: u64,
}

fn charge(b: Buckets, r: Rates) -> u64 {
    let write = r.cache_write.unwrap_or(r.input);
    let long = r.write_long.unwrap_or(write);
    let long_tokens = b.write_long.min(b.write);
    [
        (b.input, r.input),
        (b.output, r.output),
        (b.read, r.cache_read),
        (b.write - long_tokens, write),
        (long_tokens, long),
    ]
    .iter()
    .fold(0u64, |sum, &(tokens, rate)| {
        sum.saturating_add(tokens.saturating_mul(rate))
    })
}

/// The tier a prompt of `prompt` tokens is in.
fn tier(price: &Price, prompt: u64) -> Rates {
    match price.long {
        Some((from, long)) if prompt >= from => long,
        _ => price.short,
    }
}

/// The smallest prompt any listed model charges more for.
const LONG_GUESS: u64 = 100_000;

/// The table's figure for some usage, and what is doubtful about it.
struct Listed {
    ticks: u64,
    /// May be too low: the size of the single requests is not known.
    long_prompt: bool,
    old_rates: bool,
    no_long_write: bool,
    no_long_tier: bool,
}

fn list_price(tokens: Tokens, d: &Detail, price: &Price) -> Listed {
    let write = if tokens.cache_read > 0 || tokens.cache_write > 0 {
        tokens.cache_write
    } else {
        d.write.min(tokens.cached)
    };
    let buckets = Buckets {
        input: tokens.input,
        output: tokens.output,
        read: tokens.cached.saturating_sub(write),
        write,
        write_long: d.write_long,
    };
    let fees = d.searches.saturating_mul(price.web_search);
    let prompt = tokens.input.saturating_add(tokens.cached);
    let past = |prompt| price.long.is_some_and(|(from, _)| prompt >= from);
    let (ticks, long_prompt, used_long, largest) = if d.calls.is_empty() {
        let rates = if d.single {
            tier(price, prompt)
        } else {
            price.short
        };
        (
            charge(buckets, rates).saturating_add(fees),
            past(prompt) && !d.single,
            past(prompt) && d.single,
            prompt,
        )
    } else {
        let sum = d.calls.iter().fold(fees, |sum, c| {
            let call = Buckets {
                input: c.input.saturating_sub(c.read.saturating_add(c.write)),
                output: c.output,
                read: c.read,
                write: c.write,
                write_long: 0,
            };
            sum.saturating_add(charge(call, tier(price, c.input)))
        });
        let largest = d.calls.iter().map(|c| c.input).max().unwrap_or(0);
        (sum, false, past(largest), largest)
    };
    let long_writes = buckets.write_long.min(write);
    let kept = &price.kept;
    Listed {
        ticks,
        long_prompt,
        old_rates: (kept.all && (tokens.total > 0 || d.searches > 0))
            || (kept.read && buckets.read > 0)
            || (kept.write && write > long_writes)
            || (kept.write_long && long_writes > 0)
            || (kept.long && used_long)
            || (kept.search && d.searches > 0),
        no_long_write: long_writes > 0 && price.short.write_long.is_none(),
        no_long_tier: price.long_unknown && largest >= LONG_GUESS,
    }
}

/// The table's figure for one event, `None` without a price for its model.
pub fn event_price(table: &Table, e: &Event) -> Option<u64> {
    let price = table.price(e.model.as_deref()?)?;
    Some(list_price(e.tokens, &e.detail, price).ticks)
}

pub fn of_event(table: &Table, e: &Event) -> Money {
    let price = e.model.as_deref().and_then(|m| table.price(m));
    let listed = price.map(|p| (p, list_price(e.tokens, &e.detail, p)));
    let [cache_read, cache_write] = if e.tokens.cache_read > 0 || e.tokens.cache_write > 0 {
        [e.tokens.cache_read, e.tokens.cache_write]
    } else {
        e.detail.split.unwrap_or_default()
    };
    let mut out = Money {
        cache_read,
        cache_write,
        billed: e.billed,
        billed_partial: e.billed_partial,
        own: e.billed.filter(|_| !e.billed_shared).unwrap_or(0),
        own_tokens: if e.charged { e.tokens.total } else { 0 },
        minimum: e.tokens.estimated || e.detail.uncovered,
        uncovered: e.detail.uncovered,
        ..Money::default()
    };
    match e.vendor {
        Some(vendor) => {
            out.vendor = vendor;
            out.from_vendor = true;
            // A share of zero with no tokens of a known model checks nothing.
            if let Some((_, listed)) = listed {
                out.checked_vendor = vendor;
                out.checked_table = listed.ticks;
            }
        }
        None => match listed {
            Some((price, listed)) => {
                out.table = listed.ticks;
                out.from_table = !price.refreshed;
                out.from_refreshed = price.refreshed;
                out.long_prompt = listed.long_prompt;
                out.old_rates = listed.old_rates;
                out.no_long_write = listed.no_long_write;
                out.no_long_tier = listed.no_long_tier;
                let d = &e.detail;
                out.short_writes =
                    d.write_unknown > 0 || (d.write > 0 && price.short.write_long.is_some());
            }
            None => out.unpriced = e.tokens.total,
        },
    }
    out
}

/// A price for totals that are all that is left of some usage: an older saved
/// job. No request sizes or cache write lifetimes are known.
pub fn of_totals(table: &Table, model: &str, tokens: Tokens) -> Money {
    let e = Event {
        model: Some(model.to_string()),
        tokens,
        ..Event::default()
    };
    let mut out = of_event(table, &e);
    out.from_totals = out.unpriced == 0;
    out.short_writes |= tokens.cache_write > 0 && out.unpriced == 0;
    out
}

impl Money {
    /// The estimate shown: the vendor's where there is one, else the table's.
    pub fn total(&self) -> u64 {
        self.vendor.saturating_add(self.table)
    }

    pub fn priced(&self) -> bool {
        self.from_vendor || self.from_table || self.from_refreshed
    }

    pub fn source(&self, vendor: &str) -> String {
        let mut from = Vec::new();
        if self.from_vendor {
            from.push(vendor);
        }
        if self.from_table {
            from.push("table");
        }
        if self.from_refreshed {
            from.push("refreshed");
        }
        if from.is_empty() {
            return "pricing not available".to_string();
        }
        from.join("+")
    }

    /// Take off `removed`, part of `whole` tokens, found to be counted twice:
    /// its price at the model's rates, scaled to the vendor's figure where
    /// there is one. Never below zero.
    pub fn less_usage(&mut self, price: Option<&Price>, removed: Tokens, whole: u64) {
        self.unpriced = self.unpriced.saturating_sub(removed.total);
        // Which of the cache reads and writes were removed is not known.
        (self.cache_read, self.cache_write) = (0, 0);
        let Some(price) = price else {
            // Only a vendor's figure can be here, and nothing to weigh it by.
            self.less_share(removed.total, whole);
            return;
        };
        let listed = list_price(removed, &Detail::default(), price).ticks;
        let mut left = listed;
        if self.from_vendor {
            let (vendor, table) = match self.checked_table {
                0 => (1, 1),
                table => (self.checked_vendor, table),
            };
            let scaled = u128::from(listed) * u128::from(vendor) / u128::from(table);
            let scaled = u64::try_from(scaled).unwrap_or(u64::MAX);
            let taken = scaled.min(self.vendor);
            self.vendor -= taken;
            self.checked_vendor = self.checked_vendor.saturating_sub(scaled);
            self.checked_table = self.checked_table.saturating_sub(listed);
            // What the vendor's part could not take comes off the table's.
            left = (u128::from(listed) * u128::from(scaled - taken))
                .checked_div(u128::from(scaled))
                .map_or(0, |n| n as u64);
        }
        self.table = self.table.saturating_sub(left);
    }

    /// Take `part` of `whole` tokens' worth off.
    fn less_share(&mut self, part: u64, whole: u64) {
        if whole == 0 {
            return;
        }
        let part = u128::from(part.min(whole));
        for v in [
            &mut self.vendor,
            &mut self.table,
            &mut self.checked_vendor,
            &mut self.checked_table,
        ] {
            *v -= (u128::from(*v) * part / u128::from(whole)) as u64;
        }
    }
}

/// "$15.10", "<$0.01" or "$0.00".
pub fn usd(ticks: u64) -> String {
    const CENT: u64 = TICKS_PER_USD / 100;
    if ticks > 0 && ticks < CENT / 2 {
        return "<$0.01".to_string();
    }
    let cents = (ticks.saturating_add(CENT / 2)) / CENT;
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// All the digits, for JSON: "2.035890185".
pub fn decimal(ticks: u64) -> String {
    let mut s = format!("{}.{:010}", ticks / TICKS_PER_USD, ticks % TICKS_PER_USD);
    while s.ends_with('0') && !s.ends_with(".0") {
        s.pop();
    }
    s
}

/// A vendor's dollar figure as ticks.
pub fn ticks(dollars: f64) -> Option<u64> {
    (dollars.is_finite() && (0.0..1e9).contains(&dollars))
        .then(|| (dollars * TICKS_PER_USD as f64).round() as u64)
}

// -------------------------------------------------------------------- summing

/// One model's cost, by main sessions and helpers.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Row {
    pub tool: String,
    pub model: String,
    pub main: Money,
    pub helpers: Money,
    /// From an older saved job, which did not keep them apart.
    pub unsplit: Money,
}

impl Row {
    pub fn all(&self) -> Money {
        let mut sum = self.main;
        sum += self.helpers;
        sum += self.unsplit;
        sum
    }

    fn name(&self) -> String {
        printable(&format!("{} {}", self.tool, self.model))
    }
}

/// The price table an amount was worked out from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub as_of: String,
    pub source: String,
}

impl Stamp {
    pub fn current() -> Stamp {
        let table = prices::active();
        Stamp {
            as_of: table.as_of.clone(),
            source: table.source().to_string(),
        }
    }

    /// As stored with a job; older versions did not store it.
    pub fn stored(v: &Value) -> Stamp {
        let text = |k: &str| {
            let text = v[k].as_str().filter(|t| !t.is_empty());
            printable(text.unwrap_or("unknown"))
        };
        Stamp {
            as_of: text("asOf"),
            source: text("source"),
        }
    }
}

/// What goes under a table with a `*` that no missing end summary explains.
pub const UNCOVERED_NOTE: &str = "* Claude's session summary counts less than the messages it \
     covers (work may have been lost in a crash); what it is valued at (API prices) is a minimum.";

const DAMAGED_PRICES: &str =
    "prices.json could not be read in full; built-in prices are used where it fails";

/// Costs ready to print, with the date of the prices they were worked out from.
#[derive(Clone, Debug)]
pub struct Costs {
    pub rows: Vec<Row>,
    /// The date of the prices, or "mixed".
    pub as_of: String,
    pub price_source: String,
    /// Every date among the amounts, oldest first.
    pub dates: Vec<String>,
    /// The saved price file is damaged.
    pub damaged: bool,
}

impl Costs {
    /// Amounts worked out now.
    pub fn new(rows: Vec<Row>) -> Costs {
        Costs::priced_from(rows, Vec::new())
    }

    /// Amounts worked out from the price tables `stamps`; none means now.
    pub fn priced_from(rows: Vec<Row>, mut stamps: Vec<Stamp>) -> Costs {
        if stamps.is_empty() {
            stamps.push(Stamp::current());
        }
        let unique = |mut all: Vec<String>| {
            all.sort();
            all.dedup();
            all
        };
        let dates = unique(stamps.iter().map(|s| s.as_of.clone()).collect());
        let sources = unique(stamps.into_iter().map(|s| s.source).collect());
        Costs {
            rows,
            as_of: match dates.as_slice() {
                [only] => only.clone(),
                _ => "mixed".to_string(),
            },
            price_source: sources.join("+"),
            dates,
            damaged: prices::active().broken,
        }
    }

    /// What `sessions` used, counted once as the totals count it.
    pub fn of(sessions: &[Session]) -> Costs {
        let mut rows: Vec<Row> = Vec::new();
        let mut stamps = Vec::new();
        for s in sessions {
            if !s.costs.is_empty() {
                match s.priced.is_empty() {
                    true => stamps.push(Stamp::current()),
                    false => stamps.extend(s.priced.iter().cloned()),
                }
            }
            for (model, money) in &s.costs {
                let tool = s.tool.name();
                let at = rows
                    .iter()
                    .position(|r| r.tool == tool && r.model == *model)
                    .unwrap_or_else(|| {
                        rows.push(Row {
                            tool: tool.to_string(),
                            model: model.clone(),
                            ..Row::default()
                        });
                        rows.len() - 1
                    });
                if s.subagent {
                    rows[at].helpers += *money;
                } else {
                    rows[at].main += *money;
                }
            }
        }
        rows.sort_by(|a, b| {
            let (x, y) = (a.all().total(), b.all().total());
            y.cmp(&x).then_with(|| a.name().cmp(&b.name()))
        });
        Costs::priced_from(rows, stamps)
    }

    pub fn total(&self) -> Money {
        let mut sum = Money::default();
        for r in &self.rows {
            sum += r.all();
        }
        sum
    }

    fn unpriced_models(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.all().unpriced > 0)
            .map(Row::name)
            .collect()
    }

    pub fn warnings(&self) -> Vec<String> {
        let all = self.total();
        let mut out = Vec::new();
        if self.damaged {
            out.push(DAMAGED_PRICES.to_string());
        }
        let models = self.unpriced_models();
        if !models.is_empty() {
            out.push(format!(
                "pricing not available for {}; not included in what usage is valued at (API prices)",
                models.join(", ")
            ));
        }
        if all.long_prompt {
            out.push(
                "long-prompt rate may apply: some usage is priced at the standard rate because \
                 the size of each request is not logged"
                    .to_string(),
            );
        }
        if all.short_writes {
            out.push(
                "cache writes of unknown lifetime are priced at the shorter lifetime's rate"
                    .to_string(),
            );
        }
        if all.from_totals {
            out.push("an older saved job is priced from its stored totals only".to_string());
        }
        if all.billed_partial && all.billed.is_some() {
            out.push("the reported cost is partial".to_string());
        }
        if all.old_rates {
            out.push(
                "some usage is priced with rates kept from an earlier date than the refreshed \
                 prices"
                    .to_string(),
            );
        }
        if all.no_long_write {
            out.push(
                "no 1-hour cache write rate is known for some model; those writes are priced at \
                 a shorter-lived rate"
                    .to_string(),
            );
        }
        if all.no_long_tier {
            out.push(
                "no long-prompt rate is known for some model; long prompts are priced at the \
                 standard rate"
                    .to_string(),
            );
        }
        if all.uncovered {
            out.push(UNCOVERED_NOTE.to_string());
        }
        out
    }

    /// "valued at $15.10 (API prices)", with "· cost: $2.00 (reported by the
    /// vendor)" only where a vendor reported one, zero included.
    pub fn headline(&self) -> String {
        let all = self.total();
        let mark = if all.minimum { "*" } else { "" };
        let amount = if all.priced() {
            format!("valued at {}{mark} (API prices)", usd(all.total()))
        } else if all.unpriced > 0 {
            "pricing not available".to_string()
        } else {
            "valued at $0.00 (API prices)".to_string()
        };
        let partly = if all.priced() && all.unpriced > 0 {
            " (some models: pricing not available)"
        } else {
            ""
        };
        let cost = all.billed.map_or(String::new(), |b| {
            format!(" · cost: {} (reported by the vendor)", usd(b))
        });
        format!("{amount}{partly}{cost}")
    }

    /// What it is all valued at, as a table cell: "$15.10", "n/a" or "-".
    pub fn amount(&self) -> String {
        Self::cell(self.total())
    }

    /// The line that goes wherever costs are shown.
    pub fn title(&self) -> String {
        let date = match self.dates.as_slice() {
            [only] => only.clone(),
            several => format!("mixed dates: {}", several.join(", ")),
        };
        format!(
            "Valued at API prices, not a charge · prices as of {date} ({}) · {}",
            self.price_source,
            prices::REFRESH_HINT
        )
    }

    pub fn cell(m: Money) -> String {
        if !m.priced() {
            return if m.unpriced > 0 { "n/a" } else { "-" }.to_string();
        }
        let mark = if m.minimum { "*" } else { "" };
        let more = if m.unpriced > 0 { " + n/a" } else { "" };
        format!("{}{mark}{more}", usd(m.total()))
    }

    /// The table of costs by model, for people. `verbose` adds the cross-check.
    pub fn render(&self, verbose: bool) -> String {
        let mut out = vec![self.title()];
        if self.rows.is_empty() {
            out.push("(no usage to price)".to_string());
            out.extend(self.warnings());
            return out.join("\n");
        }
        let billed = self.total().billed.is_some();
        let unsplit = self.rows.iter().any(|r| r.unsplit != Money::default());
        let line = |tool: &str, model: &str, row: &Row| {
            let all = row.all();
            let mut cells = vec![
                printable(tool),
                printable(model),
                Self::cell(row.main),
                Self::cell(row.helpers),
            ];
            if unsplit {
                cells.push(Self::cell(row.unsplit));
            }
            cells.push(Self::cell(all));
            if billed {
                cells.push(all.billed.map_or("-".to_string(), usd));
            }
            cells.push(if tool == "TOTAL" {
                String::new()
            } else {
                all.source(&tool.to_ascii_lowercase())
            });
            cells
        };
        let mut cells: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| line(&r.tool, &r.model, r))
            .collect();
        let mut total = Row::default();
        for r in &self.rows {
            total.main += r.main;
            total.helpers += r.helpers;
            total.unsplit += r.unsplit;
        }
        cells.push(line("TOTAL", "", &total));
        let mut header = vec!["Tool", "Model", "Main", "Helpers"];
        if unsplit {
            header.push("Unsplit");
        }
        header.push("Valued at (API prices)");
        if billed {
            header.push("Cost");
        }
        let right: Vec<usize> = (2..header.len()).collect();
        header.push("Source");
        out.push(table(&header, &cells, &right));
        out.push(self.headline());
        out.extend(self.warnings());
        if verbose {
            out.extend(self.cross_check_text());
        }
        out.join("\n")
    }

    /// Claude Code's figure against the table's for the same usage.
    fn cross_check_text(&self) -> Vec<String> {
        let checked: Vec<&Row> = self
            .rows
            .iter()
            .filter(|r| r.all().checked_vendor > 0 || r.all().checked_table > 0)
            .collect();
        if checked.is_empty() {
            return Vec::new();
        }
        let mut out = vec![
            String::new(),
            "Cross-check: Claude Code's estimate (costUSD) against the price table, same usage"
                .to_string(),
        ];
        let mut sum = Money::default();
        let mut cells = Vec::new();
        let line = |name: String, m: Money| {
            vec![
                name,
                format!("${}", decimal(m.checked_vendor)),
                format!("${}", decimal(m.checked_table)),
                difference(m),
            ]
        };
        for r in checked {
            sum += r.all();
            cells.push(line(printable(&r.model), r.all()));
        }
        cells.push(line("TOTAL".to_string(), sum));
        out.push(table(
            &["Model", "Claude estimate", "Price table", "Table - Claude"],
            &cells,
            &[1, 2, 3],
        ));
        out
    }

    fn money_json(m: Money, vendor: &str) -> Value {
        let mut out = json!({
            "apiPriceUsd": m.priced().then(|| decimal(m.total())),
            "source": m.source(vendor),
            "billedUsd": m.billed.map(decimal),
        });
        if m.minimum {
            out["minimum"] = json!(true);
        }
        if m.unpriced > 0 {
            out["unpricedTokens"] = json!(m.unpriced);
        }
        if m.billed_partial {
            out["billedPartial"] = json!(true);
        }
        if m.checked_vendor > 0 || m.checked_table > 0 {
            out["crossCheck"] = json!({"vendorUsd": decimal(m.checked_vendor),
                "tableUsd": decimal(m.checked_table)});
        }
        out
    }

    /// The `cost` object of `--json` and `--agent`.
    pub fn to_json(&self) -> Value {
        let models: Vec<Value> = self
            .rows
            .iter()
            .map(|r| {
                let vendor = r.tool.to_ascii_lowercase();
                let mut out = Self::money_json(r.all(), &vendor);
                out["tool"] = json!(r.tool);
                out["model"] = json!(r.model);
                for (key, m) in [("main", r.main), ("helpers", r.helpers)] {
                    if m != Money::default() {
                        out[key] = Self::money_json(m, &vendor);
                    }
                }
                out
            })
            .collect();
        let mut out = Self::money_json(self.total(), "vendor");
        out["note"] = json!("Valued at API prices, not a charge");
        out["currency"] = json!("USD");
        out["pricesAsOf"] = json!(self.as_of);
        if self.dates.len() > 1 {
            out["priceDates"] = json!(self.dates);
        }
        out["priceSource"] = json!(self.price_source);
        out["refresh"] = json!("ai-stat prices --refresh");
        out["models"] = json!(models);
        let warnings = self.warnings();
        if !warnings.is_empty() {
            out["warnings"] = json!(warnings);
        }
        out
    }
}

/// "+$0.0001", with all the digits there are.
fn difference(m: Money) -> String {
    let (a, b) = (m.checked_table, m.checked_vendor);
    let sign = match a.cmp(&b) {
        std::cmp::Ordering::Greater => "+",
        std::cmp::Ordering::Less => "-",
        std::cmp::Ordering::Equal => "",
    };
    format!("{sign}${}", decimal(a.abs_diff(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prices::built_in;

    fn event(model: &str, tokens: Tokens, detail: Detail) -> Event {
        Event {
            model: Some(model.into()),
            tokens,
            detail,
            ..Event::default()
        }
    }

    fn single() -> Detail {
        Detail {
            single: true,
            ..Detail::default()
        }
    }

    #[test]
    fn claude_write_lifetimes_and_searches_have_their_own_rates() {
        let tokens = Tokens::split_cache(1_000_000, 1_000_000, 1_000_000, 3_000_000);
        let detail = Detail {
            write_long: 2_000_000,
            searches: 3,
            ..Detail::default()
        };
        let m = of_event(&built_in(), &event("claude-opus-5-6", tokens, detail));
        // 4 + 20 + 0.20 + 5 + 2*8 + 3*0.01
        assert_eq!(decimal(m.total()), "45.23");
        assert_eq!(m.source("claude"), "table");
    }

    #[test]
    fn the_long_prompt_rate_goes_by_one_request() {
        let table = built_in();
        let at = |input, d: Detail| {
            let tokens = Tokens::new(input, 0, 0);
            of_event(&table, &event("claude-haiku-5-5", tokens, d))
        };
        assert_eq!(at(100_000, single()).total(), 100_000 * 1000);
        assert_eq!(at(100_001, single()).total(), 100_001 * 5000);
        // Several requests together: not known, so the standard rate and a flag.
        let many = at(100_001, Detail::default());
        assert_eq!(many.total(), 100_001 * 1000);
        assert!(many.long_prompt && !at(100_000, Detail::default()).long_prompt);
        // OpenAI's starts at exactly 272k, cached input included.
        let gpt = |input| {
            let tokens = Tokens::new(input, 0, 1000);
            of_event(&table, &event("gpt-5.4", tokens, single())).total()
        };
        assert_eq!(gpt(270_999), 270_999 * 25_000 + 1000 * 2500);
        assert_eq!(gpt(271_000), 271_000 * 50_000 + 1000 * 5000);
    }

    #[test]
    fn known_calls_are_priced_one_by_one() {
        let call = |input| Call {
            input,
            output: 10,
            read: 100,
            write: 0,
        };
        let detail = Detail {
            calls: vec![call(199_999), call(200_000)],
            ..Detail::default()
        };
        let tokens = Tokens::new(399_799, 20, 200);
        let m = of_event(&built_in(), &event("grok-4.7", tokens, detail));
        let short = 199_899 * 20_000 + 100 * 5000 + 10 * 60_000;
        let long = 199_900 * 40_000 + 100 * 10_000 + 10 * 120_000;
        assert_eq!(m.total(), short + long);
        assert!(!m.long_prompt);
    }

    #[test]
    fn codex_cache_writes_are_priced_apart_from_reads() {
        let tokens = Tokens::new(0, 0, 2_000_000);
        let detail = Detail {
            write: 1_000_000,
            single: false,
            ..Detail::default()
        };
        let m = of_event(&built_in(), &event("gpt-6.2-sol", tokens, detail));
        // 0.10 read + 2.50 written, at the 30-minute rate, and a flag.
        assert_eq!(decimal(m.total()), "2.6");
        assert!(m.short_writes);
    }

    #[test]
    fn a_vendor_figure_wins_and_an_unknown_model_has_none() {
        let table = built_in();
        let mut e = event("claude-opus-5-6", Tokens::new(1_000_000, 0, 0), single());
        e.vendor = Some(5 * TICKS_PER_USD);
        let m = of_event(&table, &e);
        assert_eq!(
            (m.total(), m.checked_table),
            (5 * TICKS_PER_USD, 40_000_000_000)
        );
        assert_eq!(m.source("claude"), "claude");

        let unknown = of_event(&table, &event("opus-9", Tokens::new(5, 0, 0), single()));
        assert_eq!((unknown.total(), unknown.unpriced), (0, 5));
        assert_eq!(unknown.source("claude"), "pricing not available");
        let costs = Costs::new(vec![Row {
            tool: "Claude".into(),
            model: "opus-9".into(),
            main: unknown,
            ..Row::default()
        }]);
        assert_eq!(costs.headline(), "pricing not available");
    }

    #[test]
    fn a_cost_is_shown_only_when_a_vendor_reports_one() {
        let costs = |billed| {
            Costs::new(vec![Row {
                tool: "Grok".into(),
                model: "m".into(),
                main: Money {
                    table: 2 * TICKS_PER_USD,
                    from_table: true,
                    billed,
                    ..Money::default()
                },
                ..Row::default()
            }])
        };
        let none = costs(None);
        assert_eq!(none.headline(), "valued at $2.00 (API prices)");
        let text = none.render(false);
        assert!(text.contains("Valued at (API prices)"), "{text}");
        assert!(!text.to_lowercase().contains("cost"), "{text}");
        for (ticks, shown) in [(0, "$0.00"), (3 * TICKS_PER_USD, "$3.00")] {
            let some = costs(Some(ticks));
            assert_eq!(
                some.headline(),
                format!("valued at $2.00 (API prices) · cost: {shown} (reported by the vendor)")
            );
            let text = some.render(false);
            let header = text.lines().find(|l| l.starts_with("Tool ")).unwrap();
            let words: Vec<&str> = header.split_whitespace().collect();
            assert!(words.ends_with(&["prices)", "Cost", "Source"]), "{header}");
        }
        assert_eq!(
            Costs::new(vec![Row::default()]).headline(),
            "valued at $0.00 (API prices)"
        );
    }

    #[test]
    fn a_partial_cost_is_warned_about_only_when_one_is_reported() {
        let costs = |billed| {
            Costs::new(vec![Row {
                main: Money {
                    billed,
                    billed_partial: true,
                    ..Money::default()
                },
                ..Row::default()
            }])
        };
        let said = |c: Costs| c.warnings().iter().any(|w| w.contains("cost is partial"));
        assert!(!said(costs(None)));
        assert!(said(costs(Some(0))));
        assert!(said(costs(Some(TICKS_PER_USD))));
        assert_eq!(costs(None).to_json()["billedPartial"], true);
    }

    #[test]
    fn unknown_rates_of_a_refreshed_model_are_warned_about() {
        let mut table = built_in();
        let mut new = table.price("claude-opus-5-6").unwrap().clone();
        new.model = "claude-nova-9".into();
        new.short.write_long = None;
        new.long = None;
        new.long_unknown = true;
        new.kept.read = true;
        table.prices.push(new);
        let tokens = Tokens::split_cache(100_000, 0, 10, 1000);
        let detail = Detail {
            write_long: 1000,
            ..Detail::default()
        };
        let m = of_event(&table, &event("claude-nova-9", tokens, detail));
        assert!(m.no_long_write && m.no_long_tier && m.old_rates);
        let costs = Costs::new(vec![Row {
            main: m,
            ..Row::default()
        }]);
        let text = costs.warnings().join("\n");
        for part in [
            "1-hour cache write",
            "long-prompt rate is known",
            "earlier date",
        ] {
            assert!(text.contains(part), "{text}");
        }

        let tokens = Tokens::new(5, 5, 0);
        let small = of_event(&table, &event("claude-nova-9", tokens, single()));
        assert!(!small.no_long_write && !small.no_long_tier && !small.old_rates);
    }

    #[test]
    fn a_damaged_price_file_is_said_wherever_costs_are() {
        let mut costs = Costs::new(Vec::new());
        costs.damaged = true;
        assert!(costs
            .render(false)
            .contains("prices.json could not be read"));
        let json = costs.to_json();
        assert!(json["warnings"][0]
            .as_str()
            .unwrap()
            .contains("prices.json"));
    }

    #[test]
    fn a_removed_part_comes_off_at_its_price_not_its_token_share() {
        let table = built_in();
        let price = table.price("claude-opus-5-6");
        let tokens = Tokens::split_cache(0, 100_000, 10_000_000, 0);
        let mut e = event("claude-opus-5-6", tokens, Detail::default());
        // Claude's figure is twice the table's $4.
        e.vendor = Some(8 * TICKS_PER_USD);
        let mut m = of_event(&table, &e);
        m.less_usage(price, Tokens::new(0, 50_000, 0), tokens.total);
        assert_eq!(decimal(m.total()), "6.0");
        assert_eq!(decimal(m.checked_table), "3.0");
        m.less_usage(price, Tokens::new(0, 1_000_000_000, 0), tokens.total);
        assert_eq!(m.total(), 0);
    }

    #[test]
    fn amounts_print_in_dollars() {
        assert_eq!(usd(0), "$0.00");
        assert_eq!(usd(1), "<$0.01");
        assert_eq!(usd(151_000_000_000), "$15.10");
        assert_eq!(decimal(20_358_901_850), "2.035890185");
        assert_eq!(ticks(1.8725518349999994), Some(18_725_518_350));
        assert_eq!(ticks(f64::NAN), None);
    }
}
