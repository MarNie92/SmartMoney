//! Sports markets from Gamma, grouped into games with their sets.

use crate::engine::{Leg, Set};
use crate::model::{sets, Context, Legs, NO_LEG};
use serde_json::Value;
use smartmoney_collector::api::{parse_datetime, published_fee_rate, BestPrices};
use smartmoney_collector::PolymarketClient;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Sports rate, used when a market publishes none.
const DEFAULT_FEE: f64 = 0.05;
/// Seconds the exchange may hold an order back. Our two seconds of travel
/// cover one; a longer hold would make the paper purchases too good.
const MAX_HOLD: f64 = 1.0;

/// A market with two outcomes. Only the book of outcome 0 is ever read: the
/// other one is its mirror image (a bid of 40c on Yes is an ask of 60c on No).
#[derive(Debug, Clone, PartialEq)]
pub struct Market {
    pub condition: String,
    pub token: String,
    pub kind: String,
    pub question: String,
    pub outcomes: [String; 2],
    pub line: f64,
    pub slug: String,
    pub group_title: String,
    pub fee_rate: f64,
    pub start: i64,
    /// Takes orders, without a long hold.
    pub accepting: bool,
    /// What one share of each outcome paid, once the market is closed.
    pub payout: Option<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub slug: String,
    pub title: String,
    pub markets: Vec<Market>,
}

/// One match with every set the model can prove.
#[derive(Debug, PartialEq)]
pub struct Game {
    pub key: String,
    pub title: String,
    pub start: i64,
    pub markets: Vec<Market>,
    /// Outcomes as `2 * market + outcome`; the third may be `NO_LEG`.
    pub sets: Vec<Legs>,
    /// Market types the model left out, with their number.
    pub unknown: BTreeMap<String, usize>,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Gamma wraps lists in strings.
fn pair(v: &Value, key: &str) -> Option<[String; 2]> {
    let items: Vec<String> = serde_json::from_str(v.get(key)?.as_str()?).ok()?;
    items.try_into().ok()
}

fn number(v: &Value, key: &str) -> Option<f64> {
    let v = v.get(key)?;
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

/// Final prices of a closed market. Cancelled matches settle at a fair
/// price, so any split is accepted.
pub fn payout(market: &Value) -> Option<[f64; 2]> {
    if market.get("closed").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let [a, b] = pair(market, "outcomePrices")?;
    let p = [a.parse::<f64>().ok()?, b.parse::<f64>().ok()?];
    ((p[0] + p[1] - 1.0).abs() < 1e-6).then_some(p)
}

fn parse_market(v: &Value) -> Option<Market> {
    let [token, _] = pair(v, "clobTokenIds")?;
    Some(Market {
        condition: text(v, "conditionId"),
        token,
        kind: v.get("sportsMarketType")?.as_str()?.to_owned(),
        question: text(v, "question"),
        outcomes: pair(v, "outcomes")?,
        line: number(v, "line").unwrap_or(0.0),
        slug: text(v, "slug"),
        group_title: text(v, "groupItemTitle"),
        fee_rate: published_fee_rate(v).unwrap_or(DEFAULT_FEE),
        start: parse_datetime(&text(v, "gameStartTime"))?,
        accepting: v.get("acceptingOrders").and_then(Value::as_bool) == Some(true)
            && number(v, "secondsDelay").unwrap_or(0.0) <= MAX_HOLD,
        payout: payout(v),
    })
}

pub fn parse_event(v: &Value) -> Event {
    let markets = v.get("markets").and_then(Value::as_array);
    Event {
        slug: text(v, "slug"),
        title: text(v, "title"),
        markets: markets
            .into_iter()
            .flatten()
            .filter_map(parse_market)
            .collect(),
    }
}

/// Event slug up to and including its date. One match is spread over several
/// events ("..-2027-01-01", "..-2027-01-01-more-markets").
fn match_key(slug: &str) -> Option<&str> {
    let is_date = |w: &[u8]| {
        w.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
    };
    let at = slug.as_bytes().windows(10).position(is_date)?;
    slug.get(..at + 10)
}

/// Sets are expensive to find and rarely change, so known ones are reused.
#[derive(Default)]
pub struct Library(HashMap<String, Arc<Game>>);

impl Library {
    /// Group events into games. `usable` decides which markets take part.
    pub fn games(&mut self, events: Vec<Event>, usable: fn(&Market) -> bool) -> Vec<Arc<Game>> {
        let mut by_match: BTreeMap<String, Vec<Event>> = BTreeMap::new();
        for e in events {
            if let Some(key) = match_key(&e.slug) {
                by_match.entry(key.to_owned()).or_default().push(e);
            }
        }
        let games: Vec<Arc<Game>> = by_match
            .into_iter()
            .filter_map(|(key, events)| {
                let (context, game) = prepare(key, events, usable)?;
                if let Some(old) = self.0.get(&game.key) {
                    if old.start == game.start && old.markets == game.markets {
                        return Some(old.clone());
                    }
                }
                Some(Arc::new(solve(&context, game)))
            })
            .collect();
        self.0 = games.iter().map(|g| (g.key.clone(), g.clone())).collect();
        games
    }
}

/// Collect the markets of a match that the model understands.
fn prepare(
    key: String,
    mut events: Vec<Event>,
    usable: fn(&Market) -> bool,
) -> Option<(Context, Game)> {
    // The main event carries the plain title and the official start.
    events.sort_by_key(|e| e.slug.len());
    let start = events.iter().flat_map(|e| &e.markets).next()?.start;
    let title = events[0].title.clone();
    let context = Context::new(&key, &title, events.iter().flat_map(|e| &e.markets))?;
    let mut unknown = BTreeMap::new();
    let mut markets = Vec::new();
    // Another start means another match, e.g. the second of a double header.
    for m in events.into_iter().flat_map(|e| e.markets) {
        if m.start != start || !usable(&m) {
            continue;
        }
        if context.classify(&m).is_some() {
            markets.push(m);
        } else {
            *unknown.entry(m.kind).or_insert(0) += 1;
        }
    }
    let game = Game {
        key,
        title: context.title(),
        start,
        markets,
        sets: Vec::new(),
        unknown,
    };
    Some((context, game))
}

fn solve(context: &Context, mut game: Game) -> Game {
    let bets = game
        .markets
        .iter()
        .filter_map(|m| context.classify(m))
        .collect::<Vec<_>>();
    game.sets = sets(&bets, context.draw_possible());
    game
}

/// Price of one share including the taker fee.
pub fn with_fee(price: f64, rate: f64) -> f64 {
    price + rate * price * (1.0 - price)
}

impl Game {
    /// Sets costing at most `limit` at the best prices, cheapest first.
    pub fn cheap(&self, prices: &HashMap<String, BestPrices>, limit: f64) -> Vec<usize> {
        let mut unit = Vec::with_capacity(2 * self.markets.len());
        for m in &self.markets {
            // Nothing is known about a market without prices.
            let (bid, ask) = prices.get(&m.token).map_or((0.0, 1.0), |p| (p.bid, p.ask));
            unit.push(with_fee(ask, m.fee_rate));
            unit.push(with_fee(1.0 - bid, m.fee_rate));
        }
        let cost = |legs: &Legs| -> f64 {
            legs.iter()
                .filter(|l| **l != NO_LEG)
                .map(|l| unit[*l as usize])
                .sum()
        };
        let mut found: Vec<(f64, usize)> = self.sets.iter().map(cost).zip(0..).collect();
        found.retain(|(c, _)| *c <= limit + 1e-9);
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found.into_iter().map(|(_, i)| i).collect()
    }

    /// The outcomes of one set, ready to trade.
    pub fn set(&self, index: usize) -> Set {
        let legs: Vec<Leg> = self.sets[index]
            .iter()
            .filter(|l| **l != NO_LEG)
            .map(|l| {
                let (m, outcome) = (&self.markets[*l as usize / 2], *l as usize % 2);
                Leg {
                    condition: m.condition.clone(),
                    token: m.token.clone(),
                    outcome,
                    rate: m.fee_rate,
                    label: format!("{}: {}", m.outcomes[outcome], m.question),
                }
            })
            .collect();
        let ids: Vec<String> = legs
            .iter()
            .map(|l| format!("{}:{}", l.condition, l.outcome))
            .collect();
        Set {
            id: ids.join("+"),
            game: self.key.clone(),
            title: self.title.clone(),
            start: self.start,
            legs,
        }
    }
}

fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

/// Sports events whose end date lies between two timestamps.
pub async fn events(
    client: &PolymarketClient,
    gamma_url: &str,
    (from, to): (i64, i64),
    closed: bool,
) -> anyhow::Result<Vec<Event>> {
    const MAX_PAGES: usize = 400;
    let url = format!("{}/events/keyset", gamma_url.trim_end_matches('/'));
    let mut events = Vec::new();
    let mut cursor = String::new();
    for _ in 0..MAX_PAGES {
        let mut query = vec![
            ("tag_slug", "sports".to_owned()),
            ("closed", closed.to_string()),
            ("limit", "50".to_owned()),
            ("end_date_min", iso(from)),
            ("end_date_max", iso(to)),
        ];
        if !cursor.is_empty() {
            query.push(("after_cursor", cursor));
        }
        let page = client.get_json(&url, &query).await?;
        let rows = page.get("events").and_then(Value::as_array);
        events.extend(rows.into_iter().flatten().map(parse_event));
        cursor = text(&page, "next_cursor");
        if cursor.is_empty() {
            return Ok(events);
        }
    }
    anyhow::bail!("more than {MAX_PAGES} pages of events")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A market as Gamma lists it.
    fn market(
        n: u32,
        kind: &str,
        question: &str,
        line: f64,
        outcomes: [&str; 2],
        start: i64,
    ) -> Value {
        json!({
            "conditionId": format!("0x{n}"),
            "clobTokenIds": format!("[\"t{n}\", \"u{n}\"]"),
            "sportsMarketType": kind,
            "question": question,
            "outcomes": format!("[\"{}\", \"{}\"]", outcomes[0], outcomes[1]),
            "outcomePrices": "[\"0.5\", \"0.5\"]",
            "line": line,
            "slug": format!("nba-sas-nyk-{n}"),
            "groupItemTitle": "",
            "gameStartTime": chrono::DateTime::from_timestamp(start, 0).unwrap().to_rfc3339(),
            "acceptingOrders": true,
            "secondsDelay": 1,
            "closed": false,
            "feesEnabled": true,
            "feeSchedule": {"rate": 0.0},
        })
    }

    /// Spurs win at 40c, Knicks win or lose by one at 50c.
    pub(crate) fn match_with_a_gap(start: i64) -> Value {
        json!({
            "slug": "nba-sas-nyk-2027-01-01",
            "title": "Spurs vs. Knicks",
            "markets": [
                market(1, "moneyline", "Spurs vs. Knicks", 0.0, ["Spurs", "Knicks"], start),
                market(2, "spreads", "Spread: Spurs (-1.5)", -1.5, ["Spurs", "Knicks"], start),
            ],
        })
    }

    fn games(events: &[Value]) -> Vec<Arc<Game>> {
        let events = events.iter().map(parse_event).collect();
        Library::default().games(events, |m| m.accepting)
    }

    fn quote(bid: f64, ask: f64) -> BestPrices {
        BestPrices { bid, ask }
    }

    #[test]
    fn gamma_events_become_games_with_sets() {
        let g = &games(&[match_with_a_gap(1_000_000)])[0];
        assert_eq!(
            (g.key.as_str(), g.start),
            ("nba-sas-nyk-2027-01-01", 1_000_000)
        );
        assert_eq!(g.markets.len(), 2);
        assert_eq!(g.markets[1].token, "t2");
        assert_eq!(g.markets[1].fee_rate, 0.0);
        // Spurs win, or the Knicks do not lose by two or more.
        assert_eq!(g.sets.len(), 1);
        let set = g.set(0);
        assert_eq!(
            set.name(),
            "Spurs: Spurs vs. Knicks + Knicks: Spread: Spurs (-1.5)"
        );
        assert_eq!((set.legs[0].outcome, set.legs[1].outcome), (0, 1));
        assert_eq!(set.id, "0x1:0+0x2:1");
    }

    #[test]
    fn unusable_markets_are_left_out() {
        for (key, value) in [
            ("acceptingOrders", json!(false)),
            ("secondsDelay", json!(3)),
            ("gameStartTime", json!("2027-01-02T00:00:00Z")),
        ] {
            let mut event = match_with_a_gap(1_000_000);
            event["markets"][1][key] = value;
            let g = &games(&[event])[0];
            assert_eq!((g.markets.len(), g.sets.len()), (1, 0), "{key}");
        }
    }

    #[test]
    fn several_events_of_one_match_belong_together() {
        let mut first = match_with_a_gap(1_000_000);
        let mut more = first.clone();
        first["markets"].as_array_mut().unwrap().truncate(1);
        more["markets"].as_array_mut().unwrap().remove(0);
        more["slug"] = json!("nba-sas-nyk-2027-01-01-more-markets");
        more["title"] = json!("Spurs vs. Knicks - More Markets");
        let all = games(&[more, first]);
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].markets.len(), all[0].sets.len()), (2, 1));
        assert_eq!(all[0].title, "Spurs vs. Knicks");
    }

    #[test]
    fn known_games_are_reused() {
        let events = || vec![parse_event(&match_with_a_gap(1_000_000))];
        let mut library = Library::default();
        let first = library.games(events(), |_| true).remove(0);
        let second = library.games(events(), |_| true).remove(0);
        assert!(Arc::ptr_eq(&first, &second));
        let mut moved = match_with_a_gap(2_000_000);
        moved["markets"][1]["acceptingOrders"] = json!(false);
        let third = library.games(vec![parse_event(&moved)], |_| true).remove(0);
        assert!(!Arc::ptr_eq(&first, &third));
    }

    #[test]
    fn cheap_sets_come_first_and_need_both_prices() {
        let g = &games(&[match_with_a_gap(1_000_000)])[0];
        // 40c + (1 - 50c) = 90c.
        let mut prices = HashMap::from([
            ("t1".to_owned(), quote(0.38, 0.40)),
            ("t2".to_owned(), quote(0.50, 0.52)),
        ]);
        assert_eq!(g.cheap(&prices, 0.98), [0]);
        assert_eq!(g.cheap(&prices, 0.89), [0usize; 0]);
        prices.remove("t2");
        assert!(g.cheap(&prices, 0.98).is_empty());
        // Three sets by hand: 1.10, 0.90 and 0.70.
        let by_hand = Game {
            key: String::new(),
            title: String::new(),
            start: 0,
            markets: g.markets.clone(),
            sets: vec![[0, 2, NO_LEG], [0, 3, NO_LEG], [0, 1, NO_LEG]],
            unknown: BTreeMap::new(),
        };
        let prices = HashMap::from([
            ("t1".to_owned(), quote(0.70, 0.40)),
            ("t2".to_owned(), quote(0.50, 0.70)),
        ]);
        assert_eq!(by_hand.cheap(&prices, 0.98), [2, 1]);
    }

    #[test]
    fn final_prices_count_only_when_closed() {
        let paid = |closed: bool, prices: &str| {
            payout(&json!({"closed": closed, "outcomePrices": prices}))
        };
        assert_eq!(paid(true, "[\"0.73\", \"0.27\"]"), Some([0.73, 0.27]));
        assert_eq!(paid(false, "[\"1\", \"0\"]"), None);
        assert_eq!(paid(true, "[\"0\", \"0\"]"), None);
    }
}
