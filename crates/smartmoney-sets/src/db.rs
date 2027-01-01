//! Own SQLite file, separate from the daemon's database.

use crate::engine::{Event, Gap, Leg, Position, Purchase, Set, Spot, Tied};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

pub const BLOCK_SECONDS: i64 = 86_400;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS blocks (
    block INTEGER PRIMARY KEY, covered REAL NOT NULL DEFAULT 0,
    looks INTEGER NOT NULL DEFAULT 0, errors INTEGER NOT NULL DEFAULT 0,
    max_games INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS gaps (
    id INTEGER PRIMARY KEY, game TEXT NOT NULL, title TEXT NOT NULL,
    start_ts INTEGER NOT NULL, first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL,
    sets INTEGER NOT NULL, profit REAL NOT NULL, stake REAL NOT NULL, best TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS fast (
    id INTEGER PRIMARY KEY, game TEXT NOT NULL, sent_ms INTEGER NOT NULL,
    planned REAL NOT NULL, result REAL NOT NULL);
CREATE TABLE IF NOT EXISTS purchases (
    id INTEGER PRIMARY KEY, set_id TEXT NOT NULL, game TEXT NOT NULL, title TEXT NOT NULL,
    start_ts INTEGER NOT NULL, seen_ms INTEGER NOT NULL, sent_ms INTEGER NOT NULL,
    filled_ms INTEGER NOT NULL, planned_shares REAL NOT NULL, planned_profit REAL NOT NULL,
    rejected INTEGER NOT NULL, settled_at INTEGER);
CREATE TABLE IF NOT EXISTS positions (
    purchase INTEGER NOT NULL, leg INTEGER NOT NULL, condition_id TEXT NOT NULL,
    token TEXT NOT NULL, outcome INTEGER NOT NULL, rate REAL NOT NULL, label TEXT NOT NULL,
    limit_price REAL NOT NULL, shares REAL NOT NULL, cost REAL NOT NULL, fee REAL NOT NULL,
    used TEXT NOT NULL, sold REAL NOT NULL DEFAULT 0, proceeds REAL NOT NULL DEFAULT 0,
    payout REAL, PRIMARY KEY (purchase, leg));
";

pub struct Db {
    pool: SqlitePool,
}

/// 24 hours of the run.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub number: i64,
    /// Share of its time in which near matches were watched.
    pub watched: f64,
    pub looks: i64,
    pub errors: i64,
    /// Most matches watched at once.
    pub games: i64,
}

/// One outcome of a stored purchase.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub position: Position,
    pub sold: f64,
    pub proceeds: f64,
    /// What one share paid at settlement.
    pub payout: Option<f64>,
}

impl Held {
    pub fn kept(&self) -> f64 {
        self.position.shares - self.sold
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub purchase: Purchase,
    pub legs: Vec<Held>,
    pub settled_at: Option<i64>,
}

impl Stored {
    /// Money spent and not recovered by sales.
    pub fn stake(&self) -> f64 {
        self.legs
            .iter()
            .map(|l| l.position.cost + l.position.fee - l.proceeds)
            .sum()
    }

    pub fn filled(&self) -> bool {
        self.legs.iter().any(|l| l.position.shares > 0.0)
    }

    /// Result, once every share still held has paid.
    pub fn pnl(&self) -> Option<f64> {
        let paid: Option<f64> = self
            .legs
            .iter()
            .map(|l| match l.payout {
                _ if l.kept() < 1e-9 => Some(0.0),
                p => p.map(|p| p * l.kept()),
            })
            .sum();
        paid.map(|p| p - self.stake())
    }

    /// Registered value of a purchase that never settled: complete sets at
    /// cost, single shares at zero.
    pub fn fallback(&self) -> f64 {
        let matched = self.purchase.matched();
        let complete: f64 = self
            .legs
            .iter()
            .filter(|l| l.position.shares > 0.0)
            .map(|l| (l.position.cost + l.position.fee) * matched / l.position.shares)
            .sum();
        complete - self.stake()
    }

    /// The complete sets paid less than $1 each.
    pub fn broken(&self) -> bool {
        let pays: Option<f64> = self.legs.iter().map(|l| l.payout).sum();
        self.purchase.matched() > 0.0 && pays.is_some_and(|p| p < 1.0 - 1e-6)
    }
}

fn levels_to_text(used: &[(Spot, f64)]) -> String {
    let rows: Vec<_> = used.iter().map(|(s, n)| (s.ask, s.tick, n)).collect();
    serde_json::to_string(&rows).unwrap_or_default()
}

fn text_to_levels(token: &str, text: &str) -> Vec<(Spot, f64)> {
    let rows: Vec<(bool, i64, f64)> = serde_json::from_str(text).unwrap_or_default();
    rows.into_iter()
        .map(|(ask, tick, n)| {
            let token = token.to_owned();
            (Spot { token, ask, tick }, n)
        })
        .collect()
}

impl Db {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        Self::init(pool).await
    }

    pub async fn in_memory() -> anyhow::Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        Self::init(pool).await
    }

    async fn init(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        Ok(Self { pool })
    }

    /// Start of the run; the first call fixes it, so restarts resume.
    pub async fn start(&self, now: i64) -> anyhow::Result<i64> {
        sqlx::query("INSERT OR IGNORE INTO meta (key, value) VALUES ('started_at', ?)")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(self.started_at().await?.unwrap_or(now))
    }

    pub async fn started_at(&self) -> anyhow::Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'started_at'")
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    /// Add watched seconds, looks and failures to a 24-hour block.
    pub async fn add_looks(
        &self,
        block: i64,
        covered: f64,
        looks: i64,
        errors: i64,
        games: usize,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO blocks (block, covered, looks, errors, max_games)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (block) DO UPDATE SET covered = covered + ?2, looks = looks + ?3,
                 errors = errors + ?4, max_games = MAX(max_games, ?5)",
        )
        .bind(block)
        .bind(covered)
        .bind(looks)
        .bind(errors)
        .bind(games as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn blocks(&self) -> anyhow::Result<Vec<Block>> {
        let rows = sqlx::query("SELECT * FROM blocks ORDER BY block")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| Block {
                number: r.get("block"),
                watched: r.get::<f64, _>("covered") / BLOCK_SECONDS as f64,
                looks: r.get("looks"),
                errors: r.get("errors"),
                games: r.get("max_games"),
            })
            .collect())
    }

    pub async fn store(&self, event: &Event) -> anyhow::Result<()> {
        match event {
            Event::Arrived(p) => self.add_purchase(p).await,
            Event::Gap(g) => self.add_gap(g).await,
            Event::Sold {
                purchase,
                leg,
                shares,
                proceeds,
            } => {
                sqlx::query(
                    "UPDATE positions SET sold = sold + ?, proceeds = proceeds + ?
                     WHERE purchase = ? AND leg = ?",
                )
                .bind(shares)
                .bind(proceeds)
                .bind(purchase)
                .bind(*leg as i64)
                .execute(&self.pool)
                .await?;
                Ok(())
            }
            Event::Fast {
                game,
                at,
                planned,
                result,
            } => {
                sqlx::query(
                    "INSERT INTO fast (game, sent_ms, planned, result) VALUES (?, ?, ?, ?)",
                )
                .bind(game)
                .bind(at)
                .bind(planned)
                .bind(result)
                .execute(&self.pool)
                .await?;
                Ok(())
            }
        }
    }

    async fn add_gap(&self, g: &Gap) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO gaps (game, title, start_ts, first_ms, last_ms, sets, profit, stake, best)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&g.game)
        .bind(&g.title)
        .bind(g.start)
        .bind(g.first)
        .bind(g.last)
        .bind(g.sets as i64)
        .bind(g.profit)
        .bind(g.stake)
        .bind(&g.best)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn add_purchase(&self, p: &Purchase) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO purchases (id, set_id, game, title, start_ts, seen_ms, sent_ms,
                 filled_ms, planned_shares, planned_profit, rejected)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(p.id)
        .bind(&p.set.id)
        .bind(&p.set.game)
        .bind(&p.set.title)
        .bind(p.set.start)
        .bind(p.seen)
        .bind(p.sent)
        .bind(p.filled)
        .bind(p.planned_shares)
        .bind(p.planned_profit)
        .bind(p.rejected)
        .execute(&mut *tx)
        .await?;
        for (i, l) in p.legs.iter().enumerate() {
            sqlx::query(
                "INSERT INTO positions (purchase, leg, condition_id, token, outcome, rate, label,
                     limit_price, shares, cost, fee, used)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(p.id)
            .bind(i as i64)
            .bind(&l.leg.condition)
            .bind(&l.leg.token)
            .bind(l.leg.outcome as i64)
            .bind(l.leg.rate)
            .bind(&l.leg.label)
            .bind(l.limit)
            .bind(l.shares)
            .bind(l.cost)
            .bind(l.fee)
            .bind(levels_to_text(&l.used))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// All orders, oldest first.
    pub async fn purchases(&self) -> anyhow::Result<Vec<Stored>> {
        let mut legs: HashMap<i64, Vec<Held>> = HashMap::new();
        for r in sqlx::query("SELECT * FROM positions ORDER BY purchase, leg")
            .fetch_all(&self.pool)
            .await?
        {
            legs.entry(r.get("purchase")).or_default().push(held(&r));
        }
        let rows = sqlx::query("SELECT * FROM purchases ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let id: i64 = r.get("id");
                let legs = legs.remove(&id).unwrap_or_default();
                Stored {
                    purchase: purchase(id, r, &legs),
                    legs,
                    settled_at: r.get("settled_at"),
                }
            })
            .collect())
    }

    /// Money in unsettled purchases.
    pub async fn tied(&self) -> anyhow::Result<Tied> {
        let rows: Vec<(String, String, f64)> = sqlx::query_as(
            "SELECT p.game, p.set_id, SUM(l.cost + l.fee - l.proceeds) FROM purchases p
             JOIN positions l ON l.purchase = p.id
             WHERE p.settled_at IS NULL GROUP BY p.game, p.set_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut tied = Tied::default();
        for (game, set, usd) in rows {
            tied.add(&game, &set, usd);
        }
        Ok(tied)
    }

    /// Next free purchase id and the book levels of unsettled purchases.
    pub async fn resume(&self) -> anyhow::Result<(i64, Vec<(Spot, f64)>)> {
        let all = self.purchases().await?;
        let next = all.last().map_or(1, |s| s.purchase.id + 1);
        let used = all
            .into_iter()
            .filter(|s| s.settled_at.is_none())
            .flat_map(|s| s.purchase.legs)
            .flat_map(|l| l.used)
            .collect();
        Ok((next, used))
    }

    /// Markets that still have to pay.
    pub async fn unpaid(&self) -> anyhow::Result<BTreeSet<String>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT l.condition_id FROM positions l
             JOIN purchases p ON p.id = l.purchase
             WHERE p.settled_at IS NULL AND l.payout IS NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Book what a market paid per share of outcome 0 and 1.
    pub async fn pay(&self, condition: &str, payout: [f64; 2]) -> anyhow::Result<()> {
        for (outcome, usd) in payout.iter().enumerate() {
            sqlx::query(
                "UPDATE positions SET payout = ?
                 WHERE condition_id = ? AND outcome = ? AND payout IS NULL",
            )
            .bind(usd)
            .bind(condition)
            .bind(outcome as i64)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// Close purchases whose markets have all paid. Returns them and how
    /// many are still open.
    pub async fn settle(&self, now: i64) -> anyhow::Result<(Vec<Stored>, usize)> {
        let (mut done, mut open) = (Vec::new(), 0);
        for s in self.purchases().await? {
            if s.settled_at.is_some() {
                continue;
            }
            // Empty orders have nothing to wait for. Others wait for all
            // markets, also of legs sold again, to see whether the set held.
            if s.filled() && s.legs.iter().any(|l| l.payout.is_none()) {
                open += 1;
                continue;
            }
            sqlx::query("UPDATE purchases SET settled_at = ? WHERE id = ?")
                .bind(now)
                .bind(s.purchase.id)
                .execute(&self.pool)
                .await?;
            done.push(s);
        }
        Ok((done, open))
    }

    pub async fn gaps(&self) -> anyhow::Result<Vec<Gap>> {
        let rows = sqlx::query("SELECT * FROM gaps ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| Gap {
                game: r.get("game"),
                title: r.get("title"),
                start: r.get("start_ts"),
                first: r.get("first_ms"),
                last: r.get("last_ms"),
                sets: r.get::<i64, _>("sets") as usize,
                profit: r.get("profit"),
                stake: r.get("stake"),
                best: r.get("best"),
            })
            .collect())
    }

    /// Number, planned and estimated result of the fast variant.
    pub async fn fast(&self) -> anyhow::Result<(i64, f64, f64)> {
        Ok(sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(planned), 0.0), COALESCE(SUM(result), 0.0) FROM fast",
        )
        .fetch_one(&self.pool)
        .await?)
    }
}

fn held(r: &SqliteRow) -> Held {
    let token: String = r.get("token");
    Held {
        position: Position {
            limit: r.get("limit_price"),
            shares: r.get("shares"),
            cost: r.get("cost"),
            fee: r.get("fee"),
            used: text_to_levels(&token, &r.get::<String, _>("used")),
            leg: Leg {
                condition: r.get("condition_id"),
                token,
                outcome: r.get::<i64, _>("outcome") as usize,
                rate: r.get("rate"),
                label: r.get("label"),
            },
        },
        sold: r.get("sold"),
        proceeds: r.get("proceeds"),
        payout: r.get("payout"),
    }
}

fn purchase(id: i64, r: &SqliteRow, legs: &[Held]) -> Purchase {
    Purchase {
        id,
        set: Set {
            id: r.get("set_id"),
            game: r.get("game"),
            title: r.get("title"),
            start: r.get("start_ts"),
            legs: legs.iter().map(|l| l.position.leg.clone()).collect(),
        },
        seen: r.get("seen_ms"),
        sent: r.get("sent_ms"),
        filled: r.get("filled_ms"),
        planned_shares: r.get("planned_shares"),
        planned_profit: r.get("planned_profit"),
        rejected: r.get("rejected"),
        legs: legs.iter().map(|l| l.position.clone()).collect(),
    }
}

/// Largest amount tied up at the same time.
pub fn peak_capital(all: &[Stored]) -> f64 {
    all.iter()
        .map(|at| {
            let now = at.purchase.filled;
            all.iter()
                .filter(|s| s.purchase.filled <= now && s.settled_at.is_none_or(|t| t * 1000 > now))
                .map(Stored::stake)
                .sum()
        })
        .fold(0.0, f64::max)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::sample_set;

    /// Yes of `a` at 40c and No of `b` at 50c, 1c fee each.
    pub(crate) fn sample(id: i64, game: &str, shares: [f64; 2]) -> Purchase {
        let set = sample_set(game, &[("a", 0), ("b", 1)]);
        let legs = set
            .legs
            .iter()
            .zip(shares)
            .zip([0.40, 0.50])
            .map(|((leg, n), price)| Position {
                leg: leg.clone(),
                limit: price,
                shares: n,
                cost: n * price,
                fee: n * 0.01,
                used: vec![(
                    Spot {
                        token: leg.token.clone(),
                        ask: leg.outcome == 0,
                        tick: 40_000,
                    },
                    n,
                )],
            })
            .collect();
        Purchase {
            id,
            set,
            seen: 1_000,
            sent: 6_000,
            filled: 8_000,
            planned_shares: 100.0,
            planned_profit: 8.0,
            rejected: false,
            legs,
        }
    }

    async fn one(shares: [f64; 2]) -> Db {
        let db = Db::in_memory().await.unwrap();
        db.store(&Event::Arrived(sample(1, "m", shares)))
            .await
            .unwrap();
        db
    }

    #[tokio::test]
    async fn purchases_survive_a_restart() {
        let db = one([100.0, 100.0]).await;
        let stored = &db.purchases().await.unwrap()[0];
        assert_eq!(stored.purchase, sample(1, "m", [100.0, 100.0]));
        let (next, used) = db.resume().await.unwrap();
        assert_eq!(next, 2);
        assert_eq!(used.len(), 2);
        assert_eq!(used[1].0.token, "b");
        assert!(!used[1].0.ask);
        let tied = db.tied().await.unwrap();
        assert!((tied.total - 92.0).abs() < 1e-9);
        assert!((tied.games["m"] - 92.0).abs() < 1e-9);
        assert!((tied.sets["a:0b:1"] - 92.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn a_complete_set_earns_the_difference() {
        let db = one([100.0, 100.0]).await;
        db.pay("0xa", [1.0, 0.0]).await.unwrap();
        let (done, open) = db.settle(50).await.unwrap();
        assert_eq!((done.len(), open), (0, 1));
        db.pay("0xb", [1.0, 0.0]).await.unwrap();
        let (done, open) = db.settle(60).await.unwrap();
        assert_eq!((done.len(), open), (1, 0));
        // Yes of a paid, No of b did not: 100 - 90 - 2.
        assert!((done[0].pnl().unwrap() - 8.0).abs() < 1e-9);
        assert!(!done[0].broken());
        assert_eq!(db.tied().await.unwrap(), Tied::default());
        assert!(db.unpaid().await.unwrap().is_empty());
        assert!(db.resume().await.unwrap().1.is_empty());
    }

    #[tokio::test]
    async fn both_outcomes_can_pay_or_neither() {
        for (b, pnl, broken) in [([0.0, 1.0], 108.0, false), ([1.0, 0.0], -92.0, true)] {
            let db = one([100.0, 100.0]).await;
            let a = if broken { [0.0, 1.0] } else { [1.0, 0.0] };
            db.pay("0xa", a).await.unwrap();
            db.pay("0xb", b).await.unwrap();
            let s = db.settle(60).await.unwrap().0.remove(0);
            assert!((s.pnl().unwrap() - pnl).abs() < 1e-9, "{:?}", s.pnl());
            assert_eq!(s.broken(), broken);
        }
    }

    #[tokio::test]
    async fn sold_leftovers_reduce_the_loss() {
        let db = one([100.0, 40.0]).await;
        db.store(&Event::Sold {
            purchase: 1,
            leg: 0,
            shares: 60.0,
            proceeds: 22.0,
        })
        .await
        .unwrap();
        let s = db.purchases().await.unwrap().remove(0);
        // 40 complete sets at 92c; the 60 sold shares lost 24.60 - 22.
        assert!((s.stake() - (41.0 + 20.4 - 22.0)).abs() < 1e-9);
        assert!((s.fallback() + 2.6).abs() < 1e-9);
        db.pay("0xa", [0.0, 1.0]).await.unwrap();
        db.pay("0xb", [0.0, 1.0]).await.unwrap();
        let s = db.settle(60).await.unwrap().0.remove(0);
        assert!((s.pnl().unwrap() - (40.0 - 39.4)).abs() < 1e-9);
    }

    #[tokio::test]
    async fn unsettled_single_shares_count_as_lost() {
        let db = one([100.0, 0.0]).await;
        let s = db.purchases().await.unwrap().remove(0);
        assert_eq!(s.pnl(), None);
        assert!((s.fallback() + 41.0).abs() < 1e-9);
        assert!(!s.broken());
    }

    #[tokio::test]
    async fn empty_orders_need_no_settlement() {
        let db = one([0.0, 0.0]).await;
        let (done, open) = db.settle(9).await.unwrap();
        assert_eq!((done.len(), open), (1, 0));
        assert!(!done[0].filled());
        assert_eq!(done[0].pnl(), Some(0.0));
        assert_eq!(done[0].fallback(), 0.0);
    }

    #[tokio::test]
    async fn watched_time_adds_up_per_block() {
        let db = Db::in_memory().await.unwrap();
        assert_eq!(db.start(10).await.unwrap(), 10);
        assert_eq!(db.start(99).await.unwrap(), 10);
        db.add_looks(0, 43_200.0, 5, 1, 7).await.unwrap();
        db.add_looks(0, 21_600.0, 5, 0, 3).await.unwrap();
        db.add_looks(1, 1.0, 1, 0, 1).await.unwrap();
        let blocks = db.blocks().await.unwrap();
        let first = Block {
            number: 0,
            watched: 0.75,
            looks: 10,
            errors: 1,
            games: 7,
        };
        assert_eq!(blocks[0], first);
        assert_eq!(blocks.len(), 2);
    }

    #[tokio::test]
    async fn peak_capital_counts_overlapping_purchases() {
        let at = |id, filled: i64, settled: Option<i64>| {
            let mut p = sample(id, "m", [100.0, 100.0]);
            p.filled = filled * 1000;
            let legs = p
                .legs
                .iter()
                .map(|l| Held {
                    position: l.clone(),
                    sold: 0.0,
                    proceeds: 0.0,
                    payout: None,
                })
                .collect();
            Stored {
                purchase: p,
                legs,
                settled_at: settled,
            }
        };
        let all = [at(1, 0, Some(10)), at(2, 5, Some(20)), at(3, 30, None)];
        assert!((peak_capital(&all) - 184.0).abs() < 1e-9);
    }
}
