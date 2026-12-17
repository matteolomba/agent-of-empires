//! The daemon-side supervisor tick of regia v2.
//!
//! Every [`TICK_INTERVAL`] the loop loads the served profile's approval queue
//! and OpenSpec registry, maps the stored AoE sessions onto the pure
//! [`crate::regia::supervisor`] types and runs one read-only tick. The tick's
//! proposals, map snapshot, queue transitions and history are merged back into
//! the queue and written only when something actually changed.
//!
//! Approved entries are dispatched through the herdr launcher after the tick;
//! the tick itself proposes, expires and reports. Remembered session state
//! (idle since, already reported) lives in memory for the daemon's lifetime;
//! the durable document stays the approval queue.
//!
//! Errors are logged and the loop keeps going: a bad queue file or an
//! unreadable profile must never kill the automation. The loop stops on the
//! runtime's shutdown token.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::daemon::regia_dispatch::{Destinazione, HerdrAvvia};
use crate::daemon::regia_knowledge::{elementi_aperti, filtro_sorgente, ClientBrain, NotaEsito};
use crate::regia::approvals::{self, ApprovalQueue, VoceCoda, APPROVAZIONI_FILE, STORIA_MAX};
use crate::regia::board_state::{BoardState, STATO_FILE};
use crate::regia::dispatch::{
    self, Avvia, ContestoDispatch, ContestoVoce, DispatchReport, RiferimentoContesto,
};
use crate::regia::registry::{build_registry, voce_del_progetto, Registry};
use crate::regia::supervisor::{
    self, EsitoTick, InputTick, Istante, Sessione, SessioneRicordata, StatoSessione, StatoTick,
    StatoVoceCoda,
};
use crate::server::AppState;
use crate::session::{projects, Status, Storage};

/// Cadence of the supervisor tick, matching regia v1.
pub const TICK_INTERVAL: Duration = Duration::from_secs(15);

/// Supervisor ticks between two knowledge-source refreshes (about a minute
/// at [`TICK_INTERVAL`]); the board snapshot is served from cache between
/// refreshes.
pub const TICK_KNOWLEDGE_OGNI: u64 = 4;

/// Approved entries whose dispatch context is fetched per tick; the cap
/// bounds gateway calls when an unusual backlog accumulates.
const MAX_VOCI_CONTESTO: usize = 4;

/// Finished entries written back per tick at most.
const MAX_WRITEBACK_PER_TICK: usize = 4;
/// Changed files listed in one outcome note at most.
const FILE_MODIFICATI_MAX: usize = 20;

/// Spawns the supervisor tick on the current runtime.
///
/// The returned handle is detached by the caller; the loop lives until the
/// daemon's shutdown token is cancelled or the process exits.
pub fn spawn_regia_tick(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    let shutdown = state.shutdown.clone();
    tokio::spawn(async move { run_regia_tick(state, shutdown).await })
}

/// Runs the tick loop until `shutdown` is cancelled.
async fn run_regia_tick(state: Arc<AppState>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(TICK_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ricordate: BTreeMap<String, SessioneRicordata> = BTreeMap::new();
    // Built once: the token is read at daemon start, so rotating it needs a
    // restart. `None` disables the knowledge section only.
    let knowledge_client = ClientBrain::lettura_da_env();
    let write_client = ClientBrain::scrittura_da_env();
    let mut giro_knowledge: u64 = 0;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {
                if let Some(client) = &knowledge_client {
                    giro_knowledge += 1;
                    if giro_knowledge % TICK_KNOWLEDGE_OGNI == 1 {
                        aggiorna_snapshot_knowledge(&state, client).await;
                    }
                }
                let profile = state.served_profile().to_string();
                let contesti = match &knowledge_client {
                    Some(client) => contesti_per_voci(&state, client).await,
                    None => BTreeMap::new(),
                };
                if let Some(client) = &write_client {
                    writeback_completati(&state, client, &ricordate).await;
                }
                let lavoro = state.clone();
                let precedente = ricordate.clone();
                match tokio::task::spawn_blocking(move || {
                    tick_once(&lavoro, &profile, &precedente, contesti)
                })
                .await
                {
                    Ok(Ok(prossimo)) => ricordate = prossimo,
                    Ok(Err(error)) => tracing::warn!(
                        target: "server.regia_tick",
                        %error,
                        "supervisor tick failed; retrying next interval"
                    ),
                    Err(error) => tracing::warn!(
                        target: "server.regia_tick",
                        %error,
                        "supervisor tick task did not finish"
                    ),
                }
            }
        }
    }
}

/// Refreshes the knowledge snapshot served by `/api/board`. A failed read
/// keeps the last items and records the section error; it never fails the
/// tick.
async fn aggiorna_snapshot_knowledge(state: &AppState, client: &ClientBrain) {
    let esito = client.cerca(&filtro_sorgente()).await;
    let mut snapshot = state
        .regia_knowledge
        .write()
        .unwrap_or_else(|veleno| veleno.into_inner());
    let cambiato;
    match esito {
        Ok(items) => {
            let items = elementi_aperti(items);
            cambiato = snapshot.items != items || snapshot.errore.is_some();
            snapshot.items = items;
            snapshot.errore = None;
            snapshot.aggiornato_il = Some(approvals::now_utc_iso8601());
        }
        Err(error) => {
            tracing::warn!(
                target: "server.regia_tick",
                %error,
                "knowledge source refresh failed; board section degraded"
            );
            let messaggio = error.to_string();
            cambiato = snapshot.errore.as_deref() != Some(messaggio.as_str());
            snapshot.errore = Some(messaggio);
        }
    }
    drop(snapshot);
    // The snapshot is refreshed every tick; the web reloads only when it
    // really changed, or the stream would be a 15 s poll.
    if cambiato {
        crate::regia::events::board_changed();
    }
}

/// Fetches the dispatch context (knowledge/memory references) of every
/// approved entry, keyed by entry id. Knowledge items take their title from
/// the board snapshot as subject and label; changes search by change id.
/// Failures degrade to the explicit no-context prompt line.
async fn contesti_per_voci(
    state: &AppState,
    client: &ClientBrain,
) -> BTreeMap<String, ContestoVoce> {
    let path = match state
        .blocking_on_served_profile(|profilo| coda_path(profilo))
        .await
    {
        Ok(Ok(path)) => path,
        _ => return BTreeMap::new(),
    };
    let coda = match tokio::task::spawn_blocking(move || carica_coda(&path)).await {
        Ok(Ok(coda)) => coda,
        _ => return BTreeMap::new(),
    };
    let titoli_item: BTreeMap<String, String> = state
        .regia_knowledge
        .read()
        .unwrap_or_else(|veleno| veleno.into_inner())
        .items
        .iter()
        .map(|item| (item.id.clone(), item.titolo.clone()))
        .collect();
    let mut contesti = BTreeMap::new();
    for voce in coda
        .voci()
        .iter()
        .filter(|voce| voce.stato == approvals::STATO_APPROVATA)
        .take(MAX_VOCI_CONTESTO)
    {
        let (soggetto, etichetta) = match titoli_item.get(&voce.change) {
            Some(titolo) => (titolo.clone(), titolo.clone()),
            None => (voce.change.clone(), String::new()),
        };
        let mut riferimenti = match client.contesto(&voce.progetto, &soggetto).await {
            Ok(riferimenti) => riferimenti,
            Err(error) => {
                tracing::warn!(
                    target: "server.regia_tick",
                    %error,
                    voce = %voce.id,
                    "dispatch context search failed; prompt carries the no-context line"
                );
                Vec::new()
            }
        };
        // The item itself leads the block: the prompt template names it by
        // title, so its id travels here.
        if !etichetta.is_empty()
            && !riferimenti
                .iter()
                .any(|riferimento| riferimento.id == voce.change)
        {
            riferimenti.insert(
                0,
                RiferimentoContesto {
                    id: voce.change.clone(),
                    titolo: etichetta.clone(),
                    fonte: "knowledge".to_string(),
                },
            );
        }
        contesti.insert(
            voce.id.clone(),
            ContestoVoce {
                etichetta,
                riferimenti,
            },
        );
    }
    contesti
}

/// One tick: load, supervise, merge and persist.
fn tick_once(
    state: &AppState,
    profile: &str,
    ricordate: &BTreeMap<String, SessioneRicordata>,
    contesti_per_voce: BTreeMap<String, ContestoVoce>,
) -> anyhow::Result<BTreeMap<String, SessioneRicordata>> {
    let path = coda_path(profile)?;
    let coda = carica_coda(&path)?;
    let radici = radici_progetti(profile)?;
    let registro = build_registry(&radici);
    let (sessioni, completo) = match sessioni_del_profilo(profile) {
        Ok(sessioni) => (sessioni, true),
        Err(error) => {
            tracing::warn!(
                target: "server.regia_tick",
                profile,
                %error,
                "session inventory unreadable; supervisor tick skipped"
            );
            (Vec::new(), false)
        }
    };

    let stato = stato_da_coda(ricordate, &coda);
    let esito = supervisor::tick(
        &InputTick {
            registro: &registro,
            sessioni: &sessioni,
            stato: &stato,
            ora: ora_attuale(),
            completo,
        },
        None,
    );

    for segnalazione in &esito.segnalazioni {
        tracing::info!(
            target: "server.regia_tick",
            sessione = %segnalazione.sessione,
            cwd = %segnalazione.cwd,
            "{}",
            segnalazione.messaggio
        );
    }

    if !esito.completo {
        return Ok(esito.sessioni);
    }

    let mut aggiornata = applica_esito(&coda, &esito)?;
    let board = stato_board_path(profile)
        .ok()
        .and_then(|percorso| BoardState::load_or_default(&percorso).ok())
        .unwrap_or_default();
    let ora = ora_attuale();
    let chiuse = chiudi_voci_terminali(&mut aggiornata, &board, &sessioni, ricordate, ora);
    if !chiuse.is_empty() {
        tracing::info!(
            target: "server.regia_tick",
            profile,
            voci = chiuse.len(),
            "queue entries closed after dispatch outcome"
        );
    }
    let riprovate = aggiornata.riprova_attese(ora, aggiornata.pendenti() < dispatch::CAP_AZIONI);
    if !riprovate.is_empty() {
        tracing::info!(
            target: "server.regia_tick",
            profile,
            voci = riprovate.len(),
            "waiting queue entries retried"
        );
    }
    let mut avvia = HerdrAvvia::new(
        profile,
        destinazioni_dispatch(&coda, &registro),
        state.session_service.file_watch.clone(),
    );
    let contesto = ContestoDispatch {
        sessioni_attive: sessioni_attive(&sessioni),
        per_voce: contesti_per_voce,
        ..ContestoDispatch::default()
    };
    if let Some(report) = dispatcha(&mut aggiornata, &contesto, &mut avvia, state.read_only) {
        tracing::info!(
            target: "server.regia_tick",
            profile,
            avviate = report.avviate.len(),
            fallite = report.fallite.len(),
            saltate = report.saltate.len(),
            errore = report.errore.as_deref().unwrap_or(""),
            "dispatch pass"
        );
        for (voce, messaggio) in &report.fallite {
            tracing::warn!(
                target: "server.regia_tick",
                voce = %voce,
                "dispatch launch failed: {messaggio}"
            );
        }
        registra_sessioni_dispatch(profile, &report.sessioni);
    }
    if aggiornata != coda {
        if state.read_only {
            tracing::debug!(
                target: "server.regia_tick",
                profile,
                "read-only mode; approval queue not written"
            );
        } else {
            aggiornata.save(&path)?;
        }
    }
    Ok(esito.sessioni)
}

/// Where the served profile keeps its board state.
fn stato_board_path(profile: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("regia")
        .join(profile)
        .join(STATO_FILE))
}

/// Persists voce→backend-session links from one dispatch pass, so the
/// writeback can find the session after it finishes.
fn registra_sessioni_dispatch(profile: &str, sessioni: &BTreeMap<String, String>) {
    if sessioni.is_empty() {
        return;
    }
    let path = match stato_board_path(profile) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(target: "server.regia_tick", %error, "board state path failed; dispatch sessions not recorded");
            return;
        }
    };
    let mut stato = match BoardState::load_or_default(&path) {
        Ok(stato) => stato,
        Err(error) => {
            tracing::warn!(target: "server.regia_tick", %error, "board state load failed; dispatch sessions not recorded");
            return;
        }
    };
    let mut cambiato = false;
    for (voce, sessione) in sessioni {
        cambiato |= stato.registra_sessione_dispatch(voce, sessione);
    }
    if cambiato {
        if let Err(error) = stato.save(&path) {
            tracing::warn!(target: "server.regia_tick", %error, "board state save failed; dispatch sessions not recorded");
        }
    }
}

/// Entries due for writeback: sent, not yet written back, dispatched
/// session seen working in a previous round and now idle/done. Returns the
/// entry, its backend session id and that session's working directory.
fn voci_da_scrivere(
    coda: &ApprovalQueue,
    stato: &BoardState,
    sessioni: &[Sessione],
    ricordate: &BTreeMap<String, SessioneRicordata>,
) -> Vec<(VoceCoda, String, String)> {
    coda.voci()
        .iter()
        .filter(|voce| {
            voce.stato == approvals::STATO_INVIATA && !stato.writeback.contains_key(&voce.id)
        })
        .filter_map(|voce| {
            let sessione_id = stato.sessioni_dispatch.get(&voce.id)?;
            let sessione = sessioni
                .iter()
                .find(|sessione| &sessione.id == sessione_id)?;
            let prima = ricordate.get(sessione_id)?;
            if !matches!(prima.stato, StatoSessione::Working | StatoSessione::Blocked) {
                return None;
            }
            if !matches!(sessione.stato, StatoSessione::Idle | StatoSessione::Done) {
                return None;
            }
            Some((voce.clone(), sessione_id.clone(), sessione.cwd.clone()))
        })
        .collect()
}

/// Queue entries whose dispatched session reached a terminal outcome.
///
/// Local entries close on evidence about their session: `completata` after work
/// was observed and the session is idle/done or gone, `errore` (`sessione_assente`)
/// when it was never observed working and is absent, and `scaduta` past the queue
/// deadline. A session still working is never closed by the deadline. Remote
/// entries (carrying a fleet lease) never close on absence alone: only the lease
/// outcome or the deadline does. One transition per entry, metadata-only history.
fn chiudi_voci_terminali(
    coda: &mut ApprovalQueue,
    board: &BoardState,
    sessioni: &[Sessione],
    ricordate: &BTreeMap<String, SessioneRicordata>,
    ora: Istante,
) -> Vec<String> {
    let inviate: Vec<VoceCoda> = coda
        .voci()
        .iter()
        .filter(|voce| voce.stato == approvals::STATO_INVIATA)
        .cloned()
        .collect();
    let mut chiuse = Vec::new();
    for voce in inviate {
        let sessione_id = board.sessioni_dispatch.get(&voce.id);
        let sessione = sessione_id.and_then(|id| sessioni.iter().find(|s| &s.id == id));
        let visto = sessione_id
            .and_then(|id| ricordate.get(id))
            .is_some_and(|prima| {
                matches!(prima.stato, StatoSessione::Working | StatoSessione::Blocked)
            });
        let scaduta = Istante::from_iso(&voce.approvata_il).is_some_and(|approvata| {
            ora.seconds_since(approvata) > supervisor::CODA_SCADENZA_MINUTI * 60
        });
        let (stato, esito) = if !voce.lease_id.is_empty() {
            // Remote: only the lease outcome closes it; a lost lease is expiry.
            if scaduta {
                (approvals::STATO_SCADUTA, "lease_scaduto")
            } else {
                continue;
            }
        } else {
            match sessione {
                Some(sessione)
                    if visto
                        && matches!(sessione.stato, StatoSessione::Idle | StatoSessione::Done) =>
                {
                    (approvals::STATO_COMPLETATA, "sessione_conclusa")
                }
                Some(sessione)
                    if matches!(
                        sessione.stato,
                        StatoSessione::Working | StatoSessione::Blocked
                    ) =>
                {
                    continue
                }
                Some(_) if scaduta => (approvals::STATO_SCADUTA, "scadenza_coda"),
                Some(_) => continue,
                None if visto => (approvals::STATO_COMPLETATA, "sessione_conclusa"),
                None if sessione_id.is_some() => (approvals::STATO_ERRORE, "sessione_assente"),
                None if scaduta => (approvals::STATO_SCADUTA, "scadenza_coda"),
                None => continue,
            }
        };
        if coda.chiudi_voce(&voce.id, stato, esito, ora) {
            chiuse.push(voce.id.clone());
        }
    }
    chiuse
}

/// Title and body of one outcome note.
fn testo_nota(voce: &VoceCoda, file_modificati: &[String]) -> (String, String) {
    let titolo = format!("Esito regia: {} su {}", voce.titolo, voce.change);
    let mut righe = vec![
        format!("Voce: {}", voce.id),
        format!("Azione: {}", voce.titolo),
        format!("Change/item: {}", voce.change),
        format!("Progetto: {}", voce.progetto),
        format!("Sessione: {}", voce.sessione),
        format!("Stato: {} (tentativi {})", voce.stato, voce.tentativi),
        format!("Approvata il: {}", voce.approvata_il),
    ];
    if file_modificati.is_empty() {
        righe.push("File modificati durante la sessione: nessuno rilevato".to_string());
    } else {
        righe.push("File modificati durante la sessione:".to_string());
        righe.extend(file_modificati.iter().map(|file| format!("- {file}")));
    }
    (titolo, righe.join("\n"))
}

/// Deterministic external key of one outcome note; re-sending updates the
/// same knowledge document instead of duplicating it.
fn chiave_nota(voce: &str, sessione: &str) -> String {
    let grezza = format!("regia-{voce}-{sessione}");
    let pulita: String = grezza
        .chars()
        .map(|carattere| {
            if carattere.is_ascii_alphanumeric() || carattere == '-' || carattere == '_' {
                carattere
            } else {
                '-'
            }
        })
        .collect();
    pulita.chars().take(200).collect()
}

/// Files changed in `cwd` right now, for the outcome note. Best effort: any
/// git failure yields an empty list.
fn file_modificati(cwd: &str) -> Vec<String> {
    let esito = std::process::Command::new("git")
        .args(["-C", cwd, "status", "--porcelain"])
        .output();
    let Ok(esito) = esito else {
        return Vec::new();
    };
    if !esito.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&esito.stdout)
        .lines()
        .take(FILE_MODIFICATI_MAX)
        .map(|riga| riga.get(3..).unwrap_or(riga).trim().to_string())
        .collect()
}

/// Writes back the outcomes of finished dispatched sessions. Each failure
/// is logged and never blocks the tick; the deterministic external key
/// makes the next round's retry an update, not a duplicate.
async fn writeback_completati(
    state: &AppState,
    client: &ClientBrain,
    ricordate: &BTreeMap<String, SessioneRicordata>,
) {
    if state.read_only {
        return;
    }
    let profile = state.served_profile().to_string();
    let ricordate = ricordate.clone();
    let preparati = {
        let profile = profile.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(VoceCoda, String, String)>> {
            let coda = carica_coda(&coda_path(&profile)?)?;
            let stato = BoardState::load_or_default(&stato_board_path(&profile)?)?;
            let sessioni = sessioni_del_profilo(&profile)?;
            Ok(voci_da_scrivere(&coda, &stato, &sessioni, &ricordate))
        })
        .await
    };
    let dovute = match preparati {
        Ok(Ok(voci)) => voci,
        Ok(Err(error)) => {
            tracing::warn!(target: "server.regia_tick", %error, "writeback preparation failed; skipping this round");
            return;
        }
        Err(error) => {
            tracing::warn!(target: "server.regia_tick", %error, "writeback preparation task did not finish");
            return;
        }
    };
    for (voce, sessione_id, cwd) in dovute.into_iter().take(MAX_WRITEBACK_PER_TICK) {
        let cwd_per_git = cwd.clone();
        let file = tokio::task::spawn_blocking(move || file_modificati(&cwd_per_git))
            .await
            .unwrap_or_default();
        let (titolo, testo) = testo_nota(&voce, &file);
        let nota = NotaEsito {
            titolo,
            testo,
            progetto: voce.progetto.clone(),
            esito: "completata".to_string(),
            change: voce.change.clone(),
            chiave_esterna: chiave_nota(&voce.id, &sessione_id),
        };
        match client.crea_nota(&nota).await {
            Ok(id_nota) => {
                tracing::info!(
                    target: "server.regia_tick",
                    voce = %voce.id,
                    nota = %id_nota,
                    "dispatch outcome written back to knowledge"
                );
                registra_writeback(&profile, &voce.id, &id_nota);
            }
            Err(error) => {
                tracing::warn!(
                    target: "server.regia_tick",
                    %error,
                    voce = %voce.id,
                    "knowledge writeback failed; will retry next round"
                );
            }
        }
    }
}

/// Records one writeback note id in the board state.
fn registra_writeback(profile: &str, voce: &str, nota: &str) {
    let path = match stato_board_path(profile) {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(target: "server.regia_tick", %error, "board state path failed; writeback id not recorded");
            return;
        }
    };
    let mut stato = match BoardState::load_or_default(&path) {
        Ok(stato) => stato,
        Err(error) => {
            tracing::warn!(target: "server.regia_tick", %error, "board state load failed; writeback id not recorded");
            return;
        }
    };
    if stato.registra_writeback(voce, nota) {
        if let Err(error) = stato.save(&path) {
            tracing::warn!(target: "server.regia_tick", %error, "board state save failed; writeback id not recorded");
        }
    }
}

/// One dispatch pass, or nothing at all in read-only mode.
fn dispatcha(
    coda: &mut ApprovalQueue,
    contesto: &ContestoDispatch,
    avvia: &mut dyn Avvia,
    read_only: bool,
) -> Option<DispatchReport> {
    if read_only {
        return None;
    }
    Some(dispatch::esegui(coda, contesto, avvia))
}

/// Where each queued voice runs: its project root and change id.
///
/// A change id matches the registry entry exactly; otherwise the project name
/// picks the project root. A voice matching neither gets no destination and the
/// launcher refuses it instead of running in an arbitrary directory.
fn destinazioni_dispatch(
    coda: &ApprovalQueue,
    registro: &Registry,
) -> BTreeMap<String, Destinazione> {
    let mut destinazioni = BTreeMap::new();
    for voce in coda.voci() {
        let trovata = registro
            .voci
            .iter()
            .find(|voce_registro| !voce.change.is_empty() && voce_registro.id == voce.change)
            .or_else(|| {
                if voce.progetto.is_empty() {
                    None
                } else {
                    voce_del_progetto(registro, &voce.progetto)
                }
            });
        if let Some(trovata) = trovata {
            destinazioni.insert(
                voce.id.clone(),
                Destinazione {
                    cwd: PathBuf::from(&trovata.progetto_path),
                    change: if voce.change.is_empty() {
                        trovata.id.clone()
                    } else {
                        voce.change.clone()
                    },
                },
            );
        }
    }
    destinazioni
}

/// Sessions already running a turn; the global cap counts them.
fn sessioni_attive(sessioni: &[Sessione]) -> usize {
    sessioni
        .iter()
        .filter(|sessione| {
            matches!(
                sessione.stato,
                StatoSessione::Working | StatoSessione::Blocked
            )
        })
        .count()
}

/// Where the served profile keeps its approval state.
fn coda_path(profile: &str) -> anyhow::Result<PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("regia")
        .join(profile)
        .join(APPROVAZIONI_FILE))
}

/// A queue that has never been written is empty, not an error.
fn carica_coda(path: &Path) -> anyhow::Result<ApprovalQueue> {
    if path.exists() {
        ApprovalQueue::load(path)
    } else {
        Ok(ApprovalQueue::default())
    }
}

/// Project roots of `profile`, the same source the board endpoints scan.
fn radici_progetti(profile: &str) -> anyhow::Result<Vec<PathBuf>> {
    Ok(projects::load_merged(profile)?
        .into_iter()
        .filter(|project| !project.path.is_empty())
        .map(|project| PathBuf::from(project.path))
        .collect())
}

/// Stored sessions of `profile`, minus the trashed ones.
fn sessioni_del_profilo(profile: &str) -> anyhow::Result<Vec<Sessione>> {
    let storage = Storage::open_unwatched(profile)?;
    let instances = storage.load_instances_readonly()?;
    Ok(instances
        .iter()
        .filter(|instance| instance.trashed_at.is_none())
        .map(|instance| {
            mappa_sessione(
                &instance.id,
                &instance.title,
                &instance.project_path,
                instance.status,
            )
        })
        .collect())
}

/// Maps one stored AoE session onto the supervisor's session view.
fn mappa_sessione(id: &str, titolo: &str, cwd: &str, stato: Status) -> Sessione {
    Sessione {
        id: id.to_string(),
        stato: stato_sessione(stato),
        cwd: cwd.to_string(),
        nome: titolo.to_string(),
    }
}

/// Normalized supervisor state of an AoE session status.
fn stato_sessione(stato: Status) -> StatoSessione {
    match stato {
        Status::Running => StatoSessione::Working,
        Status::Waiting => StatoSessione::Blocked,
        Status::Idle => StatoSessione::Idle,
        Status::Starting | Status::Creating => StatoSessione::Live,
        Status::Stopped | Status::Deleting => StatoSessione::Done,
        Status::Error | Status::Unknown => StatoSessione::Unknown,
    }
}

/// The tick state: remembered sessions plus the durable document.
fn stato_da_coda(
    ricordate: &BTreeMap<String, SessioneRicordata>,
    coda: &ApprovalQueue,
) -> StatoTick {
    StatoTick {
        sessioni: ricordate.clone(),
        snapshot: snapshot_a_supervisor(coda.snapshot()),
        proposte: coda.proposte().iter().map(proposta_a_supervisor).collect(),
        coda: coda.voci().iter().map(voce_a_supervisor).collect(),
        rifiutate: coda.rifiutate().iter().cloned().collect(),
    }
}

/// Current UTC instant, as the supervisor clock type.
fn ora_attuale() -> Istante {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(durata) => {
            Istante::from_epoch_seconds(i64::try_from(durata.as_secs()).unwrap_or(i64::MAX))
        }
        Err(_) => Istante::from_epoch_seconds(0),
    }
}

// ---------------------------------------------------------------------------
// Mapping between the approval document and the supervisor types
// ---------------------------------------------------------------------------

fn proposta_a_supervisor(proposta: &approvals::Proposta) -> supervisor::Proposta {
    supervisor::Proposta {
        id: proposta.id.clone(),
        sessione: proposta.sessione.clone(),
        progetto: proposta.progetto.clone(),
        change: proposta.change.clone(),
        fetta: proposta.fetta.clone(),
        titolo: proposta.titolo.clone(),
        collisioni_basse: usize::try_from(proposta.collisioni_basse).unwrap_or(usize::MAX),
        collisioni_alte: usize::try_from(proposta.collisioni_alte).unwrap_or(usize::MAX),
    }
}

fn proposta_da_supervisor(proposta: &supervisor::Proposta) -> approvals::Proposta {
    approvals::Proposta {
        id: proposta.id.clone(),
        sessione: proposta.sessione.clone(),
        progetto: proposta.progetto.clone(),
        change: proposta.change.clone(),
        fetta: proposta.fetta.clone(),
        titolo: proposta.titolo.clone(),
        collisioni_basse: u64::try_from(proposta.collisioni_basse).unwrap_or(u64::MAX),
        collisioni_alte: u64::try_from(proposta.collisioni_alte).unwrap_or(u64::MAX),
    }
}

fn voce_a_supervisor(voce: &approvals::VoceCoda) -> supervisor::VoceCoda {
    supervisor::VoceCoda {
        id: voce.id.clone(),
        sessione: voce.sessione.clone(),
        progetto: voce.progetto.clone(),
        change: voce.change.clone(),
        fetta: voce.fetta.clone(),
        titolo: voce.titolo.clone(),
        testo: voce.testo.clone(),
        stato: stato_voce(&voce.stato),
        approvata_il: Istante::from_iso(&voce.approvata_il),
        tentativi: voce.tentativi,
        ultimo_esito: voce.ultimo_esito.clone(),
    }
}

/// Unknown persisted states are treated as terminal, never dispatchable.
fn stato_voce(stato: &str) -> StatoVoceCoda {
    match stato {
        approvals::STATO_APPROVATA => StatoVoceCoda::Approvata,
        approvals::STATO_SCADUTA => StatoVoceCoda::Scaduta,
        approvals::STATO_ERRORE => StatoVoceCoda::Errore,
        _ => StatoVoceCoda::Inviata,
    }
}

fn stato_sessione_da_str(stato: &str) -> StatoSessione {
    match stato {
        "idle" => StatoSessione::Idle,
        "working" => StatoSessione::Working,
        "blocked" => StatoSessione::Blocked,
        "done" => StatoSessione::Done,
        "live" => StatoSessione::Live,
        _ => StatoSessione::Unknown,
    }
}

fn snapshot_a_supervisor(
    snapshot: &BTreeMap<String, approvals::SnapshotVoce>,
) -> BTreeMap<String, supervisor::SnapshotPiano> {
    snapshot
        .iter()
        .map(|(chiave, voce)| {
            (
                chiave.clone(),
                supervisor::SnapshotPiano {
                    sessioni: voce
                        .sessioni
                        .iter()
                        .map(|sessione| supervisor::SnapshotSessione {
                            id: sessione.id.clone(),
                            stato: stato_sessione_da_str(&sessione.stato),
                        })
                        .collect(),
                    aggiornato: Istante::from_iso(&voce.aggiornato)
                        .unwrap_or_else(|| Istante::from_epoch_seconds(0)),
                },
            )
        })
        .collect()
}

/// Merges the tick snapshot into the stored one, keeping the old timestamp
/// when only the timestamp would change: a steady map must not rewrite the
/// queue every fifteen seconds.
fn snapshot_applicato(
    precedente: &BTreeMap<String, approvals::SnapshotVoce>,
    aggiornato: &BTreeMap<String, supervisor::SnapshotPiano>,
) -> BTreeMap<String, approvals::SnapshotVoce> {
    aggiornato
        .iter()
        .map(|(chiave, piano)| {
            let sessioni: Vec<approvals::SnapshotSessione> = piano
                .sessioni
                .iter()
                .map(|sessione| approvals::SnapshotSessione {
                    id: sessione.id.clone(),
                    stato: sessione.stato.as_str().to_string(),
                })
                .collect();
            let invariato = precedente.get(chiave).is_some_and(|vecchio| {
                vecchio.sessioni.len() == piano.sessioni.len()
                    && vecchio
                        .sessioni
                        .iter()
                        .zip(&piano.sessioni)
                        .all(|(vecchia, nuova)| {
                            vecchia.id == nuova.id && vecchia.stato == nuova.stato.as_str()
                        })
            });
            let aggiornato_il = if invariato {
                precedente
                    .get(chiave)
                    .map(|vecchio| vecchio.aggiornato.clone())
                    .unwrap_or_default()
            } else {
                piano.aggiornato.to_iso()
            };
            (
                chiave.clone(),
                approvals::SnapshotVoce {
                    sessioni,
                    aggiornato: aggiornato_il,
                },
            )
        })
        .collect()
}

fn evento_da_supervisor(evento: &supervisor::EventoStoria) -> approvals::EventoStoria {
    approvals::EventoStoria {
        quando: evento.quando.to_iso(),
        evento: evento.evento.clone(),
        sessione: evento.sessione.clone(),
        progetto: evento.progetto.clone(),
        change: evento.change.clone(),
        fetta: evento.fetta.clone(),
        esito: evento.esito.clone(),
    }
}

/// Applies one tick result to the durable document.
///
/// The queue keeps fields the supervisor does not model (approved prompt text,
/// collision counts), so queue entries are updated in place by id instead of
/// being rebuilt from the tick view. An incomplete tick changes nothing.
fn applica_esito(coda: &ApprovalQueue, esito: &EsitoTick) -> anyhow::Result<ApprovalQueue> {
    if !esito.completo {
        return Ok(coda.clone());
    }
    let mut documento = serde_json::to_value(coda).context("serializzazione coda approvazioni")?;
    // The tick owns the supervisor proposals and replaces them every round. A
    // nightly review queued by the timers is a different producer: it keeps its
    // place until it is approved or rejected.
    let prefisso_revisione = format!("{}|", crate::daemon::regia_timers::ID_PREFIX_REVISIONE);
    let mut proposte: Vec<approvals::Proposta> = coda
        .proposte()
        .iter()
        .filter(|proposta| proposta.id.starts_with(&prefisso_revisione))
        .cloned()
        .collect();
    for proposta in esito.proposte.iter().map(proposta_da_supervisor) {
        if !proposte.iter().any(|esistente| esistente.id == proposta.id) {
            proposte.push(proposta);
        }
    }
    documento["proposte"] = serde_json::to_value(&proposte).context("serializzazione proposte")?;
    documento["snapshot"] =
        serde_json::to_value(snapshot_applicato(coda.snapshot(), &esito.snapshot))
            .context("serializzazione snapshot")?;

    let mut voci = coda.voci().to_vec();
    for voce in &esito.coda {
        if let Some(esistente) = voci.iter_mut().find(|esistente| esistente.id == voce.id) {
            esistente.stato = voce.stato.as_str().to_string();
            esistente.tentativi = voce.tentativi;
            esistente.ultimo_esito = voce.ultimo_esito.clone();
        }
    }
    documento["voci"] = serde_json::to_value(&voci).context("serializzazione voci")?;

    let mut storia = coda.storia().to_vec();
    storia.extend(esito.storia.iter().map(evento_da_supervisor));
    if storia.len() > STORIA_MAX {
        storia.drain(0..storia.len() - STORIA_MAX);
    }
    documento["storia"] = serde_json::to_value(&storia).context("serializzazione storia")?;

    serde_json::from_value(documento).context("coda approvazioni aggiornata non valida")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coda_di_prova() -> ApprovalQueue {
        serde_json::from_value(serde_json::json!({
            "proposte": [{
                "id": "s1|change|1.1",
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.1",
                "titolo": "Slice",
                "collisioni_basse": 0,
                "collisioni_alte": 1
            }],
            "voci": [{
                "id": "s1|change|1.2",
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.2",
                "titolo": "Other",
                "collisioni_basse": 2,
                "collisioni_alte": 3,
                "testo": "Fai la fetta",
                "stato": "approvata",
                "approvata_il": "2026-01-01T00:00:00+00:00",
                "tentativi": 0,
                "ultimo_esito": ""
            }],
            "storia": [],
            "snapshot": {
                "proj/change": {
                    "sessioni": [{"id": "s1", "stato": "idle"}],
                    "aggiornato": "2026-01-01T00:00:00+00:00"
                }
            },
            "rifiutate": []
        }))
        .expect("fixture queue")
    }

    fn esito_vuoto() -> EsitoTick {
        EsitoTick {
            completo: true,
            transizioni: Vec::new(),
            proposte: Vec::new(),
            segnalazioni: Vec::new(),
            azioni: Vec::new(),
            inviate: Vec::new(),
            scadute: Vec::new(),
            fallite: Vec::new(),
            storia: Vec::new(),
            sessioni: BTreeMap::new(),
            snapshot: BTreeMap::new(),
            coda: Vec::new(),
        }
    }

    #[test]
    fn session_status_maps_to_supervisor_states() {
        assert_eq!(stato_sessione(Status::Running), StatoSessione::Working);
        assert_eq!(stato_sessione(Status::Waiting), StatoSessione::Blocked);
        assert_eq!(stato_sessione(Status::Idle), StatoSessione::Idle);
        assert_eq!(stato_sessione(Status::Starting), StatoSessione::Live);
        assert_eq!(stato_sessione(Status::Creating), StatoSessione::Live);
        assert_eq!(stato_sessione(Status::Stopped), StatoSessione::Done);
        assert_eq!(stato_sessione(Status::Deleting), StatoSessione::Done);
        assert_eq!(stato_sessione(Status::Error), StatoSessione::Unknown);
        assert_eq!(stato_sessione(Status::Unknown), StatoSessione::Unknown);
    }

    #[test]
    fn stored_session_maps_id_title_cwd_and_state() {
        let sessione = mappa_sessione("s1", "Titolo", "/progetti/p", Status::Idle);
        assert_eq!(sessione.id, "s1");
        assert_eq!(sessione.nome, "Titolo");
        assert_eq!(sessione.cwd, "/progetti/p");
        assert_eq!(sessione.stato, StatoSessione::Idle);
    }

    #[test]
    fn unchanged_tick_does_not_change_the_queue() {
        let coda = coda_di_prova();
        let mut esito = esito_vuoto();
        esito.proposte = coda.proposte().iter().map(proposta_a_supervisor).collect();
        esito.coda = coda.voci().iter().map(voce_a_supervisor).collect();
        // Same map, newer timestamp: the timestamp must not force a write.
        esito.snapshot = snapshot_a_supervisor(coda.snapshot());
        for piano in esito.snapshot.values_mut() {
            piano.aggiornato = Istante::from_epoch_seconds(1_800_000_000);
        }

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        assert_eq!(aggiornata, coda);
    }

    #[test]
    fn proposals_are_replaced_by_the_tick_round() {
        let coda = coda_di_prova();
        let mut esito = esito_vuoto();
        esito.proposte = vec![supervisor::Proposta {
            id: "s2|altro|2.1".to_string(),
            sessione: "s2".to_string(),
            progetto: "altro".to_string(),
            change: "altro".to_string(),
            fetta: "2.1".to_string(),
            titolo: "Nuova".to_string(),
            collisioni_basse: 1,
            collisioni_alte: 2,
        }];

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        assert_eq!(aggiornata.proposte().len(), 1);
        assert_eq!(aggiornata.proposte()[0].id, "s2|altro|2.1");
        assert_eq!(aggiornata.proposte()[0].collisioni_alte, 2);
    }

    #[test]
    fn a_nightly_review_survives_the_tick_round() {
        let mut documento = serde_json::to_value(coda_di_prova()).expect("fixture");
        documento["proposte"]
            .as_array_mut()
            .expect("proposals")
            .push(serde_json::json!({
                "id": "revisione|2026-12-12|proj|change",
                "sessione": "",
                "progetto": "proj",
                "change": "change",
                "fetta": "",
                "titolo": "Revisione notturna",
                "collisioni_basse": 0,
                "collisioni_alte": 0
            }));
        let coda: ApprovalQueue = serde_json::from_value(documento).expect("queue");

        let mut esito = esito_vuoto();
        esito.proposte = vec![supervisor::Proposta {
            id: "s2|altro|2.1".to_string(),
            sessione: "s2".to_string(),
            progetto: "altro".to_string(),
            change: "altro".to_string(),
            fetta: "2.1".to_string(),
            titolo: "Nuova".to_string(),
            collisioni_basse: 1,
            collisioni_alte: 2,
        }];

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        let ids: Vec<&str> = aggiornata
            .proposte()
            .iter()
            .map(|proposta| proposta.id.as_str())
            .collect();
        assert!(ids.contains(&"revisione|2026-12-12|proj|change"), "{ids:?}");
        assert!(ids.contains(&"s2|altro|2.1"), "{ids:?}");
        assert!(!ids.contains(&"s1|change|1.1"), "{ids:?}");
    }

    #[test]
    fn expired_queue_entry_keeps_its_prompt_and_collisions() {
        let coda = coda_di_prova();
        let mut esito = esito_vuoto();
        let mut voce = voce_a_supervisor(&coda.voci()[0]);
        voce.stato = StatoVoceCoda::Scaduta;
        esito.coda = vec![voce];

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        let voce = &aggiornata.voci()[0];
        assert_eq!(voce.stato, approvals::STATO_SCADUTA);
        assert_eq!(voce.testo, "Fai la fetta");
        assert_eq!(voce.collisioni_alte, 3);
    }

    #[test]
    fn tick_history_is_appended() {
        let coda = coda_di_prova();
        let mut esito = esito_vuoto();
        esito.storia = vec![supervisor::EventoStoria {
            quando: Istante::from_epoch_seconds(1_800_000_000),
            evento: "sessione_ferma".to_string(),
            sessione: "s1".to_string(),
            progetto: String::new(),
            change: String::new(),
            fetta: String::new(),
            esito: "segnalata".to_string(),
        }];

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        assert_eq!(aggiornata.storia().len(), 1);
        assert_eq!(aggiornata.storia()[0].evento, "sessione_ferma");
        assert_eq!(aggiornata.storia()[0].sessione, "s1");
    }

    #[test]
    fn incomplete_tick_leaves_the_queue_untouched() {
        let coda = coda_di_prova();
        let mut esito = esito_vuoto();
        esito.completo = false;
        esito.proposte = Vec::new();
        esito.snapshot = BTreeMap::new();

        let aggiornata = applica_esito(&coda, &esito).expect("apply");
        assert_eq!(aggiornata, coda);
    }

    #[test]
    fn queue_entry_roundtrips_through_the_supervisor_view() {
        let coda = coda_di_prova();
        let voce = &coda.voci()[0];
        let vista = voce_a_supervisor(voce);
        assert_eq!(vista.id, voce.id);
        assert_eq!(vista.testo, voce.testo);
        assert_eq!(vista.stato, StatoVoceCoda::Approvata);
        assert_eq!(vista.approvata_il, Istante::from_iso(&voce.approvata_il));
    }

    #[test]
    fn unknown_persisted_states_are_never_dispatchable() {
        assert_eq!(stato_voce("approvata"), StatoVoceCoda::Approvata);
        assert_eq!(stato_voce("scaduta"), StatoVoceCoda::Scaduta);
        assert_eq!(stato_voce("errore"), StatoVoceCoda::Errore);
        assert_eq!(stato_voce("inviata"), StatoVoceCoda::Inviata);
        assert_eq!(stato_voce("boh"), StatoVoceCoda::Inviata);
    }

    #[derive(Default)]
    struct AvviaConta {
        chiamate: usize,
    }

    impl Avvia for AvviaConta {
        fn avvia(
            &mut self,
            _piano: &crate::regia::dispatch::PianoDispatch,
        ) -> crate::regia::dispatch::EsitoAvvio {
            self.chiamate += 1;
            crate::regia::dispatch::EsitoAvvio::Avviata {
                sessione: format!("s{}", self.chiamate),
            }
        }
    }

    fn coda_approvata() -> ApprovalQueue {
        serde_json::from_value(serde_json::json!({
            "proposte": [],
            "voci": [{
                "id": "s1|change|1.2",
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.2",
                "titolo": "Other",
                "testo": "procedura `miglioramenti`",
                "stato": "approvata",
                "approvata_il": "2026-01-01T00:00:00+00:00",
                "tentativi": 0,
                "ultimo_esito": ""
            }],
            "storia": [],
            "snapshot": {},
            "rifiutate": []
        }))
        .expect("approved queue")
    }

    #[test]
    fn read_only_non_avvia_nulla() {
        let mut coda = coda_approvata();
        let prima = coda.clone();
        let mut avvia = AvviaConta::default();
        let report = dispatcha(&mut coda, &ContestoDispatch::default(), &mut avvia, true);
        assert!(report.is_none());
        assert_eq!(avvia.chiamate, 0);
        assert_eq!(coda, prima);
    }

    #[test]
    fn dispatch_fuori_read_only_avvia() {
        let mut coda = coda_approvata();
        let mut avvia = AvviaConta::default();
        let report = dispatcha(&mut coda, &ContestoDispatch::default(), &mut avvia, false)
            .expect("dispatch pass");
        assert_eq!(report.avviate.len(), 1);
        assert_eq!(avvia.chiamate, 1);
        assert_eq!(coda.voci()[0].stato, approvals::STATO_INVIATA);
    }

    fn voce_inviata(id: &str) -> VoceCoda {
        let mut voce = coda_approvata().voci()[0].clone();
        voce.id = id.to_string();
        voce.stato = approvals::STATO_INVIATA.to_string();
        voce
    }

    fn sessione_prova(id: &str, stato: StatoSessione) -> Sessione {
        Sessione {
            id: id.to_string(),
            stato,
            cwd: "/progetti/proj".to_string(),
            nome: String::new(),
        }
    }

    fn ricordata(stato: StatoSessione) -> SessioneRicordata {
        SessioneRicordata {
            stato,
            cwd: String::new(),
            nome: String::new(),
            da: None,
            ferma_segnalata: false,
        }
    }

    #[test]
    fn writeback_due_only_after_work_seen_and_session_idle() {
        let coda: ApprovalQueue = serde_json::from_value(serde_json::json!({
            "proposte": [],
            "voci": [{
                "id": "s1|change|1.1",
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.1",
                "titolo": "Slice",
                "collisioni_basse": 0,
                "collisioni_alte": 0,
                "testo": "Fai la fetta",
                "stato": "inviata",
                "approvata_il": "2026-01-01T00:00:00+00:00",
                "tentativi": 1,
                "ultimo_esito": "inviato"
            }],
            "storia": [],
            "snapshot": {},
            "rifiutate": []
        }))
        .expect("fixture queue");
        let voce_id = "s1|change|1.1";

        let mut stato = BoardState::default();
        stato.registra_sessione_dispatch(voce_id, "sess-1");
        let sessioni = vec![sessione_prova("sess-1", StatoSessione::Idle)];

        // Seen working before, now idle: due.
        let viste = BTreeMap::from([("sess-1".to_string(), ricordata(StatoSessione::Working))]);
        let dovute = voci_da_scrivere(&coda, &stato, &sessioni, &viste);
        assert_eq!(dovute.len(), 1);
        assert_eq!(dovute[0].1, "sess-1");
        assert_eq!(dovute[0].2, "/progetti/proj");

        // Never seen working: not due.
        let mai_vista = BTreeMap::from([("sess-1".to_string(), ricordata(StatoSessione::Live))]);
        assert!(voci_da_scrivere(&coda, &stato, &sessioni, &mai_vista).is_empty());

        // Still working now: not due.
        let attive = vec![sessione_prova("sess-1", StatoSessione::Working)];
        assert!(voci_da_scrivere(&coda, &stato, &attive, &viste).is_empty());

        // Already written back: not due again.
        stato.registra_writeback(voce_id, "nota-1");
        assert!(voci_da_scrivere(&coda, &stato, &sessioni, &viste).is_empty());
    }

    #[test]
    fn testo_nota_e_chiave_sono_deterministici() {
        let voce = voce_inviata("s1|change|1.1");
        let (titolo, testo) = testo_nota(&voce, &["src/lib.rs".to_string()]);
        assert!(titolo.contains("change"));
        assert!(testo.contains("- src/lib.rs"));
        assert_eq!(
            chiave_nota("s1|change|1.1", "sess 1"),
            "regia-s1-change-1-1-sess-1"
        );
    }

    #[test]
    fn active_sessions_are_working_or_blocked() {
        let sessione = |stato| Sessione {
            id: "s".to_string(),
            stato,
            cwd: String::new(),
            nome: String::new(),
        };
        let sessioni = [
            sessione(StatoSessione::Working),
            sessione(StatoSessione::Blocked),
            sessione(StatoSessione::Idle),
            sessione(StatoSessione::Done),
        ];
        assert_eq!(sessioni_attive(&sessioni), 2);
    }

    fn coda_inviata(id: &str, lease: &str) -> ApprovalQueue {
        serde_json::from_value(serde_json::json!({
            "voci": [{
                "id": id,
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.1",
                "titolo": "Slice",
                "testo": "Fai la fetta",
                "stato": "inviata",
                "approvata_il": "2026-01-01T00:00:00+00:00",
                "tentativi": 1,
                "ultimo_esito": "inviato",
                "lease_id": lease
            }]
        }))
        .expect("coda inviata")
    }

    #[test]
    fn inviata_conclusa_viene_chiusa_e_libera_il_cap() {
        let mut coda = coda_inviata("v1", "");
        let mut board = BoardState::default();
        board.registra_sessione_dispatch("v1", "sess-1");
        let sessioni = vec![sessione_prova("sess-1", StatoSessione::Idle)];
        let viste = BTreeMap::from([("sess-1".to_string(), ricordata(StatoSessione::Working))]);
        let ora = Istante::from_iso("2026-01-01T00:05:00+00:00").unwrap();
        let chiuse = chiudi_voci_terminali(&mut coda, &board, &sessioni, &viste, ora);
        assert_eq!(chiuse, vec!["v1".to_string()]);
        assert_eq!(coda.voci()[0].stato, approvals::STATO_COMPLETATA);
        assert_eq!(coda.pendenti(), 0);
        // Nessuna doppia transizione al tick successivo.
        assert!(chiudi_voci_terminali(&mut coda, &board, &sessioni, &viste, ora).is_empty());
        assert_eq!(coda.storia().len(), 1);
    }

    #[test]
    fn inviata_mai_vista_e_assente_chiude_in_errore() {
        let mut coda = coda_inviata("v1", "");
        let mut board = BoardState::default();
        board.registra_sessione_dispatch("v1", "sess-1");
        let ora = Istante::from_iso("2026-01-01T00:05:00+00:00").unwrap();
        let chiuse = chiudi_voci_terminali(&mut coda, &board, &[], &BTreeMap::new(), ora);
        assert_eq!(chiuse, vec!["v1".to_string()]);
        assert_eq!(coda.voci()[0].stato, approvals::STATO_ERRORE);
        assert_eq!(coda.voci()[0].ultimo_esito, "sessione_assente");
    }

    #[test]
    fn inviata_remota_assente_non_completa_prima_della_scadenza() {
        let mut coda = coda_inviata("v1", "lease-1");
        let mut board = BoardState::default();
        board.registra_sessione_dispatch("v1", "sess-1");
        let viste = BTreeMap::from([("sess-1".to_string(), ricordata(StatoSessione::Working))]);
        let ora = Istante::from_iso("2026-01-01T00:05:00+00:00").unwrap();
        assert!(chiudi_voci_terminali(&mut coda, &board, &[], &viste, ora).is_empty());
        assert_eq!(coda.voci()[0].stato, approvals::STATO_INVIATA);
        let oltre = Istante::from_iso("2026-01-01T01:00:00+00:00").unwrap();
        assert_eq!(
            chiudi_voci_terminali(&mut coda, &board, &[], &viste, oltre),
            vec!["v1".to_string()]
        );
        assert_eq!(coda.voci()[0].stato, approvals::STATO_SCADUTA);
        assert_eq!(coda.voci()[0].ultimo_esito, "lease_scaduto");
    }

    #[test]
    fn inviata_oltre_scadenza_diventa_scaduta() {
        let mut coda = coda_inviata("v1", "");
        let mut board = BoardState::default();
        board.registra_sessione_dispatch("v1", "sess-1");
        let sessioni = vec![sessione_prova("sess-1", StatoSessione::Idle)];
        let ora = Istante::from_iso("2026-01-01T01:00:00+00:00").unwrap();
        let chiuse = chiudi_voci_terminali(&mut coda, &board, &sessioni, &BTreeMap::new(), ora);
        assert_eq!(chiuse, vec!["v1".to_string()]);
        assert_eq!(coda.voci()[0].stato, approvals::STATO_SCADUTA);
    }
}
