//! Pluggable session substrate: tmux (upstream default) or herdr.
//!
//! The trait is deliberately narrow, five operations that both substrates can
//! express: create, list with a normalized status, send keys, kill, and the
//! attach target. Everything that is tmux-only (pane compositing, env
//! mutations, status bar, VT state) stays on [`crate::tmux::Session`]: a
//! backend that cannot express an operation says so instead of pretending.
//!
//! The backend is chosen per agent profile (see [`backend_for_tool`]): `omp`
//! runs on herdr, every other agent keeps tmux until its profile asks for
//! herdr explicitly.

use std::time::Duration;

use anyhow::{bail, Result};

use crate::session::Status;

/// Which substrate a handle belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Tmux,
    Herdr,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmux => "tmux",
            Self::Herdr => "herdr",
        }
    }
}

/// What to create: the fields the two substrates share.
#[derive(Debug, Clone, Copy)]
pub struct SessionSpec<'a> {
    /// AoE instance id, the stable part of a session name.
    pub instance_id: &'a str,
    /// Human title, the other part of a session name.
    pub title: &'a str,
    /// Working directory the agent starts in.
    pub cwd: &'a str,
    /// Agent command line, already rendered by the launch path.
    pub command: Option<&'a str>,
    /// AoE profile whose configuration applies.
    pub profile: &'a str,
    /// Initial pane size, when the caller knows it.
    pub size: Option<(u16, u16)>,
}

/// An opaque, backend-specific reference to one session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionHandle {
    pub backend: BackendKind,
    /// tmux session name, or herdr pane id.
    pub name: String,
}

/// One session as `list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendSession {
    pub handle: SessionHandle,
    /// Normalized status. tmux classifies from pane content when it is asked
    /// to (the adapter reports liveness only: `Unknown` means alive but not
    /// classified, `Stopped` means the pane is gone); herdr reports its own
    /// agent status, mapped onto the same enum.
    pub status: Status,
    /// Working directory, when the substrate knows it.
    pub cwd: Option<String>,
    /// Agent name reported by the substrate, when it carries one.
    pub agent: Option<String>,
}

/// Where an attach should point the user's terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachTarget {
    /// `tmux attach -t <name>`.
    TmuxSession(String),
    /// Focus this pane in the operator's herdr screen.
    HerdrPane(String),
}

/// The five substrate operations shared by tmux and herdr.
pub trait SessionBackend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn create(&self, spec: &SessionSpec<'_>) -> Result<SessionHandle>;
    fn list(&self) -> Result<Vec<BackendSession>>;
    fn send_keys(&self, handle: &SessionHandle, text: &str, enter_delay: Duration) -> Result<()>;
    fn kill(&self, handle: &SessionHandle) -> Result<()>;
    fn attach_target(&self, handle: &SessionHandle) -> Result<AttachTarget>;
}

pub mod tmux_backend;

pub use tmux_backend::{TmuxBackend, TMUX_BACKEND};

#[cfg(unix)]
pub mod herdr_backend;

/// The backend an agent tool runs on: `omp` is herdr-first, everything else
/// stays on tmux until a profile asks otherwise.
pub fn backend_for_tool(tool: &str) -> BackendKind {
    if tool == "omp" {
        BackendKind::Herdr
    } else {
        BackendKind::Tmux
    }
}

/// The backend for a kind, or an error when this build lacks it (herdr is
/// Unix-only, like the socket it talks to).
pub fn backend_for(kind: BackendKind) -> Result<&'static dyn SessionBackend> {
    match kind {
        BackendKind::Tmux => Ok(&TMUX_BACKEND),
        #[cfg(unix)]
        BackendKind::Herdr => Ok(&herdr_backend::HERDR_BACKEND),
        #[cfg(not(unix))]
        BackendKind::Herdr => {
            bail!("the herdr backend needs a Unix socket and is not available here")
        }
    }
}

/// Check the handle belongs to this backend before acting on it.
fn ensure_owned(backend: BackendKind, handle: &SessionHandle) -> Result<()> {
    if handle.backend != backend {
        bail!(
            "handle {} belongs to the {} backend, not {}",
            handle.name,
            handle.backend.as_str(),
            backend.as_str()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omp_runs_on_herdr_and_every_other_tool_on_tmux() {
        assert_eq!(backend_for_tool("omp"), BackendKind::Herdr);
        for tool in ["claude", "pi", "codex", "gemini", ""] {
            assert_eq!(backend_for_tool(tool), BackendKind::Tmux, "{tool}");
        }
    }
}
