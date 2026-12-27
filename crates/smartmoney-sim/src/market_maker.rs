//! Pure replay engine of the paper market maker: quotes, fills, reward
//! share and marks. No I/O. All prices are those of outcome 0; the CLOB
//! mirrors orders of the other outcome into the same book.
//!
//! Every modelling choice errs against us, see ROADMAP "rewards20".

use smartmoney_store::mm::MmFill;

/// Prices closer than this are the same price (the smallest tick is 0.001
/// and trade prices come back with rounding noise).
const EPS: f64 = 1e-4;
/// Quotes count as cancelled when the next book is later than this.
pub const MAX_GAP_S: i64 = 150;
const MINUTES_PER_DAY: f64 = 1440.0;

/// Order book at one minute, levels best-first.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub ts: i64,
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

/// One taker trade, translated to outcome 0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Print {
    pub ts: i64,
    pub price: f64,
    pub shares: f64,
    /// The taker sold outcome 0 (or bought outcome 1): it hits bids.
    pub hits_bid: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Shares per side and inventory cap.
    pub size: f64,
    /// Smallest order that scores for rewards, in shares.
    pub min_size: f64,
    /// Largest scoring distance from the midpoint, in USDC.
    pub max_spread: f64,
    pub rate_per_day: f64,
    pub fee_rate: f64,
    /// Do not quote a book wider than this.
    pub max_book_spread: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Quote {
    price: f64,
    remaining: f64,
    /// Shares resting at our price before us.
    queue: f64,
}

/// The two-sided market implied by levels that carry real size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Top {
    pub bid: f64,
    pub ask: f64,
}

impl Top {
    pub fn mid(&self) -> f64 {
        (self.bid + self.ask) / 2.0
    }

    pub fn spread(&self) -> f64 {
        self.ask - self.bid
    }
}

/// Best prices once dust below `min_size` cumulative shares is skipped
/// (the reward program's "size-cutoff-adjusted" midpoint).
pub fn adjusted_top(s: &Sample, min_size: f64) -> Option<Top> {
    let reach = |levels: &[(f64, f64)]| {
        let mut sum = 0.0;
        levels.iter().find_map(|(p, size)| {
            sum += size;
            (sum >= min_size).then_some(*p)
        })
    };
    let top = Top {
        bid: reach(&s.bids)?,
        ask: reach(&s.asks)?,
    };
    (top.spread() > 0.0).then_some(top)
}

/// Quadratic score per share at a distance from the midpoint.
fn weight(price: f64, mid: f64, max_spread: f64) -> f64 {
    let d = (price - mid).abs();
    if d < max_spread {
        ((max_spread - d) / max_spread).powi(2)
    } else {
        0.0
    }
}

/// Our share of a market's reward for one sample, given our scoring
/// orders. Other makers get the largest total score their depth could
/// have: everything paired two-sided, the excess one-sided.
fn reward_share(
    s: &Sample,
    top: Top,
    p: &Params,
    bid: Option<(f64, f64)>,
    ask: Option<(f64, f64)>,
) -> f64 {
    let mid = top.mid();
    let one_sided = if (0.10..=0.90).contains(&mid) {
        1.0 / 3.0
    } else {
        0.0
    };
    let combine = |a: f64, b: f64| a.min(b).max(a.max(b) * one_sided);
    let depth = |levels: &[(f64, f64)]| -> f64 {
        levels
            .iter()
            .map(|(price, size)| weight(*price, mid, p.max_spread) * size)
            .sum()
    };
    let own = |q: Option<(f64, f64)>| match q {
        Some((price, size)) if size >= p.min_size => weight(price, mid, p.max_spread) * size,
        _ => 0.0,
    };
    let mine = combine(own(bid), own(ask));
    if mine <= 0.0 {
        return 0.0;
    }
    let (b, a) = (depth(&s.bids), depth(&s.asks));
    mine / (mine + b.min(a) + (b - a).abs() * one_sided)
}

/// Estimated reward per day for quoting both sides at the adjusted top.
pub fn estimate_reward(s: &Sample, p: &Params) -> Option<(Top, f64)> {
    let top = adjusted_top(s, p.min_size)?;
    let share = reward_share(s, top, p, Some((top.bid, p.size)), Some((top.ask, p.size)));
    Some((top, p.rate_per_day * share))
}

/// Loss per day had every price move beyond the half spread filled us.
pub fn estimate_adverse(prices: &[(i64, f64)], half_spread: f64, size: f64) -> Option<f64> {
    let days = (prices.last()?.0 - prices.first()?.0) as f64 / 86_400.0;
    if days <= 0.0 {
        return None;
    }
    let loss: f64 = prices
        .windows(2)
        .map(|w| ((w[1].1 - w[0].1).abs() - half_spread).max(0.0) * size)
        .sum();
    Some(loss / days)
}

/// Accounts and resting quotes of one market.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MakerState {
    pub inventory: f64,
    pub cash: f64,
    pub fees: f64,
    pub reward: f64,
    pub inventory_value: f64,
    pub minutes: i64,
    pub scored_minutes: i64,
    pub(crate) last_ts: Option<i64>,
    pub(crate) bid: Option<Quote>,
    pub(crate) ask: Option<Quote>,
}

/// What selling (long) or buying back (short) `inventory` into the book
/// yields after taker fees: fills, cash flow, fees and shares left over.
fn unwind(s: &Sample, inventory: f64, fee_rate: f64) -> (Vec<(f64, f64, f64)>, f64, f64, f64) {
    let long = inventory > 0.0;
    let mut left = inventory.abs();
    let (mut fills, mut cash, mut fees) = (Vec::new(), 0.0, 0.0);
    for &(price, size) in if long { &s.bids } else { &s.asks } {
        if left <= 1e-9 {
            break;
        }
        let n = left.min(size);
        let fee = n * fee_rate * price * (1.0 - price);
        cash += if long { n * price } else { -n * price } - fee;
        fees += fee;
        left -= n;
        fills.push((price, n, fee));
    }
    (fills, cash, fees, left)
}

impl MakerState {
    /// Advance to book `s`. `prints` are the market's trades since the
    /// previous book; trades outside that interval are ignored. Settles
    /// what happened to the resting quotes, then places new ones that see
    /// only `s` and the inventory at that moment.
    pub fn step(&mut self, s: &Sample, prints: &[Print], p: &Params) -> Vec<MmFill> {
        let fills = self.settle_interval(s, prints);
        self.minutes += 1;
        self.quote(s, p);
        self.mark(s, p.fee_rate);
        fills
    }

    /// Resolve the interval up to `s`, then take all quotes down and sell
    /// the inventory into the book. Shares the book cannot take remain.
    pub fn close(&mut self, s: &Sample, prints: &[Print], fee_rate: f64) -> Vec<MmFill> {
        let mut fills = self.settle_interval(s, prints);
        self.bid = None;
        self.ask = None;
        self.minutes += 1;
        if self.inventory.abs() > 1e-9 {
            let long = self.inventory > 0.0;
            let (taken, cash, fees, left) = unwind(s, self.inventory, fee_rate);
            self.cash += cash;
            self.fees += fees;
            self.inventory = if long { left } else { -left };
            fills.extend(taken.into_iter().map(|(price, shares, fee_usd)| MmFill {
                ts: s.ts,
                kind: "exit",
                buy: !long,
                price,
                shares,
                fee_usd,
            }));
        }
        // The exit used up this book, so what is left has no buyer now.
        self.inventory_value = self.inventory.min(0.0);
        fills
    }

    /// Pay out remaining inventory at the final price of outcome 0.
    pub fn resolve(&mut self, ts: i64, payout: f64) -> Option<MmFill> {
        self.bid = None;
        self.ask = None;
        self.inventory_value = 0.0;
        if self.inventory.abs() <= 1e-9 {
            return None;
        }
        let fill = MmFill {
            ts,
            kind: "resolution",
            buy: self.inventory < 0.0,
            price: payout,
            shares: self.inventory.abs(),
            fee_usd: 0.0,
        };
        self.cash += self.inventory * payout;
        self.inventory = 0.0;
        Some(fill)
    }

    fn settle_interval(&mut self, s: &Sample, prints: &[Print]) -> Vec<MmFill> {
        let mut fills = Vec::new();
        let Some(start) = self.last_ts.replace(s.ts) else {
            return fills;
        };
        let gap = s.ts - start > MAX_GAP_S;
        let end = s.ts.min(start + MAX_GAP_S);
        let window: Vec<&Print> = prints
            .iter()
            .filter(|t| t.ts > start && t.ts <= end)
            .collect();
        for buy in [true, false] {
            let Some(mut q) = (if buy { self.bid } else { self.ask }) else {
                continue;
            };
            let mut fill = |q: &mut Quote, ts: i64, shares: f64, kind: &'static str| {
                let n = shares.min(q.remaining);
                if n <= 1e-9 {
                    return;
                }
                q.remaining -= n;
                let sign = if buy { 1.0 } else { -1.0 };
                self.inventory += sign * n;
                self.cash -= sign * n * q.price;
                fills.push(MmFill {
                    ts,
                    kind,
                    buy,
                    price: q.price,
                    shares: n,
                    fee_usd: 0.0,
                });
            };
            let hits: Vec<&&Print> = window.iter().filter(|t| t.hits_bid == buy).collect();
            let quote_price = q.price;
            for t in &hits {
                let b = if buy {
                    quote_price - t.price
                } else {
                    t.price - quote_price
                };
                if b > EPS {
                    q.queue = 0.0;
                    fill(&mut q, t.ts, t.shares, "print");
                } else if b > -EPS {
                    let reaches_us = (t.shares - q.queue).max(0.0);
                    q.queue = (q.queue - t.shares).max(0.0);
                    fill(&mut q, t.ts, reaches_us, "queue");
                }
            }
            if !gap {
                let (own, opposite) = if buy {
                    (&s.bids, &s.asks)
                } else {
                    (&s.asks, &s.bids)
                };
                // The level we joined is gone and somebody traded into
                // this side: assume it was eaten, not cancelled.
                let level_gone = own.first().is_none_or(|(p, _)| {
                    if buy {
                        *p < quote_price - EPS
                    } else {
                        *p > quote_price + EPS
                    }
                });
                if level_gone && !hits.is_empty() {
                    let rest = q.remaining;
                    fill(&mut q, s.ts, rest, "swept");
                }
                // Orders now rest where they would have matched ours.
                let crossing: f64 = opposite
                    .iter()
                    .take_while(|(p, _)| {
                        if buy {
                            *p <= quote_price + EPS
                        } else {
                            *p >= quote_price - EPS
                        }
                    })
                    .map(|(_, size)| size)
                    .sum();
                fill(&mut q, s.ts, crossing, "crossed");
            }
            if buy {
                self.bid = Some(q);
            } else {
                self.ask = Some(q);
            }
        }
        if gap {
            self.bid = None;
            self.ask = None;
        }
        fills
    }

    fn quote(&mut self, s: &Sample, p: &Params) {
        let usable = adjusted_top(s, p.min_size).filter(|t| t.spread() <= p.max_book_spread + 1e-9);
        let Some(top) = usable else {
            self.bid = None;
            self.ask = None;
            return;
        };
        let place = |old: Option<Quote>, price: f64, want: f64, levels: &[(f64, f64)]| {
            if want <= 1e-9 {
                return None;
            }
            let resting = levels
                .iter()
                .find(|(l, _)| (l - price).abs() < EPS)
                .map_or(0.0, |(_, size)| *size);
            let queue = match old {
                // An untouched order keeps its place; whoever left the
                // level since can only have shortened the queue. Any
                // change of size or price goes to the back.
                Some(q) if (q.price - price).abs() < EPS && (q.remaining - want).abs() < 1e-9 => {
                    q.queue.min(resting)
                }
                _ => resting,
            };
            Some(Quote {
                price,
                remaining: want,
                queue,
            })
        };
        // At the inventory cap only the reducing side stays up.
        let want_bid = (p.size - self.inventory).clamp(0.0, p.size);
        let want_ask = (p.size + self.inventory).clamp(0.0, p.size);
        self.bid = place(self.bid, top.bid, want_bid, &s.bids);
        self.ask = place(self.ask, top.ask, want_ask, &s.asks);
        let order = |q: Option<Quote>| q.map(|q| (q.price, q.remaining));
        let share = reward_share(s, top, p, order(self.bid), order(self.ask));
        if share > 0.0 && p.rate_per_day > 0.0 {
            self.reward += p.rate_per_day / MINUTES_PER_DAY * share;
            self.scored_minutes += 1;
        }
    }

    /// Value the inventory at what the book pays now. Shares beyond its
    /// depth count as worthless (long) or as a full loss (short).
    fn mark(&mut self, s: &Sample, fee_rate: f64) {
        let (_, cash, _, left) = unwind(s, self.inventory, fee_rate);
        self.inventory_value = if self.inventory >= 0.0 {
            cash
        } else {
            cash - left
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Params {
        Params {
            size: 100.0,
            min_size: 20.0,
            max_spread: 0.045,
            rate_per_day: 1440.0,
            fee_rate: 0.0,
            max_book_spread: 0.10,
        }
    }

    fn book(ts: i64, bid: f64, ask: f64) -> Sample {
        Sample {
            ts,
            bids: vec![(bid, 300.0), (bid - 0.01, 500.0)],
            asks: vec![(ask, 300.0), (ask + 0.01, 500.0)],
        }
    }

    fn sell(ts: i64, price: f64, shares: f64) -> Print {
        Print {
            ts,
            price,
            shares,
            hits_bid: true,
        }
    }

    #[test]
    fn dust_does_not_move_the_adjusted_top() {
        let mut s = book(0, 0.40, 0.42);
        s.bids.insert(0, (0.415, 5.0));
        let top = adjusted_top(&s, 20.0).unwrap();
        assert_eq!((top.bid, top.ask), (0.40, 0.42));
        s.asks.clear();
        assert_eq!(adjusted_top(&s, 20.0), None);
    }

    #[test]
    fn reward_share_matches_a_hand_calculation() {
        // Only the best levels lie inside a 1.5c band around 41c.
        let mut p = params();
        p.max_spread = 0.015;
        let s = book(0, 0.40, 0.42);
        let (_, reward) = estimate_reward(&s, &p).unwrap();
        // Same weight per share, 100 of ours against 300 of theirs.
        assert!((reward - 1440.0 * 0.25).abs() < 1e-6, "{reward}");
    }

    #[test]
    fn one_sided_quotes_earn_a_third_and_nothing_at_the_extremes() {
        let p = params();
        let mut s = book(0, 0.40, 0.42);
        s.bids = vec![(0.40, 0.0)];
        s.asks = vec![(0.42, 0.0)];
        let top = Top {
            bid: 0.40,
            ask: 0.42,
        };
        assert_eq!(reward_share(&s, top, &p, Some((0.40, 100.0)), None), 1.0);
        let full = book(0, 0.40, 0.42);
        let two = reward_share(&full, top, &p, Some((0.40, 100.0)), Some((0.42, 100.0)));
        let one = reward_share(&full, top, &p, Some((0.40, 100.0)), None);
        assert!(one < two / 2.0);
        let edge = Top {
            bid: 0.04,
            ask: 0.06,
        };
        let s = book(0, 0.04, 0.06);
        assert_eq!(reward_share(&s, edge, &p, Some((0.04, 100.0)), None), 0.0);
        // Orders below the minimum size do not score at all.
        assert_eq!(
            reward_share(&full, top, &p, Some((0.40, 10.0)), Some((0.42, 10.0))),
            0.0
        );
    }

    #[test]
    fn a_print_at_our_price_waits_for_the_queue() {
        let (p, mut st) = (params(), MakerState::default());
        st.step(&book(0, 0.40, 0.42), &[], &p);
        // 300 rest ahead of us: 250 do not reach us, the next 100 half.
        let fills = st.step(
            &book(60, 0.40, 0.42),
            &[sell(10, 0.40, 250.0), sell(20, 0.40, 100.0)],
            &p,
        );
        assert_eq!(fills.len(), 1);
        assert_eq!((fills[0].kind, fills[0].shares), ("queue", 50.0));
        assert_eq!(st.inventory, 50.0);
        assert!((st.cash + 20.0).abs() < 1e-9);
    }

    #[test]
    fn a_print_through_our_price_fills_and_the_mark_shows_the_loss() {
        let (p, mut st) = (params(), MakerState::default());
        st.step(&book(0, 0.40, 0.42), &[], &p);
        let fills = st.step(&book(60, 0.30, 0.32), &[sell(30, 0.35, 1000.0)], &p);
        assert_eq!((fills[0].kind, fills[0].shares), ("print", 100.0));
        assert_eq!(fills.len(), 1, "a filled quote cannot fill again");
        // Bought 100 at 40c, the book now pays 30c.
        assert!((st.cash + st.inventory_value + 10.0).abs() < 1e-9);
        // At the cap: only the ask is up, no further buying.
        let fills = st.step(&book(120, 0.20, 0.22), &[sell(90, 0.20, 1000.0)], &p);
        assert!(fills.is_empty());
        assert_eq!(st.inventory, 100.0);
    }

    #[test]
    fn the_ask_side_mirrors_the_bid_side() {
        let (p, mut st) = (params(), MakerState::default());
        st.step(&book(0, 0.40, 0.42), &[], &p);
        let up = Print {
            ts: 30,
            price: 0.50,
            shares: 500.0,
            hits_bid: false,
        };
        st.step(&book(60, 0.50, 0.52), &[up], &p);
        assert_eq!(st.inventory, -100.0);
        // Sold at 42c, buying back costs 52c.
        assert!((st.cash + st.inventory_value + 10.0).abs() < 1e-9);
    }

    #[test]
    fn a_vanished_level_with_prints_and_a_crossing_book_fill_us() {
        let p = params();
        let mut st = MakerState::default();
        st.step(&book(0, 0.40, 0.42), &[], &p);
        let fills = st.step(&book(60, 0.38, 0.41), &[sell(30, 0.40, 10.0)], &p);
        assert_eq!((fills[0].kind, fills[0].shares), ("swept", 100.0));

        // Without any print a vanished level is a cancellation.
        let mut st = MakerState::default();
        st.step(&book(0, 0.40, 0.42), &[], &p);
        assert!(st.step(&book(60, 0.38, 0.41), &[], &p).is_empty());

        // But a new ask at our bid would have matched us.
        let mut st = MakerState::default();
        st.step(&book(0, 0.40, 0.42), &[], &p);
        let fills = st.step(&book(60, 0.38, 0.40), &[], &p);
        assert_eq!((fills[0].kind, fills[0].shares), ("crossed", 100.0));
    }

    #[test]
    fn decisions_do_not_see_later_trades_and_gaps_cancel_quotes() {
        let (p, mut st) = (params(), MakerState::default());
        // A print before the first quote and one after the interval.
        st.step(&book(100, 0.40, 0.42), &[sell(90, 0.30, 500.0)], &p);
        let fills = st.step(&book(160, 0.40, 0.42), &[sell(161, 0.30, 500.0)], &p);
        assert!(fills.is_empty());
        // Ten minutes of silence: a print late in the gap finds no quote.
        let fills = st.step(&book(800, 0.20, 0.22), &[sell(700, 0.20, 500.0)], &p);
        assert!(fills.is_empty());
        assert_eq!(st.inventory, 0.0);
    }

    #[test]
    fn closing_pays_the_taker_fee_and_keeps_what_the_book_cannot_take() {
        let (p, mut st) = (params(), MakerState::default());
        st.step(&book(0, 0.40, 0.42), &[], &p);
        st.step(&book(60, 0.39, 0.41), &[sell(30, 0.35, 500.0)], &p);
        let thin = Sample {
            ts: 120,
            bids: vec![(0.40, 60.0)],
            asks: vec![],
        };
        let fills = st.close(&thin, &[], 0.05);
        assert_eq!((fills[0].kind, fills[0].shares), ("exit", 60.0));
        assert!((fills[0].fee_usd - 60.0 * 0.05 * 0.24).abs() < 1e-9);
        assert_eq!(st.inventory, 40.0);
        assert_eq!(st.inventory_value, 0.0);
        // The rest resolves in our favour: 40 shares pay $1.
        let before = st.cash;
        assert_eq!(st.resolve(999, 1.0).unwrap().shares, 40.0);
        assert!((st.cash - before - 40.0).abs() < 1e-9);
        assert_eq!(st.resolve(999, 1.0), None);
    }

    #[test]
    fn adverse_estimate_counts_only_moves_beyond_the_half_spread() {
        let day = 86_400;
        let prices = [(0, 0.40), (day / 2, 0.405), (day, 0.45)];
        // 0.5c stays inside a 1c half spread, 4.5c loses 3.5c x 100.
        let got = estimate_adverse(&prices, 0.01, 100.0).unwrap();
        assert!((got - 3.5).abs() < 1e-9);
        assert_eq!(estimate_adverse(&prices[..1], 0.01, 100.0), None);
    }
}
