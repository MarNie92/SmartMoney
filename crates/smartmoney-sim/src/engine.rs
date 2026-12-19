//! Fill planning against a best-first order book and equity math.

/// A planned taker buy: walk the asks until the stake is spent.
#[derive(Debug, Clone, PartialEq)]
pub struct FillPlan {
    pub shares: f64,
    /// Volume-weighted price without fees.
    pub avg_price: f64,
    /// Shares x price.
    pub notional_usd: f64,
    pub fee_usd: f64,
    /// Cash spent including fees.
    pub cost_usd: f64,
}

impl FillPlan {
    /// Share of the stake that the book could absorb.
    pub fn filled_fraction(&self, stake_usd: f64) -> f64 {
        if stake_usd <= 0.0 {
            return 0.0;
        }
        self.cost_usd / stake_usd
    }
}

/// Plan a taker buy of up to `stake_usd` (fees included) against asks in
/// best-first order. Fee per share: `rate x p x (1 - p)` at the level
/// price. Returns `None` when the book yields no shares.
pub fn plan_taker_buy(
    asks_best_first: &[(f64, f64)],
    stake_usd: f64,
    fee_rate: f64,
) -> Option<FillPlan> {
    let mut remaining = stake_usd;
    let (mut shares, mut notional, mut fee) = (0.0f64, 0.0f64, 0.0f64);
    for (price, size) in asks_best_first {
        let (p, sz) = (*price, *size);
        if !(0.0..=1.0).contains(&p) || sz <= 0.0 {
            continue;
        }
        let fee_per_share = fee_rate * p * (1.0 - p);
        let cost_per_share = p + fee_per_share;
        if cost_per_share <= 0.0 {
            continue;
        }
        let take = sz.min(remaining / cost_per_share);
        if take <= 1e-9 {
            break;
        }
        shares += take;
        notional += take * p;
        fee += take * fee_per_share;
        remaining -= take * cost_per_share;
        if remaining <= 0.01 {
            break;
        }
    }
    (shares > 1e-9).then(|| FillPlan {
        shares,
        avg_price: notional / shares,
        notional_usd: notional,
        fee_usd: fee,
        cost_usd: notional + fee,
    })
}

/// Why a book must not be filled against although it carries asks.
///
/// Found on 2026-12-19 in the live paper test: Polymarket's newer sports
/// sub-markets (team totals, half spreads) can hold a single resting sell
/// order in a near-worthless token and no bid at all. Walking those asks
/// "buys" the losing side at 97-98¢ and consumes the whole book, which is
/// not a price a taker would ever pay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookDefect {
    /// No bid at any price: nobody wants the token, so the asks are not a
    /// market price but a leftover order.
    NoBid,
    /// Best bid and best ask lie further apart than the allowed spread,
    /// so the ask carries no usable information about the true price.
    SpreadTooWide,
}

impl BookDefect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoBid => "no bid",
            Self::SpreadTooWide => "spread too wide",
        }
    }
}

/// Whether a two-sided sanity check rejects the book. Levels are
/// best-first, as `BookSnapshot` normalizes them. An empty ask side is not
/// reported here: the caller already skips it for lack of anything to buy.
pub fn book_defect(
    bids_best_first: &[(f64, f64)],
    asks_best_first: &[(f64, f64)],
    max_spread: f64,
) -> Option<BookDefect> {
    let &(best_ask, _) = asks_best_first.first()?;
    let Some(&(best_bid, _)) = bids_best_first.first() else {
        return Some(BookDefect::NoBid);
    };
    (best_ask - best_bid > max_spread).then_some(BookDefect::SpreadTooWide)
}

/// The outcome index a position pays out on: the index the trades API
/// supplied, else the token's place in the market's token list. Positions
/// whose index stayed unknown could never settle at all (the resolution
/// loop skipped them), which silently dropped them from the sample.
pub fn outcome_index_for(
    stored: Option<i64>,
    clob_token_ids: &[String],
    token_id: &str,
) -> Option<i64> {
    let derived = clob_token_ids
        .iter()
        .position(|t| t == token_id)
        .and_then(|i| i64::try_from(i).ok());
    match (stored, derived) {
        (Some(s), Some(d)) if s != d => {
            tracing::error!(
                stored = s,
                derived = d,
                token_id,
                "outcome index disagrees with the market's token list"
            );
            Some(s)
        }
        (Some(s), _) => Some(s),
        (None, d) => d,
    }
}

/// Account equity: cash plus marked open positions.
pub fn mark_equity(cash: f64, positions: &[(f64, f64)]) -> f64 {
    cash + positions
        .iter()
        .map(|(shares, mark)| shares * mark.clamp(0.0, 1.0))
        .sum::<f64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_price_guard_rejects_a_book_that_already_moved() {
        use crate::alerts::price_within_guard;
        // An alert on a 7c longshot. The wallet's own buy lifted the
        // book: the best ask is now 9c.
        let moved = plan_taker_buy(&[(0.09, 10_000.0)], 100.0, 0.04).unwrap();
        assert!(
            !price_within_guard(moved.avg_price, 0.07, 20.0),
            "9c is 29 % above 7c and must not be followed"
        );
        // A book that barely moved is still worth taking.
        let intact = plan_taker_buy(&[(0.075, 10_000.0)], 100.0, 0.04).unwrap();
        assert!(price_within_guard(intact.avg_price, 0.07, 20.0));
        // Walking a thin book can breach the guard even when the best
        // ask looks fine, because the average price is what we pay.
        let thin = plan_taker_buy(&[(0.07, 200.0), (0.12, 10_000.0)], 100.0, 0.04).unwrap();
        assert!(thin.avg_price > 0.084, "avg {}", thin.avg_price);
        assert!(!price_within_guard(thin.avg_price, 0.07, 20.0));
    }

    #[test]
    fn fills_a_single_deep_level() {
        // $100 at 96¢, 5 % fee: cost/share = 0.96 + 0.05*0.96*0.04 = 0.96192.
        let plan = plan_taker_buy(&[(0.96, 10_000.0)], 100.0, 0.05).unwrap();
        assert!((plan.shares - 100.0 / 0.96192).abs() < 1e-6);
        assert!((plan.avg_price - 0.96).abs() < 1e-12);
        assert!((plan.cost_usd - 100.0).abs() < 1e-6);
        assert!((plan.filled_fraction(100.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn walks_levels_and_stops_on_thin_book() {
        // 50 shares at 50¢, then 50 at 60¢; no fee for easy math.
        let asks = [(0.5, 50.0), (0.6, 50.0)];
        let plan = plan_taker_buy(&asks, 100.0, 0.0).unwrap();
        // $25 at 50¢ leaves $75 -> all 50 shares (cost 25), then 75/0.6 = 125
        // capped at 50 shares (cost 30): total 100 shares, $55 spent.
        assert!((plan.shares - 100.0).abs() < 1e-9);
        assert!((plan.cost_usd - 55.0).abs() < 1e-9);
        assert!((plan.avg_price - 0.55).abs() < 1e-9);
        assert!(plan.filled_fraction(100.0) < 0.6, "book too thin");

        assert_eq!(plan_taker_buy(&[], 100.0, 0.05), None);
        assert_eq!(plan_taker_buy(&[(1.5, 10.0)], 100.0, 0.05), None);
    }

    #[test]
    fn a_one_sided_book_is_rejected() {
        // The live case, position 386 on 2026-12-07: "Hull City O/U 4.5",
        // asks at 97-99¢ in the Over token, no bid at all. The Under token
        // carried a lone 6¢ bid, so the asks were a leftover order, not a
        // price. All three fills of this shape lost the whole stake.
        let asks = [(0.97, 18.19), (0.98, 31.0), (0.99, 65.42)];
        assert_eq!(book_defect(&[], &asks, 0.10), Some(BookDefect::NoBid));
        // A lone far-away bid is no better: position 446, bid 4¢ / ask 98¢.
        assert_eq!(
            book_defect(&[(0.04, 500.0)], &[(0.98, 75.0)], 0.10),
            Some(BookDefect::SpreadTooWide)
        );
        // An ordinary favourite book passes. Measured over the 503
        // two-sided fills so far: 368 inside 2¢, 107 at 2-5¢, 17 at
        // 5-10¢, 11 wider.
        assert_eq!(book_defect(&[(0.96, 400.0)], &[(0.97, 400.0)], 0.10), None);
        assert_eq!(book_defect(&[(0.90, 400.0)], &[(1.00, 400.0)], 0.10), None);
        assert_eq!(
            book_defect(&[(0.89, 400.0)], &[(1.00, 400.0)], 0.10),
            Some(BookDefect::SpreadTooWide)
        );
        // Without asks the caller skips for lack of anything to buy, so
        // the sanity check stays silent.
        assert_eq!(book_defect(&[(0.06, 10.0)], &[], 0.10), None);
    }

    #[test]
    fn the_outcome_index_falls_back_to_the_token_list() {
        let tokens = vec!["t0".to_string(), "t1".to_string()];
        // The API supplied one: keep it.
        assert_eq!(outcome_index_for(Some(1), &tokens, "t1"), Some(1));
        // The live gap: two positions carried no index and could never
        // settle. The token's place in the market closes it.
        assert_eq!(outcome_index_for(None, &tokens, "t1"), Some(1));
        assert_eq!(outcome_index_for(None, &tokens, "t0"), Some(0));
        // Neither source knows the token.
        assert_eq!(outcome_index_for(None, &tokens, "other"), None);
        assert_eq!(outcome_index_for(None, &[], "t0"), None);
        // A disagreement keeps the stored index and is logged, so a
        // mismapped payout cannot pass unnoticed.
        assert_eq!(outcome_index_for(Some(0), &tokens, "t1"), Some(0));
    }

    #[test]
    fn equity_marks_clamp() {
        let e = mark_equity(100.0, &[(50.0, 0.5), (10.0, 1.7)]);
        assert!((e - 135.0).abs() < 1e-9);
    }
}
