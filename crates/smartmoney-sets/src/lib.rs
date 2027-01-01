#![forbid(unsafe_code)]

//! Read-only scanner: outcomes of one sports match that always pay at least
//! $1 together but cost less. It reads public prices and simulates; it never
//! places orders. Rules: ROADMAP Phase 5, "match-sets", registered
//! 2027-01-01.

pub mod db;
pub mod engine;
pub mod market;
pub mod model;
pub mod report;
pub mod scan;
pub mod verify;
