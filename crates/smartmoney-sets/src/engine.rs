//! Paper trading of sets. Pure: books and the clock come from outside.
//! Times are epoch milliseconds, money is USDC.

use crate::market::with_fee;
use smartmoney_core::stats::bootstrap_total;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

// Registered rules, ROADMAP Phase 5 "match-sets".
/// Highest cost of one complete share of a set, fees included.
pub const MAX_COST: f64 = 0.98;
/// Exchange minimum of every order.
pub const MIN_SHARES: f64 = 5.0;
pub const MIN_PROFIT: f64 = 0.50;
/// How long a gap has to show before an order is sent.
pub const CONFIRM_MS: i64 = 5_000;
/// How long an order is at least under way.
pub const ARRIVAL_MS: i64 = 2_000;
pub const MAX_SET: f64 = 250.0;
pub const MAX_GAME: f64 = 500.0;
pub const MAX_TOTAL: f64 = 2_000.0;
/// Leftover shares are sold at most this far below the price paid.
pub const SELL_SLACK: f64 = 0.05;
pub const BLOCKS: i64 = 14;
pub const MIN_BLOCKS: usize = 12;
pub const MIN_PURCHASES: usize = 40;
pub const MIN_GAMES: usize = 25;
pub const MIN_NET: f64 = 200.0;

const EPS: f64 = 1e-9;

/// Order book of outcome 0: (price, shares), best level first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Book {
    pub bids: Vec<(f64, f64)>,
    pub asks: Vec<(f64, f64)>,
}

/// Books by token.
pub type Books = HashMap<String, Book>;

/// One outcome of a set.
#[derive(Debug, Clone, PartialEq)]
pub struct Leg {
    pub condition: String,
    /// Token of outcome 0, whose book also prices outcome 1.
    pub token: String,
    pub outcome: usize,
    pub rate: f64,
    pub label: String,
}

/// Outcomes of one match of which at least one always pays $1.
#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    pub id: String,
    pub game: String,
    pub title: String,
    pub start: i64,
    pub legs: Vec<Leg>,
}

impl Set {
    pub fn name(&self) -> String {
        let legs: Vec<&str> = self.legs.iter().map(|l| l.label.as_str()).collect();
        legs.join(" + ")
    }
}

/// A price level of outcome 0's book. Buying outcome 1 at 40c takes from the
/// bid at 60c, so both outcomes share the same levels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spot {
    pub token: String,
    pub ask: bool,
    /// Price in 1/100,000 dollar.
    pub tick: i64,
}

fn tick(price: f64) -> i64 {
    (price * 1e5).round() as i64
}

#[derive(Debug, Clone, PartialEq)]
struct Offer {
    price: f64,
    shares: f64,
    spot: Spot,
}

/// Levels at which a leg can be bought (or sold), best first, without what
/// earlier paper orders already took.
fn levels(leg: &Leg, books: &Books, buy: bool, used: &HashMap<Spot, f64>) -> Vec<Offer> {
    books.get(&leg.token).map_or(Vec::new(), |book| {
        side(&leg.token, leg.outcome, book, buy, used)
    })
}

fn side(
    token: &str,
    outcome: usize,
    book: &Book,
    buy: bool,
    used: &HashMap<Spot, f64>,
) -> Vec<Offer> {
    let ask = (outcome == 0) == buy;
    let side = if ask { &book.asks } else { &book.bids };
    side.iter()
        .filter_map(|(p, shown)| {
            let spot = Spot {
                token: token.to_owned(),
                ask,
                tick: tick(*p),
            };
            let shares = shown - used.get(&spot).copied().unwrap_or(0.0);
            let price = if outcome == 0 { *p } else { 1.0 - p };
            (shares > EPS).then_some(Offer {
                price,
                shares,
                spot,
            })
        })
        .collect()
}

/// What an order got.
#[derive(Debug, Clone, Default, PartialEq)]
struct Fill {
    shares: f64,
    /// Price times shares, without the fee.
    value: f64,
    fee: f64,
    worst: f64,
    used: Vec<(Spot, f64)>,
}

/// Trade up to `shares` at the acceptable levels.
fn trade(offers: &[Offer], shares: f64, rate: f64, accept: impl Fn(f64) -> bool) -> Fill {
    let mut fill = Fill::default();
    for o in offers.iter().take_while(|o| accept(o.price)) {
        let n = o.shares.min(shares - fill.shares);
        if n <= EPS {
            break;
        }
        fill.shares += n;
        fill.value += n * o.price;
        fill.fee += n * (with_fee(o.price, rate) - o.price);
        fill.worst = o.price;
        fill.used.push((o.spot.clone(), n));
    }
    fill
}

#[derive(Debug, Clone, PartialEq)]
struct Plan {
    shares: f64,
    /// Including fees.
    cost: f64,
    /// Highest price per leg.
    limits: Vec<f64>,
    used: Vec<(Spot, f64)>,
}

impl Plan {
    fn profit(&self) -> f64 {
        self.shares - self.cost
    }
}

/// Take levels while one more share of the set costs at most `MAX_COST`.
/// Whole shares only; `None` if the minimum size or profit is missed.
fn plan(legs: &[Leg], offers: &[&[Offer]], budget: f64) -> Option<Plan> {
    let (mut shares, mut cost) = (0.0, 0.0);
    let mut at = vec![0; legs.len()];
    let mut left: Vec<f64> = offers
        .iter()
        .map(|o| o.first().map_or(0.0, |l| l.shares))
        .collect();
    while left.iter().all(|l| *l > EPS) {
        let unit: f64 = (0..legs.len())
            .map(|i| with_fee(offers[i][at[i]].price, legs[i].rate))
            .sum();
        let room = (budget - cost) / unit;
        if unit > MAX_COST + EPS || room <= EPS {
            break;
        }
        let n = left.iter().copied().fold(room, f64::min);
        shares += n;
        cost += n * unit;
        for i in 0..legs.len() {
            left[i] -= n;
            if left[i] <= EPS {
                at[i] += 1;
                left[i] = offers[i].get(at[i]).map_or(0.0, |l| l.shares);
            }
        }
    }
    let shares = (shares + 1e-6).floor();
    let fills: Vec<Fill> = legs
        .iter()
        .zip(offers)
        .map(|(leg, o)| trade(o, shares, leg.rate, |_| true))
        .collect();
    let plan = Plan {
        shares,
        cost: fills.iter().map(|f| f.value + f.fee).sum(),
        limits: fills.iter().map(|f| f.worst).collect(),
        used: fills.into_iter().flat_map(|f| f.used).collect(),
    };
    (shares >= MIN_SHARES && plan.profit() >= MIN_PROFIT - EPS).then_some(plan)
}

/// The best plan for one set with what earlier paper orders left over.
fn plan_set(set: &Set, books: &Books, used: &HashMap<Spot, f64>, budget: f64) -> Option<Plan> {
    let free: Vec<_> = set
        .legs
        .iter()
        .map(|l| levels(l, books, true, used))
        .collect();
    let free: Vec<&[Offer]> = free.iter().map(Vec::as_slice).collect();
    plan(&set.legs, &free, budget)
}

/// Shares of one outcome after a purchase.
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub leg: Leg,
    pub limit: f64,
    pub shares: f64,
    /// Price paid, without the fee.
    pub cost: f64,
    pub fee: f64,
    /// Levels this purchase took its shares from.
    pub used: Vec<(Spot, f64)>,
}

/// An order that has arrived; it may have been filled partly or not at all.
#[derive(Debug, Clone, PartialEq)]
pub struct Purchase {
    pub id: i64,
    pub set: Set,
    /// First sight of the gap, order sent, order arrived.
    pub seen: i64,
    pub sent: i64,
    pub filled: i64,
    pub planned_shares: f64,
    pub planned_profit: f64,
    /// A market no longer accepted orders.
    pub rejected: bool,
    pub legs: Vec<Position>,
}

impl Purchase {
    /// Complete shares of the set.
    pub fn matched(&self) -> f64 {
        let held = self.legs.iter().map(|p| p.shares);
        held.fold(f64::INFINITY, f64::min)
    }
}

/// A stretch of time in which a match offered at least one gap.
#[derive(Debug, Clone, PartialEq)]
pub struct Gap {
    pub game: String,
    pub title: String,
    pub start: i64,
    pub first: i64,
    pub last: i64,
    /// Most sets on offer at the same time.
    pub sets: usize,
    /// Best single set at its best moment.
    pub profit: f64,
    pub stake: f64,
    pub best: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Arrived(Purchase),
    /// Leftover shares sold; `proceeds` after the fee.
    Sold {
        purchase: i64,
        leg: usize,
        shares: f64,
        proceeds: f64,
    },
    /// What an order sent at first sight would have brought.
    Fast {
        game: String,
        at: i64,
        planned: f64,
        result: f64,
    },
    Gap(Gap),
}

/// Money in purchases that are not settled yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tied {
    pub total: f64,
    pub games: HashMap<String, f64>,
    pub sets: HashMap<String, f64>,
}

impl Tied {
    pub fn add(&mut self, game: &str, set: &str, usd: f64) {
        self.total += usd;
        *self.games.entry(game.to_owned()).or_default() += usd;
        *self.sets.entry(set.to_owned()).or_default() += usd;
    }

    /// What may still be spent on this set.
    fn room(&self, set: &Set) -> f64 {
        let spent = |on: &HashMap<String, f64>, key| on.get(key).copied().unwrap_or(0.0);
        (MAX_SET - spent(&self.sets, &set.id))
            .min(MAX_GAME - spent(&self.games, &set.game))
            .min(MAX_TOTAL - self.total)
    }
}

/// One look at the market: when the books were requested and when they had
/// arrived. Waiting times run from the end of one look to the beginning of
/// another, so they are never shorter than registered.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub began: i64,
    pub done: i64,
}

#[derive(Debug)]
struct Open {
    set: Set,
    seen: i64,
    /// Since when an order could have been sent.
    ready: Option<i64>,
}

#[derive(Debug)]
struct Order {
    set: Set,
    seen: i64,
    sent: i64,
    plan: Plan,
}

#[derive(Debug)]
struct Half {
    purchase: i64,
    index: usize,
    leg: Leg,
    shares: f64,
    floor: f64,
    since: i64,
}

#[derive(Debug, Default)]
pub struct Engine {
    next_id: i64,
    /// Shares paper orders took from levels that still show them.
    taken: HashMap<Spot, f64>,
    open: BTreeMap<String, Open>,
    gaps: BTreeMap<String, Gap>,
    orders: Vec<Order>,
    fast: Vec<Order>,
    halves: Vec<Half>,
}

fn split_due<T>(list: &mut Vec<T>, due: impl Fn(&T) -> bool) -> Vec<T> {
    let (now, later) = std::mem::take(list).into_iter().partition(|x| due(x));
    *list = later;
    now
}

fn note(used: &mut HashMap<Spot, f64>, levels: &[(Spot, f64)]) {
    for (spot, n) in levels {
        *used.entry(spot.clone()).or_default() += n;
    }
}

impl Engine {
    /// `taken`: levels used by purchases before a restart.
    pub fn new(next_id: i64, taken: Vec<(Spot, f64)>) -> Self {
        let mut engine = Self {
            next_id,
            ..Self::default()
        };
        note(&mut engine.taken, &taken);
        engine
    }

    /// Tokens whose books the next look needs.
    pub fn tokens(&self) -> BTreeSet<String> {
        let sets = self.open.values().map(|o| &o.set);
        let orders = self.orders.iter().chain(&self.fast).map(|o| &o.set);
        sets.chain(orders)
            .flat_map(|s| &s.legs)
            .chain(self.halves.iter().map(|h| &h.leg))
            .map(|l| l.token.clone())
            .collect()
    }

    /// Markets of orders that arrive at a look beginning now.
    pub fn arriving(&self, began: i64) -> BTreeSet<String> {
        self.orders
            .iter()
            .filter(|o| began - o.sent >= ARRIVAL_MS)
            .flat_map(|o| &o.set.legs)
            .map(|l| l.condition.clone())
            .collect()
    }

    /// One look at the market. `found` are sets that look cheap at the best
    /// prices, `closed` markets that do not accept orders.
    pub fn look(
        &mut self,
        look: Look,
        books: &Books,
        found: Vec<Set>,
        closed: &HashSet<String>,
        tied: &Tied,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        self.forget(books);
        self.watch(look, books, found, &mut events);
        // Before the arrivals, so that their money still counts as tied up.
        self.send(look, books, tied);
        self.arrive(look, books, closed, &mut events);
        self.sell(look, books, &mut events);
        self.race(look, books, &mut events);
        events
    }

    /// A level that shows less than we took was used up by others as well.
    fn forget(&mut self, books: &Books) {
        self.taken.retain(|spot, n| {
            let Some(book) = books.get(&spot.token) else {
                return true;
            };
            let side = if spot.ask { &book.asks } else { &book.bids };
            let level = side.iter().find(|(p, _)| tick(*p) == spot.tick);
            *n = n.min(level.map_or(0.0, |l| l.1));
            *n > EPS
        });
    }

    /// Update the gaps as the market shows them, paper orders aside.
    fn watch(&mut self, look: Look, books: &Books, found: Vec<Set>, events: &mut Vec<Event>) {
        for set in found {
            self.open.entry(set.id.clone()).or_insert(Open {
                set,
                seen: look.began,
                ready: None,
            });
        }
        // One odd price makes thousands of sets look cheap, all of them from
        // the same few books: read each only once.
        let untouched = HashMap::new();
        let shelf: HashMap<&str, [Vec<Offer>; 2]> = books
            .iter()
            .map(|(t, b)| (t.as_str(), [0, 1].map(|o| side(t, o, b, true, &untouched))))
            .collect();
        let mut offers: BTreeMap<String, (usize, Plan, Set)> = BTreeMap::new();
        self.open.retain(|_, o| {
            let legs = &o.set.legs;
            let found: Option<Vec<&[Offer]>> = legs
                .iter()
                .map(|l| Some(shelf.get(l.token.as_str())?[l.outcome].as_slice()))
                .collect();
            let Some(p) = found.and_then(|f| plan(legs, &f, f64::INFINITY)) else {
                return false;
            };
            let best = offers
                .entry(o.set.game.clone())
                .or_insert_with(|| (0, p.clone(), o.set.clone()));
            best.0 += 1;
            if p.profit() > best.1.profit() {
                (best.1, best.2) = (p, o.set.clone());
            }
            true
        });
        for (game, (sets, best, set)) in &offers {
            if !self.gaps.contains_key(game) {
                self.send_fast(look.done, books, set);
            }
            let gap = self.gaps.entry(game.clone()).or_insert_with(|| Gap {
                game: game.clone(),
                title: set.title.clone(),
                start: set.start,
                first: look.began,
                last: look.began,
                sets: 0,
                profit: 0.0,
                stake: 0.0,
                best: String::new(),
            });
            gap.last = look.began;
            gap.sets = gap.sets.max(*sets);
            if best.profit() > gap.profit {
                (gap.profit, gap.stake, gap.best) = (best.profit(), best.cost, set.name());
            }
        }
        let over: Vec<String> = self
            .gaps
            .keys()
            .filter(|g| !offers.contains_key(*g))
            .cloned()
            .collect();
        events.extend(
            over.iter()
                .filter_map(|g| self.gaps.remove(g))
                .map(Event::Gap),
        );
    }

    /// An order at first sight, with the same limit per set as the others.
    fn send_fast(&mut self, now: i64, books: &Books, set: &Set) {
        if let Some(plan) = plan_set(set, books, &HashMap::new(), MAX_SET) {
            self.fast.push(Order {
                set: set.clone(),
                seen: now,
                sent: now,
                plan,
            });
        }
    }

    /// Send orders for gaps that have been available long enough.
    fn send(&mut self, look: Look, books: &Books, tied: &Tied) {
        let mut tied = tied.clone();
        let mut used = self.taken.clone();
        for o in &self.orders {
            tied.add(&o.set.game, &o.set.id, o.plan.cost);
            note(&mut used, &o.plan.used);
        }
        let mut due: Vec<(f64, String)> = Vec::new();
        for (id, o) in &mut self.open {
            match plan_set(&o.set, books, &used, tied.room(&o.set)) {
                Some(p) if look.began - *o.ready.get_or_insert(look.done) >= CONFIRM_MS => {
                    due.push((p.profit(), id.clone()));
                }
                Some(_) => {}
                None => o.ready = None,
            }
        }
        // Larger profits first; each order leaves less for the next one.
        due.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, id) in due {
            let Some(o) = self.open.get_mut(&id) else {
                continue;
            };
            let Some(plan) = plan_set(&o.set, books, &used, tied.room(&o.set)) else {
                continue;
            };
            o.ready = None;
            tied.add(&o.set.game, &o.set.id, plan.cost);
            note(&mut used, &plan.used);
            self.orders.push(Order {
                set: o.set.clone(),
                seen: o.seen,
                sent: look.done,
                plan,
            });
        }
    }

    /// Orders reach the exchange and take what is left within their limits.
    fn arrive(
        &mut self,
        look: Look,
        books: &Books,
        closed: &HashSet<String>,
        events: &mut Vec<Event>,
    ) {
        for o in split_due(&mut self.orders, |o| look.began - o.sent >= ARRIVAL_MS) {
            let rejected = o.set.legs.iter().any(|l| closed.contains(&l.condition));
            let wanted = if rejected { 0.0 } else { o.plan.shares };
            let mut legs = Vec::new();
            for (leg, limit) in o.set.legs.iter().zip(&o.plan.limits) {
                let free = levels(leg, books, true, &self.taken);
                let fill = trade(&free, wanted, leg.rate, |p| p <= limit + EPS);
                note(&mut self.taken, &fill.used);
                legs.push(Position {
                    leg: leg.clone(),
                    limit: *limit,
                    shares: fill.shares,
                    cost: fill.value,
                    fee: fill.fee,
                    used: fill.used,
                });
            }
            let purchase = Purchase {
                id: self.next_id,
                planned_shares: o.plan.shares,
                planned_profit: o.plan.profit(),
                set: o.set,
                seen: o.seen,
                sent: o.sent,
                filled: look.began,
                rejected,
                legs,
            };
            self.next_id += 1;
            let matched = purchase.matched();
            for (index, p) in purchase.legs.iter().enumerate() {
                if p.shares - matched >= MIN_SHARES {
                    self.halves.push(Half {
                        purchase: purchase.id,
                        index,
                        leg: p.leg.clone(),
                        shares: p.shares - matched,
                        floor: p.cost / p.shares - SELL_SLACK,
                        since: look.done,
                    });
                }
            }
            events.push(Event::Arrived(purchase));
        }
    }

    /// One attempt to sell shares without a counterpart.
    fn sell(&mut self, look: Look, books: &Books, events: &mut Vec<Event>) {
        for h in split_due(&mut self.halves, |h| look.began - h.since >= ARRIVAL_MS) {
            let bids = levels(&h.leg, books, false, &self.taken);
            let fill = trade(&bids, h.shares, h.leg.rate, |p| p >= h.floor - EPS);
            note(&mut self.taken, &fill.used);
            if fill.shares > EPS {
                events.push(Event::Sold {
                    purchase: h.purchase,
                    leg: h.index,
                    shares: fill.shares,
                    proceeds: fill.value - fill.fee,
                });
            }
        }
    }

    /// The fast variant: value of an order sent at first sight. Leftovers go
    /// at any bid of the same look, otherwise they count as lost.
    fn race(&mut self, look: Look, books: &Books, events: &mut Vec<Event>) {
        let untouched = HashMap::new();
        for o in split_due(&mut self.fast, |o| look.began - o.sent >= ARRIVAL_MS) {
            let fills: Vec<Fill> = o
                .set
                .legs
                .iter()
                .zip(&o.plan.limits)
                .map(|(leg, limit)| {
                    let asks = levels(leg, books, true, &untouched);
                    trade(&asks, o.plan.shares, leg.rate, |p| p <= limit + EPS)
                })
                .collect();
            let matched = fills.iter().map(|f| f.shares).fold(f64::INFINITY, f64::min);
            let mut result = matched;
            for (leg, f) in o.set.legs.iter().zip(&fills) {
                let bids = levels(leg, books, false, &untouched);
                let sale = trade(&bids, f.shares - matched, leg.rate, |_| true);
                result += sale.value - sale.fee - f.value - f.fee;
            }
            events.push(Event::Fast {
                game: o.set.game,
                at: o.sent,
                planned: o.plan.profit(),
                result,
            });
        }
    }

    /// Gaps still open when the scanner stops.
    pub fn finish(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.gaps)
            .into_values()
            .map(Event::Gap)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub text: String,
    pub total: f64,
    pub ci: Option<(f64, f64)>,
    /// Total without the best match.
    pub without_best: f64,
    pub games: usize,
}

/// The registered pass rule. `results`: match and profit of each purchase.
pub fn verdict(full_blocks: usize, results: &[(String, f64)]) -> Verdict {
    let mut games: BTreeMap<&str, f64> = BTreeMap::new();
    for (game, pnl) in results {
        *games.entry(game).or_default() += pnl;
    }
    let per_game: Vec<f64> = games.into_values().collect();
    // An empty sum is -0.0.
    let total = per_game.iter().sum::<f64>() + 0.0;
    let without_best = total - per_game.iter().copied().fold(0.0, f64::max);
    let ci = bootstrap_total(&per_game, 20_000, 7);
    let text = if full_blocks < MIN_BLOCKS {
        format!("inconclusive: fewer than {MIN_BLOCKS} full blocks")
    } else if results.len() < MIN_PURCHASES || per_game.len() < MIN_GAMES {
        format!("FAIL: fewer than {MIN_PURCHASES} purchases in {MIN_GAMES} matches")
    } else if total < MIN_NET {
        format!("FAIL: net below ${MIN_NET}")
    } else if ci.is_none_or(|(low, _)| low <= 0.0) {
        "FAIL: the interval includes zero".to_owned()
    } else if without_best <= 0.0 {
        "FAIL: nothing left without the best match".to_owned()
    } else {
        "PASS".to_owned()
    };
    Verdict {
        text,
        total,
        ci,
        without_best,
        games: per_game.len(),
    }
}

#[cfg(test)]
pub(crate) fn sample_set(game: &str, legs: &[(&str, usize)]) -> Set {
    let legs: Vec<Leg> = legs
        .iter()
        .map(|(token, outcome)| Leg {
            condition: format!("0x{token}"),
            token: (*token).to_owned(),
            outcome: *outcome,
            rate: 0.0,
            label: format!("{token}:{outcome}"),
        })
        .collect();
    Set {
        id: legs.iter().map(|l| l.label.as_str()).collect(),
        game: game.to_owned(),
        title: game.to_owned(),
        start: 0,
        legs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Side<'a> = &'a [(f64, f64)];

    fn books(list: &[(&str, Side, Side)]) -> Books {
        list.iter()
            .map(|(token, bids, asks)| {
                let book = Book {
                    bids: bids.to_vec(),
                    asks: asks.to_vec(),
                };
                ((*token).to_owned(), book)
            })
            .collect()
    }

    /// Yes of `a` at 40c and No of `b` at 50c: 10c per share.
    fn gap(shares: f64) -> Books {
        books(&[
            ("a", &[(0.38, 100.0)], &[(0.40, shares)]),
            ("b", &[(0.50, shares)], &[(0.52, 100.0)]),
        ])
    }

    fn set() -> Set {
        sample_set("m", &[("a", 0), ("b", 1)])
    }

    /// A look that takes no time.
    fn at(now: i64) -> Look {
        Look {
            began: now,
            done: now,
        }
    }

    fn look(e: &mut Engine, now: i64, books: &Books, found: Vec<Set>) -> Vec<Event> {
        e.look(at(now), books, found, &HashSet::new(), &Tied::default())
    }

    fn purchases(events: &[Event]) -> Vec<&Purchase> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Arrived(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    /// Look every second at the same books; returns everything that happened.
    fn run(e: &mut Engine, books: &Books, seconds: std::ops::RangeInclusive<i64>) -> Vec<Event> {
        let first = *seconds.start();
        seconds
            .flat_map(|s| {
                let found = if s == first { vec![set()] } else { vec![] };
                look(e, s * 1000, books, found)
            })
            .collect()
    }

    #[test]
    fn a_lasting_gap_is_bought_after_seven_seconds() {
        let mut e = Engine::default();
        let b = gap(50.0);
        assert!(purchases(&run(&mut e, &b, 0..=6)).is_empty());
        let events = look(&mut e, 7_000, &b, vec![]);
        let [p] = purchases(&events)[..] else {
            panic!("{events:?}")
        };
        assert_eq!((p.seen, p.sent, p.filled), (0, 5_000, 7_000));
        assert_eq!(p.matched(), 50.0);
        assert!((p.planned_profit - 5.0).abs() < 1e-9);
        assert!((p.legs[0].cost - 20.0).abs() < 1e-9);
        assert!((p.legs[1].cost - 25.0).abs() < 1e-9);
        // The book still shows the shares we took: they are not bought twice.
        assert!(purchases(&run(&mut e, &b, 8..=30)).is_empty());
    }

    #[test]
    fn slow_answers_never_shorten_the_waits() {
        // Every look takes 900 ms from the request until the answer.
        let mut e = Engine::default();
        let mut bought = None;
        for began in (0..20_000).step_by(1_000) {
            let found = if began == 0 { vec![set()] } else { vec![] };
            let done = began + 900;
            let look = Look { began, done };
            let events = e.look(look, &gap(50.0), found, &HashSet::new(), &Tied::default());
            bought = bought.or(purchases(&events).first().map(|p| (p.sent, p.filled)));
        }
        // Known at 0.9 s, so asked again from 6 s on; then known at 6.9 s.
        assert_eq!(bought, Some((6_900, 9_000)));
    }

    #[test]
    fn a_gap_that_blinks_starts_over() {
        let mut e = Engine::default();
        run(&mut e, &gap(50.0), 0..=4);
        let closed = look(&mut e, 5_000, &books(&[]), vec![]);
        assert!(matches!(&closed[..], [Event::Gap(g)] if g.last - g.first == 4_000));
        assert!(purchases(&run(&mut e, &gap(50.0), 6..=12)).is_empty());
        assert_eq!(
            purchases(&look(&mut e, 13_000, &gap(50.0), vec![])).len(),
            1
        );
    }

    #[test]
    fn a_gap_we_cannot_afford_for_a_moment_starts_over() {
        let mut full = Tied::default();
        full.add("x", "y", MAX_TOTAL);
        let mut e = Engine::default();
        let mut sent = None;
        for s in 0..=20 {
            let found = if s == 0 { vec![set()] } else { vec![] };
            let tied = if s == 4 { &full } else { &Tied::default() };
            let events = e.look(at(s * 1000), &gap(50.0), found, &HashSet::new(), tied);
            sent = sent.or(purchases(&events).first().map(|p| p.sent));
        }
        assert_eq!(sent, Some(10_000));
    }

    #[test]
    fn a_missing_half_is_sold_again_or_kept() {
        for (bid, sold) in [(0.38, 50.0), (0.34, 0.0)] {
            let mut e = Engine::default();
            run(&mut e, &gap(50.0), 0..=6);
            // Outcome b has moved away; only a can still be bought.
            let later = books(&[
                ("a", &[(bid, 80.0)], &[(0.40, 50.0)]),
                ("b", &[(0.30, 50.0)], &[]),
            ]);
            let events = look(&mut e, 7_000, &later, vec![]);
            let p = purchases(&events)[0].clone();
            assert_eq!(p.matched(), 0.0);
            assert_eq!(p.legs[0].shares, 50.0);
            assert_eq!(p.legs[1].shares, 0.0);
            assert!(look(&mut e, 8_000, &later, vec![]).is_empty());
            let sales: f64 = look(&mut e, 9_000, &later, vec![])
                .iter()
                .map(|e| match e {
                    Event::Sold {
                        shares, proceeds, ..
                    } => {
                        assert!((proceeds - shares * bid).abs() < 1e-9);
                        *shares
                    }
                    _ => 0.0,
                })
                .sum();
            // At most 5c below the 40c paid, and only one attempt.
            assert_eq!(sales, sold);
            assert!(look(&mut e, 12_000, &later, vec![]).is_empty());
        }
    }

    #[test]
    fn orders_keep_their_limit() {
        let mut e = Engine::default();
        run(&mut e, &gap(50.0), 0..=6);
        // Half of a is gone, the rest costs more than planned.
        let later = books(&[
            ("a", &[], &[(0.39, 20.0), (0.41, 500.0)]),
            ("b", &[(0.50, 50.0)], &[]),
        ]);
        let events = look(&mut e, 7_000, &later, vec![]);
        let p = purchases(&events)[0];
        assert_eq!(p.legs[0].shares, 20.0);
        assert!((p.legs[0].cost - 7.8).abs() < 1e-9);
        assert_eq!(p.matched(), 20.0);
    }

    #[test]
    fn closed_markets_reject_the_order() {
        let mut e = Engine::default();
        run(&mut e, &gap(50.0), 0..=6);
        assert_eq!(e.arriving(7_000).len(), 2);
        let closed = HashSet::from(["0xb".to_owned()]);
        let events = e.look(at(7_000), &gap(50.0), vec![], &closed, &Tied::default());
        let p = purchases(&events)[0];
        assert!(p.rejected);
        assert!(p.legs.iter().all(|l| l.shares == 0.0));
    }

    #[test]
    fn small_or_thin_gaps_are_ignored() {
        // 4 shares, then 10 shares with only 4c each, then 1c per share.
        for (shares, ask) in [(4.0, 0.30), (10.0, 0.46), (900.0, 0.49)] {
            let b = books(&[("a", &[], &[(ask, shares)]), ("b", &[(0.50, shares)], &[])]);
            let mut e = Engine::default();
            assert!(run(&mut e, &b, 0..=10).is_empty(), "{shares} at {ask}");
        }
    }

    #[test]
    fn levels_are_taken_while_the_set_is_cheap() {
        let b = books(&[
            ("a", &[], &[(0.40, 10.4), (0.45, 10.3), (0.49, 10.0)]),
            ("b", &[(0.50, 1000.0)], &[]),
        ]);
        let mut e = Engine::default();
        let events = run(&mut e, &b, 0..=7);
        let p = purchases(&events)[0];
        // 49c + 50c is above 98c, and orders are for whole shares.
        assert_eq!(p.planned_shares, 20.0);
        assert!((p.planned_profit - (10.4 * 0.10 + 9.6 * 0.05)).abs() < 1e-9);
    }

    #[test]
    fn fees_count_towards_the_limit() {
        // 48c + 48c: 4c gross, but 2 x 1.25c fees leave 1.5c.
        let b = books(&[("a", &[], &[(0.48, 500.0)]), ("b", &[(0.52, 500.0)], &[])]);
        let mut s = set();
        for l in &mut s.legs {
            l.rate = 0.05;
        }
        let mut e = Engine::default();
        assert!(look(&mut e, 0, &b, vec![s.clone()]).is_empty());
        assert!(e.tokens().is_empty());
        for l in &mut s.legs {
            l.rate = 0.03;
        }
        look(&mut e, 0, &b, vec![s]);
        assert_eq!(e.tokens().len(), 2);
    }

    #[test]
    fn money_limits_hold_across_orders() {
        // Three sets of one match, each with far more on offer than allowed.
        let pairs = [["a", "b"], ["c", "d"], ["e", "f"]];
        let sets = pairs.map(|[x, y]| sample_set("m", &[(x, 0), (y, 1)]));
        let b: Books = pairs
            .iter()
            .flat_map(|[x, y]| {
                books(&[(x, &[], &[(0.40, 10_000.0)]), (y, &[(0.50, 10_000.0)], &[])])
            })
            .collect();
        let buy = |mut tied: Tied| {
            let mut e = Engine::default();
            let mut stakes = Vec::new();
            for s in 0..=60 {
                let found = if s == 0 { sets.to_vec() } else { vec![] };
                for event in e.look(at(s * 1000), &b, found, &HashSet::new(), &tied) {
                    if let Event::Arrived(p) = event {
                        let cost = p.legs.iter().map(|l| l.cost + l.fee).sum::<f64>();
                        tied.add(&p.set.game, &p.set.id, cost);
                        stakes.push((p.set.id, cost));
                    }
                }
            }
            stakes
        };
        // $250 in each of two sets, then the match is full.
        let stakes = buy(Tied::default());
        assert_eq!(stakes.len(), 2, "{stakes:?}");
        assert_ne!(stakes[0].0, stakes[1].0);
        assert!(stakes.iter().all(|(_, s)| *s <= MAX_SET && *s > 249.0));
        // With $1,900 elsewhere only $100 are left.
        let mut other = Tied::default();
        other.add("x", "y", 1_900.0);
        let stakes = buy(other);
        assert_eq!(stakes.len(), 1, "{stakes:?}");
        assert!(stakes[0].1 <= 100.0 && stakes[0].1 > 99.0);
    }

    #[test]
    fn two_sets_share_one_level() {
        // Both sets need the same 30 shares of a.
        let b = books(&[
            ("a", &[], &[(0.40, 30.0)]),
            ("b", &[(0.50, 100.0)], &[]),
            ("c", &[(0.55, 100.0)], &[]),
        ]);
        let mut e = Engine::default();
        let mut events = look(
            &mut e,
            0,
            &b,
            vec![set(), sample_set("m", &[("a", 0), ("c", 1)])],
        );
        for s in 1..=20 {
            events.extend(look(&mut e, s * 1000, &b, vec![]));
        }
        let all = purchases(&events);
        assert_eq!(all.len(), 1);
        // The larger profit goes first: No of c costs 45c.
        assert_eq!(all[0].legs[1].leg.token, "c");
        assert_eq!(all[0].matched(), 30.0);
    }

    #[test]
    fn fresh_shares_can_be_bought_after_another_wait() {
        let mut e = Engine::default();
        run(&mut e, &gap(50.0), 0..=7);
        // 30 more shares appear on both levels.
        let more = gap(80.0);
        let mut events = Vec::new();
        for s in 8..=15 {
            events.extend(look(&mut e, s * 1000, &more, vec![]));
        }
        assert_eq!(purchases(&events)[0].planned_shares, 30.0);
        // Somebody takes everything; what is offered after that is new.
        look(
            &mut e,
            16_000,
            &books(&[("a", &[], &[]), ("b", &[], &[])]),
            vec![],
        );
        assert_eq!(purchases(&run(&mut e, &gap(40.0), 17..=24)).len(), 1);
        // After a restart the used levels are still known.
        let used: Vec<(Spot, f64)> = purchases(&events)[0]
            .legs
            .iter()
            .flat_map(|l| l.used.clone())
            .collect();
        let mut e = Engine::new(5, used);
        let events = run(&mut e, &gap(30.0), 0..=10);
        assert!(purchases(&events).is_empty());
    }

    #[test]
    fn the_fast_variant_is_valued_two_seconds_later() {
        let mut e = Engine::default();
        look(&mut e, 0, &gap(50.0), vec![set()]);
        // b is gone; the 50 shares of a are sold at 38c.
        let later = books(&[("a", &[(0.38, 100.0)], &[(0.40, 50.0)])]);
        let events = look(&mut e, 2_000, &later, vec![]);
        let fast = events.iter().find_map(|e| match e {
            Event::Fast {
                planned, result, ..
            } => Some((*planned, *result)),
            _ => None,
        });
        let (planned, result) = fast.unwrap();
        assert!((planned - 5.0).abs() < 1e-9);
        assert!((result + 1.0).abs() < 1e-9);
    }

    fn results(games: usize, each: usize, pnl: f64) -> Vec<(String, f64)> {
        (0..games * each)
            .map(|i| (format!("m{}", i % games), pnl))
            .collect()
    }

    #[test]
    fn verdict_follows_the_registration() {
        let good = results(30, 2, 5.0);
        assert_eq!(verdict(12, &good).text, "PASS");
        assert!(verdict(11, &good).text.starts_with("inconclusive"));
        assert!(verdict(14, &results(20, 3, 9.0))
            .text
            .contains("fewer than 40"));
        assert!(verdict(14, &results(30, 1, 9.0))
            .text
            .contains("fewer than 40"));
        assert!(verdict(14, &results(30, 2, 3.0)).text.contains("net below"));
        // One lucky match carries everything.
        let mut lucky = results(30, 2, -1.0);
        lucky.push(("best".to_owned(), 400.0));
        let v = verdict(14, &lucky);
        assert!(v.text.contains("interval"), "{}", v.text);
        assert_eq!(v.without_best, -60.0);
    }
}
