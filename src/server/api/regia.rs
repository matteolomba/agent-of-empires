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
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

use super::{api_error, AppState};
use crate::cli::regia::{RegiaConfig, CONFIG_FILE};
use crate::regia::approvals::{ApprovalQueue, APPROVAZIONI_FILE};
use crate::regia::setup::{scansiona, Segnalazione, TipoProblema};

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

/// Query of `GET /api/regia/scan`: the `root` parameter may be repeated.
#[derive(Debug, Default, Deserialize)]
pub struct ScanQuery {
    /// Roots to scan; when empty the regia configuration's roots are used.
    #[serde(default)]
    pub root: Vec<PathBuf>,
}

/// One finding of the scan: path, key name and problem type.
///
/// There is deliberately no field for the value: the JSON cannot leak it.
#[derive(Debug, Serialize)]
pub struct ScanSegnalazione {
    /// File that contains the suspicious key.
    pub percorso: String,
    /// Name of the key, never its value.
    pub chiave: String,
    /// Stable token of the problem type.
    pub tipo_problema: &'static str,
}

impl From<Segnalazione> for ScanSegnalazione {
    fn from(segnalazione: Segnalazione) -> Self {
        Self {
            percorso: segnalazione.percorso.to_string_lossy().into_owned(),
            chiave: segnalazione.chiave,
            tipo_problema: tipo_problema_chiave(segnalazione.tipo_problema),
        }
    }
}

/// Stable machine token of a problem type, mirrored by the web client.
fn tipo_problema_chiave(tipo: TipoProblema) -> &'static str {
    match tipo {
        TipoProblema::SegretoSospetto => "segreto_sospetto",
    }
}

/// `GET /api/regia/scan` answer.
#[derive(Debug, Serialize)]
pub struct ScanResponse {
    /// Findings, sorted by path, key and type.
    pub segnalazioni: Vec<ScanSegnalazione>,
    /// Why the list is empty, when it is not simply "nothing found".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messaggio: Option<String>,
}

/// Where the served profile keeps its regia configuration.
fn config_path(profile: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("regia")
        .join(profile)
        .join(CONFIG_FILE))
}

/// Roots to scan: explicit query roots win, otherwise the configuration's.
///
/// A missing or empty configuration is not an error: the list stays empty and
/// a message explains what to do. Only the roots are read out of the file.
fn risolvi_radici(
    radici_query: Vec<PathBuf>,
    percorso_config: &Path,
) -> anyhow::Result<(Vec<PathBuf>, Option<String>)> {
    if !radici_query.is_empty() {
        return Ok((radici_query, None));
    }
    if !percorso_config.exists() {
        return Ok((
            Vec::new(),
            Some(format!(
                "No regia configuration at {}: run `aoe regia setup` or pass ?root=",
                percorso_config.display()
            )),
        ));
    }
    let testo = std::fs::read_to_string(percorso_config)?;
    let config: RegiaConfig = serde_json::from_str(&testo)?;
    let messaggio = config.radici.is_empty().then(|| {
        "The regia configuration has no roots: run `aoe regia setup` or pass ?root=".to_string()
    });
    Ok((config.radici, messaggio))
}

async fn scan_regia(state: &AppState, radici: Vec<PathBuf>) -> anyhow::Result<ScanResponse> {
    // Resolve the profile's configuration path, then scan without holding the
    // profile namespace.
    let percorso_config = state.blocking_on_served_profile(config_path).await??;
    tokio::task::spawn_blocking(move || -> anyhow::Result<ScanResponse> {
        let (radici, messaggio) = risolvi_radici(radici, &percorso_config)?;
        let segnalazioni = scansiona(&radici)
            .into_iter()
            .map(ScanSegnalazione::from)
            .collect();
        Ok(ScanResponse {
            segnalazioni,
            messaggio,
        })
    })
    .await?
}

/// `GET /api/regia/scan`: configuration findings of the served profile.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn regia_scan(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ScanQuery>,
) -> Response {
    match scan_regia(&state, query.root).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "regia configuration scan failed");
            failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "regia_scan_failed",
                "The regia configuration could not be scanned",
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

    #[test]
    fn roots_come_from_the_regia_configuration() {
        let dir = tempdir().unwrap();
        let config = dir.path().join(CONFIG_FILE);
        std::fs::write(&config, r#"{"radici":["/tmp/uno","/tmp/due"]}"#).unwrap();
        let (radici, messaggio) = risolvi_radici(Vec::new(), &config).unwrap();
        assert_eq!(
            radici,
            vec![PathBuf::from("/tmp/uno"), PathBuf::from("/tmp/due")]
        );
        assert!(messaggio.is_none());
    }

    #[test]
    fn query_roots_win_over_the_configuration() {
        let dir = tempdir().unwrap();
        let config = dir.path().join(CONFIG_FILE);
        std::fs::write(&config, r#"{"radici":["/tmp/uno"]}"#).unwrap();
        let (radici, messaggio) =
            risolvi_radici(vec![PathBuf::from("/tmp/query")], &config).unwrap();
        assert_eq!(radici, vec![PathBuf::from("/tmp/query")]);
        assert!(messaggio.is_none());
    }

    #[test]
    fn a_missing_configuration_is_an_empty_list_with_a_message() {
        let dir = tempdir().unwrap();
        let (radici, messaggio) =
            risolvi_radici(Vec::new(), &dir.path().join(CONFIG_FILE)).unwrap();
        assert!(radici.is_empty());
        assert!(messaggio.unwrap().contains("aoe regia setup"));
    }

    #[test]
    fn the_scan_json_never_contains_a_value() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"api_key":"VALORE-FINTO-MAI-ESPORRE","model":"x"}"#,
        )
        .unwrap();
        let segnalazioni: Vec<ScanSegnalazione> = scansiona(&[dir.path().to_path_buf()])
            .into_iter()
            .map(ScanSegnalazione::from)
            .collect();
        assert_eq!(segnalazioni.len(), 1);
        assert_eq!(segnalazioni[0].chiave, "api_key");
        assert_eq!(segnalazioni[0].tipo_problema, "segreto_sospetto");
        let json = serde_json::to_string(&ScanResponse {
            segnalazioni,
            messaggio: None,
        })
        .unwrap();
        assert!(json.contains("api_key"));
        assert!(!json.contains("VALORE-FINTO-MAI-ESPORRE"));
    }
}
