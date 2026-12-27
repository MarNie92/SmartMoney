//! Persistence of the paper market-making test ("rewards20").

use crate::{Result, Store};

#[derive(Debug, Clone, PartialEq)]
pub struct NewMmMarket {
    pub condition_id: String,
    pub event_slug: Option<String>,
    pub question: Option<String>,
    pub token_id: String,
    pub end_date: i64,
    pub fee_rate: f64,
    pub min_size: f64,
    pub max_spread: f64,
    pub rate_per_day: f64,
    pub est_reward: f64,
    pub est_adverse: f64,
    pub entered_at: i64,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct MmMarket {
    pub id: i64,
    pub condition_id: String,
    pub event_slug: Option<String>,
    pub question: Option<String>,
    pub token_id: String,
    pub end_date: i64,
    pub fee_rate: f64,
    pub min_size: f64,
    pub max_spread: f64,
    pub rate_per_day: f64,
    pub est_reward: f64,
    pub est_adverse: f64,
    /// 'active', 'closing' or 'done'.
    pub status: String,
    pub close_after: Option<i64>,
    pub exit_reason: Option<String>,
    pub entered_at: i64,
    pub done_at: Option<i64>,
    pub inventory: f64,
    pub cash: f64,
    pub fees_usd: f64,
    pub reward_usd: f64,
    pub inventory_value: f64,
    pub minutes: i64,
    pub scored_minutes: i64,
}

impl MmMarket {
    /// Trading result after fees, inventory at liquidation value.
    pub fn trading_pnl(&self) -> f64 {
        self.cash + self.inventory_value
    }

    pub fn net(&self) -> f64 {
        self.reward_usd + self.trading_pnl()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MmFill {
    pub ts: i64,
    pub kind: &'static str,
    pub buy: bool,
    pub price: f64,
    pub shares: f64,
    pub fee_usd: f64,
}

/// End-of-day figures, cumulative since the market was entered.
#[derive(Debug, Clone, Copy, PartialEq, sqlx::FromRow)]
pub struct MmDay {
    pub market_id: i64,
    pub day: i64,
    pub reward_usd: f64,
    pub net_usd: f64,
    pub minutes: i64,
}

impl Store {
    /// Enter a market. Returns `None` when it was entered before.
    pub async fn insert_mm_market(&self, m: &NewMmMarket) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar(
            "INSERT INTO mm_markets (
                condition_id, event_slug, question, token_id, end_date, fee_rate,
                min_size, max_spread, rate_per_day, est_reward, est_adverse, entered_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (condition_id) DO NOTHING RETURNING id",
        )
        .bind(&m.condition_id)
        .bind(&m.event_slug)
        .bind(&m.question)
        .bind(&m.token_id)
        .bind(m.end_date)
        .bind(m.fee_rate)
        .bind(m.min_size)
        .bind(m.max_spread)
        .bind(m.rate_per_day)
        .bind(m.est_reward)
        .bind(m.est_adverse)
        .bind(m.entered_at)
        .fetch_optional(self.pool())
        .await?)
    }

    /// Every market of the test, in order of entry.
    pub async fn mm_markets(&self) -> Result<Vec<MmMarket>> {
        Ok(sqlx::query_as("SELECT * FROM mm_markets ORDER BY id")
            .fetch_all(self.pool())
            .await?)
    }

    /// Save a market's progress with its new fills and day figures, all or
    /// nothing, so a crash cannot count a fill twice or lose one.
    pub async fn save_mm_progress(
        &self,
        m: &MmMarket,
        fills: &[MmFill],
        days: &[MmDay],
    ) -> Result<()> {
        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "UPDATE mm_markets SET rate_per_day = ?, min_size = ?, max_spread = ?,
                status = ?, close_after = ?, exit_reason = ?, done_at = ?,
                inventory = ?, cash = ?, fees_usd = ?, reward_usd = ?,
                inventory_value = ?, minutes = ?, scored_minutes = ?
             WHERE id = ?",
        )
        .bind(m.rate_per_day)
        .bind(m.min_size)
        .bind(m.max_spread)
        .bind(&m.status)
        .bind(m.close_after)
        .bind(&m.exit_reason)
        .bind(m.done_at)
        .bind(m.inventory)
        .bind(m.cash)
        .bind(m.fees_usd)
        .bind(m.reward_usd)
        .bind(m.inventory_value)
        .bind(m.minutes)
        .bind(m.scored_minutes)
        .bind(m.id)
        .execute(&mut *tx)
        .await?;
        for f in fills {
            sqlx::query(
                "INSERT INTO mm_fills (market_id, ts, kind, buy, price, shares, fee_usd)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(m.id)
            .bind(f.ts)
            .bind(f.kind)
            .bind(f.buy)
            .bind(f.price)
            .bind(f.shares)
            .bind(f.fee_usd)
            .execute(&mut *tx)
            .await?;
        }
        for d in days {
            // `minutes` counts the day's samples, the rest is cumulative.
            sqlx::query(
                "INSERT INTO mm_days (market_id, day, reward_usd, net_usd, minutes)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (market_id, day) DO UPDATE SET
                    reward_usd = excluded.reward_usd,
                    net_usd = excluded.net_usd,
                    minutes = mm_days.minutes + excluded.minutes",
            )
            .bind(m.id)
            .bind(d.day)
            .bind(d.reward_usd)
            .bind(d.net_usd)
            .bind(d.minutes)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn mm_days(&self) -> Result<Vec<MmDay>> {
        Ok(
            sqlx::query_as("SELECT * FROM mm_days ORDER BY market_id, day")
                .fetch_all(self.pool())
                .await?,
        )
    }

    /// Number of simulated fills, forced exits and resolutions excluded.
    pub async fn mm_fill_count(&self) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM mm_fills WHERE kind NOT IN ('exit', 'resolution')",
        )
        .fetch_one(self.pool())
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_round_trips_and_markets_enter_once() {
        let store = Store::open_in_memory().await.unwrap();
        let new = NewMmMarket {
            condition_id: "0x1".into(),
            event_slug: Some("e".into()),
            question: Some("Q?".into()),
            token_id: "t".into(),
            end_date: 999,
            fee_rate: 0.05,
            min_size: 20.0,
            max_spread: 0.045,
            rate_per_day: 50.0,
            est_reward: 5.0,
            est_adverse: 1.0,
            entered_at: 10,
        };
        assert!(store.insert_mm_market(&new).await.unwrap().is_some());
        assert_eq!(store.insert_mm_market(&new).await.unwrap(), None);

        let mut m = store.mm_markets().await.unwrap().remove(0);
        assert_eq!(m.status, "active");
        m.inventory = 100.0;
        m.cash = -40.0;
        m.inventory_value = 38.0;
        m.reward_usd = 3.0;
        assert!((m.net() - 1.0).abs() < 1e-9);
        let fill = MmFill {
            ts: 20,
            kind: "print",
            buy: true,
            price: 0.4,
            shares: 100.0,
            fee_usd: 0.0,
        };
        let day = MmDay {
            market_id: m.id,
            day: 0,
            reward_usd: 3.0,
            net_usd: 1.0,
            minutes: 5,
        };
        store.save_mm_progress(&m, &[fill], &[day]).await.unwrap();
        store
            .save_mm_progress(
                &m,
                &[],
                &[MmDay {
                    net_usd: 2.0,
                    ..day
                }],
            )
            .await
            .unwrap();
        assert_eq!(store.mm_markets().await.unwrap()[0], m);
        assert_eq!(store.mm_fill_count().await.unwrap(), 1);
        let days = store.mm_days().await.unwrap();
        assert_eq!((days[0].net_usd, days[0].minutes), (2.0, 10));
    }
}
