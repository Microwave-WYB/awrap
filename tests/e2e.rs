//! End-to-end tests that run the real `awrap` binary against scripted
//! harnesses.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "e2e/content.rs"]
mod content;
#[path = "e2e/harnesses.rs"]
mod harnesses;
#[path = "e2e/patch.rs"]
mod patch;
#[path = "e2e/support.rs"]
mod support;
