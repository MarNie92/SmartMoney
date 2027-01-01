//! Checks every proven set against matches that are already settled.

use crate::market::{Game, Market};
use crate::model::NO_LEG;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;

/// Violations of one match, explained by the market they have in common.
struct Broken<'a> {
    game: &'a Game,
    sets: usize,
    /// The market that takes part in most broken sets.
    suspect: &'a Market,
    example: String,
}

fn paid(m: &Market, outcome: usize) -> f64 {
    m.payout.map_or(0.0, |p| p[outcome])
}

fn legs(game: &Game, i: usize) -> impl Iterator<Item = (&Market, usize)> {
    game.sets[i]
        .iter()
        .filter(|l| **l != NO_LEG)
        .map(|l| (&game.markets[*l as usize / 2], *l as usize % 2))
}

fn check(game: &Game) -> Option<Broken<'_>> {
    let broken: Vec<usize> = (0..game.sets.len())
        .filter(|i| legs(game, *i).map(|(m, o)| paid(m, o)).sum::<f64>() < 1.0 - 1e-6)
        .collect();
    let mut count: BTreeMap<&str, (usize, &Market)> = BTreeMap::new();
    for i in &broken {
        for (m, _) in legs(game, *i) {
            count.entry(&m.condition).or_insert((0, m)).0 += 1;
        }
    }
    let (_, suspect) = count.into_values().max_by_key(|(n, _)| *n)?;
    let example = legs(game, broken[0])
        .map(|(m, o)| format!("{}: {} paid {}", m.question, m.outcomes[o], paid(m, o)))
        .collect::<Vec<_>>()
        .join(" + ");
    Some(Broken {
        game,
        sets: broken.len(),
        suspect,
        example,
    })
}

/// Text report over settled games.
pub fn render(games: &[Arc<Game>]) -> anyhow::Result<String> {
    let mut out = String::new();
    let with_sets = games.iter().filter(|g| !g.sets.is_empty()).count();
    let sets: usize = games.iter().map(|g| g.sets.len()).sum();
    let triples = games
        .iter()
        .flat_map(|g| &g.sets)
        .filter(|s| s[2] != NO_LEG)
        .count();
    let markets: usize = games.iter().map(|g| g.markets.len()).sum();
    writeln!(
        out,
        "games {} (with sets {with_sets}), markets {markets}, sets {sets}, of these triples {triples}",
        games.len()
    )?;
    let mut unknown: BTreeMap<&str, usize> = BTreeMap::new();
    for (kind, n) in games.iter().flat_map(|g| &g.unknown) {
        *unknown.entry(kind).or_default() += n;
    }
    let left_out: Vec<String> = unknown.iter().map(|(k, n)| format!("{k} {n}")).collect();
    writeln!(out, "left out: {}", left_out.join(", "))?;
    let mut leagues: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for g in games.iter().filter(|g| !g.sets.is_empty()) {
        let l = leagues
            .entry(g.key.split('-').next().unwrap_or_default())
            .or_default();
        (l.0, l.1) = (l.0 + 1, l.1 + g.sets.len());
    }
    let covered: Vec<String> = leagues
        .iter()
        .map(|(l, (g, s))| format!("{l} {g}/{s}"))
        .collect();
    writeln!(out, "games/sets by league: {}", covered.join(", "))?;
    let mut broken: Vec<Broken> = games.iter().filter_map(|g| check(g)).collect();
    broken.sort_by_key(|b| std::cmp::Reverse(b.sets));
    writeln!(
        out,
        "\ngames with a set that paid less than $1: {} of {with_sets}, sets {} of {sets}",
        broken.len(),
        broken.iter().map(|b| b.sets).sum::<usize>()
    )?;
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for b in &broken {
        *kinds.entry(&b.suspect.kind).or_default() += 1;
    }
    for (kind, n) in kinds {
        writeln!(out, "  suspect {kind}: {n} games")?;
    }
    for b in &broken {
        writeln!(
            out,
            "\n{} | {} of {} sets | suspect: {} ({}) paid {:?}\n    {}",
            b.game.key,
            b.sets,
            b.game.sets.len(),
            b.suspect.question,
            b.suspect.kind,
            b.suspect.payout.unwrap_or_default(),
            b.example
        )?;
    }
    Ok(out)
}
