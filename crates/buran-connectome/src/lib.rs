//! Connectome support for buran: magnet-style hub links, QR rendering,
//! and the hybrid discovery runtime that dials them.
//!
//! `link` and `qr` are dependency-free and always built. `runtime` and
//! `transport` pull in the sibling connectome crates and are gated behind
//! the `connectome` feature (on by default; off in CI environments
//! without the sibling checkout — see docs/adr/0016-connectome-transport.md).

pub mod link;
pub mod qr;
#[cfg(feature = "connectome")]
pub mod runtime;
#[cfg(feature = "connectome")]
pub mod transport;
