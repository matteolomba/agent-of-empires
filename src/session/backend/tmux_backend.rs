//! The tmux implementation of [`SessionBackend`]: a thin adapter over the
//! existing [`crate::tmux::Session`], with no behavior of its own.

use std::time::Duration;

use anyhow::{bail, Result};

use super::{
    ensure_owned, AttachTarget, BackendKind, BackendSession, SessionBackend, SessionHandle,
    SessionSpec,
};
use crate::session::Status;

/// The upstream tmux substrate.
#[derive(Debug, Clone, Copy)]
pub struct TmuxBackend;

/// The one backend instance `backend_for` hands out.
pub static TMUX_BACKEND: TmuxBackend = TmuxBackend;

impl SessionBackend for TmuxBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Tmux
    }

    fn create(&self, spec: &SessionSpec<'_>) -> Result<SessionHandle> {
        let session = crate::tmux::Session::new(spec.instance_id, spec.title)?;
        session.create_with_size(spec.cwd, spec.command, spec.size, spec.profile)?;
        Ok(SessionHandle {
            backend: BackendKind::Tmux,
            name: session.name().to_owned(),
        })
    }

    fn list(&self) -> Result<Vec<BackendSession>> {
        match crate::tmux::scan_live_sessions() {
            crate::tmux::LiveScan::Sessions(sessions) => Ok(sessions
                .keys()
                .map(|name| BackendSession {
                    handle: SessionHandle {
                        backend: BackendKind::Tmux,
                        name: name.clone(),
                    },
                    // Liveness is all a scan proves; the agent status needs the
                    // instance's profile and tool, which the substrate does not
                    // know. A dead pane is reported as stopped.
                    status: if crate::tmux::utils::is_pane_dead(name) {
                        Status::Stopped
                    } else {
                        Status::Unknown
                    },
                    cwd: None,
                    agent: None,
                })
                .collect()),
            crate::tmux::LiveScan::NoServer => Ok(Vec::new()),
            crate::tmux::LiveScan::Unknown => {
                bail!("the tmux server state could not be determined")
            }
        }
    }

    fn send_keys(&self, handle: &SessionHandle, text: &str, enter_delay: Duration) -> Result<()> {
        ensure_owned(BackendKind::Tmux, handle)?;
        let session = crate::tmux::Session::from_name(&handle.name);
        session.send_keys_with_delay(text, enter_delay.as_millis() as u64)
    }

    fn kill(&self, handle: &SessionHandle) -> Result<()> {
        ensure_owned(BackendKind::Tmux, handle)?;
        crate::tmux::Session::from_name(&handle.name).kill()
    }

    fn attach_target(&self, handle: &SessionHandle) -> Result<AttachTarget> {
        ensure_owned(BackendKind::Tmux, handle)?;
        Ok(AttachTarget::TmuxSession(handle.name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn unique_title() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        format!(
            "backend{}x{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn tmux_backend_round_trip() {
        crate::tmux::test_helpers::settle_server();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let title = unique_title();
        let id = "0123456789abcdef";
        let backend = TmuxBackend;
        let handle = backend
            .create(&SessionSpec {
                instance_id: id,
                title: &title,
                cwd,
                command: Some("sh"),
                profile: "main",
                size: Some((80, 24)),
            })
            .unwrap();
        assert_eq!(handle.backend, BackendKind::Tmux);

        let listed = backend.list().unwrap();
        assert!(
            listed.iter().any(|session| session.handle == handle),
            "created session {handle:?} is not listed"
        );

        backend
            .send_keys(&handle, "echo regia", Duration::from_millis(10))
            .unwrap();

        assert_eq!(
            backend.attach_target(&handle).unwrap(),
            AttachTarget::TmuxSession(handle.name.clone())
        );

        backend.kill(&handle).unwrap();
        let listed = backend.list().unwrap();
        assert!(
            !listed.iter().any(|session| session.handle == handle),
            "killed session {handle:?} is still listed"
        );
    }

    #[test]
    fn a_handle_from_another_backend_is_refused() {
        let backend = TmuxBackend;
        let handle = SessionHandle {
            backend: BackendKind::Herdr,
            name: "w0:p1".into(),
        };
        assert!(backend.kill(&handle).is_err());
        assert!(backend.send_keys(&handle, "x", Duration::ZERO).is_err());
        assert!(backend.attach_target(&handle).is_err());
    }
}
