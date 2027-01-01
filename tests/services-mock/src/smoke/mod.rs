//! The agent discoverability smoke test (spec §10).
//!
//! Fresh agents get natural tasks that need the mock service, with nothing in
//! the prompt about services or commands. A trial resets the stores and the
//! faults file, runs one agent under a time and call bound, and then scores
//! the stores, `trace.jsonl` and the agent's final report with an oracle.
//! The whole run scores against the pass criteria.
//!
//! Layout: [`tasks`] (prompts and fixtures), [`fixture`] (per-trial reset),
//! [`snapshot`] (what the oracle reads), [`oracle`] (verdicts), [`transcript`]
//! and [`analysis`] (what the agent did), [`adapter`] (harness command
//! templates), [`trial`] (one trial), [`score`] (the pass criteria), [`dry`]
//! (simulated agents for checking the harness without a running ting).

pub mod adapter;
pub mod analysis;
pub mod config;
pub mod dry;
pub mod fixture;
pub mod judge;
pub mod oracle;
pub mod sandbox;
pub mod score;
pub mod snapshot;
pub mod stack;
pub mod tasks;
pub mod transcript;
pub mod trial;
