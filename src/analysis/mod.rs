// Result fields and options exist ahead of the UI that will read them, the same
// allowance `graph` and `engine::parallel` carry for the same reason.
#![allow(dead_code)]

//! Network-level analysis over an immutable snapshot of the mesh.
//!
//! Nothing in here reads UI state or mutates the project: an analysis takes a
//! [`snapshot::NetworkSnapshot`] plus a [`snapshot::LinkPolicy`] and returns a
//! typed result. That is what lets the same code serve the map, the result
//! panel, and a future batch interface, and what makes running an analysis on a
//! background thread safe.
//!
//! Import from the owning submodule (`analysis::sweep::n_minus_one_sweep`), not
//! from a re-export at this level: a flat glob surface here made every public
//! name in the directory collide with every other, for no benefit.

pub mod assumptions;
pub mod builder;
pub mod candidates;
pub mod connectivity;
pub mod coverage;
pub mod disjoint;
pub mod export;
pub mod facilities;
pub mod jobs;
pub mod packet_delivery;
pub mod resilience;
pub mod routing;
pub mod service;
pub mod snapshot;
pub mod sweep;
pub mod throughput;
pub mod warnings;

#[cfg(test)]
pub mod fixtures;
#[cfg(test)]
pub mod tests;
