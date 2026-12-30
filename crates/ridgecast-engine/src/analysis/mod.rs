//! Network-level analysis over an immutable snapshot of the mesh.
//!
//! Nothing in here reads UI state or mutates the project: an analysis takes a
//! [`snapshot::NetworkSnapshot`] plus a [`snapshot::LinkPolicy`] and returns a
//! typed result. That is what lets the same code serve the map, the result
//! panel, and the headless clients, and what makes running an analysis on a
//! background thread safe.
//!
//! Import from the owning submodule (`analysis::sweep::n_minus_one_sweep`), not
//! from a re-export at this level: a flat glob surface here made every public
//! name in the directory collide with every other, for no benefit.

pub mod alternative;
pub mod areas;
pub mod assumptions;
pub mod build_options;
pub mod builder;
pub mod candidates;
pub mod channels;
pub mod comparison;
pub mod connectivity;
pub mod coverage;
pub mod disjoint;
pub mod evidence;
pub mod export;
pub mod facilities;
pub mod field;
pub mod finalists;
pub mod group_outage;
pub mod jobs;
pub mod observations;
pub mod packet_delivery;
pub mod population_weights;
pub mod radio_check;
pub mod readiness;
pub mod repeater_conflicts;
pub mod resilience;
pub mod route_input;
pub mod routes;
pub mod routing;
pub mod sensitivity;
pub mod service;
pub mod service_policy;
pub mod snapshot;
pub mod sweep;
pub mod throughput;
pub mod viewshed;
pub mod waev;
pub mod waev_solver;
pub mod warnings;

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;
#[cfg(test)]
pub mod tests;
