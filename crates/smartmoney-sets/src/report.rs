//! Plain-text report of the run.

use crate::db::{peak_capital, Db, Stored, BLOCK_SECONDS};
use crate::engine::{verdict, Gap, BLOCKS};
use crate::scan::{RUN_SECONDS, SETTLE_GRACE};
use std::collections::BTreeSet;
use std::fmt::Write;

/// Registered share of a block that has to be watched.
const FULL_BLOCK: f64 = 0.8;
const LISTED: usize = 25;

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

pub async fn render(db: &Db, now: i64) -> anyhow::Result<String> {
    let Some(start) = db.started_at().await? else {
        return Ok("not started yet\n".to_owned());
    };
    let mut out = String::new();
    let block = (now - start) / BLOCK_SECONDS;
    if block < BLOCKS {
        writeln!(out, "running, block {} of {BLOCKS}\n", block + 1)?;
    } else {
        writeln!(out, "watching is over\n")?;
    }

    let blocks = db.blocks().await?;
    for b in &blocks {
        writeln!(
            out,
            "block {:>2}: near matches watched {:>5.1} % of the time, looks {:>5}, failed {:>3}, at most {} matches",
            b.number + 1,
            100.0 * b.watched,
            b.looks,
            b.errors,
            b.games
        )?;
    }

    let gaps = db.gaps().await?;
    writeln!(out)?;
    for (label, play) in [("before the start", false), ("in play", true)] {
        let s: Vec<&Gap> = gaps
            .iter()
            .filter(|g| (g.first >= g.start * 1000) == play)
            .collect();
        let seconds: Vec<f64> = s.iter().map(|g| (g.last - g.first) as f64 / 1e3).collect();
        let games: BTreeSet<&str> = s.iter().map(|g| g.game.as_str()).collect();
        writeln!(
            out,
            "gaps {label}: {} in {} matches, 5 s or longer {}, median {:.0} s, best profit ${:.2}",
            s.len(),
            games.len(),
            seconds.iter().filter(|x| **x >= 5.0).count(),
            median(seconds.clone()),
            s.iter().map(|g| g.profit).fold(0.0, f64::max)
        )?;
    }
    let (n, planned, result) = db.fast().await?;
    writeln!(
        out,
        "fast variant (does not decide): {n} orders, planned {planned:+.2}, estimated {result:+.2}"
    )?;

    let orders = db.purchases().await?;
    let bought: Vec<&Stored> = orders.iter().filter(|s| s.filled()).collect();
    let rejected = orders.iter().filter(|s| s.purchase.rejected).count();
    let games: BTreeSet<&str> = bought
        .iter()
        .map(|s| s.purchase.set.game.as_str())
        .collect();
    let complete = |s: &&&Stored| s.purchase.matched() >= s.purchase.planned_shares - 1e-6;
    let open = bought.iter().filter(|s| s.settled_at.is_none()).count();
    writeln!(
        out,
        "\norders {}: rejected {rejected}, empty {}, bought {} in {} matches (complete {})",
        orders.len(),
        orders.len() - bought.len() - rejected,
        bought.len(),
        games.len(),
        bought.iter().filter(complete).count(),
    )?;
    writeln!(
        out,
        "settled {}, open {open}, inconsistent settlements {}, largest amount tied up ${:.0}",
        bought.len() - open,
        bought.iter().filter(|s| s.broken()).count(),
        peak_capital(&orders)
    )?;
    if bought.len() > LISTED {
        writeln!(out, "the last {LISTED}:")?;
    }
    for s in bought.iter().skip(bought.len().saturating_sub(LISTED)) {
        let p = &s.purchase;
        writeln!(
            out,
            "  {} | {} | planned {:+.2} with {:.0} shares, got {:.0}, result {}{}",
            p.set.game,
            p.set.name(),
            p.planned_profit,
            p.planned_shares,
            p.matched(),
            match (s.settled_at, s.pnl()) {
                (Some(_), Some(pnl)) => format!("{pnl:+.2}"),
                _ => "open".to_owned(),
            },
            if s.broken() { " BROKEN" } else { "" }
        )?;
    }

    // What never settles counts with its registered value.
    let over = block >= BLOCKS && (open == 0 || now >= start + RUN_SECONDS + SETTLE_GRACE);
    let results: Vec<(String, f64)> = bought
        .iter()
        .filter(|s| over || s.settled_at.is_some())
        .map(|s| {
            let pnl = s.settled_at.and(s.pnl()).unwrap_or_else(|| s.fallback());
            (s.purchase.set.game.clone(), pnl)
        })
        .collect();
    let full = blocks.iter().filter(|b| b.watched >= FULL_BLOCK).count();
    let v = verdict(full, &results);
    let ci =
        v.ci.map_or("n/a".to_owned(), |(a, b)| format!("{a:+.2} .. {b:+.2}"));
    writeln!(
        out,
        "\nnet {:+.2} over {} settled matches, 95 % interval {ci}, without the best match {:+.2}",
        v.total, v.games, v.without_best
    )?;
    if over {
        writeln!(out, "verdict: {}", v.text)?;
    } else {
        writeln!(out, "no verdict before the end")?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::sample;
    use crate::engine::Event;

    #[tokio::test]
    async fn the_verdict_waits_for_the_end() {
        let db = Db::in_memory().await.unwrap();
        assert!(render(&db, 0).await.unwrap().contains("not started"));
        db.start(0).await.unwrap();
        for i in 0..14 {
            db.add_looks(i, 80_000.0, 9, 1, 4).await.unwrap();
        }
        // 60 complete sets in 30 matches, $8 each; the last never settles.
        for id in 1..=60 {
            let p = sample(id, &format!("m{}", id % 30), [100.0, 100.0]);
            db.store(&Event::Arrived(p)).await.unwrap();
        }
        db.pay("0xa", [1.0, 0.0]).await.unwrap();
        db.pay("0xb", [1.0, 0.0]).await.unwrap();
        db.settle(20).await.unwrap();
        let late = sample(61, "late", [100.0, 40.0]);
        db.store(&Event::Arrived(late)).await.unwrap();

        let text = render(&db, 5 * BLOCK_SECONDS).await.unwrap();
        assert!(text.contains("block 6 of 14"), "{text}");
        assert!(text.contains("no verdict"), "{text}");
        assert!(text.contains("net +480.00 over 30"), "{text}");
        // Still waiting for the last match.
        let text = render(&db, RUN_SECONDS + 60).await.unwrap();
        assert!(text.contains("no verdict"), "{text}");
        let text = render(&db, RUN_SECONDS + SETTLE_GRACE).await.unwrap();
        // 60 single shares for 41c are written off.
        assert!(text.contains("net +455.40 over 31"), "{text}");
        assert!(text.contains("verdict: PASS"), "{text}");
    }

    #[test]
    fn median_of_nothing_is_zero() {
        assert_eq!(median(vec![]), 0.0);
        assert_eq!(median(vec![9.0, 1.0, 4.0]), 4.0);
    }
}
