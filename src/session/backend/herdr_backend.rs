//! The herdr implementation of [`SessionBackend`] over the app socket API.
//!
//! Method mapping (contract in the collie-herdr `HERDR_API.md`):
//!
//! | Operation | herdr |
//! |---|---|
//! | create | `pane.split {direction, cwd}` (reply carries the pane id), then the launch script typed into the pane |
//! | list | `session.snapshot` panes, `agent_status` normalized |
//! | send keys | `pane.send_text` then `pane.send_keys {keys: ["Enter"]}` |
//! | kill | `pane.close` |
//! | attach target | [`AttachTarget::HerdrPane`] (focus in the operator's screen) |
//!
//! The socket is a Unix domain socket, so this backend exists only on Unix.

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::json;

use super::{
    ensure_owned, AttachTarget, BackendKind, BackendSession, SessionBackend, SessionHandle,
    SessionSpec,
};
use crate::herdr::{AgentStatus, HerdrClient};
use crate::session::Status;

/// The herdr substrate: `omp` sessions run here.

/// Writes the launch script with owner-only permissions; the pane shell
/// reads it as the user, so a world-readable file would leak launch env.
fn write_launch_script(path: &std::path::Path, script: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(script.as_bytes())?;
    if !script.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    Ok(())
}

/// Waits until herdr reports the pane's agent settled (idle, working or
/// waiting) before typing into it. A freshly created pane is still running
/// the launch script and starting the agent: text typed in that window goes
/// to the shell's stdin buffer and is discarded when the agent takes over
/// the terminal, losing the prompt (observed live on CT100 with the regia
/// dispatch launcher). During startup herdr reports no agent at all for a
/// few seconds, so "no agent yet" must not end the wait either. A pane that
/// vanished or a listing failure stops the wait so the send itself reports
/// the real error; after the cap the send proceeds anyway (a plain shell
/// pane never settles, and typing into it beats dropping the text).
fn attendi_pane_pronto(backend: &HerdrBackend, handle: &SessionHandle) {
    use crate::session::Status;
    for _ in 0..80 {
        match backend.list() {
            Ok(sessions) => {
                let Some(pane) = sessions.iter().find(|pane| &pane.handle == handle) else {
                    return;
                };
                if matches!(
                    pane.status,
                    Status::Idle | Status::Running | Status::Waiting
                ) {
                    return;
                }
            }
            Err(_) => return,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub struct HerdrBackend;

fn status_from_agent(agent_status: Option<AgentStatus>) -> Status {
    match agent_status {
        Some(AgentStatus::Working) => Status::Running,
        Some(AgentStatus::Blocked) => Status::Waiting,
        // `done` is a settled agent with nothing to do, like idle.
        Some(AgentStatus::Idle | AgentStatus::Done) => Status::Idle,
        Some(AgentStatus::Unknown) | None => Status::Unknown,
    }
}

impl HerdrBackend {
    /// Types text plus Enter immediately, without the readiness wait. Only
    /// for the launch line itself: waiting for the agent to settle before
    /// typing the command that starts it would deadlock up to the cap.
    fn send_keys_now(
        &self,
        handle: &SessionHandle,
        text: &str,
        enter_delay: Duration,
    ) -> Result<()> {
        ensure_owned(BackendKind::Herdr, handle)?;
        let client = Self::client()?;
        client.request(
            "pane.send_text",
            json!({ "pane_id": handle.name, "text": text }),
        )?;
        if !enter_delay.is_zero() {
            std::thread::sleep(enter_delay);
        }
        client.request(
            "pane.send_keys",
            json!({ "pane_id": handle.name, "keys": ["Enter"] }),
        )?;
        Ok(())
    }

    /// Focus a pane in the operator's herdr screen (`pane.focus`), the action
    /// [`AttachTarget::HerdrPane`] names. One call moves pane, tab and
    /// workspace, so no separate focus request is needed.
    pub fn focus(&self, handle: &SessionHandle) -> Result<()> {
        ensure_owned(BackendKind::Herdr, handle)?;
        Self::client()?.request("pane.focus", json!({ "pane_id": handle.name }))?;
        Ok(())
    }

    fn client() -> Result<HerdrClient> {
        #[cfg(test)]
        if let Some(path) = TEST_SOCKET.with(|socket| socket.borrow().clone()) {
            return Ok(HerdrClient::new(path));
        }
        HerdrClient::from_env()
    }
}

/// The one backend instance `backend_for` hands out.
pub static HERDR_BACKEND: HerdrBackend = HerdrBackend;

#[cfg(test)]
thread_local! {
    /// A per-test socket, so tests never race on process environment.
    static TEST_SOCKET: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_socket<T>(path: &std::path::Path, f: impl FnOnce() -> T) -> T {
    TEST_SOCKET.with(|socket| *socket.borrow_mut() = Some(path.to_path_buf()));
    let result = f();
    TEST_SOCKET.with(|socket| *socket.borrow_mut() = None);
    result
}

impl SessionBackend for HerdrBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Herdr
    }

    fn create(&self, spec: &SessionSpec<'_>) -> Result<SessionHandle> {
        let client = Self::client()?;
        let result = client
            .request(
                "pane.split",
                json!({ "direction": "down", "cwd": spec.cwd }),
            )
            .context("splitting a herdr pane for the new session")?;
        let pane_id = result["pane"]["pane_id"]
            .as_str()
            .ok_or_else(|| anyhow!("herdr pane.split reply carries no pane id: {result}"))?;
        let handle = SessionHandle {
            backend: BackendKind::Herdr,
            name: pane_id.to_owned(),
        };
        if let Some(command) = spec.command {
            // pane.split starts the user's shell and ignores any argv, and
            // the rendered launch script is far too large and quote-laden to
            // type inline (the tmux path feeds it over a heredoc descriptor
            // for the same reason). Write it to a private temp file and type
            // the short `<posix shell> <file>` line instead; the file is
            // overwritten on every launch of this instance.
            let script_path =
                std::env::temp_dir().join(format!(".aoe-herdr-launch-{}.sh", spec.instance_id));
            write_launch_script(&script_path, command)
                .context("writing the herdr launch script")?;
            let line = format!(
                "{} {}",
                crate::session::environment::user_posix_shell(),
                shell_words::quote(&script_path.to_string_lossy())
            );
            self.send_keys_now(&handle, &line, Duration::ZERO)
                .context("typing the launch command into the new herdr pane")?;
        }
        Ok(handle)
    }

    fn list(&self) -> Result<Vec<BackendSession>> {
        let client = Self::client()?;
        Ok(client
            .snapshot_panes()?
            .into_iter()
            .map(|pane| BackendSession {
                handle: SessionHandle {
                    backend: BackendKind::Herdr,
                    name: pane.pane_id,
                },
                status: status_from_agent(pane.agent_status),
                cwd: pane.cwd,
                agent: pane.agent,
            })
            .collect())
    }

    fn send_keys(&self, handle: &SessionHandle, text: &str, enter_delay: Duration) -> Result<()> {
        ensure_owned(BackendKind::Herdr, handle)?;
        attendi_pane_pronto(self, handle);
        self.send_keys_now(handle, text, enter_delay)
    }

    fn kill(&self, handle: &SessionHandle) -> Result<()> {
        ensure_owned(BackendKind::Herdr, handle)?;
        Self::client()?.request("pane.close", json!({ "pane_id": handle.name }))?;
        Ok(())
    }

    fn attach_target(&self, handle: &SessionHandle) -> Result<AttachTarget> {
        ensure_owned(BackendKind::Herdr, handle)?;
        Ok(AttachTarget::HerdrPane(handle.name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use serde_json::Value;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    use super::*;

    fn temp_socket() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herdr.sock");
        (dir, path)
    }

    fn read_request(socket: &mut UnixStream) -> Value {
        let mut line = String::new();
        BufReader::new(&*socket).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(socket: &mut UnixStream, request: &Value, result: Value) {
        let id = request["id"].clone();
        socket
            .write_all(
                serde_json::json!({ "id": id, "result": result })
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        socket.write_all(b"\n").unwrap();
    }

    /// Serves pane.split (pane_info reply), then the typed launch command.
    fn serve_split(listener: UnixListener) -> std::thread::JoinHandle<Vec<Value>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            requests.push(request.clone());
            reply(
                &mut socket,
                &request,
                json!({"type": "pane_info", "pane": {"pane_id": "w0:p9", "cwd": "/work", "agent_status": "unknown"}}),
            );
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                reply(&mut socket, &request, json!({"type": "ok"}));
                requests.push(request);
            }
            requests
        })
    }

    fn spec<'a>(cwd: &'a str, command: Option<&'a str>) -> SessionSpec<'a> {
        SessionSpec {
            instance_id: "0f8432e1e2a741a7",
            title: "regia",
            cwd,
            command,
            profile: "main",
            size: None,
        }
    }

    #[test]
    fn create_splits_a_pane_and_returns_the_new_pane_id() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve_split(listener);
        let handle = with_test_socket(&path, || {
            HerdrBackend.create(&spec("/work", Some("omp"))).unwrap()
        });
        assert_eq!(handle.backend, BackendKind::Herdr);
        assert_eq!(handle.name, "w0:p9");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["method"], "pane.split");
        assert_eq!(requests[0]["params"]["direction"], "down");
        assert_eq!(requests[0]["params"]["cwd"], "/work");
        assert_eq!(requests[1]["method"], "pane.send_text");
        assert_eq!(requests[1]["params"]["pane_id"], "w0:p9");
        let script_path = std::env::temp_dir()
            .join(".aoe-herdr-launch-0f8432e1e2a741a7.sh")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            requests[1]["params"]["text"],
            format!(
                "{} {}",
                crate::session::environment::user_posix_shell(),
                shell_words::quote(&script_path)
            )
        );
        assert_eq!(std::fs::read_to_string(&script_path).unwrap().trim(), "omp");
        let _ = std::fs::remove_file(&script_path);
        assert_eq!(requests[2]["method"], "pane.send_keys");
        assert_eq!(requests[2]["params"]["keys"], json!(["Enter"]));
    }

    #[test]
    fn create_surfaces_a_server_error_reply() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _request = read_request(&mut socket);
            // Error replies carry an empty id on this protocol.
            socket
                .write_all(b"{\"id\":\"\",\"error\":{\"code\":\"invalid_request\",\"message\":\"unknown variant\"}}\n")
                .unwrap();
        });
        let error = with_test_socket(&path, || {
            HerdrBackend.create(&spec("/work", None)).unwrap_err()
        });
        assert!(
            format!("{error:#}").contains("invalid_request"),
            "{error:#}"
        );
        server.join().unwrap();
    }

    #[test]
    fn list_normalizes_herdr_agent_statuses() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(
                &mut socket,
                &request,
                json!({"type": "session_snapshot", "snapshot": {"panes": [
                    {"pane_id": "w0:p1", "cwd": "/a", "agent": "omp", "agent_status": "working"},
                    {"pane_id": "w0:p2", "cwd": "/b", "agent": "omp", "agent_status": "blocked"},
                    {"pane_id": "w0:p3", "cwd": "/c", "agent": "omp", "agent_status": "done"},
                    {"pane_id": "w0:p4", "cwd": "/d"}
                ]}}),
            );
        });
        let listed = with_test_socket(&path, || HerdrBackend.list().unwrap());
        let statuses: Vec<Status> = listed.iter().map(|session| session.status).collect();
        assert_eq!(
            statuses,
            vec![
                Status::Running,
                Status::Waiting,
                Status::Idle,
                Status::Unknown
            ]
        );
        assert_eq!(listed[0].cwd.as_deref(), Some("/a"));
        assert_eq!(listed[0].agent.as_deref(), Some("omp"));
        server.join().unwrap();
    }

    #[test]
    fn send_keys_writes_the_text_then_enter() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(
                &mut socket,
                &request,
                json!({"type": "session_snapshot", "snapshot": {"panes": [{
                    "pane_id": "w0:p1", "cwd": "/work", "agent": "omp",
                    "agent_status": "idle"
                }]}}),
            );
            requests.push(request);
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                reply(&mut socket, &request, json!({"type": "ok"}));
                requests.push(request);
            }
            requests
        });
        with_test_socket(&path, || {
            HerdrBackend
                .send_keys(
                    &SessionHandle {
                        backend: BackendKind::Herdr,
                        name: "w0:p1".into(),
                    },
                    "ciao",
                    Duration::from_millis(5),
                )
                .unwrap()
        });
        let requests = server.join().unwrap();
        assert_eq!(requests[0]["method"], "session.snapshot");
        assert_eq!(requests[1]["method"], "pane.send_text");
        assert_eq!(
            requests[1]["params"],
            json!({"pane_id": "w0:p1", "text": "ciao"})
        );
        assert_eq!(requests[2]["method"], "pane.send_keys");
        assert_eq!(
            requests[2]["params"],
            json!({"pane_id": "w0:p1", "keys": ["Enter"]})
        );
    }

    #[test]
    fn send_keys_waits_for_the_agent_to_settle() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for status in ["unknown", "idle"] {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                reply(
                    &mut socket,
                    &request,
                    json!({"type": "session_snapshot", "snapshot": {"panes": [{
                        "pane_id": "w0:p1", "cwd": "/work", "agent": "omp",
                        "agent_status": status
                    }]}}),
                );
                requests.push(request);
            }
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                reply(&mut socket, &request, json!({"type": "ok"}));
                requests.push(request);
            }
            requests
        });
        with_test_socket(&path, || {
            HerdrBackend
                .send_keys(
                    &SessionHandle {
                        backend: BackendKind::Herdr,
                        name: "w0:p1".into(),
                    },
                    "ciao",
                    Duration::ZERO,
                )
                .unwrap()
        });
        let requests = server.join().unwrap();
        let methods: Vec<&str> = requests
            .iter()
            .map(|request| request["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            vec![
                "session.snapshot",
                "session.snapshot",
                "pane.send_text",
                "pane.send_keys"
            ]
        );
    }

    #[test]
    fn kill_closes_the_pane() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(&mut socket, &request, json!({"type": "ok"}));
            request
        });
        with_test_socket(&path, || {
            HerdrBackend
                .kill(&SessionHandle {
                    backend: BackendKind::Herdr,
                    name: "w0:p1".into(),
                })
                .unwrap()
        });
        let request = server.join().unwrap();
        assert_eq!(request["method"], "pane.close");
        assert_eq!(request["params"], json!({"pane_id": "w0:p1"}));
    }

    #[test]
    fn attach_target_is_the_pane_itself() {
        let target = HerdrBackend
            .attach_target(&SessionHandle {
                backend: BackendKind::Herdr,
                name: "w0:p1".into(),
            })
            .unwrap();
        assert_eq!(target, AttachTarget::HerdrPane("w0:p1".into()));
    }

    #[test]
    fn focus_moves_the_operator_screen_to_the_pane() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(
                &mut socket,
                &request,
                json!({"type": "pane_info", "pane": {"pane_id": "w0:p1"}}),
            );
            request
        });
        with_test_socket(&path, || {
            HerdrBackend
                .focus(&SessionHandle {
                    backend: BackendKind::Herdr,
                    name: "w0:p1".into(),
                })
                .unwrap()
        });
        let request = server.join().unwrap();
        assert_eq!(request["method"], "pane.focus");
        assert_eq!(request["params"], json!({"pane_id": "w0:p1"}));
    }

    #[test]
    fn agent_statuses_map_onto_the_shared_status() {
        assert_eq!(
            status_from_agent(Some(AgentStatus::Working)),
            Status::Running
        );
        assert_eq!(
            status_from_agent(Some(AgentStatus::Blocked)),
            Status::Waiting
        );
        assert_eq!(status_from_agent(Some(AgentStatus::Idle)), Status::Idle);
        assert_eq!(status_from_agent(Some(AgentStatus::Done)), Status::Idle);
        assert_eq!(
            status_from_agent(Some(AgentStatus::Unknown)),
            Status::Unknown
        );
        assert_eq!(status_from_agent(None), Status::Unknown);
    }

    #[test]
    fn a_tmux_handle_is_refused() {
        let handle = SessionHandle {
            backend: BackendKind::Tmux,
            name: "aoe_x".into(),
        };
        assert!(HerdrBackend.kill(&handle).is_err());
    }
}
