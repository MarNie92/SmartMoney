#![forbid(unsafe_code)]

//! Paper trading for SmartMoney. Simulated fills against the live order
//! book only; this crate never places real orders and holds no keys.

pub mod alerts;
pub mod anchor;
pub mod engine;
pub mod favorites;
pub mod market_maker;
pub mod rewards;
pub mod service;

pub use rewards::RewardsSim;
pub use service::{SimEvent, SimService};
