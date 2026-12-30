//! MPC-planner: MILP (HiGHS via good_lp) met deterministische heuristische
//! fallback. Rust-port van `hems/core/optimizer/`.

pub mod battery_policy;
pub mod engine;
pub mod heuristic;
pub mod milp;
pub mod strategies;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MilpFailure(pub String);

pub use engine::{optimize, optimize_async, OptimizerEngine};
pub use strategies::{DispatchResult, StrategyProfile};