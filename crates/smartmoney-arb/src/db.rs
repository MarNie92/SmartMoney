//! Own SQLite file, separate from the daemon's database.

use crate::engine::Outcome;
use crate::matching::Pair;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::path::Path;
use std::time::Duration;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS days (
    day TEXT PRIMARY KEY, scans INTEGER NOT NULL DEFAULT 0,
    errors INTEGER NOT NULL DEFAULT 0, max_pairs INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS pairs (
    event TEXT PRIMARY KEY, slug TEXT NOT NULL, title TEXT NOT NULL,
    kalshi_title TEXT NOT NULL, league TEXT NOT NULL, start_ts INTEGER NOT NULL,
    first_seen INTEGER NOT NULL, verified_at INTEGER,
    best_edge REAL, edge_sum REAL NOT NULL DEFAULT 0, edge_n INTEGER NOT NULL DEFAULT 0,
    poly_rules TEXT NOT NULL, kalshi_rules TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS gaps (
    id INTEGER PRIMARY KEY, event TEXT NOT NULL, leg TEXT NOT NULL,
    first_ts INTEGER NOT NULL, last_ts INTEGER NOT NULL, scans INTEGER NOT NULL,
    max_profit REAL NOT NULL, stake REAL NOT NULL, in_play INTEGER NOT NULL,
    verified INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS entries (
    event TEXT PRIMARY KEY, leg TEXT NOT NULL, decided_at INTEGER NOT NULL,
    in_play INTEGER NOT NULL, condition_id TEXT NOT NULL, poly_index INTEGER NOT NULL,
    ticker TEXT NOT NULL, kalshi_yes INTEGER NOT NULL,
    planned_shares REAL NOT NULL, planned_profit REAL NOT NULL,
    poly_shares REAL NOT NULL, poly_cost REAL NOT NULL,
    kalshi_shares REAL NOT NULL, kalshi_cost REAL NOT NULL,
    poly_payout REAL, kalshi_payout REAL, pnl REAL, settled_at INTEGER);
";

pub struct Db {
    pub pool: SqlitePool,
}

/// A simulated purchase of both legs.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Entry {
    pub event: String,
    pub leg: String,
    pub decided_at: i64,
    pub in_play: bool,
    pub condition_id: String,
    pub poly_index: i64,
    pub ticker: String,
    pub kalshi_yes: bool,
    pub planned_shares: f64,
    pub planned_profit: f64,
    pub poly_shares: f64,
    pub poly_cost: f64,
    pub kalshi_shares: f64,
    pub kalshi_cost: f64,
    pub poly_payout: Option<f64>,
    pub kalshi_payout: Option<f64>,
    pub pnl: Option<f64>,
    pub settled_at: Option<i64>,
}

/// Consecutive scans in which one combination was profitable.
#[derive(Debug, Clone, PartialEq)]
pub struct Gap {
    pub event: String,
    pub leg: String,
    pub first_ts: i64,
    pub last_ts: i64,
    pub scans: i64,
    pub max_profit: f64,
    pub stake: f64,
    pub in_play: bool,
    pub verified: bool,
}

fn day_of(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

impl Db {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        Self::init(
            SqlitePoolOptions::new()
                .max_connections(2)
                .connect_with(options)
                .await?,
        )
        .await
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
    pub async fn started_at(&self, now: i64) -> anyhow::Result<i64> {
        sqlx::query("INSERT OR IGNORE INTO meta (key, value) VALUES ('started_at', ?)")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'started_at'")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub async fn count_scan(&self, ts: i64, ok: bool, pairs: usize) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO days (day, scans, errors, max_pairs) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (day) DO UPDATE SET scans = scans + ?2, errors = errors + ?3,
                 max_pairs = MAX(max_pairs, ?4)",
        )
        .bind(day_of(ts))
        .bind(i64::from(ok))
        .bind(i64::from(!ok))
        .bind(pairs as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert a pair; returns whether it was verified earlier (restart).
    pub async fn add_pair(&self, p: &Pair, now: i64) -> anyhow::Result<bool> {
        let rules: Vec<&str> = p.props.iter().map(|x| x.kalshi.rules.as_str()).collect();
        sqlx::query(
            "INSERT OR IGNORE INTO pairs (event, slug, title, kalshi_title, league, start_ts,
                 first_seen, poly_rules, kalshi_rules) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&p.event)
        .bind(&p.slug)
        .bind(&p.title)
        .bind(&p.kalshi_title)
        .bind(&p.league)
        .bind(p.start)
        .bind(now)
        .bind(&p.poly_rules)
        .bind(rules.first().copied().unwrap_or_default())
        .execute(&self.pool)
        .await?;
        let verified: Option<i64> =
            sqlx::query_scalar("SELECT verified_at FROM pairs WHERE event = ?")
                .bind(&p.event)
                .fetch_one(&self.pool)
                .await?;
        Ok(verified.is_some())
    }

    pub async fn verify(&self, event: &str, now: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE pairs SET verified_at = ? WHERE event = ? AND verified_at IS NULL")
            .bind(now)
            .bind(event)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Add observed top-of-book edges (best, sum, count) to a pair.
    pub async fn add_edges(
        &self,
        event: &str,
        best: f64,
        sum: f64,
        count: i64,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE pairs SET best_edge = MAX(COALESCE(best_edge, -9), ?),
                 edge_sum = edge_sum + ?, edge_n = edge_n + ? WHERE event = ?",
        )
        .bind(best)
        .bind(sum)
        .bind(count)
        .bind(event)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn add_gap(&self, g: &Gap) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO gaps (event, leg, first_ts, last_ts, scans, max_profit, stake,
                 in_play, verified) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&g.event)
        .bind(&g.leg)
        .bind(g.first_ts)
        .bind(g.last_ts)
        .bind(g.scans)
        .bind(g.max_profit)
        .bind(g.stake)
        .bind(g.in_play)
        .bind(g.verified)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn add_entry(&self, e: &Entry) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO entries (event, leg, decided_at, in_play, condition_id,
                 poly_index, ticker, kalshi_yes, planned_shares, planned_profit, poly_shares,
                 poly_cost, kalshi_shares, kalshi_cost)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&e.event)
        .bind(&e.leg)
        .bind(e.decided_at)
        .bind(e.in_play)
        .bind(&e.condition_id)
        .bind(e.poly_index)
        .bind(&e.ticker)
        .bind(e.kalshi_yes)
        .bind(e.planned_shares)
        .bind(e.planned_profit)
        .bind(e.poly_shares)
        .bind(e.poly_cost)
        .bind(e.kalshi_shares)
        .bind(e.kalshi_cost)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn entries(&self) -> anyhow::Result<Vec<Entry>> {
        Ok(
            sqlx::query_as("SELECT * FROM entries ORDER BY decided_at, event")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Book the payouts of both legs (USDC per share held).
    pub async fn settle(&self, e: &Entry, poly: f64, kalshi: f64, now: i64) -> anyhow::Result<f64> {
        let pnl = e.poly_shares * poly + e.kalshi_shares * kalshi - e.poly_cost - e.kalshi_cost;
        sqlx::query(
            "UPDATE entries SET poly_payout = ?, kalshi_payout = ?, pnl = ?, settled_at = ?
             WHERE event = ? AND settled_at IS NULL",
        )
        .bind(poly)
        .bind(kalshi)
        .bind(pnl)
        .bind(now)
        .bind(&e.event)
        .execute(&self.pool)
        .await?;
        Ok(pnl)
    }

    /// Days with at least `min_scans` successful scans.
    pub async fn full_days(&self, min_scans: i64) -> anyhow::Result<usize> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM days WHERE scans >= ?")
            .bind(min_scans)
            .fetch_one(&self.pool)
            .await?;
        Ok(n as usize)
    }
}

impl Entry {
    /// Settled result for the verdict.
    pub fn outcome(&self) -> Option<Outcome> {
        Some(Outcome {
            pnl: self.pnl?,
            both_lost: self.poly_payout? < 0.01 && self.kalshi_payout? < 0.01,
        })
    }

    pub fn cost(&self) -> f64 {
        self.poly_cost + self.kalshi_cost
    }
}

/// Largest amount tied up at the same time.
pub fn peak_capital(entries: &[Entry]) -> f64 {
    entries
        .iter()
        .map(|at| {
            entries
                .iter()
                .filter(|e| {
                    e.decided_at <= at.decided_at && e.settled_at.is_none_or(|s| s > at.decided_at)
                })
                .map(Entry::cost)
                .sum()
        })
        .fold(0.0, f64::max)
}

#[cfg(test)]
pub(crate) fn sample_entry(event: &str) -> Entry {
    Entry {
        event: event.into(),
        leg: "x".into(),
        decided_at: 100,
        in_play: false,
        condition_id: "0x1".into(),
        poly_index: 0,
        ticker: "T".into(),
        kalshi_yes: false,
        planned_shares: 100.0,
        planned_profit: 3.0,
        poly_shares: 100.0,
        poly_cost: 50.0,
        kalshi_shares: 100.0,
        kalshi_cost: 47.0,
        poly_payout: None,
        kalshi_payout: None,
        pnl: None,
        settled_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restarts_keep_the_start_and_one_entry_per_match() {
        let db = Db::in_memory().await.unwrap();
        assert_eq!(db.started_at(10).await.unwrap(), 10);
        assert_eq!(db.started_at(99).await.unwrap(), 10);
        db.add_entry(&sample_entry("A")).await.unwrap();
        let mut again = sample_entry("A");
        again.poly_cost = 1.0;
        db.add_entry(&again).await.unwrap();
        let e = db.entries().await.unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].poly_cost, 50.0);
    }

    #[tokio::test]
    async fn settlement_books_what_both_legs_paid() {
        let db = Db::in_memory().await.unwrap();
        for id in ["good", "bad", "short"] {
            let mut e = sample_entry(id);
            if id == "short" {
                e.kalshi_shares = 0.0;
                e.kalshi_cost = 0.0;
            }
            db.add_entry(&e).await.unwrap();
        }
        let all = db.entries().await.unwrap();
        let get = |id: &str| all.iter().find(|e| e.event == id).unwrap();
        assert!((db.settle(get("good"), 1.0, 0.0, 200).await.unwrap() - 3.0).abs() < 1e-9);
        assert!((db.settle(get("bad"), 0.0, 0.0, 200).await.unwrap() + 97.0).abs() < 1e-9);
        // The missing leg leaves an open bet, here lost.
        assert!((db.settle(get("short"), 0.0, 1.0, 200).await.unwrap() + 50.0).abs() < 1e-9);
        let after = db.entries().await.unwrap();
        let bad = after.iter().find(|e| e.event == "bad").unwrap();
        assert!(bad.outcome().unwrap().both_lost);
    }

    #[tokio::test]
    async fn scans_are_counted_per_day() {
        let db = Db::in_memory().await.unwrap();
        for _ in 0..3 {
            db.count_scan(86_400, true, 5).await.unwrap();
        }
        db.count_scan(86_400, false, 9).await.unwrap();
        db.count_scan(2 * 86_400, true, 1).await.unwrap();
        assert_eq!(db.full_days(3).await.unwrap(), 1);
        assert_eq!(db.full_days(1).await.unwrap(), 2);
    }

    #[test]
    fn peak_capital_counts_overlapping_entries() {
        let at = |from, to| Entry {
            decided_at: from,
            settled_at: Some(to),
            ..sample_entry("x")
        };
        assert_eq!(peak_capital(&[at(0, 10), at(5, 20), at(30, 40)]), 194.0);
    }
}
