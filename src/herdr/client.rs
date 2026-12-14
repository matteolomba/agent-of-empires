//! One-shot RPC and event subscription against the herdr socket.
//!
//! Synchronous on purpose: the session code that calls it is synchronous
//! (tmux commands included), and a Unix socket with read/write timeouts
//! covers the hang cases without dragging an async runtime into the backend.
//!
//! Every call carries a timeout, and only read-only methods are retried with
//! exponential backoff and jitter: a create/send/close that timed out may
//! still have taken effect on the server, so retrying it could duplicate a
//! pane or a keystroke.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

use super::protocol::{
    HerdrEvent, RpcRequest, RpcResponse, SnapshotPane, SnapshotResult, Subscription,
};

/// Default deadline for one RPC (connect, write, reply).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// Socket location relative to `$HOME` when `$HERDR_SOCKET_PATH` is unset.
pub const DEFAULT_SOCKET_SUBPATH: &str = ".config/herdr/herdr.sock";

const MAX_ATTEMPTS: u32 = 3;

/// Methods with no server-side effect, safe to repeat after a failure.
const IDEMPOTENT_METHODS: &[&str] = &[
    "session.snapshot",
    "workspace.list",
    "pane.list",
    "pane.get",
    "pane.current",
    "pane.read",
    "agent.list",
];

fn is_idempotent(method: &str) -> bool {
    IDEMPOTENT_METHODS.contains(&method)
}

/// A definitive RPC error reply: an answer, never retried.
#[derive(Debug)]
struct RpcFailure(anyhow::Error);

impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for RpcFailure {}

/// A socket read/write that hit its SO_RCVTIMEO/SO_SNDTIMEO deadline.
fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn next_request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}

/// Backoff before attempt `attempt` (0-based): 100ms, 200ms, ... plus jitter.
fn backoff_for(attempt: u32) -> Duration {
    let base = 100u64.saturating_mul(1 << attempt.min(6));
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 % 50)
        .unwrap_or(0);
    Duration::from_millis(base + jitter)
}

/// A client bound to one herdr socket.
#[derive(Debug, Clone)]
pub struct HerdrClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl HerdrClient {
    /// Socket from `$HERDR_SOCKET_PATH`, else the legacy
    /// `$HOME/.config/herdr/herdr.sock` when it exists, else herdr-core's
    /// `$XDG_RUNTIME_DIR/herdr-core/default.sock` when it exists, else the
    /// legacy path (so the connect error names the expected location).
    pub fn from_env() -> Result<Self> {
        let esplicito = std::env::var_os("HERDR_SOCKET_PATH");
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        let home = std::env::var_os("HOME");
        let socket_path = risolvi_socket(
            esplicito.as_deref(),
            runtime.as_deref(),
            home.as_deref(),
            |percorso| percorso.exists(),
        )?;
        Ok(Self::new(socket_path))
    }
}

fn risolvi_socket(
    esplicito: Option<&std::ffi::OsStr>,
    runtime: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    esiste: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(path) = esplicito {
        return Ok(PathBuf::from(path));
    }
    let legacy = home.map(|home| PathBuf::from(home).join(DEFAULT_SOCKET_SUBPATH));
    if let Some(percorso) = &legacy {
        if esiste(percorso) {
            return Ok(percorso.clone());
        }
    }
    if let Some(runtime) = runtime {
        let core = PathBuf::from(runtime).join("herdr-core/default.sock");
        if esiste(&core) {
            return Ok(core);
        }
    }
    legacy.ok_or_else(|| anyhow!("HOME is unset and HERDR_SOCKET_PATH is not set"))
}

impl HerdrClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }

    /// One RPC. Read-only methods retry on failure; mutating ones run once.
    pub fn request(&self, method: &str, params: Value) -> Result<Value> {
        let attempts = if is_idempotent(method) {
            MAX_ATTEMPTS
        } else {
            1
        };
        let mut last_error = None;
        for attempt in 0..attempts {
            match self.request_once(method, params.clone()) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    // An error reply is the server's answer, not a transient
                    // failure: retrying it would just ask the same question again.
                    if error.is::<RpcFailure>() {
                        return Err(error);
                    }
                    last_error = Some(error);
                    if attempt + 1 < attempts {
                        std::thread::sleep(backoff_for(attempt));
                    }
                }
            }
        }
        Err(last_error.expect("at least one attempt"))
    }

    fn request_once(&self, method: &str, params: Value) -> Result<Value> {
        let id = next_request_id();
        let mut line = serde_json::to_vec(&RpcRequest {
            id: &id,
            method,
            params,
        })
        .context("herdr request is not serializable")?;
        line.push(b'\n');
        let stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to herdr at {}", self.socket_path.display()))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .context("setting the herdr write timeout")?;
        stream
            .set_read_timeout(Some(self.timeout))
            .context("setting the herdr read timeout")?;
        let mut writer = stream
            .try_clone()
            .context("cloning the herdr socket for writing")?;
        if let Err(error) = writer.write_all(&line) {
            if is_timeout(&error) {
                bail!("herdr {method} timed out after {:?}", self.timeout);
            }
            return Err(error).context("writing the herdr request");
        }
        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        match reader.read_line(&mut reply) {
            Ok(_) => {}
            Err(error) if is_timeout(&error) => {
                bail!("herdr {method} timed out after {:?}", self.timeout)
            }
            Err(error) => return Err(error).context("reading the herdr reply"),
        }
        if reply.is_empty() {
            bail!("herdr closed the connection without a reply to {method}");
        }
        let response: RpcResponse =
            serde_json::from_str(&reply).context("herdr reply is not valid JSON")?;
        // Error replies carry an empty id on this protocol; they are the
        // server's answer, so they win over the id check.
        if let Some(error) = &response.error {
            return Err(RpcFailure(anyhow!("herdr {method} failed: {error}")).into());
        }
        if response.id != id {
            bail!(
                "herdr reply id {:?} does not match request id {:?}",
                response.id,
                id
            );
        }
        match (response.result, response.error) {
            (Some(result), _) => Ok(result),
            (None, Some(error)) => {
                Err(RpcFailure(anyhow!("herdr {method} failed: {error}")).into())
            }
            (None, None) => bail!("herdr reply to {method} carries neither result nor error"),
        }
    }

    /// Agent-bearing panes from `session.snapshot`.
    pub fn snapshot_panes(&self) -> Result<Vec<SnapshotPane>> {
        let result = self.request("session.snapshot", Value::Object(Default::default()))?;
        let parsed: SnapshotResult =
            serde_json::from_value(result).context("herdr snapshot has an unexpected shape")?;
        Ok(parsed.snapshot.panes)
    }

    /// Open the event stream and consume its ack. Frames arrive via
    /// [`HerdrEventStream::next_event`]; the stream ends when herdr closes it
    /// and the caller resubscribes.
    pub fn subscribe(&self, subscriptions: &[Subscription]) -> Result<HerdrEventStream> {
        let id = next_request_id();
        let mut line = serde_json::to_vec(&RpcRequest {
            id: &id,
            method: "events.subscribe",
            params: serde_json::json!({ "subscriptions": subscriptions }),
        })
        .context("herdr subscribe request is not serializable")?;
        line.push(b'\n');
        let stream = UnixStream::connect(&self.socket_path)
            .with_context(|| format!("connecting to herdr at {}", self.socket_path.display()))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .context("setting the herdr write timeout")?;
        stream
            .set_read_timeout(Some(self.timeout))
            .context("setting the herdr read timeout")?;
        let mut writer = stream
            .try_clone()
            .context("cloning the herdr socket for writing")?;
        writer
            .write_all(&line)
            .context("writing the herdr subscription")?;
        let mut reader = BufReader::new(stream);
        let mut ack = String::new();
        match reader.read_line(&mut ack) {
            Ok(_) => {}
            Err(error) if is_timeout(&error) => {
                bail!("herdr events.subscribe timed out after {:?}", self.timeout)
            }
            Err(error) => return Err(error).context("reading the herdr subscribe ack"),
        }
        if ack.is_empty() {
            bail!("herdr closed the connection before acknowledging the subscription");
        }
        let response: RpcResponse =
            serde_json::from_str(&ack).context("herdr subscribe ack is not valid JSON")?;
        if let Some(error) = response.error {
            bail!("herdr events.subscribe failed: {error}");
        }
        Ok(HerdrEventStream { reader })
    }
}

/// A live `events.subscribe` connection.
///
/// `next_event` waits with no deadline on purpose: an idle stream is healthy,
/// and a timeout would kill it between two events. A dead server ends the
/// stream via `Ok(None)` or an error, and the caller resubscribes.
#[derive(Debug)]
pub struct HerdrEventStream {
    reader: BufReader<UnixStream>,
}

impl HerdrEventStream {
    /// Bound the blocking read of `next_event` (`None` restores the default).
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.reader
            .get_ref()
            .set_read_timeout(timeout)
            .context("setting the herdr event read timeout")
    }

    pub fn next_event(&mut self) -> Result<Option<HerdrEvent>> {
        loop {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .context("reading a herdr event")?;
            if read == 0 {
                return Ok(None);
            }
            if line.trim().is_empty() {
                continue;
            }
            let value: Value =
                serde_json::from_str(&line).context("herdr event frame is not valid JSON")?;
            if let Some(error) = value.get("error") {
                bail!("herdr event stream error: {error}");
            }
            if value.get("event").is_some() {
                return Ok(Some(
                    serde_json::from_value(value)
                        .context("herdr event frame has an unexpected shape")?,
                ));
            }
            // Anything else (a late ack, a protocol notice) is not an event.
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    use super::*;

    fn temp_socket() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herdr.sock");
        (dir, path)
    }

    /// What the mock server answers on one connection.
    enum Reply {
        /// Close the connection without answering.
        Close,
        /// Answer with this `result` value under the request's own id.
        Result(Value),
        /// Answer with this error under the request's own id.
        Error(&'static str, &'static str),
    }

    /// Accept `replies.len()` connections in order; read one request line from
    /// each and answer it. The id is echoed from the request: ids come from a
    /// process-wide counter shared by concurrently running tests.
    fn serve(listener: UnixListener, replies: Vec<Reply>) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().unwrap();
                let mut line = String::new();
                {
                    let mut reader = BufReader::new(&socket);
                    reader.read_line(&mut line).unwrap();
                }
                let id = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
                requests.push(line);
                let body = match reply {
                    Reply::Close => None,
                    Reply::Result(result) => {
                        Some(serde_json::json!({"id": id, "result": result}).to_string())
                    }
                    Reply::Error(code, message) => Some(
                        serde_json::json!({"id": id, "error": {"code": code, "message": message}})
                            .to_string(),
                    ),
                };
                if let Some(body) = body {
                    socket.write_all(body.as_bytes()).unwrap();
                    socket.write_all(b"\n").unwrap();
                }
            }
            requests
        })
    }

    #[test]
    fn socket_resolution_prefers_explicit_then_legacy_then_core() {
        use std::ffi::OsStr;
        let home = OsStr::new("/home/test");
        let runtime = OsStr::new("/run/user/1000");
        let legacy = PathBuf::from("/home/test/.config/herdr/herdr.sock");
        let core = PathBuf::from("/run/user/1000/herdr-core/default.sock");

        // Explicit env wins over everything.
        assert_eq!(
            risolvi_socket(
                Some(OsStr::new("/x.sock")),
                Some(runtime),
                Some(home),
                |_| true
            )
            .unwrap(),
            PathBuf::from("/x.sock")
        );
        // Legacy socket when present.
        assert_eq!(
            risolvi_socket(None, Some(runtime), Some(home), |p| p == legacy).unwrap(),
            legacy
        );
        // herdr-core runtime socket when legacy is absent.
        assert_eq!(
            risolvi_socket(None, Some(runtime), Some(home), |p| p == core).unwrap(),
            core
        );
        // Nothing present: legacy path, so the connect error names it.
        assert_eq!(
            risolvi_socket(None, Some(runtime), Some(home), |_| false).unwrap(),
            legacy
        );
        // No HOME and no explicit path: an error, never a guess.
        assert!(risolvi_socket(None, None, None, |_| false).is_err());
    }

    #[test]
    fn a_request_is_one_json_line_and_its_result_is_returned() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![Reply::Result(serde_json::json!({"type": "ok"}))],
        );
        let client = HerdrClient::new(path);
        let result = client
            .request(
                "pane.send_keys",
                serde_json::json!({"pane_id": "w0:p1", "keys": ["Enter"]}),
            )
            .unwrap();
        assert_eq!(result["type"], "ok");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].ends_with('\n'));
        assert_eq!(requests[0].matches('\n').count(), 1);
        let sent: Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(sent["method"], "pane.send_keys");
        assert!(sent["id"].is_string());
        assert_eq!(sent["params"]["pane_id"], "w0:p1");
    }

    #[test]
    fn an_rpc_error_is_returned_as_an_error() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![Reply::Error("pane_not_found", "pane x not found")],
        );
        let client = HerdrClient::new(path);
        let error = client
            .request("pane.get", serde_json::json!({"pane_id": "x"}))
            .unwrap_err();
        assert!(error.to_string().contains("pane_not_found"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn a_read_method_retries_after_a_dropped_connection() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![
                Reply::Close,
                Reply::Result(serde_json::json!({"type": "session_snapshot"})),
            ],
        );
        let client = HerdrClient::new(path);
        let result = client
            .request("session.snapshot", serde_json::json!({}))
            .unwrap();
        assert_eq!(result["type"], "session_snapshot");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn a_mutating_method_is_attempted_once() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(listener, vec![Reply::Close]);
        let client = HerdrClient::new(path);
        let error = client
            .request(
                "pane.send_text",
                serde_json::json!({"pane_id": "x", "text": "hi"}),
            )
            .unwrap_err();
        assert!(error.to_string().contains("without a reply"), "{error}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn a_silent_server_times_out() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            // Hold the connection open past the client's deadline: no reply ever comes.
            std::thread::sleep(Duration::from_secs(2));
            line
        });
        let client = HerdrClient::new(path).with_timeout(Duration::from_millis(50));
        let started = std::time::Instant::now();
        let error = client
            .request("pane.list", serde_json::json!({}))
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = server.join();
    }

    #[test]
    fn a_subscription_acks_then_yields_event_frames() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = String::new();
            {
                let mut reader = BufReader::new(&socket);
                reader.read_line(&mut request).unwrap();
            }
            socket
                .write_all(b"{\"id\":\"1\",\"result\":{\"type\":\"subscription_started\"}}\n")
                .unwrap();
            socket
                .write_all(b"{\"event\":\"pane_agent_status_changed\",\"data\":{\"pane_id\":\"w0:p1\",\"workspace_id\":\"w0\"}}\n")
                .unwrap();
            // Wait for the client to close its end.
            let mut sink = Vec::new();
            let _ = std::io::Read::read_to_end(&mut socket, &mut sink);
            request
        });
        let client = HerdrClient::new(path);
        let mut stream = client
            .subscribe(&[Subscription::for_pane(
                super::super::protocol::SubscriptionKind::PaneAgentStatusChanged,
                "w0:p1",
            )])
            .unwrap();
        let event = stream.next_event().unwrap().unwrap();
        assert_eq!(event.event, "pane_agent_status_changed");
        assert_eq!(event.data["pane_id"], "w0:p1");
        drop(stream);
        let request = server.join().unwrap();
        let sent: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(sent["method"], "events.subscribe");
        assert_eq!(
            sent["params"]["subscriptions"][0]["type"],
            "pane.agent_status_changed"
        );
        assert_eq!(sent["params"]["subscriptions"][0]["pane_id"], "w0:p1");
    }

    #[test]
    fn a_subscription_that_the_server_rejects_is_an_error() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![Reply::Error("invalid_request", "missing field `pane_id`")],
        );
        let client = HerdrClient::new(path);
        let error = client
            .subscribe(&[Subscription::global(
                super::super::protocol::SubscriptionKind::WorkspaceCreated,
            )])
            .unwrap_err();
        assert!(error.to_string().contains("invalid_request"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn a_snapshot_is_parsed_into_agent_panes() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![Reply::Result(serde_json::json!({
                "type": "session_snapshot",
                "snapshot": {
                    "version": "0.8.2",
                    "protocol": 20,
                    "panes": [
                        {"pane_id": "w0:p1", "workspace_id": "w0", "agent": "docker-code+omp", "agent_status": "working"},
                        {"pane_id": "w0:p2", "workspace_id": "w0"}
                    ],
                    "agents": [],
                    "focused_pane_id": "w0:p1"
                }
            }))],
        );
        let client = HerdrClient::new(path);
        let panes = client.snapshot_panes().unwrap();
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].agent.as_deref(), Some("docker-code+omp"));
        assert_eq!(
            panes[0].agent_status,
            Some(super::super::protocol::AgentStatus::Working)
        );
        assert_eq!(panes[1].agent_status, None);
        server.join().unwrap();
    }

    #[test]
    fn connecting_to_a_missing_socket_is_an_error() {
        let (_dir, path) = temp_socket();
        let error = HerdrClient::new(path)
            .request("session.snapshot", serde_json::json!({}))
            .unwrap_err();
        assert!(error.to_string().contains("connecting to herdr"), "{error}");
    }
}
