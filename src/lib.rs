//! awrap runs a coding agent as a Unix filter: prompt in, gated artifact out.
//!
//! The binary lives in `main.rs`; this library holds everything else so it
//! can be tested directly.

#![deny(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod cli;
pub mod config;
pub mod delivery;
pub mod gate;
pub mod harness;
pub mod mcp;
pub mod process;
pub mod runner;
pub mod state;
