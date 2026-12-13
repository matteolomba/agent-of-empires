//! Cutover from the regia v1 systemd units to the v2 daemon, and its rollback.
//!
//! systemd does not exist on Windows, so every `systemctl` call goes through
//! the [`Comandi`] seam: the real [`Systemctl`] runner only executes on Linux,
//! and tests inject a fake that records the argv. [`pianifica`] is pure and
//! returns the same plan for the same direction; [`esegui`] prints the plan,
//! asks for confirmation, and then reports each step without aborting on the
//! first failure.
//!
//! The v2 daemon has no way to stop one loop: its supervisor tick, timers and
//! import pass live until the daemon's shutdown token is cancelled. A rollback
//! therefore stops the whole daemon unit ([`UNIT_DAEMON`]) before starting the
//! v1 units again, and the plan says so instead of pretending otherwise.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::regia::approvals::{
    ApprovalQueue, MigrationReport, APPROVAZIONI_FILE, SUPERVISORE_FILE,
};

/// regia v1 units the cutover stops and the rollback starts again.
pub const UNIT_V1: &[&str] = &[
    "regia-web.service",
    "regia-attesa.service",
    "regia-revisione.timer",
    "regia-salute.timer",
    "regia-bloccati.timer",
];

/// Unit of the v2 daemon, as documented for `aoe serve --foreground`.
///
/// A daemon started some other way (a bare `aoe serve`, a container) is not
/// covered by this unit: stop it with `aoe serve --stop` before a rollback.
pub const UNIT_DAEMON: &str = "aoe.service";

/// Which way a plan goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direzione {
    /// Import the v1 state, stop the v1 units, keep the v2 daemon running.
    Cutover,
    /// Stop the v2 daemon (and with it every v2 loop) and start v1 again.
    Rollback,
}

impl Direzione {
    /// Lower-case name used in the plan header and reports.
    pub fn nome(self) -> &'static str {
        match self {
            Direzione::Cutover => "cutover",
            Direzione::Rollback => "rollback",
        }
    }
}

/// Seam over command execution: the real `systemctl`, or a fake in tests.
pub trait Comandi {
    /// Runs one argv and returns its output on success.
    fn esegui(&mut self, cmd: &[&str]) -> Result<String>;
}

/// Real runner: `systemctl` through the OS, only on Linux.
#[derive(Debug, Default, Clone, Copy)]
pub struct Systemctl;

impl Comandi for Systemctl {
    fn esegui(&mut self, cmd: &[&str]) -> Result<String> {
        let (programma, argomenti) = cmd.split_first().context("empty command: nothing to run")?;
        if *programma != "systemctl" {
            bail!(
                "unsupported command: {} (only systemctl runs here)",
                cmd.join(" ")
            );
        }
        if !cfg!(target_os = "linux") {
            bail!(
                "systemctl only exists on Linux: command not run: {}",
                cmd.join(" ")
            );
        }
        let output = std::process::Command::new(*programma)
            .args(argomenti)
            .output()
            .with_context(|| format!("running {}", cmd.join(" ")))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            let dettaglio = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            bail!("{} failed ({}): {dettaglio}", cmd.join(" "), output.status);
        }
        let testo = if stdout.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Ok(testo.to_string())
    }
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

/// Where a cutover imports the v1 state from and to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Migrazione {
    sorgente: PathBuf,
    destinazione: PathBuf,
}

/// What [`esegui`] must actually do after confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Azione {
    Cutover { migrazione: Migrazione },
    Rollback,
}

/// One plan: the printable steps, the regia v1 units, and the action behind it.
///
/// `passi` is the human-readable plan printed before anything runs; `unit_v1`
/// is the same unit list the executor iterates. Build it with [`pianifica`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piano {
    /// Ordered, human-readable steps, printed before anything runs.
    pub passi: Vec<String>,
    /// regia v1 units the plan stops (cutover) or starts again (rollback).
    pub unit_v1: Vec<String>,
    azione: Azione,
}

impl Piano {
    /// Direction this plan was built for.
    pub fn direzione(&self) -> Direzione {
        match &self.azione {
            Azione::Cutover { .. } => Direzione::Cutover,
            Azione::Rollback => Direzione::Rollback,
        }
    }

    /// Replaces where a cutover imports the v1 state from and to.
    ///
    /// It is a no-op on a rollback plan, which never touches the v1 state:
    /// `supervisore.json` is left in place for the v1 units to read again.
    pub fn con_migrazione(
        mut self,
        sorgente: impl Into<PathBuf>,
        destinazione: impl Into<PathBuf>,
    ) -> Self {
        if let Azione::Cutover { migrazione } = &mut self.azione {
            *migrazione = Migrazione {
                sorgente: sorgente.into(),
                destinazione: destinazione.into(),
            };
            let testo = passo_migrazione(migrazione);
            if let Some(primo) = self.passi.first_mut() {
                *primo = testo;
            }
        }
        self
    }
}

/// Directory of the v1 regia state: `~/.local/state/regia`.
fn cartella_stato_v1() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("regia")
}

/// Default v1 state file: `~/.local/state/regia/supervisore.json`.
pub fn supervisore_v1_predefinito() -> PathBuf {
    cartella_stato_v1().join(SUPERVISORE_FILE)
}

fn passo_migrazione(migrazione: &Migrazione) -> String {
    format!(
        "migra {} in {} (idempotente)",
        migrazione.sorgente.display(),
        migrazione.destinazione.display()
    )
}

/// Builds the deterministic plan for `direzione`.
///
/// Cutover imports the v1 state, disables the v1 units and leaves the v2
/// daemon running. Rollback stops the daemon (the only way to stop the v2
/// loops) and enables the v1 units again. The default migration paths are the
/// v1 state directory; the CLI points the destination at the profile's
/// `approvazioni.json` with [`Piano::con_migrazione`].
pub fn pianifica(direzione: Direzione) -> Piano {
    let unit_v1: Vec<String> = UNIT_V1.iter().map(|unit| (*unit).to_string()).collect();
    match direzione {
        Direzione::Cutover => {
            let migrazione = Migrazione {
                sorgente: supervisore_v1_predefinito(),
                destinazione: cartella_stato_v1().join(APPROVAZIONI_FILE),
            };
            let mut passi = vec![passo_migrazione(&migrazione)];
            passi.extend(
                unit_v1
                    .iter()
                    .map(|unit| format!("systemctl --user disable --now {unit}")),
            );
            passi.push(format!("lascia attivo il daemon fork ({UNIT_DAEMON})"));
            Piano {
                passi,
                unit_v1,
                azione: Azione::Cutover { migrazione },
            }
        }
        Direzione::Rollback => {
            let mut passi = vec![format!(
                "systemctl --user stop {UNIT_DAEMON} (ferma i loop v2: il daemon non ha uno stop per singolo loop)"
            )];
            passi.extend(
                unit_v1
                    .iter()
                    .map(|unit| format!("systemctl --user enable --now {unit}")),
            );
            Piano {
                passi,
                unit_v1,
                azione: Azione::Rollback,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// Outcome of one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Esito {
    /// The step ran; carries the runner output or a short summary.
    Ok(String),
    /// The step failed; carries the error text.
    Errore(String),
}

/// What one attempted step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsitoPasso {
    /// The step or command that ran.
    pub passo: String,
    /// Its outcome.
    pub esito: Esito,
}

/// Step-by-step outcome of [`esegui`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rapporto {
    /// One entry per attempted step, in plan order.
    pub passi: Vec<EsitoPasso>,
    /// True when the confirmation was refused, so nothing ran.
    pub annullato: bool,
}

impl Rapporto {
    /// Number of failed steps.
    pub fn falliti(&self) -> usize {
        self.passi
            .iter()
            .filter(|passo| matches!(&passo.esito, Esito::Errore(_)))
            .count()
    }

    /// True when the plan was confirmed and every attempted step succeeded.
    pub fn riuscito(&self) -> bool {
        !self.annullato && self.falliti() == 0
    }

    /// Descriptions of the failed steps, in plan order.
    pub fn descrizioni_fallite(&self) -> Vec<&str> {
        self.passi
            .iter()
            .filter(|passo| matches!(&passo.esito, Esito::Errore(_)))
            .map(|passo| passo.passo.as_str())
            .collect()
    }
}

/// Prints the plan, asks `conferma`, and only then runs it.
///
/// A refused confirmation returns an [`Rapporto`] with `annullato` set and no
/// steps, without touching the runner. Once confirmed, every step is attempted
/// even when an earlier one failed: the report keeps one entry per step and
/// lists the failures, and the caller decides how loud to be about them.
pub fn esegui(
    piano: &Piano,
    comandi: &mut dyn Comandi,
    conferma: impl FnOnce(&Piano) -> bool,
) -> Result<Rapporto> {
    stampa_piano(piano);
    if !conferma(piano) {
        return Ok(Rapporto {
            passi: Vec::new(),
            annullato: true,
        });
    }

    let mut rapporto = Rapporto::default();
    match &piano.azione {
        Azione::Cutover { migrazione } => {
            let esito = match migra_stato(&migrazione.sorgente, &migrazione.destinazione) {
                Ok(report) if report.is_noop() => Esito::Ok("nothing new to import".to_string()),
                Ok(report) => Esito::Ok(format!(
                    "proposte {} · voci {} · eventi {} · snapshot {}",
                    report.proposte, report.voci, report.eventi, report.snapshot
                )),
                Err(errore) => Esito::Errore(format!("{errore:#}")),
            };
            rapporto.passi.push(EsitoPasso {
                passo: passo_migrazione(migrazione),
                esito,
            });
            for unit in &piano.unit_v1 {
                esegui_comando(
                    comandi,
                    &["systemctl", "--user", "disable", "--now", unit],
                    &mut rapporto,
                );
            }
        }
        Azione::Rollback => {
            esegui_comando(
                comandi,
                &["systemctl", "--user", "stop", UNIT_DAEMON],
                &mut rapporto,
            );
            for unit in &piano.unit_v1 {
                esegui_comando(
                    comandi,
                    &["systemctl", "--user", "enable", "--now", unit],
                    &mut rapporto,
                );
            }
        }
    }
    Ok(rapporto)
}

fn stampa_piano(piano: &Piano) {
    println!("Piano {}:", piano.direzione().nome());
    for (indice, passo) in piano.passi.iter().enumerate() {
        println!("  {}. {passo}", indice + 1);
    }
}

fn esegui_comando(comandi: &mut dyn Comandi, cmd: &[&str], rapporto: &mut Rapporto) {
    let descrizione = cmd.join(" ");
    let esito = match comandi.esegui(cmd) {
        Ok(output) if output.trim().is_empty() => Esito::Ok("ok".to_string()),
        Ok(output) => Esito::Ok(output.trim().to_string()),
        Err(errore) => Esito::Errore(format!("{errore:#}")),
    };
    rapporto.passi.push(EsitoPasso {
        passo: descrizione,
        esito,
    });
}

/// Imports a v1 `supervisore.json` into `destinazione`, idempotently.
///
/// A missing source is a no-op: a fresh v2 install has no v1 state to import.
/// Existing destination entries win, so a second run imports nothing and does
/// not rewrite the file. The destination directory is created when needed.
pub fn migra_stato(sorgente: &Path, destinazione: &Path) -> Result<MigrationReport> {
    if !sorgente.is_file() {
        return Ok(MigrationReport::default());
    }
    let mut coda = if destinazione.is_file() {
        ApprovalQueue::load(destinazione)?
    } else {
        ApprovalQueue::default()
    };
    let report = coda.migra_da_supervisore(sorgente)?;
    if !report.is_noop() {
        if let Some(parent) = destinazione.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        coda.save(destinazione)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Runner that records every argv and can fail selected commands.
    #[derive(Default)]
    struct Finto {
        comandi: Vec<Vec<String>>,
        fallisci: Vec<String>,
    }

    impl Comandi for Finto {
        fn esegui(&mut self, cmd: &[&str]) -> Result<String> {
            let cmd: Vec<String> = cmd.iter().map(|voce| (*voce).to_string()).collect();
            let riga = cmd.join(" ");
            self.comandi.push(cmd);
            if self.fallisci.iter().any(|fallito| fallito == &riga) {
                bail!("comando finto fallito: {riga}");
            }
            Ok(format!("ok {riga}"))
        }
    }

    fn scrivi_supervisore(dir: &Path) -> PathBuf {
        let path = dir.join(SUPERVISORE_FILE);
        let contenuto = r#"{
  "proposte": [
    {"id": "s1|c|1", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "1", "titolo": "T", "collisioni_basse": 0, "collisioni_alte": 2}
  ],
  "coda": [
    {"id": "s1|c|0", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "0", "titolo": "T0", "testo": "vai", "stato": "approvata", "approvata_il": "2026-01-01T00:00:00+00:00", "tentativi": 1, "ultimo_esito": "inviato"}
  ],
  "rifiutate": ["vecchia"],
  "storia": [
    {"quando": "2026-01-01T00:00:00+00:00", "evento": "approvazione", "sessione": "s1", "progetto": "p", "change": "c", "fetta": "1", "esito": "approvata"}
  ]
}"#;
        fs::write(&path, contenuto).unwrap();
        path
    }

    #[test]
    fn piano_cutover_deterministico() {
        let piano = pianifica(Direzione::Cutover);

        assert_eq!(piano, pianifica(Direzione::Cutover));
        assert_eq!(piano.direzione(), Direzione::Cutover);
        assert_eq!(
            piano.unit_v1,
            UNIT_V1
                .iter()
                .map(|unit| (*unit).to_string())
                .collect::<Vec<_>>()
        );
        assert!(piano.passi[0].starts_with("migra "));
        assert!(piano.passi[0].ends_with("(idempotente)"));
        for unit in UNIT_V1 {
            assert!(
                piano
                    .passi
                    .contains(&format!("systemctl --user disable --now {unit}")),
                "missing disable of {unit}: {:?}",
                piano.passi
            );
        }
        assert!(piano
            .passi
            .last()
            .unwrap()
            .contains("lascia attivo il daemon fork"));
        assert!(!piano.passi.iter().any(|passo| passo.contains("enable")));
    }

    #[test]
    fn piano_rollback_deterministico() {
        let piano = pianifica(Direzione::Rollback);

        assert_eq!(piano, pianifica(Direzione::Rollback));
        assert_eq!(piano.direzione(), Direzione::Rollback);
        assert_eq!(piano.unit_v1.len(), UNIT_V1.len());
        assert_eq!(
            piano.passi[0],
            format!(
                "systemctl --user stop {UNIT_DAEMON} (ferma i loop v2: il daemon non ha uno stop per singolo loop)"
            )
        );
        for unit in UNIT_V1 {
            assert!(
                piano
                    .passi
                    .contains(&format!("systemctl --user enable --now {unit}")),
                "missing enable of {unit}: {:?}",
                piano.passi
            );
        }
        assert!(!piano.passi.iter().any(|passo| passo.contains("disable")));
        assert!(!piano.passi.iter().any(|passo| passo.starts_with("migra ")));
    }

    #[test]
    fn pianifica_ignora_la_migrazione_nel_rollback() {
        let piano =
            pianifica(Direzione::Rollback).con_migrazione("/src/supervisore.json", "/dst/a.json");
        assert_eq!(piano, pianifica(Direzione::Rollback));
    }

    #[test]
    fn conferma_rifiutata_non_esegue_niente() {
        let dir = tempdir().unwrap();
        let piano = pianifica(Direzione::Cutover).con_migrazione(
            dir.path().join(SUPERVISORE_FILE),
            dir.path().join("profilo").join(APPROVAZIONI_FILE),
        );
        let mut finto = Finto::default();

        let rapporto = esegui(&piano, &mut finto, |_| false).unwrap();

        assert!(rapporto.annullato);
        assert!(rapporto.passi.is_empty());
        assert!(!rapporto.riuscito());
        assert!(finto.comandi.is_empty(), "no command on a refusal");
    }

    #[test]
    fn cutover_migra_e_disabilita_le_unit_v1() {
        let dir = tempdir().unwrap();
        let sorgente = scrivi_supervisore(dir.path());
        let destinazione = dir.path().join("profilo").join(APPROVAZIONI_FILE);
        let piano = pianifica(Direzione::Cutover).con_migrazione(&sorgente, &destinazione);
        let mut finto = Finto::default();

        let rapporto = esegui(&piano, &mut finto, |_| true).unwrap();

        assert!(rapporto.riuscito(), "{rapporto:?}");
        assert_eq!(finto.comandi.len(), UNIT_V1.len());
        for (comando, unit) in finto.comandi.iter().zip(UNIT_V1) {
            assert_eq!(
                comando,
                &["systemctl", "--user", "disable", "--now", unit]
                    .map(str::to_string)
                    .to_vec()
            );
        }
        assert!(
            !finto
                .comandi
                .iter()
                .any(|comando| comando.contains(&UNIT_DAEMON.to_string())),
            "cutover leaves the v2 daemon running"
        );

        let coda = ApprovalQueue::load(&destinazione).unwrap();
        assert_eq!(coda.proposte().len(), 1);
        assert_eq!(coda.voci().len(), 1);
        assert_eq!(coda.storia().len(), 1);
        assert_eq!(coda.rifiutate(), ["vecchia".to_string()]);
    }

    #[test]
    fn migrazione_idempotente_con_fixture() {
        let dir = tempdir().unwrap();
        let sorgente = scrivi_supervisore(dir.path());
        let destinazione = dir.path().join("profilo").join(APPROVAZIONI_FILE);

        let primo = migra_stato(&sorgente, &destinazione).unwrap();
        assert_eq!(
            primo,
            MigrationReport {
                proposte: 1,
                voci: 1,
                eventi: 1,
                snapshot: 0,
            }
        );
        let coda = ApprovalQueue::load(&destinazione).unwrap();

        let secondo = migra_stato(&sorgente, &destinazione).unwrap();
        assert!(secondo.is_noop(), "second import has nothing new");
        assert_eq!(ApprovalQueue::load(&destinazione).unwrap(), coda);
        assert_eq!(
            fs::read_dir(destinazione.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn migrazione_senza_sorgente_e_noop() {
        let dir = tempdir().unwrap();
        let destinazione = dir.path().join(APPROVAZIONI_FILE);

        let report = migra_stato(&dir.path().join(SUPERVISORE_FILE), &destinazione).unwrap();

        assert!(report.is_noop());
        assert!(!destinazione.exists());
    }

    #[test]
    fn errore_di_un_passo_non_ferma_gli_altri() {
        let dir = tempdir().unwrap();
        let sorgente = scrivi_supervisore(dir.path());
        let destinazione = dir.path().join(APPROVAZIONI_FILE);
        let rotto = "systemctl --user disable --now regia-attesa.service".to_string();
        let mut finto = Finto {
            fallisci: vec![rotto.clone()],
            ..Finto::default()
        };
        let piano = pianifica(Direzione::Cutover).con_migrazione(&sorgente, &destinazione);

        let rapporto = esegui(&piano, &mut finto, |_| true).unwrap();

        assert_eq!(rapporto.falliti(), 1);
        assert_eq!(rapporto.descrizioni_fallite(), [rotto.as_str()]);
        assert!(!rapporto.riuscito());
        assert_eq!(finto.comandi.len(), UNIT_V1.len(), "every unit attempted");
        assert!(finto
            .comandi
            .last()
            .unwrap()
            .contains(&"regia-bloccati.timer".to_string()));
        assert!(destinazione.exists(), "migration still ran");
    }

    #[test]
    fn errore_di_migrazione_riportato_senza_panic() {
        let dir = tempdir().unwrap();
        let sorgente = dir.path().join(SUPERVISORE_FILE);
        fs::write(&sorgente, "{non json").unwrap();
        let piano = pianifica(Direzione::Cutover)
            .con_migrazione(&sorgente, dir.path().join(APPROVAZIONI_FILE));
        let mut finto = Finto::default();

        let rapporto = esegui(&piano, &mut finto, |_| true).unwrap();

        assert_eq!(rapporto.falliti(), 1);
        assert!(rapporto.descrizioni_fallite()[0].starts_with("migra "));
        assert_eq!(finto.comandi.len(), UNIT_V1.len(), "units still processed");
    }

    #[test]
    fn rollback_ferma_il_daemon_e_riaccende_v1() {
        let piano = pianifica(Direzione::Rollback);
        let mut finto = Finto::default();

        let rapporto = esegui(&piano, &mut finto, |_| true).unwrap();

        assert!(rapporto.riuscito(), "{rapporto:?}");
        assert_eq!(
            finto.comandi[0],
            ["systemctl", "--user", "stop", UNIT_DAEMON]
                .map(str::to_string)
                .to_vec()
        );
        assert_eq!(finto.comandi.len(), UNIT_V1.len() + 1);
        for (comando, unit) in finto.comandi[1..].iter().zip(UNIT_V1) {
            assert_eq!(
                comando,
                &["systemctl", "--user", "enable", "--now", unit]
                    .map(str::to_string)
                    .to_vec()
            );
        }
    }

    #[test]
    fn runner_reale_rifiuta_comandi_non_systemctl_e_vuoti() {
        let mut runner = Systemctl;
        assert!(runner.esegui(&[]).is_err());
        assert!(runner.esegui(&["echo", "ciao"]).is_err());
    }
}
