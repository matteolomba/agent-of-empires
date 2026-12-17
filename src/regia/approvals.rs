//! Durable approval queue and operational history, ported from regia v1.
//!
//! The v1 Python supervisor kept everything in one `supervisore.json`: the
//! pending proposals, the approved queue being dispatched, the rejected ids,
//! the map snapshot and a bounded history. This module keeps the same
//! semantics in a typed Rust state:
//!
//! - the history is capped at [`STORIA_MAX`] events and only ever stores
//!   metadata (when, what, session, project, change, slice, outcome). Unknown
//!   JSON fields are dropped on load, so a prompt text can never leak into it;
//! - transitions mirror v1: approving a proposal moves it into the queue as
//!   `approvata`, rejecting it records the id and removes the proposal;
//! - the state is written atomically (scratch file then rename);
//! - [`migrate_from_supervisore`] imports an existing v1 `supervisore.json`
//!   once and is idempotent: a second run imports nothing.
//!
//! A corrupt state file is a typed [`anyhow::Error`] with path context; this
//! module never panics on bad input.

use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::regia::supervisor::Istante;

/// Maximum number of events kept in the history, matching v1 `STORIA_MAX`.
pub const STORIA_MAX: usize = 200;

/// Default file name of the v2 approval state.
pub const APPROVAZIONI_FILE: &str = "approvazioni.json";

/// File name of the v1 supervisor state.
pub const SUPERVISORE_FILE: &str = "supervisore.json";

/// Queue entry approved and waiting to be dispatched.
pub const STATO_APPROVATA: &str = "approvata";
/// Queue entry dispatched to its session.
pub const STATO_INVIATA: &str = "inviata";
/// Queue entry whose approval expired before dispatch.
pub const STATO_SCADUTA: &str = "scaduta";
/// Queue entry whose dispatch failed.
pub const STATO_ERRORE: &str = "errore";
/// Queue entry whose dispatched session finished (terminal success).
pub const STATO_COMPLETATA: &str = "completata";
/// Waiting state: coordination refused the admission (conflicts listed).
pub const STATO_COORDINATION_CONFLICT: &str = "coordination_conflict";
/// Waiting state: no fleet host was eligible.
pub const STATO_NO_HOST: &str = "no_host";

/// Default minutes a waiting entry may wait before turning `scaduta` (`CODA_ATTESA_MINUTI`).
pub const CODA_ATTESA_MINUTI: i64 = 30;
/// Retry backoff base of a waiting entry, in seconds.
const RETRY_BASE_SECONDI: i64 = 30;
/// Retry backoff cap of a waiting entry, in seconds.
const RETRY_TETTO_SECONDI: i64 = 300;
/// Max retry exponent: the shift stays small and the cap does the rest.
const RETRY_ESPONENTE_MAX: u32 = 4;

/// Seconds in one day.
const SECONDI_GIORNO: i64 = 86_400;

/// Seconds in one hour.
const SECONDI_ORA: i64 = 3_600;

/// Seconds in one minute.
const SECONDI_MINUTO: i64 = 60;

/// Offset of the Unix epoch in the proleptic Gregorian day count.
const EPOCH_DAYS_OFFSET: i64 = 719_468;

/// Length of one Gregorian era in days.
const ERA_DAYS: i64 = 146_097;

/// Disambiguates scratch files written by concurrent saves in this process.
static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// v1 supervisor state
// ---------------------------------------------------------------------------

/// Terminal session tracked by the v1 supervisor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessioneStato {
    /// Last observed session state (`idle`, `working`, `blocked`, ...).
    #[serde(default)]
    pub stato: String,
    /// Working directory of the session.
    #[serde(default)]
    pub cwd: String,
    /// Human readable session name.
    #[serde(default)]
    pub nome: String,
    /// When the current state started (ISO timestamp).
    #[serde(default)]
    pub da: String,
    /// Whether a stuck session was already notified for this episode.
    #[serde(default)]
    pub ferma_segnalata: bool,
}

/// One session inside a map snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSessione {
    /// Session id.
    #[serde(default)]
    pub id: String,
    /// Session state at snapshot time.
    #[serde(default)]
    pub stato: String,
}

/// Snapshot of one change in the plan map.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotVoce {
    /// Sessions attached to the change.
    #[serde(default)]
    pub sessioni: Vec<SnapshotSessione>,
    /// When the snapshot was taken (ISO timestamp).
    #[serde(default)]
    pub aggiornato: String,
}

/// A ready slice proposed to the person, ported from v1 `proposte`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposta {
    /// Stable key `sessione|change|fetta`.
    pub id: String,
    /// Session that would receive the work.
    #[serde(default)]
    pub sessione: String,
    /// Project owning the change.
    #[serde(default)]
    pub progetto: String,
    /// OpenSpec change id.
    #[serde(default)]
    pub change: String,
    /// Task slice number.
    #[serde(default)]
    pub fetta: String,
    /// Slice title.
    #[serde(default)]
    pub titolo: String,
    /// Number of low-severity collisions.
    #[serde(default)]
    pub collisioni_basse: u64,
    /// Number of high-severity collisions.
    #[serde(default)]
    pub collisioni_alte: u64,
}

/// One entry of the approval queue, ported from v1 `coda`.
///
/// It carries the prompt text because the dispatcher needs it, but that text
/// is never copied into [`EventoStoria`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoceCoda {
    /// Stable key `sessione|change|fetta`.
    pub id: String,
    /// Session that will receive the work.
    #[serde(default)]
    pub sessione: String,
    /// Project owning the change.
    #[serde(default)]
    pub progetto: String,
    /// OpenSpec change id.
    #[serde(default)]
    pub change: String,
    /// Task slice number.
    #[serde(default)]
    pub fetta: String,
    /// Slice title.
    #[serde(default)]
    pub titolo: String,
    /// Number of low-severity collisions.
    #[serde(default)]
    pub collisioni_basse: u64,
    /// Number of high-severity collisions.
    #[serde(default)]
    pub collisioni_alte: u64,
    /// Prompt text to send on dispatch.
    #[serde(default)]
    pub testo: String,
    /// Optional model override for the dispatched session; empty means the
    /// dispatcher's default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub modello: String,
    /// One of `approvata`, `inviata`, `scaduta`, `errore`.
    #[serde(default)]
    pub stato: String,
    /// When the entry was approved (ISO timestamp).
    #[serde(default)]
    pub approvata_il: String,
    /// Dispatch attempts so far.
    #[serde(default)]
    pub tentativi: u32,
    /// Outcome of the last dispatch attempt.
    #[serde(default)]
    pub ultimo_esito: String,
    /// Waiting-state deadline (ISO 8601 UTC): fixed on entry, never extended by retries.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub attesa_scadenza: String,
    /// Earliest retry of a waiting entry (ISO 8601 UTC).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prossimo_retry_at: String,
    /// Retries spent while waiting.
    #[serde(default)]
    pub tentativi_retry: u32,
    /// Conflicting session ids recorded by a `coordination_conflict`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflitti: Vec<String>,
    /// Fleet lease of a remote dispatch; empty for a local one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lease_id: String,
}

/// One operational history event.
///
/// Only metadata is stored. Deserialization is not `deny_unknown_fields` on
/// purpose: unknown keys (a prompt text, a session output, ...) are discarded
/// instead of being copied back on save.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventoStoria {
    /// When the event happened (ISO timestamp).
    #[serde(default)]
    pub quando: String,
    /// Event kind (`approvazione`, `rifiuto`, `dispatch`, ...).
    #[serde(default)]
    pub evento: String,
    /// Session involved.
    #[serde(default)]
    pub sessione: String,
    /// Project involved.
    #[serde(default)]
    pub progetto: String,
    /// Change involved.
    #[serde(default)]
    pub change: String,
    /// Task slice involved.
    #[serde(default)]
    pub fetta: String,
    /// Outcome or channel of the event.
    #[serde(default)]
    pub esito: String,
}

/// Full v1 `supervisore.json` document.
///
/// Field names and shapes are exactly those written by
/// `regia_supervisore.py`; nothing is invented. Unknown keys are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatoSupervisore {
    /// Per-session supervisor state.
    #[serde(default)]
    pub sessioni: BTreeMap<String, SessioneStato>,
    /// Last map snapshot per `progetto/change`.
    #[serde(default)]
    pub snapshot: BTreeMap<String, SnapshotVoce>,
    /// Pending proposals.
    #[serde(default)]
    pub proposte: Vec<Proposta>,
    /// Approved queue (v1 key `coda`).
    #[serde(default)]
    pub coda: Vec<VoceCoda>,
    /// Rejected proposal ids.
    #[serde(default)]
    pub rifiutate: Vec<String>,
    /// Operational history.
    #[serde(default)]
    pub storia: Vec<EventoStoria>,
}

// ---------------------------------------------------------------------------
// v2 approval state
// ---------------------------------------------------------------------------

/// Durable approval state of the v2 daemon.
///
/// It is the single state file the daemon owns: pending proposals, the queue
/// being dispatched, the operational history, the plan snapshot and the
/// rejected ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalQueue {
    #[serde(default)]
    proposte: Vec<Proposta>,
    #[serde(default)]
    voci: Vec<VoceCoda>,
    #[serde(default)]
    storia: Vec<EventoStoria>,
    #[serde(default)]
    snapshot: BTreeMap<String, SnapshotVoce>,
    #[serde(default)]
    rifiutate: Vec<String>,
}

/// What one migration imported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Proposals imported.
    pub proposte: usize,
    /// Queue entries imported.
    pub voci: usize,
    /// History events imported.
    pub eventi: usize,
    /// Snapshot entries imported.
    pub snapshot: usize,
}

impl MigrationReport {
    /// True when nothing was imported, i.e. the migration was a no-op.
    pub fn is_noop(&self) -> bool {
        *self == Self::default()
    }
}

impl ApprovalQueue {
    /// Loads the state from `path`, rejecting corrupt content with context.
    ///
    /// Unknown fields are dropped, the history is capped to [`STORIA_MAX`]
    /// and the rejected-id list is capped the same way.
    pub fn load(path: &Path) -> Result<Self> {
        let testo = fs::read_to_string(path)
            .with_context(|| format!("lettura stato approvazioni {}", path.display()))?;
        let valore: serde_json::Value = serde_json::from_str(&testo)
            .with_context(|| format!("stato approvazioni non valido: {}", path.display()))?;
        if !valore.is_object() {
            anyhow::bail!(
                "stato approvazioni non valido: {}: atteso un oggetto JSON",
                path.display()
            );
        }
        let mut queue: Self = serde_json::from_value(valore)
            .with_context(|| format!("stato approvazioni non valido: {}", path.display()))?;
        queue.normalizza();
        Ok(queue)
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
        let json =
            serde_json::to_string_pretty(self).context("serializzazione stato approvazioni")?;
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

    /// Pending proposals.
    pub fn proposte(&self) -> &[Proposta] {
        &self.proposte
    }

    /// Queue entries.
    pub fn voci(&self) -> &[VoceCoda] {
        &self.voci
    }

    /// Operational history, oldest first.
    pub fn storia(&self) -> &[EventoStoria] {
        &self.storia
    }

    /// Last map snapshot per `progetto/change`.
    pub fn snapshot(&self) -> &BTreeMap<String, SnapshotVoce> {
        &self.snapshot
    }

    /// Rejected proposal ids, oldest first.
    pub fn rifiutate(&self) -> &[String] {
        &self.rifiutate
    }

    /// Registers a history event with the current UTC timestamp.
    ///
    /// Only metadata is accepted: there is no parameter for a prompt text or a
    /// session output.
    pub fn registra_evento(
        &mut self,
        evento: &str,
        sessione: &str,
        progetto: &str,
        change: &str,
        fetta: &str,
        esito: &str,
    ) {
        let quando = now_utc_iso8601();
        self.push_evento(EventoStoria {
            quando,
            evento: evento.to_string(),
            sessione: sessione.to_string(),
            progetto: progetto.to_string(),
            change: change.to_string(),
            fetta: fetta.to_string(),
            esito: esito.to_string(),
        });
    }

    /// Approves a pending proposal, mirroring v1 `coda_approva`.
    ///
    /// The proposal is removed, a queue entry is created with state
    /// `approvata`, and an `approvazione` event is recorded. An unknown id is
    /// an error and leaves the state unchanged.
    pub fn approva(&mut self, id: &str, testo: &str) -> Result<()> {
        let posizione = self
            .proposte
            .iter()
            .position(|p| p.id == id)
            .with_context(|| format!("proposta sconosciuta: {id}"))?;
        let proposta = self.proposte.remove(posizione);
        let quando = now_utc_iso8601();
        let testo = if testo.trim().is_empty() {
            format!(
                "Procedi con la fetta {}: {}",
                proposta.fetta, proposta.titolo
            )
            .trim()
            .to_string()
        } else {
            testo.trim().to_string()
        };
        let voce = VoceCoda {
            id: proposta.id,
            sessione: proposta.sessione,
            progetto: proposta.progetto,
            change: proposta.change,
            fetta: proposta.fetta,
            titolo: proposta.titolo,
            collisioni_basse: proposta.collisioni_basse,
            collisioni_alte: proposta.collisioni_alte,
            testo,
            modello: String::new(),
            stato: STATO_APPROVATA.to_string(),
            approvata_il: quando.clone(),
            tentativi: 0,
            ultimo_esito: String::new(),
            ..Default::default()
        };
        self.push_evento(EventoStoria {
            quando,
            evento: "approvazione".to_string(),
            sessione: voce.sessione.clone(),
            progetto: voce.progetto.clone(),
            change: voce.change.clone(),
            fetta: voce.fetta.clone(),
            esito: "approvata".to_string(),
        });
        self.voci.push(voce);
        Ok(())
    }

    /// Rejects a pending proposal, mirroring v1 `coda_rifiuta`.
    ///
    /// The proposal is removed, its id is recorded in `rifiutate` (deduped and
    /// capped) and a `rifiuto` event is recorded. An unknown id is an error
    /// and leaves the state unchanged.
    pub fn rifiuta(&mut self, id: &str) -> Result<()> {
        let posizione = self
            .proposte
            .iter()
            .position(|p| p.id == id)
            .with_context(|| format!("proposta sconosciuta: {id}"))?;
        let proposta = self.proposte.remove(posizione);
        if !self.rifiutate.iter().any(|x| x == id) {
            self.rifiutate.push(id.to_string());
        }
        cap_vec(&mut self.rifiutate);
        self.push_evento(EventoStoria {
            quando: now_utc_iso8601(),
            evento: "rifiuto".to_string(),
            sessione: proposta.sessione,
            progetto: proposta.progetto,
            change: proposta.change,
            fetta: proposta.fetta,
            esito: "rifiutata".to_string(),
        });
        Ok(())
    }

    /// Entries approved or sent and still waiting for their dispatch.
    ///
    /// Waiting entries (`coordination_conflict`, `no_host`) are not in flight and
    /// do not count, so the cap frees itself as soon as a session finishes.
    pub fn pendenti(&self) -> usize {
        self.voci
            .iter()
            .filter(|voce| voce.stato == STATO_APPROVATA || voce.stato == STATO_INVIATA)
            .count()
    }

    /// Whether `stato` is a terminal outcome no transition leaves again.
    pub fn terminale(stato: &str) -> bool {
        matches!(stato, STATO_COMPLETATA | STATO_SCADUTA | STATO_ERRORE)
    }

    /// Whether `stato` is one of the waiting states (not in flight, not terminal).
    pub fn in_attesa(stato: &str) -> bool {
        matches!(stato, STATO_COORDINATION_CONFLICT | STATO_NO_HOST)
    }

    /// Closes one in-flight (or waiting) entry exactly once.
    ///
    /// Terminal entries never move again, so a late lease outcome cannot create a
    /// second transition. The history event carries metadata only. Returns whether
    /// the entry changed.
    pub fn chiudi_voce(&mut self, id: &str, stato: &str, esito: &str, quando: Istante) -> bool {
        let Some(indice) = self.voci.iter().position(|voce| voce.id == id) else {
            return false;
        };
        let voce = &self.voci[indice];
        if Self::terminale(&voce.stato) {
            return false;
        }
        if voce.stato != STATO_APPROVATA
            && voce.stato != STATO_INVIATA
            && !Self::in_attesa(&voce.stato)
        {
            return false;
        }
        let mut chiusa = voce.clone();
        chiusa.stato = stato.to_string();
        chiusa.ultimo_esito = esito.to_string();
        let evento = EventoStoria {
            quando: quando.to_iso(),
            evento: "chiusura".to_string(),
            sessione: chiusa.sessione.clone(),
            progetto: chiusa.progetto.clone(),
            change: chiusa.change.clone(),
            fetta: chiusa.fetta.clone(),
            esito: esito.to_string(),
        };
        self.voci[indice] = chiusa;
        self.push_evento(evento);
        true
    }

    /// Moves one entry into a waiting state with its fixed deadline.
    ///
    /// `attesa_scadenza` is set here from `ora` (entry time) and never extended by
    /// retries; the first retry time is the backoff of attempt zero on the entry's
    /// request key. The prompt text never changes.
    pub fn metti_in_attesa(
        &mut self,
        id: &str,
        stato: &str,
        motivo: &str,
        conflitti: &[String],
        ora: Istante,
        attesa_minuti: i64,
    ) -> bool {
        if !Self::in_attesa(stato) {
            return false;
        }
        let Some(indice) = self.voci.iter().position(|voce| voce.id == id) else {
            return false;
        };
        let voce = &mut self.voci[indice];
        if Self::terminale(&voce.stato) || Self::in_attesa(&voce.stato) {
            return false;
        }
        voce.stato = stato.to_string();
        voce.ultimo_esito = motivo.to_string();
        voce.attesa_scadenza =
            Istante::from_epoch_seconds(ora.epoch_seconds() + attesa_minuti * SECONDI_MINUTO)
                .to_iso();
        voce.prossimo_retry_at =
            Istante::from_epoch_seconds(ora.epoch_seconds() + backoff_secondi(0, &voce.id))
                .to_iso();
        voce.tentativi_retry = 0;
        voce.conflitti = conflitti.to_vec();
        true
    }

    /// Retries due waiting entries while the cap has room; returns the retried ids.
    ///
    /// A waiting entry past its `attesa_scadenza` turns `scaduta` once instead. A
    /// retried entry goes back to `approvata` so the dispatcher picks it up, counts
    /// one more retry and schedules the next attempt from the same request key.
    pub fn riprova_attese(&mut self, ora: Istante, cap_libero: bool) -> Vec<String> {
        let mut riprovate = Vec::new();
        let dovute: Vec<(String, String)> = self
            .voci
            .iter()
            .filter(|voce| Self::in_attesa(&voce.stato))
            .map(|voce| (voce.id.clone(), voce.attesa_scadenza.clone()))
            .collect();
        for (id, attesa_scadenza) in dovute {
            let scaduta =
                Istante::from_iso(&attesa_scadenza).is_some_and(|scadenza| ora > scadenza);
            if scaduta {
                self.chiudi_voce(&id, STATO_SCADUTA, "attesa_scaduta", ora);
                continue;
            }
            if !cap_libero {
                continue;
            }
            let Some(indice) = self.voci.iter().position(|voce| voce.id == id) else {
                continue;
            };
            let voce = &mut self.voci[indice];
            let dovuta =
                Istante::from_iso(&voce.prossimo_retry_at).map_or(true, |prossimo| ora >= prossimo);
            if !dovuta {
                continue;
            }
            voce.tentativi_retry = voce.tentativi_retry.saturating_add(1);
            voce.stato = STATO_APPROVATA.to_string();
            voce.prossimo_retry_at = Istante::from_epoch_seconds(
                ora.epoch_seconds() + backoff_secondi(voce.tentativi_retry, &voce.id),
            )
            .to_iso();
            riprovate.push(id);
        }
        riprovate
    }

    /// Queues one already-approved action unless `cap` entries are pending.
    ///
    /// Returns `false`, changing nothing, when the pending entries already
    /// reach `cap`. On success the entry is appended and one metadata-only
    /// `azione` history event is recorded: the prompt text never enters the
    /// history.
    pub fn accoda_azione(&mut self, voce: VoceCoda, cap: usize) -> bool {
        if self.pendenti() >= cap {
            return false;
        }
        self.push_evento(EventoStoria {
            quando: voce.approvata_il.clone(),
            evento: "azione".to_string(),
            sessione: voce.sessione.clone(),
            progetto: voce.progetto.clone(),
            change: voce.change.clone(),
            fetta: voce.fetta.clone(),
            esito: "approvata".to_string(),
        });
        self.voci.push(voce);
        true
    }

    /// Imports one v1 `supervisore.json` into this queue.
    ///
    /// Proposals and queue entries are deduplicated by id, history events by
    /// full value, snapshot entries by key: running it twice imports nothing
    /// the second time. Only the newest [`STORIA_MAX`] source events are
    /// considered, so the history cap cannot make the migration non-idempotent.
    pub fn migra_da_supervisore(&mut self, path: &Path) -> Result<MigrationReport> {
        let testo = fs::read_to_string(path)
            .with_context(|| format!("lettura supervisore {}", path.display()))?;
        let stato: StatoSupervisore = serde_json::from_str(&testo)
            .with_context(|| format!("supervisore non valido: {}", path.display()))?;
        Ok(self.importa(stato))
    }

    fn importa(&mut self, stato: StatoSupervisore) -> MigrationReport {
        let mut report = MigrationReport::default();
        for proposta in stato.proposte {
            if !self.proposte.iter().any(|x| x.id == proposta.id) {
                self.proposte.push(proposta);
                report.proposte += 1;
            }
        }
        for voce in stato.coda {
            if !self.voci.iter().any(|x| x.id == voce.id) {
                self.voci.push(voce);
                report.voci += 1;
            }
        }
        let mut eventi: Vec<EventoStoria> = stato.storia;
        if eventi.len() > STORIA_MAX {
            eventi.drain(0..eventi.len() - STORIA_MAX);
        }
        for evento in eventi {
            if !self.storia.iter().any(|x| x == &evento) {
                self.storia.push(evento);
                report.eventi += 1;
            }
        }
        for (chiave, voce) in stato.snapshot {
            if let Entry::Vacant(slot) = self.snapshot.entry(chiave) {
                slot.insert(voce);
                report.snapshot += 1;
            }
        }
        for id in stato.rifiutate {
            if !self.rifiutate.iter().any(|x| x == &id) {
                self.rifiutate.push(id);
            }
        }
        self.normalizza();
        report
    }

    fn push_evento(&mut self, evento: EventoStoria) {
        self.storia.push(evento);
        cap_vec(&mut self.storia);
    }

    fn normalizza(&mut self) {
        cap_vec(&mut self.storia);
        cap_vec(&mut self.rifiutate);
    }
}

/// Migrates a v1 `supervisore.json` into the v2 approval file next to it.
///
/// `path` is the v1 state file; the destination is
/// `<same directory>/approvazioni.json`. Existing destination entries win, so
/// the call is idempotent and safe to run at every startup. Use
/// [`ApprovalQueue::migra_da_supervisore`] when the destination is elsewhere.
pub fn migrate_from_supervisore(path: &Path) -> Result<MigrationReport> {
    let destinazione = path.with_file_name(APPROVAZIONI_FILE);
    let mut queue = if destinazione.is_file() {
        ApprovalQueue::load(&destinazione)?
    } else {
        ApprovalQueue::default()
    };
    let report = queue.migra_da_supervisore(path)?;
    if !report.is_noop() {
        queue.save(&destinazione)?;
    }
    Ok(report)
}

fn cap_vec<T>(voci: &mut Vec<T>) {
    if voci.len() > STORIA_MAX {
        voci.drain(0..voci.len() - STORIA_MAX);
    }
}

/// Scratch path next to `path`, unique per process and per call.
fn scratch_path(path: &Path) -> PathBuf {
    let contatore = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nome = path.file_name().and_then(|n| n.to_str()).unwrap_or("stato");
    path.with_file_name(format!(".{nome}.{}.{contatore}.tmp", std::process::id()))
}

/// Retry delay of a waiting entry: `min(30s * 2^tentativi, 300s)` plus a deterministic
/// 0-20% jitter derived from the request key (same key, same delay).
pub fn backoff_secondi(tentativi: u32, request_key: &str) -> i64 {
    let base = RETRY_BASE_SECONDI
        .saturating_mul(1_i64 << tentativi.min(RETRY_ESPONENTE_MAX))
        .min(RETRY_TETTO_SECONDI);
    let jitter = (hash_fnv1a(request_key) % 21) as i64;
    base + base * jitter / 100
}

/// FNV-1a 64-bit: stable across runs and platforms, the jitter source.
fn hash_fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Current UTC time as an ISO 8601 timestamp with seconds precision.
pub(crate) fn now_utc_iso8601() -> String {
    let secondi = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    iso8601(secondi)
}

/// Formats Unix seconds as `YYYY-MM-DDTHH:MM:SS+00:00`.
fn iso8601(secondi: i64) -> String {
    let giorni = secondi.div_euclid(SECONDI_GIORNO);
    let resto = secondi.rem_euclid(SECONDI_GIORNO);
    let (anno, mese, giorno) = civil_from_days(giorni);
    let ora = resto / SECONDI_ORA;
    let minuto = (resto % SECONDI_ORA) / SECONDI_MINUTO;
    let secondo = resto % SECONDI_MINUTO;
    format!("{anno:04}-{mese:02}-{giorno:02}T{ora:02}:{minuto:02}:{secondo:02}+00:00")
}

/// The civil date `giorni` days after 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(giorni: i64) -> (i32, u32, u32) {
    let z = giorni + EPOCH_DAYS_OFFSET;
    let era = if z >= 0 { z } else { z - ERA_DAYS - 1 } / ERA_DAYS;
    let doe = z - era * ERA_DAYS; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let anno = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let giorno = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let mese = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (
        (if mese <= 2 { anno + 1 } else { anno }) as i32,
        mese as u32,
        giorno as u32,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn proposta(id: &str) -> Proposta {
        Proposta {
            id: id.to_string(),
            sessione: "s1".to_string(),
            progetto: "p".to_string(),
            change: "c".to_string(),
            fetta: "1".to_string(),
            titolo: "Titolo".to_string(),
            collisioni_basse: 1,
            collisioni_alte: 2,
        }
    }

    fn evento(quando: &str, evento: &str) -> EventoStoria {
        EventoStoria {
            quando: quando.to_string(),
            evento: evento.to_string(),
            sessione: "s1".to_string(),
            progetto: "p".to_string(),
            change: "c".to_string(),
            fetta: "1".to_string(),
            esito: "esito".to_string(),
        }
    }

    fn scrivi_supervisore(dir: &Path) -> PathBuf {
        let path = dir.join(SUPERVISORE_FILE);
        let contenuto = r#"{
  "sessioni": {
    "s1": {"stato": "idle", "cwd": "/x", "nome": "n", "da": "2026-01-01T00:00:00+00:00", "ferma_segnalata": false}
  },
  "snapshot": {
    "p/c": {"sessioni": [{"id": "s1", "stato": "idle"}], "aggiornato": "2026-01-01T00:00:00+00:00"}
  },
  "proposte": [
    {"id": "s1|c|1", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "1", "titolo": "T", "collisioni_basse": 0, "collisioni_alte": 2}
  ],
  "coda": [
    {"id": "s1|c|0", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "0", "titolo": "T0", "testo": "vai", "stato": "approvata", "approvata_il": "2026-01-01T00:00:00+00:00", "tentativi": 1, "ultimo_esito": "inviato"}
  ],
  "rifiutate": ["vecchia"],
  "storia": [
    {"quando": "2026-01-01T00:00:00+00:00", "evento": "approvazione", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "1", "esito": "approvata", "prompt": "SEGRETO", "testo": "SEGRETO"}
  ]
}"#;
        fs::write(&path, contenuto).unwrap();
        path
    }

    #[test]
    fn round_trip_save_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(APPROVAZIONI_FILE);
        let mut queue = ApprovalQueue::default();
        queue.proposte.push(proposta("s1|c|1"));
        queue.voci.push(VoceCoda {
            id: "s1|c|0".to_string(),
            sessione: "s1".to_string(),
            progetto: "p".to_string(),
            change: "c".to_string(),
            fetta: "0".to_string(),
            titolo: "T0".to_string(),
            collisioni_basse: 0,
            collisioni_alte: 0,
            testo: "vai".to_string(),
            modello: String::new(),
            stato: STATO_APPROVATA.to_string(),
            approvata_il: "2026-01-01T00:00:00+00:00".to_string(),
            tentativi: 1,
            ultimo_esito: "inviato".to_string(),
            ..Default::default()
        });
        queue
            .storia
            .push(evento("2026-01-01T00:00:00+00:00", "approvazione"));
        queue
            .snapshot
            .insert("p/c".to_string(), SnapshotVoce::default());
        queue.rifiutate.push("x".to_string());

        queue.save(&path).unwrap();
        let caricata = ApprovalQueue::load(&path).unwrap();
        assert_eq!(caricata, queue);

        let residui: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(residui.is_empty(), "nessun file temporaneo residuo");
    }

    #[test]
    fn migrazione_e_seconda_noop() {
        let dir = tempdir().unwrap();
        let sorgente = scrivi_supervisore(dir.path());

        let primo = migrate_from_supervisore(&sorgente).unwrap();
        assert_eq!(
            primo,
            MigrationReport {
                proposte: 1,
                voci: 1,
                eventi: 1,
                snapshot: 1,
            }
        );

        let queue = ApprovalQueue::load(&dir.path().join(APPROVAZIONI_FILE)).unwrap();
        assert_eq!(queue.proposte().len(), 1);
        assert_eq!(queue.voci().len(), 1);
        assert_eq!(queue.storia().len(), 1);
        assert_eq!(queue.snapshot().len(), 1);
        assert_eq!(queue.rifiutate(), ["vecchia".to_string()]);

        let secondo = migrate_from_supervisore(&sorgente).unwrap();
        assert!(secondo.is_noop(), "seconda migrazione senza duplicati");
        let dopo = ApprovalQueue::load(&dir.path().join(APPROVAZIONI_FILE)).unwrap();
        assert_eq!(dopo, queue);
    }

    #[test]
    fn storia_scarta_campi_sconosciuti() {
        let dir = tempdir().unwrap();
        let sorgente = scrivi_supervisore(dir.path());
        migrate_from_supervisore(&sorgente).unwrap();
        let queue = ApprovalQueue::load(&dir.path().join(APPROVAZIONI_FILE)).unwrap();
        let salvato = serde_json::to_string(&queue).unwrap();
        assert!(
            !salvato.contains("SEGRETO"),
            "nessun testo di prompt in storia"
        );
        assert!(!salvato.contains("prompt"));
        assert_eq!(queue.storia()[0].evento, "approvazione");
        assert_eq!(queue.storia()[0].esito, "approvata");
    }

    #[test]
    fn storia_cap_200() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(APPROVAZIONI_FILE);
        let mut queue = ApprovalQueue::default();
        for i in 0..(STORIA_MAX + 5) {
            queue.registra_evento(&format!("e{i}"), "s1", "p", "c", "1", "ok");
        }
        assert_eq!(queue.storia().len(), STORIA_MAX);
        assert_eq!(queue.storia()[0].evento, "e5");
        assert_eq!(
            queue.storia()[STORIA_MAX - 1].evento,
            format!("e{}", STORIA_MAX + 4)
        );
        queue.save(&path).unwrap();
        let caricata = ApprovalQueue::load(&path).unwrap();
        assert_eq!(caricata.storia().len(), STORIA_MAX);
    }

    #[test]
    fn cap_al_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(APPROVAZIONI_FILE);
        let queue = ApprovalQueue {
            storia: (0..(STORIA_MAX + 10))
                .map(|i| evento("2026-01-01T00:00:00+00:00", &format!("e{i}")))
                .collect(),
            ..ApprovalQueue::default()
        };
        queue.save(&path).unwrap();
        let caricata = ApprovalQueue::load(&path).unwrap();
        assert_eq!(caricata.storia().len(), STORIA_MAX);
        assert_eq!(caricata.storia()[0].evento, "e10");
    }

    #[test]
    fn transizioni_approva_rifiuta() {
        let mut queue = ApprovalQueue::default();
        queue.proposte.push(proposta("a"));
        queue.proposte.push(proposta("b"));

        queue.approva("a", "").unwrap();
        assert_eq!(queue.proposte().len(), 1);
        assert_eq!(queue.voci().len(), 1);
        let voce = &queue.voci()[0];
        assert_eq!(voce.id, "a");
        assert_eq!(voce.stato, STATO_APPROVATA);
        assert_eq!(voce.testo, "Procedi con la fetta 1: Titolo");
        assert_eq!(voce.tentativi, 0);
        assert!(!voce.approvata_il.is_empty());
        assert_eq!(queue.storia().last().unwrap().evento, "approvazione");

        queue.rifiuta("b").unwrap();
        assert!(queue.proposte().is_empty());
        assert_eq!(queue.rifiutate(), ["b".to_string()]);
        assert_eq!(queue.storia().last().unwrap().evento, "rifiuto");
        assert_eq!(queue.storia().last().unwrap().esito, "rifiutata");

        let prima = queue.clone();
        assert!(queue.approva("sconosciuta", "").is_err());
        assert!(queue.rifiuta("sconosciuta").is_err());
        assert_eq!(queue, prima, "errore senza cambi di stato");
    }

    #[test]
    fn testo_personalizzato_approvazione() {
        let mut queue = ApprovalQueue::default();
        queue.proposte.push(proposta("a"));
        queue.approva("a", "  fai questo  ").unwrap();
        assert_eq!(queue.voci()[0].testo, "fai questo");
    }

    #[test]
    fn file_corrotto_errore() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(APPROVAZIONI_FILE);

        fs::write(&path, "{non json").unwrap();
        let errore = ApprovalQueue::load(&path).unwrap_err();
        assert!(format!("{errore:#}").contains("stato approvazioni non valido"));

        fs::write(&path, "[]").unwrap();
        assert!(ApprovalQueue::load(&path).is_err());

        fs::write(&path, r#"{"proposte": "non una lista"}"#).unwrap();
        assert!(ApprovalQueue::load(&path).is_err());

        let supervisore = dir.path().join(SUPERVISORE_FILE);
        fs::write(&supervisore, "rotto").unwrap();
        assert!(migrate_from_supervisore(&supervisore).is_err());
    }

    #[test]
    fn iso8601_formato() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(iso8601(1_767_225_600), "2026-01-01T00:00:00+00:00");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }

    fn coda_con_voce(stato: &str) -> ApprovalQueue {
        let mut coda = ApprovalQueue::default();
        coda.voci.push(VoceCoda {
            id: "s1|change|1.1".to_string(),
            sessione: "s1".to_string(),
            progetto: "proj".to_string(),
            change: "change".to_string(),
            fetta: "1.1".to_string(),
            titolo: "Slice".to_string(),
            stato: stato.to_string(),
            approvata_il: "2026-01-01T00:00:00+00:00".to_string(),
            tentativi: 1,
            ultimo_esito: "inviato".to_string(),
            ..Default::default()
        });
        coda
    }

    #[test]
    fn chiusura_una_sola_volta_con_storia_di_metadati() {
        let mut coda = coda_con_voce(STATO_INVIATA);
        let ora = Istante::from_iso("2026-01-01T00:10:00+00:00").unwrap();
        assert!(coda.chiudi_voce("s1|change|1.1", STATO_COMPLETATA, "sessione_conclusa", ora));
        assert_eq!(coda.voci()[0].stato, STATO_COMPLETATA);
        assert_eq!(coda.voci()[0].ultimo_esito, "sessione_conclusa");
        assert_eq!(coda.pendenti(), 0);
        assert_eq!(coda.storia().len(), 1);
        assert_eq!(coda.storia()[0].evento, "chiusura");
        assert!(coda.storia()[0].esito == "sessione_conclusa");
        // Un esito tardivo non crea una seconda transizione.
        assert!(!coda.chiudi_voce("s1|change|1.1", STATO_ERRORE, "lease_done", ora));
        assert_eq!(coda.storia().len(), 1);
    }

    #[test]
    fn backoff_cresce_col_tentativo_e_ha_jitter_deterministico() {
        assert_eq!(backoff_secondi(2, "chiave"), backoff_secondi(2, "chiave"));
        assert!(backoff_secondi(0, "chiave") >= 30 && backoff_secondi(0, "chiave") <= 36);
        assert!(backoff_secondi(3, "chiave") <= 360);
        assert_eq!(backoff_secondi(9, "chiave"), backoff_secondi(4, "chiave"));
        let jitter: Vec<i64> = (0..8)
            .map(|n| backoff_secondi(3, &format!("k{n}")))
            .collect();
        assert!(
            jitter.windows(2).any(|w| w[0] != w[1]),
            "il jitter dipende dalla chiave"
        );
    }

    #[test]
    fn attesa_fissa_la_scadenza_e_riprova_col_backoff() {
        let mut coda = coda_con_voce(STATO_APPROVATA);
        let ora = Istante::from_epoch_seconds(1_000_000);
        assert!(coda.metti_in_attesa(
            "s1|change|1.1",
            STATO_COORDINATION_CONFLICT,
            "conflitto",
            &["s2".to_string()],
            ora,
            CODA_ATTESA_MINUTI,
        ));
        let voce = &coda.voci()[0];
        assert_eq!(voce.stato, STATO_COORDINATION_CONFLICT);
        assert_eq!(
            voce.attesa_scadenza,
            Istante::from_epoch_seconds(1_001_800).to_iso()
        );
        assert_eq!(voce.tentativi_retry, 0);
        assert_eq!(voce.conflitti, vec!["s2".to_string()]);
        assert_eq!(coda.pendenti(), 0);
        // Non dovuto prima di prossimo_retry_at, e i retry non estendono la scadenza.
        assert!(coda.riprova_attese(ora, true).is_empty());
        let dopo = Istante::from_epoch_seconds(1_000_040);
        assert_eq!(
            coda.riprova_attese(dopo, true),
            vec!["s1|change|1.1".to_string()]
        );
        let voce = &coda.voci()[0];
        assert_eq!(voce.stato, STATO_APPROVATA);
        assert_eq!(voce.tentativi_retry, 1);
        assert_eq!(
            voce.attesa_scadenza,
            Istante::from_epoch_seconds(1_001_800).to_iso()
        );
    }

    #[test]
    fn attesa_oltre_scadenza_diventa_scaduta_una_volta() {
        let mut coda = coda_con_voce(STATO_APPROVATA);
        let ora = Istante::from_epoch_seconds(1_000_000);
        coda.metti_in_attesa(
            "s1|change|1.1",
            STATO_NO_HOST,
            "nessun host",
            &[],
            ora,
            CODA_ATTESA_MINUTI,
        );
        let oltre = Istante::from_epoch_seconds(1_001_801);
        assert!(coda.riprova_attese(oltre, true).is_empty());
        assert_eq!(coda.voci()[0].stato, STATO_SCADUTA);
        assert_eq!(coda.storia().len(), 1);
        assert!(coda
            .riprova_attese(Istante::from_epoch_seconds(1_002_000), true)
            .is_empty());
        assert_eq!(coda.storia().len(), 1);
    }

    #[test]
    fn attesa_non_riprova_senza_cap_o_con_retry_anticipato() {
        let mut coda = coda_con_voce(STATO_APPROVATA);
        let ora = Istante::from_epoch_seconds(1_000_000);
        coda.metti_in_attesa(
            "s1|change|1.1",
            STATO_NO_HOST,
            "nessun host",
            &[],
            ora,
            CODA_ATTESA_MINUTI,
        );
        let dopo = Istante::from_epoch_seconds(1_000_040);
        assert!(coda.riprova_attese(dopo, false).is_empty());
        assert_eq!(coda.voci()[0].stato, STATO_NO_HOST);
        assert_eq!(
            coda.riprova_attese(dopo, true),
            vec!["s1|change|1.1".to_string()]
        );
    }

    #[test]
    fn riga_vecchia_senza_campi_attesa_si_carica() {
        let voce: VoceCoda = serde_json::from_value(serde_json::json!({
            "id": "v1",
            "stato": "inviata"
        }))
        .expect("riga vecchia");
        assert_eq!(voce.tentativi_retry, 0);
        assert!(voce.attesa_scadenza.is_empty());
        assert!(voce.prossimo_retry_at.is_empty());
        assert!(voce.conflitti.is_empty());
    }
}
