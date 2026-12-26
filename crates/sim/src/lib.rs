//! Runs whole Coldseek servers against one simulated object store, with faults,
//! crashes and a paused clock, and checks that what clients saw makes sense.
//!
//! One seed decides everything: the schedule, the faults, the ids and the delays.
//! The same seed always gives the same run.

pub mod checker;
mod documents;
mod finish;
pub mod history;
mod logs;
pub mod plan;
mod run;
mod store;
mod world;

pub use run::{Options, Outcome, Totals, run};
