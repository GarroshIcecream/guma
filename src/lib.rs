//! guma — a parallel macOS disk analyzer.
//!
//! See `docs/superpowers/specs/2026-07-25-guma-design.md` for the design.

pub mod actions;
pub mod export;
pub mod fs;
pub mod recipes;
pub mod scan;
pub mod ui;

#[cfg(test)]
mod testutil;
