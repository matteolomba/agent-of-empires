//! One-shot RPC and event subscription against the herdr socket.
//!
//! Every call carries a timeout (connect + write + reply under one deadline),
//! and only read-only methods are retried with exponential backoff and jitter:
//! a create/send/close that timed out may still have taken effect on the
//! server, so retrying it could duplicate a pane or a keystroke.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::time::timeout;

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
    /// Socket from `$HERDR_SOCKET_PATH`, else `$HOME/.config/herdr/herdr.sock`.
    pub fn from_env() -> Result<Self> {
        let socket_path = match std::env::var_os("HERDR_SOCKET_PATH") {
            Some(path) => PathBuf::from(path),
            None => {
                let home = std::env::var_os("HOME")
                    .ok_or_else(|| anyhow!("HOME is unset and HERDR_SOCKET_PATH is not set"))?;
                PathBuf::from(home).join(DEFAULT_SOCKET_SUBPATH)
            }
        };
        Ok(Self::new(socket_path))
    }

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
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let attempts = if is_idempotent(method) { MAX_ATTEMPTS } else { 1 };
        let mut last_error = None;
        for attempt in 0..attempts {
            match self.request_once(method, params.clone()).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < attempts {
                        tokio::time::sleep(backoff_for(attempt)).await;
                    }
                }
            }
        }
        Err(last_error.expect("at least one attempt"))
    }

    async fn request_once(&self, method: &str, params: Value) -> Result<Value> {
        let id = next_request_id();
        let mut line = serde_json::to_vec(&RpcRequest {
            id: &id,
            method,
            params,
        })
        .context("herdr request is not serializable")?;
        line.push(b'\n');
        let fut = async {
            let stream = UnixStream::connect(&self.socket_path)
                .await
                .with_context(|| format!("connecting to herdr at {}", self.socket_path.display()))?;
            let (read_half, mut write_half) = stream.into_split();
            write_half
                .write_all(&line)
                .await
                .context("writing the herdr request")?;
            write_half.flush().await.context("flushing the herdr request")?;
            let mut reader = BufReader::new(read_half);
            let mut reply = String::new();
            reader
                .read_line(&mut reply)
                .await
                .context("reading the herdr reply")?;
            if reply.is_empty() {
                bail!("herdr closed the connection without a reply to {method}");
            }
            let response: RpcResponse =
                serde_json::from_str(&reply).context("herdr reply is not valid JSON")?;
            if response.id != id {
                bail!(
                    "herdr reply id {:?} does not match request id {:?}",
                    response.id,
                    id
                );
            }
            match (response.result, response.error) {
                (Some(result), _) => Ok(result),
                (None, Some(error)) => Err(anyhow!("herdr {method} failed: {error}")),
                (None, None) => bail!("herdr reply to {method} carries neither result nor error"),
            }
        };
        match timeout(self.timeout, fut).await {
            Ok(result) => result,
            Err(_) => Err(anyhow!(
                "herdr {method} timed out after {:?}",
                self.timeout
            )),
        }
    }

    /// Agent-bearing panes from `session.snapshot`.
    pub async fn snapshot_panes(&self) -> Result<Vec<SnapshotPane>> {
        let result = self.request("session.snapshot", Value::Object(Default::default())).await?;
        let parsed: SnapshotResult =
            serde_json::from_value(result).context("herdr snapshot has an unexpected shape")?;
        Ok(parsed.snapshot.panes)
    }

    /// Open the event stream and consume its ack. Frames arrive via
    /// [`HerdrEventStream::next_event`]; the stream ends when herdr closes it
    /// and the caller resubscribes.
    pub async fn subscribe(&self, subscriptions: &[Subscription]) -> Result<HerdrEventStream> {
        let id = next_request_id();
        let mut line = serde_json::to_vec(&RpcRequest {
            id: &id,
            method: "events.subscribe",
            params: serde_json::json!({ "subscriptions": subscriptions }),
        })
        .context("herdr subscribe request is not serializable")?;
        line.push(b'\n');
        let fut = async {
            let stream = UnixStream::connect(&self.socket_path)
                .await
                .with_context(|| format!("connecting to herdr at {}", self.socket_path.display()))?;
            let (read_half, mut write_half) = stream.into_split();
            write_half.write_all(&line).await?;
            write_half.flush().await?;
            let mut reader = BufReader::new(read_half);
            let mut ack = String::new();
            reader.read_line(&mut ack).await?;
            if ack.is_empty() {
                bail!("herdr closed the connection before acknowledging the subscription");
            }
            let response: RpcResponse =
                serde_json::from_str(&ack).context("herdr subscribe ack is not valid JSON")?;
            if let Some(error) = response.error {
                bail!("herdr events.subscribe failed: {error}");
            }
            Ok(HerdrEventStream {
                reader: tokio::io::AsyncBufReadExt::lines(reader),
                _writer: write_half,
            })
        };
        match timeout(self.timeout, fut).await {
            Ok(result) => result,
            Err(_) => Err(anyhow!(
                "herdr events.subscribe timed out after {:?}",
                self.timeout
            )),
        }
    }
}

/// A live `events.subscribe` connection.
///
/// `next_event` has no deadline on purpose: an idle stream is healthy, and a
/// timeout would kill it between two events. A dead server ends the stream via
/// `Ok(None)` or an error, and the caller resubscribes.
pub struct HerdrEventStream {
    reader: Lines<BufReader<OwnedReadHalf>>,
    _writer: OwnedWriteHalf,
}

impl HerdrEventStream {
    pub async fn next_event(&mut self) -> Result<Option<HerdrEvent>> {
        loop {
            let Some(line) = self.reader.next_line().await? else {
                return Ok(None);
            };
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
                    serde_json::from_value(value).context("herdr event frame has an unexpected shape")?,
                ));
            }
            // Anything else (a late ack, a protocol notice) is not an event.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixListener;
    use tokio::task::JoinHandle;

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
    fn serve(listener: UnixListener, replies: Vec<Reply>) -> JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                {
                    let mut reader = BufReader::new(&mut socket);
                    reader.read_line(&mut line).await.unwrap();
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
                    socket.write_all(body.as_bytes()).await.unwrap();
                    socket.write_all(b"\n").await.unwrap();
                }
            }
            requests
        })
    }

    #[tokio::test]
    async fn a_request_is_one_json_line_and_its_result_is_returned() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(listener, vec![Reply::Result(serde_json::json!({"type": "ok"}))]);
        let client = HerdrClient::new(path);
        let result = client
            .request("pane.send_keys", serde_json::json!({"pane_id": "w0:p1", "keys": ["Enter"]}))
            .await
            .unwrap();
        assert_eq!(result["type"], "ok");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].ends_with('\n'));
        assert_eq!(requests[0].matches('\n').count(), 1);
        let sent: Value = serde_json::from_str(&requests[0]).unwrap();
        assert_eq!(sent["method"], "pane.send_keys");
        assert!(sent["id"].is_string());
        assert_eq!(sent["params"]["pane_id"], "w0:p1");
    }

    #[tokio::test]
    async fn an_rpc_error_is_returned_as_an_error() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(
            listener,
            vec![Reply::Error("pane_not_found", "pane x not found")],
        );
        let client = HerdrClient::new(path);
        let error = client.request("pane.get", serde_json::json!({"pane_id": "x"})).await.unwrap_err();
        assert!(error.to_string().contains("pane_not_found"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_read_method_retries_after_a_dropped_connection() {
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
        let result = client.request("session.snapshot", serde_json::json!({})).await.unwrap();
        assert_eq!(result["type"], "session_snapshot");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn a_mutating_method_is_attempted_once() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = serve(listener, vec![Reply::Close]);
        let client = HerdrClient::new(path);
        let error = client
            .request("pane.send_text", serde_json::json!({"pane_id": "x", "text": "hi"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("without a reply"), "{error}");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_silent_server_times_out() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            {
                let mut reader = BufReader::new(&mut socket);
                reader.read_line(&mut line).await.unwrap();
            }
            // Hold the connection open past the client's deadline: no reply ever comes.
            tokio::time::sleep(Duration::from_secs(2)).await;
            line
        });
        let client = HerdrClient::new(path).with_timeout(Duration::from_millis(50));
        let started = std::time::Instant::now();
        let error = client.request("pane.list", serde_json::json!({})).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_subscription_acks_then_yields_event_frames() {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            {
                let mut reader = BufReader::new(&mut socket);
                reader.read_line(&mut request).await.unwrap();
            }
            socket
                .write_all(b"{\"id\":\"1\",\"result\":{\"type\":\"subscription_started\"}}\n")
                .await
                .unwrap();
            socket
                .write_all(b"{\"event\":\"pane_agent_status_changed\",\"data\":{\"pane_id\":\"w0:p1\",\"workspace_id\":\"w0\"}}\n")
                .await
                .unwrap();
            // Hold the connection open while the client reads.
            let mut sink = Vec::new();
            let _ = socket.read_to_end(&mut sink).await;
            request
        });
        let client = HerdrClient::new(path);
        let mut stream = client
            .subscribe(&[Subscription::for_pane(
                super::super::protocol::SubscriptionKind::PaneAgentStatusChanged,
                "w0:p1",
            )])
            .await
            .unwrap();
        let event = stream.next_event().await.unwrap().unwrap();
        assert_eq!(event.event, "pane_agent_status_changed");
        assert_eq!(event.data["pane_id"], "w0:p1");
        drop(stream);
        let request = server.await.unwrap();
        let sent: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(sent["method"], "events.subscribe");
        assert_eq!(sent["params"]["subscriptions"][0]["type"], "pane.agent_status_changed");
        assert_eq!(sent["params"]["subscriptions"][0]["pane_id"], "w0:p1");
    }
}
