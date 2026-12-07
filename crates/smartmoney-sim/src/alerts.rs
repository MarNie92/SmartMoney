//! Strategy "alerts" (ROADMAP Phase 5, pre-registered 2026-12-07 before
//! this file existed): follow every insider alert into the side the
//! alerting wallet bought, at most once per event.

use smartmoney_core::config::AlertsConfig;
use smartmoney_store::records::MarketRow;
use smartmoney_store::ScoredTrade;

/// The key a position is counted against. One alert per event, not per
/// market: 125 alerts covered only 51 events, one of them 22 times, so
/// counting per market would fill the sample with the same few
/// happenings and settled positions would not be independent.
pub fn event_key(s: &ScoredTrade) -> &str {
    match s.event_slug.as_deref() {
        Some(slug) if !slug.trim().is_empty() => slug,
        _ => &s.condition_id,
    }
}

/// Whether an alert should be followed, ignoring the order book and
/// positions already held. `Err` names the first rule that rejected it.
pub fn should_follow(
    s: &ScoredTrade,
    market: &MarketRow,
    cfg: &AlertsConfig,
    now: i64,
) -> Result<(), &'static str> {
    if !s.side.eq_ignore_ascii_case("buy") {
        return Err("not a buy");
    }
    if s.outcome_index.is_none() {
        return Err("unlabeled outcome");
    }
    if !(0.0..1.0).contains(&s.price) {
        return Err("price out of range");
    }
    let m = &market.market;
    if market.payouts.is_some() || m.closed {
        return Err("market already closed");
    }
    let Some(end) = m.end_date else {
        return Err("no end date");
    };
    if end <= now {
        return Err("already past its end date");
    }
    if end - s.timestamp > cfg.max_days_to_end * 86_400 {
        return Err("ends too late to settle inside the test");
    }
    // The trade is seen through a cache that refreshes about every five
    // minutes; anything older than that is not this alert any more.
    if now - s.timestamp > 1_800 {
        return Err("trigger too old");
    }
    Ok(())
}

/// Whether a fill at `fill_price` is still close enough to the price the
/// alerting wallet paid.
pub fn price_within_guard(fill_price: f64, trigger_price: f64, max_move_pct: f64) -> bool {
    if trigger_price <= 0.0 {
        return false;
    }
    fill_price <= trigger_price * (1.0 + max_move_pct / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartmoney_core::types::MarketCategory;
    use smartmoney_store::records::MarketRecord;

    const NOW: i64 = 1_800_000_000;

    fn scored(price: f64, event: Option<&str>) -> ScoredTrade {
        ScoredTrade {
            score_id: 1,
            trade_id: 1,
            total: 72.0,
            wallet_freshness: 25.0,
            price_asymmetry: 20.0,
            relative_size: 20.0,
            concentration: 0.0,
            market_type: 15.0,
            cluster_bonus: 0.0,
            details_json: "{}".into(),
            scored_at: NOW,
            proxy_wallet: "0xw".into(),
            condition_id: "0xc".into(),
            token_id: "t".into(),
            side: "BUY".into(),
            outcome: Some("Yes".into()),
            outcome_index: Some(0),
            size: 1000.0,
            price,
            usdc_value: 1000.0 * price,
            timestamp: NOW - 120,
            title: Some("Will X resign?".into()),
            slug: Some("will-x-resign".into()),
            event_slug: event.map(str::to_owned),
            category: Some("personnel".into()),
        }
    }

    fn market(end: i64, closed: bool) -> MarketRow {
        MarketRow {
            market: MarketRecord {
                condition_id: "0xc".into(),
                gamma_id: None,
                question: Some("Will X resign?".into()),
                slug: None,
                event_slug: None,
                category: MarketCategory::Personnel,
                gamma_category: None,
                tags: Vec::new(),
                volume_usd: None,
                volume_24h_usd: None,
                end_date: Some(end),
                closed,
                outcomes: vec!["Yes".into(), "No".into()],
                outcome_prices: Vec::new(),
                clob_token_ids: vec!["t".into(), "u".into()],
                neg_risk: None,
                resolution_status: None,
                raw_json: None,
                fetched_at: 0,
            },
            payouts: None,
            resolved_outcome_index: None,
            resolved_at: None,
        }
    }

    #[test]
    fn event_key_prefers_the_event_over_the_market() {
        assert_eq!(event_key(&scored(0.07, Some("some-event"))), "some-event");
        // Blank or missing slugs fall back to the market.
        assert_eq!(event_key(&scored(0.07, Some("  "))), "0xc");
        assert_eq!(event_key(&scored(0.07, None)), "0xc");
    }

    #[test]
    fn follows_the_registered_rule() {
        let cfg = AlertsConfig::default();
        let s = scored(0.07, Some("e"));
        let soon = NOW + 30 * 86_400;
        assert_eq!(should_follow(&s, &market(soon, false), &cfg, NOW), Ok(()));

        // Each rule rejects on its own.
        let mut sell = s.clone();
        sell.side = "SELL".into();
        assert_eq!(
            should_follow(&sell, &market(soon, false), &cfg, NOW),
            Err("not a buy")
        );
        let mut unlabeled = s.clone();
        unlabeled.outcome_index = None;
        assert_eq!(
            should_follow(&unlabeled, &market(soon, false), &cfg, NOW),
            Err("unlabeled outcome")
        );
        assert_eq!(
            should_follow(&s, &market(soon, true), &cfg, NOW),
            Err("market already closed")
        );
        assert_eq!(
            should_follow(&s, &market(NOW - 10, false), &cfg, NOW),
            Err("already past its end date")
        );
        assert_eq!(
            should_follow(&s, &market(NOW + 200 * 86_400, false), &cfg, NOW),
            Err("ends too late to settle inside the test")
        );
        let mut stale = s.clone();
        stale.timestamp = NOW - 3_600;
        assert_eq!(
            should_follow(&stale, &market(soon, false), &cfg, NOW),
            Err("trigger too old")
        );
        // Just inside the horizon is still followed.
        assert_eq!(
            should_follow(&s, &market(s.timestamp + 59 * 86_400, false), &cfg, NOW),
            Ok(())
        );
    }

    #[test]
    fn price_guard_allows_a_small_move_only() {
        // 20 % above 7c is 8.4c.
        assert!(price_within_guard(0.084, 0.07, 20.0));
        assert!(!price_within_guard(0.0841, 0.07, 20.0));
        assert!(
            price_within_guard(0.065, 0.07, 20.0),
            "a better fill is fine"
        );
        assert!(!price_within_guard(0.07, 0.0, 20.0), "no trigger price");
    }
}
