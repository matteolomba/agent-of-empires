//! Regia approval endpoints: the durable queue the supervisor dispatch reads.
//!
//! `GET /api/regia/approvazioni` returns the queue; `POST /api/regia/approva`
//! and `POST /api/regia/rifiuta` move one proposal. The state file lives under
//! the served profile's app dir; the v1 `supervisore.json` is imported once by
//! [`crate::regia::approvals::migrate_from_supervisore`], not by these routes.
//! Authentication is the server-wide middleware, so the v1 guards (token
//! outside localhost, Origin) apply unchanged.

use std::convert::Infallible;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Query, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use serde::{Deserialize, Serialize};
use tokio_stream::{wrappers::BroadcastStream, StreamExt};

use super::{api_error, AppState};
use crate::cli::regia::{RegiaConfig, CONFIG_FILE};
use crate::daemon::regia_knowledge::KnowledgeItem;
use crate::regia::approvals::{self, ApprovalQueue, VoceCoda, APPROVAZIONI_FILE, STATO_APPROVATA};
use crate::regia::dispatch::{self, Azione as AzioneDispatch, CAP_AZIONI};
use crate::regia::registry::{build_registry, voce_del_progetto, Registry, Voce as VoceRegistro};
use crate::regia::setup::{scansiona, Segnalazione, TipoProblema};
use crate::session::{Config, Instance, Storage};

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

/// Target kind of `POST /api/regia/azioni`: an OpenSpec change (default,
/// v1-compatible) or a central-knowledge item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KindAzioni {
    /// OpenSpec change id in the served profile's registry.
    #[default]
    Change,
    /// Central-knowledge item id, resolved against the tick snapshot.
    Item,
}

fn kind_predefinito() -> KindAzioni {
    KindAzioni::Change
}

/// Body of `POST /api/regia/azioni`.
#[derive(Debug, Deserialize)]
pub struct AzioniBody {
    /// One of the four dashboard actions; serde rejects an unknown name.
    pub azione: AzioneDispatch,
    /// OpenSpec change id, or knowledge item id when `kind` is `item`.
    pub change: String,
    /// Target kind; absent means a change, as before this field existed.
    #[serde(default = "kind_predefinito")]
    pub kind: KindAzioni,
    /// Optional model, only honored by actions that accept one.
    #[serde(default)]
    pub modello: Option<String>,
    /// Board project of the change; disambiguates a change id shared by
    /// several projects. Absent from older clients.
    #[serde(default)]
    pub progetto: Option<String>,
}

/// Why an action request was refused before touching the queue.
#[derive(Debug)]
enum ErroreAzione {
    /// No open change has this id.
    ChangeSconosciuta(String),
    /// The same change id exists in more than one project.
    ChangeAmbigua(String),
    /// No knowledge item in the current snapshot has this id.
    ItemSconosciuto(String),
    /// A model starting with `-` could be read as an omp flag.
    ModelloNonValido,
    /// Anything else (registry, queue or storage failure).
    Altro(anyhow::Error),
}

impl fmt::Display for ErroreAzione {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChangeSconosciuta(change) => write!(f, "change sconosciuta: {change}"),
            Self::ChangeAmbigua(change) => write!(f, "change ambigua: {change}"),
            Self::ItemSconosciuto(id) => write!(f, "item knowledge sconosciuto: {id}"),
            Self::ModelloNonValido => write!(f, "modello non valido"),
            Self::Altro(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for ErroreAzione {}

impl From<anyhow::Error> for ErroreAzione {
    fn from(error: anyhow::Error) -> Self {
        Self::Altro(error)
    }
}

/// What one action request produced.
enum EsitoAzioni {
    /// The approved entry written to the queue.
    Accodata(VoceCoda),
    /// Two entries were already approved or sent and not dispatched yet.
    CapPieno,
}

/// Counter that keeps two clicks in the same millisecond distinct.
static AZIONE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Stable id of a web action entry: target, change and a unique suffix.
fn id_azione(sessione: &str, change: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|durata| durata.as_millis())
        .unwrap_or(0);
    let seq = AZIONE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{sessione}|{change}|web-{}-{millis}-{seq}",
        std::process::id()
    )
}

/// Resolves one change id to its registry entry, refusing ambiguity.
fn risolvi_change<'a>(
    registro: &'a Registry,
    change: &str,
    progetto: Option<&str>,
) -> Result<&'a VoceRegistro, ErroreAzione> {
    let mut trovate = registro
        .voci
        .iter()
        .filter(|voce| voce.id == change && progetto.is_none_or(|nome| voce.progetto == nome));
    match (trovate.next(), trovate.next()) {
        (Some(voce), None) => Ok(voce),
        (None, _) => Err(ErroreAzione::ChangeSconosciuta(change.to_string())),
        (Some(_), Some(_)) => Err(ErroreAzione::ChangeAmbigua(change.to_string())),
    }
}

/// Whether two stored paths name the same project directory.
fn stessa_cartella(a: &str, b: &str) -> bool {
    let normale = |path: &str| path.trim_end_matches(['/', '\\']).to_string();
    normale(a) == normale(b)
}

/// Default session for a project: a live row in that directory, idle first.
fn sessione_predefinita<'a>(istanze: &'a [Instance], progetto_path: &str) -> Option<&'a Instance> {
    use crate::session::Status;
    istanze
        .iter()
        .filter(|istanza| {
            istanza.trashed_at.is_none() && stessa_cartella(&istanza.project_path, progetto_path)
        })
        .min_by_key(|istanza| match istanza.status {
            Status::Idle => 0,
            Status::Waiting => 1,
            Status::Running => 2,
            Status::Starting | Status::Creating => 3,
            _ => 4,
        })
}

/// Model for an action: the explicit pick, else the session's, else the
/// configured omp default. Actions that do not accept a model get none.
fn scegli_modello(
    azione: AzioneDispatch,
    richiesto: Option<&str>,
    sessione: Option<&str>,
    configurato: Option<&str>,
) -> Result<Option<String>, ErroreAzione> {
    if !azione.usa_modello() {
        return Ok(None);
    }
    if let Some(modello) = richiesto.map(str::trim).filter(|m| !m.is_empty()) {
        if modello.starts_with('-') {
            return Err(ErroreAzione::ModelloNonValido);
        }
        return Ok(Some(modello.to_string()));
    }
    Ok([sessione, configurato]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|modello| !modello.is_empty())
        .map(str::to_string))
}

/// Configured default model of the omp Agent, if the configuration loads.
fn modello_configurato() -> Option<String> {
    Config::load()
        .ok()?
        .acp
        .acp_defaults_for("omp")
        .and_then(|defaults| defaults.model())
}

/// Builds the approved queue entry of one action.
fn costruisci_voce(
    azione: AzioneDispatch,
    change: &str,
    voce_registro: &VoceRegistro,
    sessione: &str,
    modello: Option<String>,
) -> Result<VoceCoda, ErroreAzione> {
    Ok(VoceCoda {
        id: id_azione(sessione, change),
        sessione: sessione.to_string(),
        progetto: voce_registro.progetto.clone(),
        change: change.to_string(),
        fetta: voce_registro
            .fette
            .iter()
            .find(|fetta| !fetta.fatta)
            .map(|fetta| fetta.n.clone())
            .unwrap_or_else(|| "-".to_string()),
        titolo: azione.titolo().to_string(),
        collisioni_basse: 0,
        collisioni_alte: 0,
        testo: dispatch::prompt_azione(azione, change, &voce_registro.progetto)?,
        modello: modello.unwrap_or_default(),
        stato: STATO_APPROVATA.to_string(),
        approvata_il: approvals::now_utc_iso8601(),
        tentativi: 0,
        ultimo_esito: String::new(),
        ..Default::default()
    })
}

/// Resolves one knowledge item id against the tick snapshot.
fn risolvi_item<'a>(
    items: &'a [KnowledgeItem],
    id: &str,
) -> Result<&'a KnowledgeItem, ErroreAzione> {
    items
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| ErroreAzione::ItemSconosciuto(id.to_string()))
}

/// Builds the approved queue entry of one action on a knowledge item. The
/// item id travels in `change` (the queue has no kind field) and in the
/// prompt text, so the dispatched session file carries it; the project is
/// the item's project, which the tick resolves to a registered root when
/// one bears that name.
fn costruisci_voce_item(
    azione: AzioneDispatch,
    item: &KnowledgeItem,
    sessione: &str,
    modello: Option<String>,
) -> Result<VoceCoda, ErroreAzione> {
    let base = dispatch::prompt_azione(azione, &item.titolo, &item.progetto)?;
    Ok(VoceCoda {
        id: id_azione(sessione, &item.id),
        sessione: sessione.to_string(),
        progetto: item.progetto.clone(),
        change: item.id.clone(),
        fetta: "-".to_string(),
        titolo: azione.titolo().to_string(),
        collisioni_basse: 0,
        collisioni_alte: 0,
        testo: format!("{base}\nItem knowledge: {} (id {})", item.titolo, item.id),
        modello: modello.unwrap_or_default(),
        stato: STATO_APPROVATA.to_string(),
        approvata_il: approvals::now_utc_iso8601(),
        tentativi: 0,
        ultimo_esito: String::new(),
        ..Default::default()
    })
}

/// Builds and queues one approved web action.
fn accoda_dal_web(
    path: &Path,
    profile: &str,
    body: AzioniBody,
    items_knowledge: &[KnowledgeItem],
) -> Result<EsitoAzioni, ErroreAzione> {
    let radici = super::board::project_roots(profile)?;
    let registro = build_registry(&radici);

    // The target decides the prompt and the project root used for the
    // default session; a knowledge item has no registry entry, so its root
    // is the first registered project bearing the item's project name.
    enum Bersaglio {
        Change(VoceRegistro),
        Item(KnowledgeItem),
    }
    let (bersaglio, progetto_path) = match body.kind {
        KindAzioni::Change => {
            let voce_registro =
                risolvi_change(&registro, &body.change, body.progetto.as_deref())?.clone();
            let progetto_path = voce_registro.progetto_path.clone();
            (Bersaglio::Change(voce_registro), Some(progetto_path))
        }
        KindAzioni::Item => {
            let item = risolvi_item(items_knowledge, &body.change)?.clone();
            let progetto_path =
                voce_del_progetto(&registro, &item.progetto).map(|voce| voce.progetto_path.clone());
            (Bersaglio::Item(item), progetto_path)
        }
    };

    let istanze = Storage::open_unwatched(profile)
        .and_then(|storage| storage.load_instances_readonly())
        .unwrap_or_default();
    let sessione = progetto_path
        .as_deref()
        .and_then(|percorso| sessione_predefinita(&istanze, percorso));
    let modello = scegli_modello(
        body.azione,
        body.modello.as_deref(),
        sessione.and_then(|istanza| istanza.agent_model.as_deref()),
        modello_configurato().as_deref(),
    )?;
    let sessione_id = sessione.map(|istanza| istanza.id.as_str()).unwrap_or("web");
    let voce = match &bersaglio {
        Bersaglio::Change(voce_registro) => costruisci_voce(
            body.azione,
            &body.change,
            voce_registro,
            sessione_id,
            modello,
        )?,
        Bersaglio::Item(item) => costruisci_voce_item(body.azione, item, sessione_id, modello)?,
    };

    let mut coda = load_or_default(path)?;
    if !coda.accoda_azione(voce.clone(), CAP_AZIONI) {
        return Ok(EsitoAzioni::CapPieno);
    }
    coda.save(path)?;
    Ok(EsitoAzioni::Accodata(voce))
}

/// Runs one action request under the served profile.
async fn esegui_azione(state: &AppState, body: AzioniBody) -> Result<EsitoAzioni, ErroreAzione> {
    let profile = state.served_profile().to_string();
    let path = state
        .blocking_on_served_profile(queue_path)
        .await
        .map_err(|error| ErroreAzione::Altro(error.into()))?
        .map_err(ErroreAzione::Altro)?;
    let items_knowledge = state
        .regia_knowledge
        .read()
        .unwrap_or_else(|veleno| veleno.into_inner())
        .items
        .clone();
    tokio::task::spawn_blocking(move || accoda_dal_web(&path, &profile, body, &items_knowledge))
        .await
        .map_err(|error| ErroreAzione::Altro(error.into()))?
}

/// `POST /api/regia/azioni`: queue one approved dashboard action.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn azioni(
    State(state): State<Arc<AppState>>,
    body: Result<Json<AzioniBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    match esegui_azione(&state, body).await {
        Ok(EsitoAzioni::Accodata(voce)) => (StatusCode::CREATED, Json(voce)).into_response(),
        Ok(EsitoAzioni::CapPieno) => failed(
            StatusCode::TOO_MANY_REQUESTS,
            "azioni_cap",
            "Two actions are already pending dispatch",
        ),
        Err(ErroreAzione::ChangeSconosciuta(change)) => {
            tracing::debug!(target: "server.runtime", %change, "web action for an unknown change");
            failed(
                StatusCode::NOT_FOUND,
                "change_sconosciuta",
                "The change is not in the OpenSpec registry",
            )
        }
        Err(ErroreAzione::ChangeAmbigua(change)) => {
            tracing::debug!(target: "server.runtime", %change, "web action for an ambiguous change");
            failed(
                StatusCode::BAD_REQUEST,
                "change_ambigua",
                "The change id exists in more than one project",
            )
        }
        Err(ErroreAzione::ItemSconosciuto(id)) => {
            tracing::debug!(target: "server.runtime", %id, "web action for an unknown knowledge item");
            failed(
                StatusCode::NOT_FOUND,
                "item_sconosciuto",
                "The knowledge item is not in the current snapshot",
            )
        }
        Err(ErroreAzione::ModelloNonValido) => failed(
            StatusCode::BAD_REQUEST,
            "modello_non_valido",
            "The model must not start with a dash",
        ),
        Err(ErroreAzione::Altro(error)) => {
            tracing::debug!(target: "server.runtime", %error, "web action failed");
            failed(
                StatusCode::BAD_REQUEST,
                "azione_failed",
                "The action could not be queued",
            )
        }
    }
}

/// Roots of `GET /api/regia/scan` from its raw query string.
///
/// `serde_urlencoded` refuses a single `root=...` for a `Vec` field, so the
/// repeated parameter is read by hand: one `root=` also works.
fn radici_dalla_query(raw: &str) -> Vec<PathBuf> {
    raw.split('&')
        .filter_map(|coppia| {
            let (chiave, valore) = coppia.split_once('=')?;
            if decodifica_percentuale(chiave) == "root" {
                Some(PathBuf::from(decodifica_percentuale(valore)))
            } else {
                None
            }
        })
        .collect()
}

/// Percent-decode one query component (`+` is a space); an invalid escape is
/// kept literal.
fn decodifica_percentuale(testo: &str) -> String {
    let bytes = testo.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let esadecimale = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(esadecimale, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
pub async fn regia_scan(State(state): State<Arc<AppState>>, RawQuery(raw): RawQuery) -> Response {
    let radici = radici_dalla_query(raw.as_deref().unwrap_or(""));
    match scan_regia(&state, radici).await {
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

/// `GET /api/regia/board/stream`: board change signals as Server-Sent Events.
///
/// The event carries no snapshot: the client reloads `/api/board` and the
/// queue, so the stream stays small and the state keeps one owner.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn board_stream() -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let stream = BroadcastStream::new(crate::regia::events::subscribe()).map(|event| {
        // A lagged reader lost signals but not the meaning: something changed.
        let _ = event;
        Ok(Event::default().event("board").data("aggiorna"))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Query of `GET /api/regia/change-file`.
#[derive(Debug, Deserialize)]
pub struct ChangeFileQuery {
    /// Project name, matched against the registry.
    pub progetto: String,
    /// Change directory name, matched against the registry.
    pub change: String,
    /// Allowlisted file name; absent means the plan, the proposal or the tasks.
    #[serde(default)]
    pub file: Option<String>,
}

/// File names the endpoint may serve, in fallback order.
const CHANGE_FILES: [&str; 4] = ["plan.html", "proposal.md", "tasks.md", "design.md"];

/// Content type of a served change file.
fn change_file_content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        _ => "text/markdown; charset=utf-8",
    }
}

/// Resolve one allowlisted file inside a change directory, which must stay
/// under its project root. Everything is canonicalized, so `..` and symlinks
/// pointing outside are refused; a missing plan falls back to the change
/// files the web can render.
fn resolve_change_file(
    change_dir: &Path,
    project_root: &Path,
    file: Option<&str>,
) -> Option<PathBuf> {
    let root = project_root.canonicalize().ok()?;
    let change = change_dir.canonicalize().ok()?;
    if !change.starts_with(&root) {
        return None;
    }
    let candidates: Vec<&str> = match file {
        None | Some("plan.html") => CHANGE_FILES.to_vec(),
        Some(name) if CHANGE_FILES.contains(&name) => vec![name],
        Some(_) => return None,
    };
    candidates.into_iter().find_map(|name| {
        let path = change.join(name).canonicalize().ok()?;
        (path.starts_with(&change) && path.is_file()).then_some(path)
    })
}

/// The file one change request resolves to, with its content type. The
/// project and change names are looked up in the registry, never joined into
/// a path.
fn change_file_for(
    registry: &Registry,
    progetto: &str,
    change: &str,
    file: Option<&str>,
) -> Option<(PathBuf, &'static str)> {
    let voce = registry
        .voci
        .iter()
        .find(|voce| voce.progetto == progetto && voce.id == change)?;
    let path = resolve_change_file(
        Path::new(&voce.change_path),
        Path::new(&voce.progetto_path),
        file,
    )?;
    let content_type = change_file_content_type(&path);
    Some((path, content_type))
}

async fn serve_change_file(
    state: &AppState,
    query: ChangeFileQuery,
) -> anyhow::Result<Option<(Vec<u8>, &'static str)>> {
    let roots = state
        .blocking_on_served_profile(super::board::project_roots)
        .await??;
    tokio::task::spawn_blocking(move || {
        let registry = build_registry(&roots);
        let Some((path, content_type)) = change_file_for(
            &registry,
            &query.progetto,
            &query.change,
            query.file.as_deref(),
        ) else {
            return Ok(None);
        };
        Ok(Some((std::fs::read(path)?, content_type)))
    })
    .await?
}

/// The response for one resolved change file: explicit content type, no
/// sniffing, and for HTML a sandbox CSP plus same-origin framing (the
/// dashboard iframes it; the global policy is `DENY`).
fn change_file_response(body: Vec<u8>, content_type: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if content_type.starts_with("text/html") {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox allow-scripts"),
        );
        headers.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
    }
    (headers, body).into_response()
}

/// `GET /api/regia/change-file`: one allowlisted file of a change, confined
/// to its directory. HTML is served under a `sandbox` CSP so even a direct
/// navigation cannot reach the dashboard's origin.
#[tracing::instrument(target = "http.api.regia", skip_all)]
pub async fn change_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ChangeFileQuery>,
) -> Response {
    match serve_change_file(&state, query).await {
        Ok(Some((body, content_type))) => change_file_response(body, content_type),
        Ok(None) => failed(
            StatusCode::NOT_FOUND,
            "change_file_not_found",
            "No such change file",
        ),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "change file lookup failed");
            failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "change_file_failed",
                "The change file could not be read",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    fn voce_registro(id: &str, progetto: &str) -> VoceRegistro {
        VoceRegistro {
            id: id.to_string(),
            progetto: progetto.to_string(),
            progetto_path: format!("/progetti/{progetto}"),
            change_path: format!("/progetti/{progetto}/openspec/changes/{id}"),
            stato: crate::regia::registry::Stato::InCorso,
            tasks_totali: 2,
            tasks_fatte: 1,
            fette: vec![
                crate::regia::registry::Fetta {
                    n: "1.1".to_string(),
                    titolo: "prima".to_string(),
                    fatta: true,
                },
                crate::regia::registry::Fetta {
                    n: "1.2".to_string(),
                    titolo: "seconda".to_string(),
                    fatta: false,
                },
            ],
            fette_bloccate: Vec::new(),
            file: Vec::new(),
            capacita: Vec::new(),
            decisioni_aperte: Vec::new(),
        }
    }

    fn voce_coda(id: &str, stato: &str) -> VoceCoda {
        VoceCoda {
            id: id.to_string(),
            sessione: "s1".to_string(),
            progetto: "p".to_string(),
            change: "c".to_string(),
            fetta: "1.1".to_string(),
            titolo: "titolo".to_string(),
            collisioni_basse: 0,
            collisioni_alte: 0,
            testo: "prompt segreto".to_string(),
            modello: String::new(),
            stato: stato.to_string(),
            approvata_il: "2026-12-12T10:00:00+00:00".to_string(),
            tentativi: 0,
            ultimo_esito: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn a_web_action_builds_an_approved_entry_without_the_prompt_in_history() {
        let registro = voce_registro("c1", "p");
        let voce = costruisci_voce(
            AzioneDispatch::SecondoAgente,
            "c1",
            &registro,
            "s1",
            Some("opus".to_string()),
        )
        .unwrap();
        assert_eq!(voce.stato, STATO_APPROVATA);
        assert_eq!(voce.progetto, "p");
        assert_eq!(voce.fetta, "1.2");
        assert_eq!(voce.modello, "opus");
        assert!(voce.testo.contains("procedura `implementa`"));
        assert!(!voce.approvata_il.is_empty());

        let mut coda = ApprovalQueue::default();
        assert!(coda.accoda_azione(voce.clone(), CAP_AZIONI));
        assert_eq!(coda.voci().len(), 1);
        assert_eq!(coda.voci()[0], voce);
        let evento = coda.storia().last().unwrap();
        assert_eq!(evento.evento, "azione");
        assert_eq!(evento.esito, "approvata");
        let storia = serde_json::to_string(coda.storia()).unwrap();
        assert!(!storia.contains("prompt"));
    }

    #[test]
    fn the_pending_cap_refuses_a_third_entry() {
        let mut coda = ApprovalQueue::default();
        assert!(coda.accoda_azione(voce_coda("a", STATO_APPROVATA), CAP_AZIONI));
        assert!(coda.accoda_azione(
            voce_coda("b", crate::regia::approvals::STATO_INVIATA),
            CAP_AZIONI
        ));
        assert!(!coda.accoda_azione(voce_coda("c", STATO_APPROVATA), CAP_AZIONI));
        assert_eq!(coda.voci().len(), CAP_AZIONI);
        assert_eq!(coda.pendenti(), CAP_AZIONI);
    }

    #[test]
    fn an_unknown_action_is_rejected_by_serde() {
        let body = serde_json::json!({"azione": "sconosciuta", "change": "c"});
        assert!(serde_json::from_value::<AzioniBody>(body).is_err());
    }

    #[test]
    fn kind_defaults_to_change_and_item_parses() {
        let senza_kind: AzioniBody =
            serde_json::from_value(serde_json::json!({"azione": "bug", "change": "c"})).unwrap();
        assert_eq!(senza_kind.kind, KindAzioni::Change);
        let con_item: AzioniBody = serde_json::from_value(
            serde_json::json!({"azione": "bug", "change": "uuid", "kind": "item"}),
        )
        .unwrap();
        assert_eq!(con_item.kind, KindAzioni::Item);
        let kind_strano = serde_json::json!({"azione": "bug", "change": "c", "kind": "altro"});
        assert!(serde_json::from_value::<AzioniBody>(kind_strano).is_err());
    }

    fn item_prova(id: &str) -> KnowledgeItem {
        KnowledgeItem {
            id: id.to_string(),
            titolo: "Open".to_string(),
            progetto: "ambiente-docs".to_string(),
            stato: "aperto".to_string(),
            categoria: "issue".to_string(),
            testo_breve: "I-01".to_string(),
            chiave_esterna: None,
        }
    }

    #[test]
    fn an_item_action_builds_a_voice_carrying_the_item_id() {
        let item = item_prova("uuid-item-1");
        let voce = costruisci_voce_item(AzioneDispatch::Revisione, &item, "web", None).unwrap();
        assert_eq!(voce.change, "uuid-item-1");
        assert_eq!(voce.progetto, "ambiente-docs");
        assert_eq!(voce.fetta, "-");
        assert!(voce.testo.contains("uuid-item-1"));
        assert!(voce.testo.contains("procedura `revisione`"));
        assert!(matches!(
            risolvi_item(std::slice::from_ref(&item), "manca"),
            Err(ErroreAzione::ItemSconosciuto(_))
        ));
    }

    #[test]
    fn an_unknown_change_is_a_typed_error() {
        let registro = Registry {
            schema: crate::regia::registry::SCHEMA,
            voci: vec![voce_registro("c1", "p")],
        };
        assert!(matches!(
            risolvi_change(&registro, "manca", None),
            Err(ErroreAzione::ChangeSconosciuta(_))
        ));
        assert_eq!(risolvi_change(&registro, "c1", None).unwrap().progetto, "p");
    }

    #[tokio::test]
    async fn azioni_is_refused_in_read_only_mode() {
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.read_only = true
            });
        let body = AzioniBody {
            azione: AzioneDispatch::Miglioramenti,
            change: "c1".to_string(),
            kind: KindAzioni::Change,
            modello: None,
            progetto: None,
        };
        let response = azioni(State(state), Ok(Json(body))).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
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

    fn change_registry(change_path: &Path) -> Registry {
        Registry {
            schema: 1,
            voci: vec![VoceRegistro {
                progetto_path: change_path.display().to_string(),
                change_path: change_path.display().to_string(),
                ..voce_registro("uno", "alpha")
            }],
        }
    }

    #[test]
    fn change_file_serves_the_plan_and_falls_back_to_the_change_files() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("proposal.md"), "# proposta").unwrap();
        let registry = change_registry(dir.path());

        let (path, content_type) =
            change_file_for(&registry, "alpha", "uno", Some("plan.html")).unwrap();
        assert_eq!(path.file_name().unwrap(), "proposal.md");
        assert_eq!(content_type, "text/markdown; charset=utf-8");

        fs::write(dir.path().join("plan.html"), "<p>piano</p>").unwrap();
        let (path, content_type) = change_file_for(&registry, "alpha", "uno", None).unwrap();
        assert_eq!(path.file_name().unwrap(), "plan.html");
        assert_eq!(content_type, "text/html; charset=utf-8");
    }

    #[test]
    fn change_file_refuses_unknown_changes_and_names_outside_the_allowlist() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("tasks.md"), "- [ ] 1.1").unwrap();
        let registry = change_registry(dir.path());

        assert!(change_file_for(&registry, "..", "../../etc", Some("tasks.md")).is_none());
        assert!(change_file_for(&registry, "alpha", "uno", Some("../../etc/passwd")).is_none());
        assert!(change_file_for(&registry, "alpha", "uno", Some("tasks.md")).is_some());
        // An explicitly requested file never falls back to another one.
        assert!(change_file_for(&registry, "alpha", "uno", Some("design.md")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn change_file_refuses_a_symlink_leading_outside_the_change() {
        let dir = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("plan.html"), "<p>fuori</p>").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("plan.html"),
            dir.path().join("plan.html"),
        )
        .unwrap();
        let registry = change_registry(dir.path());

        assert!(change_file_for(&registry, "alpha", "uno", Some("plan.html")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn change_file_refuses_a_change_dir_symlinked_outside_the_project() {
        let project = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("plan.html"), "<p>fuori</p>").unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("changes")).unwrap();
        let registry = Registry {
            schema: 1,
            voci: vec![VoceRegistro {
                progetto_path: project.path().display().to_string(),
                change_path: project.path().join("changes").display().to_string(),
                ..voce_registro("uno", "alpha")
            }],
        };

        assert!(change_file_for(&registry, "alpha", "uno", Some("plan.html")).is_none());
    }

    #[test]
    fn a_project_name_resolves_an_ambiguous_change() {
        let registro = Registry {
            schema: 1,
            voci: vec![voce_registro("uno", "alpha"), voce_registro("uno", "beta")],
        };

        assert!(matches!(
            risolvi_change(&registro, "uno", None),
            Err(ErroreAzione::ChangeAmbigua(_))
        ));
        assert_eq!(
            risolvi_change(&registro, "uno", Some("beta"))
                .unwrap()
                .progetto,
            "beta"
        );
        assert!(matches!(
            risolvi_change(&registro, "uno", Some("gamma")),
            Err(ErroreAzione::ChangeSconosciuta(_))
        ));
    }

    #[tokio::test]
    async fn change_file_html_is_frameable_only_by_its_origin() {
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route(
                "/html",
                axum::routing::get(|| async {
                    change_file_response(b"<p>piano</p>".to_vec(), "text/html; charset=utf-8")
                }),
            )
            .route(
                "/md",
                axum::routing::get(|| async {
                    change_file_response(b"# proposta".to_vec(), "text/markdown; charset=utf-8")
                }),
            )
            .layer(axum::middleware::from_fn(
                crate::server::access::security_headers,
            ));
        let get = |path: &str| {
            axum::http::Request::get(path)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let header = |response: &Response, name: &str| {
            response
                .headers()
                .get(name)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };

        let response = app.clone().oneshot(get("/html")).await.unwrap();
        assert_eq!(
            header(&response, "content-type"),
            "text/html; charset=utf-8"
        );
        assert_eq!(header(&response, "x-content-type-options"), "nosniff");
        assert_eq!(header(&response, "x-frame-options"), "SAMEORIGIN");
        assert_eq!(
            header(&response, "content-security-policy"),
            "sandbox allow-scripts"
        );

        let response = app.oneshot(get("/md")).await.unwrap();
        assert_eq!(
            header(&response, "content-type"),
            "text/markdown; charset=utf-8"
        );
        assert_eq!(header(&response, "x-frame-options"), "DENY");
    }

    #[tokio::test]
    async fn board_stream_serves_event_stream_and_forwards_a_board_signal() {
        let response = board_stream().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );

        let mut body = response.into_body().into_data_stream();
        crate::regia::events::board_changed();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.next())
            .await
            .expect("a frame within a second")
            .expect("one frame")
            .expect("readable frame");
        let testo = String::from_utf8_lossy(&frame);
        assert!(testo.contains("event: board"), "{testo}");
        assert!(testo.contains("data: aggiorna"), "{testo}");
    }

    #[test]
    fn query_roots_accept_one_repeated_and_encoded_values() {
        assert_eq!(
            radici_dalla_query("root=/tmp/a"),
            vec![PathBuf::from("/tmp/a")]
        );
        assert_eq!(
            radici_dalla_query("root=/tmp/a&root=/tmp/b"),
            vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]
        );
        assert_eq!(
            radici_dalla_query("altro=x&root=/tmp/con%20spazio"),
            vec![PathBuf::from("/tmp/con spazio")]
        );
        assert!(radici_dalla_query("").is_empty());
    }
}
