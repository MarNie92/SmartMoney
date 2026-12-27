//! The paper-trading service: consumes scorer events for the favorites
//! strategy, polls upcoming football for the anchor strategy, settles
//! positions on resolution and snapshots equity. Simulation only.

use crate::alerts;
use crate::anchor::{anchor_probs, divergence_side, match_event, team_score, tokens, OddsEvent};
use crate::engine::{book_defect, mark_equity, outcome_index_for, plan_taker_buy};
use crate::favorites;
use smartmoney_collector::api::{
    market_fee_rate, parse_datetime, GammaEventWithMarkets, GammaMarket,
};
use smartmoney_collector::PolymarketClient;
use smartmoney_core::config::{ScoringConfig, SimulationConfig};
use smartmoney_core::fees::fee_rate;
use smartmoney_scorer::{effective_threshold, is_alert, ScorerEvent};
use smartmoney_store::sim::NewSimPosition;
use smartmoney_store::Store;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

pub const ODDS_BASE: &str = "https://api.the-odds-api.com/v4";
/// Reject fills when the book absorbs less than this share of the stake.
const MIN_FILL_FRACTION: f64 = 0.5;
const EQUITY_EVERY_S: i64 = 3600;

/// Notification about a paper-trading action (for alert consumers).
#[derive(Debug, Clone, PartialEq)]
pub enum SimEvent {
    Opened {
        strategy: String,
        label: String,
        shares: f64,
        avg_price: f64,
        cost_usd: f64,
        fee_usd: f64,
        /// Market slugs for a public Polymarket link, when known.
        slug: Option<String>,
        event_slug: Option<String>,
    },
    Settled {
        strategy: String,
        title: String,
        shares: f64,
        payout_usd: f64,
        realized_pnl: f64,
        slug: Option<String>,
        event_slug: Option<String>,
    },
}

/// One simulated taker buy, as a strategy asks for it.
struct Order<'a> {
    account_id: i64,
    strategy: &'a str,
    condition_id: &'a str,
    token_id: &'a str,
    outcome_index: Option<i64>,
    /// Price the strategy keyed on, stored with the position.
    trigger_price: Option<f64>,
    fee: f64,
    stake: f64,
    label: Option<&'a str>,
    /// The score that triggered this, so the delay from the original
    /// trade to our entry stays measurable.
    score_id: Option<i64>,
    /// Reject a fill landing this far above `trigger_price`, in percent.
    max_price_move_pct: Option<f64>,
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// An upcoming moneyline match inside the decision window.
struct Upcoming {
    team_a: String,
    team_b: String,
    kickoff: i64,
    /// Markets in [team A wins, draw, team B wins] order.
    markets: [GammaMarket; 3],
}

/// Extract upcoming moneyline matches whose kickoff lies in
/// `[now + cutoff, now + window]`.
fn upcoming_moneylines(
    events: &[GammaEventWithMarkets],
    now: i64,
    window_s: i64,
    cutoff_s: i64,
) -> Vec<Upcoming> {
    let mut out = Vec::new();
    for e in events {
        let Some(title) = e.title.as_deref() else {
            continue;
        };
        let Some((team_a, team_b)) = title
            .split_once(" vs. ")
            .or_else(|| title.split_once(" vs "))
        else {
            continue;
        };
        let mls: Vec<&GammaMarket> = e
            .markets
            .iter()
            .filter(|m| m.sports_market_type.as_deref() == Some("moneyline"))
            .collect();
        if mls.len() != 3 {
            continue;
        }
        let Some(kickoff) = mls
            .iter()
            .find_map(|m| parse_datetime(m.game_start_time.as_deref()?))
        else {
            continue;
        };
        if kickoff - now < cutoff_s || kickoff - now > window_s {
            continue;
        }
        let (ta, tb) = (tokens(team_a), tokens(team_b));
        let mut slots: [Option<GammaMarket>; 3] = [None, None, None];
        for m in &mls {
            let q = m.question.as_deref().unwrap_or_default();
            let slot = if q.to_lowercase().contains("end in a draw") {
                1
            } else {
                let team = q
                    .strip_prefix("Will ")
                    .and_then(|r| r.split(" win on").next())
                    .unwrap_or("");
                let t = tokens(team);
                if team_score(&t, &ta) >= team_score(&t, &tb) {
                    0
                } else {
                    2
                }
            };
            if slots[slot].is_some() {
                slots = [None, None, None];
                break;
            }
            slots[slot] = Some((*m).clone());
        }
        if let [Some(a), Some(d), Some(b)] = slots {
            out.push(Upcoming {
                team_a: team_a.trim().to_owned(),
                team_b: team_b.trim().to_owned(),
                kickoff,
                markets: [a, d, b],
            });
        }
    }
    out
}

/// Yes-outcome index and its CLOB token of a binary market.
fn yes_token(m: &GammaMarket) -> Option<(usize, &str)> {
    let yes = m
        .outcomes
        .iter()
        .position(|o| o.eq_ignore_ascii_case("yes"))?;
    Some((yes, m.clob_token_ids.get(yes)?.as_str()))
}

pub struct SimService {
    store: Store,
    client: PolymarketClient,
    cfg: SimulationConfig,
    favorites_account: Option<i64>,
    anchor_account: Option<i64>,
    alerts_account: Option<i64>,
    scoring: ScoringConfig,
    http: reqwest::Client,
    odds_base: String,
    events: Option<mpsc::Sender<SimEvent>>,
    strategies: HashMap<i64, String>,
}

impl SimService {
    pub async fn new(
        store: Store,
        client: PolymarketClient,
        cfg: SimulationConfig,
        scoring: ScoringConfig,
        now: i64,
        events: Option<mpsc::Sender<SimEvent>>,
    ) -> anyhow::Result<Self> {
        let favorites_account = if cfg.favorites.enabled {
            let json = serde_json::to_string(&cfg.favorites)?;
            Some(
                store
                    .ensure_sim_account(
                        "favorites98",
                        &json,
                        cfg.favorites.starting_balance_usd,
                        now,
                    )
                    .await?
                    .id,
            )
        } else {
            None
        };
        let anchor_account = if cfg.anchor.enabled && cfg.anchor.odds_api_key.is_some() {
            let json = serde_json::to_string(&cfg.anchor)?;
            Some(
                store
                    .ensure_sim_account("anchor2", &json, cfg.anchor.starting_balance_usd, now)
                    .await?
                    .id,
            )
        } else {
            None
        };
        let alerts_account = if cfg.alerts.enabled {
            let json = serde_json::to_string(&cfg.alerts)?;
            Some(
                store
                    .ensure_sim_account("alerts", &json, cfg.alerts.starting_balance_usd, now)
                    .await?
                    .id,
            )
        } else {
            None
        };
        // Every account, so positions of retired strategies (a warm-up
        // run, say) still settle under their own name.
        let strategies = store
            .sim_accounts()
            .await?
            .into_iter()
            .map(|a| (a.id, a.strategy))
            .collect();
        Ok(Self {
            store,
            client,
            cfg,
            favorites_account,
            anchor_account,
            alerts_account,
            scoring,
            events,
            strategies,
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()?,
            odds_base: ODDS_BASE.to_owned(),
        })
    }

    /// Override The Odds API base URL (tests).
    pub fn with_odds_base(mut self, base: &str) -> Self {
        self.odds_base = base.to_owned();
        self
    }

    /// Slugs of a stored market for public links; `(None, None)` when the
    /// market is unknown or the lookup fails.
    async fn market_slugs(&self, condition_id: &str) -> (Option<String>, Option<String>) {
        match self.store.market(condition_id).await {
            Ok(Some(m)) => (m.market.slug, m.market.event_slug),
            _ => (None, None),
        }
    }

    async fn emit(&self, event: SimEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(event).await;
        }
    }

    pub fn favorites_active(&self) -> bool {
        self.favorites_account.is_some()
    }

    pub fn alerts_active(&self) -> bool {
        self.alerts_account.is_some()
    }

    pub fn anchor_active(&self) -> bool {
        self.anchor_account.is_some()
    }

    /// React to a scorer event; errors are logged, never fatal.
    pub async fn handle_event(&self, event: &ScorerEvent) {
        let result = match event {
            ScorerEvent::Scored {
                score_id, trade_id, ..
            } => {
                let r = self.try_favorites(*trade_id).await;
                let r2 = self.try_alerts(*score_id).await;
                r.and(r2)
            }
            ScorerEvent::MarketResolved { condition_id } => {
                self.settle_condition(condition_id).await
            }
        };
        if let Err(e) = result {
            tracing::error!(error = %e, "paper trading step failed");
        }
    }

    async fn try_favorites(&self, trade_id: i64) -> anyhow::Result<()> {
        let Some(account) = self.favorites_account else {
            return Ok(());
        };
        let Some(trade) = self.store.trade(trade_id).await? else {
            return Ok(());
        };
        let Some(market) = self.store.market(&trade.condition_id).await? else {
            return Ok(());
        };
        let now = now_ts();
        match favorites::should_follow(&trade, &market, &self.cfg.favorites, now) {
            Err(reason) => {
                tracing::trace!(trade_id, reason, "favorites98 skip");
                Ok(())
            }
            Ok(()) => {
                if self
                    .store
                    .has_sim_position(account, &trade.condition_id)
                    .await?
                {
                    return Ok(());
                }
                self.open_position(Order {
                    account_id: account,
                    strategy: "favorites98",
                    condition_id: &trade.condition_id,
                    token_id: &trade.token_id,
                    outcome_index: trade.outcome_index,
                    trigger_price: Some(trade.price),
                    fee: market_fee_rate(&market.market),
                    stake: self.cfg.favorites.stake_usd,
                    label: market.market.question.as_deref(),
                    score_id: None,
                    max_price_move_pct: None,
                })
                .await
            }
        }
    }

    /// Strategy "alerts": follow an alert into the side the alerting
    /// wallet bought, at most once per event.
    async fn try_alerts(&self, score_id: i64) -> anyhow::Result<()> {
        let Some(account) = self.alerts_account else {
            return Ok(());
        };
        let Some(scored) = self.store.scored_trade(score_id).await? else {
            return Ok(());
        };
        let threshold = effective_threshold(&self.store, &self.scoring).await;
        if !is_alert(
            scored.total,
            scored.price_asymmetry,
            scored.cluster_bonus,
            threshold,
            &self.scoring,
        ) {
            return Ok(());
        }
        let Some(market) = self.store.market(&scored.condition_id).await? else {
            return Ok(());
        };
        let now = now_ts();
        if let Err(reason) = alerts::should_follow(&scored, &market, &self.cfg.alerts, now) {
            tracing::info!(score_id, reason, "alerts skip");
            return Ok(());
        }
        let event = alerts::event_key(&scored).to_owned();
        if self
            .store
            .has_sim_position_in_event(account, &scored.condition_id, &event)
            .await?
        {
            tracing::info!(score_id, event, "alerts skip: already in this event");
            return Ok(());
        }
        let label = format!(
            "{} ({} @ {:.1}c, Score {:.0})",
            market.market.question.as_deref().unwrap_or("?"),
            scored.outcome.as_deref().unwrap_or("?"),
            scored.price * 100.0,
            scored.total,
        );
        self.open_position(Order {
            account_id: account,
            strategy: "alerts",
            condition_id: &scored.condition_id,
            token_id: &scored.token_id,
            outcome_index: scored.outcome_index,
            trigger_price: Some(scored.price),
            fee: market_fee_rate(&market.market),
            stake: self.cfg.alerts.stake_usd,
            label: Some(&label),
            score_id: Some(score_id),
            max_price_move_pct: Some(self.cfg.alerts.max_price_move_pct),
        })
        .await
    }

    /// Simulated taker buy against the live book. Returns whether a
    /// position was opened.
    async fn open_position(&self, o: Order<'_>) -> anyhow::Result<()> {
        let Order {
            account_id,
            strategy,
            condition_id,
            token_id,
            outcome_index,
            trigger_price,
            fee,
            stake,
            label,
            score_id,
            max_price_move_pct,
        } = o;
        let decided_at = now_ts();
        // Settlement pays out by outcome index, so a position without one
        // would stay open for good. Derive it from the market's token list
        // when the trades API left it out.
        let outcome_index = match self.store.market(condition_id).await? {
            Some(m) => outcome_index_for(outcome_index, &m.market.clob_token_ids, token_id),
            None => outcome_index,
        };
        if outcome_index.is_none() {
            tracing::warn!(
                strategy,
                condition_id,
                token_id,
                "unknown outcome index: skipping paper fill"
            );
            return Ok(());
        }
        let book = self.client.book(token_id).await?;
        let snapshot = book.to_snapshot(decided_at);
        let Some(plan) = plan_taker_buy(&snapshot.asks, stake, fee) else {
            tracing::warn!(strategy, condition_id, "no asks: skipping paper fill");
            return Ok(());
        };
        // Asks alone are not a price. A book with no bid, or an absurd
        // spread, carries a leftover sell order in a token nobody wants.
        if let Some(defect) = book_defect(&snapshot.bids, &snapshot.asks, self.cfg.max_book_spread)
        {
            tracing::warn!(
                strategy,
                condition_id,
                defect = defect.as_str(),
                best_bid = snapshot.bids.first().map(|b| b.0),
                best_ask = snapshot.asks.first().map(|a| a.0),
                "book is not a market: skipping paper fill"
            );
            return Ok(());
        }
        if plan.filled_fraction(stake) < MIN_FILL_FRACTION {
            tracing::warn!(
                strategy,
                condition_id,
                filled = format!("{:.0}%", plan.filled_fraction(stake) * 100.0),
                "book too thin: skipping paper fill"
            );
            return Ok(());
        }
        // Following a move that has already happened is how an edge is
        // lost, so the fill has to stay near the price we keyed on.
        if let (Some(limit), Some(trigger)) = (max_price_move_pct, trigger_price) {
            if !crate::alerts::price_within_guard(plan.avg_price, trigger, limit) {
                tracing::info!(
                    strategy,
                    condition_id,
                    fill = plan.avg_price,
                    trigger,
                    "price moved too far: skipping paper fill"
                );
                return Ok(());
            }
        }
        // Record the book the fill walked. Without it no fill can be
        // audited afterwards against what was actually on offer, which is
        // how the dead-book losses stayed invisible for weeks. Losing the
        // row costs the audit trail, not the measurement, so a failure
        // here only warns.
        let snapshot_id = match self.store.insert_book_snapshot(&snapshot).await {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(error = %e, token_id, "fill book snapshot failed");
                None
            }
        };
        let position = NewSimPosition {
            account_id,
            score_id,
            condition_id: condition_id.to_owned(),
            token_id: token_id.to_owned(),
            outcome_index,
            origin: "auto".into(),
            shares: plan.shares,
            avg_price: plan.avg_price,
            cost_usd: plan.cost_usd,
            fees_usd: plan.fee_usd,
            trigger_price,
            decided_at,
            filled_at: now_ts(),
            snapshot_id,
        };
        match self.store.open_sim_position(&position).await {
            Ok(_) => {
                tracing::warn!(
                    "PAPER {strategy}: BUY {:.1} Anteile @ {:.3} (${:.2} inkl. ${:.2} Gebühr) {}",
                    plan.shares,
                    plan.avg_price,
                    plan.cost_usd,
                    plan.fee_usd,
                    label.unwrap_or(condition_id)
                );
                let (slug, event_slug) = self.market_slugs(condition_id).await;
                self.emit(SimEvent::Opened {
                    strategy: strategy.to_owned(),
                    label: label.unwrap_or(condition_id).to_owned(),
                    shares: plan.shares,
                    avg_price: plan.avg_price,
                    cost_usd: plan.cost_usd,
                    fee_usd: plan.fee_usd,
                    slug,
                    event_slug,
                })
                .await;
                Ok(())
            }
            Err(smartmoney_store::StoreError::Constraint(_)) => {
                tracing::warn!(strategy, "paper cash exhausted: signal skipped");
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Settle all open paper positions of a resolved market.
    pub async fn settle_condition(&self, condition_id: &str) -> anyhow::Result<()> {
        let positions = self
            .store
            .open_sim_positions_by_condition(condition_id)
            .await?;
        if positions.is_empty() {
            return Ok(());
        }
        let Some(market) = self.store.market(condition_id).await? else {
            return Ok(());
        };
        let Some(payouts) = market.payouts else {
            return Ok(());
        };
        let now = now_ts();
        for p in positions {
            // Older positions may carry no outcome index; the token's
            // place in the market supplies it rather than leaving them
            // open for ever.
            let Some(per_share) =
                outcome_index_for(p.outcome_index, &market.market.clob_token_ids, &p.token_id)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| payouts.get(i).copied())
            else {
                tracing::error!(position = p.id, "cannot settle: unknown outcome index");
                continue;
            };
            let payout = p.shares * per_share;
            let realized = payout - p.cost_usd;
            self.store
                .settle_sim_position(p.id, payout, realized, now)
                .await?;
            tracing::warn!(
                "PAPER Abrechnung: {:+.2}$ ({} @ {per_share}) {}",
                realized,
                p.shares.round(),
                p.title.as_deref().unwrap_or(condition_id)
            );
            self.emit(SimEvent::Settled {
                strategy: self
                    .strategies
                    .get(&p.account_id)
                    .cloned()
                    .unwrap_or_else(|| "?".to_owned()),
                title: p.title.clone().unwrap_or_else(|| condition_id.to_owned()),
                shares: p.shares,
                payout_usd: payout,
                realized_pnl: realized,
                slug: market.market.slug.clone(),
                event_slug: market.market.event_slug.clone(),
            })
            .await;
        }
        Ok(())
    }

    /// Equity = cash + marked open positions, using the latest stored
    /// market prices (cost price when none is known).
    pub async fn snapshot_equity(&self, now: i64) -> anyhow::Result<()> {
        let accounts = self.store.sim_accounts().await?;
        let open = self.store.open_sim_positions().await?;
        for account in accounts {
            let mut marks = Vec::new();
            for p in open.iter().filter(|p| p.account_id == account.id) {
                let mark = match self.store.market(&p.condition_id).await? {
                    Some(m) => p
                        .outcome_index
                        .and_then(|i| usize::try_from(i).ok())
                        .and_then(|i| m.market.outcome_prices.get(i).copied())
                        .filter(|v| (0.0..=1.0).contains(v))
                        .unwrap_or(p.avg_price),
                    None => p.avg_price,
                };
                marks.push((p.shares, mark));
            }
            let equity = mark_equity(account.cash, &marks);
            self.store
                .insert_sim_equity(account.id, now, equity)
                .await?;
        }
        Ok(())
    }

    /// Credits already spent at The Odds API this calendar month.
    async fn odds_credits(&self) -> anyhow::Result<(String, u32)> {
        let key = format!("sim.odds_credits.{}", chrono::Utc::now().format("%Y-%m"));
        let used = self
            .store
            .get_state(&key)
            .await?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok((key, used))
    }

    async fn fetch_odds(&self, sport: &str) -> anyhow::Result<Vec<OddsEvent>> {
        let key = self
            .cfg
            .anchor
            .odds_api_key
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no odds api key"))?;
        let url = format!("{}/sports/{sport}/odds", self.odds_base);
        let response = self
            .http
            .get(&url)
            .query(&[
                ("apiKey", key.expose()),
                ("regions", "eu"),
                ("markets", "h2h"),
                ("oddsFormat", "decimal"),
            ])
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            // Never log the URL here: it carries the key.
            anyhow::bail!("odds api {sport}: HTTP {status}");
        }
        Ok(response.json().await?)
    }

    /// One anchor poll: look at upcoming matches inside the decision
    /// window and paper-trade divergences from the de-vigged sharp quote.
    pub async fn anchor_tick(&self, now: i64) -> anyhow::Result<()> {
        let Some(account) = self.anchor_account else {
            return Ok(());
        };
        let a = &self.cfg.anchor;
        let (window_s, cutoff_s) = (a.window_minutes * 60, a.cutoff_minutes * 60);
        for (tag, sport) in &a.sports {
            let events = match self.client.open_events(tag, 50).await {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(tag, error = %e, "gamma open events failed");
                    continue;
                }
            };
            let upcoming = upcoming_moneylines(&events, now, window_s, cutoff_s);
            // Only matches that still need a decision justify an odds call.
            let mut pending = Vec::new();
            for u in upcoming {
                let mut open_slots = Vec::new();
                for (i, m) in u.markets.iter().enumerate() {
                    if !self
                        .store
                        .has_sim_position(account, &m.condition_id)
                        .await?
                    {
                        open_slots.push(i);
                    }
                }
                if !open_slots.is_empty() {
                    pending.push((u, open_slots));
                }
            }
            if pending.is_empty() {
                continue;
            }
            let (credit_key, used) = self.odds_credits().await?;
            if used >= a.monthly_credit_cap {
                tracing::warn!(
                    used,
                    cap = a.monthly_credit_cap,
                    "odds api budget exhausted"
                );
                return Ok(());
            }
            let odds = match self.fetch_odds(sport).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(sport, error = %e, "odds fetch failed");
                    continue;
                }
            };
            self.store
                .set_state(&credit_key, &(used + 1).to_string(), now)
                .await?;
            for (u, open_slots) in pending {
                let Some((ev, a_home)) = match_event(&u.team_a, &u.team_b, u.kickoff, &odds) else {
                    tracing::info!(
                        "anchor2: kein Quoten-Gegenstück für {} vs. {}",
                        u.team_a,
                        u.team_b
                    );
                    continue;
                };
                let Some(anchor) = anchor_probs(ev, a_home) else {
                    continue;
                };
                for i in open_slots {
                    let market = &u.markets[i];
                    let Some((yes_idx, token)) = yes_token(market) else {
                        continue;
                    };
                    let Ok(Some(mid)) = self.client.midpoint(token).await else {
                        continue;
                    };
                    let Some(buy_yes) = divergence_side(anchor[i], mid, a.threshold) else {
                        continue;
                    };
                    let (buy_idx, trigger) = if buy_yes {
                        (yes_idx, mid)
                    } else {
                        (1 - yes_idx, 1.0 - mid)
                    };
                    let Some(buy_token) = market.clob_token_ids.get(buy_idx) else {
                        continue;
                    };
                    let record = market.clone().into_record(None, now);
                    let fee = fee_rate(record.category);
                    self.store.upsert_market(&record).await?;
                    let label = format!(
                        "{} ({}; Anker {:.3} vs. Mitte {:.3})",
                        market.question.as_deref().unwrap_or("?"),
                        if buy_yes { "YES" } else { "NO" },
                        anchor[i],
                        mid
                    );
                    self.open_position(Order {
                        account_id: account,
                        strategy: "anchor2",
                        condition_id: &market.condition_id,
                        token_id: buy_token,
                        outcome_index: Some(buy_idx as i64),
                        trigger_price: Some(trigger),
                        fee,
                        stake: a.stake_usd,
                        label: Some(&label),
                        score_id: None,
                        max_price_move_pct: None,
                    })
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Maintenance loop: anchor polling and hourly equity snapshots.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let poll = std::time::Duration::from_secs(self.cfg.anchor.poll_seconds.max(60));
        let mut last_equity = 0i64;
        loop {
            let now = now_ts();
            if self.anchor_active() {
                if let Err(e) = self.anchor_tick(now).await {
                    tracing::error!(error = %e, "anchor tick failed");
                }
            }
            if now - last_equity >= EQUITY_EVERY_S {
                if let Err(e) = self.snapshot_equity(now).await {
                    tracing::error!(error = %e, "equity snapshot failed");
                } else {
                    last_equity = now;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer};

    fn gamma_market(q: &str, cond: &str) -> GammaMarket {
        serde_json::from_value(serde_json::json!({
            "id": "1",
            "conditionId": cond,
            "question": q,
            "sportsMarketType": "moneyline",
            "gameStartTime": "2026-11-14 15:00:00+00",
            "outcomes": "[\"Yes\", \"No\"]",
            "clobTokenIds": "[\"tok-yes\", \"tok-no\"]",
            "closed": false
        }))
        .unwrap()
    }

    #[test]
    fn extracts_upcoming_matches_in_window() {
        let kickoff = parse_datetime("2026-11-14 15:00:00+00").unwrap();
        let event: GammaEventWithMarkets = GammaEventWithMarkets::from_value(&serde_json::json!({
            "id": "e1",
            "title": "Hull City vs. Sheffield Wednesday",
            "markets": []
        }))
        .unwrap();
        let mut event = event;
        event.markets = vec![
            gamma_market("Will Hull City win on 2026-11-14?", "0xa"),
            gamma_market(
                "Will Hull City vs. Sheffield Wednesday end in a draw?",
                "0xd",
            ),
            gamma_market("Will Sheffield Wednesday win on 2026-11-14?", "0xb"),
        ];
        let events = vec![event];
        // 30 minutes before kickoff: inside the 60-5 window.
        let got = upcoming_moneylines(&events, kickoff - 1800, 3600, 300);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].team_a, "Hull City");
        assert_eq!(got[0].markets[0].condition_id, "0xa");
        assert_eq!(got[0].markets[1].condition_id, "0xd");
        assert_eq!(got[0].markets[2].condition_id, "0xb");
        // Too early and too late.
        assert!(upcoming_moneylines(&events, kickoff - 7200, 3600, 300).is_empty());
        assert!(upcoming_moneylines(&events, kickoff - 120, 3600, 300).is_empty());
        // Yes token resolution.
        assert_eq!(yes_token(&events[0].markets[0]).unwrap(), (0, "tok-yes"));
    }

    /// A paper fill has to point at the book it walked, or a later review
    /// cannot tell a real price from a leftover sell order.
    #[tokio::test]
    async fn fill_records_the_book_it_walked() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/book"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "asset_id": "tok-yes",
                    "bids": [{"price": "0.95", "size": "400"}, {"price": "0.94", "size": "900"}],
                    "asks": [{"price": "0.97", "size": "300"}, {"price": "0.96", "size": "500"}]
                })),
            )
            .mount(&server)
            .await;
        let collector_cfg = smartmoney_core::config::CollectorConfig {
            clob_api_url: server.uri(),
            max_requests_per_10s: 10_000,
            ..Default::default()
        };
        let store = Store::open_in_memory().await.unwrap();
        let sim = SimService::new(
            store.clone(),
            PolymarketClient::new(&collector_cfg).unwrap(),
            SimulationConfig::default(),
            ScoringConfig::default(),
            100,
            None,
        )
        .await
        .unwrap();
        let account = sim.favorites_account.unwrap();
        sim.open_position(Order {
            account_id: account,
            strategy: "favorites98",
            condition_id: "0xc1",
            token_id: "tok-yes",
            outcome_index: Some(0),
            trigger_price: Some(0.96),
            fee: 0.05,
            stake: 100.0,
            label: None,
            score_id: None,
            max_price_move_pct: None,
        })
        .await
        .unwrap();

        // The fill exists and names a snapshot.
        let (snapshot_id, price): (Option<i64>, f64) =
            sqlx::query_as("SELECT snapshot_id, price FROM sim_fills")
                .fetch_one(store.pool())
                .await
                .unwrap();
        let snapshot_id = snapshot_id.expect("fill must reference the book it walked");
        // And that snapshot is the book we served, best-first.
        let (token, bid, ask): (String, Option<f64>, Option<f64>) = sqlx::query_as(
            "SELECT token_id, best_bid, best_ask FROM orderbook_snapshots WHERE id = ?",
        )
        .bind(snapshot_id)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(token, "tok-yes");
        assert_eq!(bid, Some(0.95));
        assert_eq!(ask, Some(0.96));
        // The fill walked that ask, so the two agree.
        assert!((price - 0.96).abs() < 1e-9, "filled at {price}");
    }
}
