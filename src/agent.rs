//! What the two `--agent` outputs share: one line of compact JSON, made to cost
//! an AI agent as few tokens as possible. The schemas are in docs/DESIGN.md.

use serde::Serialize;

/// Raised when a key or value changes meaning or goes away.
pub const SCHEMA_VERSION: u32 = 1;

/// The warning codes. `serde` writes `QueryFailed` as `query_failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// `accounts.conf`, `settings.conf` or `config.toml` could not be read, or
    /// has a bad line.
    Config,
    /// A reserve rule in `config.toml` matches no reported limit.
    ReserveUnmatched,
    /// A limit query gave no answer.
    QueryFailed,
    /// The tool answered, but has no plan limits for this login.
    NoLimits,
    /// This Grok edition cannot report plan usage.
    GrokUnsupported,
    /// Money is being spent, or the login is billed per token.
    PaidUsage,
    /// Whether usage is billed per token could not be told.
    BillingUnknown,
    /// Old numbers, because the live query failed.
    Stale,
    /// A window came without a usage percentage.
    UnknownUsage,
    /// A vendor's reply lacks a limit or field that it normally has.
    FieldMissing,
    /// Session totals may leave out an account's sessions.
    SessionsMissing,
    /// Session records are damaged, incomplete or cannot be split by time.
    IncompleteUsage,
    /// Some session usage may be counted twice.
    PossibleDoubleCount,
    /// The provider says included usage is blocked, whatever the percentage.
    UsageRestricted,
    /// Paid use past the plan is switched on or available, nothing seen spent.
    PaidFallback,
    /// A window is at or below the `--warn-below` threshold.
    LowAllowance,
    /// A reset time or percentage that cannot be right.
    InvalidReading,
    /// A live reading whose reset time has already passed.
    ResetPassed,
    /// The tool was told not to fetch, so its numbers may be old.
    PossiblyCached,
}

#[derive(Clone, Debug, Serialize)]
pub struct Warning {
    pub code: Code,
    pub text: String,
    /// The model or quota bucket, when the warning is not about the whole plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// From an old reading, so it may no longer be true.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// What `--agent` says in place of `text`, when `text` quotes a program.
    #[serde(skip)]
    pub brief: Option<String>,
}

impl Warning {
    /// A warning about the whole account, as of now.
    pub fn new(code: Code, text: impl Into<String>) -> Warning {
        Warning {
            code,
            text: text.into(),
            scope: None,
            stale: false,
            brief: None,
        }
    }
}

/// The value as compact JSON on one line.
pub fn line<T: Serialize>(value: &T) -> String {
    // Our types have only string map keys, so this cannot fail.
    serde_json::to_string(value).expect("serializing to memory")
}
