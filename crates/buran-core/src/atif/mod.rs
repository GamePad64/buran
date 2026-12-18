//! ATIF v2.0: types live in `types` (shared with the TUI and future
//! crates); this module re-exports them and hosts the buran-side logic —
//! emission of events traffic, export/consolidation, and the fold that
//! rebuilds the conversation window from the event stream.

pub mod emit;
pub mod export;
pub mod fold;
#[cfg(test)]
mod fold_tests;
#[cfg(test)]
mod tests;

mod types;

pub use types::*;
