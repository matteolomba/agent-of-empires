//! Coordination model: the session registry snapshot and the HTTP input types.
//!
//! The registry is the JSONL the session CLI writes (`dev/sessioni` in
//! `ambiente`): one session record per line, the last valid row per id wins, a
//! corrupt line is counted and never fatal. The HTTP side is strict
//! (`deny_unknown_fields`): an admission request cannot smuggle fields.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A write claim covers the whole project when no area is named.
pub const AREA_TUTTO: &str = "**";
/// Hard limit on the named areas of one request.
pub const MAX_AREE: usize = 64;
/// Hard limit on one area pattern, in characters.
pub const MAX_CARATTERE_AREA: usize = 256;
/// Working modes of a session.
pub const MODO_SCRITTURA: &str = "write";
pub const MODO_LETTURA: &str = "read";
pub const MODO_REVISIONE: &str = "review";

fn modo_predefinito() -> String {
    MODO_SCRITTURA.to_string()
}

/// One registry row, as `sessioni.py` writes it.
///
/// Every field has a default: an old row missing `aree`/`modo`/`claim_scadenza`
/// loads unchanged, and a historical row without a claim deadline never blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    #[serde(default)]
    pub tipo: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub titolo: String,
    #[serde(default)]
    pub ambito: String,
    #[serde(default)]
    pub descrizione: String,
    #[serde(default)]
    pub stato_dichiarato: String,
    #[serde(default)]
    pub proprietario: String,
    #[serde(default)]
    pub timestamp: String,
    /// Project-relative areas claimed by a write.
    #[serde(default)]
    pub aree: Vec<String>,
    /// `write`, `read` or `review`.
    #[serde(default = "modo_predefinito")]
    pub modo: String,
    /// ISO 8601 UTC claim deadline; empty means no active claim.
    #[serde(default)]
    pub claim_scadenza: String,
    /// Canonical project root of the session; empty on rows written before it existed.
    #[serde(default)]
    pub project_path: String,
}

impl SessionRecord {
    /// Whether this row holds a write claim.
    pub fn scrive(&self) -> bool {
        self.modo == MODO_SCRITTURA
    }
}

/// The registry read once: last valid row per id, corrupt rows counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoordinationSnapshot {
    pub sessioni: BTreeMap<String, SessionRecord>,
    pub righe_corrotte: usize,
}

impl CoordinationSnapshot {
    /// Parses the JSONL registry. A corrupt line is counted, never fatal, and a
    /// row without an id is a corrupt line too.
    pub fn parse(testo: &str) -> Self {
        let mut snapshot = Self::default();
        for riga in testo.lines() {
            if riga.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<SessionRecord>(riga) {
                Ok(record) if !record.id.trim().is_empty() => {
                    snapshot.sessioni.insert(record.id.clone(), record);
                }
                _ => snapshot.righe_corrotte += 1,
            }
        }
        snapshot
    }

    /// One session by id.
    pub fn sessione(&self, id: &str) -> Option<&SessionRecord> {
        self.sessioni.get(id)
    }
}

/// One conflicting session, with why it conflicts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub session_id: String,
    pub ambito: String,
    pub aree: Vec<String>,
    pub host: String,
    pub scadenza: String,
    pub motivo: String,
}

/// Outcome of one admission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EsitoAmmissione {
    #[default]
    Ammesso,
    Conflitto,
    Degradato,
}

/// Admission of one dispatch, as the broker/agent sends it.
///
/// Strict on purpose: a field the server does not know is a mistake in the
/// caller, not something to ignore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    pub session_id: String,
    pub project_path: String,
    pub change: String,
    pub ambito: String,
    pub compito: String,
    #[serde(default)]
    pub aree: Vec<String>,
    #[serde(default = "modo_predefinito")]
    pub modo: String,
    pub worktree_path_atteso: String,
    pub request_key: String,
}

/// Result of one admission, with the conflicting sessions when refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionDecision {
    pub esito: EsitoAmmissione,
    #[serde(default)]
    pub conflitti: Vec<Conflict>,
    #[serde(default)]
    pub motivo: String,
}

impl AdmissionDecision {
    /// The refusal carrying its conflicts.
    pub fn conflitto(conflitti: Vec<Conflict>) -> Self {
        let motivo = if conflitti.is_empty() {
            "conflitto di coordinazione".to_string()
        } else {
            format!("conflitto con {} sessione/i attiva/e", conflitti.len())
        };
        Self {
            esito: EsitoAmmissione::Conflitto,
            conflitti,
            motivo,
        }
    }

    /// The accepted admission.
    pub fn ammesso() -> Self {
        Self {
            esito: EsitoAmmissione::Ammesso,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registro_valido_ultima_riga_per_id() {
        let testo = concat!(
            "{\"id\":\"s1\",\"ambito\":\"p/c\",\"modo\":\"write\"}\n",
            "{\"id\":\"s2\",\"ambito\":\"p/c\",\"aree\":[\"src/**\"]}\n",
            "{\"id\":\"s1\",\"ambito\":\"p/c\",\"stato_dichiarato\":\"chiusa\"}\n",
        );
        let snapshot = CoordinationSnapshot::parse(testo);
        assert_eq!(snapshot.righe_corrotte, 0);
        assert_eq!(snapshot.sessioni.len(), 2);
        assert_eq!(snapshot.sessione("s1").unwrap().stato_dichiarato, "chiusa");
        assert_eq!(snapshot.sessione("s2").unwrap().aree, vec!["src/**"]);
    }

    #[test]
    fn righe_corrotte_contate_mai_fatali() {
        let testo = concat!(
            "{\"id\":\"s1\"}\n",
            "non json\n",
            "{\"id\":\"\"}\n",
            "{\"ambito\":\"senza id\"}\n",
            "\n",
        );
        let snapshot = CoordinationSnapshot::parse(testo);
        assert_eq!(snapshot.righe_corrotte, 3);
        assert_eq!(snapshot.sessioni.len(), 1);
    }

    #[test]
    fn registro_vuoto() {
        let snapshot = CoordinationSnapshot::parse("");
        assert!(snapshot.sessioni.is_empty());
        assert_eq!(snapshot.righe_corrotte, 0);
    }

    #[test]
    fn riga_vecchia_senza_campi_nuovi_si_carica() {
        let snapshot = CoordinationSnapshot::parse("{\"id\":\"vecchia\",\"ambito\":\"p/c\"}\n");
        let record = snapshot.sessione("vecchia").unwrap();
        assert_eq!(record.modo, MODO_SCRITTURA);
        assert!(record.claim_scadenza.is_empty());
        assert!(record.aree.is_empty());
        assert!(record.project_path.is_empty());
    }

    #[test]
    fn round_trip_registro() {
        let record = SessionRecord {
            id: "s1".to_string(),
            ambito: "p/c".to_string(),
            aree: vec!["src/*".to_string()],
            modo: MODO_LETTURA.to_string(),
            claim_scadenza: "2026-01-01T00:30:00+00:00".to_string(),
            ..SessionRecord::default()
        };
        let riga = serde_json::to_string(&record).unwrap();
        let letto: SessionRecord = serde_json::from_str(&riga).unwrap();
        assert_eq!(letto, record);
    }

    #[test]
    fn richiesta_ammissione_stretta() {
        let json = serde_json::json!({
            "session_id": "s1", "project_path": "/p", "change": "c", "ambito": "p/c",
            "compito": "fetta", "aree": ["src/**"], "modo": "write",
            "worktree_path_atteso": "/p/wt", "request_key": "k1",
        });
        let richiesta: AdmissionRequest = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(richiesta.modo, MODO_SCRITTURA);
        let mut con_extra = json;
        con_extra["campo_ignoto"] = serde_json::json!(true);
        assert!(serde_json::from_value::<AdmissionRequest>(con_extra).is_err());
    }

    #[test]
    fn decisione_conflitto_serializza_i_conflitti() {
        let conflitti = vec![Conflict {
            session_id: "s2".to_string(),
            motivo: "stesso ambito".to_string(),
            ..Conflict::default()
        }];
        let decisione = AdmissionDecision::conflitto(conflitti);
        assert_eq!(decisione.esito, EsitoAmmissione::Conflitto);
        let json = serde_json::to_value(&decisione).unwrap();
        assert_eq!(json["esito"], "conflitto");
        assert_eq!(json["conflitti"][0]["session_id"], "s2");
    }
}
