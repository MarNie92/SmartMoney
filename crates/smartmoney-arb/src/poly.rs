//! Match winner markets from Polymarket's Gamma API.

use crate::matching::{PolyGame, PolyOutcome};
use serde_json::Value;
use smartmoney_collector::api::{parse_datetime, published_fee_rate};
use smartmoney_collector::PolymarketClient;
use std::collections::BTreeMap;

/// Sports rate, used when a market publishes none.
const DEFAULT_FEE: f64 = 0.05;

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Gamma wraps lists in strings.
fn list(v: &Value, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_default(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Group moneyline markets into matches. Two shapes exist: one market with
/// both teams as outcomes, or three Yes/No markets (team, team, draw).
pub fn parse_games(markets: &[Value]) -> Vec<PolyGame> {
    let mut events: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for m in markets {
        let open = m.get("closed").and_then(Value::as_bool) != Some(true);
        if open && text(m, "sportsMarketType") == "moneyline" {
            if let Some(e) = m.get("events").and_then(|e| e.get(0)) {
                events.entry(text(e, "slug")).or_default().push(m);
            }
        }
    }
    events
        .into_iter()
        .filter_map(|(slug, ms)| parse_game(slug, &ms))
        .collect()
}

fn parse_game(slug: String, markets: &[&Value]) -> Option<PolyGame> {
    let first = *markets.first()?;
    let start = parse_datetime(&text(first, "gameStartTime"))?;
    let title = text(first.get("events")?.get(0)?, "title");
    let outcome = |m: &Value, label: String, yes: usize| -> Option<PolyOutcome> {
        let tokens = list(m, "clobTokenIds");
        (tokens.len() == 2).then(|| PolyOutcome {
            label,
            condition_id: text(m, "conditionId"),
            yes_token: tokens[yes].clone(),
            yes_index: yes,
            no_token: tokens[1 - yes].clone(),
            fee_rate: published_fee_rate(m).unwrap_or(DEFAULT_FEE),
        })
    };
    let names = list(first, "outcomes");
    let (mut teams, mut draw) = (Vec::new(), None);
    if markets.len() == 1 && names.len() == 2 && names[0] != "Yes" {
        teams.push(outcome(first, names[0].clone(), 0)?);
        teams.push(outcome(first, names[1].clone(), 1)?);
    } else if markets.len() == 3 {
        for m in markets {
            if list(m, "outcomes") != ["Yes", "No"] {
                return None;
            }
            let label = text(m, "groupItemTitle");
            if label.starts_with("Draw") {
                draw = Some(outcome(m, label, 0)?);
            } else {
                teams.push(outcome(m, label, 0)?);
            }
        }
        draw.as_ref()?;
    }
    (teams.len() == 2).then(|| PolyGame {
        slug,
        title,
        start,
        teams,
        draw,
        rules: text(first, "description"),
    })
}

/// Open matches whose end date lies between two timestamps.
pub async fn games(
    client: &PolymarketClient,
    gamma_url: &str,
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<PolyGame>> {
    let iso = |t: i64| {
        chrono::DateTime::from_timestamp(t, 0)
            .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default()
    };
    let url = format!("{}/markets/keyset", gamma_url.trim_end_matches('/'));
    let mut markets = Vec::new();
    let mut cursor = String::new();
    for _ in 0..40 {
        let mut query = vec![
            ("closed", "false".to_owned()),
            ("limit", "100".to_owned()),
            ("sports_market_types", "moneyline".to_owned()),
            ("end_date_min", iso(from)),
            ("end_date_max", iso(to)),
        ];
        if !cursor.is_empty() {
            query.push(("after_cursor", cursor.clone()));
        }
        let page = client.get_json(&url, &query).await?;
        let rows = page.get("markets").and_then(Value::as_array);
        markets.extend(rows.into_iter().flatten().cloned());
        cursor = text(&page, "next_cursor");
        if cursor.is_empty() {
            break;
        }
    }
    Ok(parse_games(&markets)
        .into_iter()
        .filter(|g| g.start >= from && g.start <= to)
        .collect())
}

/// What one share of each outcome paid, once the market is closed.
/// Cancelled matches settle at a fair price, so any split is accepted.
pub fn parse_payouts(closed: bool, prices: &[String]) -> Option<Vec<f64>> {
    let p: Vec<f64> = prices.iter().filter_map(|s| s.parse().ok()).collect();
    (closed && p.len() == 2 && (p[0] + p[1] - 1.0).abs() < 1e-6).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn market(slug: &str, outcomes: &str, group: &str) -> Value {
        json!({"conditionId": format!("0x{group}"), "outcomes": outcomes,
            "clobTokenIds": "[\"1\", \"2\"]", "groupItemTitle": group, "closed": false,
            "sportsMarketType": "moneyline", "gameStartTime": "2027-01-01 20:00:00+00",
            "feesEnabled": true, "feeSchedule": {"rate": 0.03},
            "events": [{"slug": slug, "title": "A vs. B"}]})
    }

    #[test]
    fn two_way_market_offers_both_tokens() {
        let g = parse_games(&[market("nba-a-b", "[\"Spurs\", \"Wizards\"]", "")]);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].teams[1].yes_token, "2");
        assert_eq!(g[0].teams[1].no_token, "1");
        assert_eq!(g[0].teams[1].yes_index, 1);
        assert_eq!(g[0].teams[0].fee_rate, 0.03);
        assert!(g[0].draw.is_none());
    }

    #[test]
    fn three_way_market_needs_its_draw() {
        let m = |t: &str| market("epl-a-b", "[\"Yes\", \"No\"]", t);
        let g = parse_games(&[m("Leeds"), m("Draw (Leeds vs. Everton)"), m("Everton")]);
        assert_eq!(g[0].teams.len(), 2);
        assert!(g[0].draw.is_some());
        assert!(parse_games(&[m("Leeds"), m("Everton")]).is_empty());
        assert!(parse_games(&[m("Leeds"), m("Everton"), m("Third")]).is_empty());
    }

    #[test]
    fn payouts_wait_for_the_close_and_allow_fair_prices() {
        let p = |a: &str, b: &str| vec![a.to_owned(), b.to_owned()];
        assert_eq!(parse_payouts(true, &p("1", "0")), Some(vec![1.0, 0.0]));
        assert_eq!(
            parse_payouts(true, &p("0.43", "0.57")),
            Some(vec![0.43, 0.57])
        );
        assert_eq!(parse_payouts(false, &p("1", "0")), None);
        assert_eq!(parse_payouts(true, &p("0", "0")), None);
    }
}
