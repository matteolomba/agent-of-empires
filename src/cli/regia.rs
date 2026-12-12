//! `aoe regia` subcommands: guided setup and configuration scan.
//!
//! Setup detects the environment, renders the proposal and only then asks to
//! write `<app_dir>/regia/<profile>/config.json` (atomically, via a temporary
//! file and a rename). Scan reports secret-like key names and never a value.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::regia::approvals::APPROVAZIONI_FILE;
use crate::regia::cutover::{
    esegui, pianifica, supervisore_v1_predefinito, Comandi, Direzione, Esito, Piano, Rapporto,
    Systemctl,
};
use crate::regia::setup::{
    migra_v1, proponi_config, rileva, scansiona, Ambiente, ConfigProposta, Segnalazione,
    PORTA_PREDEFINITA,
};

/// Configuration file name inside a regia profile directory.
pub const CONFIG_FILE: &str = "config.json";

/// Subcommands of `aoe regia`.
#[derive(Subcommand)]
pub enum RegiaCommand {
    /// Detect the environment, show the proposed configuration, and write it
    /// only after confirmation
    Setup(SetupArgs),

    /// Scan configuration files for secret-like key names (values are never
    /// printed)
    Scan(ScanArgs),

    /// Import the regia v1 state and stop its units, or roll back to them
    Cutover(CutoverArgs),
}

/// Options of `aoe regia setup`.
#[derive(Args)]
pub struct SetupArgs {
    /// Write the configuration without asking for confirmation
    #[arg(long)]
    yes: bool,

    /// Root to propose; repeatable. Defaults to the current directory
    #[arg(long = "root", value_name = "PATH")]
    root: Vec<PathBuf>,

    /// Read the regia v1 configuration (port, token presence, default root)
    /// and propose it. A token value is never read: pass it in the daemon
    /// environment instead
    #[arg(long)]
    from_v1: bool,
}

/// Options of `aoe regia scan`.
#[derive(Args)]
pub struct ScanArgs {
    /// Root to scan; repeatable. Defaults to the roots in the regia configuration
    #[arg(long = "root", value_name = "PATH")]
    root: Vec<PathBuf>,
}

/// Options of `aoe regia cutover`.
#[derive(Args)]
pub struct CutoverArgs {
    /// Stop the v2 daemon and bring the regia v1 units back
    #[arg(long)]
    rollback: bool,

    /// Apply the plan without asking for confirmation
    #[arg(long)]
    yes: bool,
}

/// Persisted regia configuration.
///
/// Defaults are documented and applied on read: an empty `radici` list, the
/// board port [`PORTA_PREDEFINITA`] (8799), and no `omp` or `herdr` path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegiaConfig {
    /// Roots the board scans.
    #[serde(default)]
    pub radici: Vec<PathBuf>,
    /// Port the board listens on.
    #[serde(default = "porta_predefinita")]
    pub porta: u16,
    /// Path of the `omp` executable, when known.
    #[serde(default)]
    pub omp: Option<PathBuf>,
    /// Path of the `herdr` executable, when known.
    #[serde(default)]
    pub herdr: Option<PathBuf>,
}

fn porta_predefinita() -> u16 {
    PORTA_PREDEFINITA
}

impl Default for RegiaConfig {
    fn default() -> Self {
        Self {
            radici: Vec::new(),
            porta: PORTA_PREDEFINITA,
            omp: None,
            herdr: None,
        }
    }
}

impl RegiaConfig {
    /// Turn a rendered proposal into the configuration to persist.
    fn da_proposta(proposta: &ConfigProposta) -> Self {
        Self {
            radici: proposta.radici.clone(),
            porta: proposta.porta,
            omp: proposta.omp.clone(),
            herdr: proposta.herdr.clone(),
        }
    }

    /// Read and validate a configuration file.
    fn carica(percorso: &Path) -> Result<Self> {
        let testo = fs::read_to_string(percorso)
            .with_context(|| format!("reading regia configuration {}", percorso.display()))?;
        serde_json::from_str(&testo)
            .with_context(|| format!("parsing regia configuration {}", percorso.display()))
    }
}

/// Where a profile keeps its regia configuration.
fn percorso_config(app_dir: &Path, profile: &str) -> PathBuf {
    app_dir.join("regia").join(profile).join(CONFIG_FILE)
}

/// Outcome of a setup run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EsitoSetup {
    /// The configuration was written to this path.
    Scritto(PathBuf),
    /// The person did not confirm; nothing was written.
    Annullato,
}

/// Entry point wired into the CLI dispatch.
pub fn run(profile: &str, command: RegiaCommand) -> Result<()> {
    let app_dir = crate::session::get_app_dir_path()?;
    let profile_name = crate::session::get_profile_dir_path(profile)?
        .file_name()
        .map(|nome| nome.to_string_lossy().into_owned())
        .context("profile directory has no name")?;
    let percorso = percorso_config(&app_dir, &profile_name);
    match command {
        RegiaCommand::Setup(args) => run_setup(&percorso, args),
        RegiaCommand::Scan(args) => run_scan(&percorso, args),
        RegiaCommand::Cutover(args) => run_cutover(&percorso, args),
    }
}

fn run_setup(percorso: &Path, args: SetupArgs) -> Result<()> {
    let mut radici_candidate = if args.root.is_empty() {
        vec![std::env::current_dir().context("reading the current directory")?]
    } else {
        args.root
    };
    let mut porta = None;
    if args.from_v1 {
        let home = dirs::home_dir().context("cannot find the home directory")?;
        let v1 = migra_v1(&home.join(".config").join("systemd").join("user"), &home);
        radici_candidate.extend(v1.radici.clone());
        porta = v1.porta;
        if v1.token_presente {
            println!(
                "note: the v1 board used a token; its value is not read - pass it in the daemon environment"
            );
        }
    }
    let ambiente = rileva(&radici_candidate);
    let stdin_tty = io::stdin().is_terminal();
    match esegui_setup(
        percorso,
        &ambiente,
        porta,
        args.yes,
        stdin_tty,
        leggi_conferma,
    )? {
        EsitoSetup::Scritto(percorso) => {
            println!("regia configuration written to {}", percorso.display())
        }
        EsitoSetup::Annullato => println!("cancelled: nothing was written"),
    }
    Ok(())
}

/// Render the proposal, decide whether to persist it, and write it atomically.
///
/// The proposal always comes first. A write needs either `yes` or an
/// interactive stdin whose confirmation returns true; a non-interactive stdin
/// without `yes` is an error and writes nothing.
fn esegui_setup(
    percorso: &Path,
    ambiente: &Ambiente,
    porta: Option<u16>,
    yes: bool,
    stdin_tty: bool,
    leggi_conferma: impl FnOnce() -> Result<bool>,
) -> Result<EsitoSetup> {
    let mut proposta = proponi_config(ambiente);
    if let Some(porta) = porta {
        proposta.porta = porta;
    }
    print!("{}", proposta.render());

    let confermato = if yes {
        true
    } else if stdin_tty {
        leggi_conferma()?
    } else {
        bail!("standard input is not a terminal: rerun with --yes to write the configuration");
    };
    if !confermato {
        return Ok(EsitoSetup::Annullato);
    }

    let config = RegiaConfig::da_proposta(&proposta);
    scrivi_config_atomica(percorso, &config)?;
    Ok(EsitoSetup::Scritto(percorso.to_path_buf()))
}

/// Ask for confirmation of a setup write.
fn leggi_conferma() -> Result<bool> {
    chiedi_conferma("Write this configuration?")
}

/// Ask a yes/no question on an interactive stdin.
fn chiedi_conferma(domanda: &str) -> Result<bool> {
    print!("{domanda} [y/N] ");
    io::stdout().flush()?;
    let mut risposta = String::new();
    io::stdin().lock().read_line(&mut risposta)?;
    let risposta = risposta.trim().to_ascii_lowercase();
    Ok(matches!(risposta.as_str(), "y" | "yes" | "s" | "si" | "sì"))
}

/// Write the configuration through a temporary file in the same directory and
/// a rename, so a reader never sees a half-written file.
fn scrivi_config_atomica(percorso: &Path, config: &RegiaConfig) -> Result<()> {
    let contenuto = serde_json::to_string_pretty(config)?;
    let parent = percorso
        .parent()
        .context("regia configuration path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let nome = percorso
        .file_name()
        .and_then(|nome| nome.to_str())
        .unwrap_or(CONFIG_FILE);
    let temporaneo = parent.join(format!(".{nome}.{}.tmp", std::process::id()));

    let esito = (|| -> Result<()> {
        let mut file = fs::File::create(&temporaneo)
            .with_context(|| format!("creating {}", temporaneo.display()))?;
        file.write_all(contenuto.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporaneo, percorso).with_context(|| {
            format!(
                "renaming {} to {}",
                temporaneo.display(),
                percorso.display()
            )
        })?;
        Ok(())
    })();

    if esito.is_err() {
        let _ = fs::remove_file(&temporaneo);
    }
    esito
}

/// Import (or roll back) the regia v1 automation and report every step.
///
/// Cutover imports the v1 supervisor state into this profile's
/// `approvazioni.json` and disables the v1 units; the v2 daemon keeps running.
/// Rollback stops the v2 daemon (the only way to stop its loops) and enables
/// the v1 units again.
fn run_cutover(percorso_config: &Path, args: CutoverArgs) -> Result<()> {
    let direzione = if args.rollback {
        Direzione::Rollback
    } else {
        Direzione::Cutover
    };
    let piano = match direzione {
        Direzione::Cutover => pianifica(direzione).con_migrazione(
            supervisore_v1_predefinito(),
            percorso_config.with_file_name(APPROVAZIONI_FILE),
        ),
        Direzione::Rollback => pianifica(direzione),
    };
    let stdin_tty = io::stdin().is_terminal();
    let mut comandi = Systemctl;
    let rapporto = esegui_cutover(&piano, args.yes, stdin_tty, &mut comandi, || {
        chiedi_conferma("Apply this plan?")
    })?;
    stampa_rapporto(&rapporto)
}

/// Print, confirm and run a plan; a non-interactive stdin needs `--yes`.
///
/// The guard runs before any action: without a terminal and without `--yes`
/// this returns an error and the runner sees no command.
fn esegui_cutover(
    piano: &Piano,
    yes: bool,
    stdin_tty: bool,
    comandi: &mut dyn Comandi,
    conferma: impl FnOnce() -> Result<bool>,
) -> Result<Rapporto> {
    if !yes && !stdin_tty {
        bail!("standard input is not a terminal: rerun with --yes to apply the plan");
    }
    let mut errore_conferma = None;
    let rapporto = esegui(piano, comandi, |_| {
        if yes {
            return true;
        }
        match conferma() {
            Ok(confermato) => confermato,
            Err(errore) => {
                errore_conferma = Some(errore);
                false
            }
        }
    })?;
    if let Some(errore) = errore_conferma {
        return Err(errore);
    }
    Ok(rapporto)
}

/// Print the step report and turn failures into an error.
fn stampa_rapporto(rapporto: &Rapporto) -> Result<()> {
    if rapporto.annullato {
        println!("cancelled: nothing was done");
        return Ok(());
    }
    for passo in &rapporto.passi {
        match &passo.esito {
            Esito::Ok(dettaglio) => println!("ok   {}\t{dettaglio}", passo.passo),
            Esito::Errore(errore) => println!("FAIL {}\t{errore}", passo.passo),
        }
    }
    let falliti = rapporto.falliti();
    if falliti == 0 {
        println!("done: {} step(s) succeeded", rapporto.passi.len());
        Ok(())
    } else {
        bail!("{falliti} of {} step(s) failed", rapporto.passi.len())
    }
}

fn run_scan(percorso: &Path, args: ScanArgs) -> Result<()> {
    let radici = if args.root.is_empty() {
        if !percorso.exists() {
            bail!(
                "no --root given and no regia configuration at {}; run `aoe regia setup`",
                percorso.display()
            );
        }
        RegiaConfig::carica(percorso)?.radici
    } else {
        args.root
    };
    if radici.is_empty() {
        bail!("no roots to scan: pass --root or run `aoe regia setup`");
    }
    let segnalazioni = scansiona(&radici);
    print!("{}", render_tabella(&segnalazioni));
    Ok(())
}

/// Render findings as a path/key/type table. Values are not part of
/// [`Segnalazione`], so they cannot appear here.
fn render_tabella(segnalazioni: &[Segnalazione]) -> String {
    let mut out = String::from("PERCORSO\tCHIAVE\tTIPO\n");
    for segnalazione in segnalazioni {
        out.push_str(&format!(
            "{}\t{}\t{}\n",
            segnalazione.percorso.display(),
            segnalazione.chiave,
            segnalazione.tipo_problema
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::cutover::{UNIT_DAEMON, UNIT_V1};

    fn ambiente(radici: &[&str], omp: Option<&str>) -> Ambiente {
        Ambiente {
            omp: omp.map(PathBuf::from),
            herdr: None,
            radici: radici.iter().map(PathBuf::from).collect(),
        }
    }

    fn percorso_in(app: &Path) -> PathBuf {
        percorso_config(app, "test")
    }

    #[test]
    fn il_percorso_della_config_e_per_profilo() {
        assert_eq!(
            percorso_config(Path::new("/app"), "lavoro"),
            Path::new("/app/regia/lavoro/config.json")
        );
    }

    #[test]
    fn la_proposta_non_scrive_e_l_annullo_non_crea_cartelle() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let ambiente = ambiente(&["/progetto"], Some("/usr/bin/omp"));

        let esito = esegui_setup(&percorso, &ambiente, None, false, true, || Ok(false))
            .expect("setup runs");

        assert_eq!(esito, EsitoSetup::Annullato);
        assert!(!radice.path().join("regia").exists());
        assert!(!percorso.exists());
    }

    #[test]
    fn senza_yes_e_senza_tty_non_scrive() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let ambiente = ambiente(&["/progetto"], None);

        let errore = esegui_setup(&percorso, &ambiente, None, false, false, || {
            panic!("confirmation must not be read without a terminal")
        })
        .expect_err("non-interactive stdin without --yes must fail");

        assert!(errore.to_string().contains("--yes"), "{errore}");
        assert!(!radice.path().join("regia").exists());
        assert!(!percorso.exists());
    }

    #[test]
    fn yes_scrive_il_json_atteso() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let ambiente = ambiente(&["/uno", "/due"], Some("/usr/bin/omp"));

        let esito = esegui_setup(&percorso, &ambiente, None, true, false, || {
            panic!("--yes must not ask")
        })
        .expect("setup writes");

        assert_eq!(esito, EsitoSetup::Scritto(percorso.clone()));
        assert_eq!(
            RegiaConfig::carica(&percorso).unwrap(),
            RegiaConfig {
                radici: vec![PathBuf::from("/uno"), PathBuf::from("/due")],
                porta: PORTA_PREDEFINITA,
                omp: Some(PathBuf::from("/usr/bin/omp")),
                herdr: None,
            }
        );

        let valore: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&percorso).unwrap()).unwrap();
        assert_eq!(valore["porta"], serde_json::json!(8799));
        assert_eq!(valore["radici"], serde_json::json!(["/uno", "/due"]));
        assert_eq!(valore["omp"], serde_json::json!("/usr/bin/omp"));
        assert!(valore["herdr"].is_null());

        let residui: Vec<_> = fs::read_dir(percorso.parent().unwrap())
            .unwrap()
            .map(|voce| voce.unwrap().file_name())
            .filter(|nome| nome.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            residui.is_empty(),
            "temporary file left behind: {residui:?}"
        );
    }

    #[test]
    fn la_porta_migrata_dalla_v1_vince_sulla_predefinita() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let ambiente = ambiente(&["/progetto"], None);

        let esito = esegui_setup(&percorso, &ambiente, Some(9123), true, false, || {
            panic!("--yes must not ask")
        })
        .expect("setup writes");

        assert_eq!(esito, EsitoSetup::Scritto(percorso.clone()));
        assert_eq!(RegiaConfig::carica(&percorso).unwrap().porta, 9123);
    }

    #[test]
    fn scan_e_deterministico_e_non_stampa_valori() {
        let radice = tempfile::tempdir().unwrap();
        let progetto = radice.path().join("progetto");
        fs::create_dir_all(&progetto).unwrap();
        fs::write(
            progetto.join("settings.json"),
            r#"{"api_key":"valore-molto-segreto","token_url":"https://example.com","access_token":""}"#,
        )
        .unwrap();

        let prima = render_tabella(&scansiona(std::slice::from_ref(&progetto)));
        let seconda = render_tabella(&scansiona(std::slice::from_ref(&progetto)));

        assert_eq!(prima, seconda);
        assert!(prima.contains("settings.json"));
        assert!(prima.contains("api_key"));
        assert!(prima.contains("secret-like key with a value"));
        assert!(!prima.contains("valore-molto-segreto"));
    }

    #[test]
    fn scan_senza_segnalazioni_resta_una_tabella_valida() {
        let radice = tempfile::tempdir().unwrap();
        assert_eq!(
            render_tabella(&scansiona(&[radice.path().to_path_buf()])),
            "PERCORSO\tCHIAVE\tTIPO\n"
        );
    }

    /// Runner that records every argv.
    #[derive(Default)]
    struct Finto {
        comandi: Vec<Vec<String>>,
    }

    impl Comandi for Finto {
        fn esegui(&mut self, cmd: &[&str]) -> Result<String> {
            self.comandi
                .push(cmd.iter().map(|voce| (*voce).to_string()).collect());
            Ok("ok".to_string())
        }
    }

    fn piano_cutover(radice: &Path, percorso: &Path) -> Piano {
        pianifica(Direzione::Cutover).con_migrazione(
            radice.join("supervisore.json"),
            percorso.with_file_name(APPROVAZIONI_FILE),
        )
    }

    #[test]
    fn cutover_non_interattivo_senza_yes_non_agisce() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let piano = piano_cutover(radice.path(), &percorso);
        let mut finto = Finto::default();

        let errore = esegui_cutover(&piano, false, false, &mut finto, || {
            panic!("confirmation must not be read without a terminal")
        })
        .expect_err("non-interactive stdin without --yes must fail");

        assert!(errore.to_string().contains("--yes"), "{errore}");
        assert!(finto.comandi.is_empty());
        assert!(!percorso.with_file_name(APPROVAZIONI_FILE).exists());
    }

    #[test]
    fn cutover_con_yes_migra_nello_stato_del_profilo() {
        let radice = tempfile::tempdir().unwrap();
        let percorso = percorso_in(radice.path());
        let sorgente = radice.path().join("supervisore.json");
        fs::write(
            &sorgente,
            r#"{"storia":[{"quando":"2026-01-01T00:00:00+00:00","evento":"approvazione","sessione":"s1","progetto":"p","change":"c","fetta":"1","esito":"approvata"}]}"#,
        )
        .unwrap();
        let piano = piano_cutover(radice.path(), &percorso);
        let mut finto = Finto::default();

        let rapporto = esegui_cutover(&piano, true, false, &mut finto, || {
            panic!("--yes must not ask")
        })
        .expect("cutover runs");

        assert!(rapporto.riuscito(), "{rapporto:?}");
        assert_eq!(finto.comandi.len(), UNIT_V1.len());
        assert!(percorso.with_file_name(APPROVAZIONI_FILE).exists());
    }

    #[test]
    fn conferma_interattiva_rifiutata_non_agisce() {
        let piano = pianifica(Direzione::Rollback);
        let mut finto = Finto::default();

        let rapporto = esegui_cutover(&piano, false, true, &mut finto, || Ok(false))
            .expect("a refusal is not an error");

        assert!(rapporto.annullato);
        assert!(finto.comandi.is_empty());
    }

    #[test]
    fn rollback_con_yes_ferma_il_daemon_e_riaccende_v1() {
        let piano = pianifica(Direzione::Rollback);
        let mut finto = Finto::default();

        let rapporto = esegui_cutover(&piano, true, false, &mut finto, || {
            panic!("--yes must not ask")
        })
        .expect("rollback runs");

        assert!(rapporto.riuscito(), "{rapporto:?}");
        assert_eq!(
            finto.comandi[0],
            ["systemctl", "--user", "stop", UNIT_DAEMON]
                .map(str::to_string)
                .to_vec()
        );
        assert_eq!(finto.comandi.len(), UNIT_V1.len() + 1);
    }

    #[test]
    fn rapporto_con_fallimenti_diventa_errore() {
        let rapporto = Rapporto {
            passi: vec![crate::regia::cutover::EsitoPasso {
                passo: "systemctl --user disable --now regia-web.service".to_string(),
                esito: Esito::Errore("unavailable".to_string()),
            }],
            annullato: false,
        };

        let errore = stampa_rapporto(&rapporto).expect_err("a failed step is an error");

        assert!(errore.to_string().contains("1 of 1"), "{errore}");
    }
}
