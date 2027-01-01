//! Read-only client for Kalshi's public market data (no account, no key).
//! Shapes verified against live responses on 2027-01-01.

use crate::engine::mirror;
use crate::matching::{KalshiGame, KalshiMarket};
use anyhow::{bail, Context};
use serde_json::Value;
use smartmoney_collector::api::parse_datetime;
use smartmoney_collector::ratelimit::{Backoff, RateLimiter};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub const BASE_URL: &str = "https://api.elections.kalshi.com/trade-api/v2";
/// The batch order book endpoint takes at most 100 tickers.
pub const BOOK_BATCH: usize = 100;
const MAX_ATTEMPTS: u32 = 5;

/// Asks of both sides of one market, cheapest first. Kalshi lists bids
/// only; a YES bid at 7c is a NO ask at 93c.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KalshiBook {
    pub yes_asks: Vec<(f64, f64)>,
    pub no_asks: Vec<(f64, f64)>,
}

pub struct KalshiClient {
    http: reqwest::Client,
    base: String,
    limiter: RateLimiter,
    backoff: Backoff,
    throttled: AtomicU64,
}

/// A match announced by Kalshi, before its markets are known.
#[derive(Debug, Clone, PartialEq)]
pub struct Milestone {
    pub event: String,
    pub title: String,
    pub start: i64,
    pub kind: String,
    pub league: String,
    pub women: bool,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn series_of(event: &str) -> &str {
    event.split('-').next().unwrap_or(event)
}

/// Winner markets only; simulated e-sports versions of real teams
/// ("eSoccer") are not the real match.
pub fn parse_milestone(v: &Value) -> Option<Milestone> {
    let details = v.get("details")?;
    let league = match text(details, "league") {
        l if l.is_empty() => text(details, "tour"),
        l => l,
    };
    if ["eSoccer", "eBasketball", "eFootball", "eHockey"].contains(&league.as_str()) {
        return None;
    }
    let winner = |e: &str| {
        let s = series_of(e);
        s.ends_with("GAME") || s.ends_with("MATCH") || s.ends_with("FIGHT")
    };
    let event = Some(text(details, "main_game_event_ticker"))
        .filter(|e| winner(e))
        .or_else(|| {
            v.get("primary_event_tickers")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .find(|e| winner(e))
                .map(str::to_owned)
        })?;
    let title = text(v, "title");
    let hint = format!("{league} {title}").to_lowercase();
    let women = details.get("gender").and_then(Value::as_str) == Some("women")
        || hint.contains("(w)")
        || hint.contains("women")
        || league == "NCAAWB"
        || league == "WNBA";
    Some(Milestone {
        title,
        start: parse_datetime(&text(v, "start_date"))?,
        kind: text(v, "type"),
        league,
        women,
        event,
    })
}

/// Combine a milestone with the markets of its event.
pub fn build_game(m: &Milestone, markets: &[Value]) -> Option<KalshiGame> {
    let mut teams = Vec::new();
    let mut tie = None;
    for v in markets {
        if text(v, "event_ticker") != m.event {
            continue;
        }
        let market = KalshiMarket {
            ticker: text(v, "ticker"),
            label: text(v, "yes_sub_title"),
            fee_multiplier: 1.0,
            rules: format!(
                "{} {}",
                text(v, "rules_primary"),
                text(v, "rules_secondary")
            ),
        };
        if ["tie", "draw"].contains(&market.label.to_lowercase().as_str()) {
            tie = Some(market);
        } else {
            teams.push(market);
        }
    }
    (teams.len() == 2).then(|| KalshiGame {
        event: m.event.clone(),
        title: m.title.clone(),
        start: m.start,
        kind: m.kind.clone(),
        league: m.league.clone(),
        women: m.women,
        teams,
        tie,
    })
}

/// `[["0.0100","62570.53"], ...]`, sorted ascending by the API.
fn bids(v: Option<&Value>) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = v
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let n = |i: usize| l.get(i)?.as_str()?.parse::<f64>().ok();
            Some((n(0)?, n(1)?))
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out
}

pub fn parse_book(v: &Value) -> KalshiBook {
    let b = v.get("orderbook_fp");
    KalshiBook {
        yes_asks: mirror(&bids(b.and_then(|b| b.get("no_dollars")))),
        no_asks: mirror(&bids(b.and_then(|b| b.get("yes_dollars")))),
    }
}

/// What one YES share paid, once Kalshi has finalized the market. Also
/// covers "fair price" settlements between 0 and 1.
pub fn parse_settlement(market: &Value) -> Option<f64> {
    let status = text(market, "status");
    if !["finalized", "settled"].contains(&status.as_str()) {
        return None;
    }
    text(market, "settlement_value_dollars")
        .parse()
        .ok()
        .filter(|v| (0.0..=1.0).contains(v))
}

impl KalshiClient {
    /// `per_10s` is our own pace; Kalshi publishes no limit for requests
    /// without an account.
    pub fn new(base: &str, per_10s: u32) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent(concat!("smartmoney/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(15))
                .gzip(true)
                .build()?,
            base: base.trim_end_matches('/').to_owned(),
            limiter: RateLimiter::new(per_10s, Duration::from_secs(10)),
            backoff: Backoff {
                initial: Duration::from_millis(700),
                max: Duration::from_secs(20),
            },
            throttled: AtomicU64::new(0),
        })
    }

    /// Number of 429 answers so far.
    pub fn throttled(&self) -> u64 {
        self.throttled.load(Ordering::Relaxed)
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> anyhow::Result<Value> {
        let url = format!("{}{path}", self.base);
        let mut attempt = 0;
        loop {
            self.limiter.acquire().await;
            let problem = match self.http.get(&url).query(query).send().await {
                Ok(r) if r.status().is_success() => {
                    return r.json().await.with_context(|| format!("parsing {path}"));
                }
                Ok(r) => {
                    let status = r.status();
                    if status.as_u16() == 429 {
                        self.throttled.fetch_add(1, Ordering::Relaxed);
                        self.limiter.pause_for(self.backoff.delay(attempt));
                    } else if !status.is_server_error() {
                        let body = r.text().await.unwrap_or_default();
                        let body: String = body.chars().take(200).collect();
                        bail!("kalshi {path} returned {status}: {body}");
                    }
                    status.to_string()
                }
                Err(e) => e.to_string(),
            };
            attempt += 1;
            if attempt >= MAX_ATTEMPTS {
                bail!("kalshi {path} failed {attempt} times: {problem}");
            }
            tokio::time::sleep(self.backoff.delay(attempt - 1)).await;
        }
    }

    /// Matches starting between two timestamps.
    pub async fn milestones(&self, from: i64, to: i64) -> anyhow::Result<Vec<Milestone>> {
        let start = chrono::DateTime::from_timestamp(from, 0)
            .context("bad timestamp")?
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..20 {
            let mut query = vec![
                ("limit", "500".to_owned()),
                ("category", "Sports".to_owned()),
                ("minimum_start_date", start.clone()),
            ];
            if !cursor.is_empty() {
                query.push(("cursor", cursor.clone()));
            }
            let page = self.get("/milestones", &query).await?;
            let rows = page
                .get("milestones")
                .and_then(Value::as_array)
                .context("no milestones field")?;
            // Sorted by start date, so the first late one ends the walk.
            let last = rows
                .last()
                .and_then(|v| parse_datetime(&text(v, "start_date")))
                .unwrap_or(i64::MAX);
            out.extend(
                rows.iter()
                    .filter_map(parse_milestone)
                    .filter(|m| m.start <= to),
            );
            cursor = text(&page, "cursor");
            if cursor.is_empty() || last > to {
                break;
            }
        }
        let mut seen = HashSet::new();
        out.retain(|m| seen.insert(m.event.clone()));
        Ok(out)
    }

    async fn series_markets(&self, series: &str) -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..5 {
            let mut query = vec![
                ("limit", "1000".to_owned()),
                ("status", "open".to_owned()),
                ("series_ticker", series.to_owned()),
            ];
            if !cursor.is_empty() {
                query.push(("cursor", cursor.clone()));
            }
            let page = self.get("/markets", &query).await?;
            out.extend(
                page.get("markets")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = text(&page, "cursor");
            if cursor.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// Fee multiplier of every sports series.
    async fn fee_multipliers(&self) -> anyhow::Result<HashMap<String, f64>> {
        let page = self
            .get("/series", &[("category", "Sports".to_owned())])
            .await?;
        Ok(page
            .get("series")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| Some((text(s, "ticker"), s.get("fee_multiplier")?.as_f64()?)))
            .collect())
    }

    /// Open matches with their markets. A failing series is skipped.
    pub async fn games(&self, from: i64, to: i64) -> anyhow::Result<Vec<KalshiGame>> {
        let milestones = self.milestones(from, to).await?;
        let fees = self.fee_multipliers().await?;
        let mut series: Vec<&str> = milestones.iter().map(|m| series_of(&m.event)).collect();
        series.sort_unstable();
        series.dedup();
        let mut out = Vec::new();
        for s in series {
            let markets = match self.series_markets(s).await {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(series = s, error = %e, "skipping Kalshi series");
                    continue;
                }
            };
            for m in milestones.iter().filter(|m| series_of(&m.event) == s) {
                if let Some(mut game) = build_game(m, &markets) {
                    // Unknown multipliers keep the full fee.
                    let fee = fees.get(s).copied().unwrap_or(1.0);
                    for k in game.teams.iter_mut().chain(game.tie.as_mut()) {
                        k.fee_multiplier = fee;
                    }
                    out.push(game);
                }
            }
        }
        Ok(out)
    }

    /// Order books of up to 100 markets.
    pub async fn books(&self, tickers: &[String]) -> anyhow::Result<HashMap<String, KalshiBook>> {
        let query: Vec<(&str, String)> = tickers.iter().map(|t| ("tickers", t.clone())).collect();
        let page = self.get("/markets/orderbooks", &query).await?;
        Ok(page
            .get("orderbooks")
            .and_then(Value::as_array)
            .context("no orderbooks field")?
            .iter()
            .map(|b| (text(b, "ticker"), parse_book(b)))
            .collect())
    }

    pub async fn settlement(&self, ticker: &str) -> anyhow::Result<Option<f64>> {
        let v = self.get(&format!("/markets/{ticker}"), &[]).await?;
        Ok(v.get("market").and_then(parse_settlement))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn book_bids_become_asks_of_the_other_side() {
        let b = parse_book(&json!({"ticker": "T", "orderbook_fp": {
            "yes_dollars": [["0.0100", "5.00"], ["0.5200", "30.00"]],
            "no_dollars": [["0.4500", "7.00"], ["0.4700", "0.00"]]}}));
        assert!((b.no_asks[0].0 - 0.48).abs() < 1e-12);
        assert_eq!(b.no_asks[0].1, 30.0);
        assert_eq!(b.no_asks.len(), 2);
        // The empty level is not liquidity.
        assert_eq!(b.yes_asks.len(), 1);
        assert!((b.yes_asks[0].0 - 0.55).abs() < 1e-12);
    }

    #[test]
    fn milestones_keep_winner_markets_of_real_matches() {
        let m = |league: &str, event: &str| {
            json!({"title": "A at B", "type": "basketball_game", "start_date": "2027-01-01T18:00:00Z",
                "details": {"league": league}, "primary_event_tickers": ["KXXSPREAD-1", event]})
        };
        let w = parse_milestone(&m("NCAAWB", "KXNCAAWBGAME-1")).unwrap();
        assert!(w.women);
        assert_eq!(w.event, "KXNCAAWBGAME-1");
        assert!(parse_milestone(&m("eSoccer", "KXESOCCERGAME-1")).is_none());
        assert!(parse_milestone(&m("NBA", "KXNBATOTAL-1")).is_none());
    }

    #[test]
    fn settlement_needs_a_final_status() {
        let m = |s: &str, v: &str| json!({"status": s, "settlement_value_dollars": v});
        assert_eq!(parse_settlement(&m("finalized", "1.0000")), Some(1.0));
        assert_eq!(parse_settlement(&m("finalized", "0.4300")), Some(0.43));
        assert_eq!(parse_settlement(&m("determined", "1.0000")), None);
        assert_eq!(parse_settlement(&json!({"status": "active"})), None);
    }

    #[tokio::test]
    async fn throttling_is_retried_and_counted() {
        let server = MockServer::start().await;
        Mock::given(path("/markets/T"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/markets/T"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"market":
                {"status": "finalized", "settlement_value_dollars": "0.0000"}})))
            .mount(&server)
            .await;
        let client = KalshiClient::new(&server.uri(), 1000).unwrap();
        assert_eq!(client.settlement("T").await.unwrap(), Some(0.0));
        assert_eq!(client.throttled(), 1);
    }
}
