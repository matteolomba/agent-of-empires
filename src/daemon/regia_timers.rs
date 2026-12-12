//! The daemon-side daily timers of regia v2.
//!
//! At 03:00 local time (the system time zone) the loop queues one nightly
//! review proposal per in-progress change, within a daily cap, and pings the
//! optional healthchecks URL. Both effects are best-effort: an unreadable
//! queue, a broken registry or a failing HTTP call is logged and the loop
//! keeps going.
//!
//! Reviews are queued as proposals in the durable approval document, never
//! dispatched: the id is deterministic per day and change, so a second run on
//! the same day cannot duplicate one. The health ping is a plain GET with a
//! timeout, retried once because GET is idempotent; its outcome is recorded in
//! the capped history as metadata only. The ping URL may embed a secret, so it
//! is never logged and never stored in the history.
//!
//! Read-only mode performs neither effect and writes nothing. The loop stops
//! on the runtime's shutdown token.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jiff::civil;
use jiff::tz::TimeZone;
use tokio_util::sync::CancellationToken;

use crate::regia::approvals::{ApprovalQueue, Proposta, APPROVAZIONI_FILE};
use crate::regia::registry::{build_registry, Registry, Stato};
use crate::server::AppState;

/// Local hour of the nightly run.
pub const ORE_REVISIONE: i8 = 3;

/// Local minute of the nightly run.
pub const MINUTI_REVISIONE: i8 = 0;

/// Maximum number of review proposals queued per day, matching the v1 cap of
/// two concurrent scheduled actions.
pub const REVISIONI_MAX_GIORNALIERE: usize = 2;

/// Prefix of a nightly review proposal id.
pub const ID_PREFIX_REVISIONE: &str = "revisione";

/// Environment variable overriding the healthchecks URL.
pub const SALUTE_URL_ENV: &str = "REGIA_HEALTHCHECK_URL";

/// Key of the healthchecks URL in the profile's `config.json`.
pub const SALUTE_CONFIG_KEY: &str = "healthcheck_url";

/// Per-profile regia configuration file.
pub const CONFIG_FILE: &str = "config.json";

/// Timeout of one health request.
pub const TIMEOUT_SALUTE: Duration = Duration::from_secs(5);

/// Attempts of one health ping (GET is idempotent, so one retry is safe).
const TENTATIVI_SALUTE: u32 = 2;

/// Delay between two health ping attempts.
const ATTESA_RETRY_SALUTE: Duration = Duration::from_millis(250);

/// How long to wait before recomputing a next run that cannot be resolved.
const ATTESA_RIPROVA: Duration = Duration::from_secs(3_600);

/// Spawns the daily timers on the current runtime.
///
/// The returned handle is detached by the caller; the loop lives until the
/// daemon's shutdown token is cancelled or the process exits.
pub fn spawn_regia_timers(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    let shutdown = state.shutdown.clone();
    tokio::spawn(async move { run_regia_timers(state, shutdown).await })
}

/// Runs the daily loop until `shutdown` is cancelled.
async fn run_regia_timers(state: Arc<AppState>, shutdown: CancellationToken) {
    let orario = civil::time(ORE_REVISIONE, MINUTI_REVISIONE, 0, 0);
    loop {
        let prossimo = match prossimo_avvio(ora_locale(), orario) {
            Some(prossimo) => prossimo,
            None => {
                if !attendi(ATTESA_RIPROVA, &shutdown).await {
                    break;
                }
                continue;
            }
        };
        let attesa = match attesa_fino_a(prossimo) {
            Ok(attesa) => attesa,
            Err(error) => {
                tracing::warn!(
                    target: "server.regia_timers",
                    %error,
                    "next nightly run is not resolvable in the local time zone; retrying in an hour"
                );
                ATTESA_RIPROVA
            }
        };
        if !attendi(attesa, &shutdown).await {
            break;
        }

        let profile = state.served_profile().to_string();
        let lavoro = state.clone();
        let profilo = profile.clone();
        match tokio::task::spawn_blocking(move || revisione_notturna(&lavoro, &profilo)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                target: "server.regia_timers",
                %error,
                "nightly review run failed; retrying tomorrow"
            ),
            Err(error) => tracing::warn!(
                target: "server.regia_timers",
                %error,
                "nightly review task did not finish"
            ),
        }

        if let Err(error) = salute_notturna(&state, &profile).await {
            tracing::warn!(
                target: "server.regia_timers",
                %error,
                "health ping failed; retrying tomorrow"
            );
        }
    }
}

/// Sleeps for `durata`, returning false when shutdown is cancelled first.
async fn attendi(durata: Duration, shutdown: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => false,
        _ = tokio::time::sleep(durata) => true,
    }
}

/// The next local occurrence of `ora` strictly after `adesso`.
///
/// Pure so the clock can be injected by tests. At exactly `ora` the next run
/// is tomorrow, never a zero-length wait.
pub fn prossimo_avvio(adesso: civil::DateTime, ora: civil::Time) -> Option<civil::DateTime> {
    let oggi = adesso.date().to_datetime(ora);
    if adesso < oggi {
        Some(oggi)
    } else {
        adesso
            .date()
            .tomorrow()
            .ok()
            .map(|domani| domani.to_datetime(ora))
    }
}

/// Current local civil time in the system time zone.
fn ora_locale() -> civil::DateTime {
    jiff::Timestamp::now()
        .to_zoned_datetime(TimeZone::system())
        .datetime()
}

/// Wall-clock distance from now to `prossimo`.
fn attesa_fino_a(prossimo: civil::DateTime) -> Result<Duration, jiff::Error> {
    let zoned = prossimo.to_zoned_datetime(TimeZone::system())?;
    let secondi = zoned.timestamp().as_second() - jiff::Timestamp::now().as_second();
    Ok(Duration::from_secs(
        u64::try_from(secondi.max(0)).unwrap_or(0),
    ))
}

// ---------------------------------------------------------------------------
// Nightly review proposals
// ---------------------------------------------------------------------------

/// Queues the nightly review proposals of `profile`, honoring read-only mode.
fn revisione_notturna(state: &AppState, profile: &str) -> anyhow::Result<()> {
    let path = coda_path(profile)?;
    let radici = radici_progetti(profile)?;
    let registro = build_registry(&radici);
    let giorno = ora_locale().date().to_string();
    let nuove = revisione_notturna_a(
        &path,
        &registro,
        &giorno,
        REVISIONI_MAX_GIORNALIERE,
        state.read_only,
    )?;
    if nuove > 0 {
        tracing::info!(
            target: "server.regia_timers",
            profile,
            giorno,
            nuove,
            "nightly review proposals queued"
        );
    }
    Ok(())
}

/// Queues the nightly review proposals into `path`, returning how many were
/// added. In read-only mode nothing is loaded, changed or written.
fn revisione_notturna_a(
    path: &Path,
    registro: &Registry,
    giorno: &str,
    cap: usize,
    read_only: bool,
) -> anyhow::Result<usize> {
    if read_only {
        tracing::debug!(
            target: "server.regia_timers",
            "read-only mode; nightly reviews not queued"
        );
        return Ok(0);
    }
    let coda = carica_coda(path)?;
    let nuove = revisioni_giornaliere(registro, &coda, giorno, cap);
    if nuove.is_empty() {
        return Ok(0);
    }
    let mut aggiornata = con_proposte_aggiunte(&coda, &nuove)?;
    for proposta in &nuove {
        aggiornata.registra_evento(
            "revisione",
            "",
            &proposta.progetto,
            &proposta.change,
            "",
            "proposta",
        );
    }
    aggiornata.save(path)?;
    Ok(nuove.len())
}

/// Review proposals still missing for `giorno`, within `cap`.
///
/// Existing ids count toward the cap and are never proposed twice, whether
/// they are pending proposals, queue entries or rejected ids.
fn revisioni_giornaliere(
    registro: &Registry,
    coda: &ApprovalQueue,
    giorno: &str,
    cap: usize,
) -> Vec<Proposta> {
    if cap == 0 {
        return Vec::new();
    }
    let prefisso = format!("{ID_PREFIX_REVISIONE}|{giorno}|");
    let mut esistenti: BTreeSet<String> = coda
        .proposte()
        .iter()
        .map(|proposta| proposta.id.clone())
        .chain(coda.voci().iter().map(|voce| voce.id.clone()))
        .chain(coda.rifiutate().iter().cloned())
        .filter(|id| id.starts_with(&prefisso))
        .collect();
    let mut conteggio = esistenti.len();
    let mut nuove = Vec::new();
    for voce in &registro.voci {
        if conteggio >= cap {
            break;
        }
        if voce.stato != Stato::InCorso {
            continue;
        }
        let id = revisione_id(giorno, &voce.progetto, &voce.id);
        if !esistenti.insert(id.clone()) {
            continue;
        }
        conteggio += 1;
        nuove.push(Proposta {
            id,
            sessione: String::new(),
            progetto: voce.progetto.clone(),
            change: voce.id.clone(),
            fetta: String::new(),
            titolo: format!("Revisione giornaliera di {}/{}", voce.progetto, voce.id),
            collisioni_basse: 0,
            collisioni_alte: 0,
        });
    }
    nuove
}

/// Deterministic id of a nightly review: day, project and change.
fn revisione_id(giorno: &str, progetto: &str, change: &str) -> String {
    format!("{ID_PREFIX_REVISIONE}|{giorno}|{progetto}|{change}")
}

/// Copy of `coda` with `nuove` appended to its proposals.
fn con_proposte_aggiunte(
    coda: &ApprovalQueue,
    nuove: &[Proposta],
) -> anyhow::Result<ApprovalQueue> {
    let mut documento = serde_json::to_value(coda)?;
    let mut proposte = documento["proposte"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for proposta in nuove {
        proposte.push(serde_json::to_value(proposta)?);
    }
    documento["proposte"] = serde_json::Value::Array(proposte);
    Ok(serde_json::from_value(documento)?)
}

// ---------------------------------------------------------------------------
// Health ping
// ---------------------------------------------------------------------------

/// Outcome of one health ping, kept as metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EsitoSalute {
    /// The endpoint answered with a 2xx status.
    Ok,
    /// The endpoint answered with a non-success status.
    Http(u16),
    /// The endpoint was unreachable, timed out or the client failed.
    Errore,
}

impl EsitoSalute {
    /// Short history value; never contains the URL or a response body.
    pub fn come_storia(self) -> String {
        match self {
            EsitoSalute::Ok => "ok".to_string(),
            EsitoSalute::Http(stato) => format!("http:{stato}"),
            EsitoSalute::Errore => "errore".to_string(),
        }
    }
}

/// Pings the healthchecks URL of `profile`, if configured, and records the
/// outcome in the queue history. Errors are logged by the caller, never
/// propagated from the HTTP call itself.
async fn salute_notturna(state: &AppState, profile: &str) -> anyhow::Result<()> {
    if state.read_only {
        tracing::debug!(
            target: "server.regia_timers",
            "read-only mode; health ping skipped"
        );
        return Ok(());
    }
    let Some(url) = ping_url(profile) else {
        tracing::debug!(
            target: "server.regia_timers",
            profile,
            "health ping not configured"
        );
        return Ok(());
    };
    let client = reqwest::Client::builder().timeout(TIMEOUT_SALUTE).build();
    let esito = match client {
        Ok(client) => {
            pinga_salute_con(Some(&url), |url| {
                let client = client.clone();
                async move { richiesta_get(&client, &url).await }
            })
            .await
        }
        Err(_) => Some(EsitoSalute::Errore),
    };
    if let Some(esito) = esito {
        tracing::info!(
            target: "server.regia_timers",
            profile,
            esito = %esito.come_storia(),
            "health ping finished"
        );
        registra_salute(&coda_path(profile)?, esito)?;
    }
    Ok(())
}

/// One GET with a timeout. Errors are generic on purpose: a reqwest error can
/// embed the URL, which may carry the healthchecks secret.
async fn richiesta_get(client: &reqwest::Client, url: &str) -> Result<u16, String> {
    match tokio::time::timeout(TIMEOUT_SALUTE, client.get(url).send()).await {
        Ok(Ok(risposta)) => Ok(risposta.status().as_u16()),
        Ok(Err(_)) => Err("errore di trasporto".to_string()),
        Err(_) => Err("timeout".to_string()),
    }
}

/// Pings `url` through `get`, retrying once because GET is idempotent.
///
/// Returns `None` when no URL is configured: the sender is not called at all.
async fn pinga_salute_con<F, Fut>(url: Option<&str>, mut get: F) -> Option<EsitoSalute>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<u16, String>>,
{
    let url = url.map(str::trim).filter(|url| !url.is_empty())?;
    let mut ultimo = EsitoSalute::Errore;
    for tentativo in 0..TENTATIVI_SALUTE {
        match get(url.to_string()).await {
            Ok(stato) if (200..300).contains(&stato) => return Some(EsitoSalute::Ok),
            Ok(stato) => ultimo = EsitoSalute::Http(stato),
            Err(_) => ultimo = EsitoSalute::Errore,
        }
        if tentativo + 1 < TENTATIVI_SALUTE {
            tokio::time::sleep(ATTESA_RETRY_SALUTE).await;
        }
    }
    Some(ultimo)
}

/// Healthchecks URL of `profile`: env override first, then `config.json`.
///
/// The value is never logged. An unreadable or malformed config is simply
/// "not configured".
fn ping_url(profile: &str) -> Option<String> {
    if let Ok(valore) = std::env::var(SALUTE_URL_ENV) {
        let valore = valore.trim();
        if !valore.is_empty() {
            return Some(valore.to_string());
        }
    }
    let path = crate::session::get_app_dir()
        .ok()?
        .join("regia")
        .join(profile)
        .join(CONFIG_FILE);
    let testo = std::fs::read_to_string(path).ok()?;
    let documento: serde_json::Value = serde_json::from_str(&testo).ok()?;
    documento
        .get(SALUTE_CONFIG_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToString::to_string)
}

/// Appends one health outcome to the queue history (already capped by the
/// queue itself) and saves the document.
fn registra_salute(path: &Path, esito: EsitoSalute) -> anyhow::Result<()> {
    let mut coda = carica_coda(path)?;
    coda.registra_evento("salute", "", "", "", "", &esito.come_storia());
    coda.save(path)
}

// ---------------------------------------------------------------------------
// Shared paths
// ---------------------------------------------------------------------------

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
    Ok(crate::session::projects::load_merged(profile)?
        .into_iter()
        .filter(|project| !project.path.is_empty())
        .map(|project| PathBuf::from(project.path))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::registry::{Fetta, Voce, SCHEMA};
    use jiff::civil::{date, time};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn voce(id: &str, progetto: &str, stato: Stato) -> Voce {
        Voce {
            id: id.to_string(),
            progetto: progetto.to_string(),
            progetto_path: format!("/progetti/{progetto}"),
            change_path: String::new(),
            stato,
            tasks_totali: 2,
            tasks_fatte: 1,
            fette: vec![Fetta {
                n: "1.1".to_string(),
                titolo: "Fetta".to_string(),
                fatta: false,
            }],
            fette_bloccate: Vec::new(),
            file: Vec::new(),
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

    fn percorso_temporaneo(nome: &str) -> PathBuf {
        let unico = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|durata| durata.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!(
                "regia-timers-{}-{nome}-{unico}",
                std::process::id()
            ))
            .join(APPROVAZIONI_FILE)
    }

    #[test]
    fn next_run_before_the_hour_is_today() {
        let adesso = date(2026, 12, 12).at(2, 59, 0, 0);
        let prossimo = prossimo_avvio(adesso, time(3, 0, 0, 0)).expect("next run");
        assert_eq!(prossimo, date(2026, 12, 12).at(3, 0, 0, 0));
    }

    #[test]
    fn next_run_after_the_hour_is_tomorrow() {
        let adesso = date(2026, 12, 12).at(3, 1, 0, 0);
        let prossimo = prossimo_avvio(adesso, time(3, 0, 0, 0)).expect("next run");
        assert_eq!(prossimo, date(2026, 12, 13).at(3, 0, 0, 0));
    }

    #[test]
    fn next_run_at_the_exact_hour_is_tomorrow() {
        let adesso = date(2026, 12, 12).at(3, 0, 0, 0);
        let prossimo = prossimo_avvio(adesso, time(3, 0, 0, 0)).expect("next run");
        assert_eq!(prossimo, date(2026, 12, 13).at(3, 0, 0, 0));
    }

    #[test]
    fn next_run_crosses_month_and_year_boundaries() {
        let fine_mese =
            prossimo_avvio(date(2026, 1, 31).at(23, 0, 0, 0), time(3, 0, 0, 0)).expect("next run");
        assert_eq!(fine_mese, date(2026, 2, 1).at(3, 0, 0, 0));

        let fine_anno =
            prossimo_avvio(date(2026, 12, 31).at(23, 0, 0, 0), time(3, 0, 0, 0)).expect("next run");
        assert_eq!(fine_anno, date(2027, 1, 1).at(3, 0, 0, 0));
    }

    #[test]
    fn nightly_proposal_is_created_once_per_change() {
        let registro = registro(vec![
            voce("change-a", "progetto", Stato::InCorso),
            voce("change-b", "progetto", Stato::InCorso),
        ]);
        let coda = ApprovalQueue::default();
        let prime = revisioni_giornaliere(&registro, &coda, "2026-12-12", 2);
        assert_eq!(prime.len(), 2);

        let coda = con_proposte_aggiunte(&coda, &prime).expect("queue with proposals");
        let seconde = revisioni_giornaliere(&registro, &coda, "2026-12-12", 2);
        assert!(seconde.is_empty(), "same day must not duplicate");

        // A new day proposes again.
        let domani = revisioni_giornaliere(&registro, &coda, "2026-12-13", 2);
        assert_eq!(domani.len(), 2);
    }

    #[test]
    fn nightly_proposals_respect_the_daily_cap() {
        let registro = registro(vec![
            voce("change-a", "progetto", Stato::InCorso),
            voce("change-b", "progetto", Stato::InCorso),
            voce("change-c", "progetto", Stato::InCorso),
        ]);
        let coda = ApprovalQueue::default();
        let nuove = revisioni_giornaliere(&registro, &coda, "2026-12-12", 2);
        assert_eq!(nuove.len(), 2);
    }

    #[test]
    fn nightly_cap_counts_proposals_already_queued() {
        let registro = registro(vec![
            voce("change-a", "progetto", Stato::InCorso),
            voce("change-b", "progetto", Stato::InCorso),
        ]);
        let coda = ApprovalQueue::default();
        let prima = revisioni_giornaliere(&registro, &coda, "2026-12-12", 1);
        assert_eq!(prima.len(), 1);
        let coda = con_proposte_aggiunte(&coda, &prima).expect("queue with proposals");

        let dopo = revisioni_giornaliere(&registro, &coda, "2026-12-12", 2);
        assert_eq!(dopo.len(), 1, "one slot left for the second change");
        assert_eq!(dopo[0].change, "change-b");
    }

    #[test]
    fn only_in_progress_changes_are_reviewed() {
        let registro = registro(vec![
            voce("in-corso", "progetto", Stato::InCorso),
            voce("pianificato", "progetto", Stato::Pianificato),
            voce("bloccato", "progetto", Stato::Bloccato),
            voce("fatto", "progetto", Stato::Fatto),
        ]);
        let nuove = revisioni_giornaliere(&registro, &ApprovalQueue::default(), "2026-12-12", 10);
        let changes: Vec<&str> = nuove.iter().map(|p| p.change.as_str()).collect();
        assert_eq!(changes, vec!["in-corso"]);
    }

    #[test]
    fn read_only_writes_nothing() {
        let path = percorso_temporaneo("read-only");
        let registro = registro(vec![voce("change-a", "progetto", Stato::InCorso)]);
        let nuove =
            revisione_notturna_a(&path, &registro, "2026-12-12", 2, true).expect("read-only run");
        assert_eq!(nuove, 0);
        assert!(!path.exists(), "read-only must not create the queue file");
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn writable_run_queues_one_proposal_and_a_history_event() {
        let path = percorso_temporaneo("writable");
        let registro = registro(vec![voce("change-a", "progetto", Stato::InCorso)]);
        let nuove =
            revisione_notturna_a(&path, &registro, "2026-12-12", 2, false).expect("nightly run");
        assert_eq!(nuove, 1);

        let coda = ApprovalQueue::load(&path).expect("saved queue");
        assert_eq!(coda.proposte().len(), 1);
        assert_eq!(coda.storia().len(), 1);
        assert_eq!(coda.storia()[0].evento, "revisione");
        assert_eq!(coda.storia()[0].change, "change-a");
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn health_ping_without_url_is_a_no_op() {
        let mut chiamate = 0;
        let esito = pinga_salute_con(None, |_| {
            chiamate += 1;
            std::future::ready(Ok::<u16, String>(200))
        })
        .await;
        assert_eq!(esito, None);
        assert_eq!(chiamate, 0);

        let mut chiamate = 0;
        let esito = pinga_salute_con(Some("  "), |_| {
            chiamate += 1;
            std::future::ready(Ok::<u16, String>(200))
        })
        .await;
        assert_eq!(esito, None);
        assert_eq!(chiamate, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn http_errors_do_not_propagate_and_are_retried_once() {
        let mut tentativi = 0;
        let esito = pinga_salute_con(Some("http://example.invalid/ping"), |_| {
            tentativi += 1;
            std::future::ready(Err::<u16, String>("errore di trasporto".to_string()))
        })
        .await;
        assert_eq!(esito, Some(EsitoSalute::Errore));
        assert_eq!(tentativi, TENTATIVI_SALUTE as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn health_ping_reports_success_and_http_status() {
        let esito = pinga_salute_con(Some("http://example.invalid/ping"), |_| {
            std::future::ready(Ok::<u16, String>(204))
        })
        .await;
        assert_eq!(esito, Some(EsitoSalute::Ok));

        let esito = pinga_salute_con(Some("http://example.invalid/ping"), |_| {
            std::future::ready(Ok::<u16, String>(503))
        })
        .await;
        assert_eq!(esito, Some(EsitoSalute::Http(503)));
        assert_eq!(EsitoSalute::Http(503).come_storia(), "http:503");
    }
}
