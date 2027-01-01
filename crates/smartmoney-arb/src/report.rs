//! Plain-text report of the run.

use crate::db::{peak_capital, Db, Entry};
use crate::engine::verdict;
use sqlx::Row;
use std::fmt::Write;

/// Registered minimum of successful scans for a full day.
const FULL_DAY_SCANS: i64 = 7_000;

pub async fn render(db: &Db) -> anyhow::Result<String> {
    let mut out = String::new();
    for r in sqlx::query("SELECT day, scans, errors, max_pairs FROM days ORDER BY day")
        .fetch_all(&db.pool)
        .await?
    {
        writeln!(
            out,
            "{}  scans {:>5}  errors {:>3}  pairs watched {:>3}",
            r.get::<String, _>(0),
            r.get::<i64, _>(1),
            r.get::<i64, _>(2),
            r.get::<i64, _>(3)
        )?;
    }
    let p = sqlx::query(
        "SELECT COUNT(*), COUNT(verified_at), COALESCE(SUM(edge_sum) / NULLIF(SUM(edge_n), 0), 0.0)
         FROM pairs",
    )
    .fetch_one(&db.pool)
    .await?;
    writeln!(
        out,
        "\npairs {} (verified {}), average best net edge {:+.2}c",
        p.get::<i64, _>(0),
        p.get::<i64, _>(1),
        100.0 * p.get::<f64, _>(2)
    )?;
    for (label, filter) in [
        ("before start", "verified = 1 AND in_play = 0"),
        ("in play", "verified = 1 AND in_play = 1"),
        ("unverified", "verified = 0"),
    ] {
        let g = sqlx::query(&format!(
            "SELECT COUNT(*), COUNT(DISTINCT event), COALESCE(AVG(last_ts - first_ts), 0.0),
                 COALESCE(SUM(scans > 1), 0), COALESCE(MAX(max_profit), 0.0) FROM gaps WHERE {filter}"
        ))
        .fetch_one(&db.pool)
        .await?;
        writeln!(
            out,
            "gaps {label}: {} in {} matches, seen twice or more {}, average {:.0}s, best ${:.2}",
            g.get::<i64, _>(0),
            g.get::<i64, _>(1),
            g.get::<i64, _>(3),
            g.get::<f64, _>(2),
            g.get::<f64, _>(4)
        )?;
    }
    let entries = db.entries().await?;
    let settled: Vec<&Entry> = entries.iter().filter(|e| e.pnl.is_some()).collect();
    writeln!(
        out,
        "\nentries {} (settled {}), largest amount tied up ${:.0}",
        entries.len(),
        settled.len(),
        peak_capital(&entries)
    )?;
    for (label, play) in [("before start", false), ("in play", true)] {
        let s: Vec<_> = settled.iter().filter(|e| e.in_play == play).collect();
        writeln!(
            out,
            "  {label}: {} settled, planned {:+.2}, actual {:+.2}",
            s.len(),
            s.iter().map(|e| e.planned_profit).sum::<f64>(),
            s.iter().filter_map(|e| e.pnl).sum::<f64>()
        )?;
    }
    for e in &entries {
        let hedged = e.poly_shares.min(e.kalshi_shares);
        writeln!(
            out,
            "  {} | {} | planned {:+.2} on ${:.0}, after 5s {:+.2}, actual {}",
            e.event,
            e.leg,
            e.planned_profit,
            e.cost(),
            hedged - e.cost(),
            e.pnl.map_or("open".to_owned(), |p| format!("{p:+.2}"))
        )?;
    }
    let odd = settled
        .iter()
        .filter(|e| {
            (e.poly_payout.unwrap_or(0.0) + e.kalshi_payout.unwrap_or(0.0) - 1.0).abs() > 0.01
        })
        .count();
    let outcomes: Vec<_> = entries.iter().filter_map(Entry::outcome).collect();
    let v = verdict(db.full_days(FULL_DAY_SCANS).await?, &outcomes);
    writeln!(out, "\nlegs that did not add up to one: {odd}")?;
    let ci =
        v.ci.map_or("n/a".to_owned(), |(a, b)| format!("{a:+.2} .. {b:+.2}"));
    writeln!(
        out,
        "net {:+.2}, 95 % interval {ci}\nverdict: {}",
        v.total, v.text
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sample_entry;

    #[tokio::test]
    async fn report_renders_empty_and_settled_runs() {
        let db = Db::in_memory().await.unwrap();
        assert!(render(&db).await.unwrap().contains("inconclusive"));
        let e = sample_entry("A");
        db.add_entry(&e).await.unwrap();
        db.settle(&e, 1.0, 0.0, 5).await.unwrap();
        let text = render(&db).await.unwrap();
        assert!(text.contains("actual +3.00"), "{text}");
    }
}
