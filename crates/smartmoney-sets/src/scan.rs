//! The running scanner: find sets, watch their prices, trade on paper.

use crate::db::{Db, BLOCK_SECONDS};
use crate::engine::{Book, Books, Engine, Event, Look, Set, BLOCKS, MAX_COST};
use crate::market::{self, Game, Library};
use anyhow::Context as _;
use futures::future::try_join_all;
use serde_json::Value;
use smartmoney_collector::api::BestPrices;
use smartmoney_collector::PolymarketClient;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::time::{Interval, MissedTickBehavior};

pub const RUN_SECONDS: i64 = BLOCKS * BLOCK_SECONDS;
pub const SETTLE_GRACE: i64 = 3 * 86_400;
/// Events are watched from 48 hours before until 8 hours after their date.
pub const AHEAD: i64 = 48 * 3600;
pub const AFTER: i64 = 8 * 3600;
/// Near matches: in play or starting within half an hour.
const SOON: i64 = 30 * 60;
const LOOK: Duration = Duration::from_secs(1);
const NEAR: Duration = Duration::from_secs(2);
const FAR: Duration = Duration::from_secs(20);
const DISCOVERY: Duration = Duration::from_secs(5 * 60);
const SETTLEMENT: Duration = Duration::from_secs(5 * 60);
const RETRY: Duration = Duration::from_secs(30);
/// A look that takes longer has missed its moment.
const PATIENCE: Duration = Duration::from_secs(5);
/// One look covers at most this many seconds since the previous one.
const MAX_STEP: f64 = 10.0;
/// A list of matches older than this lacks those opened since.
const MAX_AGE: i64 = 20 * 60;
/// `/prices` takes 500 rows, two per token.
const PRICE_BATCH: usize = 250;
const BOOK_BATCH: usize = 100;
/// `/v2/resolutions` takes 20 markets.
const MARKET_BATCH: usize = 20;
/// Per match, cheapest first. A single odd price is part of thousands of sets
/// and must not hide a real gap, so this is only an emergency brake.
const MAX_FOUND: usize = 20_000;

/// Matches on offer and when they were loaded.
#[derive(Default)]
pub struct Listing {
    pub loaded: i64,
    pub games: Vec<Arc<Game>>,
}

type Listings = watch::Receiver<Arc<Listing>>;
type Stop = watch::Receiver<bool>;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn within<T>(
    limit: Duration,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .context("took too long")?
}

fn every(period: Duration) -> Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick
}

/// The answer, or nothing as soon as the program is to stop.
async fn unless<T>(stop: &mut Stop, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        _ = stop.wait_for(|s| *s) => None,
        answer = work => Some(answer),
    }
}

/// Wait for the next turn. False once stopped or over.
async fn turn(tick: &mut Interval, stop: &mut Stop, end: i64) -> bool {
    unless(stop, tick.tick()).await.is_some() && now() < end
}

/// Separate clients, so that nothing urgent queues behind something slow.
pub struct Scanner {
    pub db: Db,
    /// Prices of near matches.
    pub near: PolymarketClient,
    /// Prices of all other matches.
    pub far: PolymarketClient,
    /// Books of open gaps.
    pub books: PolymarketClient,
    /// Discovery and settlement.
    pub info: PolymarketClient,
    pub gamma_url: String,
}

/// Best prices of every market of these games.
async fn prices(
    client: &PolymarketClient,
    games: &[&Arc<Game>],
) -> anyhow::Result<HashMap<String, BestPrices>> {
    // Markets of one match stay together, so their prices are of one moment.
    let tokens: Vec<&str> = games
        .iter()
        .flat_map(|g| &g.markets)
        .map(|m| m.token.as_str())
        .collect();
    let parts = try_join_all(tokens.chunks(PRICE_BATCH).map(|c| client.best_prices(c))).await?;
    Ok(parts.into_iter().flatten().collect())
}

/// Sets that look cheap at the best prices.
fn cheap(games: &[&Arc<Game>], prices: &HashMap<String, BestPrices>) -> Vec<Set> {
    games
        .iter()
        .flat_map(|g| {
            let found = g.cheap(prices, MAX_COST);
            found.into_iter().take(MAX_FOUND).map(|i| g.set(i))
        })
        .collect()
}

fn is_near(game: &Game, now: i64) -> bool {
    (now - AFTER..=now + SOON).contains(&game.start)
}

/// Time during which the near matches were really watched.
#[derive(Default)]
struct Coverage {
    last: Option<Instant>,
    seconds: f64,
    looks: i64,
    errors: i64,
    games: usize,
    /// Most sets that looked cheap at once.
    cheap: usize,
    busy: Duration,
    slowest: Duration,
}

impl Coverage {
    fn looked(&mut self, took: Duration, games: usize) {
        let gap = self.last.map_or(0.0, |t| t.elapsed().as_secs_f64());
        self.last = Some(Instant::now());
        self.seconds += gap.min(MAX_STEP);
        self.looks += 1;
        self.games = self.games.max(games);
        self.busy += took;
        self.slowest = self.slowest.max(took);
    }

    async fn flush(&mut self, db: &Db, start: i64) -> anyhow::Result<()> {
        let block = ((now() - start) / BLOCK_SECONDS).clamp(0, BLOCKS - 1);
        db.add_looks(block, self.seconds, self.looks, self.errors, self.games)
            .await?;
        *self = Self {
            last: self.last,
            ..Self::default()
        };
        Ok(())
    }
}

impl Scanner {
    /// Watch and trade until the registered time is over.
    pub async fn watch(&self, mut games: Listings, mut stop: Stop) -> anyhow::Result<()> {
        // The clock starts with the first look, not with the process.
        tokio::select! {
            r = games.wait_for(|g| !g.games.is_empty()) => { r?; }
            _ = stop.wait_for(|s| *s) => return Ok(()),
        }
        let start = self.db.start(now()).await?;
        let end = start + RUN_SECONDS;
        tracing::info!(start, end, "watching (read only)");
        let (found_tx, found) = mpsc::channel(8);
        tokio::try_join!(
            self.watch_near(games.clone(), found_tx.clone(), start, stop.clone()),
            self.watch_far(games, found_tx, end, stop.clone()),
            self.trade(found, end, stop),
        )?;
        tracing::info!("watching ended");
        Ok(())
    }

    async fn watch_near(
        &self,
        games: Listings,
        found: mpsc::Sender<Vec<Set>>,
        start: i64,
        mut stop: Stop,
    ) -> anyhow::Result<()> {
        let mut tick = every(NEAR);
        let mut coverage = Coverage::default();
        let (mut flushed, mut minutes) = (Instant::now(), 0u32);
        while turn(&mut tick, &mut stop, start + RUN_SECONDS).await {
            let (listing, t) = (games.borrow().clone(), now());
            let near: Vec<_> = listing.games.iter().filter(|g| is_near(g, t)).collect();
            let begun = Instant::now();
            match within(PATIENCE, prices(&self.near, &near)).await {
                Ok(p) => {
                    let sets = cheap(&near, &p);
                    coverage.cheap = coverage.cheap.max(sets.len());
                    if t - listing.loaded <= MAX_AGE {
                        coverage.looked(begun.elapsed(), near.len());
                    }
                    if !sets.is_empty() {
                        // Fails only while everything is being stopped.
                        let _ = found.send(sets).await;
                    }
                }
                Err(e) => {
                    coverage.errors += 1;
                    tracing::warn!(error = %e, "prices of near matches failed");
                }
            }
            if flushed.elapsed() >= Duration::from_secs(60) {
                if minutes % 10 == 0 {
                    tracing::info!(
                        matches = near.len(),
                        markets = near.iter().map(|g| g.markets.len()).sum::<usize>(),
                        looks = coverage.looks,
                        errors = coverage.errors,
                        cheap = coverage.cheap,
                        average_ms = coverage.busy.as_millis() as i64 / coverage.looks.max(1),
                        slowest_ms = coverage.slowest.as_millis() as i64,
                        "near matches in the last minute"
                    );
                }
                coverage.flush(&self.db, start).await?;
                (flushed, minutes) = (Instant::now(), minutes + 1);
            }
        }
        coverage.flush(&self.db, start).await
    }

    async fn watch_far(
        &self,
        games: Listings,
        found: mpsc::Sender<Vec<Set>>,
        end: i64,
        mut stop: Stop,
    ) -> anyhow::Result<()> {
        let mut tick = every(FAR);
        while turn(&mut tick, &mut stop, end).await {
            let (listing, t) = (games.borrow().clone(), now());
            let far: Vec<_> = listing.games.iter().filter(|g| !is_near(g, t)).collect();
            match unless(&mut stop, within(2 * FAR, prices(&self.far, &far))).await {
                Some(Ok(p)) => {
                    let _ = found.send(cheap(&far, &p)).await;
                }
                Some(Err(e)) => tracing::warn!(error = %e, "prices of later matches failed"),
                None => break,
            }
        }
        Ok(())
    }

    /// Follow every gap once a second.
    async fn trade(
        &self,
        mut found: mpsc::Receiver<Vec<Set>>,
        end: i64,
        mut stop: Stop,
    ) -> anyhow::Result<()> {
        let (next_id, taken) = self.db.resume().await?;
        let mut engine = Engine::new(next_id, taken);
        let mut tick = every(LOOK);
        while turn(&mut tick, &mut stop, end).await {
            let mut sets = Vec::new();
            while let Ok(s) = found.try_recv() {
                sets.extend(s);
            }
            self.look(&mut engine, sets).await?;
        }
        for event in engine.finish() {
            self.db.store(&event).await?;
        }
        Ok(())
    }

    /// Read the books of all sets in question and act on them. Without an
    /// answer nothing happens until the next look.
    async fn look(&self, engine: &mut Engine, found: Vec<Set>) -> anyhow::Result<()> {
        let mut tokens = engine.tokens();
        let legs = found.iter().flat_map(|s| &s.legs);
        tokens.extend(legs.map(|l| l.token.clone()));
        if tokens.is_empty() {
            return Ok(());
        }
        let began = now_ms();
        let arriving = engine.arriving(began);
        let answers = async { tokio::try_join!(self.read(&tokens), self.closed(&arriving)) };
        let (books, closed) = match within(PATIENCE, answers).await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(error = %e, "look failed");
                return Ok(());
            }
        };
        let done = now_ms();
        let tied = self.db.tied().await?;
        for event in engine.look(Look { began, done }, &books, found, &closed, &tied) {
            log(&event);
            self.db.store(&event).await?;
        }
        Ok(())
    }

    async fn read(&self, tokens: &BTreeSet<String>) -> anyhow::Result<Books> {
        let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let parts = try_join_all(tokens.chunks(BOOK_BATCH).map(|c| self.books.books(c))).await?;
        Ok(parts
            .into_iter()
            .flatten()
            .map(|b| {
                let s = b.to_snapshot(0);
                let (bids, asks) = (s.bids, s.asks);
                (s.token_id, Book { bids, asks })
            })
            .collect())
    }

    /// Gamma's rows of these markets, `limit` being at least their number.
    async fn rows(
        &self,
        client: &PolymarketClient,
        conditions: &[String],
        closed: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<Value>> {
        let mut query: Vec<(&str, String)> = conditions
            .iter()
            .map(|c| ("condition_ids", c.clone()))
            .collect();
        query.push(("closed", closed.to_owned()));
        query.push(("limit", limit.to_string()));
        let url = format!("{}/markets", self.gamma_url.trim_end_matches('/'));
        let rows = client.get_json(&url, &query).await?;
        Ok(rows.as_array().cloned().unwrap_or_default())
    }

    /// Those of the markets that do not take orders right now.
    async fn closed(&self, conditions: &BTreeSet<String>) -> anyhow::Result<HashSet<String>> {
        let all: Vec<String> = conditions.iter().cloned().collect();
        // Gamma repeats an answer for five minutes; another limit asks anew.
        let limit = MARKET_BATCH as i64 + now() % 300;
        let asked = all
            .chunks(MARKET_BATCH)
            .map(|c| self.rows(&self.books, c, "any", limit));
        let open: HashSet<String> = try_join_all(asked)
            .await?
            .iter()
            .flatten()
            .filter(|m| m.get("acceptingOrders").and_then(Value::as_bool) == Some(true))
            .filter_map(|m| m.get("conditionId")?.as_str().map(str::to_owned))
            .collect();
        Ok(all.into_iter().filter(|c| !open.contains(c)).collect())
    }

    /// Open matches with their sets, every five minutes.
    pub async fn discover(
        &self,
        games: watch::Sender<Arc<Listing>>,
        mut stop: Stop,
    ) -> anyhow::Result<()> {
        let mut library = Library::default();
        loop {
            let (begun, loaded) = (Instant::now(), now());
            let span = (loaded - AFTER, loaded + AHEAD);
            let load = market::events(&self.info, &self.gamma_url, span, false);
            let Some(answer) = unless(&mut stop, load).await else {
                return Ok(());
            };
            let wait = match answer {
                Ok(events) => {
                    let ms = begun.elapsed().as_millis() as u64;
                    // Finding new sets keeps a core busy for seconds.
                    let found;
                    (library, found) = tokio::task::spawn_blocking(move || {
                        let mut found = library.games(events, |m| m.accepting);
                        found.retain(|g| !g.sets.is_empty());
                        (library, found)
                    })
                    .await?;
                    tracing::info!(
                        matches = found.len(),
                        markets = found.iter().map(|g| g.markets.len()).sum::<usize>(),
                        sets = found.iter().map(|g| g.sets.len()).sum::<usize>(),
                        loaded_ms = ms,
                        total_ms = begun.elapsed().as_millis() as u64,
                        "matches updated"
                    );
                    let listing = Listing {
                        loaded,
                        games: found,
                    };
                    if games.send(Arc::new(listing)).is_err() {
                        return Ok(());
                    }
                    DISCOVERY
                }
                Err(e) => {
                    tracing::warn!(error = %e, "loading matches failed");
                    RETRY
                }
            };
            tokio::select! {
                _ = stop.wait_for(|s| *s) => return Ok(()),
                _ = games.closed() => return Ok(()),
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Book payouts until everything is settled or the grace time is over.
    pub async fn settle(&self, mut stop: Stop) -> anyhow::Result<()> {
        let mut tick = every(SETTLEMENT);
        while turn(&mut tick, &mut stop, i64::MAX).await {
            let start = self.db.started_at().await?;
            let over = start.map_or(i64::MIN, |s| now() - s - RUN_SECONDS);
            match unless(&mut stop, self.settle_once()).await {
                Some(Ok(0)) if over >= 0 => break,
                Some(Ok(_)) => {}
                Some(Err(e)) => tracing::warn!(error = %e, "settlement failed"),
                None => break,
            }
            if over >= SETTLE_GRACE {
                break;
            }
        }
        Ok(())
    }

    /// Returns how many purchases are still open.
    async fn settle_once(&self) -> anyhow::Result<usize> {
        let unpaid: Vec<String> = self.db.unpaid().await?.into_iter().collect();
        for chunk in unpaid.chunks(MARKET_BATCH) {
            // Some resolved markets never list their payouts here; the final
            // prices of Gamma say the same.
            let mut silent = Vec::new();
            for row in self.info.resolutions(chunk).await? {
                let payout = row
                    .to_resolution()
                    .and_then(|r| <[f64; 2]>::try_from(r.payouts).ok());
                match (row.condition_id, payout) {
                    (Some(c), Some(p)) => self.db.pay(&c, p).await?,
                    (Some(c), None) if row.status == "resolved" => silent.push(c),
                    _ => {}
                }
            }
            if silent.is_empty() {
                continue;
            }
            let limit = MARKET_BATCH as i64;
            for m in self.rows(&self.info, &silent, "true", limit).await? {
                let id = m.get("conditionId").and_then(Value::as_str);
                if let (Some(c), Some(p)) = (id, market::payout(&m)) {
                    self.db.pay(c, p).await?;
                }
            }
        }
        let (done, open) = self.db.settle(now()).await?;
        for s in done.iter().filter(|s| s.filled()) {
            let (game, set) = (&s.purchase.set.game, s.purchase.set.name());
            let pnl = s.pnl().unwrap_or_default();
            tracing::info!(%game, %set, matched = s.purchase.matched(), pnl, "settled");
            if s.broken() {
                tracing::error!(%game, %set, "the set paid less than $1");
            }
        }
        Ok(open)
    }
}

fn log(event: &Event) {
    match event {
        Event::Arrived(p) => tracing::info!(
            id = p.id,
            game = %p.set.game,
            set = %p.set.name(),
            rejected = p.rejected,
            planned_shares = p.planned_shares,
            planned_profit = p.planned_profit,
            filled = ?p.legs.iter().map(|l| l.shares).collect::<Vec<_>>(),
            "paper order arrived"
        ),
        Event::Sold {
            purchase,
            shares,
            proceeds,
            ..
        } => tracing::info!(purchase, shares, proceeds, "leftover shares sold"),
        Event::Gap(g) => tracing::info!(
            game = %g.game,
            seconds = (g.last - g.first) as f64 / 1000.0,
            sets = g.sets,
            profit = g.profit,
            stake = g.stake,
            best = %g.best,
            "gap over"
        ),
        Event::Fast {
            game,
            planned,
            result,
            ..
        } => tracing::info!(%game, planned, result, "fast variant"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::sample;
    use crate::engine::sample_set;
    use crate::market::tests::match_with_a_gap;
    use serde_json::json;
    use smartmoney_core::config::CollectorConfig;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn scanner(server: &MockServer) -> Scanner {
        let cfg = CollectorConfig {
            gamma_api_url: server.uri(),
            data_api_url: server.uri(),
            clob_api_url: server.uri(),
            backoff_initial_ms: 1,
            backoff_max_ms: 2,
            max_requests_per_10s: 10_000,
            ..CollectorConfig::default()
        };
        let client = PolymarketClient::new(&cfg).unwrap();
        Scanner {
            db: Db::in_memory().await.unwrap(),
            near: client.clone(),
            far: client.clone(),
            books: client.clone(),
            info: client,
            gamma_url: cfg.gamma_api_url,
        }
    }

    async fn answer(server: &MockServer, verb: &str, route: &str, body: Value) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn book(token: &str, bid: &str, ask: &str) -> Value {
        json!({"asset_id": token,
            "bids": [{"price": "0.01", "size": "9"}, {"price": bid, "size": "50"}],
            "asks": [{"price": ask, "size": "50"}]})
    }

    #[tokio::test]
    async fn markets_without_a_clear_yes_count_as_closed() {
        let server = MockServer::start().await;
        answer(
            &server,
            "GET",
            "/markets",
            json!([{"conditionId": "0xa", "acceptingOrders": true},
                   {"conditionId": "0xb", "acceptingOrders": false}]),
        )
        .await;
        let s = scanner(&server).await;
        let asked = ["0xa", "0xb", "0xc"].map(str::to_owned).into();
        let closed = s.closed(&asked).await.unwrap();
        assert_eq!(closed, HashSet::from(["0xb".to_owned(), "0xc".to_owned()]));
        assert!(s.closed(&BTreeSet::new()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn settlement_uses_payouts_first_and_final_prices_otherwise() {
        let server = MockServer::start().await;
        answer(
            &server,
            "GET",
            "/v2/resolutions",
            json!({"data": [
                {"condition_id": "0xa", "status": "resolved", "payouts": [1_000_000, 0]},
                {"condition_id": "0xb", "status": "resolved"}]}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/markets"))
            .and(query_param("condition_ids", "0xb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"conditionId": "0xb", "closed": true, "outcomePrices": "[\"1\", \"0\"]"}])))
            .expect(1)
            .mount(&server)
            .await;
        let s = scanner(&server).await;
        let p = sample(1, "m", [100.0, 100.0]);
        s.db.store(&Event::Arrived(p)).await.unwrap();
        assert_eq!(s.settle_once().await.unwrap(), 0);
        let stored = s.db.purchases().await.unwrap().remove(0);
        assert!((stored.pnl().unwrap() - 8.0).abs() < 1e-9);
        assert!(stored.settled_at.is_some());
    }

    #[tokio::test]
    async fn prices_of_undecided_markets_are_no_payouts() {
        let server = MockServer::start().await;
        answer(
            &server,
            "GET",
            "/v2/resolutions",
            json!({"data": [{"condition_id": "0xa", "status": "proposed"}]}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/markets"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let s = scanner(&server).await;
        let p = sample(1, "m", [100.0, 100.0]);
        s.db.store(&Event::Arrived(p)).await.unwrap();
        assert_eq!(s.settle_once().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_look_reads_books_and_stores_the_gap() {
        let server = MockServer::start().await;
        let books = json!([book("a", "0.38", "0.40"), book("b", "0.50", "0.52")]);
        answer(&server, "POST", "/books", books).await;
        let s = scanner(&server).await;
        let mut engine = Engine::new(1, Vec::new());
        let set = sample_set("m", &[("a", 0), ("b", 1)]);
        s.look(&mut engine, vec![set]).await.unwrap();
        assert_eq!(engine.tokens().len(), 2);
        for e in engine.finish() {
            s.db.store(&e).await.unwrap();
        }
        assert!((s.db.gaps().await.unwrap()[0].profit - 5.0).abs() < 1e-9);
    }

    /// All loops together against a mocked exchange, in real time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lasting_gap_is_found_bought_and_settled() {
        let server = MockServer::start().await;
        let event = match_with_a_gap(now() - 3600);
        let events = json!({"events": [event]});
        answer(&server, "GET", "/events/keyset", events).await;
        let best = json!({"t1": {"BUY": "0.38", "SELL": "0.40"},
            "t2": {"BUY": "0.50", "SELL": "0.52"}});
        answer(&server, "POST", "/prices", best).await;
        let books = json!([book("t1", "0.38", "0.40"), book("t2", "0.50", "0.52")]);
        answer(&server, "POST", "/books", books).await;
        let open = json!([{"conditionId": "0x1", "acceptingOrders": true},
            {"conditionId": "0x2", "acceptingOrders": true}]);
        answer(&server, "GET", "/markets", open).await;
        let paid = json!({"data": [
            {"condition_id": "0x1", "status": "resolved", "payouts": [1_000_000, 0]},
            {"condition_id": "0x2", "status": "resolved", "payouts": [1_000_000, 0]}]});
        answer(&server, "GET", "/v2/resolutions", paid).await;

        let s = scanner(&server).await;
        let (games_tx, games) = watch::channel(Arc::default());
        let (stop_tx, stop) = watch::channel(false);
        let end = async {
            tokio::time::sleep(Duration::from_millis(9_500)).await;
            stop_tx.send(true).unwrap();
            Ok(())
        };
        tokio::try_join!(
            s.discover(games_tx, stop.clone()),
            s.watch(games, stop),
            end
        )
        .unwrap();

        let all = s.db.purchases().await.unwrap();
        assert_eq!(all.len(), 1, "{all:?}");
        let p = &all[0].purchase;
        assert_eq!(p.matched(), 50.0);
        assert!(p.sent - p.seen >= 5_000 && p.filled - p.sent >= 2_000);
        let gaps = s.db.gaps().await.unwrap();
        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].last - gaps[0].first >= 7_000);
        let blocks = s.db.blocks().await.unwrap();
        assert!(blocks[0].watched > 0.0 && blocks[0].games == 1);
        assert_eq!(s.settle_once().await.unwrap(), 0);
        let pnl = s.db.purchases().await.unwrap()[0].pnl().unwrap();
        assert!((pnl - 5.0).abs() < 1e-9, "{pnl}");
    }

    #[test]
    fn coverage_counts_at_most_ten_seconds_per_look() {
        let mut c = Coverage::default();
        c.looked(Duration::ZERO, 3);
        assert_eq!(c.seconds, 0.0);
        c.last = Instant::now().checked_sub(Duration::from_secs(2));
        c.looked(Duration::ZERO, 2);
        assert!((c.seconds - 2.0).abs() < 0.1);
        c.last = Instant::now().checked_sub(Duration::from_secs(300));
        c.looked(Duration::ZERO, 1);
        assert!((c.seconds - 12.0).abs() < 0.1);
        assert_eq!((c.looks, c.games), (3, 3));
    }
}
