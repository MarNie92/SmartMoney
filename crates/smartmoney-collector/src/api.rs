//! Polymarket API response models and parsers.
//!
//! Verified against live responses on 2026-11-08. Deviations from the docs:
//! - CLOB `/book` levels are sorted with the best price *last* (bids
//!   ascending, asks descending) and `timestamp` is in milliseconds; we
//!   normalize to best-first ourselves.
//! - CLOB `/midpoint` returns `{"mid": "..."}` (docs: `mid_price`).
//! - Gamma `outcomes`, `outcomePrices`, `clobTokenIds` are JSON arrays
//!   encoded as strings; `category` is empty, tags need `include_tag=true`.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::de::{self, Deserializer};
use serde::Deserialize;
use smartmoney_core::{classify_market, Side};
use smartmoney_store::{BookSnapshot, MarketRecord, NewTrade, PositionRecord, Resolution};

/// Cursor-paginated Data API v2 response.
#[derive(Debug, Clone, Deserialize)]
pub struct Page<T> {
    pub data: Vec<T>,
    #[serde(default)]
    pub pagination: Option<Pagination>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pagination {
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

impl<T> Page<T> {
    /// Cursor for the next page, if there is one.
    pub fn next_cursor(&self) -> Option<&str> {
        self.pagination
            .as_ref()
            .filter(|p| p.has_more)
            .and_then(|p| p.next_cursor.as_deref())
            .filter(|c| !c.is_empty())
    }
}

/// `/v2/trades` row.
#[derive(Debug, Clone, Deserialize)]
pub struct DataTrade {
    pub proxy_wallet: String,
    pub side: String,
    pub token_id: String,
    pub condition_id: String,
    pub size: f64,
    pub price: f64,
    pub timestamp: i64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub event_slug: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub outcome_index: Option<i64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pseudonym: Option<String>,
    pub transaction_hash: String,
}

/// `outcome_index` value the API uses for "unlabeled".
const UNLABELED_OUTCOME: i64 = 999;

impl DataTrade {
    pub fn usdc_value(&self) -> f64 {
        self.size * self.price
    }

    pub fn into_new_trade(self, raw_json: Option<String>) -> Result<NewTrade, String> {
        let side: Side = self.side.parse()?;
        Ok(NewTrade {
            transaction_hash: self.transaction_hash,
            proxy_wallet: self.proxy_wallet.to_lowercase(),
            condition_id: self.condition_id,
            token_id: self.token_id,
            side,
            outcome: non_empty(self.outcome),
            outcome_index: self.outcome_index.filter(|i| *i != UNLABELED_OUTCOME),
            size: self.size,
            price: self.price,
            timestamp: self.timestamp,
            title: non_empty(self.title),
            slug: non_empty(self.slug),
            event_slug: non_empty(self.event_slug),
            raw_json,
        })
    }
}

/// `/v2/user-stats` response.
#[derive(Debug, Clone, Deserialize)]
pub struct UserStatsResponse {
    pub data: Option<UserStats>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserStats {
    pub proxy_wallet: String,
    /// Distinct markets traded.
    #[serde(default)]
    pub trades: Option<i64>,
    #[serde(default)]
    pub join_date: Option<i64>,
    #[serde(default)]
    pub all_time_pnl: Option<serde_json::Value>,
}

impl UserStats {
    /// Number of fills across all markets (`all_time_pnl.trade_count`).
    pub fn trade_count(&self) -> Option<i64> {
        self.all_time_pnl.as_ref()?.get("trade_count")?.as_i64()
    }
}

/// `/v2/activity` row (only the fields we use).
#[derive(Debug, Clone, Deserialize)]
pub struct Activity {
    pub timestamp: i64,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pseudonym: Option<String>,
}

/// `/v2/positions` row (only the fields we use).
#[derive(Debug, Clone, Deserialize)]
pub struct Position {
    pub token_id: String,
    pub condition_id: String,
    #[serde(default)]
    pub current_size: Option<f64>,
    #[serde(default)]
    pub current_value: Option<f64>,
    #[serde(default)]
    pub total_cost_usdc: Option<f64>,
}

impl From<Position> for PositionRecord {
    fn from(p: Position) -> Self {
        PositionRecord {
            token_id: p.token_id,
            condition_id: p.condition_id,
            current_size: p.current_size,
            current_value: p.current_value,
            total_cost: p.total_cost_usdc,
        }
    }
}

/// `/v2/resolutions` row.
#[derive(Debug, Clone, Deserialize)]
pub struct ResolutionRow {
    #[serde(default)]
    pub condition_id: Option<String>,
    pub status: String,
    /// Micro-USDC per share for each outcome.
    #[serde(default)]
    pub payouts: Option<Vec<i64>>,
    #[serde(default)]
    pub resolved_at: Option<String>,
}

const MICRO_USDC: f64 = 1_000_000.0;

impl ResolutionRow {
    /// Converted resolution, only if the market is fully resolved with payouts.
    pub fn to_resolution(&self) -> Option<Resolution> {
        if self.status != "resolved" {
            return None;
        }
        let payouts = self.payouts.as_ref().filter(|p| !p.is_empty())?;
        Some(Resolution {
            status: self.status.clone(),
            payouts: payouts.iter().map(|p| *p as f64 / MICRO_USDC).collect(),
            resolved_at: self.resolved_at.as_deref().and_then(parse_datetime),
        })
    }
}

/// Final payouts implied by Gamma's own prices of a resolved market.
///
/// `/v2/resolutions` frequently reports `status: "resolved"` without a
/// `payouts` array (UMA question rows carry only an undocumented price),
/// so this is the fallback: once Gamma also calls the market resolved and
/// closed and its outcome prices are exactly 0, 0.5 or 1 and sum to one,
/// those prices are the payouts. The backtest has relied on this since
/// 2026-11-09 with zero mismatches in 76 markets that had both sources.
pub fn gamma_payouts(record: &MarketRecord) -> Option<Vec<f64>> {
    let resolved = record
        .resolution_status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("resolved"));
    let p = &record.outcome_prices;
    let exact = |v: f64| [0.0, 0.5, 1.0].iter().any(|x| (v - x).abs() < 1e-9);
    let sums_to_one = (p.iter().sum::<f64>() - 1.0).abs() < 1e-9;
    (resolved && record.closed && p.len() >= 2 && p.iter().all(|v| exact(*v)) && sums_to_one)
        .then(|| p.clone())
}

/// Gamma market.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GammaMarket {
    pub id: String,
    pub condition_id: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub tags: Vec<GammaTag>,
    #[serde(default)]
    pub volume_num: Option<f64>,
    #[serde(default)]
    pub volume24hr: Option<f64>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub closed: Option<bool>,
    #[serde(default, deserialize_with = "json_string_list")]
    pub outcomes: Vec<String>,
    #[serde(default, deserialize_with = "json_string_list")]
    pub outcome_prices: Vec<String>,
    #[serde(default, deserialize_with = "json_string_list")]
    pub clob_token_ids: Vec<String>,
    #[serde(default)]
    pub uma_resolution_status: Option<String>,
    #[serde(default)]
    pub neg_risk: Option<bool>,
    /// Kick-off / game start (sports markets), e.g. "2026-11-08 18:30:00+00".
    #[serde(default)]
    pub game_start_time: Option<String>,
    /// Sports market type (e.g. "moneyline", "spreads").
    #[serde(default)]
    pub sports_market_type: Option<String>,
    /// Short label of the market inside a multi-market event (e.g. "58-59°F").
    #[serde(default)]
    pub group_item_title: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub events: Vec<GammaEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GammaTag {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GammaEvent {
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub tags: Vec<GammaTag>,
}

/// Gamma event from `/events` with its nested markets. Nested markets carry
/// no tags; the event's tags are attached to each market.
#[derive(Debug, Clone)]
pub struct GammaEventWithMarkets {
    /// Gamma event id (used by `/v2/trades?event_id=`).
    pub id: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub resolution_source: Option<String>,
    pub slug: Option<String>,
    pub tags: Vec<GammaTag>,
    pub end_date: Option<String>,
    /// Markets that parsed; malformed ones are skipped.
    pub markets: Vec<GammaMarket>,
}

impl GammaEventWithMarkets {
    pub fn from_value(v: &serde_json::Value) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(default)]
            id: Option<serde_json::Value>,
            #[serde(default)]
            title: Option<String>,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            resolution_source: Option<String>,
            #[serde(default)]
            slug: Option<String>,
            #[serde(default, deserialize_with = "null_as_default")]
            tags: Vec<GammaTag>,
            #[serde(default)]
            end_date: Option<String>,
            #[serde(default, deserialize_with = "null_as_default")]
            markets: Vec<serde_json::Value>,
        }
        let raw = Raw::deserialize(v)?;
        let markets = raw
            .markets
            .iter()
            .filter_map(|m| GammaMarket::deserialize(m).ok())
            .map(|mut m| {
                if m.events.is_empty() {
                    m.events.push(GammaEvent {
                        slug: raw.slug.clone(),
                        tags: raw.tags.clone(),
                    });
                }
                m
            })
            .collect();
        Ok(Self {
            id: raw.id.and_then(|v| match v {
                serde_json::Value::String(s) => Some(s),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            }),
            title: raw.title,
            description: raw.description,
            resolution_source: raw.resolution_source,
            slug: raw.slug,
            tags: raw.tags,
            end_date: raw.end_date,
            markets,
        })
    }
}

impl GammaMarket {
    pub fn tag_slugs(&self) -> Vec<String> {
        let mut slugs: Vec<String> = self
            .tags
            .iter()
            .chain(self.events.iter().flat_map(|e| e.tags.iter()))
            .filter_map(|t| t.slug.clone())
            .collect();
        slugs.sort();
        slugs.dedup();
        slugs
    }

    pub fn into_record(self, raw_json: Option<String>, fetched_at: i64) -> MarketRecord {
        let tags = self.tag_slugs();
        let question = non_empty(self.question);
        let category = classify_market(&tags, question.as_deref().unwrap_or_default());
        MarketRecord {
            condition_id: self.condition_id,
            gamma_id: Some(self.id),
            question,
            slug: non_empty(self.slug),
            event_slug: self.events.iter().find_map(|e| e.slug.clone()),
            category,
            gamma_category: non_empty(self.category),
            tags,
            volume_usd: self.volume_num,
            volume_24h_usd: self.volume24hr,
            end_date: self.end_date.as_deref().and_then(parse_datetime),
            closed: self.closed.unwrap_or(false),
            outcomes: self.outcomes,
            outcome_prices: self
                .outcome_prices
                .iter()
                .filter_map(|p| p.trim().parse().ok())
                .collect(),
            clob_token_ids: self.clob_token_ids,
            neg_risk: self.neg_risk,
            resolution_status: non_empty(self.uma_resolution_status),
            raw_json,
            fetched_at,
        }
    }
}

/// CLOB `/book` response.
#[derive(Debug, Clone, Deserialize)]
pub struct OrderBook {
    pub asset_id: String,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub bids: Vec<BookLevel>,
    #[serde(default)]
    pub asks: Vec<BookLevel>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BookLevel {
    pub price: String,
    pub size: String,
}

impl OrderBook {
    /// Normalize to best-first levels; drops unparsable or empty levels.
    pub fn to_snapshot(&self, taken_at: i64) -> BookSnapshot {
        let parse = |levels: &[BookLevel]| -> Vec<(f64, f64)> {
            levels
                .iter()
                .filter_map(|l| Some((l.price.parse().ok()?, l.size.parse().ok()?)))
                .filter(|(_, s): &(f64, f64)| *s > 0.0)
                .collect()
        };
        let mut bids = parse(&self.bids);
        let mut asks = parse(&self.asks);
        bids.sort_by(|a, b| b.0.total_cmp(&a.0));
        asks.sort_by(|a, b| a.0.total_cmp(&b.0));
        BookSnapshot {
            token_id: self.asset_id.clone(),
            taken_at,
            bids,
            asks,
        }
    }
}

/// CLOB `/prices` entry of one token, asked for both sides. The values are
/// documented as numbers but arrive as strings.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct BestPrices {
    /// Best bid, 0 without one.
    #[serde(rename = "BUY", default, deserialize_with = "number")]
    pub bid: f64,
    /// Best ask, 1 without one.
    #[serde(rename = "SELL", default = "one", deserialize_with = "number")]
    pub ask: f64,
}

fn one() -> f64 {
    1.0
}

/// CLOB `/midpoint` response.
#[derive(Debug, Clone, Deserialize)]
pub struct Midpoint {
    #[serde(alias = "mid_price")]
    pub mid: String,
}

/// One Data API `/v2/prices-history` row; `timestamp` is epoch seconds.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct PricePoint {
    pub timestamp: i64,
    pub price: f64,
}

/// One row of CLOB `/rewards/markets/multi` and `/rewards/markets/{id}`.
#[derive(Debug, Clone, Deserialize)]
pub struct RewardMarket {
    pub condition_id: String,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub event_slug: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rewards_config: Vec<RewardConfig>,
    /// Largest distance from the midpoint that still scores, in cents.
    #[serde(default, deserialize_with = "null_as_default")]
    pub rewards_max_spread: f64,
    /// Smallest order that scores, in shares.
    #[serde(default, deserialize_with = "null_as_default")]
    pub rewards_min_size: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub tokens: Vec<RewardToken>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RewardConfig {
    /// USD per day.
    pub rate_per_day: f64,
    /// ISO dates; the single-market endpoint also lists future rewards.
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RewardToken {
    pub token_id: String,
    #[serde(default)]
    pub outcome: String,
}

impl RewardMarket {
    /// Total USD per day of the rewards running on `date` (`YYYY-MM-DD`;
    /// ISO dates compare correctly as text).
    pub fn rate_on(&self, date: &str) -> f64 {
        self.rewards_config
            .iter()
            .filter(|c| c.start_date.as_deref().is_none_or(|d| d <= date))
            .filter(|c| c.end_date.as_deref().is_none_or(|d| d >= date))
            .map(|c| c.rate_per_day)
            .sum()
    }
}

/// Taker fee rate Polymarket publishes for this market (`feesEnabled`,
/// `feeSchedule.rate` in the raw Gamma object). `None` when the object
/// says nothing about fees. Rates changed in autumn 2026 and differ
/// within a category, so this beats `smartmoney_core::fees::fee_rate`.
pub fn published_fee_rate(gamma: &serde_json::Value) -> Option<f64> {
    if gamma.get("feesEnabled").and_then(|v| v.as_bool()) == Some(false) {
        return Some(0.0);
    }
    gamma
        .get("feeSchedule")?
        .get("rate")?
        .as_f64()
        .filter(|r| (0.0..=1.0).contains(r))
}

/// Fee rate of a stored market: the published one, else the category's.
pub fn market_fee_rate(record: &MarketRecord) -> f64 {
    record
        .raw_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .and_then(|raw| published_fee_rate(&raw))
        .unwrap_or_else(|| smartmoney_core::fees::fee_rate(record.category))
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.trim().is_empty())
}

fn number<'de, D>(d: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(f64),
        Text(String),
    }
    match Raw::deserialize(d)? {
        Raw::Number(n) => Ok(n),
        Raw::Text(s) => s.parse().map_err(serde::de::Error::custom),
    }
}

fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Accepts a JSON array, a string containing a JSON array, or null.
fn json_string_list<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(d)?;
    let array = match value {
        None | Some(serde_json::Value::Null) => return Ok(Vec::new()),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => return Ok(Vec::new()),
        Some(serde_json::Value::String(s)) => {
            serde_json::from_str::<Vec<serde_json::Value>>(&s).map_err(de::Error::custom)?
        }
        Some(serde_json::Value::Array(a)) => a,
        Some(other) => return Err(de::Error::custom(format!("expected list, got {other}"))),
    };
    Ok(array
        .into_iter()
        .map(|v| match v {
            serde_json::Value::String(s) => s,
            other => other.to_string(),
        })
        .collect())
}

/// Parse RFC 3339 and Gamma's "2026-11-08 16:36:53.76+00" style to epoch seconds.
pub fn parse_datetime(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    let normalized = {
        let t = s.replacen(' ', "T", 1);
        // "+00" -> "+00:00"
        match t.rfind(['+', '-']) {
            Some(i) if i > 10 && t.len() - i == 3 => format!("{t}:00"),
            _ => t,
        }
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.timestamp());
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Some(dt.and_utc().timestamp());
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartmoney_core::MarketCategory;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn parses_trades_page() {
        let page: Page<DataTrade> = serde_json::from_str(&fixture("trades.json")).unwrap();
        assert_eq!(page.data.len(), 2);
        assert!(page.next_cursor().is_some());
        let t = page.data[0].clone();
        assert_eq!(t.side, "BUY");
        assert_eq!(t.timestamp, 1794155770);
        assert!((t.usdc_value() - 5034.4322 * 0.9633658302).abs() < 1e-6);
        let nt = t.into_new_trade(None).unwrap();
        assert_eq!(nt.side, Side::Buy);
        assert_eq!(nt.outcome.as_deref(), Some("No"));
        assert_eq!(nt.outcome_index, Some(1));
    }

    #[test]
    fn last_page_has_no_cursor() {
        let page: Page<DataTrade> = serde_json::from_str(
            r#"{"data":[],"pagination":{"limit":2,"offset":0,"has_more":false,"next_cursor":null}}"#,
        )
        .unwrap();
        assert!(page.next_cursor().is_none());
    }

    #[test]
    fn unlabeled_outcome_and_bad_side() {
        let mut t: DataTrade = serde_json::from_str(
            r#"{"proxy_wallet":"0xAB","side":"SELL","token_id":"1","condition_id":"0xc",
                "size":1,"price":0.5,"timestamp":1,"outcome":"","outcome_index":999,
                "transaction_hash":"0xt"}"#,
        )
        .unwrap();
        let nt = t.clone().into_new_trade(None).unwrap();
        assert_eq!(nt.outcome_index, None);
        assert_eq!(nt.outcome, None);
        assert_eq!(nt.proxy_wallet, "0xab");
        t.side = "HOLD".into();
        assert!(t.into_new_trade(None).is_err());
    }

    #[test]
    fn parses_gamma_market() {
        let markets: Vec<GammaMarket> =
            serde_json::from_str(&fixture("gamma_markets.json")).unwrap();
        let m = markets.into_iter().next().unwrap();
        assert_eq!(m.outcomes, vec!["Yes", "No"]);
        assert_eq!(m.clob_token_ids.len(), 2);
        assert!(m.tag_slugs().contains(&"crypto-prices".to_string()) || !m.tags.is_empty());
        let r = m.into_record(None, 42);
        assert_eq!(r.category, MarketCategory::CryptoPrice);
        assert_eq!(r.outcome_prices.len(), 2);
        assert_eq!(r.end_date, Some(1794200400)); // 2026-11-09T05:00:00Z
        assert_eq!(
            r.event_slug.as_deref(),
            Some("what-price-will-bitcoin-hit-november-2-8-2026")
        );
        assert!(!r.closed);
    }

    #[test]
    fn event_markets_inherit_event_tags() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"id":77,"title":"Next CEO?","slug":"next-ceo","endDate":"2026-10-01T00:00:00Z",
                "tags":[{"slug":"business","label":"Business"}],
                "markets":[
                  {"id":"1","conditionId":"0xa","groupItemTitle":"Person A","question":"Will X be the next CEO?",
                   "outcomes":"[\"Yes\",\"No\"]","clobTokenIds":"[\"1\",\"2\"]","closed":true},
                  {"broken":true}
                ]}"#,
        )
        .unwrap();
        let e = GammaEventWithMarkets::from_value(&v).unwrap();
        assert_eq!(e.id.as_deref(), Some("77"), "numeric id becomes a string");
        assert_eq!(e.title.as_deref(), Some("Next CEO?"));
        assert_eq!(e.markets[0].group_item_title.as_deref(), Some("Person A"));
        assert_eq!(e.markets.len(), 1, "malformed market skipped");
        let m = e.markets[0].clone();
        assert_eq!(m.tag_slugs(), vec!["business".to_string()]);
        let r = m.into_record(None, 0);
        assert_eq!(r.event_slug.as_deref(), Some("next-ceo"));
        assert_eq!(r.category, MarketCategory::Personnel);
    }

    #[test]
    fn gamma_lists_accept_arrays_and_null() {
        let m: GammaMarket = serde_json::from_str(
            r#"{"id":"1","conditionId":"0xc","outcomes":["A","B"],"outcomePrices":null,
                "clobTokenIds":"","tags":null,"events":null}"#,
        )
        .unwrap();
        assert_eq!(m.outcomes, vec!["A", "B"]);
        assert!(m.outcome_prices.is_empty());
        assert!(m.clob_token_ids.is_empty());
        assert!(m.tags.is_empty());
    }

    #[test]
    fn parses_user_stats_and_activity() {
        let s: UserStatsResponse = serde_json::from_str(&fixture("user_stats.json")).unwrap();
        let s = s.data.unwrap();
        assert_eq!(s.trades, Some(777));
        assert_eq!(s.join_date, Some(1772823560));
        assert_eq!(s.trade_count(), Some(1137));

        let unknown: UserStatsResponse = serde_json::from_str(r#"{"data":null}"#).unwrap();
        assert!(unknown.data.is_none());

        let a: Page<Activity> = serde_json::from_str(&fixture("activity.json")).unwrap();
        assert_eq!(a.data[0].timestamp, 1772913587);
        assert_eq!(a.data[0].kind.as_deref(), Some("TRADE"));
    }

    #[test]
    fn parses_positions() {
        let p: Page<Position> = serde_json::from_str(&fixture("positions.json")).unwrap();
        let rec: PositionRecord = p.data[0].clone().into();
        assert_eq!(rec.current_value, Some(4978.0505));
        assert_eq!(rec.total_cost, Some(5016.38516));
    }

    #[test]
    fn parses_resolution() {
        let r: Page<ResolutionRow> = serde_json::from_str(&fixture("resolutions.json")).unwrap();
        let res = r.data[0].to_resolution().unwrap();
        assert_eq!(res.payouts, vec![0.0, 1.0]);
        assert_eq!(res.winning_outcome_index(), Some(1));
        assert_eq!(res.resolved_at, Some(1794155805)); // 2026-11-08T16:36:45Z

        let pending: ResolutionRow =
            serde_json::from_str(r#"{"status":"proposed","payouts":null}"#).unwrap();
        assert!(pending.to_resolution().is_none());
    }

    #[test]
    fn gamma_payouts_fill_in_for_missing_resolution_payouts() {
        use smartmoney_core::MarketCategory;
        let market = |status: &str, closed: bool, prices: Vec<f64>| MarketRecord {
            condition_id: "0xc".into(),
            gamma_id: None,
            question: None,
            slug: None,
            event_slug: None,
            category: MarketCategory::Other,
            gamma_category: None,
            tags: Vec::new(),
            volume_usd: None,
            volume_24h_usd: None,
            end_date: None,
            closed,
            outcomes: vec!["Yes".into(), "No".into()],
            outcome_prices: prices,
            clob_token_ids: Vec::new(),
            neg_risk: None,
            resolution_status: Some(status.into()),
            raw_json: None,
            fetched_at: 0,
        };
        // The live case: resolved and closed with final prices.
        assert_eq!(
            gamma_payouts(&market("resolved", true, vec![1.0, 0.0])),
            Some(vec![1.0, 0.0])
        );
        assert_eq!(
            gamma_payouts(&market("resolved", true, vec![0.5, 0.5])),
            Some(vec![0.5, 0.5])
        );
        // Anything short of a final state stays unresolved.
        assert_eq!(
            gamma_payouts(&market("resolved", false, vec![1.0, 0.0])),
            None
        );
        assert_eq!(gamma_payouts(&market("open", true, vec![1.0, 0.0])), None);
        assert_eq!(
            gamma_payouts(&market("resolved", true, vec![0.97, 0.03])),
            None
        );
        assert_eq!(
            gamma_payouts(&market("resolved", true, vec![1.0, 1.0])),
            None
        );
    }

    #[test]
    fn resolution_row_without_payouts_yields_nothing() {
        // What /v2/resolutions actually returns for many resolved markets.
        let row: ResolutionRow = serde_json::from_value(serde_json::json!({
            "condition_id": "0xc",
            "status": "resolved",
            "proposed_price": "0"
        }))
        .unwrap();
        assert_eq!(row.status, "resolved");
        assert!(
            row.to_resolution().is_none(),
            "no payouts array, so the Gamma fallback has to carry it"
        );
    }

    #[test]
    fn normalizes_order_book() {
        let b: OrderBook = serde_json::from_str(&fixture("book.json")).unwrap();
        let s = b.to_snapshot(7);
        assert_eq!(s.best_bid(), Some(0.94));
        assert_eq!(s.best_ask(), Some(0.96));
        assert_eq!(s.bids, vec![(0.94, 7513.0), (0.93, 1006.27), (0.92, 70.0)]);
        assert_eq!(s.asks.last(), Some(&(0.98, 12552.03)));
        assert_eq!(s.taken_at, 7);
    }

    #[test]
    fn parses_midpoint_and_history() {
        let m: Midpoint = serde_json::from_str(r#"{"mid":"0.95"}"#).unwrap();
        assert_eq!(m.mid, "0.95");
        let m: Midpoint = serde_json::from_str(r#"{"mid_price":"0.5"}"#).unwrap();
        assert_eq!(m.mid, "0.5");
        let h: Page<PricePoint> = serde_json::from_str(&fixture("prices_history.json")).unwrap();
        assert_eq!(h.data.len(), 3);
        assert_eq!(h.data[0].timestamp, 1798297200);
        assert_eq!(h.data[2].price, 0.535);
    }

    #[test]
    fn published_fees_beat_the_category_table() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        let on = v(r#"{"feesEnabled":true,"feeSchedule":{"exponent":1,"rate":0.01}}"#);
        assert_eq!(published_fee_rate(&on), Some(0.01));
        let off = v(r#"{"feesEnabled":false,"feeType":null}"#);
        assert_eq!(published_fee_rate(&off), Some(0.0));
        assert_eq!(published_fee_rate(&v("{}")), None);

        let markets: Vec<GammaMarket> =
            serde_json::from_str(&fixture("gamma_markets.json")).unwrap();
        let mut r = markets.into_iter().next().unwrap().into_record(None, 0);
        let table = smartmoney_core::fees::fee_rate(r.category);
        assert_eq!(market_fee_rate(&r), table);
        r.raw_json = Some(on.to_string());
        assert_eq!(market_fee_rate(&r), 0.01);
    }

    #[test]
    fn reward_rate_counts_only_running_rewards() {
        let m: RewardMarket = serde_json::from_value(serde_json::json!({
            "condition_id": "0x1", "rewards_max_spread": 3.5, "rewards_min_size": 50,
            "rewards_config": [
                {"rate_per_day": 200, "start_date": "2026-12-23", "end_date": "2500-12-31"},
                {"rate_per_day": 7, "start_date": "2026-12-01", "end_date": "2026-12-20"},
                {"rate_per_day": 9, "start_date": "2027-01-05", "end_date": "2500-12-31"}
            ],
            "tokens": [{"token_id": "y", "outcome": "Yes", "price": 0.1}]
        }))
        .unwrap();
        assert_eq!(m.rate_on("2026-12-27"), 200.0);
        assert_eq!(m.rate_on("2026-12-10"), 7.0);
    }

    #[test]
    fn parses_datetimes() {
        assert_eq!(parse_datetime("2026-11-09T05:00:00Z"), Some(1794200400));
        assert_eq!(
            parse_datetime("2026-11-08 16:36:53.761924+00"),
            Some(1794155813)
        );
        assert_eq!(parse_datetime("2026-11-09"), Some(1794182400));
        assert_eq!(parse_datetime("garbage"), None);
    }
}
