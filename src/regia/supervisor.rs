//! The supervisor tick of regia v2, ported from the v1 Python loop.
//!
//! One tick reconciles the live sessions with the remembered ones, refreshes
//! the map snapshot, proposes work for free sessions, reports sessions stuck
//! on an open change once per episode, and drains the approved queue with
//! retry and a thirty minute expiry.
//!
//! The tick is pure: the clock is an input, and the only effect is the
//! [`Invio`] seam that sends one approved prompt. Passing `None` gives the
//! read-only tick used to compare v2 against v1: it proposes but never sends
//! and never mutates the queue. Nothing here touches the filesystem, the
//! network or a session; persistence lives in the approvals module, which
//! owns the durable document. The types here are the typed, clock-injected
//! view of that document, and the daemon maps between the two.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::regia::registry::{impatto, NaiveDate, Registry, Stato};

/// Minutes an idle session may stay idle before it is reported once.
pub const FERMA_SOGLIA_MINUTI: i64 = 120;

/// Minutes an approved queue entry may wait before it expires.
pub const CODA_SCADENZA_MINUTI: i64 = 30;

/// Seconds in a minute.
const SECONDI_PER_MINUTO: i64 = 60;

/// Seconds in a day.
const SECONDI_PER_GIORNO: i64 = 86_400;

// ---------------------------------------------------------------------------
// Injected clock
// ---------------------------------------------------------------------------

/// A UTC instant, as seconds since the Unix epoch.
///
/// The fork's root manifest has no date dependency, so this small type covers
/// what the tick needs from `chrono::DateTime<Utc>`: ISO-8601 parsing (the v1
/// state stores `isoformat()` strings), ISO-8601 rendering, ordering and whole
/// second differences. It serializes as the same ISO string v1 wrote, so a
/// migrated `supervisore.json` deserializes without a conversion step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Istante(i64);

impl Istante {
    /// Builds an instant from seconds since the Unix epoch.
    pub const fn from_epoch_seconds(seconds: i64) -> Self {
        Self(seconds)
    }

    /// Seconds since the Unix epoch.
    pub const fn epoch_seconds(self) -> i64 {
        self.0
    }

    /// Parses an ISO-8601 date-time, with `T` or a space separator, optional
    /// fractional seconds and an optional `Z` or numeric UTC offset.
    pub fn from_iso(text: &str) -> Option<Self> {
        let text = text.trim();
        let (date_part, rest) = text.split_once(['T', ' '])?;
        let date = NaiveDate::parse(date_part)?;
        let (time_part, offset) = split_offset(rest)?;
        let mut fields = time_part.split(':');
        let ora: i64 = fields.next()?.parse().ok()?;
        let minuto: i64 = fields.next()?.parse().ok()?;
        let secondi_testo = fields.next().unwrap_or("0");
        let secondi: i64 = secondi_testo
            .split_once('.')
            .map_or(secondi_testo, |(interi, _)| interi)
            .parse()
            .ok()?;
        if fields.next().is_some() || ora > 23 || minuto > 59 || secondi > 59 {
            return None;
        }
        Some(Self(
            date.to_ordinal() * SECONDI_PER_GIORNO + ora * 3_600 + minuto * 60 + secondi - offset,
        ))
    }

    /// Renders the instant the way v1 wrote it: `YYYY-MM-DDTHH:MM:SS+00:00`.
    pub fn to_iso(self) -> String {
        let giorni = self.0.div_euclid(SECONDI_PER_GIORNO);
        let resto = self.0.rem_euclid(SECONDI_PER_GIORNO);
        let data = NaiveDate::from_ordinal(giorni);
        format!(
            "{data}T{:02}:{:02}:{:02}+00:00",
            resto / 3_600,
            (resto % 3_600) / 60,
            resto % 60
        )
    }

    /// Whole seconds from `earlier` to `self`; negative when `self` is older.
    pub fn seconds_since(self, earlier: Self) -> i64 {
        self.0 - earlier.0
    }
}

impl fmt::Display for Istante {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_iso())
    }
}

impl Serialize for Istante {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_iso())
    }
}

impl<'de> Deserialize<'de> for Istante {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_iso(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("istante ISO non valido: {text}")))
    }
}

/// Splits a time part from its trailing UTC offset, returning both.
fn split_offset(rest: &str) -> Option<(&str, i64)> {
    if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        return Some((time, 0));
    }
    let Some(sign_at) = rest.rfind(['+', '-']) else {
        return Some((rest, 0));
    };
    let (time, offset) = rest.split_at(sign_at);
    let (segno, body) = offset.split_at(1);
    let (ora, minuto) = body.split_once(':')?;
    if ora.len() != 2 || minuto.len() != 2 {
        return None;
    }
    let ora: i64 = ora.parse().ok()?;
    let minuto: i64 = minuto.parse().ok()?;
    if ora > 23 || minuto > 59 {
        return None;
    }
    let offset = ora * 3_600 + minuto * 60;
    let offset = if segno == "-" { -offset } else { offset };
    Some((time, offset))
}

// ---------------------------------------------------------------------------
// Normalized inputs
// ---------------------------------------------------------------------------

/// Normalized state of one live session, as the session backend reports it.
///
/// The v1 wire strings are kept: `idle`, `working`, `blocked`, `done`, `live`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatoSessione {
    /// Ready for a new prompt.
    Idle,
    /// Running a prompt.
    Working,
    /// Waiting for the person to answer.
    Blocked,
    /// Finished its work.
    Done,
    /// Attached but not running an agent turn.
    Live,
    /// Not reported by the backend.
    #[default]
    Unknown,
}

impl StatoSessione {
    /// The v1 wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Live => "live",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the session can accept a prompt right now.
    pub fn is_disponibile(self) -> bool {
        matches!(self, Self::Idle | Self::Live)
    }
}

/// One live session offered to the tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sessione {
    /// Session id, unique in the backend.
    pub id: String,
    /// Normalized state.
    pub stato: StatoSessione,
    /// Working directory of the agent.
    pub cwd: String,
    /// Human label shown in the UI; a change id here breaks map ambiguity.
    pub nome: String,
}

/// Lifecycle state of one approved queue entry, with the v1 wire strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatoVoceCoda {
    /// Approved and waiting for a free session.
    Approvata,
    /// Sent to its session.
    Inviata,
    /// Waited more than [`CODA_SCADENZA_MINUTI`] minutes.
    Scaduta,
    /// The send failed.
    Errore,
}

impl StatoVoceCoda {
    /// The v1 wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approvata => "approvata",
            Self::Inviata => "inviata",
            Self::Scaduta => "scaduta",
            Self::Errore => "errore",
        }
    }
}

/// One approved queue entry, as the daemon persists it.
///
/// This is the pure view the tick needs; the approvals state owns the durable
/// document and maps its entries to this type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoceCoda {
    /// Proposal id, `sessione|change|fetta`.
    pub id: String,
    /// Target session id.
    pub sessione: String,
    /// Project name.
    #[serde(default)]
    pub progetto: String,
    /// Change id.
    #[serde(default)]
    pub change: String,
    /// Slice number.
    pub fetta: String,
    /// Slice title.
    #[serde(default)]
    pub titolo: String,
    /// Prompt body, without the `Fetta <n>:` prefix.
    pub testo: String,
    /// Queue state.
    pub stato: StatoVoceCoda,
    /// When the person approved it; the expiry clock starts here.
    #[serde(default)]
    pub approvata_il: Option<Istante>,
    /// Send attempts so far.
    #[serde(default)]
    pub tentativi: u32,
    /// Outcome of the last send attempt.
    #[serde(default)]
    pub ultimo_esito: String,
}

impl VoceCoda {
    /// The queue key shared by a proposal and its approved entry.
    pub fn chiave(&self) -> String {
        chiave_proposta(&self.sessione, &self.change, &self.fetta)
    }
}

/// What one dispatch attempt returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EsitoInvio {
    /// The prompt reached the session.
    Inviato,
    /// The send failed; the entry moves to [`StatoVoceCoda::Errore`].
    Errore,
}

impl EsitoInvio {
    /// The wire string stored in `ultimo_esito`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inviato => "inviato",
            Self::Errore => "errore",
        }
    }
}

/// The single effect the tick asks for: send one approved prompt.
///
/// The daemon implements this over the session backend; tests inject a
/// deterministic stub. The tick never performs the I/O itself.
pub trait Invio {
    /// Sends `voce` to its session and reports the outcome.
    ///
    /// Implementations re-check the live session state before sending: the
    /// tick decided on a snapshot, and a session may have become busy since.
    fn invia(&mut self, voce: &VoceCoda) -> EsitoInvio;
}

/// What the daemon remembered about one session between ticks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessioneRicordata {
    /// Last observed state.
    pub stato: StatoSessione,
    /// Last observed working directory.
    #[serde(default)]
    pub cwd: String,
    /// Last observed label.
    #[serde(default)]
    pub nome: String,
    /// When the current state began.
    #[serde(default)]
    pub da: Option<Istante>,
    /// Whether the stuck episode was already reported.
    #[serde(default)]
    pub ferma_segnalata: bool,
}

/// One session of a map snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSessione {
    /// Session id.
    pub id: String,
    /// State at snapshot time.
    pub stato: StatoSessione,
}

/// The sessions attributed to one change in the map snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPiano {
    /// Attributed sessions, sorted by id.
    pub sessioni: Vec<SnapshotSessione>,
    /// When the snapshot was taken.
    pub aggiornato: Istante,
}

/// The whole supervisor state the tick reads and updates.
///
/// Field names and shapes mirror the v1 `supervisore.json`, so a migrated
/// file loads directly; the approvals state owns reading and writing it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatoTick {
    /// Remembered sessions, by id.
    #[serde(default)]
    pub sessioni: BTreeMap<String, SessioneRicordata>,
    /// Map snapshot, keyed by `progetto/change`.
    #[serde(default)]
    pub snapshot: BTreeMap<String, SnapshotPiano>,
    /// Proposals currently shown to the person.
    #[serde(default)]
    pub proposte: Vec<Proposta>,
    /// Approved and sent queue entries.
    #[serde(default)]
    pub coda: Vec<VoceCoda>,
    /// Proposal ids the person rejected.
    #[serde(default)]
    pub rifiutate: BTreeSet<String>,
}

/// One tick input, clock included.
#[derive(Debug, Clone, Copy)]
pub struct InputTick<'a> {
    /// OpenSpec registry snapshot.
    pub registro: &'a Registry,
    /// Live sessions, complete when `completo` is true.
    pub sessioni: &'a [Sessione],
    /// Remembered state.
    pub stato: &'a StatoTick,
    /// Current instant.
    pub ora: Istante,
    /// Whether the session inventory is complete; an incomplete one changes
    /// nothing, exactly like the v1 early return.
    pub completo: bool,
}

// ---------------------------------------------------------------------------
// Outputs
// ---------------------------------------------------------------------------

/// One observed session state change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transizione {
    /// Session id.
    pub sessione: String,
    /// Previous state; absent for a session seen for the first time.
    pub da: Option<StatoSessione>,
    /// New state.
    pub a: StatoSessione,
}

/// A ready slice proposed on a free session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposta {
    /// `sessione|change|fetta`.
    pub id: String,
    /// Free session it targets.
    pub sessione: String,
    /// Project name.
    pub progetto: String,
    /// Change id.
    pub change: String,
    /// Slice number.
    pub fetta: String,
    /// Slice title.
    pub titolo: String,
    /// Low-severity collisions of the change.
    pub collisioni_basse: usize,
    /// High-severity collisions of the change.
    pub collisioni_alte: usize,
}

/// An idle session reported for staying idle on an open change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segnalazione {
    /// Session id.
    pub sessione: String,
    /// Working directory.
    pub cwd: String,
    /// Notification text, channel chosen by the caller.
    pub messaggio: String,
}

/// One dispatch decided by the tick and performed through [`Invio`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AzioneEseguita {
    /// Queue entry id.
    pub voce: String,
    /// Target session.
    pub sessione: String,
    /// Project name.
    pub progetto: String,
    /// Change id.
    pub change: String,
    /// Slice number.
    pub fetta: String,
    /// Send outcome.
    pub esito: EsitoInvio,
}

/// One operational history event: metadata only, never a prompt text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventoStoria {
    /// When it happened.
    pub quando: Istante,
    /// Event kind: `sessione_ferma`, `scadenza`, `dispatch`.
    pub evento: String,
    /// Session id.
    #[serde(default)]
    pub sessione: String,
    /// Project name.
    #[serde(default)]
    pub progetto: String,
    /// Change id.
    #[serde(default)]
    pub change: String,
    /// Slice number.
    #[serde(default)]
    pub fetta: String,
    /// Outcome or channel.
    #[serde(default)]
    pub esito: String,
}

impl EventoStoria {
    fn from_voce(quando: Istante, evento: &str, voce: &VoceCoda, esito: &str) -> Self {
        Self {
            quando,
            evento: evento.to_string(),
            sessione: voce.sessione.clone(),
            progetto: voce.progetto.clone(),
            change: voce.change.clone(),
            fetta: voce.fetta.clone(),
            esito: esito.to_string(),
        }
    }
}

/// Everything one tick produced, and the state to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsitoTick {
    /// Whether the session inventory was complete.
    pub completo: bool,
    /// Observed state changes.
    pub transizioni: Vec<Transizione>,
    /// Proposals for this round; they replace the previous ones.
    pub proposte: Vec<Proposta>,
    /// Stuck sessions reported in this round.
    pub segnalazioni: Vec<Segnalazione>,
    /// Dispatch attempts decided in this round.
    pub azioni: Vec<AzioneEseguita>,
    /// Queue entry ids sent successfully.
    pub inviate: Vec<String>,
    /// Queue entry ids that expired.
    pub scadute: Vec<String>,
    /// Queue entry ids whose send failed.
    pub fallite: Vec<String>,
    /// New history events, oldest first.
    pub storia: Vec<EventoStoria>,
    /// Remembered sessions after the tick.
    pub sessioni: BTreeMap<String, SessioneRicordata>,
    /// Map snapshot after the tick.
    pub snapshot: BTreeMap<String, SnapshotPiano>,
    /// Queue after the tick.
    pub coda: Vec<VoceCoda>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The queue key shared by a proposal and its approved entry.
pub fn chiave_proposta(sessione: &str, change: &str, fetta: &str) -> String {
    format!("{sessione}|{change}|{fetta}")
}

/// The prompt sent for one slice, matching v1.
pub fn compone_prompt(fetta: &str, testo: &str) -> String {
    format!("Fetta {fetta}: {}", testo.trim())
}

/// Trims trailing path separators.
fn normalizza(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

/// Whether `cwd` is `progetto` or below it; empty roots never match.
fn in_progetto(cwd: &str, progetto: &str) -> bool {
    let root = normalizza(progetto);
    if root.is_empty() {
        return false;
    }
    let cwd = normalizza(cwd);
    cwd == root
        || cwd
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
}

/// Refreshes the map snapshot from the live sessions, as v1 `mappa` did.
fn aggiorna_snapshot(
    registro: &Registry,
    sessioni: &[Sessione],
    ora: Istante,
    snapshot: &mut BTreeMap<String, SnapshotPiano>,
) {
    for voce in &registro.voci {
        let mut candidates: Vec<&Sessione> = sessioni
            .iter()
            .filter(|sessione| in_progetto(&sessione.cwd, &voce.progetto_path))
            .collect();
        candidates.sort_by(|a, b| a.id.cmp(&b.id));
        if candidates.is_empty() {
            continue;
        }
        let needle = voce.id.to_lowercase();
        let named: Vec<&Sessione> = candidates
            .iter()
            .copied()
            .filter(|sessione| {
                format!("{} {}", sessione.nome, sessione.id)
                    .to_lowercase()
                    .contains(&needle)
            })
            .collect();
        let used = if named.is_empty() { candidates } else { named };
        snapshot.insert(
            format!("{}/{}", voce.progetto, voce.id),
            SnapshotPiano {
                sessioni: used
                    .into_iter()
                    .map(|sessione| SnapshotSessione {
                        id: sessione.id.clone(),
                        stato: sessione.stato,
                    })
                    .collect(),
                aggiornato: ora,
            },
        );
    }
}

/// Ready slices for free sessions, from the registry and the queue.
fn proponi(
    registro: &Registry,
    sessioni: &BTreeMap<String, &Sessione>,
    coda: &[VoceCoda],
    rifiutate: &BTreeSet<String>,
) -> Vec<Proposta> {
    let occupati: BTreeSet<&str> = sessioni
        .values()
        .filter(|sessione| sessione.stato == StatoSessione::Working)
        .map(|sessione| sessione.cwd.as_str())
        .collect();
    // The v1 dispatch log is the queue itself in v2: every prompt passes
    // through an approval, so an entry already sent to a working session is
    // exactly what `in_flight` meant.
    let in_flight: BTreeSet<(&str, &str)> = coda
        .iter()
        .filter(|voce| voce.stato == StatoVoceCoda::Inviata)
        .filter(|voce| {
            sessioni
                .get(&voce.sessione)
                .is_some_and(|sessione| sessione.stato == StatoSessione::Working)
        })
        .map(|voce| (voce.change.as_str(), voce.fetta.as_str()))
        .collect();
    let chiavi_coda: BTreeSet<String> = coda
        .iter()
        .filter(|voce| {
            matches!(
                voce.stato,
                StatoVoceCoda::Approvata | StatoVoceCoda::Inviata
            )
        })
        .map(VoceCoda::chiave)
        .collect();
    let mut proposte = Vec::new();
    for voce in &registro.voci {
        if occupati.contains(voce.progetto_path.as_str()) && voce.stato == Stato::InCorso {
            continue;
        }
        for fetta in &voce.fette {
            if fetta.fatta || voce.fette_bloccate.contains(&fetta.n) {
                continue;
            }
            if in_flight.contains(&(voce.id.as_str(), fetta.n.as_str())) {
                continue;
            }
            let report = impatto(registro, &voce.id, "");
            let collisioni_alte = report.alte.unwrap_or(0);
            let collisioni_basse = report.basse.unwrap_or(0);
            if normalizza(&voce.progetto_path).is_empty() {
                break;
            }
            let Some(sessione) = sessioni.values().find(|sessione| {
                sessione.stato.is_disponibile() && in_progetto(&sessione.cwd, &voce.progetto_path)
            }) else {
                break;
            };
            let id = chiave_proposta(&sessione.id, &voce.id, &fetta.n);
            if chiavi_coda.contains(&id) || rifiutate.contains(&id) {
                break;
            }
            proposte.push(Proposta {
                id,
                sessione: sessione.id.clone(),
                progetto: voce.progetto.clone(),
                change: voce.id.clone(),
                fetta: fetta.n.clone(),
                titolo: fetta.titolo.clone(),
                collisioni_basse,
                collisioni_alte,
            });
            break;
        }
    }
    proposte.sort_by(|a, b| a.id.cmp(&b.id));
    proposte
}

// ---------------------------------------------------------------------------
// Tick
// ---------------------------------------------------------------------------

/// Runs one supervision round.
///
/// `invio` is the only effect: `None` is the read-only tick, which proposes
/// and reports but neither sends nor mutates the queue. The result is
/// deterministic for the same input and the same dispatch outcomes.
pub fn tick(input: &InputTick<'_>, mut invio: Option<&mut dyn Invio>) -> EsitoTick {
    let ora = input.ora;
    let mut ricordate = input.stato.sessioni.clone();
    let mut snapshot = input.stato.snapshot.clone();
    let mut coda = input.stato.coda.clone();
    let mut storia = Vec::new();

    if !input.completo {
        return EsitoTick {
            completo: false,
            transizioni: Vec::new(),
            proposte: Vec::new(),
            segnalazioni: Vec::new(),
            azioni: Vec::new(),
            inviate: Vec::new(),
            scadute: Vec::new(),
            fallite: Vec::new(),
            storia,
            sessioni: ricordate,
            snapshot,
            coda,
        };
    }

    let live: BTreeMap<String, &Sessione> = input
        .sessioni
        .iter()
        .map(|sessione| (sessione.id.clone(), sessione))
        .collect();

    // Reconcile remembered sessions with the live ones.
    let mut transizioni = Vec::new();
    for (id, sessione) in &live {
        match ricordate.get(id).map(|prev| prev.stato) {
            Some(stato) if stato == sessione.stato => {
                if let Some(entry) = ricordate.get_mut(id) {
                    entry.cwd = sessione.cwd.clone();
                    entry.nome = sessione.nome.clone();
                }
            }
            prev => {
                transizioni.push(Transizione {
                    sessione: id.clone(),
                    da: prev,
                    a: sessione.stato,
                });
                ricordate.insert(
                    id.clone(),
                    SessioneRicordata {
                        stato: sessione.stato,
                        cwd: sessione.cwd.clone(),
                        nome: sessione.nome.clone(),
                        da: Some(ora),
                        ferma_segnalata: false,
                    },
                );
            }
        }
    }

    aggiorna_snapshot(input.registro, input.sessioni, ora, &mut snapshot);
    let proposte = proponi(input.registro, &live, &coda, &input.stato.rifiutate);

    // Report a session stuck on an open change once per idle episode.
    let mut segnalazioni = Vec::new();
    for id in ricordate.keys().cloned().collect::<Vec<_>>() {
        let Some(info) = ricordate.get(&id) else {
            continue;
        };
        if info.stato != StatoSessione::Idle || info.ferma_segnalata {
            continue;
        }
        let Some(da) = info.da else {
            continue;
        };
        if ora.seconds_since(da) < FERMA_SOGLIA_MINUTI * SECONDI_PER_MINUTO {
            continue;
        }
        let aperte =
            input.registro.voci.iter().any(|voce| {
                voce.stato != Stato::Fatto && in_progetto(&info.cwd, &voce.progetto_path)
            });
        if !aperte {
            continue;
        }
        let cwd = info.cwd.clone();
        if let Some(entry) = ricordate.get_mut(&id) {
            entry.ferma_segnalata = true;
        }
        segnalazioni.push(Segnalazione {
            sessione: id.clone(),
            cwd: cwd.clone(),
            messaggio: format!("Sessione {id} ferma in {cwd}"),
        });
        storia.push(EventoStoria {
            quando: ora,
            evento: "sessione_ferma".to_string(),
            sessione: id,
            progetto: String::new(),
            change: String::new(),
            fetta: String::new(),
            esito: "segnalata".to_string(),
        });
    }

    // Drain the approved queue: expire, retry on a busy session, send on a
    // free one.
    let mut azioni = Vec::new();
    let mut inviate = Vec::new();
    let mut scadute = Vec::new();
    let mut fallite = Vec::new();
    for voce in &mut coda {
        if voce.stato != StatoVoceCoda::Approvata {
            continue;
        }
        if let Some(approvata) = voce.approvata_il {
            if ora.seconds_since(approvata) > CODA_SCADENZA_MINUTI * SECONDI_PER_MINUTO {
                voce.stato = StatoVoceCoda::Scaduta;
                scadute.push(voce.id.clone());
                storia.push(EventoStoria::from_voce(ora, "scadenza", voce, "scaduta"));
                continue;
            }
        }
        let libera = live
            .get(&voce.sessione)
            .is_some_and(|sessione| sessione.stato.is_disponibile());
        if !libera {
            if invio.is_some() {
                voce.tentativi += 1;
            }
            continue;
        }
        let Some(dispatcher) = invio.as_deref_mut() else {
            continue;
        };
        voce.tentativi += 1;
        let esito = dispatcher.invia(voce);
        voce.ultimo_esito = esito.as_str().to_string();
        azioni.push(AzioneEseguita {
            voce: voce.id.clone(),
            sessione: voce.sessione.clone(),
            progetto: voce.progetto.clone(),
            change: voce.change.clone(),
            fetta: voce.fetta.clone(),
            esito,
        });
        match esito {
            EsitoInvio::Inviato => {
                voce.stato = StatoVoceCoda::Inviata;
                inviate.push(voce.id.clone());
                storia.push(EventoStoria::from_voce(ora, "dispatch", voce, "inviato"));
            }
            EsitoInvio::Errore => {
                voce.stato = StatoVoceCoda::Errore;
                fallite.push(voce.id.clone());
                storia.push(EventoStoria::from_voce(ora, "dispatch", voce, "errore"));
            }
        }
    }

    EsitoTick {
        completo: true,
        transizioni,
        proposte,
        segnalazioni,
        azioni,
        inviate,
        scadute,
        fallite,
        storia,
        sessioni: ricordate,
        snapshot,
        coda,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::registry::{Fetta as FettaRegistro, Registry, Voce, SCHEMA};

    const ROOT: &str = "/home/persona/sviluppo/progetto";

    fn voce(id: &str, stato: Stato, fette: &[(&str, &str, bool)], file: &[&str]) -> Voce {
        Voce {
            id: id.to_string(),
            progetto: "progetto".to_string(),
            progetto_path: ROOT.to_string(),
            change_path: format!("{ROOT}/openspec/changes/{id}"),
            stato,
            tasks_totali: fette.len(),
            tasks_fatte: fette.iter().filter(|(_, _, fatta)| *fatta).count(),
            fette: fette
                .iter()
                .map(|(n, titolo, fatta)| FettaRegistro {
                    n: (*n).to_string(),
                    titolo: (*titolo).to_string(),
                    fatta: *fatta,
                })
                .collect(),
            fette_bloccate: Vec::new(),
            file: file.iter().map(|file| (*file).to_string()).collect(),
            capacita: Vec::new(),
            decisioni_aperte: Vec::new(),
        }
    }

    fn registro(voci: Vec<Voce>) -> Registry {
        Registry {
            schema: SCHEMA,
            voci,
        }
    }

    fn sessione(id: &str, stato: StatoSessione, cwd: &str) -> Sessione {
        Sessione {
            id: id.to_string(),
            stato,
            cwd: cwd.to_string(),
            nome: String::new(),
        }
    }

    fn ora() -> Istante {
        Istante::from_iso("2026-12-12T10:00:00+00:00").expect("valid instant")
    }

    fn minuti(istante: Istante, minuti: i64) -> Istante {
        Istante::from_epoch_seconds(istante.epoch_seconds() - minuti * SECONDI_PER_MINUTO)
    }

    fn voce_coda(
        id: &str,
        sessione: &str,
        change: &str,
        fetta: &str,
        approvata_il: Option<Istante>,
    ) -> VoceCoda {
        VoceCoda {
            id: id.to_string(),
            sessione: sessione.to_string(),
            progetto: "progetto".to_string(),
            change: change.to_string(),
            fetta: fetta.to_string(),
            titolo: "fetta".to_string(),
            testo: "procedi".to_string(),
            stato: StatoVoceCoda::Approvata,
            approvata_il,
            tentativi: 0,
            ultimo_esito: String::new(),
        }
    }

    fn input<'a>(
        registro: &'a Registry,
        sessioni: &'a [Sessione],
        stato: &'a StatoTick,
        ora: Istante,
    ) -> InputTick<'a> {
        InputTick {
            registro,
            sessioni,
            stato,
            ora,
            completo: true,
        }
    }

    struct StubInvio {
        esito: EsitoInvio,
        voci: Vec<String>,
    }

    impl StubInvio {
        fn new(esito: EsitoInvio) -> Self {
            Self {
                esito,
                voci: Vec::new(),
            }
        }
    }

    impl Invio for StubInvio {
        fn invia(&mut self, voce: &VoceCoda) -> EsitoInvio {
            self.voci.push(voce.id.clone());
            self.esito
        }
    }

    #[test]
    fn istante_iso_roundtrip() {
        let istante = ora();
        assert_eq!(istante.to_iso(), "2026-12-12T10:00:00+00:00");
        assert_eq!(Istante::from_iso(&istante.to_iso()), Some(istante));
        assert_eq!(
            Istante::from_iso("2026-12-12T11:00:00+01:00"),
            Some(istante)
        );
        assert_eq!(Istante::from_iso("2026-12-12 10:00:00Z"), Some(istante));
        assert_eq!(Istante::from_iso("non un istante"), None);
        assert_eq!(Istante::from_iso("2026-12-12T10:00:0é+00:00"), None);
    }

    #[test]
    fn prompt_nel_formato_v1() {
        assert_eq!(
            compone_prompt("1.2", " fai la cosa "),
            "Fetta 1.2: fai la cosa"
        );
        assert_eq!(chiave_proposta("s1", "change", "1.1"), "s1|change|1.1");
    }

    #[test]
    fn propone_collisione_su_file_condiviso() {
        let registro = registro(vec![
            voce(
                "a",
                Stato::InCorso,
                &[("1.1", "prima", false)],
                &["src/lib.rs"],
            ),
            voce(
                "b",
                Stato::InCorso,
                &[("1.1", "prima", false)],
                &["src/lib.rs"],
            ),
        ]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato = StatoTick::default();
        let esito = tick(&input(&registro, &sessioni, &stato, ora()), None);
        let proposta = esito
            .proposte
            .iter()
            .find(|proposta| proposta.change == "a")
            .expect("proposal for a");
        assert_eq!(proposta.collisioni_alte, 1);
        assert_eq!(proposta.collisioni_basse, 0);
        assert_eq!(proposta.sessione, "s1");
        assert_eq!(proposta.id, "s1|a|1.1");
    }

    #[test]
    fn esegue_la_voce_approvata_su_sessione_libera() {
        let registro = registro(vec![voce(
            "a",
            Stato::InCorso,
            &[("1.1", "prima", false)],
            &[],
        )]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato = StatoTick {
            coda: vec![voce_coda(
                "s1|a|1.1",
                "s1",
                "a",
                "1.1",
                Some(minuti(ora(), 1)),
            )],
            ..StatoTick::default()
        };
        let mut stub = StubInvio::new(EsitoInvio::Inviato);
        let esito = tick(
            &input(&registro, &sessioni, &stato, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert_eq!(stub.voci, vec!["s1|a|1.1".to_string()]);
        assert_eq!(esito.inviate, vec!["s1|a|1.1".to_string()]);
        assert_eq!(esito.azioni.len(), 1);
        assert_eq!(esito.azioni[0].esito, EsitoInvio::Inviato);
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Inviata);
        assert_eq!(esito.coda[0].tentativi, 1);
        assert!(esito
            .storia
            .iter()
            .any(|evento| evento.evento == "dispatch" && evento.esito == "inviato"));
    }

    #[test]
    fn riprova_finche_la_sessione_e_occupata_poi_invia() {
        let registro = registro(vec![voce(
            "a",
            Stato::InCorso,
            &[("1.1", "prima", false)],
            &[],
        )]);
        let stato = StatoTick {
            coda: vec![voce_coda(
                "s1|a|1.1",
                "s1",
                "a",
                "1.1",
                Some(minuti(ora(), 1)),
            )],
            ..StatoTick::default()
        };
        let occupate = vec![sessione("s1", StatoSessione::Working, ROOT)];
        let mut stub = StubInvio::new(EsitoInvio::Inviato);
        let primo = tick(
            &input(&registro, &occupate, &stato, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert!(primo.azioni.is_empty());
        assert_eq!(primo.coda[0].stato, StatoVoceCoda::Approvata);
        assert_eq!(primo.coda[0].tentativi, 1);
        assert!(stub.voci.is_empty());

        let libere = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato_dopo = StatoTick {
            coda: primo.coda.clone(),
            sessioni: primo.sessioni.clone(),
            ..StatoTick::default()
        };
        let secondo = tick(
            &input(&registro, &libere, &stato_dopo, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert_eq!(secondo.inviate, vec!["s1|a|1.1".to_string()]);
        assert_eq!(secondo.coda[0].stato, StatoVoceCoda::Inviata);
        assert_eq!(secondo.coda[0].tentativi, 2);
    }

    #[test]
    fn scade_oltre_trenta_minuti() {
        let registro = registro(vec![voce(
            "a",
            Stato::InCorso,
            &[("1.1", "prima", false)],
            &[],
        )]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato = StatoTick {
            coda: vec![voce_coda(
                "s1|a|1.1",
                "s1",
                "a",
                "1.1",
                Some(minuti(ora(), 31)),
            )],
            ..StatoTick::default()
        };
        let mut stub = StubInvio::new(EsitoInvio::Inviato);
        let esito = tick(
            &input(&registro, &sessioni, &stato, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert_eq!(esito.scadute, vec!["s1|a|1.1".to_string()]);
        assert!(esito.azioni.is_empty());
        assert!(stub.voci.is_empty());
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Scaduta);
    }

    #[test]
    fn segnala_sessione_ferma_una_sola_volta_per_episodio() {
        let registro = registro(vec![voce("a", Stato::InCorso, &[], &[])]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let mut tracker = BTreeMap::new();
        tracker.insert(
            "s1".to_string(),
            SessioneRicordata {
                stato: StatoSessione::Idle,
                cwd: ROOT.to_string(),
                nome: String::new(),
                da: Some(minuti(ora(), 121)),
                ferma_segnalata: false,
            },
        );
        let stato = StatoTick {
            sessioni: tracker,
            ..StatoTick::default()
        };
        let primo = tick(&input(&registro, &sessioni, &stato, ora()), None);
        assert_eq!(primo.segnalazioni.len(), 1);
        assert_eq!(primo.segnalazioni[0].sessione, "s1");
        assert!(primo.sessioni["s1"].ferma_segnalata);

        let secondo = tick(&input(&registro, &sessioni, &stato_da(&primo), ora()), None);
        assert!(secondo.segnalazioni.is_empty());

        let occupate = vec![sessione("s1", StatoSessione::Working, ROOT)];
        let terzo = tick(
            &input(&registro, &occupate, &stato_da(&secondo), ora()),
            None,
        );
        assert!(!terzo.sessioni["s1"].ferma_segnalata);

        // The episode restarts when the session becomes idle again; the idle
        // clock starts at the tick that observed the transition, as in v1.
        let transizione =
            Istante::from_epoch_seconds(ora().epoch_seconds() + 121 * SECONDI_PER_MINUTO);
        let quarto = tick(
            &input(&registro, &sessioni, &stato_da(&terzo), transizione),
            None,
        );
        assert!(quarto.segnalazioni.is_empty());
        let dopo =
            Istante::from_epoch_seconds(transizione.epoch_seconds() + 121 * SECONDI_PER_MINUTO);
        let quinto = tick(&input(&registro, &sessioni, &stato_da(&quarto), dopo), None);
        assert_eq!(quinto.segnalazioni.len(), 1);
    }

    fn stato_da(esito: &EsitoTick) -> StatoTick {
        StatoTick {
            sessioni: esito.sessioni.clone(),
            snapshot: esito.snapshot.clone(),
            proposte: esito.proposte.clone(),
            coda: esito.coda.clone(),
            rifiutate: BTreeSet::new(),
        }
    }

    #[test]
    fn nessuna_azione_senza_approvazione() {
        let registro = registro(vec![voce(
            "a",
            Stato::InCorso,
            &[("1.1", "prima", false)],
            &[],
        )]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato = StatoTick::default();
        let mut stub = StubInvio::new(EsitoInvio::Inviato);
        let esito = tick(
            &input(&registro, &sessioni, &stato, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert_eq!(esito.proposte.len(), 1);
        assert!(esito.azioni.is_empty());
        assert!(esito.inviate.is_empty());
        assert!(stub.voci.is_empty());
    }

    #[test]
    fn determinismo_dell_ordine() {
        let registro = registro(vec![
            voce(
                "b",
                Stato::InCorso,
                &[("2.1", "seconda", false)],
                &["src/b.rs"],
            ),
            voce(
                "a",
                Stato::InCorso,
                &[("1.1", "prima", false)],
                &["src/a.rs"],
            ),
        ]);
        let ordine_uno = vec![
            sessione("s2", StatoSessione::Idle, ROOT),
            sessione("s1", StatoSessione::Live, ROOT),
        ];
        let ordine_due = vec![ordine_uno[1].clone(), ordine_uno[0].clone()];
        let stato = StatoTick::default();
        let primo = tick(&input(&registro, &ordine_uno, &stato, ora()), None);
        let secondo = tick(&input(&registro, &ordine_due, &stato, ora()), None);
        assert_eq!(primo, secondo);
        let ids: Vec<&str> = primo.proposte.iter().map(|p| p.id.as_str()).collect();
        let mut ordinati = ids.clone();
        ordinati.sort();
        assert_eq!(ids, ordinati);
    }

    #[test]
    fn inventario_incompleto_non_cambia_nulla() {
        let registro = registro(vec![voce("a", Stato::InCorso, &[], &[])]);
        let sessioni = vec![sessione("s1", StatoSessione::Working, ROOT)];
        let stato = StatoTick::default();
        let esito = tick(
            &InputTick {
                completo: false,
                ..input(&registro, &sessioni, &stato, ora())
            },
            None,
        );
        assert!(!esito.completo);
        assert!(esito.transizioni.is_empty());
        assert!(esito.proposte.is_empty());
        assert_eq!(esito.sessioni, BTreeMap::new());
    }

    #[test]
    fn invio_fallito_marca_la_voce_in_errore() {
        let registro = registro(vec![voce("a", Stato::InCorso, &[], &[])]);
        let sessioni = vec![sessione("s1", StatoSessione::Idle, ROOT)];
        let stato = StatoTick {
            coda: vec![voce_coda(
                "s1|a|1.1",
                "s1",
                "a",
                "1.1",
                Some(minuti(ora(), 1)),
            )],
            ..StatoTick::default()
        };
        let mut stub = StubInvio::new(EsitoInvio::Errore);
        let esito = tick(
            &input(&registro, &sessioni, &stato, ora()),
            Some(&mut stub as &mut dyn Invio),
        );
        assert_eq!(esito.fallite, vec!["s1|a|1.1".to_string()]);
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Errore);
        assert_eq!(esito.coda[0].ultimo_esito, "errore");
    }

    #[test]
    fn snapshot_della_mappa_per_progetto() {
        let registro = registro(vec![voce("a", Stato::InCorso, &[], &[])]);
        let sessioni = vec![
            sessione("s1", StatoSessione::Idle, ROOT),
            sessione("altra", StatoSessione::Working, "/altrove"),
        ];
        let stato = StatoTick::default();
        let esito = tick(&input(&registro, &sessioni, &stato, ora()), None);
        let piano = &esito.snapshot["progetto/a"];
        assert_eq!(piano.sessioni.len(), 1);
        assert_eq!(piano.sessioni[0].id, "s1");
        assert_eq!(piano.sessioni[0].stato, StatoSessione::Idle);
        assert_eq!(piano.aggiornato, ora());
    }

    /// One-pass parity gate (task 7.1): the read-only Rust tick on the shared
    /// fixture must produce exactly the proposals the v1 Python `tick_loop`
    /// produced (`expected.json`, generated by `.git/parity_tick.py`).
    #[test]
    fn parity_tick_matches_v1_python_fixture() {
        #[derive(Deserialize)]
        struct InputFixture {
            ora: Istante,
            completo: bool,
            registro: Registry,
            sessioni: Vec<Sessione>,
            stato: StatoTick,
        }
        #[derive(Deserialize)]
        struct ExpectedFixture {
            proposte: Vec<Proposta>,
        }
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/regia/parity");
        let input: InputFixture = serde_json::from_str(
            &std::fs::read_to_string(dir.join("input.json")).expect("parity input fixture"),
        )
        .expect("parity input fixture parses");
        let expected: ExpectedFixture = serde_json::from_str(
            &std::fs::read_to_string(dir.join("expected.json")).expect("parity expected fixture"),
        )
        .expect("parity expected fixture parses");
        let tick_input = InputTick {
            registro: &input.registro,
            sessioni: &input.sessioni,
            stato: &input.stato,
            ora: input.ora,
            completo: input.completo,
        };
        let esito = tick(&tick_input, None);
        assert!(esito.azioni.is_empty());
        assert!(esito.coda.is_empty());
        assert_eq!(esito.proposte, expected.proposte);
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct AzioneNorm {
        voce: String,
        sessione: String,
        progetto: String,
        change: String,
        fetta: String,
        esito: String,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct CodaNorm {
        id: String,
        stato: String,
        tentativi: u32,
        ultimo_esito: String,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct SegnalazioneNorm {
        sessione: String,
        cwd: String,
        messaggio: String,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct TransizioneNorm {
        sessione: String,
        da: String,
        a: String,
    }

    #[derive(Debug, Deserialize)]
    struct ExpectedNorm {
        proposte: Vec<Proposta>,
        scadute: Vec<String>,
        inviate: Vec<String>,
        azioni: Vec<AzioneNorm>,
        coda: Vec<CodaNorm>,
        segnalazioni: Vec<SegnalazioneNorm>,
        ferme: Vec<String>,
        ferma_segnalata: BTreeMap<String, bool>,
        transizioni: Vec<TransizioneNorm>,
    }

    #[derive(Deserialize)]
    struct InputFixture {
        ora: Istante,
        completo: bool,
        registro: Registry,
        sessioni: Vec<Sessione>,
        stato: StatoTick,
        /// Optional fixture flag (mirror of the Python harness fake
        /// runner): `true` makes the fake sender fail every send.
        #[serde(default)]
        invio_fallisce: bool,
    }

    /// Runs the Rust tick on a parity fixture with a fake sender
    /// (the mirror of the Python harness fake runner) and compares every
    /// normalized field of `expected-*.json` against the v1 output. The fake
    /// sender records every attempted send (`StubInvio.voci`, cross-checked
    /// against `azioni` below), mirroring the harness's recorded `hc send`s.
    /// `in_flight` modelling differs by side (see the dispatch tests): v1
    /// reads `dispatch.log.jsonl` in `REGIA_HOME`, Rust derives it from the
    /// queue's `Inviata` entries on still-working sessions.
    fn run_parity_fixture(suffisso: &str) -> (EsitoTick, InputFixture) {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/regia/parity");
        let input: InputFixture = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("input-{suffisso}.json")))
                .expect("parity input fixture"),
        )
        .expect("parity input fixture parses");
        let expected: ExpectedNorm = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("expected-{suffisso}.json")))
                .expect("parity expected fixture"),
        )
        .expect("parity expected fixture parses");
        let tick_input = InputTick {
            registro: &input.registro,
            sessioni: &input.sessioni,
            stato: &input.stato,
            ora: input.ora,
            completo: input.completo,
        };
        let esito_invio = if input.invio_fallisce {
            EsitoInvio::Errore
        } else {
            EsitoInvio::Inviato
        };
        let mut stub = StubInvio::new(esito_invio);
        let esito = tick(&tick_input, Some(&mut stub as &mut dyn Invio));

        assert_eq!(esito.proposte, expected.proposte, "proposte");
        let mut scadute = esito.scadute.clone();
        scadute.sort();
        assert_eq!(scadute, expected.scadute, "scadute");
        let mut inviate = esito.inviate.clone();
        inviate.sort();
        assert_eq!(inviate, expected.inviate, "inviate");

        let azioni: Vec<AzioneNorm> = esito
            .azioni
            .iter()
            .map(|a| AzioneNorm {
                voce: a.voce.clone(),
                sessione: a.sessione.clone(),
                progetto: a.progetto.clone(),
                change: a.change.clone(),
                fetta: a.fetta.clone(),
                esito: a.esito.as_str().to_string(),
            })
            .collect();
        assert_eq!(azioni, expected.azioni, "azioni");
        let inviate_stub: Vec<String> = azioni.iter().map(|a| a.voce.clone()).collect();
        assert_eq!(stub.voci, inviate_stub, "voci inviate dal fake");

        let mut coda: Vec<CodaNorm> = esito
            .coda
            .iter()
            .map(|v| CodaNorm {
                id: v.id.clone(),
                stato: v.stato.as_str().to_string(),
                tentativi: v.tentativi,
                ultimo_esito: v.ultimo_esito.clone(),
            })
            .collect();
        coda.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(coda, expected.coda, "coda risultante");

        let segnalazioni: Vec<SegnalazioneNorm> = esito
            .segnalazioni
            .iter()
            .map(|s| SegnalazioneNorm {
                sessione: s.sessione.clone(),
                cwd: s.cwd.clone(),
                messaggio: s.messaggio.clone(),
            })
            .collect();
        assert_eq!(segnalazioni, expected.segnalazioni, "segnalazioni");

        let mut ferme: Vec<String> = esito
            .segnalazioni
            .iter()
            .map(|s| s.sessione.clone())
            .collect();
        ferme.sort();
        assert_eq!(ferme, expected.ferme, "ferme");

        let ferma_segnalata: BTreeMap<String, bool> = esito
            .sessioni
            .iter()
            .map(|(id, info)| (id.clone(), info.ferma_segnalata))
            .collect();
        assert_eq!(ferma_segnalata, expected.ferma_segnalata, "ferma_segnalata");

        let mut transizioni: Vec<TransizioneNorm> = esito
            .transizioni
            .iter()
            .map(|t| TransizioneNorm {
                sessione: t.sessione.clone(),
                da: t.da.map(|d| d.as_str().to_string()).unwrap_or_default(),
                a: t.a.as_str().to_string(),
            })
            .collect();
        transizioni.sort_by(|a, b| a.sessione.cmp(&b.sessione));
        assert_eq!(transizioni, expected.transizioni, "transizioni");
        (esito, input)
    }

    /// Multi-state parity (task 7.1): an approved entry older than 30 minutes
    /// expires (`scaduta`) on a free idle session, with no dispatch.
    #[test]
    fn parity_scadenza_matches_v1_python_fixture() {
        let (esito, _input) = run_parity_fixture("scadenza");
        assert_eq!(esito.scadute, vec!["s-idle|change-uno|1.2".to_string()]);
        assert!(esito.azioni.is_empty());
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Scaduta);
        assert_eq!(esito.coda[0].tentativi, 0);
    }

    /// Live-dispatch parity (task 7.1): a non-expired approved entry on a
    /// free idle session is dispatched exactly once by both sides (`hc send`
    /// recorded by the fake runner / `Invio` stub) and lands `inviata` with
    /// `tentativi` 1 and `ultimo_esito` `inviato`. The fixture carries an
    /// empty `dispatch_log`: no prior v1 dispatch exists for this slice.
    #[test]
    fn parity_dispatch_libera_matches_v1_python_fixture() {
        let (esito, _input) = run_parity_fixture("dispatch-libera");
        assert_eq!(esito.azioni.len(), 1);
        assert_eq!(esito.azioni[0].voce, "s-idle|change-uno|1.2");
        assert_eq!(esito.azioni[0].esito, EsitoInvio::Inviato);
        assert_eq!(esito.inviate, vec!["s-idle|change-uno|1.2".to_string()]);
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Inviata);
        assert_eq!(esito.coda[0].tentativi, 1);
        assert_eq!(esito.coda[0].ultimo_esito, "inviato");
    }

    /// Live-dispatch parity (task 7.1): the same approved entry on a busy
    /// (`working`) session is sent by neither side: no `azioni`, `tentativi`
    /// still increments, state stays `approvata`, `ultimo_esito` unchanged.
    /// `in_flight` modelling: the fixture seeds one prior v1 record in
    /// `dispatch_log` for this (change, fetta) on the working session, so v1
    /// `proponi` skips it via `in_flight`; Rust derives its `in_flight` from
    /// `Inviata` queue entries (this entry is still `Approvata`, so not
    /// included) and skips the proposal via the working-cwd and
    /// already-queued checks instead — same normalized outcome, different
    /// mechanism, no field divergence.
    #[test]
    fn parity_dispatch_occupata_matches_v1_python_fixture() {
        let (esito, _input) = run_parity_fixture("dispatch-occupata");
        assert!(esito.azioni.is_empty());
        assert!(esito.inviate.is_empty());
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Approvata);
        assert_eq!(esito.coda[0].tentativi, 1);
        assert_eq!(esito.coda[0].ultimo_esito, "");
    }

    /// Live-dispatch parity (task 7.1), error branch: the same approved
    /// entry on a free idle session, but the send itself fails (fixture
    /// `invio_fallisce: true` -> fake `hc send` rc 1 on the v1 side,
    /// `EsitoInvio::Errore` stub here). Both sides record the attempt in
    /// `azioni` with esito `errore`, move the entry to `errore` with
    /// `tentativi` 1 and `ultimo_esito` `errore`, and report no `inviate`.
    #[test]
    fn parity_dispatch_errore_matches_v1_python_fixture() {
        let (esito, _input) = run_parity_fixture("dispatch-errore");
        assert_eq!(esito.azioni.len(), 1);
        assert_eq!(esito.azioni[0].voce, "s-idle|change-uno|1.2");
        assert_eq!(esito.azioni[0].esito, EsitoInvio::Errore);
        assert_eq!(esito.fallite, vec!["s-idle|change-uno|1.2".to_string()]);
        assert!(esito.inviate.is_empty());
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Errore);
        assert_eq!(esito.coda[0].tentativi, 1);
        assert_eq!(esito.coda[0].ultimo_esito, "errore");
    }

    /// Second-round parity (task 7.1): the fixture is the state left by a
    /// successful dispatch round (entry `inviata`, `tentativi` 1,
    /// `ultimo_esito` `inviato`) with the session now `working` (live and
    /// remembered coherently). Neither side re-sends or re-proposes the
    /// same slice, and the entry is kept untouched. `in_flight` modelling:
    /// v1 seeds one prior record in `dispatch_log` for this
    /// (change, fetta) on the working session; Rust derives `in_flight`
    /// from the queue's `Inviata` entries on still-working sessions —
    /// same normalized outcome, no field divergence.
    #[test]
    fn parity_secondo_giro_matches_v1_python_fixture() {
        let (esito, _input) = run_parity_fixture("secondo-giro");
        assert!(esito.azioni.is_empty());
        assert!(esito.inviate.is_empty());
        assert!(esito.fallite.is_empty());
        assert!(esito.proposte.is_empty());
        assert_eq!(esito.sessioni["s-idle"].stato, StatoSessione::Working);
        assert_eq!(esito.coda[0].stato, StatoVoceCoda::Inviata);
        assert_eq!(esito.coda[0].tentativi, 1);
        assert_eq!(esito.coda[0].ultimo_esito, "inviato");
    }

    /// Multi-state parity (task 7.1): an idle session on an open change for
    /// over 2h is reported exactly once. Covered three ways: the `ferma`
    /// fixture (ferma_segnalata=false -> one segnalazione), a second Rust
    /// pass fed with the resulting remembered state (no new segnalazione),
    /// and the `ferma-segnalata` fixture (already true -> none).
    #[test]
    fn parity_ferma_matches_v1_python_fixture() {
        let (esito, input) = run_parity_fixture("ferma");
        assert_eq!(esito.segnalazioni.len(), 1);
        assert!(esito.sessioni["s-idle"].ferma_segnalata);

        let stato_dopo = stato_da(&esito);
        let secondo = tick(
            &InputTick {
                registro: &input.registro,
                sessioni: &input.sessioni,
                stato: &stato_dopo,
                ora: input.ora,
                completo: input.completo,
            },
            None,
        );
        assert!(secondo.segnalazioni.is_empty());
        assert!(secondo.sessioni["s-idle"].ferma_segnalata);

        let (gia, _input2) = run_parity_fixture("ferma-segnalata");
        assert!(gia.segnalazioni.is_empty());
        assert!(gia.sessioni["s-idle"].ferma_segnalata);
    }
}
