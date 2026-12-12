//! Regia approval endpoints: the durable queue the supervisor dispatch reads.
//!
//! `GET /api/regia/approvazioni` returns the queue; `POST /api/regia/approva`
//! and `POST /api/regia/rifiuta` move one proposal. The state file lives under
//! the served profile's app dir; the v1 `supervisore.json` is imported once by
//! [`crate::regia::approvals::migrate_from_supervisore`], not by these routes.
//! Authentication is the server-wide middleware, so the v1 guards (token
//! outside localhost, Origin) apply unchanged.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use super::{api_error, AppState};
use crate::regia::approvals::{ApprovalQueue, APPROVAZIONI_FILE};

/// Body of `POST /api/regia/approva`.
#[derive(Debug, Deserialize)]
pub struct ApprovaBody {
    /// Proposal id.
    pub id: String,
    /// Prompt text for the dispatched session; empty means the v1 default.
    #[serde(default)]
    pub testo: Option<String>,
}

/// Body of `POST /api/regia/rifiuta`.
#[derive(Debug, Deserialize)]
pub struct RifiutaBody {
    /// Proposal id.
    pub id: String,
}

/// Where the served profile keeps its approval state.
fn queue_path(profile: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("regia")
        .join(profile)
        .join(APPROVAZIONI_FILE))
}

/// A queue that has never been written is empty, not an error.
fn load_or_default(path: &Path) -> anyhow::Result<ApprovalQueue> {
    if path.exists() {
        ApprovalQueue::load(path)
    } else {
        Ok(ApprovalQueue::default())
    }
}

/// One approval action, applied and persisted in a single step.
enum Azione {
    Approva { id: String, testo: String },
    Rifiuta { id: String },
}

/// Load, apply one action, save, and return the updated queue.
fn apply(path: &Path, action: Azione) -> anyhow::Result<ApprovalQueue> {
    let mut queue = load_or_default(path)?;
    match action {
        Azione::Approva { id, testo } => queue.approva(&id, &testo)?,
        Azione::Rifiuta { id } => queue.rifiuta(&id)?,
    }
    queue.save(path)?;
    Ok(queue)
}

async fn run_in_profile<T, F>(state: &AppState, work: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&Path) -> anyhow::Result<T> + Send + 'static,
{
    let path = state.blocking_on_served_profile(queue_path).await??;
    tokio::task::spawn_blocking(move || work(&path)).await?
}

fn failed(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    api_error(status, code, message)
}

/// `GET /api/regia/approvazioni`: the current approval queue.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn get_approvazioni(State(state): State<Arc<AppState>>) -> Response {
    match run_in_profile(&state, |path| load_or_default(path)).await {
        Ok(queue) => Json(queue).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "approval state read failed");
            failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "approvazioni_failed",
                "The approval state could not be read",
            )
        }
    }
}

/// `POST /api/regia/approva`: approve one proposal and queue it for dispatch.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn approva(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ApprovaBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let action = Azione::Approva {
        id: body.id,
        testo: body.testo.unwrap_or_default(),
    };
    match run_in_profile(&state, move |path| apply(path, action)).await {
        Ok(queue) => Json(queue).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "approval failed");
            failed(
                StatusCode::BAD_REQUEST,
                "approva_failed",
                "The proposal could not be approved",
            )
        }
    }
}

/// `POST /api/regia/rifiuta`: reject one proposal.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn rifiuta(
    State(state): State<Arc<AppState>>,
    body: Result<Json<RifiutaBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let action = Azione::Rifiuta { id: body.id };
    match run_in_profile(&state, move |path| apply(path, action)).await {
        Ok(queue) => Json(queue).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "rejection failed");
            failed(
                StatusCode::BAD_REQUEST,
                "rifiuta_failed",
                "The proposal could not be rejected",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn a_missing_state_file_is_an_empty_queue() {
        let dir = tempdir().unwrap();
        let queue = load_or_default(&dir.path().join("approvazioni.json")).unwrap();
        assert!(queue.voci().is_empty());
        assert!(queue.proposte().is_empty());
        assert!(queue.storia().is_empty());
    }

    #[test]
    fn approving_persists_a_queue_entry_and_rejecting_persists_the_id() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(APPROVAZIONI_FILE);
        // A v1 supervisor state, migrated once into the queue file.
        let supervisore = dir.path().join("supervisore.json");
        std::fs::write(
            &supervisore,
            r#"{"proposte":[{"id":"P1","sessione":"s1","progetto":"alfa","change":"uno","fetta":"1.1","titolo":"Prima","motivo":"collisione"}],"coda":[],"storia":[],"snapshot":{}}"#,
        )
        .unwrap();
        crate::regia::approvals::migrate_from_supervisore(&supervisore).unwrap();

        let queue = apply(
            &path,
            Azione::Approva {
                id: "P1".into(),
                testo: String::new(),
            },
        )
        .unwrap();
        assert_eq!(queue.voci().len(), 1);
        assert_eq!(queue.proposte().len(), 0);
        let reloaded = ApprovalQueue::load(&path).unwrap();
        assert_eq!(reloaded.voci().len(), 1);

        let queue = apply(
            &path,
            Azione::Rifiuta {
                id: "P-unknown".into(),
            },
        );
        assert!(queue.is_err(), "an unknown id is an error");
    }
}
