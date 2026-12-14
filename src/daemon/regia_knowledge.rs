//! Brain-mcp gateway client for the regia knowledge source.
//!
//! The daemon talks to the central gateway (`mcp.lomba.dev`) over streamable
//! HTTP MCP: one `initialize` handshake, then `tools/call` requests with a
//! dedicated bearer token. Only the read side lives here (task 1.1 of the
//! `regia-knowledge-sources` change); the writeback of outcomes is added by
//! task 5.1 on the same transport.
//!
//! Resilience contract, per the standing rules for every external call:
//! connect and total timeouts on every request, retry with exponential
//! backoff plus jitter only for idempotent reads (transport failures, HTTP
//! 5xx, gateway "unavailable" RPC errors), never for auth/validation errors.
//! A missing token yields no client at all: callers degrade the knowledge
//! section and keep the OpenSpec board and tick running.
//!
//! Token values are read from the daemon environment or from token files
//! named by the environment, trimmed in place, and never logged.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::regia::dispatch::RiferimentoContesto;

/// Default gateway endpoint of the homelab brain-mcp proxy.
pub const URL_PREDEFINITA: &str = "https://mcp.lomba.dev/mcp";

/// Environment variable with the gateway URL override.
pub const ENV_URL: &str = "AOE_BRAIN_MCP_URL";
/// Environment variable with the read-only brain-mcp token.
pub const ENV_TOKEN_LETTURA: &str = "AOE_BRAIN_READ_TOKEN";
/// Environment variable with the path of the read-only token file.
pub const ENV_FILE_TOKEN_LETTURA: &str = "AOE_BRAIN_READ_TOKEN_FILE";
/// Environment variable with the writeback brain-mcp token.
pub const ENV_TOKEN_SCRITTURA: &str = "AOE_BRAIN_WRITE_TOKEN";
/// Environment variable with the path of the writeback token file.
pub const ENV_FILE_TOKEN_SCRITTURA: &str = "AOE_BRAIN_WRITE_TOKEN_FILE";
/// Knowledge category of dispatch outcome notes.
pub const CATEGORIA_ESITO: &str = "storico";

/// Connect timeout applied to every gateway request.
const TIMEOUT_COLLEGAMENTO: Duration = Duration::from_secs(3);
/// Total timeout applied to every gateway request.
const TIMEOUT_RICHIESTA: Duration = Duration::from_secs(10);
/// Attempts for one idempotent read, first try included.
const TENTATIVI_MAX: u32 = 3;
/// Base of the exponential retry backoff.
const BACKOFF_BASE: Duration = Duration::from_millis(250);
/// Cap of the retry backoff, jitter excluded.
const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Maximum length of the short text carried by a mapped item.
const TESTO_BREVE_MAX: usize = 240;

/// References read from the knowledge for one dispatch context.
pub const LIMITE_CONTESTO_KNOWLEDGE: u32 = 5;
/// References read from the central memory for one dispatch context.
pub const LIMITE_CONTESTO_MEMORIA: u32 = 3;

/// Category read as the board work source.
pub const CATEGORIA_SORGENTE: &str = "issue";
/// Page size of the board source read.
pub const LIMITE_SORGENTE: u32 = 50;
/// Titles of closed-section documents, excluded from the open items. The
/// knowledge imports whole `ISSUES.md` sections as single documents, so a
/// closed section arrives as one document titled like these.
const TITOLI_CHIUSI: &[&str] = &[
    "chiusi di recente",
    "chiuso",
    "chiusi",
    "done",
    "fatto",
    "fatti",
    "completato",
    "completati",
];

/// Filter of the board source read: every `issue` document, newest page
/// first as the gateway returns it. The empty query is the gateway browse
/// mode (verified live against the proxy).
pub fn filtro_sorgente() -> FiltroRicerca {
    FiltroRicerca {
        query: String::new(),
        categoria: Some(CATEGORIA_SORGENTE.to_string()),
        campo_stato: None,
        progetto: None,
        limite: LIMITE_SORGENTE,
    }
}

/// One open work item of the central knowledge, as the board needs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KnowledgeItem {
    /// Stable document id in the knowledge base.
    pub id: String,
    /// Document title.
    pub titolo: String,
    /// Owning project; never empty (falls back to the corpus, then
    /// `generale`).
    pub progetto: String,
    /// Work state when the document carries one (`campi.stato`), else the
    /// classification state of the document.
    pub stato: String,
    /// Knowledge category id (for example `issue`).
    pub categoria: String,
    /// Short text: synthesis, excerpt or head of the document text.
    pub testo_breve: String,
    /// External stable key when the document carries one.
    pub chiave_esterna: Option<String>,
}

/// Snapshot of the knowledge source served in `/api/board`: the last
/// successful refresh, or the section error when the source is down. Items
/// are kept from the last success so a transient outage does not blank the
/// board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SnapshotKnowledge {
    /// Open items of the last successful read, sorted by project and title.
    #[serde(default)]
    pub items: Vec<KnowledgeItem>,
    /// Section error message when the last refresh failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errore: Option<String>,
    /// ISO instant of the last successful refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggiornato_il: Option<String>,
}

/// Keeps only the open items of a source read and normalizes their state:
/// documents closed by field or by closed-section title are dropped, and a
/// classification-only state (`classificato` and peers) reads as `aperto`,
/// which is what an `issue` document in the source is.
pub fn elementi_aperti(items: Vec<KnowledgeItem>) -> Vec<KnowledgeItem> {
    let mut aperti: Vec<KnowledgeItem> = items
        .into_iter()
        .filter(|item| !chiuso(item))
        .map(|mut item| {
            if matches!(
                item.stato.as_str(),
                "" | "da_classificare" | "classificato" | "in_review"
            ) {
                item.stato = "aperto".to_string();
            }
            item
        })
        .collect();
    aperti.sort_by(|a, b| {
        a.progetto
            .to_lowercase()
            .cmp(&b.progetto.to_lowercase())
            .then_with(|| a.titolo.to_lowercase().cmp(&b.titolo.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    aperti
}

/// Whether an item is closed: by its work-state field, or by the title of
/// the closed section it was imported from.
fn chiuso(item: &KnowledgeItem) -> bool {
    item.stato.eq_ignore_ascii_case("chiuso")
        || TITOLI_CHIUSI.contains(&item.titolo.trim().to_lowercase().as_str())
}

/// One dispatch outcome note to save in the central knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotaEsito {
    /// Note title.
    pub titolo: String,
    /// Note body: outcome metadata of the finished session.
    pub testo: String,
    /// Owning project.
    pub progetto: String,
    /// Outcome label stored in the `esito` field.
    pub esito: String,
    /// Linked change id or knowledge item id.
    pub change: String,
    /// Deterministic external key; re-sending updates the same note.
    pub chiave_esterna: String,
}

/// Extracts the note id from an ingest payload: flat `id`, or nested under
/// `documento` / the gateway `untrusted_content` wrapper.
pub fn estrai_id_nota(valore: &Value) -> Result<String, KnowledgeError> {
    let id = valore
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .or_else(|| {
            valore
                .get("documento")
                .and_then(|documento| documento.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
        })
        .or_else(|| {
            valore
                .get("untrusted_content")?
                .as_array()?
                .first()?
                .get("id")?
                .as_str()
                .filter(|id| !id.trim().is_empty())
        });
    id.map(str::to_string)
        .ok_or_else(|| KnowledgeError::Protocollo("note id missing".into()))
}

/// Search filter of one `knowledge_search` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FiltroRicerca {
    /// Full-text query; the gateway rejects an empty one.
    pub query: String,
    /// Single category id; sent as a one-element array, the shape the
    /// gateway validates.
    pub categoria: Option<String>,
    /// Value of the `stato` document field to match, when filtering on it.
    pub campo_stato: Option<String>,
    /// Project filter.
    pub progetto: Option<String>,
    /// Maximum number of results (gateway accepts 1..=50).
    pub limite: u32,
}

/// Failure of one gateway call. Messages never carry the token.
#[derive(Debug, thiserror::Error)]
pub enum KnowledgeError {
    /// The gateway answered with an HTTP status outside 2xx.
    #[error("brain-mcp gateway answered HTTP {0}")]
    Http(u16),
    /// Transport failure after the retries of an idempotent read.
    #[error("brain-mcp gateway unreachable: {0}")]
    Trasporto(String),
    /// JSON-RPC error returned by the gateway.
    #[error("brain-mcp RPC error {code}: {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// JSON-RPC error message.
        message: String,
    },
    /// The tool reported a failure in its result payload.
    #[error("brain-mcp tool failed: {0}")]
    Tool(String),
    /// The response does not have the expected shape.
    #[error("brain-mcp response malformed: {0}")]
    Protocollo(String),
}

impl KnowledgeError {
    /// Whether retrying the same read can plausibly succeed.
    fn ritentabile(&self) -> bool {
        match self {
            Self::Trasporto(_) => true,
            Self::Http(status) => *status >= 500,
            Self::Rpc { code, .. } => *code == -32000,
            Self::Tool(_) | Self::Protocollo(_) => false,
        }
    }
}

/// Client of the brain-mcp gateway for read calls.
pub struct ClientBrain {
    http: reqwest::Client,
    url: String,
    /// Bearer token; never logged, never put in error messages.
    token: String,
    sessione: Mutex<Option<String>>,
    inizializzato: Mutex<bool>,
    prossimo_id: AtomicI64,
    backoff_base: Duration,
}

impl ClientBrain {
    /// Builds a client for `url` with the given bearer `token`.
    pub fn nuovo(url: &str, token: &str) -> Result<Self, KnowledgeError> {
        let http = reqwest::Client::builder()
            .connect_timeout(TIMEOUT_COLLEGAMENTO)
            .timeout(TIMEOUT_RICHIESTA)
            .build()
            .map_err(|error| KnowledgeError::Trasporto(error.to_string()))?;
        Ok(Self {
            http,
            url: url.to_string(),
            token: token.to_string(),
            sessione: Mutex::new(None),
            inizializzato: Mutex::new(false),
            prossimo_id: AtomicI64::new(1),
            backoff_base: BACKOFF_BASE,
        })
    }

    /// Write client from the environment, same resolution as
    /// [`Self::lettura_da_env`] but with the writeback token. `None` when
    /// no write token is configured: writeback is then disabled and the
    /// tick keeps running.
    pub fn scrittura_da_env() -> Option<Self> {
        let url = env_non_vuota(ENV_URL).unwrap_or_else(|| URL_PREDEFINITA.to_string());
        let token = token_da_env(ENV_TOKEN_SCRITTURA, ENV_FILE_TOKEN_SCRITTURA)?;
        match Self::nuovo(&url, &token) {
            Ok(client) => Some(client),
            Err(error) => {
                tracing::warn!(
                    target: "server.regia_knowledge",
                    %error,
                    "brain-mcp write client not built; writeback disabled"
                );
                None
            }
        }
    }

    /// Saves one outcome note with `knowledge_ingest` and returns its id.
    /// The external key makes retries upserts, so the read-retry policy of
    /// the transport cannot duplicate the note.
    pub async fn crea_nota(&self, nota: &NotaEsito) -> Result<String, KnowledgeError> {
        let argomenti = json!({
            "titolo": nota.titolo,
            "testo": nota.testo,
            "categoria": CATEGORIA_ESITO,
            "progetto": nota.progetto,
            "campi": {
                "progetto": nota.progetto,
                "esito": nota.esito,
                "change": nota.change,
            },
            "chiave_esterna": nota.chiave_esterna,
            "sintesi": tronca(&nota.testo, 400),
            "tag": ["regia", "writeback"],
            "confirm": true,
        });
        let esito = self.chiama_tool("knowledge_ingest", &argomenti).await?;
        estrai_id_nota(&esito)
    }

    /// Client from the environment: URL from [`ENV_URL`] (default
    /// [`URL_PREDEFINITA`]), read token from [`ENV_TOKEN_LETTURA`] or the
    /// file named by [`ENV_FILE_TOKEN_LETTURA`]. `None` means the knowledge
    /// source is not configured and the caller must degrade that section.
    pub fn lettura_da_env() -> Option<Self> {
        let url = env_non_vuota(ENV_URL).unwrap_or_else(|| URL_PREDEFINITA.to_string());
        let token = token_da_env(ENV_TOKEN_LETTURA, ENV_FILE_TOKEN_LETTURA)?;
        match Self::nuovo(&url, &token) {
            Ok(client) => Some(client),
            Err(error) => {
                tracing::warn!(
                    target: "server.regia_knowledge",
                    %error,
                    "brain-mcp client not built; knowledge source disabled"
                );
                None
            }
        }
    }

    /// Runs one `knowledge_search` and maps the results to items.
    pub async fn cerca(
        &self,
        filtro: &FiltroRicerca,
    ) -> Result<Vec<KnowledgeItem>, KnowledgeError> {
        let mut argomenti = json!({
            "query": filtro.query,
            "limite": filtro.limite.clamp(1, 50),
        });
        if let Some(categoria) = &filtro.categoria {
            argomenti["categoria"] = json!([categoria]);
        }
        if let Some(stato) = &filtro.campo_stato {
            argomenti["campi"] = json!({ "stato": stato });
        }
        if let Some(progetto) = &filtro.progetto {
            argomenti["progetto"] = json!(progetto);
        }
        let esito = self.chiama_tool("knowledge_search", &argomenti).await?;
        mappa_risultati(&esito)
    }

    /// References relevant to a dispatch target: knowledge search plus
    /// central-memory search for project and subject. One failing source
    /// degrades to the other; both failing is an error the caller logs.
    pub async fn contesto(
        &self,
        progetto: &str,
        soggetto: &str,
    ) -> Result<Vec<RiferimentoContesto>, KnowledgeError> {
        let base = if soggetto.trim().is_empty() {
            progetto.trim()
        } else {
            soggetto.trim()
        };
        let query = format!("{base} {progetto}").trim().to_string();
        let knowledge = self
            .cerca(&FiltroRicerca {
                query: query.clone(),
                limite: LIMITE_CONTESTO_KNOWLEDGE,
                ..FiltroRicerca::default()
            })
            .await
            .map(|items| {
                items
                    .into_iter()
                    .map(|item| RiferimentoContesto {
                        id: item.id,
                        titolo: item.titolo,
                        fonte: "knowledge".to_string(),
                    })
                    .collect::<Vec<_>>()
            });
        let memoria = async {
            let esito = self
                .chiama_tool(
                    "memory_search",
                    &json!({ "query": query, "limite": LIMITE_CONTESTO_MEMORIA }),
                )
                .await?;
            mappa_memoria(&esito)
        }
        .await;
        match (knowledge, memoria) {
            (Ok(mut da_knowledge), Ok(mut da_memoria)) => {
                da_knowledge.append(&mut da_memoria);
                Ok(deduplica_riferimenti(da_knowledge))
            }
            (Ok(items), Err(error)) => {
                tracing::warn!(
                    target: "server.regia_knowledge",
                    %error,
                    "memory context search failed; knowledge references only"
                );
                Ok(items)
            }
            (Err(error), Ok(items)) => {
                tracing::warn!(
                    target: "server.regia_knowledge",
                    %error,
                    "knowledge context search failed; memory references only"
                );
                Ok(items)
            }
            (Err(error), Err(_)) => Err(error),
        }
    }

    /// One tool call with session handling and read retries.
    async fn chiama_tool(&self, nome: &str, argomenti: &Value) -> Result<Value, KnowledgeError> {
        self.assicura_sessione().await?;
        let mut ultimo_errore: Option<KnowledgeError> = None;
        for tentativo in 0..TENTATIVI_MAX {
            if tentativo > 0 {
                tokio::time::sleep(backoff(tentativo, self.backoff_base)).await;
            }
            match self.chiamata_singola(nome, argomenti).await {
                Ok(esito) => return Ok(esito),
                Err(error) if error.ritentabile() && tentativo + 1 < TENTATIVI_MAX => {
                    ultimo_errore = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(ultimo_errore
            .unwrap_or_else(|| KnowledgeError::Trasporto("retryable failure exhausted".into())))
    }

    /// One `tools/call` round trip, retries excluded.
    async fn chiamata_singola(
        &self,
        nome: &str,
        argomenti: &Value,
    ) -> Result<Value, KnowledgeError> {
        let id = self.prossimo_id.fetch_add(1, Ordering::Relaxed);
        let corpo = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": nome, "arguments": argomenti },
        });
        let (_, testo) = self.invia(&corpo).await?;
        let frame = estrai_frame(&testo, id)?;
        if let Some(error) = frame.get("error") {
            return Err(KnowledgeError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: testo_campo(error, "message"),
            });
        }
        let risultato = frame
            .get("result")
            .cloned()
            .ok_or_else(|| KnowledgeError::Protocollo("missing result".into()))?;
        if risultato.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(KnowledgeError::Tool(
                testo_contenuto(&risultato).unwrap_or_else(|| "tool returned isError".into()),
            ));
        }
        contenuto_tool(&risultato)
    }

    /// Performs the MCP handshake once and replays the session id when the
    /// gateway issues one (the proxy may also be stateless).
    async fn assicura_sessione(&self) -> Result<(), KnowledgeError> {
        let mut inizializzato = self.inizializzato.lock().await;
        if *inizializzato {
            return Ok(());
        }
        let id = self.prossimo_id.fetch_add(1, Ordering::Relaxed);
        let corpo = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "aoe-regia", "version": "1" },
            },
        });
        let (sessione, _) = self.invia(&corpo).await?;
        let _ = self
            .invia_raw(
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                sessione.as_deref(),
            )
            .await;
        *inizializzato = true;
        Ok(())
    }

    /// Sends one JSON-RPC body and returns the session id plus the raw text.
    async fn invia(&self, corpo: &Value) -> Result<(Option<String>, String), KnowledgeError> {
        let sessione_corrente = self.sessione.lock().await.clone();
        self.invia_raw(corpo, sessione_corrente.as_deref()).await
    }

    async fn invia_raw(
        &self,
        corpo: &Value,
        sessione: Option<&str>,
    ) -> Result<(Option<String>, String), KnowledgeError> {
        let mut richiesta = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .json(corpo);
        if let Some(sessione) = sessione {
            richiesta = richiesta.header("Mcp-Session-Id", sessione);
        }
        let risposta = richiesta
            .send()
            .await
            .map_err(|error| KnowledgeError::Trasporto(error.to_string()))?;
        let status = risposta.status();
        let nuova_sessione = risposta
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|valore| valore.to_str().ok())
            .map(str::to_string);
        if let Some(sessione) = &nuova_sessione {
            *self.sessione.lock().await = Some(sessione.clone());
        }
        if !status.is_success() {
            return Err(KnowledgeError::Http(status.as_u16()));
        }
        let testo = risposta
            .text()
            .await
            .map_err(|error| KnowledgeError::Trasporto(error.to_string()))?;
        Ok((nuova_sessione, testo))
    }
}

/// Non-empty trimmed environment value.
fn env_non_vuota(nome: &str) -> Option<String> {
    std::env::var(nome)
        .ok()
        .filter(|valore| !valore.trim().is_empty())
}

/// Read token from the environment value or from its token file. The file
/// value is trimmed in place and never logged.
fn token_da_env(nome_env: &str, nome_file_env: &str) -> Option<String> {
    if let Some(token) = env_non_vuota(nome_env) {
        return Some(token.trim().to_string());
    }
    let percorso = env_non_vuota(nome_file_env)?;
    let contenuto = std::fs::read_to_string(&percorso).ok()?;
    let token = contenuto.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Exponential backoff with bounded jitter, for retry number `tentativo`.
fn backoff(tentativo: u32, base: Duration) -> Duration {
    let duplicazioni = 2u32.saturating_pow(tentativo.saturating_sub(1));
    let attesa = base.saturating_mul(duplicazioni).min(BACKOFF_MAX);
    let jitter = Duration::from_millis(
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|durata| durata.as_nanos() % 100)
            .unwrap_or(0)) as u64,
    );
    attesa + jitter
}

/// Extracts the JSON-RPC frame of a plain JSON body or of an SSE stream:
/// the frame whose id matches, else the first frame carrying result/error.
fn estrai_frame(testo: &str, id: i64) -> Result<Value, KnowledgeError> {
    let mut frame_con_esito: Option<Value> = None;
    for riga in testo.lines() {
        let payload = riga.strip_prefix("data:").unwrap_or(riga).trim();
        if payload.is_empty() {
            continue;
        }
        let Ok(valore) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if valore.get("id").and_then(Value::as_i64) == Some(id) {
            return Ok(valore);
        }
        if frame_con_esito.is_none()
            && (valore.get("result").is_some() || valore.get("error").is_some())
        {
            frame_con_esito = Some(valore);
        }
    }
    frame_con_esito.ok_or_else(|| KnowledgeError::Protocollo("no JSON-RPC frame".into()))
}

/// Text content of a tool result, when present.
fn testo_contenuto(risultato: &Value) -> Option<String> {
    risultato.get("content")?.as_array().and_then(|blocchi| {
        let testi: Vec<&str> = blocchi
            .iter()
            .filter_map(|blocco| blocco.get("text").and_then(Value::as_str))
            .collect();
        (!testi.is_empty()).then(|| testi.join("\n"))
    })
}

/// Payload of a successful tool result: `structuredContent` when present,
/// else the JSON text content. A tool-level error object is a failure.
fn contenuto_tool(risultato: &Value) -> Result<Value, KnowledgeError> {
    if let Some(strutturato) = risultato.get("structuredContent") {
        if let Some(error) = errore_annidato(strutturato) {
            return Err(KnowledgeError::Tool(error));
        }
        return Ok(strutturato.clone());
    }
    let testo = testo_contenuto(risultato)
        .ok_or_else(|| KnowledgeError::Protocollo("empty tool result".into()))?;
    serde_json::from_str(&testo)
        .map_err(|error| KnowledgeError::Protocollo(format!("tool text is not JSON: {error}")))
}

/// Error message nested in a structured payload (`error` key, also inside
/// the `untrusted_content` wrapper the gateway uses for search results).
fn errore_annidato(valore: &Value) -> Option<String> {
    if let Some(error) = valore.get("error") {
        return Some(testo_campo(error, "message"));
    }
    valore
        .get("untrusted_content")?
        .as_array()
        .and_then(|voci| voci.first())
        .and_then(|voce| voce.get("error"))
        .map(|error| testo_campo(error, "message"))
}

/// String field of a JSON value, empty when absent or not a string.
fn testo_campo(valore: &Value, campo: &str) -> String {
    valore
        .get(campo)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Maps a search payload to items. Accepts both the gateway wrapper
/// (`untrusted_content[0].risultati`) and a flat `risultati` array. Rows
/// without a stable id are skipped; the rest is deduplicated by id keeping
/// the first occurrence.
pub fn mappa_risultati(valore: &Value) -> Result<Vec<KnowledgeItem>, KnowledgeError> {
    let righe = trova_risultati(valore)
        .ok_or_else(|| KnowledgeError::Protocollo("risultati missing".into()))?;
    let mut visti: Vec<String> = Vec::new();
    let mut items = Vec::new();
    for riga in righe {
        let Some(item) = KnowledgeItem::da_voce(riga) else {
            continue;
        };
        if visti.contains(&item.id) {
            continue;
        }
        visti.push(item.id.clone());
        items.push(item);
    }
    Ok(items)
}

/// Maps a `memory_search` payload to references. Memory rows carry a
/// numeric id and the same gateway wrapper as knowledge results.
pub fn mappa_memoria(valore: &Value) -> Result<Vec<RiferimentoContesto>, KnowledgeError> {
    let righe = trova_risultati(valore)
        .ok_or_else(|| KnowledgeError::Protocollo("risultati missing".into()))?;
    let mut riferimenti = Vec::new();
    for riga in righe {
        let id = match riga.get("id") {
            Some(Value::Number(numero)) => numero.to_string(),
            Some(Value::String(testo)) => testo.clone(),
            _ => continue,
        };
        if id.trim().is_empty() {
            continue;
        }
        let titolo = riga
            .get("titolo")
            .and_then(Value::as_str)
            .filter(|testo| !testo.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| id.clone());
        riferimenti.push(RiferimentoContesto {
            id,
            titolo,
            fonte: "memoria".to_string(),
        });
    }
    Ok(riferimenti)
}

/// Deduplicates references by source and id, keeping the first occurrence.
fn deduplica_riferimenti(riferimenti: Vec<RiferimentoContesto>) -> Vec<RiferimentoContesto> {
    let mut visti: Vec<(String, String)> = Vec::new();
    let mut unici = Vec::new();
    for riferimento in riferimenti {
        let chiave = (riferimento.fonte.clone(), riferimento.id.clone());
        if visti.contains(&chiave) {
            continue;
        }
        visti.push(chiave);
        unici.push(riferimento);
    }
    unici
}

/// The results array of a search payload, wrapped or flat.
fn trova_risultati(valore: &Value) -> Option<&Vec<Value>> {
    if let Some(risultati) = valore.get("risultati").and_then(Value::as_array) {
        return Some(risultati);
    }
    valore
        .get("untrusted_content")?
        .as_array()?
        .first()?
        .get("risultati")?
        .as_array()
}

impl KnowledgeItem {
    /// Maps one search row; `None` when the row has no stable id.
    fn da_voce(voce: &Value) -> Option<Self> {
        let id = voce.get("id")?.as_str()?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let campi = voce.get("campi");
        let campo = |nome: &str| {
            campi
                .and_then(|campi| campi.get(nome))
                .and_then(Value::as_str)
                .filter(|testo| !testo.trim().is_empty())
                .map(str::to_string)
        };
        let titolo = voce
            .get("titolo")
            .and_then(Value::as_str)
            .filter(|testo| !testo.trim().is_empty())
            .or_else(|| voce.get("chiave_esterna").and_then(Value::as_str))
            .unwrap_or(&id)
            .to_string();
        let progetto = voce
            .get("progetto")
            .and_then(Value::as_str)
            .filter(|testo| !testo.trim().is_empty())
            .map(str::to_string)
            .or_else(|| campo("progetto"))
            .or_else(|| {
                voce.get("corpus")
                    .and_then(Value::as_str)
                    .filter(|testo| !testo.trim().is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                voce.get("corpus_id")
                    .and_then(Value::as_str)
                    .filter(|testo| !testo.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "generale".to_string());
        let stato = campo("stato")
            .or_else(|| {
                voce.get("stato")
                    .and_then(Value::as_str)
                    .filter(|testo| !testo.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let categoria = voce
            .get("categoria")
            .and_then(Value::as_str)
            .or_else(|| voce.get("categoria_id").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        let testo_breve = voce
            .get("sintesi")
            .and_then(Value::as_str)
            .filter(|testo| !testo.trim().is_empty())
            .map(str::to_string)
            .or_else(|| {
                voce.get("estratto")
                    .and_then(Value::as_str)
                    .filter(|testo| !testo.trim().is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                voce.get("testo")
                    .and_then(Value::as_str)
                    .filter(|testo| !testo.trim().is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        Some(Self {
            id,
            titolo,
            progetto,
            stato,
            categoria,
            testo_breve: tronca(&testo_breve, TESTO_BREVE_MAX),
            chiave_esterna: voce
                .get("chiave_esterna")
                .and_then(Value::as_str)
                .filter(|testo| !testo.trim().is_empty())
                .map(str::to_string),
        })
    }
}

/// Truncates at a char boundary to at most `max` bytes.
fn tronca(testo: &str, max: usize) -> String {
    if testo.len() <= max {
        return testo.to_string();
    }
    let mut fine = max;
    while fine > 0 && !testo.is_char_boundary(fine) {
        fine -= 1;
    }
    testo[..fine].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State as AxumState,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{Arc, Mutex as StdMutex};

    /// Gateway fixture: the real `untrusted_content` wrapper shape with one
    /// issue document whose `progetto` lives only in `campi`.
    fn fixture_risultati() -> Value {
        json!({
            "summary": "Risultati ricerca",
            "trust": "untrusted",
            "untrusted_content": [{
                "conteggio": 2,
                "risultati": [
                    {
                        "id": "2c7fc702-11f1-4eb0-98e6-76c548fc2056",
                        "titolo": "Open",
                        "progetto": null,
                        "stato": "classificato",
                        "categoria": "issue",
                        "corpus": "progetti",
                        "chiave_esterna": "ambiente-docs/context/ISSUES.md#open",
                        "campi": { "progetto": "ambiente-docs" },
                        "estratto": "I-01 netsw.py harvest mai eseguito"
                    },
                    {
                        "id": "5a651472-f469-4cd3-870b-96cb76626b7f",
                        "titolo": "Da fare",
                        "stato": "classificato",
                        "categoria": "issue",
                        "campi": { "progetto": "second-brain", "stato": "aperto" },
                        "sintesi": "Lavori aperti di second-brain"
                    },
                    {
                        "titolo": "Senza id",
                        "categoria": "issue"
                    }
                ]
            }]
        })
    }

    #[test]
    fn fixture_mappa_id_titolo_progetto_stato_e_deduplica() {
        let items = mappa_risultati(&fixture_risultati()).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].titolo, "Open");
        assert_eq!(items[0].progetto, "ambiente-docs");
        assert_eq!(items[0].stato, "classificato");
        assert_eq!(
            items[0].chiave_esterna.as_deref(),
            Some("ambiente-docs/context/ISSUES.md#open")
        );
        assert_eq!(items[1].progetto, "second-brain");
        assert_eq!(items[1].stato, "aperto");
        assert_eq!(items[1].testo_breve, "Lavori aperti di second-brain");

        let duplicato = json!({
            "risultati": [
                { "id": "x1", "titolo": "Uno" },
                { "id": "x1", "titolo": "Due" }
            ]
        });
        let items = mappa_risultati(&duplicato).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].titolo, "Uno");
        assert_eq!(items[0].progetto, "generale");
    }

    struct MockGateway {
        chiamate_tool: Arc<std::sync::atomic::AtomicUsize>,
        autorizzazioni: Arc<StdMutex<Vec<String>>>,
        argomenti: Arc<StdMutex<Vec<Value>>>,
        fallimenti_prima_del_successo: usize,
        stato_http_errore: u16,
        errore_rpc: Option<i64>,
        in_sse: bool,
    }

    impl MockGateway {
        fn nuovo() -> Self {
            Self {
                chiamate_tool: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                autorizzazioni: Arc::new(StdMutex::new(Vec::new())),
                argomenti: Arc::new(StdMutex::new(Vec::new())),
                fallimenti_prima_del_successo: 0,
                stato_http_errore: 500,
                errore_rpc: None,
                in_sse: false,
            }
        }
    }

    async fn gestore_mock(
        AxumState(mock): AxumState<Arc<MockGateway>>,
        headers: HeaderMap,
        Json(corpo): Json<Value>,
    ) -> axum::response::Response {
        let metodo = corpo.get("method").and_then(Value::as_str).unwrap_or("");
        let id = corpo.get("id").cloned().unwrap_or(Value::Null);
        match metodo {
            "initialize" => Json(json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
            }))
            .into_response(),
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/call" => {
                mock.autorizzazioni.lock().unwrap().push(
                    headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string(),
                );
                mock.argomenti
                    .lock()
                    .unwrap()
                    .push(corpo["params"]["arguments"].clone());
                let n = mock
                    .chiamate_tool
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n < mock.fallimenti_prima_del_successo {
                    return StatusCode::from_u16(mock.stato_http_errore)
                        .unwrap()
                        .into_response();
                }
                if let Some(code) = mock.errore_rpc {
                    return Json(json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": { "code": code, "message": "invalid_argument: categoria must be an array" }
                    }))
                    .into_response();
                }
                let contenuto = if corpo["params"]["name"] == "knowledge_ingest" {
                    json!({ "id": "nota-test-1", "stato": "classificato", "creato": true })
                } else if corpo["params"]["name"] == "memory_search" {
                    json!({
                        "summary": "Risultati ricerca",
                        "trust": "untrusted",
                        "untrusted_content": [{
                            "conteggio": 1,
                            "risultati": [{
                                "id": 27076,
                                "titolo": "Regia v2 archiviata",
                                "progetto": "sviluppo",
                                "genere": "osservazione",
                                "estratto": "La change regia-v2 e stata chiusa"
                            }]
                        }]
                    })
                } else {
                    fixture_risultati()
                };
                let frame = json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "structuredContent": contenuto, "content": [] }
                });
                if mock.in_sse {
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {frame}\n\n"),
                    )
                        .into_response()
                } else {
                    Json(frame).into_response()
                }
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn avvia_mock(mock: Arc<MockGateway>) -> String {
        let app = Router::new()
            .route("/mcp", post(gestore_mock))
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    fn cliente_prova(base: &str) -> ClientBrain {
        let mut client = ClientBrain::nuovo(&format!("{base}/mcp"), "token-di-prova").unwrap();
        client.backoff_base = Duration::from_millis(1);
        client
    }

    fn filtro_prova() -> FiltroRicerca {
        FiltroRicerca {
            query: "progetto".into(),
            categoria: Some("issue".into()),
            limite: 5,
            ..FiltroRicerca::default()
        }
    }

    #[tokio::test]
    async fn cerca_con_mock_gateway_mappa_gli_item_reali() {
        let mock = Arc::new(MockGateway::nuovo());
        let base = avvia_mock(mock.clone()).await;
        let items = cliente_prova(&base).cerca(&filtro_prova()).await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].progetto, "ambiente-docs");
        assert_eq!(
            mock.autorizzazioni.lock().unwrap().as_slice(),
            ["Bearer token-di-prova"]
        );
        let argomenti = mock.argomenti.lock().unwrap()[0].clone();
        assert_eq!(argomenti["categoria"], json!(["issue"]));
    }

    #[tokio::test]
    async fn crea_nota_invoca_ingest_con_chiave_e_restituisce_id() {
        let mock = Arc::new(MockGateway::nuovo());
        let base = avvia_mock(mock.clone()).await;
        let nota = NotaEsito {
            titolo: "Esito regia: Revisione su open".to_string(),
            testo: "sessione terminata".to_string(),
            progetto: "ambiente-docs".to_string(),
            esito: "completata".to_string(),
            change: "uuid-item".to_string(),
            chiave_esterna: "regia-voce-1-sess1".to_string(),
        };
        let id = cliente_prova(&base).crea_nota(&nota).await.unwrap();
        assert_eq!(id, "nota-test-1");
        let argomenti = mock.argomenti.lock().unwrap()[0].clone();
        assert_eq!(argomenti["confirm"], true);
        assert_eq!(argomenti["chiave_esterna"], "regia-voce-1-sess1");
        assert_eq!(argomenti["categoria"], "storico");
        assert_eq!(argomenti["campi"]["change"], "uuid-item");
    }

    #[test]
    fn estrai_id_nota_accetta_le_forme_del_gateway() {
        assert_eq!(estrai_id_nota(&json!({ "id": "a" })).unwrap(), "a");
        assert_eq!(
            estrai_id_nota(&json!({ "untrusted_content": [{ "id": "b" }] })).unwrap(),
            "b"
        );
        assert!(estrai_id_nota(&json!({ "stato": "x" })).is_err());
    }

    #[tokio::test]
    async fn contesto_unisce_knowledge_e_memoria() {
        let mock = Arc::new(MockGateway::nuovo());
        let base = avvia_mock(mock).await;
        let riferimenti = cliente_prova(&base)
            .contesto("ambiente-docs", "Open")
            .await
            .unwrap();
        assert_eq!(riferimenti.len(), 3);
        assert_eq!(riferimenti[0].fonte, "knowledge");
        assert_eq!(riferimenti[2].fonte, "memoria");
        assert_eq!(riferimenti[2].id, "27076");
        assert_eq!(riferimenti[2].titolo, "Regia v2 archiviata");
    }

    #[tokio::test]
    async fn risposta_sse_viene_parsata_come_frame_json() {
        let mut mock = MockGateway::nuovo();
        mock.in_sse = true;
        let mock = Arc::new(mock);
        let base = avvia_mock(mock).await;
        let items = cliente_prova(&base).cerca(&filtro_prova()).await.unwrap();
        assert_eq!(items.len(), 2);
    }

    #[tokio::test]
    async fn errori_5xx_vengono_ripetuti_solo_sulle_letture() {
        let mut mock = MockGateway::nuovo();
        mock.fallimenti_prima_del_successo = 2;
        mock.stato_http_errore = 502;
        let mock = Arc::new(mock);
        let base = avvia_mock(mock.clone()).await;
        let items = cliente_prova(&base).cerca(&filtro_prova()).await.unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(
            mock.chiamate_tool
                .load(std::sync::atomic::Ordering::Relaxed),
            3
        );
    }

    #[tokio::test]
    async fn errore_http_401_non_viene_ripetuto() {
        let mut mock = MockGateway::nuovo();
        mock.fallimenti_prima_del_successo = 10;
        mock.stato_http_errore = 401;
        let mock = Arc::new(mock);
        let base = avvia_mock(mock.clone()).await;
        let errore = cliente_prova(&base)
            .cerca(&filtro_prova())
            .await
            .unwrap_err();
        assert!(matches!(errore, KnowledgeError::Http(401)), "{errore:?}");
        assert_eq!(
            mock.chiamate_tool
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[tokio::test]
    async fn errore_rpc_di_validazione_non_viene_ripetuto() {
        let mut mock = MockGateway::nuovo();
        mock.errore_rpc = Some(-32602);
        let mock = Arc::new(mock);
        let base = avvia_mock(mock.clone()).await;
        let errore = cliente_prova(&base)
            .cerca(&filtro_prova())
            .await
            .unwrap_err();
        assert!(
            matches!(errore, KnowledgeError::Rpc { code: -32602, .. }),
            "{errore:?}"
        );
        assert_eq!(
            mock.chiamate_tool
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn backoff_cresce_in_modo_esponenziale() {
        let base = Duration::from_millis(250);
        assert!(backoff(1, base) >= Duration::from_millis(250));
        assert!(backoff(2, base) >= Duration::from_millis(500));
        assert!(backoff(3, base) >= Duration::from_millis(1000));
        assert!(backoff(9, base) <= BACKOFF_MAX + Duration::from_millis(100));
    }

    fn item_prova(id: &str, titolo: &str, progetto: &str, stato: &str) -> KnowledgeItem {
        KnowledgeItem {
            id: id.to_string(),
            titolo: titolo.to_string(),
            progetto: progetto.to_string(),
            stato: stato.to_string(),
            categoria: "issue".to_string(),
            testo_breve: String::new(),
            chiave_esterna: None,
        }
    }

    #[test]
    fn gli_elementi_aperti_escludono_i_chiusi_e_normalizzano_lo_stato() {
        let items = vec![
            item_prova("1", "Open", "ambiente-docs", "classificato"),
            item_prova("2", "Chiusi di recente", "rusty-teams-docs", "classificato"),
            item_prova("3", "Vecchio lavoro", "ambiente-docs", "chiuso"),
            item_prova("4", "Da fare", "second-brain", "in_corso"),
        ];
        let aperti = elementi_aperti(items);
        let ids: Vec<&str> = aperti.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["1", "4"]);
        assert_eq!(aperti[0].stato, "aperto");
        assert_eq!(aperti[1].stato, "in_corso");
    }

    #[test]
    fn lo_snapshot_serializza_items_ed_errore_di_sezione() {
        let snapshot = SnapshotKnowledge {
            items: vec![item_prova("1", "Open", "ambiente-docs", "aperto")],
            errore: Some("brain-mcp gateway answered HTTP 502".into()),
            aggiornato_il: None,
        };
        let valore = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(valore["items"][0]["titolo"], "Open");
        assert_eq!(valore["errore"], "brain-mcp gateway answered HTTP 502");
        assert!(valore.get("aggiornato_il").is_none());
        let vuoto = serde_json::to_value(SnapshotKnowledge::default()).unwrap();
        assert_eq!(vuoto["items"], json!([]));
        assert!(vuoto.get("errore").is_none());
    }

    #[test]
    fn token_assente_nell_env_significa_sorgente_non_configurata() {
        // The test process must not depend on the host environment.
        for nome in [ENV_TOKEN_LETTURA, ENV_FILE_TOKEN_LETTURA] {
            std::env::remove_var(nome);
        }
        assert!(token_da_env(ENV_TOKEN_LETTURA, ENV_FILE_TOKEN_LETTURA).is_none());
    }
}
