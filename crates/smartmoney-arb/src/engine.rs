//! Profit arithmetic and the pre-registered verdict. Pure, no I/O.

/// Ask levels, cheapest first: (price, shares).
pub type Asks = [(f64, f64)];

pub const KALSHI_FEE: f64 = 0.07;
/// Registered entry rule: edge per share, stake per match, profit.
pub const MIN_EDGE: f64 = 0.01;
pub const MAX_STAKE: f64 = 500.0;
pub const MIN_PROFIT: f64 = 1.0;
/// Registered verification rule.
pub const VERIFY_SPREAD: f64 = 0.10;
pub const VERIFY_MID: f64 = 0.05;

/// Best-first bids turned into asks of the opposite outcome.
pub fn mirror(bids: &Asks) -> Vec<(f64, f64)> {
    bids.iter().map(|(p, s)| (1.0 - p, *s)).collect()
}

fn unit_fee(price: f64, rate: f64) -> f64 {
    rate * price * (1.0 - price)
}

/// Kalshi rounds the fee of an order up to the next cent.
fn round_up_cent(fee: f64) -> f64 {
    (fee * 100.0 - 1e-9).ceil().max(0.0) / 100.0
}

/// What buying `shares` at the shown levels costs.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Leg {
    pub shares: f64,
    /// Including fees.
    pub cost: f64,
    pub fee: f64,
}

/// Buy up to `shares` at whatever the book asks.
pub fn buy(asks: &Asks, shares: f64, fee_rate: f64, kalshi: bool) -> Leg {
    let mut leg = Leg::default();
    let mut paid = 0.0;
    for (price, size) in asks {
        let take = size.min(shares - leg.shares);
        if take <= 1e-9 {
            break;
        }
        leg.shares += take;
        paid += take * price;
        leg.fee += take * unit_fee(*price, fee_rate);
    }
    if kalshi {
        leg.fee = round_up_cent(leg.fee);
    }
    leg.cost = paid + leg.fee;
    leg
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    pub shares: f64,
    pub cost: f64,
    pub profit: f64,
}

/// Shares to buy on both sides while each keeps at least `min_edge` after
/// fees and the total stays within `max_stake`.
pub fn plan(
    poly: &Asks,
    poly_fee: f64,
    kalshi: &Asks,
    kalshi_fee: f64,
    min_edge: f64,
    max_stake: f64,
) -> Option<Plan> {
    let (mut i, mut j) = (0, 0);
    let (mut left_p, mut left_k) = (poly.first()?.1, kalshi.first()?.1);
    let (mut shares, mut cost) = (0.0, 0.0);
    loop {
        let (pp, pk) = (poly[i].0, kalshi[j].0);
        let unit = pp + pk + unit_fee(pp, poly_fee) + unit_fee(pk, kalshi_fee);
        if 1.0 - unit < min_edge - 1e-9 {
            break;
        }
        let take = left_p.min(left_k).min((max_stake - cost) / unit);
        if take <= 1e-9 {
            break;
        }
        shares += take;
        cost += take * unit;
        left_p -= take;
        left_k -= take;
        if left_p <= 1e-9 {
            i += 1;
            let Some(l) = poly.get(i) else { break };
            left_p = l.1;
        }
        if left_k <= 1e-9 {
            j += 1;
            let Some(l) = kalshi.get(j) else { break };
            left_k = l.1;
        }
    }
    if shares <= 0.0 {
        return None;
    }
    // Real orders: totals with the cent rounding.
    let cost = buy(poly, shares, poly_fee, false).cost + buy(kalshi, shares, kalshi_fee, true).cost;
    Some(Plan {
        shares,
        cost,
        profit: shares - cost,
    })
}

/// Net profit of one share at the best prices; negative without a gap.
pub fn top_edge(poly: &Asks, poly_fee: f64, kalshi: &Asks, kalshi_fee: f64) -> Option<f64> {
    let (p, k) = (poly.first()?.0, kalshi.first()?.0);
    Some(1.0 - p - k - unit_fee(p, poly_fee) - unit_fee(k, kalshi_fee))
}

/// Midpoint when the book is two-sided and tight enough to trust.
pub fn trusted_mid(bids: &Asks, asks: &Asks) -> Option<f64> {
    let (b, a) = (bids.first()?.0, asks.first()?.0);
    (a - b <= VERIFY_SPREAD + 1e-9 && a >= b).then_some((a + b) / 2.0)
}

/// One settled entry, as the verdict needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outcome {
    pub pnl: f64,
    pub both_lost: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub text: &'static str,
    pub total: f64,
    pub ci: Option<(f64, f64)>,
}

/// 95 % bootstrap interval of the total, resampling matches.
pub fn bootstrap_total(pnl: &[f64], rounds: usize, seed: u64) -> Option<(f64, f64)> {
    if pnl.len() < 2 {
        return None;
    }
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut totals: Vec<f64> = (0..rounds)
        .map(|_| (0..pnl.len()).map(|_| pnl[rng.usize(..pnl.len())]).sum())
        .collect();
    totals.sort_by(f64::total_cmp);
    let at = |q: f64| totals[((rounds - 1) as f64 * q).round() as usize];
    Some((at(0.025), at(0.975)))
}

/// The pass rule registered in ROADMAP Phase 5 on 2027-01-01.
pub fn verdict(full_days: usize, outcomes: &[Outcome]) -> Verdict {
    let pnl: Vec<f64> = outcomes.iter().map(|o| o.pnl).collect();
    let total = pnl.iter().sum();
    let ci = bootstrap_total(&pnl, 10_000, 7);
    let text = if full_days < 6 {
        "inconclusive: fewer than 6 full days"
    } else if outcomes.iter().any(|o| o.both_lost) {
        "FAIL: both legs of an entry lost"
    } else if outcomes.len() < 10 {
        "FAIL: fewer than 10 settled entries"
    } else if total < 100.0 {
        "FAIL: less than $100 in the week"
    } else if ci.is_none_or(|(lo, _)| lo <= 0.0) {
        "FAIL: the interval includes zero"
    } else {
        "PASS"
    };
    Verdict { text, total, ci }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fees_kill_a_two_cent_gap() {
        // 50c + 48c: 2c gross, but 1.25c + 1.75c in fees.
        let (p, k) = ([(0.50, 1000.0)], [(0.48, 1000.0)]);
        assert!(plan(&p, 0.05, &k, KALSHI_FEE, MIN_EDGE, MAX_STAKE).is_none());
        let e = top_edge(&p, 0.05, &k, KALSHI_FEE).unwrap();
        assert!((e - (0.02 - 0.0125 - 0.07 * 0.48 * 0.52)).abs() < 1e-12);
    }

    #[test]
    fn plan_stops_at_depth_edge_and_stake() {
        let p = [(0.40, 100.0), (0.45, 50.0), (0.60, 1000.0)];
        let k = [(0.45, 120.0), (0.46, 500.0)];
        let plan_all = plan(&p, 0.0, &k, 0.0, MIN_EDGE, 1e9).unwrap();
        assert!((plan_all.shares - 150.0).abs() < 1e-9);
        // 100 x .85 + 20 x .90 + 30 x .91
        assert!((plan_all.cost - 130.3).abs() < 1e-9);
        assert!((plan_all.profit - 19.7).abs() < 1e-9);
        let capped = plan(&p, 0.0, &k, 0.0, MIN_EDGE, 42.5).unwrap();
        assert!((capped.shares - 50.0).abs() < 1e-9);
    }

    #[test]
    fn an_empty_side_gives_no_plan() {
        assert!(plan(&[], 0.0, &[(0.1, 5.0)], 0.0, 0.01, 500.0).is_none());
        assert!(plan(&[(0.1, 5.0)], 0.0, &[], 0.0, 0.01, 500.0).is_none());
    }

    #[test]
    fn kalshi_fee_rounds_up_to_the_cent() {
        // 10 x 0.07 x 0.25 = 0.175 -> 0.18
        let leg = buy(&[(0.5, 100.0)], 10.0, KALSHI_FEE, true);
        assert!((leg.fee - 0.18).abs() < 1e-12);
        assert!((leg.cost - 5.18).abs() < 1e-12);
        // An exact cent is not pushed to the next one.
        assert!((round_up_cent(0.07) - 0.07).abs() < 1e-12);
    }

    #[test]
    fn delayed_fill_pays_the_new_price_and_may_fall_short() {
        let leg = buy(&[(0.6, 30.0), (0.7, 20.0)], 80.0, 0.0, false);
        assert_eq!(leg.shares, 50.0);
        assert!((leg.cost - 32.0).abs() < 1e-9);
    }

    #[test]
    fn mid_needs_a_tight_two_sided_book() {
        assert_eq!(trusted_mid(&[(0.5, 1.0)], &[]), None);
        assert_eq!(trusted_mid(&[(0.3, 1.0)], &[(0.5, 1.0)]), None);
        assert!((trusted_mid(&[(0.48, 1.0)], &[(0.52, 1.0)]).unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn verdict_follows_the_registration() {
        let win = Outcome {
            pnl: 12.0,
            both_lost: false,
        };
        assert_eq!(verdict(7, &[win; 10]).text, "PASS");
        assert!(verdict(5, &[win; 10]).text.starts_with("inconclusive"));
        assert!(verdict(7, &[win; 9]).text.starts_with("FAIL: fewer"));
        let small = Outcome { pnl: 2.0, ..win };
        assert!(verdict(7, &[small; 20]).text.contains("$100"));
        let mut mixed = vec![win; 30];
        mixed.push(Outcome {
            pnl: -50.0,
            both_lost: true,
        });
        assert!(verdict(7, &mixed).text.contains("both legs"));
        // One big win among losses is not evidence.
        let mut lucky = vec![Outcome { pnl: -5.0, ..win }; 15];
        lucky.push(Outcome { pnl: 400.0, ..win });
        assert!(verdict(7, &lucky).text.contains("includes zero"));
    }
}
