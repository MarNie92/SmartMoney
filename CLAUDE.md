# SmartMoney – project context for Claude

## Purpose and safety boundary

SmartMoney detects conspicuous Polymarket wallets (possible insiders), alerts
via Telegram and tests signals with paper trading. It must **never** submit
real orders or hold keys for trading. Analysis, signals and simulation only.

The user communicates in German; code, commits and docs are in English.

## Architecture

Rust 2021 Cargo workspace, crates prefixed `smartmoney-`:
`core` (types, config), `collector`, `store` (SQLite/sqlx), `scorer`, `bot`
(Telegram HTTP API via reqwest, no framework), `web` (axum, SSR / light JS), `sim`, `backtest` (CLI), plus the
binary `apps/smartmoney-daemon` running all services on tokio.
Target: headless Oracle Cloud Always Free VM (Ampere, aarch64 Linux); the
dashboard is reached only via Tailscale (no public port) with a token.

## Conventions

- Conventional Commits in English (`feat:`, `fix:`, `test:`, `docs:`,
  `chore:`, `refactor:`), small logical commits, push after each step.
- Larger features on `feature/<name>`, merged into `main` when done.
- Before every commit: `cargo fmt --all`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace` must be green.
- Secrets only via env vars (`Secret` type, redacted Debug, `#[serde(skip)]`
  so they cannot be set in TOML). Never commit `.env`, `config.local.toml`,
  `*.db`, logs.
- Config structs use `#[serde(default, deny_unknown_fields)]`; keep
  `config.example.toml` in sync (a test parses it).
- Env overrides go through `Config::apply_env(lookup)` so tests need no
  process env mutation.
- Timestamps: unix epoch seconds (`INTEGER`); money in USDC (`REAL`).
- Tests are mandatory for scorer, API parsers and sim settlement.
- Check docs.polymarket.com before implementing API calls; ask the user
  before assuming API fields the docs do not clarify.

## Polymarket API notes (verified against live responses 2026-11-08)

- Data API v1 is retired (2026-11-02). Use `/v2/*`: snake_case fields,
  cursor pagination (`cursor` / `pagination.next_cursor`), `offset` is a 400.
- `/v2/trades`: `size` = shares, `price` = USDC/share, `timestamp` = epoch
  seconds, newest first. `filter_type=CASH&filter_amount=2000` filters by
  USDC value (verified). `outcome_index` 999 = unlabeled.
- `/v2/user-stats`: `trades` = distinct markets traded, `join_date` (s, may
  be null), `all_time_pnl.trade_count` = fills. Fallback for wallet age:
  `/v2/activity?user=..&sort_direction=ASC&start=1&limit=1`.
- `/v2/positions?user=`: `current_value`, `total_cost_usdc` (USDC).
- `/v2/resolutions?condition=`: `status` ("resolved" when final),
  `payouts` in micro-USDC per share (`[0, 1000000]` = outcome 1 won).
- Gamma `/markets?condition_ids=..&include_tag=true&closed=any`:
  `outcomes`, `outcomePrices`, `clobTokenIds` are JSON arrays inside strings;
  `category` is empty, so the category is derived from tag slugs + question
  (`smartmoney_core::classify_market`). Dates: RFC 3339 or
  `2026-11-08 16:36:53.76+00`.
- CLOB `/book`: price/size are strings, **bids ascending and asks descending
  (best last)**, `timestamp` in ms. We normalize to best-first. `/midpoint`
  returns `{"mid": ".."}`. `/prices-history` is retired
  (410), see 2026-12-27.
- Rate limits (per 10 s): Data v2 general 800, `/v2/trades` 300; Gamma
  `/markets` 300; CLOB `/book` 1500; 429 + `Retry-After`. Our client paces
  to `max_requests_per_10s` (default 50) and retries 429/5xx with backoff.
- Gamma `/events` and `/events/keyset` with `limit` > 50 answer 406
  `gzip_required` without `Accept-Encoding: gzip` (since ~2026-11-13;
  reqwest's gzip feature handles it, curl needs `--compressed`).
- Sports: per match one moneyline event (three binary markets, questions
  "Will X win on <date>?" / "... end in a draw?") with `gameStartTime` and
  `sportsMarketType` on the market. No men's Serie A match events; the
  `serie-a` tag carries only specials.
- Volume: ~7 trades >= $2,000 per minute (2026-11-08), mostly sports.
- Fees (docs.polymarket.com/trading/fees.md, checked 2026-11-10): taker only,
  `fee = shares * rate * p * (1 - p)` with `feeSchedule.rate` per market
  (crypto 0.07, sports 0.05, politics/tech/finance 0.04, geopolitics 0);
  makers get `rebateRate` (15-25 %) of the taker fees. As share of stake:
  `rate * (1 - p)`. Rolled out Jan-Mar 2026. Earlier follow/copy returns in
  the backtests did not subtract fees (`simulation.fee_bps` = 0).

## Environment notes

- Dev machine: Windows 11, Rust via rustup (`~/.cargo/bin`, may need to be
  added to PATH in Git Bash), MSVC Build Tools 2022 installed.

## Score fix 2026-11-15 (SCORER_VERSION 2)

The user noticed that live alerts clustered at score 61 and were mostly
big sports games. Diagnosis from the live database: additive weights
freshness 25 + relative size 20 + concentration 15 equal the alert
threshold 60, and concentration is not independent of freshness (a
fresh wallet has one position by construction: 63 % of fresh wallets
scored maximum concentration vs 24 % of established ones). So any
fresh wallet buying big and concentrated alerted, with sports adding
15 x 0.1 = 1.5 -> 61. 34 of 86 alerts sat at exactly 61; 74 % had
neither a longshot price nor a wallet cluster; mean 24 h volume of the
alerted markets was $266k (liquid public markets, not niches). Fix:
the additive mode now damps concentration by freshness
(conc x (1 - fresh_factor)), which the multiplicative mode always did.
Replaying stored scores: 89 alerts -> 7, sports 43 -> 0, crypto 5 -> 0,
remaining ones politics (2) and corporate (5). Old rows keep their v1
scores; the backfill only scores trades that have no score row, so a
version bump deliberately does not rescore (that would re-alert
history over Telegram).

## Alert rule 2026-11-23: a marker is required

After the v2 score fix the alerts clustered again, now at 60-64 (97 of
120) and three quarters in one category. Checked the obvious suspect
first: market age. It was wrong. The alerted markets had a median age
of 26.7 days, several 280-496 days (2028 election markets), so
"brand-new market" does not explain it. The common factor is thin
24 h volume, of which youth is only one cause.

The real defect is the same arithmetic as before: wallet freshness
(25) + relative size (20) + a niche category (15) equal the alert
threshold of 60, so three weak signals reach the bar on their own.
Fix: an alert additionally needs a longshot price or a wallet cluster,
the two components that encode "somebody may know something" rather
than "something is unusual". `scorer::is_alert` and
`has_insider_marker`, switchable via
`ScoringConfig::alert_requires_marker`, applied by the daemon, the
scorer log and the dashboard so all three agree. On the live sample
this cuts 120 alerts over 8 days to 43 (about 5 a day). No schema
change: the components were already stored.

## De-vig test and anchor2 retirement (2026-11-23)

The live anchor2 run lost 25.9 % over 24 settled bets, with every
losing dollar in longshots (under 40c: 1 win in 13). Hypothesis: the
proportional de-vig spreads the bookmaker margin evenly although it
sits mostly on longshots, so the anchor overstates them and pushes us
to buy exactly the side Polymarket already overprices (see the
calibration test). Tested by adding power and Shin de-vigging
(`anchor::Devig`, bisection solvers, `observations_with`) and
replaying the cached Phase 1g-b sample.

Result: the mechanism is real but the cure is not. Power and Shin do
move bets away from longshots (38 -> 11 and 13 bets under 25c), yet
all three methods give a Brier advantage of -0.0001 over the same 4886
observations, with CIs spanning zero. The half-2 strategy returns look
good (+12 / +19 / +45 %) but rest on 97 / 52 / 46 bets and every CI
includes zero; the accuracy test is far more powerful and says there
is nothing. Per the agreement made before the test, anchor2 is
retired: `AnchorSimConfig::enabled` defaults to false. Its two open
positions still settle through the normal resolution loop.

## Deployment (live since 2026-11-14)

Runs on an Oracle Cloud Always Free VM (Ampere A1, 4 OCPU / 24 GB,
eu-frankfurt-1 AD-2, Ubuntu 24.04, hostname `oddshunter`). Console
capacity errors were solved by launching through the OCI API across all
three availability domains: AD-1 was full, AD-2 free. systemd unit
`smartmoney`, binary `/opt/smartmoney/bin`, database
`/var/lib/smartmoney/smartmoney.db`, secrets in
`/etc/smartmoney/smartmoney.env` (640 root:smartmoney), nightly backup
timer 03:30 UTC keeping seven archives. Dashboard binds to the
Tailscale address only; no public port but SSH. Setup steps and
everyday commands: `docs/DEPLOY.md`.

## Mechanical arbitrage: weather buckets and ladders closed (2026-11-24)

Two checks, both negative, so neither needs repeating. They say nothing
about sports matches with many related markets, where one bot does earn
(see "Match set scanner").

Multi-outcome sums: in weather bucket events exactly one bucket wins,
so the YES prices must sum to 1. Across six active events buying every
YES costs 1.008-1.010 and selling every YES brings 0.987-0.999. No gap
in either direction; the ~1 point on each side is the market makers
wage, which is where the bot profit in the wallet profile comes from.

Deadline ladders: 797 open events scanned, 52 ladders, 45 checked
against live books. Genuine violations after fees: zero. Two rounds of
false positives are worth remembering, because both looked like money:
(1) survival markets ("ceasefire continues through <date>") run the
other way, a later date is LESS likely, which produced nine fake
arbitrages worth up to 27 points; (2) ladders whose rungs are numeric
thresholds ("Math Arena score 1575 / 1600") parse as years but order
like survival markets, a higher threshold being harder. The scanner
must classify the direction of the implication per event before
comparing anything (scratchpad ladders2.js).

## Settlement was broken until 2026-12-02 (three faults)

The user noticed finished bets were not showing. Three separate
defects, all now fixed with regression tests:

1. The resolution loop only accepted a payouts array from
   /v2/resolutions, which for many resolved markets returns only an
   undocumented proposed_price. 81 paper positions sat open although
   their market had ended. The Gamma final-price fallback the backtest
   had used since 2026-11-09 now lives in smartmoney-collector::api
   (gamma_payouts) and both callers share it.
2. The dashboard listed positions open-first with a limit of 40, so
   with 228 open positions no settled one was visible, and the summary
   counted only that page. Listings are now per status and the totals
   come from sim_account_stats.
3. The resolution queue holds every market ever collected (2943) and
   was walked 25 per 10 min by last-checked order, so a held position
   waited up to a day. Markets with an open simulated position now sort
   first and the batch is 100.

Lesson for future work: a measurement that shows nothing is a bug
report until proven otherwise. Had the review run on 2026-12-07
without this, it would have drawn conclusions from whichever subset
happened to have settled.

## The trades API is cached about five minutes (2026-12-06)

Logged polls were 300 s apart although the collector is configured for
30 s, which looked like a starved collector dropping trades. It was
not. The "collected trades" line is only written when a poll finds
something new, and debug logging showed polls firing exactly every
30 s. Measured directly against /v2/trades: the newest trade stayed at
20:12:35 through eight requests over 290 s, then jumped to 20:18:05.
The endpoint is served from a cache that refreshes roughly every five
minutes, so nine polls in ten legitimately see nothing new and each
refresh delivers 55-79 trades at once.

No trades were lost. OVERLAP_SECONDS was nevertheless raised from 300
to 900: it sat exactly on the refresh interval, and re-examined trades
cost nothing because the UNIQUE constraint drops them. A poll itself
takes about 30 s, nearly all of it enrichment (0.3 s paging); the
resolution pass takes 40 s for 100 markets. Both are logged, the poll
only when it exceeds 120 s.

Lesson, the mirror image of the settlement one: a measurement that
looks broken is not proof that it is. Both the alarm and the
all-clear need their own evidence.

## favorites98 interim review 2026-12-06, and the plan to 2027-02-06

92 settled (90 won, 2 lost), +$66.51 = **+0.72 %**, per-bet spread
15.2 %, so the 95 % interval runs **-2.37 % to +3.82 %**. The loss rate
of 2.2 % is a little under the 3 % the 97c entry implies, so the tail
risk behaves as priced. The backtest's +3.1 % is still inside the
interval but the estimate sits at a quarter of it: not refuted, not
shown. 221 positions remain open, 169 of them maturing in 21-45 days,
entries run about 13 a day.

**Defect in our own pre-registration, found here:** the criterion says
"ROI after fees > 0 with >= 100 settled positions", with no
significance requirement. At 15 % spread and 100 bets, a strategy with
no edge passes that half the time, and we will cross 100 within days
at a positive ROI. The rule was written too weak in November. It is
deliberately not being rewritten after seeing data; instead, when 100
is reached, record that it is formally met AND that it proves nothing.
It is not a green light for real money.

**Decision taken 2026-12-06: run to the pre-registered 2027-02-06, no
earlier.** Projected ~300 settled by then, narrowing the interval to
about +-1.7 %, which settles whether +3.1 % holds. A +1 % edge stays
undecidable either way (that needs ~1800 bets, roughly half a year).
Stopping early because the number currently looks positive is exactly
the error avoided all along. Change nothing in the meantime.

Also still open: the user wants the project renamed from SmartMoney to
OddsHunter (repo, crates, service, paths, database) — a flat rename
plus a redeploy.

## Dead order books invented losses (2026-12-19)

The review on day 34 showed favorites98 at 140 settled, 134 won, 6
lost, **-1.20 %** (bootstrap 95 % CI -4.86..+1.74), so the
pre-registered criterion (ROI > 0 at >= 100 settled) was for the first
time decidable and formally **failed**. Checking the losers first, per
the settlement lesson, showed the measurement was partly an artefact.

Four of the six losses sat at >= 98c and two of them were the same
match (Hull City O/U 4.5 and O/U 5.5), which cannot both happen. The
settlement was right: Gamma, the CLOB `/markets/<id>` tokens and the
stored `outcome_index` all agree that we held "Over" and that "Under"
won. The fill was wrong. The stored snapshot:

    Over token:  bids []   asks [[0.97,18.19],[0.98,31.0],[0.99,65.42]]
    Under token: bid 0.06  ask  -
    Chargers 1H: bids []   asks [[0.98,75.0]]   -> we took exactly 75.0

These are not markets. Polymarket's newer sports sub-markets
(`sportsMarketType`: team totals, half spreads; condition ids
`0x01..` padded with zeros, **sequential** clob token ids) can hold a
single leftover sell order in a near-worthless token and no bid at
all. The engine walked those asks, bought the losing side at 97-98c
and consumed the whole book; `MIN_FILL_FRACTION` passed because $73
clears half of a $100 stake. Their share of entries was growing fast:
KW45-47 0 %, KW48 19 %, KW49 22 %, KW50 37 % — a market class that did
not exist in the backtest sample at all.

Fix: `engine::book_defect` rejects a fill when the book has no bid, or
when best ask - best bid exceeds `simulation.max_book_spread`
(default 0.10). The threshold is not fitted to the losses: of 503
two-sided fills so far 368 sat inside 2c, 107 at 2-5c, 17 at 5-10c and
11 wider, and 7 of those 11 were above 50c (a lone 2-4c bid against a
98c ask), the same pathology as no bid at all. Over the existing
sample the rule rejects 19 of 511 fills, which hold 6 of 140 settled
positions and 3 of the 6 losses (-47.0 % on $573.57). The 492 it keeps
run 134 settled, 3 lost, **+0.76 %**, essentially the +0.72 % of
2026-12-06. Affected ids, for a later re-evaluation: no bid 386, 388,
446 (settled, total loss) and 447, 472, 473, 496, 515 (open); spread
over 10c 141, 178, 198, 281, 458, 495, 536, 563, 577, 578, 584.

Second, smaller defect found in the same pass: two open positions
carried `outcome_index` NULL, and settlement logs "cannot settle:
unknown outcome index" and skips, so they would have stayed open for
ever and dropped out of the sample unnoticed. `engine::outcome_index_for`
now derives the index from the token's place in the market's token
list, on both the open and the settle path, and logs an error when a
stored index and the token list disagree.

This is a bug fix, not a rule change: the entry rule, the stake, the
horizon and the evaluation date are untouched, and the fix was chosen
from what a tradable book is, not from which positions lost. The run
to 2027-02-06 stands. Neither -1.20 % nor +0.76 % is currently a
statement about the hypothesis, because up to a third of recent
entries came from a population the backtest never covered.

Deliberately **not** done: the 13 open rejected positions were left in
the live database to settle normally rather than being voided, and the
new sports sub-markets were not excluded from the entry rule. Dropping
an entry class after seeing its losses is the error this project has
avoided throughout; they are recorded as a subset instead, so both
readings stay available at the evaluation.

Also in that pass, reported but not decided: the `alerts` strategy
puts 8 of its 23 entries at >= 99.7c, risking $100 to win $0.10-0.30
(position 421 earned exactly $0.10). Its pre-registration assumed
~15.8c entries and caps only the move relative to the trigger, not the
absolute price. At 4 of 60 settled it is inconclusive by design, but
the entry distribution is bimodal, not centred where the registration
expected.

## Status check 2026-12-21: the dead-book diagnosis held

Two days after the fix went live (deployed 2026-12-19 20:53 UTC),
favorites98 reads 148 settled, 137 won, 11 lost, 372 open, **-4.31 %**
overall. All five losses added since the review are exactly the ids
the 2026-12-19 pass had already listed as dead-book fills (447, 458,
472, 473, 495); eight more of that subset are still open and will
drag the headline number further. Excluding the 19 recorded ids the
run is 137 settled, 3 lost (2.2 %), **+0.77 %**, bootstrap 95 % CI
**-2.17..+3.02** (20k resamples, per-bet spread 15.2 pp) — unchanged
from the +0.76 % at 134 settled. So the artefact reading was right and
nothing new broke.

The rule itself works: five rejections since the deploy, all
`spread too wide` (one at bid 0.06 / ask 0.96), and of the nine
entries since, none is a sports sub-market (`0x01..`) against 37 % in
KW50. Entries fall accordingly, 9-17 a day before to 6 on 2026-12-20,
the first full day after — one day is not yet a rate.

Sample size to the evaluation is not at risk: 346 of the 364 clean
open positions end by 2027-02-06, so about 480 settled rather than
the ~300 projected on 2026-12-06, narrowing the interval to roughly
+-1.4 pp. anchor2 has finished settling (26 settled, -31.6 %, 0 open)
as planned. favorites98-warmup stands at 18 settled, 18 won, +2.56 %.

Found while rechecking: `sim_fills.snapshot_id` was `None` for all 599
fills, hardcoded in `service::open_position`, and the sim never
persisted the live book it walked. That is why the 2026-12-19 pass had
to substitute the collector's snapshot of the triggering trade. Fixed
with a regression test; it is observability only, no entry rule, stake,
horizon or date is touched.

## Status check and rewards20 (2026-12-27)

favorites98: 167 settled, 153 won, 14 lost, -5.34 % overall. Without the
19 recorded dead-book fills 153 settled, 3 lost, **+1.0 %**, bootstrap
95 % CI -1.66..+3.01. alerts: 11 settled, 1 won, -91 %, inconclusive.
Nothing changed in either rule.

API changes found on the way:

- CLOB `/prices-history` answers 410. Use Data API `/v2/prices-history`
  (`token_id`, `start`, `end`, `bucket_seconds`, `limit` up to at least
  5000, cursor); rows are `{timestamp, price}`.
- Taker fees changed: crypto 0.01 (BTC 5/15-minute markets 0.05),
  elections and tech 0.05, other politics, economics, culture and weather
  0.01. Rates differ within our categories, so live fills now read
  `feesEnabled` / `feeSchedule.rate` of the market (`market_fee_rate`);
  `fees::fee_rate` stays as the November table for old backtests.
- Maker rebates start at $200k weighted 30-day volume, so 0 for us.
- Rewards: CLOB `/rewards/markets/multi` (sorted by `rate_per_day`) and
  `/rewards/markets/{condition_id}`; about 8,000 markets paying about
  $75k a day in total. Batched books: `POST /books`.
- `/v2/trades?condition=`: `start` did not limit the result, so
  `market_trades_since` pages newest-first and filters itself.
- Geoblock: Germany is close-only, on the API as well. The VM stands in
  Frankfurt and could not open real positions.

New paper test **rewards20** (rules in ROADMAP Phase 5, registered before
the code): a simulated two-sided 100-share quoter in 20 reward markets
for 28 days. `market_maker.rs` is the pure replay engine, `rewards.rs`
the service, tables `mm_markets`, `mm_fills`, `mm_days`. Books are
recorded live and replayed 12 minutes later because the trades feed lags;
unreplayed books live in memory, so a restart loses at most that window
(quotes count as cancelled, no rewards accrue). It is separate from
`sim_accounts`. The retrospective check leaned negative (16 markets:
$238/day rewards vs $329/day price jumps), so a loss is a likely outcome.
Rewards are modelled, never observed: treat them as an estimate.

## Kalshi sports scanner (2027-01-01)

`crates/smartmoney-arb` (binary `smartmoney-arb run | pairs | report`),
rules in ROADMAP Phase 5 "kalshi-arb", registered before the code. Own
process, own unit, own database `arb.db`; not part of the daemon.

- Kalshi public API without an account: `/milestones` (start times,
  sorted), `/markets?series_ticker=` (a comma list in `event_ticker`
  returns nothing), `/markets/orderbooks?tickers=..&tickers=..` (100 per
  call, bids only, prices as strings). Milestone `start_date` is the
  kick-off; `occurrence_datetime` is about the end. Limits for anonymous
  requests are unpublished: 3 parallel readers got many 429s, 2 per second
  for discovery works.
- Winner markets match by start time and both team names; NBA/NFL by team
  code, because Polymarket says "Spurs" and Kalshi "San Antonio". Men and
  women of one college can play at the same time.
- Polymarket's NO book is exactly the mirrored YES book (45 of 45).
- Kalshi settles via `settlement_value_dollars` once `finalized`. Both
  platforms pay a "fair price" when a match is cancelled, not necessarily
  the same one.

## Match set scanner (2027-01-01)

`crates/smartmoney-sets` (binary `smartmoney-sets run | report | verify |
markets`), rules in ROADMAP Phase 5 "match-sets", registered before the code.
Own process, own unit, own database `sets.db`. A set is two or three outcomes
of different markets of one match of which at least one always pays $1.

- `model.rs` turns a market into a statement about the final result and
  finds every set by enumeration (about 1.9 million over two days of
  matches). Wordings it does not know exactly are left out. `verify` replays
  settled matches: run it after any change to the model.
- `engine.rs` is pure: books and clock come from outside.
- CLOB `POST /prices` (500 rows, so 250 tokens with both sides): `BUY` is
  the best bid, `SELL` the best ask, strings although documented as numbers,
  a missing side is 0 or 1, closed tokens are missing. Same prices as
  `/books` at a twentieth of the size. 500 requests per 10 s each, counted
  per IP address over all programs. The 429 text names 80 per 10 s, which is
  outdated: 575 passed within 7 s before the first refusal (2027-01-01).
- `/v2/resolutions?condition=` takes at most 20 comma-separated ids. Few
  resolved markets lack `payouts`; only then the final Gamma prices count,
  and only if the row says `resolved`.
- Gamma `acceptingOrders` is the documented sign that a market takes
  orders. Gamma repeats an identical query for up to five minutes; a changed
  `limit` gets a fresh answer.
- `secondsDelay`: buying orders in most sports markets are held for 1 s,
  before and during play. Exchange minimum: 5 shares per order.
- One match is spread over several events with the same slug up to the date.
  Cancelled matches settle every market at its last fair price (since about
  2026-12-19; before that spreads and totals 50/50).
- Winners of single esports maps are settled inconsistently too often and
  are left out.

## Running paper tests (2027-01-02)

Rules are registered in ROADMAP Phase 5 and frozen until the end given here.
Change nothing that touches them and judge nothing early.

- match-sets: service `smartmoney-sets`, 2027-01-01 23:36:52 to 2027-01-15
  23:36:52 UTC, then at most three days of settlements. `sudo -u smartmoney
  /opt/smartmoney/bin/smartmoney-sets --db /var/lib/smartmoney/sets.db report`
- kalshi-arb: service `smartmoney-arb`, 2027-01-01 19:00 to 2027-01-08 19:00
  UTC, then at most three days of settlements. Same command with
  `smartmoney-arb` and `arb.db`.
- rewards20: inside the daemon, 2026-12-27 16:36 to 2027-01-24 16:36 UTC.
  Restarting the daemon costs it up to 12 minutes.
- favorites98: inside the daemon, evaluation on 2027-02-06.

Both scanners resume after a restart and exit by themselves at the end.

## Current status

The plan lives in `ROADMAP.md` (phases 1-8); update its checkboxes as work
progresses. Direction since 2026-11-10: insider signals and mirror signals
(proven wallets) share one signal pipeline (dashboard, Telegram, paper
trading per strategy).


Milestones 1-3 done.
- Collector (`smartmoney-collector`): `PolymarketClient` (read-only, pacing +
  backoff), `Collector::poll_once` (dedup via UNIQUE, high-water mark in
  `kv_state` with 300 s overlap, first run 1 page only), enrichment
  (market/wallet cached `enrich_cache_minutes`), order book snapshot per
  trade, resolution check every 10 min. Emits `CollectorEvent`.
- Scorer (`smartmoney-scorer`): pure `model::score(ScoreInput, cfg)` (shared
  with the backtest; no I/O, measured at trade time), `Scorer` service
  consumes `CollectorEvent`, persists `scores` (upsert per trade,
  `SCORER_VERSION`), backfills unscored trades on start, emits
  `ScorerEvent::{Scored, MarketResolved}`. Runtime threshold override in
  `kv_state` key `scoring.alert_threshold` (`effective_threshold`).
- Daemon pipeline: collector -> scorer -> logger (logs `ALERT` lines). Bot and
  sim will replace the logger as consumers of `ScorerEvent`.
- Mini dashboard pulled forward from milestone 7 (user wanted visual
  feedback): `smartmoney-web` with axum + maud (server-rendered), feed with
  breakdown strip + live refresh (`/live` fragment), wallet page, token
  middleware (cookie `sm_token` or `?token=`), loopback-only without token.
  German UI copy. Design: cool fog palette + dark mode, Archivo (Google
  Fonts, condensed for scores), amber for alerts. Visual check via headless
  Edge screenshots (Edge enforces ~500 px min width; use an iframe for 390 px).
  Milestone 7 still adds watchlist, simulation, backtest views.
- Live observation 2026-11-08: most large trades are sports; asymmetry
  rarely fires; a fresh wallet going all-in on a thin sports sub-market can
  reach ~60 without any niche-market signal.

- Backtest (`smartmoney-backtest`, milestone 4): samples ended markets per
  Gamma tag via `/events?tag_slug=..&closed=true&end_date_max=..`, loads all
  trades per market (`/v2/trades?condition=`), wallet facts (`user-stats`
  join_date, buys of the last 30 days), evaluates variants A (additive),
  B (`ScoreMode::Multiplicative`), C (B + payout filter with min price 2¢).
  Pure `engine::evaluate` with no-lookahead tests. Responses cached in
  `backtest_cache/` (rerun from cache ~20 s).
  Resolution: `/v2/resolutions` often has no `payouts` (UMA question rows
  only carry an undocumented `price`); fallback = Gamma final prices when
  both report resolved and prices are exactly 0/1 or 0.5 (0 mismatches in
  76 markets having both).
- Backtest result 2026-11-09 (521 markets, 375k trades, 638 trades >= $2k):
  big trades are mostly favorites (avg 89¢), hit rate == price (no edge
  overall); score buckets not monotonic; A 60-80 bucket +8% edge but from
  only 11 markets (politics: 6) -> not robust; B yields no score >= 60;
  zero "fresh wallet + longshot" trades; payout filter without a price
  floor only adds 0.1¢ dust buys. Follow slippage is small (~+1% at 15 min).
  Conclusion: no evidence of a usable signal in a random recent sample;
  insider cases are rare, a targeted niche sample is the next step.
- Backtest subcommands: `score` (default), `insider` (personnel/corporate/
  legal only, 365 d, >= $500), `smart` (wallet edge persistence, period split;
  copy test follows period-2 buys).
- Insider test 2026-11-10 (1131 niche markets, 14k trades >= $500 in 847
  markets): overall edge -0.7 %; score buckets not predictive (80-100 bucket:
  -1.2 % edge, -45 % ROI); "fresh wallet + longshot" exists (60 trades, 16
  markets) but hit rate 5.0 % vs price 5.8 % -> no edge. Insider score
  hypothesis rejected for now.
- Smart test 2026-11-10: only 75 period-1 markets (sample is "most recently
  ended", so few markets end before the split) -> 64 wallets. Spearman +0.16;
  top quintile (12 wallets) P1 +15.6 % -> P2 +7.1 % (95 % +4.0..+10.3) =
  first significant persistence. But copying their buys: -5 %. Their edge
  likely comes from sells (fading overpriced outcomes), which the copy test
  ignores. Next: balanced period-1 sample (select markets ending before the
  split explicitly) and copy sells as buys of the opposite outcome.
- Balanced smart test 2026-11-10 (30-day windows, 1808 markets, splits
  270/180/90 d, 206-303 wallets each): rank correlation +0.04 / +0.10 /
  -0.14, top group P2 edge +1.5 % / +2.2 % / -5.7 %. No persistence; Phase 1
  gate failed, mirror signals experimental. Copy ROI averages are noisy
  (longshot outliers); prefer edge metrics.
- Full-history smart test 2026-11-10 (`smart --full-history`, 570 wallets,
  2.3M trades): Spearman +0.21 / +0.15 / +0.12 (weak real persistence), top
  group P2 edge +2.5 % / +1.6 % / -1.6 %; copying inconsistent. Persistence
  exists but is too small to exploit after delay and slippage.
- Calibration 2026-11-10 (`calibration`, 1.27M trades, 1808 markets): market
  well calibrated overall (edge -0.4 %); longshots 2-10¢ overpriced by ~1
  point (-19..-25 % buy return before fees, CI includes 0); only cell with a
  positive CI: crypto favourites >= 90¢ +1.8 % (+0.4..+3.2), weak given ~36
  cells; long-dated favourites +0.9 % is time value of money.
- Wallet profile 2026-11-10 (`bots`): 930 bots (> 10k trades/yr) 63 %
  profitable, $65M all-in, about half from rebates + rewards, margin 0.6 %
  of volume, 45 % of their trades in crypto, median trade $6 (market
  making). 570 active traders: 45 % profitable, median -$39. PnL top 200:
  $578M almost all from directional trading, half sports, median trade
  $167 (survivor-selected). Volume top 200: 75 % profitable, ~36 % of profit
  from rebates/rewards.
- Status-quo test 2026-11-10 (`status-quo`, 2702 markets, 425 deadline
  markets "Will X ... by <date>?"; buy NO once, fees + 50 bps slippage):
  without a minimum entry trade size, dust prints at odd prices bias the
  entry heavily (NO at 99¢ "won" only 92 %); use `--min-trade-usd` (default
  $100). With $100: returns -9 % to +1 %, most intervals include 0; best
  row NO 98-99.5¢ with >= 30 days left +0.9 % (41 markets) = roughly the
  time value of money. Not provably profitable; detecting +1 % needs
  ~2000 independent events. Lead: large (>= $1000) favourite trades at
  95-98¢ in non-deadline markets held >= 7 days won 99/99 (+3.1 %, 61
  events), tail risk unobserved.
- Weather test 2026-11-10 (`weather`, 9381 temperature events in 120 days,
  51 stations, 9.8M trades; Open-Meteo previous-runs forecasts lead 1/2 +
  per-station bias/spread from resolved days): market clearly more accurate
  than the model (Brier 0.059 vs 0.072 at lead 1). Strategy at >= 20 points
  disagreement looked like +9.8 % (lead 1) but came from stale last-trade
  prices: with prices <= 60 min old +0.4 % (CI -7.7..+8.4), and the second
  half of the period is significantly negative (-9..-11 %). No edge.
  Station formats changed over time: `ids=` (METAR), weather.gov `site=`,
  wunderground path; Gamma `/events` offset paging stops at ~2000, use
  `/events/keyset`. Always check price staleness (`--max-price-age-minutes`)
  and period halves (`--halves`).
- Weather experts 2026-11-12 (`weather-experts`, 9421 events, 37k wallets,
  split 2026-09-19): rank persistence Spearman +0.20 (1950 wallets). Top 20
  by P1 edge (+10.1 %) keep +2.9 % in P2 (CI +0.7..+5.0). Copying the top 20
  in P2 (next real trade of the bucket, 50 bps + fee): +2.8 % (0 min), +2.4 %
  (1 min), +4.4 % (5 min), +3.6 % (15 min), -1.7 % (60 min); all CIs include
  0 (about -3..+10). Best fifth +0.4 %, worst fifth -2.5 % (significant).
  Wallet 0x2e3e... (user example, weather bot since 2026-10-01): edge +3.8 %
  over 14.8k trades, but copying after >= 1 min -1.1..-1.3 % (its edge is
  gone within a minute). Most promising lead so far: forward paper test of
  copying a rolling top-20 weather list with real order-book fills.
- Robustness grid 2026-11-12 (`weather-experts --robust`: splits 2026-09-05 /
  09-20 / 10-05 x top 10/20/40/80 x slippage 0.5/1/2 %): skill persistence is
  robust (top-group P2 edge +1.4..+4.5 %, almost all CIs > 0), copying is
  not: +1 min 25/36 variants positive (median +1.8 %), +5 min median +0.1 %,
  +15 min median -0.6 %; split 09-20 strongly positive, latest split 10-05
  negative (-1..-3.7 %, some significant). Pre-set criterion (plateau across
  variants incl. 2x slippage) failed: no forward paper test of copying.
- Weather model v2 2026-11-12 (`weather-v2`: 7 Open-Meteo models,
  bias/inverse-variance combination calibrated on IEM METAR observations,
  pre-registered criterion in ROADMAP Phase 1d): failed. Market Brier
  better by ~0.01 overall and in both halves; out-of-sample half -7.5 %.
  The market is far sharper than global-model blends; top weather bots
  must use better or faster information. Strategy search stopped.
- Weather fingerprint 2026-11-12 (`weather-fingerprint`, top 40 wallets by
  edge, 31k trades vs 9.7M others): the best traders trade ON the event day
  (70 % between 06 and 18 local vs 45 % for others; peak 10-15 local), with
  a minute-of-hour lift of 1.35-1.43 at :50-:59, right after US routine
  METAR reports (:51-:53). No clear peaks at fixed UTC model-release hours.
  They avoid 85-100c (21 % vs 43 %) and earn most at 35-85c (+12-13 %).
  Interpretation: nowcasting from live station observations (the running
  max/min of routine METARs is a hard bound on the resolution value).
  Next: nowcast backtest with a pre-registered criterion.
- Nowcast 2026-11-12 (`weather-nowcast`): failed the pre-registered test
  (12:58 Brier 0.123 vs market 0.086); also failed in an exploratory
  US-only rerun. IEM vs resolution: 98.6 % bucket agreement for F markets,
  92.1 % for C markets (rounding at bucket edges). Conclusion: the weather
  edge of top bots needs real-time, higher-frequency data and speed.
- Real-time feasibility 2026-11-12 (ROADMAP Phase 1f, `weather-reaction`):
  US METARs (tenths °C) are public 2.7-3.3 min after observation; NWS
  5-minute values are whole °C and ~22 min late; HRRR (+51 min) and NBM
  station bulletins with TXN/XND (+38-55 min) are free on AWS (US only).
  Buckets ruled out by a METAR are harvested within 0-3 min, before the
  METAR is public; later slack ~$65/day for all US cities. NO-GO for a
  speed bot. Untested: NBM/HRRR forecasts hours ahead.
- Wallet timing profiles 2026-11-13 (two Reddit-sourced winners): both
  earn pre-match, not deep in-play. Esports wallet 0xda3a...381f: best
  edges 6-0 h before and 0-1 h after start (+7..+14 %), 1-3 h in-play
  negative. Multi-sport wallet 0x0d6a1a...: tennis in-play ($2.1M, +3-6 %,
  latency game) plus pre-match NHL/NBA/soccer (NHL $743k nearly all
  pre-match, +12..+34 %; short sample, USD-weighted).
- Anchor backtest 2026-11-13 (`anchor`, ROADMAP Phase 1g, pre-registered):
  FAILED. 1173 joined matches (4 leagues, Feb-Nov 2026), 0 truth
  mismatches; last pre-kickoff Polymarket price statistically identical
  to the de-vigged Pinnacle/Betfair closing line (Brier advantage
  -0.0001, CI -0.0003..+0.0002); >= 2-point divergences in ~1.6 % of
  outcomes, too few for the registered strategy. Top-5 football
  moneylines are glued to the sharp line in the final hour.
- Anchor secondary 2026-11-14 (`anchor --secondary`, Phase 1g-b,
  pre-registered; Championship, 2. Bundesliga, La Liga 2, Serie B,
  Ligue 2, Primeira Liga, Scottish Premiership): FAILED checks 1+3
  (overall advantage -0.0002, CI -0.0010..+0.0006; half 1 -0.0010).
  Texture: >= 2-point divergences ~2x more common than top-5 (2.8 %),
  half 2 weakly anchor-positive (+0.0006, CI +0.0000..+0.0011),
  out-of-sample ROI of the registered rule +14.4 % (101 bets, CI
  -19..+48). Secondary books are less glued but not provably soft;
  only clean next step: forward paper test with live sharp quotes.
- Paper trading live 2026-11-14 (`smartmoney-sim`, ROADMAP Phase 5,
  rules pre-registered before the start): engine with taker fills
  walking the live CLOB book (fee rate(category) x p x (1-p), fills
  below 50 % of the stake skipped), settlement via the collector's
  resolution loop, hourly equity snapshots, dashboard page /sim.
  Strategy favorites98 runs on the scorer event stream (collector
  minimum_trade_usd lowered to 1000 so its triggers are seen).
  Strategy anchor2 polls Gamma open events per secondary-league tag and
  The Odds API (key via SMARTMONEY_ODDS_API_KEY, free tier, monthly
  credit cap in kv_state `sim.odds_credits.<YYYY-MM>`); inactive
  without the key. Shared fee/deadline helpers moved to
  `smartmoney_core::fees`.
