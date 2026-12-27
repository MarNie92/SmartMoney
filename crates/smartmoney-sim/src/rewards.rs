//! Service of the paper test "rewards20": picks markets with liquidity
//! rewards, records their books every minute and replays the market maker
//! behind them. Simulation only: nothing here can place an order.

use crate::market_maker::{
    estimate_adverse, estimate_reward, MakerState, Params, Print, Sample, MAX_GAP_S,
};
use smartmoney_collector::api::{
    gamma_payouts, parse_datetime, published_fee_rate, DataTrade, RewardMarket,
};
use smartmoney_collector::PolymarketClient;
use smartmoney_core::config::RewardsConfig;
use smartmoney_core::MarketCategory;
use smartmoney_store::mm::{MmDay, MmMarket, NewMmMarket};
use smartmoney_store::Store;
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const STARTED_KEY: &str = "rewards20.started_at";
const DAY_S: i64 = 86_400;
const HOUR_S: i64 = 3600;
const REPLAY_EVERY_S: i64 = 300;
/// Reward listing pages (500 markets each, best paid first).
const MAX_REWARD_PAGES: usize = 6;
/// Candidates whose price history is examined.
const SHORTLIST: usize = 150;
const HISTORY_DAYS: i64 = 7;
const MIN_HISTORY_DAYS: f64 = 5.0;
/// Consecutive samples without a usable book before a market is left.
const MAX_BAD_BOOKS: u32 = 60;
/// Unreplayed samples kept per market (six hours).
const MAX_BUFFER: usize = 360;

fn date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

/// Translate a trade to outcome 0. Buying outcome 1 at `p` is selling
/// outcome 0 at `1 - p`.
fn to_print(t: &DataTrade, token0: &str) -> Print {
    let same = t.token_id == token0;
    let buys = t.side.eq_ignore_ascii_case("buy");
    Print {
        ts: t.timestamp,
        price: if same { t.price } else { 1.0 - t.price },
        shares: t.size,
        hits_bid: buys != same,
    }
}

/// One market being quoted, with its unreplayed books.
struct Slot {
    row: MmMarket,
    state: MakerState,
    samples: VecDeque<Sample>,
    bad_books: u32,
}

impl Slot {
    fn new(row: MmMarket) -> Self {
        let state = MakerState {
            inventory: row.inventory,
            cash: row.cash,
            fees: row.fees_usd,
            reward: row.reward_usd,
            inventory_value: row.inventory_value,
            minutes: row.minutes,
            scored_minutes: row.scored_minutes,
            ..Default::default()
        };
        Self {
            row,
            state,
            samples: VecDeque::new(),
            bad_books: 0,
        }
    }

    fn close(&mut self, reason: &str, now: i64) {
        if self.row.status == "active" {
            tracing::info!(market = ?self.row.question, reason, "rewards20: leaving market");
            self.row.status = "closing".into();
            self.row.close_after = Some(now);
            self.row.exit_reason = Some(reason.to_owned());
        }
    }

    fn sync_row(&mut self) {
        let (r, s) = (&mut self.row, &self.state);
        r.inventory = s.inventory;
        r.cash = s.cash;
        r.fees_usd = s.fees;
        r.reward_usd = s.reward;
        r.inventory_value = s.inventory_value;
        r.minutes = s.minutes;
        r.scored_minutes = s.scored_minutes;
    }
}

struct Settings {
    cfg: RewardsConfig,
    max_book_spread: f64,
}

impl Settings {
    fn params(&self, rate: f64, min_size: f64, max_spread: f64, fee_rate: f64) -> Params {
        Params {
            size: self.cfg.size_shares,
            min_size,
            max_spread,
            rate_per_day: rate,
            fee_rate,
            max_book_spread: self.max_book_spread,
        }
    }
}

pub struct RewardsSim {
    store: Store,
    client: PolymarketClient,
    settings: std::sync::Arc<Settings>,
    slots: Vec<Slot>,
    started_at: Option<i64>,
}

impl RewardsSim {
    /// Resume the test from the database. Quotes that were resting when
    /// the daemon stopped count as cancelled.
    pub async fn load(
        store: Store,
        client: PolymarketClient,
        cfg: RewardsConfig,
        max_book_spread: f64,
    ) -> anyhow::Result<Self> {
        let started_at = store
            .get_state(STARTED_KEY)
            .await?
            .and_then(|v| v.parse().ok());
        let slots = store
            .mm_markets()
            .await?
            .into_iter()
            .filter(|m| m.status != "done")
            .map(Slot::new)
            .collect();
        Ok(Self {
            store,
            client,
            settings: std::sync::Arc::new(Settings {
                cfg,
                max_book_spread,
            }),
            slots,
            started_at,
        })
    }

    fn ends_at(&self) -> Option<i64> {
        self.started_at
            .map(|s| s + self.settings.cfg.duration_days * DAY_S)
    }

    fn finished(&self, now: i64) -> bool {
        self.ends_at().is_some_and(|e| now >= e)
    }

    /// Record one book per market.
    async fn record(&mut self, now: i64) -> anyhow::Result<()> {
        if self.slots.is_empty() {
            return Ok(());
        }
        let tokens: Vec<&str> = self.slots.iter().map(|s| s.row.token_id.as_str()).collect();
        // Stamp the books with the time they arrived, not when the request
        // was queued: a trade already in the book must not count as later.
        let asked = std::time::Instant::now();
        let mut books = Vec::new();
        for chunk in tokens.chunks(100) {
            books.extend(self.client.books(chunk).await?);
        }
        let now = now + asked.elapsed().as_secs() as i64;
        for slot in &mut self.slots {
            let snapshot = books
                .iter()
                .find(|b| b.asset_id == slot.row.token_id)
                .map(|b| b.to_snapshot(now));
            match &snapshot {
                Some(b) if !b.bids.is_empty() && !b.asks.is_empty() => slot.bad_books = 0,
                _ => slot.bad_books += 1,
            }
            if slot.bad_books >= MAX_BAD_BOOKS {
                slot.close("no usable book", now);
            }
            // A one-sided book is recorded too: it can still fill us.
            let (bids, asks) = snapshot.map(|b| (b.bids, b.asks)).unwrap_or_default();
            if slot.samples.len() >= MAX_BUFFER {
                tracing::error!(market = ?slot.row.question, "rewards20: replay buffer full");
                slot.samples.pop_front();
            }
            slot.samples.push_back(Sample {
                ts: now,
                bids,
                asks,
            });
        }
        Ok(())
    }

    /// Replay every market up to `now` minus the delay. A market whose
    /// trades cannot be loaded waits for the next round.
    async fn replay(&mut self, now: i64) {
        let until = now - self.settings.cfg.replay_delay_minutes * 60;
        for i in 0..self.slots.len() {
            if let Err(e) = self.replay_slot(i, until).await {
                tracing::warn!(market = ?self.slots[i].row.question, error = %e,
                    "rewards20: replay postponed");
            }
        }
        self.slots.retain(|s| s.row.status != "done");
    }

    async fn replay_slot(&mut self, i: usize, until: i64) -> anyhow::Result<()> {
        let slot = &mut self.slots[i];
        let due = slot.samples.iter().take_while(|s| s.ts <= until).count();
        if due == 0 {
            return Ok(());
        }
        // Reaches back past the last replayed book; `step` ignores what
        // lies outside its interval.
        let since = slot.samples[0].ts - MAX_GAP_S;
        let prints: Vec<Print> = self
            .client
            .market_trades_since(&slot.row.condition_id, since)
            .await?
            .iter()
            .map(|t| to_print(t, &slot.row.token_id))
            .collect();
        // Work on copies and commit them only once the database has them.
        let (mut state, mut row) = (slot.state.clone(), slot.row.clone());
        let params =
            self.settings
                .params(row.rate_per_day, row.min_size, row.max_spread, row.fee_rate);
        let mut fills = Vec::new();
        let mut days: Vec<MmDay> = Vec::new();
        for s in slot.samples.iter().take(due) {
            let closing = row.close_after.is_some_and(|t| s.ts >= t);
            if closing {
                fills.extend(state.close(s, &prints, row.fee_rate));
            } else {
                fills.extend(state.step(s, &prints, &params));
            }
            let day = s.ts.div_euclid(DAY_S);
            let entry = MmDay {
                market_id: row.id,
                day,
                reward_usd: state.reward,
                net_usd: state.reward + state.cash + state.inventory_value,
                minutes: 1,
            };
            match days.last_mut() {
                Some(d) if d.day == day => {
                    *d = MmDay {
                        minutes: d.minutes + 1,
                        ..entry
                    }
                }
                _ => days.push(entry),
            }
            if closing && state.inventory.abs() <= 1e-9 {
                row.status = "done".into();
                row.done_at = Some(s.ts);
                break;
            }
        }
        let mut next = Slot {
            row,
            state,
            samples: VecDeque::new(),
            bad_books: slot.bad_books,
        };
        next.sync_row();
        self.store
            .save_mm_progress(&next.row, &fills, &days)
            .await?;
        slot.samples.drain(..due);
        slot.row = next.row;
        slot.state = next.state;
        Ok(())
    }

    /// Hourly: refresh reward terms, leave markets that stopped
    /// qualifying, settle leftovers of resolved markets.
    async fn review(&mut self, now: i64) {
        let finished = self.finished(now);
        let (today, size) = (date(now), self.settings.cfg.size_shares);
        for slot in &mut self.slots {
            if finished {
                slot.close("test finished", now);
            }
            if slot.row.end_date - now < DAY_S {
                slot.close("market ends within a day", now);
            }
            if let Some(mid) = slot.samples.back().and_then(|s| {
                crate::market_maker::adjusted_top(s, slot.row.min_size).map(|t| t.mid())
            }) {
                if !(0.05..=0.95).contains(&mid) {
                    slot.close("price outside 5-95c", now);
                }
            }
            if slot.row.status == "active" {
                match self.client.reward_market(&slot.row.condition_id).await {
                    Ok(m) => {
                        let rate = m.as_ref().map_or(0.0, |m| m.rate_on(&today));
                        slot.row.rate_per_day = rate;
                        match m {
                            Some(m) if rate > 0.0 && m.rewards_min_size <= size => {
                                slot.row.min_size = m.rewards_min_size;
                                slot.row.max_spread = m.rewards_max_spread / 100.0;
                            }
                            _ => slot.close("reward gone", now),
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "rewards20: reward refresh failed"),
                }
            } else if slot.row.close_after.is_some_and(|t| t <= now - HOUR_S) {
                if let Err(e) = settle_resolved(&self.store, &self.client, slot, now).await {
                    tracing::warn!(error = %e, "rewards20: resolution check failed");
                }
            }
        }
        self.slots.retain(|s| s.row.status != "done");
        self.log_summary().await;
    }

    async fn log_summary(&self) {
        if let Ok(all) = self.store.mm_markets().await {
            let reward: f64 = all.iter().map(|m| m.reward_usd).sum();
            let trading: f64 = all.iter().map(MmMarket::trading_pnl).sum();
            tracing::info!(
                running = self.slots.len(),
                entered = all.len(),
                reward = format!("{reward:.2}"),
                trading = format!("{trading:.2}"),
                net = format!("{:.2}", reward + trading),
                "PAPER rewards20"
            );
        }
    }

    /// Enter the selected markets, best first, up to the slot count.
    async fn enter(&mut self, picks: Vec<NewMmMarket>, now: i64) -> anyhow::Result<()> {
        for pick in picks {
            if self.slots.len() >= self.settings.cfg.markets || self.finished(now) {
                break;
            }
            if self.store.insert_mm_market(&pick).await?.is_none() {
                continue;
            }
            tracing::info!(market = ?pick.question, reward = pick.est_reward,
                adverse = pick.est_adverse, "rewards20: entering market");
            if self.started_at.is_none() {
                self.store
                    .set_state(STARTED_KEY, &now.to_string(), now)
                    .await?;
                self.started_at = Some(now);
            }
            let rows = self.store.mm_markets().await?;
            if let Some(row) = rows
                .into_iter()
                .find(|r| r.condition_id == pick.condition_id)
            {
                self.slots.push(Slot::new(row));
            }
        }
        Ok(())
    }

    /// Start a selection for the free slots, off the recording loop.
    async fn spawn_selection(
        &self,
        now: i64,
    ) -> anyhow::Result<Option<JoinHandle<anyhow::Result<Vec<NewMmMarket>>>>> {
        let free = self.settings.cfg.markets.saturating_sub(self.slots.len());
        if free == 0 || self.finished(now) {
            return Ok(None);
        }
        let entered = self
            .store
            .mm_markets()
            .await?
            .into_iter()
            .map(|m| m.condition_id)
            .collect();
        let events = self
            .slots
            .iter()
            .filter_map(|s| s.row.event_slug.clone())
            .collect();
        let (client, settings) = (self.client.clone(), self.settings.clone());
        Ok(Some(tokio::spawn(async move {
            select(&client, &settings, entered, events, free, now).await
        })))
    }

    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (mut last_replay, mut last_review) = (0i64, 0i64);
        let mut selection: Option<JoinHandle<anyhow::Result<Vec<NewMmMarket>>>> = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        if let Some(s) = selection {
                            s.abort();
                        }
                        return;
                    }
                    continue;
                }
            }
            let now = chrono::Utc::now().timestamp();
            if self.finished(now) && self.slots.is_empty() {
                tracing::info!("rewards20: test finished");
                return;
            }
            if let Err(e) = self.record(now).await {
                tracing::warn!(error = %e, "rewards20: books not recorded");
            }
            if now - last_replay >= REPLAY_EVERY_S {
                last_replay = now;
                self.replay(now).await;
            }
            if now - last_review >= HOUR_S && selection.is_none() {
                last_review = now;
                self.review(now).await;
                match self.spawn_selection(now).await {
                    Ok(s) => selection = s,
                    Err(e) => tracing::error!(error = %e, "rewards20: selection not started"),
                }
            }
            if selection.as_ref().is_some_and(|s| s.is_finished()) {
                if let Some(done) = selection.take() {
                    let result = match done.await {
                        Ok(Ok(picks)) => self.enter(picks, now).await,
                        Ok(Err(e)) => Err(e),
                        Err(e) => Err(e.into()),
                    };
                    if let Err(e) = result {
                        tracing::error!(error = %e, "rewards20: market selection failed");
                    }
                }
            }
        }
    }
}

/// Settle inventory the book never took once its market has resolved.
async fn settle_resolved(
    store: &Store,
    client: &PolymarketClient,
    slot: &mut Slot,
    now: i64,
) -> anyhow::Result<()> {
    let Some(m) = client.gamma_market(&slot.row.condition_id).await? else {
        return Ok(());
    };
    let Some(payouts) = gamma_payouts(&m.value.into_record(None, now)) else {
        return Ok(());
    };
    let fill = slot.state.resolve(now, payouts[0]);
    slot.sync_row();
    slot.row.status = "done".into();
    slot.row.done_at = Some(now);
    let day = MmDay {
        market_id: slot.row.id,
        day: now.div_euclid(DAY_S),
        reward_usd: slot.row.reward_usd,
        net_usd: slot.row.net(),
        minutes: 0,
    };
    store
        .save_mm_progress(&slot.row, fill.as_slice(), &[day])
        .await?;
    Ok(())
}

/// The registered selection rule: rank by estimated reward minus recent
/// adverse moves, one market per event, best `free` markets first.
async fn select(
    client: &PolymarketClient,
    settings: &Settings,
    entered: HashSet<String>,
    mut events: HashSet<String>,
    free: usize,
    now: i64,
) -> anyhow::Result<Vec<NewMmMarket>> {
    let (cfg, today) = (&settings.cfg, date(now));
    let mut listed: Vec<(RewardMarket, i64)> = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_REWARD_PAGES {
        let (page, next) = client.reward_markets(cursor.as_deref()).await?;
        for m in page {
            let Some(end) = m.end_date.as_deref().and_then(parse_datetime) else {
                continue;
            };
            let eligible = m.rate_on(&today) > 0.0
                && m.rewards_min_size > 0.0
                && m.rewards_min_size <= cfg.size_shares
                && m.rewards_max_spread > 0.0
                && m.tokens.len() == 2
                && end - now >= cfg.min_days_to_end * DAY_S
                && !entered.contains(&m.condition_id);
            if eligible && seen.insert(m.condition_id.clone()) {
                listed.push((m, end));
            }
        }
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }

    let mut ranked = Vec::new();
    for chunk in listed.chunks(100) {
        let tokens: Vec<&str> = chunk
            .iter()
            .map(|(m, _)| m.tokens[0].token_id.as_str())
            .collect();
        let books = client.books(&tokens).await?;
        for (m, _) in chunk {
            let Some(book) = books.iter().find(|b| b.asset_id == m.tokens[0].token_id) else {
                continue;
            };
            let b = book.to_snapshot(now);
            let sample = Sample {
                ts: now,
                bids: b.bids,
                asks: b.asks,
            };
            let p = settings.params(
                m.rate_on(&today),
                m.rewards_min_size,
                m.rewards_max_spread / 100.0,
                0.0,
            );
            let Some((top, reward)) = estimate_reward(&sample, &p) else {
                continue;
            };
            if reward > 0.0
                && (0.10..=0.90).contains(&top.mid())
                && top.spread() <= settings.max_book_spread
            {
                ranked.push((m, p, top, reward));
            }
        }
    }
    ranked.sort_by(|a, b| b.3.total_cmp(&a.3));
    ranked.truncate(SHORTLIST);

    let mut scored = Vec::new();
    for (m, p, top, reward) in ranked {
        let history = client
            .prices_history(&m.tokens[0].token_id, now - HISTORY_DAYS * DAY_S, now, 300)
            .await?;
        let prices: Vec<(i64, f64)> = history.iter().map(|h| (h.timestamp, h.price)).collect();
        let span = match (prices.first(), prices.last()) {
            (Some(a), Some(b)) => (b.0 - a.0) as f64 / DAY_S as f64,
            _ => 0.0,
        };
        if span < MIN_HISTORY_DAYS {
            continue;
        }
        if let Some(adverse) = estimate_adverse(&prices, top.spread() / 2.0, p.size) {
            scored.push((m, p, reward, adverse));
        }
    }
    scored.sort_by(|a, b| (b.2 - b.3).total_cmp(&(a.2 - a.3)));

    let mut picks = Vec::new();
    for (m, p, reward, adverse) in scored {
        if picks.len() >= free {
            break;
        }
        let event = m
            .event_slug
            .clone()
            .unwrap_or_else(|| m.condition_id.clone());
        if events.contains(&event) {
            continue;
        }
        let Some(gamma) = client.gamma_market(&m.condition_id).await? else {
            continue;
        };
        // The reward listing carries the end date of the whole event, which
        // can lie a month after this market's own deadline.
        let Some(end) = gamma
            .value
            .end_date
            .as_deref()
            .and_then(parse_datetime)
            .filter(|end| end - now >= cfg.min_days_to_end * DAY_S)
        else {
            continue;
        };
        let is_match = gamma.value.game_start_time.is_some();
        let published = published_fee_rate(&gamma.raw);
        // The replayed side has to be the outcome that pays `payouts[0]`.
        let same_token = gamma.value.clob_token_ids.first() == Some(&m.tokens[0].token_id);
        let record = gamma.value.into_record(None, now);
        let excluded = matches!(
            record.category,
            MarketCategory::Sports | MarketCategory::CryptoPrice
        );
        if is_match || excluded || !same_token || record.closed {
            continue;
        }
        events.insert(event.clone());
        picks.push(NewMmMarket {
            condition_id: m.condition_id.clone(),
            event_slug: Some(event),
            question: m.question.clone(),
            token_id: m.tokens[0].token_id.clone(),
            end_date: end,
            fee_rate: published.unwrap_or_else(|| smartmoney_core::fees::fee_rate(record.category)),
            min_size: p.min_size,
            max_spread: p.max_spread,
            rate_per_day: p.rate_per_day,
            est_reward: reward,
            est_adverse: adverse,
            entered_at: now,
        });
    }
    tracing::info!(
        listed = listed.len(),
        picked = picks.len(),
        "rewards20: selection done"
    );
    Ok(picks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const NOW: i64 = 1_798_400_000; // 2026-12-27

    async fn mount(server: &MockServer, verb: &str, route: &str, body: serde_json::Value) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn client(server: &MockServer) -> PolymarketClient {
        PolymarketClient::new(&smartmoney_core::config::CollectorConfig {
            clob_api_url: server.uri(),
            data_api_url: server.uri(),
            gamma_api_url: server.uri(),
            max_requests_per_10s: 10_000,
            ..Default::default()
        })
        .unwrap()
    }

    fn reward_row(id: &str, event: &str, min_size: f64, end: &str) -> serde_json::Value {
        json!({
            "condition_id": id, "question": format!("Will {id} happen?"),
            "event_slug": event, "end_date": end,
            "rewards_min_size": min_size, "rewards_max_spread": 4.5,
            "rewards_config": [{"rate_per_day": 50, "start_date": "2026-12-01",
                                "end_date": "2500-12-31"}],
            "tokens": [{"token_id": format!("{id}-yes"), "outcome": "Yes"},
                       {"token_id": format!("{id}-no"), "outcome": "No"}]
        })
    }

    fn book(token: &str, bid: &str, ask: &str) -> serde_json::Value {
        json!({"asset_id": token,
               "bids": [{"price": bid, "size": "50"}],
               "asks": [{"price": ask, "size": "50"}]})
    }

    async fn sim(server: &MockServer, store: &Store) -> RewardsSim {
        RewardsSim::load(
            store.clone(),
            client(server),
            RewardsConfig::default(),
            0.10,
        )
        .await
        .unwrap()
    }

    #[test]
    fn trades_of_either_outcome_map_to_the_quoted_side() {
        let trade = |token: &str, side: &str, price: f64| -> DataTrade {
            serde_json::from_value(json!({
                "proxy_wallet": "0xw", "side": side, "token_id": token,
                "condition_id": "0xc", "size": 10.0, "price": price,
                "timestamp": 5, "transaction_hash": "0xt"
            }))
            .unwrap()
        };
        assert!(to_print(&trade("y", "SELL", 0.4), "y").hits_bid);
        assert!(!to_print(&trade("y", "BUY", 0.4), "y").hits_bid);
        let no_buy = to_print(&trade("n", "BUY", 0.6), "y");
        assert!(no_buy.hits_bid && (no_buy.price - 0.4).abs() < 1e-9);
        assert!(!to_print(&trade("n", "SELL", 0.6), "y").hits_bid);
    }

    #[tokio::test]
    async fn selection_applies_the_registered_rules() {
        let server = MockServer::start().await;
        let late = "2027-06-01 00:00:00+00";
        mount(
            &server,
            "GET",
            "/rewards/markets/multi",
            json!({"next_cursor": "LTE=", "data": [
                reward_row("a", "ev1", 20.0, late),
                reward_row("b", "ev1", 20.0, late),              // same event
                reward_row("c", "ev2", 200.0, late),             // too large
                reward_row("d", "ev3", 20.0, "2026-12-30T00:00:00Z"), // ends soon
                reward_row("e", "ev4", 20.0, late),              // entered before
                reward_row("f", "ev5", 20.0, late),              // price at 95c
            ]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/books",
            json!([
                book("a-yes", "0.40", "0.42"),
                book("b-yes", "0.40", "0.42"),
                book("f-yes", "0.94", "0.96")
            ]),
        )
        .await;
        mount(
            &server,
            "GET",
            "/v2/prices-history",
            json!({"data": [{"timestamp": NOW - 6 * DAY_S, "price": 0.41},
                            {"timestamp": NOW, "price": 0.41}]}),
        )
        .await;
        mount(
            &server,
            "GET",
            "/markets",
            json!([{"id": "1", "conditionId": "a", "question": "Will a happen?",
                    "clobTokenIds": "[\"a-yes\", \"a-no\"]", "closed": false,
                    "endDate": "2027-05-01T00:00:00Z",
                    "feesEnabled": true, "feeSchedule": {"rate": 0.01}}]),
        )
        .await;
        let settings = Settings {
            cfg: RewardsConfig::default(),
            max_book_spread: 0.10,
        };
        let picks = select(
            &client(&server),
            &settings,
            HashSet::from(["e".to_owned()]),
            HashSet::new(),
            20,
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(picks.len(), 1, "{picks:?}");
        assert_eq!(picks[0].condition_id, "a");
        assert_eq!((picks[0].fee_rate, picks[0].est_adverse), (0.01, 0.0));
        // 100 of ours beside 50 resting at the same distance.
        assert!((picks[0].est_reward - 50.0 * 2.0 / 3.0).abs() < 1e-6);
        // The market's own end date counts, not the event's.
        assert_eq!(Some(picks[0].end_date), parse_datetime("2027-05-01"));
    }

    /// Live on 2026-12-27: "... by December 31, 2026?" was listed with its
    /// event's end date in February and passed the seven-day rule.
    #[tokio::test]
    async fn a_market_ending_before_its_event_is_not_entered() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rewards/markets/multi",
            json!({"data": [reward_row("a", "ev1", 20.0, "2027-02-01 04:59:00+00")]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/books",
            json!([book("a-yes", "0.40", "0.42")]),
        )
        .await;
        mount(
            &server,
            "GET",
            "/v2/prices-history",
            json!({"data": [{"timestamp": NOW - 6 * DAY_S, "price": 0.41},
                            {"timestamp": NOW, "price": 0.41}]}),
        )
        .await;
        mount(
            &server,
            "GET",
            "/markets",
            json!([{"id": "1", "conditionId": "a", "question": "Will a happen?",
                    "clobTokenIds": "[\"a-yes\", \"a-no\"]", "closed": false,
                    "endDate": "2027-01-01T04:59:00Z", "feesEnabled": false}]),
        )
        .await;
        let settings = Settings {
            cfg: RewardsConfig::default(),
            max_book_spread: 0.10,
        };
        let picks = select(
            &client(&server),
            &settings,
            HashSet::new(),
            HashSet::new(),
            20,
            NOW,
        )
        .await
        .unwrap();
        assert!(picks.is_empty(), "{picks:?}");
    }

    #[tokio::test]
    async fn books_replay_with_delay_and_survive_a_restart() {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/books",
            json!([book("a-yes", "0.40", "0.42")]),
        )
        .await;
        // Somebody buys NO at 65c, which sells YES at 35c into our bid.
        mount(
            &server,
            "GET",
            "/v2/trades",
            json!({"data": [{"proxy_wallet": "0xw", "side": "BUY", "token_id": "a-no",
                "condition_id": "a", "size": 500.0, "price": 0.65,
                "timestamp": NOW + 30, "transaction_hash": "0xt"}]}),
        )
        .await;
        let store = Store::open_in_memory().await.unwrap();
        let mut s = sim(&server, &store).await;
        let pick = NewMmMarket {
            condition_id: "a".into(),
            event_slug: Some("ev".into()),
            question: None,
            token_id: "a-yes".into(),
            end_date: NOW + 60 * DAY_S,
            fee_rate: 0.0,
            min_size: 20.0,
            max_spread: 0.045,
            rate_per_day: 1440.0,
            est_reward: 1.0,
            est_adverse: 0.0,
            entered_at: NOW,
        };
        s.enter(vec![pick], NOW).await.unwrap();
        assert_eq!(s.started_at, Some(NOW));
        s.record(NOW).await.unwrap();
        s.record(NOW + 60).await.unwrap();

        // Too early: the trades feed may not be complete yet.
        s.replay(NOW + 300).await;
        assert_eq!(store.mm_markets().await.unwrap()[0].minutes, 0);

        s.replay(NOW + 60 + 720).await;
        let m = store.mm_markets().await.unwrap().remove(0);
        assert_eq!((m.minutes, m.inventory), (2, 100.0));
        assert!((m.cash + 40.0).abs() < 1e-9);
        // The bid holds 50 shares; the other 50 count as worthless.
        assert!((m.inventory_value - 20.0).abs() < 1e-9);
        assert!(m.reward_usd > 0.0);
        assert_eq!(store.mm_fill_count().await.unwrap(), 1);
        // Replaying again must not count anything twice.
        s.replay(NOW + 2000).await;
        assert_eq!(store.mm_markets().await.unwrap()[0], m);

        // A restart keeps the inventory; the end of the test sells it.
        let mut s = sim(&server, &store).await;
        assert_eq!(s.slots[0].state.inventory, 100.0);
        let end = NOW + 28 * DAY_S;
        s.review(end).await;
        s.record(end).await.unwrap();
        s.record(end + 60).await.unwrap();
        s.replay(end + 60 + 720).await;
        let m = store.mm_markets().await.unwrap().remove(0);
        assert_eq!(m.status, "done");
        assert_eq!(m.exit_reason.as_deref(), Some("test finished"));
        assert_eq!(m.inventory, 0.0);
        assert!(s.slots.is_empty() && s.finished(end));
    }

    #[tokio::test]
    async fn a_failed_trade_download_postpones_the_replay() {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/books",
            json!([book("a-yes", "0.40", "0.42")]),
        )
        .await;
        Mock::given(path("/v2/trades"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let store = Store::open_in_memory().await.unwrap();
        let mut s = sim(&server, &store).await;
        let pick = NewMmMarket {
            condition_id: "a".into(),
            event_slug: None,
            question: None,
            token_id: "a-yes".into(),
            end_date: NOW + 60 * DAY_S,
            fee_rate: 0.0,
            min_size: 20.0,
            max_spread: 0.045,
            rate_per_day: 10.0,
            est_reward: 1.0,
            est_adverse: 0.0,
            entered_at: NOW,
        };
        s.enter(vec![pick], NOW).await.unwrap();
        s.record(NOW).await.unwrap();
        s.replay(NOW + 1000).await;
        assert_eq!(s.slots[0].samples.len(), 1, "the book must stay queued");
        assert_eq!(store.mm_markets().await.unwrap()[0].minutes, 0);
    }
}
