# SmartMoney roadmap

Goal: one tool that turns two kinds of signals into alerts and tests them
with paper money:

- **Insider signals**: conspicuous trades (fresh wallet, cheap entry, niche
  market, cluster), scored 0-100.
- **Mirror signals**: trades of wallets with a proven, persistent edge.

Both flow through the same pipeline: dashboard, Telegram, paper trading
with one account per strategy. Paper trading checks each thesis going
forward; the backtest checks it on history. Strategies without evidence stay
visible but are marked experimental.

Status legend: `[x]` done, `[~]` in progress, `[ ]` open.
Each phase runs on a `feature/` branch, ends with green fmt/clippy/tests,
a merge to `main`, a push and a short check-in with the user.

## Phase 0: Foundation (done)

- [x] Workspace, config (TOML + env), SQLite schema, docs
- [x] Collector: large trades, wallet/market enrichment, order book
      snapshots, resolutions
- [x] Insider scorer with breakdown, live scoring
- [x] Mini dashboard (feed, wallet page, token protection)
- [x] Backtest CLI: `score`, `insider`, `smart`
- [x] Findings: insider score shows no edge (521 broad + 1131 niche
      markets); smart-money persistence shows a first significant hint
      (top wallets +7 % edge in period 2), but copying their buys lost money

## Phase 1: Validate smart money (decision gate)

- [x] Balanced sample: 30-day end-date windows over the whole range
- [x] Copy sells as buys of the opposite outcome (what a follower can do)
- [x] Robustness: three split dates (270/180/90 days ago), 90-day periods
- **Result 2026-11-10 (1808 markets, 1.27M trades, 206-303 wallets per
  split): gate failed.** Rank correlation P1->P2 +0.04 / +0.10 / -0.14; top
  group P2 edge +1.5 % / +2.2 % / -5.7 % (all intervals include 0 or are
  negative); copy returns inconsistent and dominated by longshot outliers.
  The earlier +7.1 % came from a small sample. Mirror signals stay
  experimental.
- [x] Last test: full trade history of the 1500 most active sample wallets
      (570 loaded, 930 skipped as bots with > 10k trades; 2.3M trades, 237k
      markets resolved), >= 50 trades in 10 markets (P1) and 30 (P2).
      **Result: weak but real rank persistence** (Spearman +0.21 / +0.15 /
      +0.12, 268-311 wallets per split), **economically too small**: top
      group P2 edge +2.5 % / +1.6 % / -1.6 %, USDC-weighted +0.4 % / -5.1 % /
      +0.9 %; copying after 5-15 min is inconsistent (-6 % to +25 %, driven by
      longshot outliers). Mirroring is not a viable money strategy.
- [ ] Visual report of the result
- **Gate:** if copying the top group is positive across splits, mirror
  signals become a primary strategy; otherwise they stay experimental.

## Phase 1b: Calibration and wallet profiles (done)

- [x] Calibration of prices vs outcomes (by price, category, time to end)
- [x] Who makes money: bots, active traders, leaderboards (PnL composition
      and behaviour)
- Result: no exploitable mispricing after fees except a weak lead
  (crypto favourites >= 90¢, +1.8 % edge, ~+1.5 % after fees, one of ~36
  cells); bots earn as market makers (spread, rebates, rewards), which a
  follower cannot copy. Taker fees (rate * (1 - p) of stake) must be part
  of every simulated fill.

## Phase 1c: Strategy tests

- [x] Status quo (buy NO in deadline markets): not provably profitable after
      fees; dust prints must be filtered (`--min-trade-usd`)
- [x] Own probability model: daily weather markets (9381 events, 120 days)
      vs Open-Meteo forecasts. Market more accurate than the model; apparent
      edge at large disagreements came from stale prices and is negative in
      the recent half. No edge.
- [ ] Read-only arbitrage scanner (outcome sums, complementary prices, net
      of fees): how often, how large, how long
- [x] Weather experts: top-20 weather wallets keep a significant edge
      (+2.9 %); copying them within 1-15 min shows +2.4..+4.4 % after fees,
      not yet significant. Single star wallets are not copyable (edge gone
      within a minute).
- [x] Robustness of copying top weather wallets: failed (only one of three
      splits positive, latest split negative, no plateau across group size
      and slippage). Skill persists, but followers cannot capture it.
- Leads for forward paper tests: copy rolling top-20 weather wallets (strongest);
  crypto favourites >= 90¢; large favourite
  trades at 95-98¢ held >= 7 days

## Phase 1d: Weather model v2 (pre-registered criterion, 2026-11-12)

Model: 7 global models (Open-Meteo previous-runs: ECMWF IFS, GFS, ICON,
GEM, JMA, UKMO, Meteo-France), each bias-corrected per station, kind and
lead against the station's routine METAR observations (IEM archive) of the
last 60 resolved days, combined by inverse error variance; spread = RMSE of
the combination x inflation. No observation of the target day or the day
before is used.

Success only if ALL hold (decided before the first run):
1. Brier score better than the market price, 95 % interval of the
   advantage entirely above 0.
2. Only market prices at most 60 minutes old at the decision time.
3. Better than the market (interval above 0) in both halves of the period.
4. Trading threshold chosen on the first half only; taker return after
   fees and slippage positive on the second half.

If any check fails: stop the strategy search (no paper trading).

- [x] Implemented and run (2026-11-12, 9461 events, 51 stations, 50 with
      184 days of METAR observations): **FAILED all accuracy checks.**
      Lead 1 (fresh prices): Brier model 0.1034 vs market 0.0908, advantage
      -0.0126 (-0.0136..-0.0115); worse in both halves; threshold 20 pts
      chosen on half 1 (+19.2 %) gives -7.5 % on half 2. Lead 2 likewise
      (-0.0104). The market is much sharper than the model (market puts
      50-70 % on 2180 buckets and is calibrated; the model rarely exceeds
      50 %). Per the pre-registered rule: strategy search stopped.

## Phase 1e: Learn from expert behaviour (2026-11-12)

- [x] Fingerprint of the top 40 weather wallets: they trade on the event
      day itself, right after the hourly METAR observations (:51-:53),
      mostly 10-15 local time, mid-priced buckets. Their information source
      is public: live station observations (nowcasting).
- [x] Nowcast backtest (`weather-nowcast`), pre-registered 2026-11-12 before
      the first run: decision at 12:58 local on the event day (PRIMARY,
      highest and lowest markets together); 10:58, 14:58 and 16:58 are
      reported for information only and cannot pass the test. Model:
      observed extreme of routine METARs up to the decision (hard bound) +
      mean of 7 models' hourly forecasts for the remaining hours (issued
      >= 24 h earlier), corrected by the station's error of that quantity
      at that hour over the last 60 resolved days. Market price: last trade
      >= $2 within 30 minutes before the decision. Success = all four
      checks of Phase 1d (Brier interval > 0 overall and in both halves,
      fresh prices, threshold chosen on half 1 profitable on half 2 after
      fee 0.05 x p x (1-p) and 50 bps slippage).
      **Result: FAILED.** 12:58 primary: Brier model 0.1231 vs market
      0.0862 (advantage -0.037, interval below 0 in both halves); half-2
      return +1.6 % (interval -9.8..+13.0). Every other hour is also worse
      than the market. Diagnostic (`weather-truth-check`): observed IEM
      extremes fall in the winning bucket for 98.6 % of US (F) events but
      only 92.1 % of C events (off by one bucket at rounding edges).
      Exploratory US-only rerun (chosen after seeing results, not
      confirmatory): still clearly worse than the market at every hour
      (12:58 advantage -0.031). The market already prices live station
      data faster and more precisely than hourly METAR + 24 h old
      forecasts.

## Phase 1f: Real-time weather bot, data feasibility (2026-11-12)

Option A (separate project, never inside SmartMoney): a bot reacting to
live station data. Abort criterion set before the checks: stop if the
data is not fast or precise enough.

- [x] Observations: aviationweather.gov METAR API (free) carries the
      tenths-°C T-group for US stations (resolution precision); international
      stations report whole °C every 20-30 min. Measured public visibility of
      routine US METARs: 2.7-3.3 min after the observation time (10 stations,
      23:5x UTC cycle); international 3.5-7 min.
- [x] Higher frequency: NWS API 5-minute ASOS values exist but only in whole
      °C, with gaps, and became visible ~22 min late. Synoptic one-minute
      ASOS (experimental) documents 2-5 min latency, HF-METAR 5-9 min. No
      public source faster than the METAR API was found.
- [x] Forecasts: HRRR on AWS (public domain) f00 ~51 min after init,
      f18 ~85 min; NBM station text bulletins (`blend_nbstx`) 38-55 min
      after init with daily max/min (TXN) and spread (XND) per US station.
      Not available for international stations.
- [x] Polymarket: CLOB websocket ~2400 price updates / 90 s for 200 weather
      markets, jitter ~6 ms. Weather volume ~$1.2M / 24 h, only ~30 % at US
      stations (~$370k / day over 16 cities).
- [x] Reaction speed (`weather-reaction`, 120 days, 51k buckets ruled out by
      a routine METAR, 27 misclassified = 0.05 %): stale quotes on dead
      buckets are harvested 0-3 min after the observation, i.e. before the
      METAR is public. US, all dead buckets: harvesters' profit (lower bound)
      $28k in 0-3 min vs $7.8k later over 120 days (~$65 / day for all US
      cities, shared with competitors). Misclassified buckets carried most of
      the late "dead" volume: a wrong call costs the full stake.
- **Result: NO-GO.** The public data arrives after the race is decided; the
  remaining slack is too small to pay for the effort and risk. Not tested:
  NBM/HRRR-based forecasts hours ahead (archive on AWS since 2020); low
  expectation given Phase 1d, would need its own pre-registered criterion.

## Phase 1g: Sharp-line anchor backtest, football (pre-registered 2026-11-13)

Hypothesis: Polymarket pre-match football prices are soft; when they
diverge from the sharpest available bookmaker closing line, the
bookmaker side wins more often than the Polymarket price implies.
Motivation: timing profiles of two successful Reddit-sourced wallets
(esports, multi-sport) show their edge sits in the pre-match window,
not in-play.

Design, registered before the first run (`backtest anchor`):

- Sample: resolved Polymarket moneyline events (home win / draw / away
  win as three binary markets) of Bundesliga, EPL, La Liga, Serie A and
  Ligue 1, seasons 2025/26 and 2026/27 (Polymarket coverage starts
  around Feb 2026, inside the fee era).
- Anchor: closing odds from football-data.co.uk, de-vigged
  proportionally; per match the first available of Pinnacle (`PSC*`),
  Betfair Exchange (`BFEC*`), closing market average (`AvgC*`).
- Market price per outcome: last trade >= $10 in the window 60 to 5
  minutes before `gameStartTime`; no fresh price -> outcome excluded.
- Join: league + unordered team pair (normalised tokens + alias list) +
  kickoff date +-1 day; ambiguous joins are dropped and counted.
  Truth check: Polymarket resolution must equal the CSV full-time
  result; mismatches are excluded and counted, > 2 % blocks the test.
- Evaluation: the Phase 1d criterion (`weather_v2::criterion`,
  match-clustered 95 % CIs). PASS requires all four checks: anchor
  Brier beats the market with CI > 0 overall AND in both halves (split
  at the median kickoff date); divergence threshold chosen on half 1
  from {2, 3, 5, 8, 10} points (min 30 bets); half-2 ROI after fee
  0.05 x p x (1-p) and 50 bps slippage must be positive.
- Accepted, documented bias: closing odds are sampled at kickoff, the
  Polymarket price up to 60 min earlier; late team news moves lines, so
  a PASS overstates what is tradable and must be confirmed by a forward
  paper test with real-time quotes before anything else is built.

**Result: FAILED** (first run 2026-11-13; four leagues, because
Polymarket lists no men's Serie A match events, that tag holds only
specials). Pipeline quality: 1173 of 1222 matches joined, 0 ambiguous,
0 truth mismatches, 3458 of 3519 outcomes priced. Finding: the last
pre-kickoff Polymarket price is statistically identical to the
de-vigged closing line; Brier advantage -0.0001 (CI -0.0003..+0.0002),
per league |advantage| <= 0.0004 with all CIs straddling 0. Divergences
of >= 2 points occur in ~1.6 % of outcomes (27 half-1 bets, ROI +41 %
but CI -80..+163 %); no threshold reaches the required 30 half-1 bets.
Conclusion: top-5 football moneylines on Polymarket are glued to the
sharp line in the final hour before kickoff; a borrowed-sharp-line
strategy has no room there. The pre-match edges of the profiled wallets
must come from earlier windows, smaller markets or selection/luck.

**Phase 1g-b, secondary competitions (pre-registered 2026-11-13 before
the first run):** identical design and criterion, new sample: the seven
Polymarket competitions with moneyline coverage that football-data.co.uk
also covers with closing odds — EFL Championship (E1), 2. Bundesliga
(D2), La Liga 2 (SP2), Serie B (I2), Ligue 2 (F2), Primeira Liga (P1),
Scottish Premiership (SC0), seasons 2025/26 + 2026/27 (`anchor
--secondary`). Not testable for lack of a free closing-odds anchor:
cups (Copa del Rey $25M, DFB-Pokal $14M, FA Cup), MLS, Brasileirão and
K League (football-data's extra files carry non-closing odds only), and
Champions/Europa League (no match moneylines under those tags).

**Result: FAILED** (first run 2026-11-14). Join 2057 of 2293 matches
(0 ambiguous, 0 truth mismatches), 4747 of 6171 outcomes priced
(thinner books than the top 5). Checks 1 and 3 failed: the anchor is
not more accurate overall (advantage -0.0002, CI -0.0010..+0.0006) and
half 1 is negative (-0.0010). The texture does differ from the top-5
leagues: >= 2-point divergences are about twice as common (2.8 % of
outcomes), half 2 is marginally anchor-positive (+0.0006, CI
+0.0000..+0.0011) and the registered 2-point strategy earned +14.4 %
out of sample (101 bets in 85 matches, CI -19..+48, check 4 passed).
Per the pre-registration this is a fail; the historical strategy
search stops here. The only clean continuation is a pre-registered
forward paper test against live sharp quotes (e.g. Betfair's delayed
feed) once the Phase 2/5 signal + paper-trading pipeline exists.

## Phase 2: Signal pipeline

- [ ] `Signal` type and `signals` table: kind (insider / mirror), trade,
      wallet, market, side, price, strength, reasons
- [ ] Strategies as configuration (signal kind, threshold, sizing)
- [ ] Insider scorer emits signals; daemon routes signals to consumers

## Phase 3: Wallet tracking and mirroring

- [ ] Candidate pool: wallets from the collector plus `/v2/leaderboard`
- [ ] Nightly wallet ranking: rolling edge from resolved trades, minimum
      activity, confidence interval; table `wallet_skill`
- [ ] Watchlist: automatic (top ranked) plus manual (`/watch`), with labels
- [ ] Collector polls trades of watched wallets (any size) and emits mirror
      signals with a delay-aware entry price

## Phase 4: Telegram bot (milestone 5; first slice live 2026-11-14)

- [x] Plain Telegram HTTP API (reqwest, no framework; CLAUDE.md updated)
- [x] Alerts: insider trades at or above the score threshold, paper
      fills and paper settlements with P&L
- [x] Chat whitelist (unknown chats are told their chat id), daily
      digest 19:00 Europe/Berlin, `/status` command
- [ ] Inline buttons: "Sim 10 $ / 50 $ / Ignorieren"
- [ ] More commands: `/wallet`, `/threshold`, `/watch`, `/unwatch`,
      `/top`, `/wallets`, `/portfolio`, `/sim_stats`, `/sim_reset`
- [ ] Richer alert context: current price, move since entry, book depth,
      market link

## Phase 5: Paper trading (milestone 6, pulled forward 2026-11-14)

Forward paper test of the two surviving candidates. Rules fixed below
BEFORE the live start; any later rule change restarts the clock for
that strategy. SmartMoney stays read-only: simulated fills only.

- [x] Engine (`smartmoney-sim`): one account per strategy, taker fills
      by walking the live CLOB book for the stake, fee
      `rate(category) x p x (1 - p)` per share, automatic settlement on
      resolution (tested), equity curve.
- [x] Strategy `favorites98` (live since 2026-11-14) (pre-registered): trigger = stored BUY
      trade >= $1000 at 95.0-98.0¢ whose market question is not a
      deadline pattern (status-quo matcher) and whose end date is
      7 to 90 days away (the maximum was added 2026-11-15, see the
      sanity check below); paper-buy the same token with $100, at most one
      position per market; hold to resolution. Evaluation after >= 100
      settled positions or on 2027-02-06, whichever comes first:
      PASS = ROI after fees > 0 with >= 100 settled positions; tail
      losses reported explicitly.
- [x] Strategy `anchor2` (code ready; waits for SMARTMONEY_ODDS_API_KEY) (pre-registered): every poll, upcoming
      moneyline events of the seven Phase 1g-b competitions inside the
      window 60-5 min before kickoff; anchor = de-vigged sharp quote
      (The Odds API, Pinnacle preferred, else median book), Polymarket
      price = CLOB midpoint; |anchor - mid| >= 2 points buys the
      anchor side with $100 (taker, walking the book), at most one
      position per outcome market. Evaluation after >= 150 settled
      bets or on 2027-02-06: PASS = ROI after fees > 0 AND anchor
      Brier beats the entry mid with match-clustered 95 % CI > 0.
- [x] Dashboard page /sim (accounts, positions, equity); still open: P&L, hit rate, edge vs entry price, drawdown per
      strategy; score-based strategies (insider/mirror) reuse the same
      engine later.
- [x] anchor2 retired 2026-11-23 after the de-vig test (Phase 1g-c):
      live result -25.9 % over 24 settled bets, all of it in longshots
      (under 40c: 1 win in 13). Power and Shin de-vigging were added and
      replayed on the cached Phase 1g-b sample to test whether the
      proportional method was the cause. They do shift bets away from
      longshots (38 -> 11 and 13 under 25c) but leave accuracy
      unchanged: all three give a Brier advantage of -0.0001 over 4886
      observations with CIs spanning zero. Half-2 returns of +12 / +19 /
      +45 % rest on 97 / 52 / 46 bets and every CI includes zero. The
      strategy is disabled by default; its open positions still settle.
- Sanity check 2026-11-15, day 2 (no rule change): favorites98 opened
      15-19 positions a day in 30 distinct markets, so the original
      $5,000 paper balance would have been spent within two days and
      every later signal silently dropped, truncating the sample by
      arrival order instead of by the rule. The balance is now $50,000
      so cash never binds; stake, entry rule and evaluation criterion
      are unchanged. anchor2's lower rate is by design: 45 matches a
      week x 3 outcomes x the 2.8 % divergence rate from Phase 1g-b is
      about 4 bets a week, which matches the 2 observed on the first
      match day; the >= 150 bet target will therefore not be reached
      before the 2027-02-06 backstop (expect roughly 45).
- [x] Rule change 2026-11-15, decided explicitly: favorites98 gains a
      maximum horizon of 90 days. Live entries ran 16 to 412 days, and
      anything beyond about three months cannot settle before the
      evaluation date, so it would tie up the test without ever
      contributing a result. The 30 positions opened under the old rule
      are kept as a warm-up run (account `favorites98-warmup`); they
      settle and report under that name but are excluded from the
      criterion. The count for the pre-registered evaluation starts
      from zero on 2026-11-15 with a fresh `favorites98` account.
      Nothing had settled yet, so no result was discarded.
- [x] Engine fix 2026-12-19, during the run: a paper fill now requires a
      two-sided book (`engine::book_defect`, no bid or a spread over
      `simulation.max_book_spread` = 0.10 is skipped), and a position
      without an `outcome_index` derives it from the market's token list
      instead of never settling (`engine::outcome_index_for`). Cause:
      Polymarket's newer sports sub-markets can carry a single leftover
      ask in a worthless token and no bid, and the engine bought that
      side at 97-98c, eating the whole book. Three such fills were
      total losses, five more are open. The entry rule, stake, horizon
      and evaluation date are unchanged; this corrects how a fill is
      simulated, not which signals are followed. Interim numbers and the
      affected position ids: see the 2026-12-19 note in CLAUDE.md.
- Interim review 2026-12-19 (day 34): 140 settled, 134 won, 6 lost,
      -$167.83 = **-1.20 %**, bootstrap 95 % CI -4.86..+1.74. The
      criterion "ROI > 0 at >= 100 settled" is therefore formally
      **failed** — but three of the six losses are the dead-book fills
      above, and without them the figure is +0.76 % on 137 settled. The
      371 open positions are marked 4.23 % below cost. No conclusion is
      drawn either way: up to 37 % of recent weekly entries came from a
      market class absent from the backtest sample. Per the 2026-12-06
      decision the run continues to 2027-02-06 (~340 settled expected),
      and the dead-book subset is reported separately rather than
      removed from the rule.
- Known deviation, deliberately not fixed: the deadline matcher only
      fires on questions starting with "Will ", so statements like
      "Zelenskyy out as Ukraine president by end of 2026?" pass as
      non-deadline markets. The Phase 1c status-quo backtest used the
      same matcher, so the forward test stays comparable with the
      backtest it is meant to confirm; tightening it now would break
      that comparison.

### Strategy `alerts`, pre-registered 2026-12-07 before any code

Hypothesis: a trade that raises an insider alert is informed, so
buying the same side profits. Nine strategy searches have failed, and
a retrospective look at the 17 alerts resolved so far showed +334 %,
which is not evidence: two of its seven winners were the same Bayern
fixture (the draw market and the win market), the sample is 17, the
payouts are far too skewed for a normal confidence interval, and the
rule was chosen before the return was computed rather than after. This
settles it properly instead.

- Trigger: any alert under the rule in force (score >= 60 AND a
  longshot price or a wallet cluster). Buy the same outcome the
  alerting wallet bought.
- **At most one position per event**, not per market. In 125 alerts
  there were only 51 distinct events; one event alone produced 22
  alerts and another 12. Without this the sample would measure a
  handful of events, and settled positions would not be independent.
  With it, settled positions are distinct events by construction.
- Horizon: the market must end within 60 days. Alert markets average
  158 days to the end date and some run to 2028; the cap keeps 67 % of
  alerts and makes settlement possible inside the test.
- Price guard: skip when the fill would land more than 20 % above the
  triggering trade's price. Entries average 15.8c, where 7c to 9c is
  already 29 % worse and would eat any edge. Skips are counted.
- $100 stake, taker fill walking the live CLOB book, fee by category,
  skipped when the book cannot absorb half the stake; $50,000 starting
  balance so cash never binds; hold to resolution. Same engine as
  favorites98.
- The triggering score is stored on the position, so the delay between
  the original trade and our entry is measurable. The Data API caches
  /v2/trades about five minutes, so entries land 0-6 minutes late and
  the analysis must show whether an edge survives that.

**PASS requires all three**, evaluated on 2027-03-31 or at 150 settled
positions, whichever comes first:

1. at least 60 settled positions (= 60 independent events),
2. ROI after fees and slippage above zero,
3. a 95 % confidence interval excluding zero, computed by **bootstrap**
   over positions, not the normal approximation.

Point 3 corrects two earlier mistakes: favorites98's criterion asked
only for "ROI > 0", which a worthless strategy passes half the time,
and the retrospective alert figure came with a normal-theory interval
of "+10 % to +657 %" that meant nothing at twelvefold payouts. Below
60 settled positions the result is **inconclusive**, not a pass.

Reported but not deciding: breakdown by marker type (112 longshot
versus 18 cluster alerts so far), by entry delay, and against
non-alerting trades >= $1000 in the same markets. The test starts from
zero at launch; the alerts already resolved are not counted.

Observation 2026-12-19, no rule change: after 12 days the account holds
23 positions, 4 of them settled (1 win of $0.10, 3 total losses,
-$299.90). That is far below the 60-position bar, so the result is
inconclusive by design. What the registration did not anticipate is the
shape of the entries: 8 of 23 sit at >= 99.7c, risking $100 to win
$0.10-0.30, while the rest cluster at 3-17c as expected. The price
guard caps only the fill's distance from the trigger, not the absolute
price, so near-certain cluster alerts enter with a payoff that cannot
repay a single loss. This is recorded now and left alone; changing the
entry band after seeing four outcomes would repeat the mistake the
registration exists to prevent.

### Strategy "rewards20": paper market making for liquidity rewards (pre-registered 2026-12-27, before any code)

Hypothesis: the liquidity rewards of small, thinly quoted markets pay a
100-share two-sided quoter more than it loses to adverse fills. A
one-week retrospective check on 2026-12-27 was inconclusive and leaned
negative: 16 markets picked on the first half of the week earned an
estimated $238/day in rewards and lost $329/day to price jumps in the
second half. That estimate counted every price flicker as a loss, so
only a forward test with real books and real trades can decide.

Rules (fixed):

- 20 markets, 100 shares per side, so about $100 per market and $2,000
  in total. Inventory is capped at +-100 shares per market.
- Eligible: active reward, reward minimum size <= 100 shares, midpoint
  10-90c, spread <= 10c and inside the reward band, end date >= 7 days
  away, not a sports match and not a crypto price market.
- Ranking: estimated reward per day minus the adverse price moves of the
  last 7 days (5-minute prices). Best first, one market per event. A
  market keeps its slot until it stops qualifying; a market that left is
  never re-entered. Vacancies are refilled hourly.
- Quotes: join the best bid and ask that carry the reward's minimum
  size, refreshed once a minute, behind everything already resting there.
- Exit: end date < 24 h away, reward gone, midpoint outside 5-95c, or no
  usable book for an hour. Inventory is sold into the book as a taker,
  including the market's fee; what cannot be sold waits for resolution.
- Replay: books are recorded live, the simulation runs 12 minutes behind
  because the trades feed lags about five. Decisions only see the book
  and the inventory of their own minute.

Deliberately pessimistic: a print through our price fills us, a print at
our price only after the queue ahead, a level that vanished in a minute
with prints against it fills us completely, no fill earns a maker
rebate, competitors get the largest score their depth allows, and
inventory is marked at what the book would pay right now, after fees.

Runs 28 days from the first quote, then liquidates and stops. **PASS
requires all of:**

1. at least 25 days with >= 1200 of 1440 minutes recorded, and at least
   20 distinct markets; otherwise the result is inconclusive;
2. rewards plus trading result after fees above zero;
3. a 95 % bootstrap interval of the net result excluding zero, both when
   resampling markets and when resampling days.

Reported but not deciding: the result without the best market, rewards
and trading losses separately, share of fills by kind. A pass would
justify a second look, not real money by itself: the test cannot see how
other market makers react to our orders.

### Scanner "kalshi-arb": sports matches on Polymarket and Kalshi (pre-registered 2027-01-01, before any code)

Background: a first snapshot on 2027-01-01 compared long-dated markets.
Real gaps existed but were tiny (about $0-24 per market) and locked the
money for one to two years. Sports settle within hours, so the same small
gap could be worth taking there. That has not been measured.

Hypothesis: a taker who buys one outcome on Polymarket and the opposite on
Kalshi, for the same match, earns a profit after both fees.

Rules (fixed):

- Read only. No account, no key, no orders on either platform.
- Match winner markets only. A pair needs the same start time, both teams
  recognised by name or ticker code, the same number of outcomes, the same
  gender, and no second candidate that fits equally well. Anything
  ambiguous is left out and counted.
- A pair is **verified** once both books were two-sided (spread <= 10c)
  and their midpoints within 5c. Only verified pairs can be entered; the
  others are listed for manual review.
- Both books are read every 10 seconds, from 24 h before the start until
  the market closes.
- Entry: levels are taken while they leave at least 1c per share after
  fees, at most $500 in total per match, expected profit at least $1. One
  entry per match.
- Execution: 5 seconds later, for the share count decided before, at
  whatever prices the books show then. A gap that has vanished therefore
  becomes a loss, as it would for a real taker.
- Fees: Polymarket's published rate x p x (1 - p); Kalshi 0.07 x
  multiplier x p x (1 - p), rounded up to a full cent per order.
- Result: what both legs actually paid at settlement minus cost. This also
  catches wrongly paired matches and differing rules.

Runs 7 days from the first scan, then only waits for settlements (at most
3 more days) and exits. **PASS requires all of:**

1. at least 6 days with >= 7,000 of 8,640 scans, otherwise inconclusive;
2. at least 10 settled entries;
3. net result >= $100 for the week;
4. a 95 % bootstrap interval over matches that excludes zero;
5. no entry where both legs lost (that would be a wrong pair or differing
   rules, and a single one costs more than many gaps earn).

Reported but not deciding: before the start versus during play, every gap
seen with its duration, and the largest amount of money tied up at once.
Not modelled: deposits, withdrawals, currency conversion, taxes, Kalshi
access from Austria, and Polymarket's in-play order delay beyond the five
seconds. A pass justifies checking those, not real money.

### Scanner "match-sets": provable sets inside one sports match (pre-registered 2027-01-01, before any code)

Background: one bot's method could be reconstructed completely (wallet
`0xd1a6..1507`, 2026-11-10 to 2027-01-01). It buys outcomes of different
markets of one match that together always pay at least $1, for example
"over 2.5 goals" and "under 3.5 goals", whenever they cost less. In 53 days
it bought 1,314 such sets in 743 matches, worth $5,760 after today's fees,
with about $1,000 tied up on average. Of 1,298 settled sets 1,285 paid at
least the guarantee; the 13 others came from two matches whose markets were
settled inconsistently.

The gaps are short. Of its 150 largest gaps with two outcomes, 54 % were
still open after 2 seconds and 30 % after 5. Three ways of buying, computed
on those 150 gaps (a leftover half assumed to cost 3.5c per share):

| Order | complete | half | net |
|---|---:|---:|---:|
| sent at once, arrives after 5 s | 45 | 105 | $678 |
| seen twice 5 s apart, then sent, arrives 2 s later | 42 | 3 | $986 |
| sent at once, arrives after 2 s | 81 | 69 | $1,705 |

The second is tested: it needs no fast connection and rarely leaves half a
set. The third is measured on the side, because it shows what speed is worth.

Hypothesis: a slow and careful buyer still earns from such sets after fees.

Rules (fixed):

- Read only. No account, no key, no orders.
- Markets: events tagged `sports` that end between 8 h ago and 48 h ahead,
  only while they accept orders, and only types the model understands:
  winner, spread, total, team total, exact score, exact margin, both teams
  to score, half-time result, first to score, corners; maps won in
  best-of-n esports; thresholds of one statistic of one player or team.
  Score types only for soccer, nba, wnba, cbb, cwbb, nfl, cfb, nhl, mlb,
  euroleague and other basketball leagues (`bk..`). Not for tennis,
  fighting, cricket or racing, where the winner is not simply the side with
  more points.
- Set: one outcome each of two or three markets of one match, such that in
  every final result the model allows at least one pays the full $1. A push
  (50/50) does not count as paying. Three outcomes that already contain a
  set of two are left out.
- Model check before the start: the same code runs over matches settled in
  the preceding days. Market types that break sets systematically are
  removed before the start. From the start on the model is frozen.
- Gap: the set costs at most $0.98 per share including taker fees, for at
  least 5 shares, and promises at least $0.50.
- Reading: matches in play or starting within 30 minutes every 2 seconds,
  open gaps every second, all others every 20 seconds.
- Purchase: a gap has to show in every look for at least 5 seconds. Then
  the number of shares and the highest price per outcome are fixed. The
  paper order arrives at the first look at least 2 seconds later and gets
  what is then still offered at or below these prices. If one of its
  markets no longer accepts orders at that moment, the order is rejected.
  An order that gets nothing is not a purchase.
- Price levels are taken while the set costs at most $0.98. At most $250 per
  set, $500 per match and $2,000 tied up at once, larger profits first. What
  one paper order has taken is not offered to the next one.
- Half sets: shares without a counterpart are sold at the first look at
  least 2 seconds after the purchase, at no less than 5c below the price
  paid. What finds no buyer, or is below the exchange minimum of 5 shares,
  is held until settlement.
- Fees: the market's published rate x p x (1 - p), for buying and selling.
- Result: what every share really paid at settlement plus sales, minus cost
  and fees. Inconsistent settlements therefore count as they come.

Runs 14 blocks of 24 hours from the first look, then only waits for
settlements (at most 3 more days) and exits. Complete sets that are still
open then count at cost, single shares at zero. **PASS requires all of:**

1. at least 12 of the 14 blocks in which the fast matches were read during
   >= 80 % of the time (a look covers the time since the previous one, at
   most 10 seconds), otherwise inconclusive;
2. at least 40 purchases in at least 25 matches;
3. net result >= $200;
4. a 95 % bootstrap interval over matches that excludes zero;
5. still positive without the best match.

Too few purchases count as failed, not as inconclusive: a chance that
hardly ever comes up for us is not one. At a third of the reference
wallet's profit, about $35 a day, the bar of $200 would be cleared; no
number is looked at as a reason to stop early or to go on longer.

Reported but not deciding: the fast variant (first sight, arrival at the
first look at least 2 seconds later, leftovers sold at any bid of that
look), every gap with duration and size, before the start versus in play,
inconsistent settlements, and the largest amount tied up at once. Not
modelled: deposits, withdrawals, currency conversion, taxes, and access.
Polymarket lists Germany, where the server stands, as close-only, on the API
as well. A pass justifies checking those, not real money.

Settled before the start (2027-01-01):

- Model check over the 21 days before: 3,352 matches with 18.1 million sets.
  In 12 matches at least one set paid less than $1. Six were soccer matches
  cancelled under the rules valid until about 19 December, which settled
  spreads and totals 50/50 but the winner differently. Five were cancelled or
  forfeited matches settled at fair prices that added up to $0.91 to $0.99.
  One was a best-of-five that began at 1-0. No market type breaks sets by
  itself.
- Winners of single esports maps (`child_moneyline`) are removed by the rule
  above. In the reference wallet's history they are the only type that lost
  money: 72 sets with $202 guaranteed brought -$152, because 12 of them were
  settled inconsistently. All other types together had one such case in 1,226.
- Markets that hold a buying order back for more than one second
  (`secondsDelay`) are left out. Two seconds of travel cover a hold of one
  second, which most sports markets have.
- A waiting time runs from the end of one look to the beginning of a later
  one, so it is never shorter than written above. The $250 per set hold for
  all purchases of that set together.
- Settlement check: 432 invented purchases in 120 matches that had just ended,
  settled by the finished program. All 916 outcomes that Gamma also lists got its
  final price, and no set paid less than $1.
- Load check: 16,700 near markets every 2 seconds without a failed look. The
  busiest hours of the coming weekend have about 6,300.

Started 2027-01-01 23:36:52 UTC. The last block ends 2027-01-15 23:36:52 UTC,
settlements are awaited until 2027-01-18 23:36:52 UTC at the latest.

## Phase 6: Full dashboard (milestone 7)

- [ ] Signal feed for both kinds with filters
- [ ] Wallet leaderboard and watchlist management
- [ ] Strategy comparison with equity curves
- [ ] Backtest results page
- [ ] Installable on the phone home screen (web app manifest)

## Phase 7: Deployment (milestone 8)

- [x] aarch64 build: native on the VM via `deploy/install.sh` (no
      Windows-only code in the workspace, so nothing to port)
- [x] systemd service with restart, hardening and a nightly SQLite
      backup timer keeping seven archives (`deploy/`)
- [x] Tailscale and token setup documented in `docs/DEPLOY.md`,
      including moving the existing database to the VM
- [ ] Daily live API check with a Telegram message on failure
- [ ] Data retention for order book snapshots and raw JSON

## Phase 8: Evaluation loop (ongoing)

- [ ] After 4-8 weeks: compare paper results per strategy with the
      backtest; switch off strategies without edge
- [ ] Optional: wallet funding origin via Polygon RPC as an extra insider
      feature
- Tauri desktop wrapper: dropped in favour of the installable web app
