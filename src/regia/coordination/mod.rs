//! Coordination of parallel sessions: registry snapshot, conflicts, admission.
//!
//! The registry is written by the session CLI (`dev/sessioni` in `ambiente`);
//! this module reads it tolerantly and decides conflicts with a restricted,
//! decidable area grammar. The store and the HTTP endpoints live in the next
//! slices.

pub mod conflict;
pub mod model;
