//! Persistent kanban board state, ported from regia v1 `regia_stato.py`.
//!
//! The state file is `<app_dir>/regia/<profile>/stato.json`, the same location
//! and shape as v1: `{"spostamenti": {"<progetto>/<change>": "<colonna>"}}`.
//! A manual move never hides the computed state: the card keeps its origin and
//! is marked `spostata` only when the chosen column differs from it.
//!
//! Reductions and additions against v1:
//! - v1 read a corrupt `stato.json` as empty; [`BoardState::load`] rejects it
//!   with path context instead, so a later save cannot silently drop every
//!   override.
//! - the undo history lives in the same file under `storia`, capped to
//!   [`STORIA_MAX`]. v1 ignores the extra key when reading, but its next save
//!   rewrites the file without it.
//! - v1 applied moves to the board document in place; [`merge`] returns the
//!   merged cards and leaves the registry untouched.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::registry::{Stato, Voce};

/// File name of the board state, shared with v1.
pub const STATO_FILE: &str = "stato.json";

/// Maximum number of moves kept for undo.
pub const STORIA_MAX: usize = 50;

/// The four v1 board columns, in their v1 order.
pub const COLONNE: [&str; 4] = ["pianificato", "in corso", "bloccato", "fatto"];

/// Disambiguates scratch files written by concurrent saves in this process.
static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One of the four board columns, with the v1 wire strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Colonna {
    /// Change not started.
    Pianificato,
    /// Change with at least one done task.
    InCorso,
    /// Change with a blocked slice.
    Bloccato,
    /// Change whose tasks are all done.
    Fatto,
}

impl Colonna {
    /// The v1 wire string of the column.
    pub fn as_str(self) -> &'static str {
        match self {
            Colonna::Pianificato => "pianificato",
            Colonna::InCorso => "in corso",
            Colonna::Bloccato => "bloccato",
            Colonna::Fatto => "fatto",
        }
    }

    /// Parses a v1 column string exactly; unknown strings yield `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pianificato" => Some(Colonna::Pianificato),
            "in corso" => Some(Colonna::InCorso),
            "bloccato" => Some(Colonna::Bloccato),
            "fatto" => Some(Colonna::Fatto),
            _ => None,
        }
    }

    /// The column a change starts in, from its computed lifecycle state.
    pub fn from_stato(stato: Stato) -> Self {
        match stato {
            Stato::Pianificato => Colonna::Pianificato,
            Stato::InCorso => Colonna::InCorso,
            Stato::Bloccato => Colonna::Bloccato,
            Stato::Fatto => Colonna::Fatto,
        }
    }
}

/// One undoable move: the override before it and the one it left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpostamentoStoria {
    /// Override key, `<progetto>/<change>`.
    pub chiave: String,
    /// Override before the move; `None` when the card had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precedente: Option<String>,
    /// Override after the move; `None` when the move removed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colonna: Option<String>,
}

/// The board state document, v1-compatible plus the undo history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardState {
    /// Manual column overrides by `<progetto>/<change>`.
    #[serde(default)]
    pub spostamenti: BTreeMap<String, String>,
    /// Undo history, oldest first, capped to [`STORIA_MAX`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub storia: Vec<SpostamentoStoria>,
    /// Knowledge writeback note id by dispatched queue entry id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub writeback: BTreeMap<String, String>,
    /// Backend session id by dispatched queue entry id, recorded at launch
    /// so the writeback can find the session after it finishes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessioni_dispatch: BTreeMap<String, String>,
}

impl BoardState {
    /// Records the backend session of one dispatched entry. Returns whether
    /// anything changed.
    pub fn registra_sessione_dispatch(&mut self, voce: &str, sessione: &str) -> bool {
        if sessione.is_empty()
            || self.sessioni_dispatch.get(voce).map(String::as_str) == Some(sessione)
        {
            return false;
        }
        self.sessioni_dispatch
            .insert(voce.to_string(), sessione.to_string());
        true
    }

    /// Records the knowledge note id written for one finished entry.
    /// Returns whether anything changed.
    pub fn registra_writeback(&mut self, voce: &str, nota: &str) -> bool {
        if nota.is_empty() || self.writeback.get(voce).map(String::as_str) == Some(nota) {
            return false;
        }
        self.writeback.insert(voce.to_string(), nota.to_string());
        true
    }
}

/// Outcome of [`BoardState::sposta`], in the v1 response shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EsitoSpostamento {
    /// `spostato` or `annullato` (the override was removed).
    pub esito: &'static str,
    /// Override key, `<progetto>/<change>`.
    pub change: String,
    /// New override; `None` when it was removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colonna: Option<String>,
}

/// Outcome of [`BoardState::annulla`], in the v1 response shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EsitoAnnullamento {
    /// `annullato`, or `niente` when the history was empty.
    pub esito: &'static str,
    /// The undone move, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spostamento: Option<SpostamentoStoria>,
}

/// One registry change with the column it belongs to after overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoceBoard<'a> {
    /// The registry entry.
    pub voce: &'a Voce,
    /// Effective column: the override when valid, else the computed state.
    pub colonna: Colonna,
    /// Whether the override moved the card away from its computed column.
    pub spostata: bool,
}

/// The override key of a change, `<progetto>/<change>`, as v1 built it.
pub fn chiave(progetto: &str, change: &str) -> String {
    format!("{progetto}/{change}")
}

impl BoardState {
    /// Loads the state from `path`, rejecting corrupt content with context.
    ///
    /// Unknown JSON fields are dropped and the history is capped to
    /// [`STORIA_MAX`]. Unknown column strings are kept as v1 kept them: they
    /// are ignored by [`merge`] and replaced by the next move.
    pub fn load(path: &Path) -> Result<Self> {
        let testo = fs::read_to_string(path)
            .with_context(|| format!("lettura stato board {}", path.display()))?;
        let valore: serde_json::Value = serde_json::from_str(&testo)
            .with_context(|| format!("stato board non valido: {}", path.display()))?;
        if !valore.is_object() {
            bail!(
                "stato board non valido: {}: atteso un oggetto JSON",
                path.display()
            );
        }
        let mut stato: Self = serde_json::from_value(valore)
            .with_context(|| format!("stato board non valido: {}", path.display()))?;
        stato.normalizza();
        Ok(stato)
    }

    /// A state file that has never been written is empty, not an error.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    /// Saves the state to `path` atomically (scratch file then rename).
    ///
    /// Parent directories are created. On any error the scratch file is
    /// removed and the previous state file is left untouched.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creazione cartella {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self).context("serializzazione stato board")?;
        let tmp = scratch_path(path);
        let esito = (|| -> Result<()> {
            {
                let mut file = fs::File::create(&tmp)
                    .with_context(|| format!("creazione file temporaneo {}", tmp.display()))?;
                file.write_all(json.as_bytes())
                    .with_context(|| format!("scrittura file temporaneo {}", tmp.display()))?;
                file.write_all(b"\n")
                    .with_context(|| format!("scrittura file temporaneo {}", tmp.display()))?;
                file.sync_all()
                    .with_context(|| format!("sync file temporaneo {}", tmp.display()))?;
            }
            fs::rename(&tmp, path)
                .with_context(|| format!("rename atomico {} -> {}", tmp.display(), path.display()))
        })();
        if esito.is_err() {
            let _ = fs::remove_file(&tmp);
        } else {
            crate::regia::events::board_changed();
        }
        esito
    }

    /// Moves a card to `colonna`, or removes its override when `colonna` is empty.
    ///
    /// An unknown column is rejected before anything changes. A move that does
    /// not change the override records no history entry.
    pub fn sposta(
        &mut self,
        progetto: &str,
        change: &str,
        colonna: &str,
    ) -> Result<EsitoSpostamento> {
        let nuova = if colonna.is_empty() {
            None
        } else {
            match Colonna::parse(colonna) {
                Some(colonna) => Some(colonna.as_str().to_string()),
                None => bail!("colonna sconosciuta: {colonna}"),
            }
        };
        let chiave = chiave(progetto, change);
        let precedente = self.spostamenti.get(&chiave).cloned();
        match &nuova {
            Some(colonna) => {
                self.spostamenti.insert(chiave.clone(), colonna.clone());
            }
            None => {
                self.spostamenti.remove(&chiave);
            }
        }
        if precedente != nuova {
            self.storia.push(SpostamentoStoria {
                chiave: chiave.clone(),
                precedente,
                colonna: nuova.clone(),
            });
            if self.storia.len() > STORIA_MAX {
                self.storia.drain(0..self.storia.len() - STORIA_MAX);
            }
        }
        Ok(EsitoSpostamento {
            esito: if nuova.is_some() {
                "spostato"
            } else {
                "annullato"
            },
            change: chiave,
            colonna: nuova,
        })
    }

    /// Undoes the most recent move, restoring the override it replaced.
    pub fn annulla(&mut self) -> EsitoAnnullamento {
        let Some(spostamento) = self.storia.pop() else {
            return EsitoAnnullamento {
                esito: "niente",
                spostamento: None,
            };
        };
        match &spostamento.precedente {
            Some(colonna) => {
                self.spostamenti
                    .insert(spostamento.chiave.clone(), colonna.clone());
            }
            None => {
                self.spostamenti.remove(&spostamento.chiave);
            }
        }
        EsitoAnnullamento {
            esito: "annullato",
            spostamento: Some(spostamento),
        }
    }

    /// The valid override of a change, if any.
    pub fn colonna(&self, progetto: &str, change: &str) -> Option<Colonna> {
        self.spostamenti
            .get(&chiave(progetto, change))
            .and_then(|colonna| Colonna::parse(colonna))
    }

    /// Whether the history has a move to undo.
    pub fn puo_annullare(&self) -> bool {
        !self.storia.is_empty()
    }

    /// Caps the history read from disk.
    fn normalizza(&mut self) {
        if self.storia.len() > STORIA_MAX {
            self.storia.drain(0..self.storia.len() - STORIA_MAX);
        }
    }
}

/// Merges the registry with the manual overrides, optionally for one project.
///
/// Cards keep their registry order; callers group and sort them.
pub fn merge<'a>(
    voci: &'a [Voce],
    stato: &BoardState,
    progetto: Option<&str>,
) -> Vec<VoceBoard<'a>> {
    voci.iter()
        .filter(|voce| progetto.map_or(true, |progetto| voce.progetto == progetto))
        .map(|voce| {
            let calcolata = Colonna::from_stato(voce.stato);
            let colonna = stato.colonna(&voce.progetto, &voce.id).unwrap_or(calcolata);
            VoceBoard {
                voce,
                colonna,
                spostata: colonna != calcolata,
            }
        })
        .collect()
}

/// Scratch path next to `path`, unique per process and per call.
fn scratch_path(path: &Path) -> PathBuf {
    let contatore = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nome = path.file_name().and_then(|n| n.to_str()).unwrap_or("stato");
    path.with_file_name(format!(".{nome}.{}.{contatore}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::registry::Fetta;
    use tempfile::tempdir;

    fn voce(progetto: &str, id: &str, stato: Stato) -> Voce {
        Voce {
            id: id.to_string(),
            progetto: progetto.to_string(),
            progetto_path: format!("/progetti/{progetto}"),
            change_path: format!("/progetti/{progetto}/openspec/changes/{id}"),
            stato,
            tasks_totali: 0,
            tasks_fatte: 0,
            fette: Vec::<Fetta>::new(),
            fette_bloccate: Vec::new(),
            file: Vec::new(),
            capacita: Vec::new(),
            decisioni_aperte: Vec::new(),
        }
    }

    #[test]
    fn a_missing_file_is_an_empty_state() {
        let dir = tempdir().unwrap();
        let stato = BoardState::load_or_default(&dir.path().join(STATO_FILE)).unwrap();
        assert_eq!(stato, BoardState::default());
        assert!(!stato.puo_annullare());
    }

    #[test]
    fn a_v1_file_with_only_spostamenti_loads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(STATO_FILE);
        fs::write(&path, r#"{"spostamenti":{"proj/one":"fatto"}}"#).unwrap();
        let stato = BoardState::load(&path).unwrap();
        assert_eq!(
            stato.spostamenti.get("proj/one").map(String::as_str),
            Some("fatto")
        );
        assert!(stato.storia.is_empty());
    }

    #[test]
    fn a_corrupt_file_is_an_error_not_empty_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(STATO_FILE);
        fs::write(&path, "not json").unwrap();
        assert!(BoardState::load(&path).is_err());
    }

    #[test]
    fn a_move_persists_and_undo_restores_the_previous_override() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(STATO_FILE);
        let mut stato = BoardState::load_or_default(&path).unwrap();

        let esito = stato.sposta("proj", "one", "fatto").unwrap();
        assert_eq!(esito.esito, "spostato");
        assert_eq!(esito.change, "proj/one");
        assert_eq!(esito.colonna.as_deref(), Some("fatto"));
        assert_eq!(stato.colonna("proj", "one"), Some(Colonna::Fatto));

        stato.sposta("proj", "one", "in corso").unwrap();
        stato.save(&path).unwrap();

        let mut reloaded = BoardState::load(&path).unwrap();
        assert_eq!(reloaded.storia.len(), 2);
        let annullato = reloaded.annulla();
        assert_eq!(annullato.esito, "annullato");
        assert_eq!(reloaded.colonna("proj", "one"), Some(Colonna::Fatto));
        reloaded.annulla();
        assert_eq!(reloaded.colonna("proj", "one"), None);
        assert_eq!(reloaded.annulla().esito, "niente");
    }

    #[test]
    fn emptying_the_column_removes_the_override_and_is_undoable() {
        let mut stato = BoardState::default();
        stato.sposta("proj", "one", "bloccato").unwrap();
        let esito = stato.sposta("proj", "one", "").unwrap();
        assert_eq!(esito.esito, "annullato");
        assert_eq!(esito.colonna, None);
        assert_eq!(stato.colonna("proj", "one"), None);
        stato.annulla();
        assert_eq!(stato.colonna("proj", "one"), Some(Colonna::Bloccato));
    }

    #[test]
    fn an_unknown_column_is_rejected_without_changing_the_state() {
        let mut stato = BoardState::default();
        let errore = stato.sposta("proj", "one", "archiviato").unwrap_err();
        assert!(errore.to_string().contains("colonna sconosciuta"));
        assert!(stato.spostamenti.is_empty());
        assert!(stato.storia.is_empty());
    }

    #[test]
    fn a_move_that_changes_nothing_records_no_history() {
        let mut stato = BoardState::default();
        stato.sposta("proj", "one", "fatto").unwrap();
        stato.sposta("proj", "one", "fatto").unwrap();
        assert_eq!(stato.storia.len(), 1);
    }

    #[test]
    fn the_history_is_capped() {
        let mut stato = BoardState::default();
        for _ in 0..STORIA_MAX + 5 {
            stato.sposta("proj", "one", "fatto").unwrap();
            stato.sposta("proj", "one", "pianificato").unwrap();
        }
        assert_eq!(stato.storia.len(), STORIA_MAX);
    }

    #[test]
    fn merge_applies_overrides_keeps_the_origin_and_filters_by_project() {
        let voci = vec![
            voce("alpha", "one", Stato::InCorso),
            voce("alpha", "two", Stato::Fatto),
            voce("beta", "one", Stato::Pianificato),
        ];
        let mut stato = BoardState::default();
        stato.sposta("alpha", "one", "fatto").unwrap();
        stato.sposta("beta", "one", "bloccato").unwrap();

        let merged = merge(&voci, &stato, None);
        assert_eq!(merged.len(), 3);
        let prima = merged
            .iter()
            .find(|v| v.voce.id == "one" && v.voce.progetto == "alpha")
            .unwrap();
        assert_eq!(prima.colonna, Colonna::Fatto);
        assert!(prima.spostata);
        let second = merged.iter().find(|v| v.voce.id == "two").unwrap();
        assert_eq!(second.colonna, Colonna::Fatto);
        assert!(!second.spostata);

        let solo_beta = merge(&voci, &stato, Some("beta"));
        assert_eq!(solo_beta.len(), 1);
        assert_eq!(solo_beta[0].colonna, Colonna::Bloccato);
    }

    #[test]
    fn an_unknown_stored_column_falls_back_to_the_computed_one() {
        let voci = vec![voce("alpha", "one", Stato::Pianificato)];
        let mut stato = BoardState::default();
        stato
            .spostamenti
            .insert("alpha/one".to_string(), "archiviato".to_string());
        let merged = merge(&voci, &stato, None);
        assert_eq!(merged[0].colonna, Colonna::Pianificato);
        assert!(!merged[0].spostata);
    }

    #[test]
    fn writeback_and_dispatch_registrations_round_trip() {
        let mut stato = BoardState::default();
        // Empty maps stay out of the wire document (v1 compatibility).
        let vuoto = serde_json::to_value(&stato).unwrap();
        assert!(vuoto.get("writeback").is_none());
        assert!(vuoto.get("sessioni_dispatch").is_none());

        assert!(stato.registra_sessione_dispatch("v1", "sess-1"));
        assert!(!stato.registra_sessione_dispatch("v1", "sess-1"));
        assert!(!stato.registra_sessione_dispatch("v2", ""));
        assert!(stato.registra_writeback("v1", "nota-1"));
        assert!(!stato.registra_writeback("v1", "nota-1"));

        let valore = serde_json::to_value(&stato).unwrap();
        assert_eq!(valore["sessioni_dispatch"]["v1"], "sess-1");
        assert_eq!(valore["writeback"]["v1"], "nota-1");
        let ricaricato: BoardState = serde_json::from_value(valore).unwrap();
        assert_eq!(ricaricato, stato);
    }

    #[test]
    fn column_wire_strings_round_trip() {
        for colonna in [
            Colonna::Pianificato,
            Colonna::InCorso,
            Colonna::Bloccato,
            Colonna::Fatto,
        ] {
            assert_eq!(Colonna::parse(colonna.as_str()), Some(colonna));
        }
        assert_eq!(Colonna::parse("Pianificato"), None);
        assert_eq!(Colonna::from_stato(Stato::InCorso), Colonna::InCorso);
    }
}
