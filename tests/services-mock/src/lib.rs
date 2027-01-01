//! A mock session provider for the ting services protocol.
//!
//! It keeps two stores (a provider store with claims and jobs, and a
//! simulated controller), applies the recovery rules in one transaction,
//! runs jobs on a single `flock`-guarded worker and reads a switchable
//! faults file. The socket layer sits behind [`service::Service`].

pub mod canon;
pub mod clock;
pub mod controller;
pub mod enrol;
pub mod error;
pub mod faults;
pub mod keys;
pub mod provider;
pub mod service;
pub mod smoke;
pub mod states;
pub mod trace;
pub mod wire;
pub mod worker;
