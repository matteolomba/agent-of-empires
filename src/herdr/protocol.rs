//! Wire types of the herdr socket protocol.
//!
//! Parsing is forward-compatible (unknown fields are ignored): the protocol is
//! a local, trusted, versioned interface that grows methods and record fields
//! between herdr releases, so rejecting an unknown field would turn every
//! server upgrade into a client outage. Required fields still fail loudly.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One request line: `{"id": "<string>", "method": "<dot.form>", "params": {}}`.
/// `id` must be a string on the wire (an integer is `invalid_request`).
#[derive(Debug, Serialize)]
pub(crate) struct RpcRequest<'a> {
    pub id: &'a str,
    pub method: &'a str,
    pub params: Value,
}

/// One reply line: exactly one of `result` / `error`.
#[derive(Debug, Deserialize)]
pub(crate) struct RpcResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<RpcError>,
}

/// The error object herdr puts in a failed reply.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RpcError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// One streamed event frame: `{"event": "<snake_case>", "data": {...}}`.
/// Subscription types are dot-form (`pane.agent_status_changed`); the streamed
/// `event` field is snake_case (`pane_agent_status_changed`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct HerdrEvent {
    pub event: String,
    #[serde(default)]
    pub data: Value,
}

/// Normalized agent status of a pane, as herdr reports it.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
}

/// The fields of one `session.snapshot` pane this client relies on.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SnapshotPane {
    pub pane_id: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub agent_status: Option<AgentStatus>,
}

/// `session.snapshot` envelope: `{"type":"session_snapshot","snapshot":{...}}`.
#[derive(Debug, Deserialize)]
pub(crate) struct SnapshotResult {
    pub snapshot: SnapshotRecord,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SnapshotRecord {
    #[serde(default)]
    pub panes: Vec<SnapshotPane>,
}

/// Event families the daemon can subscribe to. The string is the dot-form
/// subscription type (`workspace.created`, `pane.agent_status_changed`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionKind {
    PaneAgentStatusChanged,
    PaneCreated,
    PaneClosed,
    PaneExited,
    WorkspaceCreated,
    WorkspaceClosed,
}

impl SubscriptionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PaneAgentStatusChanged => "pane.agent_status_changed",
            Self::PaneCreated => "pane.created",
            Self::PaneClosed => "pane.closed",
            Self::PaneExited => "pane.exited",
            Self::WorkspaceCreated => "workspace.created",
            Self::WorkspaceClosed => "workspace.closed",
        }
    }
}

/// One entry of `events.subscribe`'s `subscriptions` array.
/// `pane.agent_status_changed` requires `pane_id`; global kinds omit it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Subscription {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

impl Subscription {
    pub fn global(kind: SubscriptionKind) -> Self {
        Self {
            kind: kind.as_str(),
            pane_id: None,
        }
    }

    pub fn for_pane(kind: SubscriptionKind, pane_id: impl Into<String>) -> Self {
        Self {
            kind: kind.as_str(),
            pane_id: Some(pane_id.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_parses_its_result() {
        let reply: RpcResponse =
            serde_json::from_str(r#"{"id":"1","result":{"type":"ok"}}"#).unwrap();
        assert_eq!(reply.id, "1");
        assert_eq!(reply.result.unwrap()["type"], "ok");
        assert!(reply.error.is_none());
    }

    #[test]
    fn a_reply_parses_its_error() {
        let reply: RpcResponse = serde_json::from_str(
            r#"{"id":"","error":{"code":"pane_not_found","message":"pane x not found"}}"#,
        )
        .unwrap();
        let err = reply.error.unwrap();
        assert_eq!(err.code, "pane_not_found");
        assert_eq!(err.to_string(), "pane_not_found: pane x not found");
    }

    #[test]
    fn an_event_frame_parses() {
        let frame: HerdrEvent = serde_json::from_str(
            r#"{"event":"pane_agent_status_changed","data":{"pane_id":"w6:p3","workspace_id":"w6"}}"#,
        )
        .unwrap();
        assert_eq!(frame.event, "pane_agent_status_changed");
        assert_eq!(frame.data["pane_id"], "w6:p3");
    }

    #[test]
    fn a_snapshot_parses_agent_panes_and_ignores_new_fields() {
        let reply: RpcResponse = serde_json::from_str(
            r#"{"id":"2","result":{"type":"session_snapshot","snapshot":{"version":"0.8.2","protocol":20,"panes":[{"pane_id":"w0:p1","workspace_id":"w0","tab_id":"w0:t1","cwd":"/tmp","agent":"docker-code+omp","agent_status":"working","revision":0,"scroll":null}],"agents":[],"focused_pane_id":"w0:p1"}}}"#,
        )
        .unwrap();
        let result: SnapshotResult = serde_json::from_value(reply.result.unwrap()).unwrap();
        assert_eq!(result.snapshot.panes.len(), 1);
        let pane = &result.snapshot.panes[0];
        assert_eq!(pane.pane_id, "w0:p1");
        assert_eq!(pane.agent.as_deref(), Some("docker-code+omp"));
        assert_eq!(pane.agent_status, Some(AgentStatus::Working));
    }

    #[test]
    fn an_unknown_agent_status_is_a_parse_error_not_a_silent_unknown() {
        let err = serde_json::from_str::<SnapshotPane>(
            r#"{"pane_id":"w0:p1","agent_status":"sleeping"}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn a_pane_subscription_serializes_its_pane_id() {
        let sub = Subscription::for_pane(SubscriptionKind::PaneAgentStatusChanged, "w0:p1");
        assert_eq!(
            serde_json::to_value(&sub).unwrap(),
            serde_json::json!({"type": "pane.agent_status_changed", "pane_id": "w0:p1"})
        );
    }

    #[test]
    fn a_global_subscription_omits_the_pane_id() {
        let sub = Subscription::global(SubscriptionKind::WorkspaceCreated);
        assert_eq!(
            serde_json::to_value(&sub).unwrap(),
            serde_json::json!({"type": "workspace.created"})
        );
    }
}
