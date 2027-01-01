#![forbid(unsafe_code)]

//! Read-only scanner: the same sports match on Polymarket and Kalshi.
//! It reads public prices and simulates; it never places orders.
//! Rules: ROADMAP Phase 5, "kalshi-arb", registered 2027-01-01.

pub mod db;
pub mod engine;
pub mod kalshi;
pub mod matching;
pub mod poly;
pub mod report;
pub mod scan;
