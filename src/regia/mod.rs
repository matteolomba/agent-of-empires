//! The regia board: a read-only view over the OpenSpec changes of the workspace.
//!
//! The board is split into small, deterministic modules. [`registry`] is the
//! Rust port of the regia v1 Python registry: it discovers `openspec/changes`
//! directories, parses `tasks.md`, `plan.json` and the proposal's impact
//! section, and reports collisions between changes. [`board_state`] persists
//! the manual kanban moves over that registry, with a bounded undo history.
//! Nothing here writes inside the scanned projects; the only artefacts are the
//! registry file and the board state file.

pub mod approvals;
pub mod board_state;
pub mod coordination;
pub mod cutover;
pub mod dispatch;
pub mod events;
pub mod omp_metrics;
pub mod registry;
pub mod setup;
pub mod supervisor;
