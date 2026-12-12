//! The herdr implementation of [`SessionBackend`] over the app socket API.
//!
//! Method mapping (contract in the collie-herdr `HERDR_API.md`):
//!
//! | Operation | herdr |
//! |---|---|
//! | create | `terminal.open {place, folder, argv}` + the `pane.created` event for its id |
//! | list | `session.snapshot` panes, `agent_status` normalized |
//! | send keys | `pane.send_text` then `pane.send_keys {keys: ["Enter"]}` |
//! | kill | `pane.close` |
//! | attach target | [`AttachTarget::HerdrPane`] (focus in the operator's screen) |
//!
//! The socket is a Unix domain socket, so this backend exists only on Unix.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::json;

use super::{
    ensure_owned, AttachTarget, BackendKind, BackendSession, SessionBackend, SessionHandle,
    SessionSpec,
};
use crate::herdr::{AgentStatus, HerdrClient, Subscription, SubscriptionKind};
use crate::session::Status;

/// How long `create` waits for the `pane.created` event of the pane it split.
const CREATE_DEADLINE: Duration = Duration::from_secs(10);

/// The herdr substrate: `omp` sessions run here.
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
        // Snapshot first: the event carries every new pane, and the panes that
        // already existed are exactly what this create must not mistake for its own.
        let known: std::collections::HashSet<String> = client
            .snapshot_panes()?
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect();
        let mut events = client
            .subscribe(&[Subscription::global(SubscriptionKind::PaneCreated)])
            .context("subscribing to herdr pane events")?;
        let argv: Option<Vec<String>> = spec
            .command
            .map(|command| vec!["sh".into(), "-lc".into(), command.into()]);
        // `terminal.open` is the split form that takes a working directory:
        // `pane.split` has no cwd parameter and inherits the focused pane's.
        let mut params = json!({ "place": "down", "folder": spec.cwd });
        if let Some(argv) = argv {
            params["argv"] = json!(argv);
        }
        client
            .request("terminal.open", params)
            .context("opening a herdr pane for the new session")?;
        let deadline = Instant::now() + CREATE_DEADLINE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "herdr did not report the new pane within {:?}",
                    CREATE_DEADLINE
                );
            }
            events.set_read_timeout(Some(remaining))?;
            match events.next_event() {
                Ok(Some(event)) => {
                    if event.event != "pane_created" {
                        continue;
                    }
                    let Some(pane_id) = event.data["pane_id"].as_str() else {
                        continue;
                    };
                    if known.contains(pane_id) {
                        continue;
                    }
                    if let Some(cwd) = event.data["cwd"].as_str() {
                        if cwd != spec.cwd {
                            continue;
                        }
                    }
                    return Ok(SessionHandle {
                        backend: BackendKind::Herdr,
                        name: pane_id.to_owned(),
                    });
                }
                Ok(None) => bail!("herdr closed the event stream while creating a pane"),
                Err(error) => {
                    if is_read_timeout(&error) {
                        bail!(
                            "herdr did not report the new pane within {:?}",
                            CREATE_DEADLINE
                        );
                    }
                    return Err(error).context("waiting for the herdr pane event");
                }
            }
        }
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

fn is_read_timeout(error: &anyhow::Error) -> bool {
    error
        .root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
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

    /// Serves one snapshot, one subscription (ack + one pane_created event),
    /// then one pane.split.
    fn serve_create(listener: UnixListener) -> std::thread::JoinHandle<Vec<Value>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            // 1. session.snapshot
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            requests.push(request.clone());
            reply(
                &mut socket,
                &request,
                json!({"type": "session_snapshot", "snapshot": {"panes": [{"pane_id": "w0:p1", "cwd": "/old"}]}}),
            );
            // 2. events.subscribe: ack, then the event of the split pane.
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            requests.push(request.clone());
            let id = request["id"].clone();
            socket
                .write_all(
                    serde_json::json!({"id": id, "result": {"type": "subscription_started"}})
                        .to_string()
                        .as_bytes(),
                )
                .unwrap();
            socket.write_all(b"\n").unwrap();
            socket
                .write_all(b"{\"event\":\"pane_created\",\"data\":{\"pane_id\":\"w0:p9\",\"cwd\":\"/work\",\"agent\":null}}\n")
                .unwrap();
            // 3. pane.split
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            requests.push(request.clone());
            reply(&mut socket, &request, json!({"type": "ok"}));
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
        let server = serve_create(listener);
        let handle = with_test_socket(&path, || {
            HerdrBackend.create(&spec("/work", Some("omp"))).unwrap()
        });
        assert_eq!(handle.backend, BackendKind::Herdr);
        assert_eq!(handle.name, "w0:p9");
        let requests = server.join().unwrap();
        assert_eq!(requests[0]["method"], "session.snapshot");
        assert_eq!(requests[1]["method"], "events.subscribe");
        assert_eq!(requests[2]["method"], "terminal.open");
        assert_eq!(requests[2]["params"]["place"], "down");
        assert_eq!(requests[2]["params"]["folder"], "/work");
        assert_eq!(requests[2]["params"]["argv"], json!(["sh", "-lc", "omp"]));
    }

    #[test]
    fn create_times_out_when_no_pane_event_arrives() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(
                &mut socket,
                &request,
                json!({"type": "session_snapshot", "snapshot": {"panes": []}}),
            );
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            let id = request["id"].clone();
            socket
                .write_all(
                    serde_json::json!({"id": id, "result": {"type": "subscription_started"}})
                        .to_string()
                        .as_bytes(),
                )
                .unwrap();
            socket.write_all(b"\n").unwrap();
            // The split itself still succeeds: the pane is created, but no
            // pane.created event ever names it.
            let (mut socket, _) = listener.accept().unwrap();
            let request = read_request(&mut socket);
            reply(&mut socket, &request, json!({"type": "ok"}));
            // Hold the stream silent past the read deadline, then close.
            std::thread::sleep(Duration::from_millis(300));
        });
        let error = with_test_socket(&path, || {
            HerdrBackend.create(&spec("/work", None)).unwrap_err()
        });
        assert!(
            error.to_string().contains("did not report the new pane")
                || error.to_string().contains("closed the event stream"),
            "{error}"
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
        assert_eq!(requests[0]["method"], "pane.send_text");
        assert_eq!(
            requests[0]["params"],
            json!({"pane_id": "w0:p1", "text": "ciao"})
        );
        assert_eq!(requests[1]["method"], "pane.send_keys");
        assert_eq!(
            requests[1]["params"],
            json!({"pane_id": "w0:p1", "keys": ["Enter"]})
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
