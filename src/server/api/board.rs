//! Regia board reads and moves: `GET /api/board`, `GET /api/progetti`,
//! `POST /api/regia/board/move` and `POST /api/regia/board/undo`.
//!
//! The reads scan the OpenSpec changes under the project roots of the served
//! profile with [`crate::regia::registry`], the Rust port of the regia v1 registry,
//! and keep the v1 JSON names so existing clients keep working. The moves
//! persist in [`BoardState`] and are applied by `GET /api/board`.
//!
//! Reductions against the v1 Python board, which read live agent sessions:
//! - `colonne[].sessioni`, `stato_sessioni`, `bloccata` and `mappa` are empty,
//!   `[]` and `"non avviato"`: the daemon has no regia runner/inventory here.
//! - `fonti` is empty, `completo` is false and `sessioni_senza_piano` is 0 for the
//!   same reason.
//! - `aggiornato` is absent: v1 stamped local time, and the ETag core excluded it.
//! - `per_stato` keeps the v1 counts but is sorted by state name.
//!
//! Extra keys, not in v1: `registro` and `archiviate` carry the raw registry and
//! archived-change documents so a client does not have to re-derive them,
//! `stato` carries the manual moves and their undo history, and `knowledge`
//! carries the central-knowledge source items (or the section error) so the
//! OpenSpec columns stay untouched when that source is down.
//!
//! Manual moves persist in [`BoardState`] and are applied by [`board`]; the
//! `?progetto=` query narrows the card columns only. `POST
//! /api/regia/board/move` and `POST /api/regia/board/undo` are the mutating
//! counterparts, refused in read-only mode like every other write.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

use super::{api_error, AppState};
use crate::daemon::regia_knowledge::SnapshotKnowledge;
use crate::regia::board_state::{self, BoardState, Colonna, STATO_FILE};
use crate::regia::registry::{build_registry, scan_archived, Archived, Registry, Stato, Voce};

/// One card of the board, with the v1 field names.
#[derive(Debug, Serialize)]
pub struct BoardCard {
    /// Change directory name.
    pub change: String,
    /// Project directory name.
    pub progetto: String,
    /// Change directory, for the web's plan and change-file links. Absent on
    /// servers that predate the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Lifecycle state, as the v1 wire string.
    pub stato: Stato,
    /// Next unchecked slice number, or `-` when every slice is done.
    pub fetta: String,
    /// Live session ids; always empty in the daemon (no runner).
    pub sessioni: Vec<String>,
    /// Live session states; always empty in the daemon (no runner).
    pub stato_sessioni: Vec<String>,
    /// Whether a live session of the change is blocked; always false in the daemon.
    pub bloccata: bool,
    /// Session-map state; always `non avviato` in the daemon.
    pub mappa: String,
    /// Whether a manual move puts the card in another column than its computed one.
    #[serde(skip_serializing_if = "is_false")]
    pub spostata: bool,
}

/// serde `skip_serializing_if` helper: omit `spostata` when it is false.
fn is_false(value: &bool) -> bool {
    !*value
}

/// The four v1 board columns, in their v1 order.
#[derive(Debug, Default, Serialize)]
pub struct Colonne {
    /// Changes not started.
    pub pianificato: Vec<BoardCard>,
    /// Changes with at least one done task.
    #[serde(rename = "in corso")]
    pub in_corso: Vec<BoardCard>,
    /// Changes with a blocked slice.
    pub bloccato: Vec<BoardCard>,
    /// Changes whose tasks are all done.
    pub fatto: Vec<BoardCard>,
}

impl Colonne {
    fn push(&mut self, colonna: Colonna, card: BoardCard) {
        match colonna {
            Colonna::Pianificato => self.pianificato.push(card),
            Colonna::InCorso => self.in_corso.push(card),
            Colonna::Bloccato => self.bloccato.push(card),
            Colonna::Fatto => self.fatto.push(card),
        }
    }

    fn sort(&mut self) {
        for rows in [
            &mut self.pianificato,
            &mut self.in_corso,
            &mut self.bloccato,
            &mut self.fatto,
        ] {
            rows.sort_by(|a, b| {
                a.progetto
                    .to_lowercase()
                    .cmp(&b.progetto.to_lowercase())
                    .then_with(|| a.change.to_lowercase().cmp(&b.change.to_lowercase()))
            });
        }
    }
}

/// `GET /api/board` body: the v1 board keys plus the raw documents.
#[derive(Debug, Serialize)]
pub struct BoardResponse {
    /// Changes grouped by lifecycle state.
    pub colonne: Colonne,
    /// Inventory sources; empty in the daemon.
    pub fonti: BTreeMap<String, serde_json::Value>,
    /// Whether every inventory source answered; false in the daemon.
    pub completo: bool,
    /// Sessions with no matching plan; zero in the daemon.
    pub sessioni_senza_piano: usize,
    /// Number of open changes.
    pub totali: usize,
    /// Sources that have been down long enough to warn about; empty in the daemon.
    pub fonti_silenziose: Vec<String>,
    /// The full registry document.
    pub registro: Registry,
    /// The archived-changes document.
    pub archiviate: Archived,
    /// Manual moves and their undo history.
    pub stato: BoardState,
    /// Central-knowledge source section, refreshed by the supervisor tick.
    pub knowledge: SnapshotKnowledge,
}

impl BoardResponse {
    /// Builds the board body from an already scanned registry and archive.
    pub fn from_parts(registry: Registry, archiviate: Archived) -> Self {
        Self::from_parts_with_state(registry, archiviate, BoardState::default(), None)
    }

    /// Builds the board body, applying manual moves and an optional project filter.
    ///
    /// The filter narrows the card columns and `totali`; `registro` and
    /// `archiviate` stay complete so the archived strip keeps its own filter.
    pub fn from_parts_with_state(
        registry: Registry,
        archiviate: Archived,
        stato: BoardState,
        progetto: Option<&str>,
    ) -> Self {
        let merged = board_state::merge(&registry.voci, &stato, progetto);
        let totali = merged.len();
        let mut colonne = Colonne::default();
        for entry in merged {
            let mut card = BoardCard::from_voce(entry.voce);
            card.spostata = entry.spostata;
            colonne.push(entry.colonna, card);
        }
        colonne.sort();
        Self {
            totali,
            colonne,
            fonti: BTreeMap::new(),
            completo: false,
            sessioni_senza_piano: 0,
            fonti_silenziose: Vec::new(),
            registro: registry,
            archiviate,
            stato,
            knowledge: SnapshotKnowledge::default(),
        }
    }
}

impl BoardCard {
    fn from_voce(voce: &Voce) -> Self {
        let fetta = voce
            .fette
            .iter()
            .find(|fetta| !fetta.fatta)
            .map(|fetta| fetta.n.clone())
            .unwrap_or_else(|| "-".to_string());
        Self {
            change: voce.id.clone(),
            progetto: voce.progetto.clone(),
            path: Some(voce.change_path.clone()),
            stato: voce.stato,
            fetta,
            sessioni: Vec::new(),
            stato_sessioni: Vec::new(),
            bloccata: false,
            mappa: "non avviato".to_string(),
            spostata: false,
        }
    }
}

/// One project in `GET /api/progetti`, with the v1 field names.
#[derive(Debug, Serialize)]
pub struct ProgettoRiepilogo {
    pub nome: String,
    pub path: String,
    pub piani: usize,
    pub per_stato: BTreeMap<String, usize>,
}

/// `GET /api/progetti` body.
#[derive(Debug, Serialize)]
pub struct ProgettiResponse {
    pub progetti: Vec<ProgettoRiepilogo>,
}

/// Groups the registry by project, as the v1 `progetti()` did.
pub fn progetti_response(registry: &Registry) -> ProgettiResponse {
    let mut groups: BTreeMap<&str, ProgettoRiepilogo> = BTreeMap::new();
    for voce in &registry.voci {
        let group = groups
            .entry(voce.progetto.as_str())
            .or_insert_with(|| ProgettoRiepilogo {
                nome: voce.progetto.clone(),
                path: voce.progetto_path.clone(),
                piani: 0,
                per_stato: BTreeMap::new(),
            });
        group.piani += 1;
        *group
            .per_stato
            .entry(stato_key(voce.stato).to_string())
            .or_default() += 1;
    }
    let mut progetti: Vec<_> = groups.into_values().collect();
    progetti.sort_by_key(|group| group.nome.to_lowercase());
    ProgettiResponse { progetti }
}

/// The v1 wire string of a state, the same one serde writes.
fn stato_key(stato: Stato) -> &'static str {
    match stato {
        Stato::Pianificato => "pianificato",
        Stato::InCorso => "in corso",
        Stato::Bloccato => "bloccato",
        Stato::Fatto => "fatto",
    }
}

/// Project roots of `profile`: the paths in its merged project registry.
pub(super) fn project_roots(profile: &str) -> anyhow::Result<Vec<PathBuf>> {
    Ok(crate::session::projects::load_merged(profile)?
        .into_iter()
        .filter(|project| !project.path.is_empty())
        .map(|project| PathBuf::from(project.path))
        .collect())
}

/// Optional query of `GET /api/board`.
#[derive(Debug, Default, Deserialize)]
pub struct BoardQuery {
    /// Keep only the cards of this project; empty means every project.
    #[serde(default)]
    pub progetto: Option<String>,
}

/// `GET /api/board`: the regia board of the served profile's projects.
#[tracing::instrument(target = "http.api.board", skip_all)]
pub async fn board(
    State(state): State<Arc<AppState>>,
    Query(query): Query<BoardQuery>,
) -> Response {
    let progetto = query.progetto.filter(|progetto| !progetto.is_empty());
    match scan_board(&state, progetto).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "board registry scan failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "board_failed",
                "The board registry could not be read",
            )
        }
    }
}

async fn scan_board(state: &AppState, progetto: Option<String>) -> anyhow::Result<BoardResponse> {
    // Resolve roots and the state file under the profile namespace, then scan
    // without holding it.
    let (roots, path) = state
        .blocking_on_served_profile(|profile| -> anyhow::Result<(Vec<PathBuf>, PathBuf)> {
            Ok((project_roots(profile)?, stato_path(profile)?))
        })
        .await??;
    let knowledge = state
        .regia_knowledge
        .read()
        .unwrap_or_else(|veleno| veleno.into_inner())
        .clone();
    tokio::task::spawn_blocking(move || {
        let stato = BoardState::load_or_default(&path)?;
        let mut body = BoardResponse::from_parts_with_state(
            build_registry(&roots),
            scan_archived(&roots, None),
            stato,
            progetto.as_deref(),
        );
        body.knowledge = knowledge;
        Ok(body)
    })
    .await?
}

/// `GET /api/progetti`: projects with open changes, in the v1 shape.
#[tracing::instrument(target = "http.api.board", skip_all)]
pub async fn progetti(State(state): State<Arc<AppState>>) -> Response {
    match scan_progetti(&state).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "projects registry scan failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "projects_failed",
                "The project registry could not be read",
            )
        }
    }
}

async fn scan_progetti(state: &AppState) -> anyhow::Result<ProgettiResponse> {
    // Resolve roots under the profile namespace, then scan without holding it.
    let roots = state.blocking_on_served_profile(project_roots).await??;
    Ok(tokio::task::spawn_blocking(move || progetti_response(&build_registry(&roots))).await?)
}

/// Where the served profile keeps its board state.
fn stato_path(profile: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("regia")
        .join(profile)
        .join(STATO_FILE))
}

/// Body of `POST /api/regia/board/move`.
#[derive(Debug, Deserialize)]
pub struct MoveBody {
    /// Change directory name.
    pub change: String,
    /// Target column; empty removes the manual override.
    pub colonna: String,
    /// Project owning the change; resolved from the registry when absent.
    #[serde(default)]
    pub progetto: Option<String>,
}

/// `POST /api/regia/board/move` body.
#[derive(Debug, Serialize)]
pub struct MoveResponse {
    /// `spostato` or `annullato`.
    pub esito: &'static str,
    /// Override key, `<progetto>/<change>`.
    pub change: String,
    /// New override; absent when it was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colonna: Option<String>,
    /// State after the move.
    pub stato: BoardState,
}

/// `POST /api/regia/board/undo` body.
#[derive(Debug, Serialize)]
pub struct UndoResponse {
    /// `annullato`, or `niente` when the history was empty.
    pub esito: &'static str,
    /// The undone move, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spostamento: Option<board_state::SpostamentoStoria>,
    /// State after the undo.
    pub stato: BoardState,
}

/// Resolves the one project owning `change`, or explains why it cannot.
fn resolve_project(registry: &Registry, change: &str) -> anyhow::Result<String> {
    let mut matches = registry
        .voci
        .iter()
        .filter(|voce| voce.id == change)
        .map(|voce| voce.progetto.clone());
    match (matches.next(), matches.next()) {
        (Some(progetto), None) => Ok(progetto),
        (None, _) => anyhow::bail!("change sconosciuta: {change}"),
        (Some(_), Some(_)) => anyhow::bail!("change ambigua: {change}; indica il progetto"),
    }
}

async fn apply_move(state: &AppState, body: MoveBody) -> anyhow::Result<MoveResponse> {
    if !body.colonna.is_empty() && Colonna::parse(&body.colonna).is_none() {
        anyhow::bail!("colonna sconosciuta: {}", body.colonna);
    }
    let (roots, path) = state
        .blocking_on_served_profile(|profile| -> anyhow::Result<(Vec<PathBuf>, PathBuf)> {
            Ok((project_roots(profile)?, stato_path(profile)?))
        })
        .await??;
    tokio::task::spawn_blocking(move || {
        let mut stato = BoardState::load_or_default(&path)?;
        let progetto = match body.progetto.filter(|progetto| !progetto.is_empty()) {
            Some(progetto) => progetto,
            None => resolve_project(&build_registry(&roots), &body.change)?,
        };
        let esito = stato.sposta(&progetto, &body.change, &body.colonna)?;
        stato.save(&path)?;
        Ok(MoveResponse {
            esito: esito.esito,
            change: esito.change,
            colonna: esito.colonna,
            stato,
        })
    })
    .await?
}

async fn apply_undo(state: &AppState) -> anyhow::Result<UndoResponse> {
    let path = state.blocking_on_served_profile(stato_path).await??;
    tokio::task::spawn_blocking(move || {
        let mut stato = BoardState::load_or_default(&path)?;
        let esito = stato.annulla();
        if esito.spostamento.is_some() {
            stato.save(&path)?;
        }
        Ok(UndoResponse {
            esito: esito.esito,
            spostamento: esito.spostamento,
            stato,
        })
    })
    .await?
}

/// `POST /api/regia/board/move`: move one card, or clear its override.
#[tracing::instrument(target = "http.api.board", skip_all)]
pub async fn board_move(
    State(state): State<Arc<AppState>>,
    body: Result<Json<MoveBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    match apply_move(&state, body).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "board move failed");
            api_error(
                StatusCode::BAD_REQUEST,
                "board_move_failed",
                "The card could not be moved",
            )
        }
    }
}

/// `POST /api/regia/board/undo`: undo the last card move.
#[tracing::instrument(target = "http.api.board", skip_all)]
pub async fn board_undo(State(state): State<Arc<AppState>>) -> Response {
    if state.read_only {
        return super::read_only_response();
    }
    match apply_undo(&state).await {
        Ok(body) => Json(body).into_response(),
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "board undo failed");
            api_error(
                StatusCode::BAD_REQUEST,
                "board_undo_failed",
                "The last move could not be undone",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::registry::{Fetta, SerieGiorno};
    use std::fs;
    use tempfile::tempdir;

    fn fetta(n: &str, fatta: bool) -> Fetta {
        Fetta {
            n: n.to_string(),
            titolo: format!("slice {n}"),
            fatta,
        }
    }

    fn voce(progetto: &str, id: &str, stato: Stato, fette: Vec<Fetta>) -> Voce {
        let tasks_totali = fette.len();
        let tasks_fatte = fette.iter().filter(|fetta| fetta.fatta).count();
        Voce {
            id: id.to_string(),
            progetto: progetto.to_string(),
            progetto_path: format!("/progetti/{progetto}"),
            change_path: format!("/progetti/{progetto}/openspec/changes/{id}"),
            stato,
            tasks_totali,
            tasks_fatte,
            fette,
            fette_bloccate: Vec::new(),
            file: Vec::new(),
            capacita: Vec::new(),
            decisioni_aperte: Vec::new(),
        }
    }

    fn archived(totale: usize) -> Archived {
        Archived {
            voci: Vec::new(),
            totale,
            oggi: 1,
            settimana: 2,
            mese: 2,
            serie: vec![SerieGiorno {
                data: "2026-12-12".to_string(),
                n: 1,
            }],
        }
    }

    #[test]
    fn board_groups_changes_into_v1_columns() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce(
                    "beta",
                    "two",
                    Stato::InCorso,
                    vec![fetta("1.1", true), fetta("1.2", false)],
                ),
                voce("alpha", "one", Stato::Fatto, vec![fetta("1.1", true)]),
            ],
        };
        let body = BoardResponse::from_parts(registry, archived(3));

        assert_eq!(body.totali, 2);
        assert_eq!(body.colonne.in_corso.len(), 1);
        assert_eq!(body.colonne.in_corso[0].change, "two");
        assert_eq!(body.colonne.in_corso[0].fetta, "1.2");
        assert_eq!(body.colonne.fatto[0].fetta, "-");
        assert!(body.colonne.pianificato.is_empty());
        assert_eq!(body.archiviate.totale, 3);
        assert!(body.fonti.is_empty());
    }

    #[test]
    fn board_card_carries_the_change_path_and_omits_it_when_absent() {
        let registry = Registry {
            schema: 1,
            voci: vec![voce(
                "alpha",
                "one",
                Stato::InCorso,
                vec![fetta("1.1", false)],
            )],
        };
        let mut body = BoardResponse::from_parts(registry, archived(0));

        let card = &body.colonne.in_corso[0];
        assert_eq!(
            card.path.as_deref(),
            Some("/progetti/alpha/openspec/changes/one")
        );
        assert_eq!(
            serde_json::to_value(card).unwrap()["path"],
            "/progetti/alpha/openspec/changes/one"
        );

        body.colonne.in_corso[0].path = None;
        assert!(serde_json::to_value(&body.colonne.in_corso[0])
            .unwrap()
            .get("path")
            .is_none());
    }

    #[test]
    fn board_sorts_cards_by_project_then_change() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce("Zeta", "b", Stato::Pianificato, Vec::new()),
                voce("alpha", "c", Stato::Pianificato, Vec::new()),
                voce("Alpha", "a", Stato::Pianificato, Vec::new()),
            ],
        };
        let body = BoardResponse::from_parts(registry, archived(0));
        let changes: Vec<&str> = body
            .colonne
            .pianificato
            .iter()
            .map(|card| card.change.as_str())
            .collect();
        assert_eq!(changes, ["a", "c", "b"]);
    }

    #[test]
    fn progetti_counts_plans_by_state() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce("proj", "one", Stato::Pianificato, Vec::new()),
                voce("proj", "two", Stato::InCorso, Vec::new()),
                voce("proj", "three", Stato::InCorso, Vec::new()),
            ],
        };
        let body = progetti_response(&registry);

        assert_eq!(body.progetti.len(), 1);
        let group = &body.progetti[0];
        assert_eq!(group.nome, "proj");
        assert_eq!(group.path, "/progetti/proj");
        assert_eq!(group.piani, 3);
        assert_eq!(group.per_stato.get("in corso"), Some(&2));
        assert_eq!(group.per_stato.get("pianificato"), Some(&1));
    }

    #[test]
    fn scans_a_real_change_tree_end_to_end() {
        let root = tempdir().unwrap();
        let change = root
            .path()
            .join("proj")
            .join("openspec")
            .join("changes")
            .join("one");
        fs::create_dir_all(&change).unwrap();
        fs::write(change.join("tasks.md"), "- [ ] 1.1 first slice\n").unwrap();
        let roots = vec![root.path().to_path_buf()];

        let body = BoardResponse::from_parts(build_registry(&roots), scan_archived(&roots, None));
        assert_eq!(body.totali, 1);
        assert_eq!(body.colonne.pianificato.len(), 1);
        assert_eq!(body.colonne.pianificato[0].progetto, "proj");
        assert_eq!(body.colonne.pianificato[0].fetta, "1.1");
        assert_eq!(body.archiviate.totale, 0);

        let progetti = progetti_response(&build_registry(&roots));
        assert_eq!(progetti.progetti.len(), 1);
        let project_path = root.path().join("proj");
        assert_eq!(progetti.progetti[0].nome, "proj");
        assert_eq!(
            progetti.progetti[0].path,
            project_path.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn manual_moves_are_applied_and_keep_the_computed_origin() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce("alpha", "one", Stato::InCorso, Vec::new()),
                voce("alpha", "two", Stato::Pianificato, Vec::new()),
            ],
        };
        let mut stato = BoardState::default();
        stato.sposta("alpha", "one", "fatto").unwrap();

        let body = BoardResponse::from_parts_with_state(registry, archived(0), stato, None);
        assert!(body.colonne.in_corso.is_empty());
        assert_eq!(body.colonne.fatto.len(), 1);
        assert!(body.colonne.fatto[0].spostata);
        assert_eq!(body.colonne.pianificato.len(), 1);
        assert!(!body.colonne.pianificato[0].spostata);
        assert_eq!(
            body.stato.spostamenti.get("alpha/one").map(String::as_str),
            Some("fatto")
        );
        assert!(body.stato.puo_annullare());
    }

    #[test]
    fn the_project_filter_narrows_cards_but_not_the_registry() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce("alpha", "one", Stato::Pianificato, Vec::new()),
                voce("beta", "two", Stato::Pianificato, Vec::new()),
            ],
        };
        let body = BoardResponse::from_parts_with_state(
            registry,
            archived(0),
            BoardState::default(),
            Some("beta"),
        );
        assert_eq!(body.totali, 1);
        assert_eq!(body.colonne.pianificato.len(), 1);
        assert_eq!(body.colonne.pianificato[0].progetto, "beta");
        assert_eq!(body.registro.voci.len(), 2);
    }

    #[test]
    fn resolve_project_errors_on_unknown_and_ambiguous_changes() {
        let registry = Registry {
            schema: 1,
            voci: vec![
                voce("alpha", "one", Stato::Pianificato, Vec::new()),
                voce("beta", "one", Stato::Pianificato, Vec::new()),
                voce("beta", "two", Stato::Pianificato, Vec::new()),
            ],
        };
        assert_eq!(resolve_project(&registry, "two").unwrap(), "beta");
        assert!(resolve_project(&registry, "one")
            .unwrap_err()
            .to_string()
            .contains("ambigua"));
        assert!(resolve_project(&registry, "missing")
            .unwrap_err()
            .to_string()
            .contains("sconosciuta"));
    }

    #[test]
    fn knowledge_section_coexists_with_change_columns_and_errors() {
        use crate::daemon::regia_knowledge::KnowledgeItem;

        let registry = Registry {
            schema: 1,
            voci: vec![voce(
                "alpha",
                "one",
                Stato::Pianificato,
                vec![fetta("1.1", false)],
            )],
        };
        let mut body = BoardResponse::from_parts(registry, archived(0));
        body.knowledge = SnapshotKnowledge {
            items: vec![KnowledgeItem {
                id: "2c7fc702-11f1-4eb0-98e6-76c548fc2056".to_string(),
                titolo: "Open".to_string(),
                progetto: "ambiente-docs".to_string(),
                stato: "aperto".to_string(),
                categoria: "issue".to_string(),
                testo_breve: "I-01".to_string(),
                chiave_esterna: Some("ambiente-docs/context/ISSUES.md#open".to_string()),
            }],
            errore: Some("brain-mcp gateway answered HTTP 502".to_string()),
            aggiornato_il: Some("2026-12-14T00:00:00Z".to_string()),
        };

        // The OpenSpec columns are exactly as if the section were absent.
        assert_eq!(body.totali, 1);
        assert_eq!(body.colonne.pianificato.len(), 1);
        assert_eq!(body.colonne.pianificato[0].change, "one");

        let valore = serde_json::to_value(&body).unwrap();
        assert_eq!(valore["knowledge"]["items"][0]["titolo"], "Open");
        assert_eq!(valore["knowledge"]["items"][0]["progetto"], "ambiente-docs");
        assert_eq!(
            valore["knowledge"]["errore"],
            "brain-mcp gateway answered HTTP 502"
        );
    }

    #[test]
    fn stato_key_matches_the_serde_wire_strings() {
        for stato in [
            Stato::Pianificato,
            Stato::InCorso,
            Stato::Bloccato,
            Stato::Fatto,
        ] {
            assert_eq!(
                serde_json::to_value(stato).unwrap(),
                serde_json::Value::String(stato_key(stato).to_string())
            );
        }
    }
}
