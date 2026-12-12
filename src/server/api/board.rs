//! Regia board reads: `GET /api/board` and `GET /api/progetti`.
//!
//! Both endpoints scan the OpenSpec changes under the project roots of the served
//! profile with [`crate::regia::registry`], the Rust port of the regia v1 registry,
//! and keep the v1 JSON names so existing clients keep working.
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
//! archived-change documents so a client does not have to re-derive them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;

use super::{api_error, AppState};
use crate::regia::registry::{build_registry, scan_archived, Archived, Registry, Stato, Voce};

/// One card of the board, with the v1 field names.
#[derive(Debug, Serialize)]
pub struct BoardCard {
    /// Change directory name.
    pub change: String,
    /// Project directory name.
    pub progetto: String,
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
    fn push(&mut self, stato: Stato, card: BoardCard) {
        match stato {
            Stato::Pianificato => self.pianificato.push(card),
            Stato::InCorso => self.in_corso.push(card),
            Stato::Bloccato => self.bloccato.push(card),
            Stato::Fatto => self.fatto.push(card),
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
}

impl BoardResponse {
    /// Builds the board body from an already scanned registry and archive.
    pub fn from_parts(registry: Registry, archiviate: Archived) -> Self {
        let mut colonne = Colonne::default();
        for voce in &registry.voci {
            colonne.push(voce.stato, BoardCard::from_voce(voce));
        }
        colonne.sort();
        Self {
            totali: registry.voci.len(),
            colonne,
            fonti: BTreeMap::new(),
            completo: false,
            sessioni_senza_piano: 0,
            fonti_silenziose: Vec::new(),
            registro: registry,
            archiviate,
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
            stato: voce.stato,
            fetta,
            sessioni: Vec::new(),
            stato_sessioni: Vec::new(),
            bloccata: false,
            mappa: "non avviato".to_string(),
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
fn project_roots(profile: &str) -> anyhow::Result<Vec<PathBuf>> {
    Ok(crate::session::projects::load_merged(profile)?
        .into_iter()
        .filter(|project| !project.path.is_empty())
        .map(|project| PathBuf::from(project.path))
        .collect())
}

/// `GET /api/board`: the regia board of the served profile's projects.
#[tracing::instrument(target = "http.api.board", skip_all)]
pub async fn board(State(state): State<Arc<AppState>>) -> Response {
    match scan_board(&state).await {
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

async fn scan_board(state: &AppState) -> anyhow::Result<BoardResponse> {
    // Resolve roots under the profile namespace, then scan without holding it.
    let roots = state.blocking_on_served_profile(project_roots).await??;
    Ok(tokio::task::spawn_blocking(move || {
        BoardResponse::from_parts(build_registry(&roots), scan_archived(&roots, None))
    })
    .await?)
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
