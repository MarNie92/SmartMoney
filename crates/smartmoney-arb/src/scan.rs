//! The running scanner: find pairs, read both books, simulate entries.

use crate::db::{Db, Entry, Gap};
use crate::engine::{
    buy, plan, top_edge, trusted_mid, Plan, KALSHI_FEE, MAX_STAKE, MIN_EDGE, MIN_PROFIT, VERIFY_MID,
};
use crate::kalshi::{KalshiBook, KalshiClient, BOOK_BATCH};
use crate::matching::{pair_games, Pair, Proposition};
use crate::{engine::mirror, poly};
use futures::future::try_join_all;
use smartmoney_collector::PolymarketClient;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::MissedTickBehavior;

pub const SCAN_SECONDS: u64 = 10;
pub const EXECUTION_DELAY: Duration = Duration::from_secs(5);
pub const RUN_SECONDS: i64 = 7 * 86_400;
const SETTLE_GRACE: i64 = 3 * 86_400;
const HORIZON: i64 = 24 * 3600;
/// Longest a match stays watched after its scheduled start.
const AFTER_START: i64 = 8 * 3600;
const DISCOVERY: Duration = Duration::from_secs(20 * 60);
const SETTLEMENT: Duration = Duration::from_secs(10 * 60);

/// Polymarket book of one token, best first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PolyBook {
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

#[derive(Debug, Default)]
pub struct Books {
    pub poly: HashMap<String, PolyBook>,
    pub kalshi: HashMap<String, KalshiBook>,
}

/// One way to cover a proposition: an outcome here, its opposite there.
#[derive(Debug, Clone, PartialEq)]
struct Combo {
    prop: usize,
    /// Buy YES on Kalshi and NO on Polymarket (or the reverse).
    kalshi_yes: bool,
}

impl Combo {
    fn all(pair: &Pair) -> Vec<Self> {
        (0..pair.props.len())
            .flat_map(|prop| [false, true].map(|kalshi_yes| Self { prop, kalshi_yes }))
            .collect()
    }

    fn name(&self, pair: &Pair) -> String {
        let p = &pair.props[self.prop];
        let (here, there) = if self.kalshi_yes {
            ("NO", "YES")
        } else {
            ("YES", "NO")
        };
        format!("{}: Polymarket {here} + Kalshi {there}", p.kalshi.label)
    }

    /// Ask levels of both legs. Polymarket's NO is its YES bid mirrored.
    fn asks(&self, prop: &Proposition, books: &Books) -> Option<[Vec<(f64, f64)>; 2]> {
        let p = books.poly.get(&prop.poly.yes_token)?;
        let k = books.kalshi.get(&prop.kalshi.ticker)?;
        Some(if self.kalshi_yes {
            [mirror(&p.bids), k.yes_asks.clone()]
        } else {
            [p.asks.clone(), k.no_asks.clone()]
        })
    }
}

fn fees(prop: &Proposition) -> (f64, f64) {
    (prop.poly.fee_rate, KALSHI_FEE * prop.kalshi.fee_multiplier)
}

#[derive(Debug)]
struct Tracked {
    pair: Pair,
    verified: bool,
    entered: bool,
    gaps: BTreeMap<String, Gap>,
    edge_best: f64,
    edge_sum: f64,
    edge_n: i64,
}

impl Tracked {
    fn new(pair: Pair, verified: bool, entered: bool) -> Self {
        Self {
            pair,
            verified,
            entered,
            gaps: BTreeMap::new(),
            edge_best: -9.0,
            edge_sum: 0.0,
            edge_n: 0,
        }
    }

    /// All propositions two-sided and priced alike on both platforms.
    fn prices_agree(&self, books: &Books) -> bool {
        self.pair.props.iter().all(|p| {
            let mids = (|| {
                let a = books.poly.get(&p.poly.yes_token)?;
                let b = books.kalshi.get(&p.kalshi.ticker)?;
                Some((
                    trusted_mid(&a.bids, &a.asks)?,
                    trusted_mid(&mirror(&b.no_asks), &b.yes_asks)?,
                ))
            })();
            mids.is_some_and(|(a, b)| (a - b).abs() <= VERIFY_MID + 1e-9)
        })
    }

    fn has_liquidity(&self, books: &Books) -> bool {
        self.pair.props.iter().any(|p| {
            books
                .kalshi
                .get(&p.kalshi.ticker)
                .is_some_and(|b| !b.yes_asks.is_empty() || !b.no_asks.is_empty())
        })
    }

    /// Update gaps and edges; returns closed gaps and the best plan.
    fn observe(&mut self, books: &Books, now: i64) -> (Vec<Gap>, Option<(Combo, Plan)>) {
        let mut best: Option<(Combo, Plan)> = None;
        let mut open = BTreeMap::new();
        let mut edge: Option<f64> = None;
        for combo in Combo::all(&self.pair) {
            let prop = &self.pair.props[combo.prop];
            let Some([p, k]) = combo.asks(prop, books) else {
                continue;
            };
            let (fp, fk) = fees(prop);
            if let Some(e) = top_edge(&p, fp, &k, fk) {
                edge = Some(edge.map_or(e, |x| x.max(e)));
            }
            let Some(plan) =
                plan(&p, fp, &k, fk, MIN_EDGE, MAX_STAKE).filter(|x| x.profit >= MIN_PROFIT)
            else {
                continue;
            };
            let name = combo.name(&self.pair);
            let mut gap = self.gaps.remove(&name).unwrap_or(Gap {
                event: self.pair.event.clone(),
                leg: name.clone(),
                first_ts: now,
                last_ts: now,
                scans: 0,
                max_profit: 0.0,
                stake: 0.0,
                in_play: now >= self.pair.start,
                verified: self.verified,
            });
            gap.last_ts = now;
            gap.scans += 1;
            if plan.profit > gap.max_profit {
                gap.max_profit = plan.profit;
                gap.stake = plan.cost;
            }
            open.insert(name, gap);
            if best.as_ref().is_none_or(|(_, b)| plan.profit > b.profit) {
                best = Some((combo, plan));
            }
        }
        if let Some(e) = edge {
            self.edge_best = self.edge_best.max(e);
            self.edge_sum += e;
            self.edge_n += 1;
        }
        let closed = std::mem::replace(&mut self.gaps, open)
            .into_values()
            .collect();
        (closed, best)
    }
}

/// Buy the decided shares at the prices of the later books. `None` when a
/// book is missing altogether, i.e. we could not observe the execution.
fn execute(pair: &Pair, combo: &Combo, plan: &Plan, books: &Books, decided: i64) -> Option<Entry> {
    let prop = &pair.props[combo.prop];
    let [p, k] = combo.asks(prop, books)?;
    let (fp, fk) = fees(prop);
    let (a, b) = (
        buy(&p, plan.shares, fp, false),
        buy(&k, plan.shares, fk, true),
    );
    let yes = prop.poly.yes_index;
    Some(Entry {
        event: pair.event.clone(),
        leg: combo.name(pair),
        decided_at: decided,
        in_play: decided >= pair.start,
        condition_id: prop.poly.condition_id.clone(),
        poly_index: if combo.kalshi_yes { 1 - yes } else { yes } as i64,
        ticker: prop.kalshi.ticker.clone(),
        kalshi_yes: combo.kalshi_yes,
        planned_shares: plan.shares,
        planned_profit: plan.profit,
        poly_shares: a.shares,
        poly_cost: a.cost,
        kalshi_shares: b.shares,
        kalshi_cost: b.cost,
        poly_payout: None,
        kalshi_payout: None,
        pnl: None,
        settled_at: None,
    })
}

/// Duration of recent scans; a slow scan means skipped ones.
#[derive(Debug, Default)]
struct Timing {
    scans: u32,
    total: Duration,
    slowest: Duration,
}

impl Timing {
    fn add(&mut self, d: Duration) {
        self.scans += 1;
        self.total += d;
        self.slowest = self.slowest.max(d);
    }

    fn average_ms(&self) -> u64 {
        (self.total / self.scans.max(1)).as_millis() as u64
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Clients for discovery and settlement are separate from the scanning
/// ones, so their pacing never delays a scan.
pub struct Scanner {
    pub db: Db,
    pub poly: PolymarketClient,
    pub kalshi: KalshiClient,
}

pub struct Background {
    pub poly: PolymarketClient,
    pub kalshi: KalshiClient,
    pub gamma_url: String,
}

/// Matches open on both platforms in the next 24 hours.
pub async fn discover(
    poly_client: &PolymarketClient,
    kalshi: &KalshiClient,
    gamma_url: &str,
) -> anyhow::Result<crate::matching::Matching> {
    let (from, to) = (now() - AFTER_START, now() + HORIZON);
    let (p, k) = tokio::try_join!(
        poly::games(poly_client, gamma_url, from, to),
        kalshi.games(from, to)
    )?;
    let m = pair_games(&p, &k);
    tracing::info!(
        polymarket = p.len(),
        kalshi = k.len(),
        pairs = m.pairs.len(),
        ambiguous = m.ambiguous.len(),
        unmatched = m.unmatched.len(),
        "discovery finished"
    );
    Ok(m)
}

impl Scanner {
    /// Books of all given propositions, both platforms at the same time.
    async fn books(&self, props: &[&Proposition]) -> anyhow::Result<Books> {
        let tokens: Vec<&str> = props.iter().map(|p| p.poly.yes_token.as_str()).collect();
        let tickers: Vec<String> = props.iter().map(|p| p.kalshi.ticker.clone()).collect();
        let poly = async {
            try_join_all(tokens.chunks(100).map(|c| self.poly.books(c)))
                .await
                .map_err(anyhow::Error::from)
        };
        let kalshi = try_join_all(tickers.chunks(BOOK_BATCH).map(|c| self.kalshi.books(c)));
        let (poly, kalshi) = tokio::try_join!(poly, kalshi)?;
        let mut books = Books::default();
        for b in poly.into_iter().flatten() {
            let s = b.to_snapshot(0);
            books.poly.insert(
                s.token_id,
                PolyBook {
                    bids: s.bids,
                    asks: s.asks,
                },
            );
        }
        books.kalshi = kalshi.into_iter().flatten().collect();
        Ok(books)
    }

    async fn scan(&self, tracked: &mut BTreeMap<String, Tracked>) -> anyhow::Result<()> {
        let props: Vec<&Proposition> = tracked.values().flat_map(|t| &t.pair.props).collect();
        if props.is_empty() {
            return Ok(());
        }
        let books = self.books(&props).await?;
        let ts = now();
        let mut orders: Vec<(String, Combo, Plan)> = Vec::new();
        for (event, t) in tracked.iter_mut() {
            if !t.verified && t.prices_agree(&books) {
                t.verified = true;
                self.db.verify(event, ts).await?;
            }
            let (closed, best) = t.observe(&books, ts);
            for g in closed {
                self.db.add_gap(&g).await?;
            }
            if let Some((combo, plan)) = best.filter(|_| t.verified && !t.entered) {
                orders.push((event.clone(), combo, plan));
            }
        }
        // Finished matches: started and nothing left to buy on Kalshi.
        let done: Vec<String> = tracked
            .iter()
            .filter(|(_, t)| {
                ts > t.pair.start + AFTER_START
                    || (ts > t.pair.start + 3600 && !t.has_liquidity(&books))
            })
            .map(|(e, _)| e.clone())
            .collect();
        if !orders.is_empty() {
            self.enter(tracked, &orders, ts).await?;
        }
        for event in done {
            if let Some(t) = tracked.remove(&event) {
                self.flush(t).await?;
            }
        }
        Ok(())
    }

    async fn enter(
        &self,
        tracked: &mut BTreeMap<String, Tracked>,
        orders: &[(String, Combo, Plan)],
        ts: i64,
    ) -> anyhow::Result<()> {
        tokio::time::sleep(EXECUTION_DELAY).await;
        let props: Vec<&Proposition> = orders
            .iter()
            .map(|(e, c, _)| &tracked[e].pair.props[c.prop])
            .collect();
        let later = self.books(&props).await?;
        for (event, combo, plan) in orders {
            let Some(t) = tracked.get_mut(event) else {
                continue;
            };
            let Some(entry) = execute(&t.pair, combo, plan, &later, ts) else {
                tracing::warn!(%event, "book missing at execution, no entry");
                continue;
            };
            self.db.add_entry(&entry).await?;
            t.entered = true;
            tracing::info!(
                %event, leg = %entry.leg, in_play = entry.in_play, shares = plan.shares,
                planned = plan.profit,
                expected = entry.poly_shares.min(entry.kalshi_shares) - entry.cost(),
                "paper entry"
            );
        }
        Ok(())
    }

    /// Store what is only in memory when a pair leaves the watch list.
    async fn flush(&self, mut t: Tracked) -> anyhow::Result<()> {
        for g in std::mem::take(&mut t.gaps).into_values() {
            self.db.add_gap(&g).await?;
        }
        self.flush_edges(&mut t).await
    }

    async fn flush_edges(&self, t: &mut Tracked) -> anyhow::Result<()> {
        if t.edge_n > 0 {
            self.db
                .add_edges(&t.pair.event, t.edge_best, t.edge_sum, t.edge_n)
                .await?;
            (t.edge_sum, t.edge_n) = (0.0, 0);
        }
        Ok(())
    }

    async fn merge(
        &self,
        tracked: &mut BTreeMap<String, Tracked>,
        pairs: Vec<Pair>,
    ) -> anyhow::Result<()> {
        let entered: Vec<String> = self
            .db
            .entries()
            .await?
            .into_iter()
            .map(|e| e.event)
            .collect();
        for pair in pairs {
            if tracked.contains_key(&pair.event) {
                continue;
            }
            let verified = self.db.add_pair(&pair, now()).await?;
            let done = entered.contains(&pair.event);
            tracked.insert(pair.event.clone(), Tracked::new(pair, verified, done));
        }
        for t in tracked.values_mut() {
            self.flush_edges(t).await?;
        }
        Ok(())
    }

    /// Scan until the registered week is over or a shutdown is requested.
    pub async fn run(
        &self,
        mut pairs: mpsc::Receiver<Vec<Pair>>,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let end = self.db.started_at(now()).await? + RUN_SECONDS;
        tracing::info!(ends_at = end, "scanning (read only)");
        let mut tracked = BTreeMap::new();
        let mut timing = Timing::default();
        let mut tick = tokio::time::interval(Duration::from_secs(SCAN_SECONDS));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        while now() < end && !*shutdown.borrow() {
            tokio::select! {
                _ = shutdown.changed() => break,
                Some(found) = pairs.recv() => self.merge(&mut tracked, found).await?,
                _ = tick.tick() => {
                    let begun = std::time::Instant::now();
                    let result = self.scan(&mut tracked).await;
                    timing.add(begun.elapsed());
                    if timing.scans >= 60 {
                        tracing::info!(
                            pairs = tracked.len(),
                            average_ms = timing.average_ms(),
                            slowest_ms = timing.slowest.as_millis() as u64,
                            throttled = self.kalshi.throttled(),
                            "scan timing"
                        );
                        timing = Timing::default();
                    }
                    if let Err(e) = &result {
                        tracing::warn!(error = %e, "scan failed");
                    }
                    // A scan without pairs measures nothing.
                    if !tracked.is_empty() || result.is_err() {
                        self.db.count_scan(now(), result.is_ok(), tracked.len()).await?;
                    }
                }
            }
        }
        for t in std::mem::take(&mut tracked).into_values() {
            self.flush(t).await?;
        }
        tracing::info!(throttled = self.kalshi.throttled(), "scanning stopped");
        Ok(())
    }
}

/// Book every entry whose two markets have both paid out. Returns how many
/// are still open.
pub async fn settle(db: &Db, bg: &Background) -> anyhow::Result<usize> {
    let open: Vec<Entry> = db
        .entries()
        .await?
        .into_iter()
        .filter(|e| e.settled_at.is_none())
        .collect();
    let mut left = 0;
    for chunk in open.chunks(50) {
        let ids: Vec<String> = chunk.iter().map(|e| e.condition_id.clone()).collect();
        let markets = bg.poly.gamma_markets_batch(&ids).await?;
        for e in chunk {
            let poly = markets
                .iter()
                .find(|m| m.condition_id == e.condition_id)
                .and_then(|m| poly::parse_payouts(m.closed == Some(true), &m.outcome_prices))
                .and_then(|p| p.get(e.poly_index as usize).copied());
            let kalshi = match poly {
                Some(_) => bg.kalshi.settlement(&e.ticker).await?,
                None => None,
            };
            let (Some(p), Some(yes)) = (poly, kalshi) else {
                left += 1;
                continue;
            };
            let k = if e.kalshi_yes { yes } else { 1.0 - yes };
            let pnl = db.settle(e, p, k, now()).await?;
            tracing::info!(event = %e.event, polymarket = p, kalshi = k, pnl, "entry settled");
            if (p + k - 1.0).abs() > 0.01 {
                tracing::error!(event = %e.event, polymarket = p, kalshi = k,
                    "the legs did not add up to one: wrong pair or differing rules");
            }
        }
    }
    Ok(left)
}

/// Discovery and settlement next to the scanner.
pub async fn background(
    db: &Db,
    bg: &Background,
    pairs: mpsc::Sender<Vec<Pair>>,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let end = db.started_at(now()).await? + RUN_SECONDS;
    let mut find = tokio::time::interval(DISCOVERY);
    let mut pay = tokio::time::interval(SETTLEMENT);
    find.set_missed_tick_behavior(MissedTickBehavior::Delay);
    pay.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            _ = find.tick(), if now() < end => {
                match discover(&bg.poly, &bg.kalshi, &bg.gamma_url).await {
                    Ok(m) => { let _ = pairs.send(m.pairs).await; }
                    Err(e) => tracing::warn!(error = %e, "discovery failed"),
                }
            }
            _ = pay.tick() => match settle(db, bg).await {
                Ok(0) if now() >= end => return Ok(()),
                Ok(_) if now() >= end + SETTLE_GRACE => return Ok(()),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "settlement failed"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matching::{KalshiMarket, PolyOutcome};

    fn pair() -> Pair {
        let prop = |i: usize, label: &str| Proposition {
            poly: PolyOutcome {
                label: label.into(),
                condition_id: "0x1".into(),
                yes_token: format!("t{i}"),
                yes_index: i,
                no_token: format!("t{}", 1 - i),
                fee_rate: 0.0,
            },
            kalshi: KalshiMarket {
                ticker: format!("K{i}"),
                label: label.into(),
                fee_multiplier: 0.0,
                rules: String::new(),
            },
        };
        Pair {
            slug: "s".into(),
            event: "E".into(),
            title: String::new(),
            kalshi_title: String::new(),
            league: String::new(),
            start: 1_000,
            props: vec![prop(0, "Home"), prop(1, "Away")],
            poly_rules: String::new(),
        }
    }

    /// Home at `p` on Polymarket and `k` on Kalshi, 2c wide, 100 deep.
    fn books(p: f64, k: f64) -> Books {
        let mut b = Books::default();
        for (i, (p, k)) in [(p, k), (1.0 - p, 1.0 - k)].into_iter().enumerate() {
            b.poly.insert(
                format!("t{i}"),
                PolyBook {
                    bids: vec![(p - 0.01, 100.0)],
                    asks: vec![(p + 0.01, 100.0)],
                },
            );
            b.kalshi.insert(
                format!("K{i}"),
                KalshiBook {
                    yes_asks: vec![(k + 0.01, 100.0)],
                    no_asks: vec![(1.0 - k + 0.01, 100.0)],
                },
            );
        }
        b
    }

    #[test]
    fn equal_prices_leave_nothing() {
        let mut t = Tracked::new(pair(), false, false);
        let b = books(0.5, 0.5);
        assert!(t.prices_agree(&b));
        let (closed, best) = t.observe(&b, 10);
        assert!(closed.is_empty() && best.is_none());
        assert!((t.edge_best + 0.02).abs() < 1e-9);
    }

    #[test]
    fn a_gap_buys_the_cheap_side_on_each_platform() {
        let mut t = Tracked::new(pair(), true, false);
        // Home costs 41c here and 49c (bid) there.
        let (_, best) = t.observe(&books(0.40, 0.50), 10);
        let (combo, plan) = best.unwrap();
        let e = execute(&t.pair, &combo, &plan, &books(0.40, 0.50), 10).unwrap();
        assert!((plan.profit - 8.0).abs() < 1e-9);
        assert!((e.cost() - 92.0).abs() < 1e-9);
        // Whoever wins, exactly one leg pays.
        for home_wins in [true, false] {
            let poly_wins = (e.poly_index == 0) == home_wins;
            let yes_wins = (e.ticker == "K0") == home_wins;
            assert_ne!(poly_wins, yes_wins == e.kalshi_yes);
        }
        assert!(!e.in_play);
    }

    #[test]
    fn a_vanished_gap_becomes_a_loss() {
        let mut t = Tracked::new(pair(), true, false);
        let (_, best) = t.observe(&books(0.40, 0.50), 2_000);
        let (combo, plan) = best.unwrap();
        let e = execute(&t.pair, &combo, &plan, &books(0.50, 0.50), 2_000).unwrap();
        assert!((e.poly_shares - e.cost() + 2.0).abs() < 1e-9);
        assert!(e.in_play);
        // An unobservable execution is not an entry.
        assert!(execute(&t.pair, &combo, &plan, &Books::default(), 2_000).is_none());
    }

    #[test]
    fn distant_prices_are_not_verified() {
        let t = Tracked::new(pair(), false, false);
        assert!(!t.prices_agree(&books(0.40, 0.50)));
        assert!(!t.prices_agree(&Books::default()));
    }

    #[test]
    fn gaps_are_closed_once_with_their_duration() {
        let mut t = Tracked::new(pair(), true, false);
        t.observe(&books(0.40, 0.50), 10);
        assert!(t.observe(&books(0.40, 0.52), 20).0.is_empty());
        let (closed, _) = t.observe(&books(0.5, 0.5), 30);
        assert!(!closed.is_empty());
        assert!(closed
            .iter()
            .all(|g| g.first_ts == 10 && g.last_ts == 20 && g.scans == 2));
        assert!(closed.iter().any(|g| (g.max_profit - 10.0).abs() < 1e-9));
        assert!(t.observe(&books(0.5, 0.5), 40).0.is_empty());
    }
}
