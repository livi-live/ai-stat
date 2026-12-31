# ai-stat field reference

## Tokens
- `cached` is cache reads plus cache writes. Where logs split them: `cacheRead`, `cacheWrite`. Mostly re-read context.
- New work is `input` + `output`. `total` alone does not show new work.
- `"estimated":true` is a minimum: a session did not finish, and the missing amount is unknown.
- In `sessions --agent` and a named started job (`jobs "NAME" --agent`), `noOutputSessions` (not counted) and `noEndSummarySessions` appear when above zero.

## Billing
- In `accounts[]`, `billing` is `sub` (subscription), `paid` (pay-as-you-go money has been spent, or the login is an API key) or `unknown`. `sub` does not rule out paid extra usage.
- In job `groups`, `billing` is `api_key` only where a vendor's charges cover all of that model's tokens in the job. Otherwise it is `unknown`, meaning the logs can't show whether a subscription or an API key paid.

## Value and cost
- `jobs` (except `jobs --json --grouped`) and `sessions --cost` carry a `cost` object in USD. Its `note` is `Valued at API prices, not a charge`. Job `groups` entries leave unavailable money fields out instead of using `null`.
- `apiPriceUsd`: what the usage is valued at (API prices). A decimal string, `null` if unpriced. Given for the total and in `models[]` (`main`/`helpers`).
- `source`: `vendor` (in the total) or `claude` (in `models[]`) for Claude Code's own estimate (`costUSD`, not money paid), `table` for built-in prices, `refreshed` for refreshed prices, joined with `+` when mixed, or `pricing not available`.
- `billedUsd`: money a vendor reports was charged, `null` if not reported. `billedPartial` marks an incomplete figure. On an `unknown` group entry an amount above zero covers only part of the usage.
- `minimum` marks a lower bound, `unpricedTokens` is usage with no price, and `warnings` lists other limits of the figure.
- `pricesAsOf`: the date of the prices used. It is `mixed`, with `priceDates`, when one job includes usage priced on different dates. `ai-stat prices` shows the table.

## Jobs
- `job start "NAME" [FOLDER] [--allowance 500k]` and `job stop ["NAME"]` mark a job's stretches. Allowance is output tokens and is never enforced.
- `"olderRules":true` marks a job counted under older rules. `possiblyTooHigh` and `partlyRecounted` explain kept figures.
