//! The regia board: a read-only view over the OpenSpec changes of the workspace.
//!
//! The board is split into small, deterministic modules. [`registry`] is the
//! Rust port of the regia v1 Python registry: it discovers `openspec/changes`
//! directories, parses `tasks.md`, `plan.json` and the proposal's impact
//! section, and reports collisions between changes. Nothing here writes inside
//! the scanned projects; the only artefact is the registry file itself.

pub mod approvals;
pub mod omp_metrics;
pub mod registry;
pub mod setup;
pub mod supervisor;
