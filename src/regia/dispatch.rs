//! Dispatch of approved regia actions, ported from the v1 Python actions.
//!
//! v1 (`regia_azioni.py`) launched omp sessions from the dashboard with a
//! global cap of two concurrent jobs, persisted only job metadata in sidecars
//! and never wrote a prompt into the operational history. This module keeps
//! that contract as pure logic plus one seam:
//!
//! - [`Azione`] is the typed action, parsed from the v1 names;
//! - [`pianifica`] turns one approved queue entry into a [`PianoDispatch`]
//!   (action, rendered prompt, optional model), or `None` when nothing may
//!   start (cap reached, entry not approved, no recognizable action);
//! - [`esegui`] walks the approval queue in order within [`CAP_AZIONI`],
//!   updates entry states and appends metadata-only history events;
//! - [`Avvia`] is the only effect, implemented by the daemon over the session
//!   backend (herdr for omp); tests inject a deterministic stub.
//!
//! The queue document lives in [`crate::regia::approvals`], whose fields are
//! private to that module. Entry states are therefore updated the same way the
//! daemon does it (`src/daemon/regia_tick.rs`): a serde round-trip of the
//! public document, never by touching another module's internals.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::regia::approvals::{
    ApprovalQueue, VoceCoda, STATO_APPROVATA, STATO_ERRORE, STATO_INVIATA,
};

/// Global cap on concurrent action sessions, matching v1 `MAX_JOBS`.
pub const CAP_AZIONI: usize = 2;

// ---------------------------------------------------------------------------
// Versioned prompt templates (source: v1 `regia_azioni.py`, `AZIONI`)
// ---------------------------------------------------------------------------

/// v1 `AZIONI["miglioramenti"]["testo"]`.
const TEMPLATE_MIGLIORAMENTI: &str = "Usa la skill regia-azioni, procedura `miglioramenti`, sulla change {change} nel progetto {progetto}. Non modificare file.";

/// v1 `AZIONI["bug"]["testo"]`.
const TEMPLATE_BUG: &str = "Usa la skill regia-azioni, procedura `bug`, sulla change {change} nel progetto {progetto}. Non modificare file.";

/// v1 `AZIONI["revisione"]["testo"]`.
const TEMPLATE_REVISIONE: &str = "Usa la skill regia-azioni, procedura `revisione`, sulla change {change} nel progetto {progetto}. Non modificare file.";

/// v1 `AZIONI["implementa"]["testo"]`, the action that may modify files.
const TEMPLATE_IMPLEMENTA: &str = "Usa la skill regia-azioni, procedura `implementa`, sulla change {change} nel progetto {progetto}.";

// ---------------------------------------------------------------------------
// Action
// ---------------------------------------------------------------------------

/// One dashboard action, named after the v1 `AZIONI` keys.
///
/// `bug` is shown as "cerca-bug" in v2 and `implementa` as "secondo agente";
/// both aliases deserialize to the same variant, so a v1 sidecar or a v2 form
/// value parses without conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Azione {
    /// Improvement hunt, read-only.
    #[serde(rename = "miglioramenti")]
    Miglioramenti,
    /// Bug hunt, read-only.
    #[serde(rename = "bug", alias = "cerca-bug")]
    CercaBug,
    /// Review, read-only.
    #[serde(rename = "revisione")]
    Revisione,
    /// Second agent that implements the next slice; the only one that may
    /// modify files and the only one that accepts a model.
    #[serde(rename = "implementa", alias = "secondo-agente")]
    SecondoAgente,
}

impl Azione {
    /// Every action, in v1 declaration order.
    pub const TUTTE: [Self; 4] = [
        Self::Miglioramenti,
        Self::CercaBug,
        Self::Revisione,
        Self::SecondoAgente,
    ];

    /// The v1 wire name (`AZIONI` key).
    pub fn nome(self) -> &'static str {
        match self {
            Self::Miglioramenti => "miglioramenti",
            Self::CercaBug => "bug",
            Self::Revisione => "revisione",
            Self::SecondoAgente => "implementa",
        }
    }

    /// The `regia-azioni` skill procedure used by the prompt.
    pub fn procedura(self) -> &'static str {
        self.nome()
    }

    /// Whether the action may modify files (v1 `AZIONI[...]["modifica"]`).
    pub fn modifica(self) -> bool {
        matches!(self, Self::SecondoAgente)
    }

    /// Whether the action accepts a model (v2 "secondo agente con modello").
    pub fn usa_modello(self) -> bool {
        matches!(self, Self::SecondoAgente)
    }

    /// Human title of the action, matching the v1 dashboard labels.
    pub fn titolo(self) -> &'static str {
        match self {
            Self::Miglioramenti => "Miglioramenti da fare",
            Self::CercaBug => "Trova bug",
            Self::Revisione => "Revisione",
            Self::SecondoAgente => "Implementa prossima fetta",
        }
    }

    /// The versioned prompt template.
    pub fn template(self) -> &'static str {
        match self {
            Self::Miglioramenti => TEMPLATE_MIGLIORAMENTI,
            Self::CercaBug => TEMPLATE_BUG,
            Self::Revisione => TEMPLATE_REVISIONE,
            Self::SecondoAgente => TEMPLATE_IMPLEMENTA,
        }
    }

    /// Parses the action of one queue entry.
    ///
    /// v1 queue entries carry no action field: the approved prompt text (or,
    /// failing that, the slice title) names the procedure. Unknown text is
    /// `None`, never a guess.
    pub fn da_voce(voce: &VoceCoda) -> Option<Self> {
        Self::da_testo(&voce.testo).or_else(|| Self::da_testo(&voce.titolo))
    }

    /// Parses an action from free text, matching v1 names and v2 aliases.
    pub fn da_testo(testo: &str) -> Option<Self> {
        let minuscolo = testo.to_ascii_lowercase();
        if minuscolo.contains("secondo agente") {
            return Some(Self::SecondoAgente);
        }
        minuscolo
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .find_map(Self::da_nome)
    }

    fn da_nome(nome: &str) -> Option<Self> {
        match nome {
            "miglioramenti" => Some(Self::Miglioramenti),
            "bug" | "cerca-bug" | "cerca_bug" => Some(Self::CercaBug),
            "revisione" => Some(Self::Revisione),
            "implementa" | "secondo-agente" | "secondo_agente" => Some(Self::SecondoAgente),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Context and plan
// ---------------------------------------------------------------------------

/// Maximum number of knowledge/memory references attached to one prompt.
pub const MAX_RIFERIMENTI_PROMPT: usize = 8;
/// Maximum length of a reference title inside the prompt block.
const TITOLO_RIFERIMENTO_MAX: usize = 80;

/// One central knowledge/memory reference attached to a dispatch prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiferimentoContesto {
    /// Stable id of the referenced document or memory.
    pub id: String,
    /// Document title.
    pub titolo: String,
    /// Source label: `knowledge` or `memoria`.
    pub fonte: String,
}

/// Per-entry dispatch context, keyed by queue entry id in
/// [`ContestoDispatch::per_voce`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContestoVoce {
    /// Display label for the `{change}` template slot; empty means the
    /// entry's change id (knowledge items pass their title here).
    pub etichetta: String,
    /// References found for this entry's project and subject.
    pub riferimenti: Vec<RiferimentoContesto>,
}

/// Everything one dispatch decision needs, injected by the caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContestoDispatch {
    /// Action sessions already running; the cap counts them.
    pub sessioni_attive: usize,
    /// OpenSpec change the prompt targets.
    pub change: String,
    /// Project owning the change.
    pub progetto: String,
    /// Model used by actions that accept one; empty means the omp default.
    pub modello_default: String,
    /// Per-entry context overrides, keyed by queue entry id.
    pub per_voce: BTreeMap<String, ContestoVoce>,
}

/// One dispatch ready to hand to the [`Avvia`] seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PianoDispatch {
    /// Typed action.
    pub azione: Azione,
    /// Rendered prompt.
    pub prompt: String,
    /// Model override, only for actions that accept one.
    pub modello: Option<String>,
    /// Stable key of the source queue entry (`sessione|change|fetta`).
    pub chiave: String,
}

/// Plans one queue entry, or decides that nothing may start.
///
/// Returns `Ok(None)` when the entry is not approved, when the global cap is
/// already reached, or when the entry names no known action. Templates are
/// rendered with the known placeholders only; an unknown one is an error.
pub fn pianifica(voce: &VoceCoda, contesto: &ContestoDispatch) -> Result<Option<PianoDispatch>> {
    if voce.stato != STATO_APPROVATA {
        return Ok(None);
    }
    if contesto.sessioni_attive >= CAP_AZIONI {
        return Ok(None);
    }
    let Some(azione) = Azione::da_voce(voce) else {
        return Ok(None);
    };
    let contesto_voce = contesto.per_voce.get(&voce.id);
    let soggetto = contesto_voce
        .map(|contesto_voce| contesto_voce.etichetta.as_str())
        .filter(|etichetta| !etichetta.trim().is_empty())
        .unwrap_or(contesto.change.as_str());
    let mut prompt = rendi(
        azione.template(),
        &[
            ("change", soggetto),
            ("progetto", contesto.progetto.as_str()),
        ],
    )?;
    let riferimenti: &[RiferimentoContesto] = contesto_voce
        .map(|contesto_voce| contesto_voce.riferimenti.as_slice())
        .unwrap_or(&[]);
    prompt.push_str(&blocco_contesto(riferimenti));
    let modello = if azione.usa_modello() && !contesto.modello_default.trim().is_empty() {
        Some(contesto.modello_default.trim().to_string())
    } else {
        None
    };
    Ok(Some(PianoDispatch {
        azione,
        prompt,
        modello,
        chiave: voce.id.clone(),
    }))
}

/// The knowledge/memory context block appended to every dispatched prompt:
/// the found references with their ids, or the explicit no-context line the
/// `regia-azioni` skill tells the agent to remedy by searching on its own.
fn blocco_contesto(riferimenti: &[RiferimentoContesto]) -> String {
    if riferimenti.is_empty() {
        return "\n\nContesto knowledge/memoria centrale: nessun riferimento trovato.".to_string();
    }
    let mut blocco = String::from("\n\nContesto knowledge/memoria centrale:");
    for riferimento in riferimenti.iter().take(MAX_RIFERIMENTI_PROMPT) {
        blocco.push_str(&format!(
            "\n- [{}] {} ({})",
            riferimento.id,
            tronca_riferimento(&riferimento.titolo),
            riferimento.fonte
        ));
    }
    blocco
}

/// Truncates a reference title at a char boundary for the prompt block.
fn tronca_riferimento(titolo: &str) -> String {
    if titolo.len() <= TITOLO_RIFERIMENTO_MAX {
        return titolo.to_string();
    }
    let mut fine = TITOLO_RIFERIMENTO_MAX;
    while fine > 0 && !titolo.is_char_boundary(fine) {
        fine -= 1;
    }
    format!("{}…", &titolo[..fine])
}

/// Renders the prompt of one action for `change` in `progetto`.
pub fn prompt_azione(azione: Azione, change: &str, progetto: &str) -> Result<String> {
    rendi(
        azione.template(),
        &[("change", change), ("progetto", progetto)],
    )
}

/// Renders `template`, substituting only the given placeholders.
fn rendi(template: &str, valori: &[(&str, &str)]) -> Result<String> {
    let mut reso = String::with_capacity(template.len());
    let mut resto = template;
    while let Some(aperta) = resto.find('{') {
        reso.push_str(&resto[..aperta]);
        let dopo = &resto[aperta + 1..];
        let Some(chiusa) = dopo.find('}') else {
            anyhow::bail!("placeholder non chiuso nel template: {}", &resto[aperta..]);
        };
        let chiave = &dopo[..chiusa];
        let valore = valori
            .iter()
            .find(|(nome, _)| *nome == chiave)
            .map(|(_, valore)| *valore)
            .with_context(|| format!("placeholder sconosciuto nel template: {{{chiave}}}"))?;
        reso.push_str(valore);
        resto = &dopo[chiusa + 1..];
    }
    reso.push_str(resto);
    Ok(reso)
}

// ---------------------------------------------------------------------------
// Launch seam
// ---------------------------------------------------------------------------

/// Outcome of one launch attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EsitoAvvio {
    /// The session was created.
    Avviata {
        /// Backend session id.
        sessione: String,
    },
    /// The launch failed; the message is for the report, never for history.
    Errore(String),
}

/// The single effect of a dispatch: create the session for one plan.
///
/// The daemon implements this over the herdr backend; tests inject a stub.
pub trait Avvia {
    /// Starts the session described by `piano`.
    fn avvia(&mut self, piano: &PianoDispatch) -> EsitoAvvio;
}

// ---------------------------------------------------------------------------
// Queue dispatch
// ---------------------------------------------------------------------------

/// What one [`esegui`] pass did, in queue order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// Voice ids started successfully.
    pub avviate: Vec<String>,
    /// Start failures: voice id and backend message.
    pub fallite: Vec<(String, String)>,
    /// Approved voice ids left in the queue because the cap was reached.
    pub saltate: Vec<String>,
    /// Backend session id by started voice id, for later outcome writeback.
    pub sessioni: BTreeMap<String, String>,
    /// Persistence error, if the queue document could not be updated.
    pub errore: Option<String>,
}

/// Dispatches the approved entries of `coda`, in order, within the cap.
///
/// Each started entry becomes `inviata` and each failed one `errore`, with a
/// `dispatch` history event carrying metadata only. Entries over the cap stay
/// `approvata` for a later pass. The context is per voice: `change` and
/// `progetto` are taken from the entry when it has them, and
/// `sessioni_attive` counts the context plus the starts of this pass.
pub fn esegui(
    coda: &mut ApprovalQueue,
    contesto: &ContestoDispatch,
    avvia: &mut dyn Avvia,
) -> DispatchReport {
    let mut report = DispatchReport::default();
    let mut aggiornate = coda.voci().to_vec();
    let mut esiti: Vec<(usize, &'static str)> = Vec::new();
    let mut liberi = CAP_AZIONI.saturating_sub(contesto.sessioni_attive);
    let mut partite = 0usize;

    for (indice, voce) in aggiornate.iter_mut().enumerate() {
        if voce.stato != STATO_APPROVATA {
            continue;
        }
        if liberi == 0 {
            report.saltate.push(voce.id.clone());
            continue;
        }
        let mut per_voce = contesto.clone();
        per_voce.sessioni_attive = contesto.sessioni_attive + partite;
        if !voce.change.is_empty() {
            per_voce.change = voce.change.clone();
        }
        if !voce.progetto.is_empty() {
            per_voce.progetto = voce.progetto.clone();
        }
        if !voce.modello.trim().is_empty() {
            per_voce.modello_default = voce.modello.clone();
        }
        let Ok(Some(piano)) = pianifica(voce, &per_voce) else {
            continue;
        };
        match avvia.avvia(&piano) {
            EsitoAvvio::Avviata { sessione } => {
                liberi -= 1;
                partite += 1;
                voce.stato = STATO_INVIATA.to_string();
                voce.tentativi = voce.tentativi.saturating_add(1);
                voce.ultimo_esito = "inviato".to_string();
                if !sessione.is_empty() {
                    report.sessioni.insert(voce.id.clone(), sessione);
                }
                report.avviate.push(voce.id.clone());
                esiti.push((indice, "inviato"));
            }
            EsitoAvvio::Errore(messaggio) => {
                voce.stato = STATO_ERRORE.to_string();
                voce.tentativi = voce.tentativi.saturating_add(1);
                voce.ultimo_esito = "errore".to_string();
                report.fallite.push((voce.id.clone(), messaggio));
                esiti.push((indice, "errore"));
            }
        }
    }

    if let Err(errore) = salva_voci(coda, &aggiornate) {
        report.errore = Some(errore.to_string());
        return report;
    }
    for (indice, esito) in esiti {
        let voce = &aggiornate[indice];
        coda.registra_evento(
            "dispatch",
            &voce.sessione,
            &voce.progetto,
            &voce.change,
            &voce.fetta,
            esito,
        );
    }
    report
}

/// Writes updated entries back into the queue document.
///
/// `ApprovalQueue` keeps `voci` private to the approvals module; the daemon
/// updates it through the public serde representation, and this does the same.
fn salva_voci(coda: &mut ApprovalQueue, voci: &[VoceCoda]) -> Result<()> {
    let mut documento =
        serde_json::to_value(&*coda).context("serializzazione coda approvazioni")?;
    documento["voci"] = serde_json::to_value(voci).context("serializzazione voci")?;
    *coda = serde_json::from_value(documento).context("coda approvazioni aggiornata non valida")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::approvals::EventoStoria;

    fn contesto(sessioni_attive: usize) -> ContestoDispatch {
        ContestoDispatch {
            sessioni_attive,
            change: "change".to_string(),
            progetto: "proj".to_string(),
            modello_default: String::new(),
            per_voce: BTreeMap::new(),
        }
    }

    fn voce_json(id: &str, testo: &str, stato: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "sessione": "s1",
            "progetto": "proj",
            "change": "change",
            "fetta": "1.1",
            "titolo": "titolo",
            "testo": testo,
            "stato": stato,
            "approvata_il": "2026-12-12T10:00:00+00:00",
            "tentativi": 0,
            "ultimo_esito": "",
        })
    }

    fn coda(voci: Vec<serde_json::Value>) -> ApprovalQueue {
        serde_json::from_value(serde_json::json!({
            "proposte": [],
            "voci": voci,
            "storia": [],
            "snapshot": {},
            "rifiutate": [],
        }))
        .expect("coda di prova")
    }

    fn voce(id: &str, testo: &str, stato: &str) -> VoceCoda {
        serde_json::from_value(voce_json(id, testo, stato)).expect("voce di prova")
    }

    struct StubAvvia {
        esito: EsitoAvvio,
        piani: Vec<PianoDispatch>,
    }

    impl StubAvvia {
        fn nuovo(esito: EsitoAvvio) -> Self {
            Self {
                esito,
                piani: Vec::new(),
            }
        }
    }

    impl Avvia for StubAvvia {
        fn avvia(&mut self, piano: &PianoDispatch) -> EsitoAvvio {
            self.piani.push(piano.clone());
            self.esito.clone()
        }
    }

    fn meta(evento: &EventoStoria) -> (String, String, String, String, String, String) {
        (
            evento.evento.clone(),
            evento.sessione.clone(),
            evento.progetto.clone(),
            evento.change.clone(),
            evento.fetta.clone(),
            evento.esito.clone(),
        )
    }

    #[test]
    fn azione_parsa_i_nomi_v1_e_gli_alias_v2() {
        for (nome, attesa) in [
            ("miglioramenti", Azione::Miglioramenti),
            ("bug", Azione::CercaBug),
            ("cerca-bug", Azione::CercaBug),
            ("revisione", Azione::Revisione),
            ("implementa", Azione::SecondoAgente),
            ("secondo-agente", Azione::SecondoAgente),
        ] {
            let azione: Azione = serde_json::from_value(serde_json::json!(nome)).expect(nome);
            assert_eq!(azione, attesa, "{nome}");
        }
        assert_eq!(
            Azione::da_testo("procedura `bug` sulla change x"),
            Some(Azione::CercaBug)
        );
        assert_eq!(Azione::da_testo("Trova bug"), Some(Azione::CercaBug));
        assert_eq!(
            Azione::da_testo("secondo agente su x"),
            Some(Azione::SecondoAgente)
        );
        assert_eq!(Azione::da_testo("nessuna procedura"), None);
    }

    #[test]
    fn pianifica_rispetta_il_cap() {
        let voce = voce(
            "s1|change|1.1",
            "procedura `miglioramenti`",
            STATO_APPROVATA,
        );
        assert!(pianifica(&voce, &contesto(1)).unwrap().is_some());
        assert!(pianifica(&voce, &contesto(CAP_AZIONI)).unwrap().is_none());
    }

    #[test]
    fn pianifica_richiede_approvazione() {
        for stato in ["inviata", "errore", "scaduta"] {
            let voce = voce("s1|change|1.1", "procedura `revisione`", stato);
            assert!(pianifica(&voce, &contesto(0)).unwrap().is_none(), "{stato}");
        }
    }

    #[test]
    fn pianifica_rende_i_quattro_template() {
        let casi = [
            ("miglioramenti", TEMPLATE_MIGLIORAMENTI),
            ("bug", TEMPLATE_BUG),
            ("revisione", TEMPLATE_REVISIONE),
            ("implementa", TEMPLATE_IMPLEMENTA),
        ];
        for (procedura, atteso) in casi {
            let voce = voce(
                "s1|change|1.1",
                &format!("procedura `{procedura}`"),
                STATO_APPROVATA,
            );
            let piano = pianifica(&voce, &contesto(0)).unwrap().expect("piano");
            let atteso = atteso
                .replace("{change}", "change")
                .replace("{progetto}", "proj");
            let atteso = format!(
                "{atteso}\n\nContesto knowledge/memoria centrale: nessun riferimento trovato."
            );
            assert_eq!(piano.prompt, atteso, "{procedura}");
            assert_eq!(piano.chiave, "s1|change|1.1");
        }
    }

    #[test]
    fn pianifica_allega_i_riferimenti_e_usa_etichetta() {
        let voce = voce("s1|uuid|1.1", "procedura `revisione`", STATO_APPROVATA);
        let mut ctx = contesto(0);
        ctx.per_voce.insert(
            voce.id.clone(),
            ContestoVoce {
                etichetta: "Open".to_string(),
                riferimenti: vec![
                    RiferimentoContesto {
                        id: "uuid-item".to_string(),
                        titolo: "Open".to_string(),
                        fonte: "knowledge".to_string(),
                    },
                    RiferimentoContesto {
                        id: "27076".to_string(),
                        titolo: "Regia v2 archiviata".to_string(),
                        fonte: "memoria".to_string(),
                    },
                ],
            },
        );
        let piano = pianifica(&voce, &ctx).unwrap().expect("piano");
        assert!(
            piano.prompt.contains("sulla change Open nel progetto proj"),
            "{}",
            piano.prompt
        );
        assert!(
            piano.prompt.contains("- [uuid-item] Open (knowledge)"),
            "{}",
            piano.prompt
        );
        assert!(
            piano
                .prompt
                .contains("- [27076] Regia v2 archiviata (memoria)"),
            "{}",
            piano.prompt
        );
    }

    #[test]
    fn pianifica_usa_il_modello_solo_per_il_secondo_agente() {
        let mut ctx = contesto(0);
        ctx.modello_default = " opus ".to_string();
        let miglioramenti = voce("a", "procedura `miglioramenti`", STATO_APPROVATA);
        let secondo = voce("b", "procedura `implementa`", STATO_APPROVATA);
        assert_eq!(
            pianifica(&miglioramenti, &ctx).unwrap().unwrap().modello,
            None
        );
        assert_eq!(
            pianifica(&secondo, &ctx).unwrap().unwrap().modello,
            Some("opus".to_string())
        );
    }

    #[test]
    fn pianifica_rifiuta_placeholder_sconosciuti() {
        let errore = rendi("{sconosciuto}", &[("change", "c")]).unwrap_err();
        assert!(errore.to_string().contains("sconosciuto"));
    }

    #[test]
    fn esegui_rispetta_cap_e_ordine() {
        let mut coda = coda(vec![
            voce_json("a", "procedura `miglioramenti`", STATO_APPROVATA),
            voce_json("b", "procedura `bug`", STATO_APPROVATA),
            voce_json("c", "procedura `revisione`", STATO_APPROVATA),
        ]);
        let mut stub = StubAvvia::nuovo(EsitoAvvio::Avviata {
            sessione: "sess".to_string(),
        });
        let report = esegui(&mut coda, &contesto(1), &mut stub);
        assert_eq!(report.avviate, vec!["a".to_string()]);
        assert_eq!(report.saltate, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(stub.piani.len(), 1);
        let stati: Vec<&str> = coda.voci().iter().map(|v| v.stato.as_str()).collect();
        assert_eq!(stati, vec!["inviata", "approvata", "approvata"]);
        assert_eq!(coda.voci()[0].tentativi, 1);
        assert_eq!(coda.voci()[0].ultimo_esito, "inviato");
    }

    #[test]
    fn esegui_senza_approvazione_non_avvia() {
        let mut coda = coda(vec![voce_json("a", "procedura `revisione`", STATO_INVIATA)]);
        let mut stub = StubAvvia::nuovo(EsitoAvvio::Errore("non chiamato".to_string()));
        let report = esegui(&mut coda, &contesto(0), &mut stub);
        assert!(report.avviate.is_empty());
        assert!(report.fallite.is_empty());
        assert!(stub.piani.is_empty());
    }

    #[test]
    fn esegui_errore_avvio_mette_stato_errore() {
        let mut coda = coda(vec![voce_json(
            "a",
            "procedura `implementa`",
            STATO_APPROVATA,
        )]);
        let mut stub = StubAvvia::nuovo(EsitoAvvio::Errore("herdr giù".to_string()));
        let report = esegui(&mut coda, &contesto(0), &mut stub);
        assert_eq!(
            report.fallite,
            vec![("a".to_string(), "herdr giù".to_string())]
        );
        assert_eq!(coda.voci()[0].stato, STATO_ERRORE);
        assert_eq!(coda.voci()[0].tentativi, 1);
        assert_eq!(coda.voci()[0].ultimo_esito, "errore");
        assert_eq!(coda.storia()[0].esito, "errore");
    }

    #[test]
    fn storia_solo_metadati() {
        let mut coda = coda(vec![voce_json(
            "s1|change|1.1",
            "procedura `miglioramenti`",
            STATO_APPROVATA,
        )]);
        let mut stub = StubAvvia::nuovo(EsitoAvvio::Avviata {
            sessione: "sess".to_string(),
        });
        esegui(&mut coda, &contesto(0), &mut stub);
        let storia = coda.storia();
        assert_eq!(storia.len(), 1);
        assert_eq!(
            meta(&storia[0]),
            (
                "dispatch".to_string(),
                "s1".to_string(),
                "proj".to_string(),
                "change".to_string(),
                "1.1".to_string(),
                "inviato".to_string(),
            )
        );
        let serializzata = serde_json::to_string(storia).expect("storia");
        assert!(!serializzata.contains("regia-azioni"));
        assert!(!serializzata.contains("procedura"));
    }

    #[test]
    fn esegui_e_deterministico() {
        let originale = coda(vec![
            voce_json("a", "procedura `miglioramenti`", STATO_APPROVATA),
            voce_json("b", "procedura `implementa`", STATO_APPROVATA),
        ]);
        let mut prima = originale.clone();
        let mut dopo = originale;
        let mut stub_prima = StubAvvia::nuovo(EsitoAvvio::Avviata {
            sessione: "sess".to_string(),
        });
        let mut stub_dopo = StubAvvia::nuovo(EsitoAvvio::Avviata {
            sessione: "sess".to_string(),
        });
        let report_prima = esegui(&mut prima, &contesto(0), &mut stub_prima);
        let report_dopo = esegui(&mut dopo, &contesto(0), &mut stub_dopo);
        assert_eq!(report_prima, report_dopo);
        assert_eq!(stub_prima.piani, stub_dopo.piani);
        assert_eq!(prima.voci(), dopo.voci());
        let meta_prima: Vec<_> = prima.storia().iter().map(meta).collect();
        let meta_dopo: Vec<_> = dopo.storia().iter().map(meta).collect();
        assert_eq!(meta_prima, meta_dopo);
    }
}
