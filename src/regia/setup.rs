//! Guided setup for regia v2: environment detection, a configuration proposal
//! rendered before anything is written, and a configuration scan that reports
//! suspicious key names without ever keeping their values.
//!
//! Two hard rules shape this module:
//!
//! - [`proponi_config`] only renders. It never writes a file; the caller decides
//!   whether and where to persist the proposal.
//! - [`scansiona`] reports a path and a key name, never a value. A value is
//!   inspected in place only to decide whether it is empty or an obvious
//!   placeholder, and is dropped immediately: [`Segnalazione`] has no field able
//!   to carry it, so neither `Debug` nor `Display` can leak it.
//!
//! Everything is deterministic: the same inputs produce the same output, and
//! every returned collection is sorted.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Default port of the regia board, inherited from the v1 Python service.
pub const PORTA_PREDEFINITA: u16 = 8799;

/// Directory names never descended into while scanning configuration.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".stversions",
    "_archivio",
    "node_modules",
    "target",
    "__pycache__",
];

/// MCP configuration file names recognised by the scan.
pub const FILE_MCP: &[&str] = &["mcp.json", ".mcp.json"];

/// Settings file names recognised by the scan.
pub const FILE_SETTINGS: &[&str] = &["settings.json", "settings.local.json"];

/// Hook configuration file names recognised by the scan.
pub const FILE_HOOKS: &[&str] = &["hooks.json"];

/// Skill file name recognised by the scan (frontmatter only).
pub const FILE_SKILL: &str = "SKILL.md";

/// Maximum directory depth walked below a scan root.
const MAX_DEPTH: usize = 8;

/// Key-name segments that are a secret on their own, whatever precedes them.
const SEGMENTI_SEGRETI: &[&str] = &[
    "secret",
    "secrets",
    "password",
    "passwd",
    "passphrase",
    "token",
    "credential",
    "credentials",
    "authorization",
    "auth",
    "apikey",
];

/// Segments that qualify a trailing `key` as a credential (`api_key`, ...).
const QUALIFICATORI_KEY: &[&str] = &[
    "api",
    "access",
    "secret",
    "private",
    "auth",
    "signing",
    "encryption",
    "master",
    "client",
    "session",
    "app",
];

/// Values treated as obvious placeholders rather than real secrets.
const PLACEHOLDER_NOTI: &[&str] = &[
    "changeme",
    "change-me",
    "placeholder",
    "your_token_here",
    "your_api_key",
    "your-api-key",
    "your_secret_here",
    "none",
    "null",
    "todo",
    "xxx",
    "***",
    "redacted",
];

// ---------------------------------------------------------------------------
// Environment detection
// ---------------------------------------------------------------------------

/// Detected environment: the two agent executables and the existing roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ambiente {
    /// Path of the `omp` executable, when found.
    pub omp: Option<PathBuf>,
    /// Path of the `herdr` executable, when found.
    pub herdr: Option<PathBuf>,
    /// Existing candidate roots, deduplicated, in the caller's order.
    pub radici: Vec<PathBuf>,
}

/// Detect the environment from the process `PATH` and the user's home.
///
/// The roots are kept only when they exist; their order is preserved because
/// the first root has priority for the caller.
pub fn rileva(radici_candidate: &[PathBuf]) -> Ambiente {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = home_dir();
    rileva_con(radici_candidate, &path, home.as_deref())
}

/// Same as [`rileva`] but with the `PATH` and home injected, so it is pure with
/// respect to the process environment and testable without mutating it.
pub fn rileva_con(radici_candidate: &[PathBuf], path_var: &OsStr, home: Option<&Path>) -> Ambiente {
    let mut cartelle: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    if let Some(home) = home {
        cartelle.extend(cartelle_fallback(home));
    }
    let cartelle = dedup_percorsi(cartelle);
    Ambiente {
        omp: trova_eseguibile("omp", &cartelle),
        herdr: trova_eseguibile("herdr", &cartelle),
        radici: radici_esistenti(radici_candidate),
    }
}

/// Find an executable by name in the given directories, first match wins.
///
/// Only regular files are considered; on Windows the usual executable
/// extensions are tried after the bare name.
pub fn trova_eseguibile(nome: &str, cartelle: &[PathBuf]) -> Option<PathBuf> {
    cartelle.iter().find_map(|cartella| {
        nomi_candidati(nome)
            .into_iter()
            .map(|candidato| cartella.join(candidato))
            .find(|percorso| percorso.is_file())
    })
}

/// Keep the candidate roots that exist, deduplicated, preserving their order.
pub fn radici_esistenti(candidate: &[PathBuf]) -> Vec<PathBuf> {
    dedup_percorsi(candidate.iter().filter(|p| p.exists()).cloned().collect())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn cartelle_fallback(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".local").join("bin"),
        home.join("bin"),
        home.join("AppData").join("Local").join("omp"),
        home.join("AppData").join("Local").join("herdr"),
        home.join("AppData")
            .join("Local")
            .join("Programs")
            .join("omp"),
        home.join("AppData")
            .join("Local")
            .join("Programs")
            .join("herdr"),
    ]
}

fn nomi_candidati(nome: &str) -> Vec<String> {
    let mut nomi = Vec::with_capacity(1 + usize::from(cfg!(windows)) * 4);
    nomi.push(nome.to_owned());
    if cfg!(windows) {
        for estensione in ["exe", "cmd", "bat", "com"] {
            nomi.push(format!("{nome}.{estensione}"));
        }
    }
    nomi
}

fn dedup_percorsi(percorsi: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut visti = BTreeSet::new();
    percorsi
        .into_iter()
        .filter(|percorso| visti.insert(percorso.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Configuration proposal
// ---------------------------------------------------------------------------

/// The configuration proposed for regia v2.
///
/// Building it writes nothing; [`ConfigProposta::render`] shows the detected
/// values so a human can confirm them before anything is persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProposta {
    /// Port the board will listen on.
    pub porta: u16,
    /// Roots the board will scan.
    pub radici: Vec<PathBuf>,
    /// Path of the `omp` executable, when detected.
    pub omp: Option<PathBuf>,
    /// Path of the `herdr` executable, when detected.
    pub herdr: Option<PathBuf>,
}

impl ConfigProposta {
    /// Render the proposal as TOML-like text. Pure: no file is touched.
    pub fn render(&self) -> String {
        let mut out =
            String::from("# regia v2: proposed configuration, nothing has been written\n");
        out.push_str("[regia]\n");
        out.push_str(&format!("porta = {}\n", self.porta));
        if self.radici.is_empty() {
            out.push_str("radici = []\n");
        } else {
            out.push_str("radici = [\n");
            for radice in &self.radici {
                out.push_str(&format!(
                    "  {},\n",
                    toml_string(&radice.display().to_string())
                ));
            }
            out.push_str("]\n");
        }
        out.push_str("\n[ambiente]\n");
        match &self.omp {
            Some(percorso) => out.push_str(&format!(
                "omp = {}\n",
                toml_string(&percorso.display().to_string())
            )),
            None => out.push_str("# omp: not found in PATH\n"),
        }
        match &self.herdr {
            Some(percorso) => out.push_str(&format!(
                "herdr = {}\n",
                toml_string(&percorso.display().to_string())
            )),
            None => out.push_str("# herdr: not found in PATH\n"),
        }
        out
    }
}

impl fmt::Display for ConfigProposta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Build the proposal for a detected environment without writing anything.
pub fn proponi_config(ambiente: &Ambiente) -> ConfigProposta {
    ConfigProposta {
        porta: PORTA_PREDEFINITA,
        radici: ambiente.radici.clone(),
        omp: ambiente.omp.clone(),
        herdr: ambiente.herdr.clone(),
    }
}

// ---------------------------------------------------------------------------
// Migration from regia v1
// ---------------------------------------------------------------------------

/// The v1 board unit, relative to the systemd user directory.
pub const V1_WEB_UNIT: &str = "regia-web.service";

/// What the v1 configuration contributes to a setup proposal.
///
/// Only the port number and whether a token existed are kept: a token value,
/// inline or in its file, is never read, stored or printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrazioneV1 {
    /// Roots the v1 board scanned; the v1 default `~/sviluppo` when it exists.
    pub radici: Vec<PathBuf>,
    /// Port from the v1 unit, when it names one.
    pub porta: Option<u16>,
    /// The v1 unit pointed at a token; its value must come from the daemon's
    /// environment, never from this migration.
    pub token_presente: bool,
}

/// Read the v1 board unit and the v1 default root.
///
/// `unit_dir` is usually `~/.config/systemd/user`, `home` the user's home.
/// The unit's `ExecStart` is parsed flag by flag; the argument after
/// `--token` / `--token-file` is skipped without being read.
pub fn migra_v1(unit_dir: &Path, home: &Path) -> MigrazioneV1 {
    let mut out = MigrazioneV1::default();
    if let Ok(testo) = std::fs::read_to_string(unit_dir.join(V1_WEB_UNIT)) {
        if let Some(riga) = testo
            .lines()
            .find(|riga| riga.trim_start().starts_with("ExecStart="))
        {
            let argomenti: Vec<&str> = riga.split_whitespace().collect();
            let mut i = 0;
            while i < argomenti.len() {
                match argomenti[i] {
                    "--port" => {
                        out.porta = argomenti.get(i + 1).and_then(|valore| valore.parse().ok());
                        i += 2;
                    }
                    "--token" | "--token-file" => {
                        out.token_presente = true;
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
        }
    }
    let sviluppo = home.join("sviluppo");
    if sviluppo.is_dir() {
        out.radici.push(sviluppo);
    }
    out
}

fn toml_string(valore: &str) -> String {
    let mut out = String::with_capacity(valore.len() + 2);
    out.push('"');
    for carattere in valore.chars() {
        match carattere {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Configuration scan
// ---------------------------------------------------------------------------

/// Kind of configuration problem found by [`scansiona`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TipoProblema {
    /// A key whose name looks like a credential holds a non-placeholder value.
    SegretoSospetto,
}

impl fmt::Display for TipoProblema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SegretoSospetto => f.write_str("secret-like key with a value"),
        }
    }
}

/// One finding: where and which key.
///
/// The value is never stored. This is deliberate and load-bearing: `Debug` and
/// `Display` can only ever show the path, the key name and the problem type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Segnalazione {
    /// File that contains the suspicious key.
    pub percorso: PathBuf,
    /// Name of the key, never its value.
    pub chiave: String,
    /// What kind of problem was detected.
    pub tipo_problema: TipoProblema,
}

impl fmt::Display for Segnalazione {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} ({})",
            self.percorso.display(),
            self.chiave,
            self.tipo_problema
        )
    }
}

/// Scan configuration files below `radici` and report suspicious key names.
///
/// Recognised files: MCP configuration, settings, hooks (JSON) and `SKILL.md`
/// frontmatter. A key is reported when its name looks like a credential and its
/// value is neither empty nor an obvious placeholder. Values are never copied
/// out; see [`Segnalazione`]. Results are sorted and deduplicated.
pub fn scansiona(radici: &[PathBuf]) -> Vec<Segnalazione> {
    let mut file = BTreeSet::new();
    for radice in radici {
        raccogli_file(radice, &mut file);
    }
    let mut segnalazioni = Vec::new();
    for percorso in file {
        let Ok(contenuto) = fs::read_to_string(&percorso) else {
            continue;
        };
        let Some(nome) = percorso.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        match categoria(nome) {
            Some(Categoria::Json) => scansiona_json(&percorso, &contenuto, &mut segnalazioni),
            Some(Categoria::Skill) => scansiona_skill(&percorso, &contenuto, &mut segnalazioni),
            None => {}
        }
    }
    segnalazioni.sort();
    segnalazioni.dedup();
    segnalazioni
}

/// Whether a key name looks like a credential.
///
/// The name is split on separators and camel-case boundaries; only the last
/// segment decides, so `token_url` or `auth_url` are not secrets while
/// `access_token`, `api_key` and `Authorization` are.
pub fn nome_sospetto(chiave: &str) -> bool {
    let segmenti = segmenti_nome(chiave);
    let Some(ultimo) = segmenti.last() else {
        return false;
    };
    if SEGMENTI_SEGRETI.contains(&ultimo.as_str()) {
        return true;
    }
    if ultimo == "key" {
        if segmenti.len() == 1 {
            return true;
        }
        return QUALIFICATORI_KEY.contains(&segmenti[segmenti.len() - 2].as_str());
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Categoria {
    Json,
    Skill,
}

fn categoria(nome: &str) -> Option<Categoria> {
    if FILE_MCP.contains(&nome) || FILE_SETTINGS.contains(&nome) || FILE_HOOKS.contains(&nome) {
        Some(Categoria::Json)
    } else if nome == FILE_SKILL {
        Some(Categoria::Skill)
    } else {
        None
    }
}

fn nome_rilevante(nome: &OsStr) -> bool {
    nome.to_str().is_some_and(|n| categoria(n).is_some())
}

fn raccogli_file(radice: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(meta) = fs::metadata(radice) else {
        return;
    };
    if meta.is_file() {
        if nome_rilevante(radice.file_name().unwrap_or_default()) {
            out.insert(radice.to_path_buf());
        }
        return;
    }
    if meta.is_dir() {
        raccogli_dir(radice, 0, out);
    }
}

fn raccogli_dir(dir: &Path, profondita: usize, out: &mut BTreeSet<PathBuf>) {
    if profondita > MAX_DEPTH {
        return;
    }
    let Ok(lettura) = fs::read_dir(dir) else {
        return;
    };
    let mut voci: Vec<_> = lettura.filter_map(Result::ok).collect();
    voci.sort_by_key(std::fs::DirEntry::file_name);
    for voce in voci {
        let Ok(tipo) = voce.file_type() else {
            continue;
        };
        if tipo.is_symlink() {
            continue;
        }
        let percorso = voce.path();
        if tipo.is_dir() {
            let nome = voce.file_name();
            let nome = nome.to_string_lossy();
            if SKIP_DIRS.contains(&nome.as_ref()) {
                continue;
            }
            raccogli_dir(&percorso, profondita + 1, out);
        } else if tipo.is_file() && nome_rilevante(&voce.file_name()) {
            out.insert(percorso);
        }
    }
}

fn scansiona_json(percorso: &Path, contenuto: &str, out: &mut Vec<Segnalazione>) {
    let Ok(valore) = serde_json::from_str::<Value>(contenuto) else {
        return;
    };
    scansiona_valore(percorso, &valore, out);
}

fn scansiona_valore(percorso: &Path, valore: &Value, out: &mut Vec<Segnalazione>) {
    match valore {
        Value::Object(mappa) => {
            for (chiave, valore) in mappa {
                if nome_sospetto(chiave) && valore_sospetto(valore) {
                    out.push(Segnalazione {
                        percorso: percorso.to_path_buf(),
                        chiave: chiave.clone(),
                        tipo_problema: TipoProblema::SegretoSospetto,
                    });
                }
                scansiona_valore(percorso, valore, out);
            }
        }
        Value::Array(elementi) => {
            for elemento in elementi {
                scansiona_valore(percorso, elemento, out);
            }
        }
        _ => {}
    }
}

/// Whether a value, inspected in place and immediately dropped, is worth
/// reporting: a non-empty, non-placeholder string, or an array containing one.
/// Containers are descended into instead of reported themselves.
fn valore_sospetto(valore: &Value) -> bool {
    match valore {
        Value::String(testo) => !testo.trim().is_empty() && !e_placeholder(testo),
        Value::Array(elementi) => elementi.iter().any(valore_sospetto),
        _ => false,
    }
}

fn e_placeholder(valore: &str) -> bool {
    let valore = valore.trim();
    if valore.is_empty() {
        return true;
    }
    if valore.starts_with("${")
        || valore.starts_with("{{")
        || (valore.starts_with('<') && valore.ends_with('>'))
    {
        return true;
    }
    if valore.starts_with('$') && !valore.chars().any(char::is_whitespace) {
        return true;
    }
    let minuscolo = valore.to_ascii_lowercase();
    PLACEHOLDER_NOTI.contains(&minuscolo.as_str())
        || minuscolo.contains("placeholder")
        || (minuscolo.starts_with("your_") && minuscolo.ends_with("_here"))
}

fn scansiona_skill(percorso: &Path, contenuto: &str, out: &mut Vec<Segnalazione>) {
    let mut in_testa = false;
    let mut iniziata = false;
    for riga in contenuto.lines() {
        let riga = riga.trim();
        if riga == "---" {
            if !iniziata {
                iniziata = true;
                in_testa = true;
                continue;
            }
            if in_testa {
                break;
            }
        }
        if !in_testa {
            continue;
        }
        let riga = riga.strip_prefix("- ").unwrap_or(riga);
        let Some((chiave, valore)) = riga.split_once(':') else {
            continue;
        };
        let chiave = chiave.trim();
        if chiave.is_empty() || chiave.chars().any(char::is_whitespace) {
            continue;
        }
        let valore = valore.trim().trim_matches('"').trim_matches('\'');
        if nome_sospetto(chiave) && !e_placeholder(valore) {
            out.push(Segnalazione {
                percorso: percorso.to_path_buf(),
                chiave: chiave.to_owned(),
                tipo_problema: TipoProblema::SegretoSospetto,
            });
        }
    }
}

/// Split a key name on non-alphanumeric separators and camel-case boundaries,
/// lowercasing every segment.
fn segmenti_nome(nome: &str) -> Vec<String> {
    let mut segmenti = Vec::new();
    for pezzo in nome.split(|c: char| !c.is_alphanumeric()) {
        if pezzo.is_empty() {
            continue;
        }
        let caratteri: Vec<char> = pezzo.chars().collect();
        let mut inizio = 0;
        for indice in 1..caratteri.len() {
            if caratteri[indice].is_uppercase() {
                let precedente = caratteri[indice - 1];
                if precedente.is_lowercase() || precedente.is_ascii_digit() {
                    segmenti.push(
                        caratteri[inizio..indice]
                            .iter()
                            .copied()
                            .collect::<String>()
                            .to_lowercase(),
                    );
                    inizio = indice;
                }
            }
        }
        segmenti.push(
            caratteri[inizio..]
                .iter()
                .copied()
                .collect::<String>()
                .to_lowercase(),
        );
    }
    segmenti
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn scrivi(percorso: &Path, contenuto: &str) {
        if let Some(cartella) = percorso.parent() {
            fs::create_dir_all(cartella).unwrap();
        }
        fs::write(percorso, contenuto).unwrap();
    }

    fn nome_eseguibile(nome: &str) -> String {
        if cfg!(windows) {
            format!("{nome}.exe")
        } else {
            nome.to_owned()
        }
    }

    #[test]
    fn rileva_trova_eseguibili_e_radici_esistenti() {
        let temp = tempdir().unwrap();
        let bin = temp.path().join("bin");
        let omp = bin.join(nome_eseguibile("omp"));
        let herdr = bin.join(nome_eseguibile("herdr"));
        scrivi(&omp, "");
        scrivi(&herdr, "");
        let radice = temp.path().join("progetto");
        fs::create_dir_all(&radice).unwrap();
        let mancante = temp.path().join("mancante");
        let path = std::env::join_paths([bin]).unwrap();

        let ambiente = rileva_con(
            &[mancante, radice.clone(), radice.clone()],
            &path,
            Some(temp.path()),
        );

        assert_eq!(ambiente.omp, Some(omp));
        assert_eq!(ambiente.herdr, Some(herdr));
        assert_eq!(ambiente.radici, vec![radice]);
    }

    #[test]
    fn rileva_usa_il_fallback_della_home() {
        let temp = tempdir().unwrap();
        let fallback = temp.path().join(".local").join("bin");
        let omp = fallback.join(nome_eseguibile("omp"));
        scrivi(&omp, "");
        let vuoto = std::env::join_paths(std::iter::empty::<PathBuf>()).unwrap();

        let ambiente = rileva_con(&[], &vuoto, Some(temp.path()));

        assert_eq!(ambiente.omp, Some(omp));
        assert_eq!(ambiente.herdr, None);
        assert!(ambiente.radici.is_empty());
    }

    #[test]
    fn proposta_mostra_i_valori_e_non_scrive_nulla() {
        let temp = tempdir().unwrap();
        let radice = temp.path().join("radice");
        fs::create_dir_all(&radice).unwrap();
        let ambiente = Ambiente {
            omp: Some(PathBuf::from("omp-bin")),
            herdr: None,
            radici: vec![radice],
        };

        let proposta = proponi_config(&ambiente);
        let testo = proposta.render();

        assert!(testo.contains("porta = 8799"));
        assert!(testo.contains("omp = \"omp-bin\""));
        assert!(testo.contains("# herdr"));
        assert!(testo.contains("radici = ["));
        assert_eq!(testo, proposta.to_string());
        assert_eq!(testo, proposta.render());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn scan_segnala_la_chiave_senza_esporre_il_valore() {
        let temp = tempdir().unwrap();
        scrivi(
            &temp.path().join("mcp.json"),
            r#"{"mcpServers":{"s":{"env":{"API_TOKEN":"valore-segreto-123","token_url":"https://example.test"}}}}"#,
        );

        let segnalazioni = scansiona(&[temp.path().to_path_buf()]);

        assert_eq!(segnalazioni.len(), 1);
        let segnalazione = &segnalazioni[0];
        assert_eq!(segnalazione.chiave, "API_TOKEN");
        assert_eq!(segnalazione.percorso, temp.path().join("mcp.json"));
        assert_eq!(segnalazione.tipo_problema, TipoProblema::SegretoSospetto);
        let debug = format!("{segnalazione:?}");
        let display = segnalazione.to_string();
        for testo in [&debug, &display] {
            assert!(!testo.contains("valore-segreto-123"));
            assert!(testo.contains("API_TOKEN"));
            assert!(testo.contains("mcp.json"));
        }
    }

    #[test]
    fn scan_ignora_vuoti_e_placeholder() {
        let temp = tempdir().unwrap();
        scrivi(
            &temp.path().join("settings.json"),
            r#"{"password":"","secret":"${SECRET}","api_key":"<your-key>","token":"   ","private_key":"reale"}"#,
        );

        let chiavi: Vec<String> = scansiona(&[temp.path().to_path_buf()])
            .into_iter()
            .map(|s| s.chiave)
            .collect();

        assert_eq!(chiavi, vec!["private_key"]);
    }

    #[test]
    fn scan_attraversa_hook_annidati_e_ordina() {
        let temp = tempdir().unwrap();
        scrivi(
            &temp.path().join("a").join("settings.json"),
            r#"{"hooks":{"PostToolUse":[{"env":{"GITHUB_TOKEN":"abc"}}]}}"#,
        );
        scrivi(
            &temp.path().join("b").join("mcp.json"),
            r#"{"env":{"DB_PASSWORD":"p"}}"#,
        );

        let chiavi: Vec<String> =
            scansiona(&[temp.path().to_path_buf(), temp.path().to_path_buf()])
                .into_iter()
                .map(|s| s.chiave)
                .collect();

        assert_eq!(chiavi, vec!["GITHUB_TOKEN", "DB_PASSWORD"]);
    }

    #[test]
    fn scan_legge_il_frontmatter_delle_skill() {
        let temp = tempdir().unwrap();
        scrivi(
            &temp.path().join("skills").join("x").join("SKILL.md"),
            "---\nname: x\nauth_token: abc\napi_url: https://example.test\n---\n# corpo\ntoken: nel-corpo\n",
        );

        let chiavi: Vec<String> = scansiona(&[temp.path().to_path_buf()])
            .into_iter()
            .map(|s| s.chiave)
            .collect();

        assert_eq!(chiavi, vec!["auth_token"]);
    }

    #[test]
    fn nome_sospetto_evita_i_falsi_positivi() {
        for nome in [
            "token_url",
            "auth_url",
            "public_key",
            "monkey",
            "author",
            "keyboard",
            "hotkey",
        ] {
            assert!(!nome_sospetto(nome), "{nome}");
        }
        for nome in [
            "token",
            "API_TOKEN",
            "apiKey",
            "password",
            "private_key",
            "Authorization",
            "GITHUB_SECRET",
        ] {
            assert!(nome_sospetto(nome), "{nome}");
        }
    }

    #[test]
    fn scan_e_deterministico() {
        let temp = tempdir().unwrap();
        scrivi(
            &temp.path().join("mcp.json"),
            r#"{"zeta":{"API_KEY":"a"},"alfa":{"SECRET":"b"}}"#,
        );

        let primo = scansiona(&[temp.path().to_path_buf()]);
        let secondo = scansiona(&[temp.path().to_path_buf()]);

        assert_eq!(primo, secondo);
        let mut ordinato = primo.clone();
        ordinato.sort();
        assert_eq!(primo, ordinato);
    }

    #[test]
    fn migra_v1_legge_porta_e_presenza_del_token_senza_valori() {
        let temp = tempdir().unwrap();
        let unit = temp.path().join("systemd");
        std::fs::create_dir_all(&unit).unwrap();
        let segreto = "valore-che-non-deve-uscire";
        std::fs::write(
            unit.join(V1_WEB_UNIT),
            format!(
                "[Service]\nExecStart=/usr/bin/python3 regia.py web --host 0.0.0.0 --port 9123 --token-file /home/me/.local/state/regia/token\n# nota: {segreto}\n"
            ),
        )
        .unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(home.join("sviluppo")).unwrap();

        let migrazione = migra_v1(&unit, &home);

        assert_eq!(migrazione.porta, Some(9123));
        assert!(migrazione.token_presente);
        assert_eq!(migrazione.radici, vec![home.join("sviluppo")]);
        let resa = format!("{migrazione:?}");
        assert!(!resa.contains(segreto), "{resa}");
        assert!(!resa.contains("state/regia/token"), "{resa}");
    }

    #[test]
    fn migra_v1_senza_unit_resta_vuota() {
        let temp = tempdir().unwrap();
        let migrazione = migra_v1(&temp.path().join("assente"), temp.path());
        assert_eq!(migrazione, MigrazioneV1::default());
    }
}
