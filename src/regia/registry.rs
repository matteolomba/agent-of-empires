//! The OpenSpec plan registry, ported from the regia v1 Python implementation.
//!
//! The registry is a deterministic, read-only index of every open OpenSpec
//! change under a set of project roots: same files in, same registry out. It
//! never writes inside the scanned projects; the only file it produces is the
//! registry itself, written by [`write_registry`].
//!
//! JSON field names mirror the v1 registry so existing consumers keep working
//! (`schema`, `voci`, `fette`, `capacita`, `decisioni_aperte`, ...).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Registry schema version; bump when the JSON shape changes incompatibly.
pub const SCHEMA: u32 = 1;

/// Directory names never descended into while looking for `openspec/changes`.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".stversions",
    "_archivio",
    "node_modules",
    ".venv",
    "sdk",
    "__pycache__",
];

/// Maximum depth below a root walked by [`find_change_dirs`].
const MAX_DEPTH: usize = 6;

/// Number of days covered by the archived-changes sparkline.
const SERIE_DAYS: i64 = 30;

/// Seconds in a day, used to turn the system clock into a date.
const SECONDS_PER_DAY: i64 = 86_400;

/// Title cap for a task slice, matching the v1 registry.
const TITOLO_MAX: usize = 80;

// ---------------------------------------------------------------------------
// Minimal calendar date
// ---------------------------------------------------------------------------

/// A calendar date in the proleptic Gregorian calendar.
///
/// The fork's root manifest has no date dependency, so this small type covers
/// exactly what the registry needs from `chrono::NaiveDate`: strict ISO
/// parsing, ordinal arithmetic and whole-day differences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NaiveDate {
    year: i32,
    month: u32,
    day: u32,
}

impl NaiveDate {
    /// Builds a date, rejecting impossible months and days.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Option<Self> {
        if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Parses a strict `YYYY-MM-DD` ISO date.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        let mut parts = [0_i32; 3];
        for (slot, chunk) in parts
            .iter_mut()
            .zip([&bytes[0..4], &bytes[5..7], &bytes[8..10]])
        {
            let mut value = 0_i32;
            for &byte in chunk {
                if !byte.is_ascii_digit() {
                    return None;
                }
                value = value * 10 + i32::from(byte - b'0');
            }
            *slot = value;
        }
        Self::from_ymd(parts[0], parts[1] as u32, parts[2] as u32)
    }

    /// The date `ordinal` days after 1970-01-01 (negative goes before it).
    pub fn from_ordinal(ordinal: i64) -> Self {
        let (year, month, day) = civil_from_days(ordinal);
        Self { year, month, day }
    }

    /// Days since 1970-01-01.
    pub fn to_ordinal(self) -> i64 {
        days_from_civil(self.year, self.month, self.day)
    }

    /// Whole days from `earlier` to `self` (negative when `self` is earlier).
    pub fn days_from(self, earlier: Self) -> i64 {
        self.to_ordinal() - earlier.to_ordinal()
    }

    /// The date `days` before `self` (negative moves forward).
    pub fn minus_days(self, days: i64) -> Self {
        Self::from_ordinal(self.to_ordinal() - days)
    }

    /// Today's date in UTC.
    ///
    /// UTC is used because the fork has no timezone database dependency; the
    /// archived-changes counters only need a stable reference date.
    pub fn today_utc() -> Self {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        Self::from_ordinal(seconds.div_euclid(SECONDS_PER_DAY))
    }
}

impl fmt::Display for NaiveDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days from 1970-01-01 to `year-month-day` (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let m = i64::from(month);
    let d = i64::from(day);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date `ordinal` days after 1970-01-01 (inverse of [`days_from_civil`]).
fn civil_from_days(ordinal: i64) -> (i32, u32, u32) {
    let z = ordinal + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Every `(project_root, changes_dir)` found under `roots`, sorted.
///
/// Walks at most [`MAX_DEPTH`] levels below each root, pruning [`SKIP_DIRS`]
/// and hidden directories, and keeps one entry per canonical changes
/// directory. A `project/docs/openspec/changes` layout reports `project` as the
/// project root.
pub fn find_change_dirs(roots: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut found: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for root in roots {
        if root.is_dir() {
            walk_for_changes(root, 0, &mut found);
        }
    }
    let mut dirs: Vec<(PathBuf, PathBuf)> = found
        .into_iter()
        .map(|(changes, project)| (project, changes))
        .collect();
    dirs.sort();
    dirs
}

fn walk_for_changes(dir: &Path, depth: usize, found: &mut BTreeMap<PathBuf, PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    if dir.file_name() == Some(OsStr::new("changes"))
        && dir.parent().and_then(Path::file_name) == Some(OsStr::new("openspec"))
    {
        if let Some(project) = project_root_of(dir) {
            let resolved = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            found.entry(resolved).or_insert(project);
        }
    }
    if depth == MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && !should_skip(path))
        .collect();
    children.sort();
    for child in children {
        walk_for_changes(&child, depth + 1, found);
    }
}

fn should_skip(path: &Path) -> bool {
    match path.file_name().and_then(OsStr::to_str) {
        Some(name) => name.starts_with('.') || SKIP_DIRS.contains(&name),
        None => false,
    }
}

fn project_root_of(changes: &Path) -> Option<PathBuf> {
    let openspec = changes.parent()?;
    let project = openspec.parent()?;
    if project.file_name() == Some(OsStr::new("docs")) {
        project.parent().map(Path::to_path_buf)
    } else {
        Some(project.to_path_buf())
    }
}

// ---------------------------------------------------------------------------
// Registry types
// ---------------------------------------------------------------------------

/// One numbered task slice parsed from `tasks.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetta {
    /// Slice number as written, e.g. `1.2`.
    pub n: String,
    /// Slice title, trimmed and capped at [`TITOLO_MAX`] characters.
    pub titolo: String,
    /// Whether the checkbox is checked.
    pub fatta: bool,
}

/// Lifecycle state of a change, with the v1 wire strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stato {
    /// Every task is done.
    #[serde(rename = "fatto")]
    Fatto,
    /// At least one slice is blocked.
    #[serde(rename = "bloccato")]
    Bloccato,
    /// Some tasks are done.
    #[serde(rename = "in corso")]
    InCorso,
    /// No task is done yet.
    #[serde(rename = "pianificato")]
    Pianificato,
}

/// One open change in the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Voce {
    /// Change directory name.
    pub id: String,
    /// Project directory name.
    pub progetto: String,
    /// Project root path.
    pub progetto_path: String,
    /// Change directory path.
    pub change_path: String,
    /// Lifecycle state.
    pub stato: Stato,
    /// Number of checkboxes in `tasks.md`.
    pub tasks_totali: usize,
    /// Number of checked checkboxes.
    pub tasks_fatte: usize,
    /// Numbered slices, in task order.
    pub fette: Vec<Fetta>,
    /// Slice numbers whose plan state is `bloccato`, sorted.
    pub fette_bloccate: Vec<String>,
    /// Files touched, sorted: plan slice files, else proposal impact paths.
    pub file: Vec<String>,
    /// Capabilities touched: spec directory names and open decisions.
    pub capacita: Vec<String>,
    /// Open decision ids.
    pub decisioni_aperte: Vec<String>,
}

/// The registry document written to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    /// Registry schema version.
    pub schema: u32,
    /// One entry per open change, sorted by project then id.
    pub voci: Vec<Voce>,
}

/// One archived change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedVoce {
    /// Archive date, `YYYY-MM-DD`.
    pub data: String,
    /// Project directory name.
    pub progetto: String,
    /// Change name without the date prefix.
    pub change: String,
    /// Days between the archive date and today (negative for future dates).
    pub giorni: i64,
    /// Archive directory path.
    pub path: String,
}

/// One day of the archived-changes sparkline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerieGiorno {
    /// Day, `YYYY-MM-DD`.
    pub data: String,
    /// Archived changes on that day.
    pub n: usize,
}

/// The archived-changes document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archived {
    /// Archived changes, newest first.
    pub voci: Vec<ArchivedVoce>,
    /// Number of archived changes.
    pub totale: usize,
    /// Archived today.
    pub oggi: usize,
    /// Archived in the last 7 days.
    pub settimana: usize,
    /// Archived in the last 30 days.
    pub mese: usize,
    /// Sparkline for the last [`SERIE_DAYS`] days, oldest first.
    pub serie: Vec<SerieGiorno>,
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// Builds the registry for every open change under `roots`.
pub fn build_registry(roots: &[PathBuf]) -> Registry {
    build_registry_from_dirs(&find_change_dirs(roots))
}

/// First registry entry of a project name. Knowledge items name their
/// project after the docs repository (`ambiente-docs`), while the
/// registered root is the code repository (`ambiente`): after the exact
/// match, the `-docs` suffix is stripped and retried.
pub fn voce_del_progetto<'a>(registro: &'a Registry, progetto: &str) -> Option<&'a Voce> {
    registro
        .voci
        .iter()
        .find(|voce| voce.progetto == progetto)
        .or_else(|| {
            progetto
                .strip_suffix("-docs")
                .and_then(|corto| registro.voci.iter().find(|voce| voce.progetto == corto))
        })
}

fn build_registry_from_dirs(dirs: &[(PathBuf, PathBuf)]) -> Registry {
    let mut voci = Vec::new();
    for (project, changes_dir) in dirs {
        let Ok(entries) = fs::read_dir(changes_dir) else {
            continue;
        };
        let mut change_dirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        change_dirs.sort();
        for change_dir in change_dirs {
            if !change_dir.is_dir() || change_dir.file_name() == Some(OsStr::new("archive")) {
                continue;
            }
            voci.push(scan_change(project, &change_dir));
        }
    }
    voci.sort_by(|a, b| {
        a.progetto
            .to_lowercase()
            .cmp(&b.progetto.to_lowercase())
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    Registry {
        schema: SCHEMA,
        voci,
    }
}

fn scan_change(project: &Path, change_dir: &Path) -> Voce {
    let (tasks_totali, tasks_fatte, fette) = tasks_state(change_dir);
    let plan = plan_data(change_dir);
    let fette_bloccate: Vec<String> = plan
        .fette
        .iter()
        .filter(|(_, fetta)| fetta.stato.as_deref() == Some("bloccato"))
        .map(|(n, _)| n.clone())
        .collect();

    let mut files: BTreeSet<String> = BTreeSet::new();
    for fetta in plan.fette.values() {
        files.extend(fetta.file.iter().cloned());
    }
    if files.is_empty() {
        files.extend(impact_paths(&change_dir.join("proposal.md")));
    }

    let mut capacita: BTreeSet<String> = BTreeSet::new();
    let specs = change_dir.join("specs");
    if specs.is_dir() {
        if let Ok(entries) = fs::read_dir(&specs) {
            for entry in entries.filter_map(|entry| entry.ok()) {
                if entry.path().is_dir() {
                    capacita.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut decisioni_aperte = Vec::new();
    for decisione in &plan.decisioni {
        if decisione.stato.as_deref() == Some("aperta") {
            let id = decisione.id.clone().unwrap_or_else(|| "?".to_string());
            capacita.insert(format!("decisione:{id}"));
            decisioni_aperte.push(id);
        }
    }

    let stato = if tasks_totali > 0 && tasks_fatte == tasks_totali {
        Stato::Fatto
    } else if !fette_bloccate.is_empty() {
        Stato::Bloccato
    } else if tasks_fatte > 0 {
        Stato::InCorso
    } else {
        Stato::Pianificato
    };

    Voce {
        id: change_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        progetto: project
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        progetto_path: project.display().to_string(),
        change_path: change_dir.display().to_string(),
        stato,
        tasks_totali,
        tasks_fatte,
        fette,
        fette_bloccate,
        file: files.into_iter().collect(),
        capacita: capacita.into_iter().collect(),
        decisioni_aperte,
    }
}

/// Parses `tasks.md` into `(total, done, numbered slices)`.
fn tasks_state(change_dir: &Path) -> (usize, usize, Vec<Fetta>) {
    let Ok(bytes) = fs::read(change_dir.join("tasks.md")) else {
        return (0, 0, Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut totale = 0;
    let mut fatte = 0;
    let mut fette = Vec::new();
    for line in text.lines() {
        let Some((done, number, titolo)) = parse_checkbox(line.trim()) else {
            continue;
        };
        totale += 1;
        if done {
            fatte += 1;
        }
        if let Some(n) = number {
            fette.push(Fetta {
                n,
                titolo: titolo.chars().take(TITOLO_MAX).collect(),
                fatta: done,
            });
        }
    }
    (totale, fatte, fette)
}

/// Parses one `- [x] 1.2 title` checkbox line.
fn parse_checkbox(line: &str) -> Option<(bool, Option<String>, String)> {
    let rest = line.strip_prefix("- [")?;
    let mut chars = rest.chars();
    let mark = chars.next()?;
    let done = match mark {
        ' ' => false,
        'x' | 'X' => true,
        _ => return None,
    };
    let rest = chars.as_str().strip_prefix("] ")?;
    let bytes = rest.as_bytes();
    let mut consumed = 0;
    let mut digits = 0;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    let mut number = None;
    if digits > 0 && digits < bytes.len() && bytes[digits] == b'.' {
        let mut end = digits + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > digits + 1 {
            number = Some(rest[..end].to_string());
            consumed = end;
        }
    }
    let titolo = rest[consumed..].trim().to_string();
    Some((done, number, titolo))
}

/// The typed subset of `plan.json` the registry trusts.
#[derive(Debug, Default)]
struct PlanData {
    fette: BTreeMap<String, PlanFetta>,
    decisioni: Vec<PlanDecisione>,
}

#[derive(Debug, Default)]
struct PlanFetta {
    stato: Option<String>,
    file: Vec<String>,
}

#[derive(Debug)]
struct PlanDecisione {
    id: Option<String>,
    stato: Option<String>,
}

/// Reads `plan.json`; a missing or malformed plan yields the empty plan.
fn plan_data(change_dir: &Path) -> PlanData {
    let Ok(text) = fs::read_to_string(change_dir.join("plan.json")) else {
        return PlanData::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return PlanData::default();
    };
    let Some(object) = value.as_object() else {
        return PlanData::default();
    };

    let mut plan = PlanData::default();
    if let Some(fette) = object.get("fette").and_then(serde_json::Value::as_object) {
        for (n, fetta) in fette {
            let Some(fetta) = fetta.as_object() else {
                continue;
            };
            let stato = fetta
                .get("stato")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            let file = fetta
                .get("file")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            plan.fette.insert(n.clone(), PlanFetta { stato, file });
        }
    }
    if let Some(decisioni) = object
        .get("decisioni")
        .and_then(serde_json::Value::as_array)
    {
        for decisione in decisioni {
            let Some(decisione) = decisione.as_object() else {
                continue;
            };
            plan.decisioni.push(PlanDecisione {
                id: decisione
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                stato: decisione
                    .get("stato")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            });
        }
    }
    plan
}

/// Path-like tokens in the proposal's `## Impact` section, sorted and unique.
fn impact_paths(proposal: &Path) -> BTreeSet<String> {
    let Ok(bytes) = fs::read(proposal) else {
        return BTreeSet::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let section = match text.find("## Impact") {
        Some(index) => {
            let after = &text[index + "## Impact".len()..];
            after.split("\n## ").next().unwrap_or(after)
        }
        None => &text,
    };
    find_path_tokens(section)
        .into_iter()
        .filter(|token| {
            !token.contains("://") && !token.starts_with("http") && !token.starts_with("www.")
        })
        .collect()
}

/// All path-like tokens in `text`, left to right, non-overlapping.
fn find_path_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if is_token_start(chars[index]) {
            if let Some(end) = match_path_token(&chars, index) {
                tokens.push(chars[index..end].iter().copied().collect());
                index = end;
                continue;
            }
        }
        index += 1;
    }
    tokens
}

fn is_token_start(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// Matches `base(/segment)+` starting at `start`, returning the end index.
fn match_path_token(chars: &[char], start: usize) -> Option<usize> {
    let mut end = start;
    while end < chars.len() && is_token_char(chars[end]) {
        end += 1;
    }
    let mut segments = 0;
    while end + 1 < chars.len() && chars[end] == '/' && is_token_char(chars[end + 1]) {
        end += 1;
        while end < chars.len() && is_token_char(chars[end]) {
            end += 1;
        }
        segments += 1;
    }
    if segments == 0 {
        None
    } else {
        Some(end)
    }
}

// ---------------------------------------------------------------------------
// Archived changes
// ---------------------------------------------------------------------------

/// Archived changes: every `openspec/changes/archive/YYYY-MM-DD-name` dir.
///
/// `today` defaults to the current UTC date. Counters ignore entries dated in
/// the future; `serie` covers the last [`SERIE_DAYS`] days.
pub fn scan_archived(roots: &[PathBuf], today: Option<NaiveDate>) -> Archived {
    let today = today.unwrap_or_else(NaiveDate::today_utc);
    let mut voci = Vec::new();
    for (project, changes_dir) in find_change_dirs(roots) {
        let archive = changes_dir.join("archive");
        if !archive.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&archive) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if !entry.is_dir() {
                continue;
            }
            let name = entry
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some((data, change)) = parse_archive_name(&name) else {
                continue;
            };
            let Some(quando) = NaiveDate::parse(data) else {
                continue;
            };
            voci.push(ArchivedVoce {
                data: data.to_string(),
                progetto: project
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                change: change.to_string(),
                giorni: today.days_from(quando),
                path: entry.display().to_string(),
            });
        }
    }
    voci.sort_by(|a, b| {
        a.progetto
            .to_lowercase()
            .cmp(&b.progetto.to_lowercase())
            .then_with(|| a.change.to_lowercase().cmp(&b.change.to_lowercase()))
    });
    voci.sort_by(|a, b| b.data.cmp(&a.data));

    let conta = |limite: i64| {
        voci.iter()
            .filter(|voce| voce.giorni >= 0 && limite > voce.giorni)
            .count()
    };
    let oggi = conta(1);
    let settimana = conta(7);
    let mese = conta(30);
    let serie = (0..SERIE_DAYS)
        .rev()
        .map(|indietro| {
            let giorno = today.minus_days(indietro);
            let data = giorno.to_string();
            let n = voci.iter().filter(|voce| voce.data == data).count();
            SerieGiorno { data, n }
        })
        .collect();
    Archived {
        totale: voci.len(),
        voci,
        oggi,
        settimana,
        mese,
        serie,
    }
}

/// Splits `YYYY-MM-DD-name` into `(date, name)`.
fn parse_archive_name(name: &str) -> Option<(&str, &str)> {
    let date = name.get(..10)?;
    let rest = name.get(11..)?;
    if name.as_bytes()[10] != b'-' || rest.is_empty() {
        return None;
    }
    let shape = date.as_bytes().iter().enumerate().all(|(index, byte)| {
        if index == 4 || index == 7 {
            *byte == b'-'
        } else {
            byte.is_ascii_digit()
        }
    });
    if shape {
        Some((date, rest))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Writes the registry as pretty JSON plus a trailing newline, creating parent
/// directories, and returns the written path.
pub fn write_registry(path: &Path, registry: &Registry) -> Result<PathBuf> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let mut json = serde_json::to_string_pretty(registry).context("serializing the registry")?;
    json.push('\n');
    fs::write(path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(path.to_path_buf())
}

/// Reads a registry written by [`write_registry`].
pub fn load_registry(path: &Path) -> Result<Registry> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

// ---------------------------------------------------------------------------
// Impact report
// ---------------------------------------------------------------------------

/// Collision severity, with the v1 wire strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severita {
    /// Same file touched by two changes in one project.
    Alta,
    /// Shared capability or module, or a file in another project.
    Bassa,
}

impl Severita {
    /// The v1 wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Severita::Alta => "alta",
            Severita::Bassa => "bassa",
        }
    }
}

/// One collision between the selected change and another change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Collisione {
    /// Collision severity.
    pub severita: Severita,
    /// Id of the other change.
    pub altra: String,
    /// Project of the other change.
    pub progetto: String,
    /// Shared file, when the collision is file based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Shared capability, when the collision is capability based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacita: Option<String>,
    /// Shared module, when the collision is module based.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modulo: Option<String>,
}

impl Collisione {
    /// The most specific location of the collision, as rendered by v1.
    fn dove(&self) -> &str {
        self.file
            .as_deref()
            .or(self.capacita.as_deref())
            .or(self.modulo.as_deref())
            .unwrap_or("")
    }
}

/// The impact of one change against every other open change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImpattoReport {
    /// Change id the report is about.
    pub change: String,
    /// Collisions, most severe first.
    pub collisioni: Vec<Collisione>,
    /// Number of `alta` collisions; absent in an error report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alte: Option<usize>,
    /// Number of `bassa` collisions; absent in an error report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basse: Option<usize>,
    /// Set when the request could not be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errore: Option<String>,
}

impl ImpattoReport {
    fn errore(change: &str, message: &str) -> Self {
        Self {
            change: change.to_string(),
            collisioni: Vec::new(),
            alte: None,
            basse: None,
            errore: Some(message.to_string()),
        }
    }
}

/// Compares one change against every other open change, deterministically.
///
/// A change id may repeat across projects: without `progetto` that is an
/// explicit ambiguity error, never a silent pick.
pub fn impatto(registry: &Registry, change_id: &str, progetto: &str) -> ImpattoReport {
    let matches: Vec<&Voce> = registry
        .voci
        .iter()
        .filter(|voce| voce.id == change_id && (progetto.is_empty() || voce.progetto == progetto))
        .collect();
    if matches.len() > 1 {
        return ImpattoReport::errore(
            change_id,
            "change omonima in piu progetti: indica il progetto",
        );
    }
    let Some(voce) = matches.first() else {
        return ImpattoReport::errore(change_id, "change non nel registro");
    };

    let miei_file: BTreeSet<&str> = voce.file.iter().map(String::as_str).collect();
    let miei_moduli: BTreeSet<String> = voce.file.iter().map(|file| module_of(file)).collect();
    let mie_capacita: BTreeSet<&str> = voce.capacita.iter().map(String::as_str).collect();

    let mut collisioni = Vec::new();
    for altra in &registry.voci {
        if altra.id == change_id && altra.progetto_path == voce.progetto_path {
            continue;
        }
        let stesso_progetto = altra.progetto_path == voce.progetto_path;
        if stesso_progetto {
            let suoi_file: BTreeSet<&str> = altra.file.iter().map(String::as_str).collect();
            for file in miei_file.intersection(&suoi_file) {
                collisioni.push(Collisione {
                    severita: Severita::Alta,
                    altra: altra.id.clone(),
                    progetto: altra.progetto.clone(),
                    file: Some((*file).to_string()),
                    capacita: None,
                    modulo: None,
                });
            }
        }
        let sue_capacita: BTreeSet<&str> = altra.capacita.iter().map(String::as_str).collect();
        for capacita in mie_capacita.intersection(&sue_capacita) {
            if capacita.starts_with("decisione:") {
                continue;
            }
            collisioni.push(Collisione {
                severita: Severita::Bassa,
                altra: altra.id.clone(),
                progetto: altra.progetto.clone(),
                file: None,
                capacita: Some((*capacita).to_string()),
                modulo: None,
            });
        }
        if stesso_progetto {
            let suoi_moduli: BTreeSet<String> =
                altra.file.iter().map(|file| module_of(file)).collect();
            for modulo in miei_moduli.intersection(&suoi_moduli) {
                let gia_visto = collisioni.iter().any(|collisione| {
                    collisione.altra == altra.id
                        && collisione
                            .file
                            .as_deref()
                            .is_some_and(|file| module_of(file) == *modulo)
                });
                if !gia_visto {
                    collisioni.push(Collisione {
                        severita: Severita::Bassa,
                        altra: altra.id.clone(),
                        progetto: altra.progetto.clone(),
                        file: None,
                        capacita: None,
                        modulo: Some(modulo.clone()),
                    });
                }
            }
        }
    }
    collisioni.sort_by(|a, b| {
        let a_alta = a.severita == Severita::Alta;
        let b_alta = b.severita == Severita::Alta;
        b_alta
            .cmp(&a_alta)
            .then_with(|| a.altra.cmp(&b.altra))
            .then_with(|| a.dove().cmp(b.dove()))
    });
    let alte = collisioni
        .iter()
        .filter(|collisione| collisione.severita == Severita::Alta)
        .count();
    let basse = collisioni.len() - alte;
    ImpattoReport {
        change: change_id.to_string(),
        collisioni,
        alte: Some(alte),
        basse: Some(basse),
        errore: None,
    }
}

/// The parent directory of a file path, or the path itself when it has none.
fn module_of(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() && parent != Path::new(".") => {
            parent.to_string_lossy().into_owned()
        }
        _ => path.to_string(),
    }
}

/// Renders an impact report the way the v1 CLI printed it.
pub fn render_impatto_text(report: &ImpattoReport) -> String {
    if let Some(errore) = &report.errore {
        return format!("impatto {}: {}\n", report.change, errore);
    }
    let mut lines = vec![format!(
        "impatto {}: {} alte, {} basse",
        report.change,
        report.alte.unwrap_or(0),
        report.basse.unwrap_or(0)
    )];
    for collisione in &report.collisioni {
        lines.push(format!(
            "- {}: {} ({}) — {}",
            collisione.severita.as_str(),
            collisione.altra,
            collisione.progetto,
            collisione.dove()
        ));
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn change_dir(root: &Path, project: &str, id: &str) -> PathBuf {
        let dir = root.join(project).join("openspec").join("changes").join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn voce_del_progetto_exact_then_docs_suffix() {
        let root = tempdir().unwrap();
        let dir = change_dir(root.path(), "ambiente", "c1");
        write_file(&dir.join("tasks.md"), "- [ ] 1.1 x\n");
        let registro = build_registry(&[root.path().to_path_buf()]);
        assert_eq!(
            voce_del_progetto(&registro, "ambiente").map(|voce| voce.id.as_str()),
            Some("c1")
        );
        assert_eq!(
            voce_del_progetto(&registro, "ambiente-docs").map(|voce| voce.id.as_str()),
            Some("c1")
        );
        assert!(voce_del_progetto(&registro, "assente").is_none());
    }

    #[test]
    fn naive_date_round_trips_and_counts_days() {
        let date = NaiveDate::from_ymd(2026, 12, 12).unwrap();
        assert_eq!(NaiveDate::parse("2026-12-12"), Some(date));
        assert_eq!(NaiveDate::parse("2026-02-29"), None);
        assert_eq!(
            NaiveDate::parse("2024-02-29"),
            NaiveDate::from_ymd(2024, 2, 29)
        );
        assert_eq!(NaiveDate::parse("12-12-2026"), None);
        assert_eq!(
            date.days_from(NaiveDate::from_ymd(2026, 12, 10).unwrap()),
            2
        );
        assert_eq!(
            date.minus_days(29),
            NaiveDate::from_ymd(2026, 11, 13).unwrap()
        );
        for ordinal in [-1_000, -1, 0, 1, 20_000] {
            assert_eq!(NaiveDate::from_ordinal(ordinal).to_ordinal(), ordinal);
        }
        assert_eq!(date.to_string(), "2026-12-12");
    }

    #[test]
    fn finds_changes_dirs_and_prunes_skipped_trees() {
        let root = tempdir().unwrap();
        change_dir(root.path(), "proj", "one");
        fs::create_dir_all(root.path().join("proj/_archivio/openspec/changes/ignored")).unwrap();
        fs::create_dir_all(root.path().join("proj/.hidden/openspec/changes/ignored")).unwrap();
        fs::create_dir_all(root.path().join("proj/docs/openspec/changes/two")).unwrap();

        let dirs = find_change_dirs(&[root.path().to_path_buf()]);
        assert_eq!(dirs.len(), 2);
        assert!(dirs
            .iter()
            .all(|(project, _)| project == &root.path().join("proj")));
        assert!(dirs
            .iter()
            .any(|(_, changes)| changes.ends_with(Path::new("proj/openspec/changes"))));
        assert!(dirs
            .iter()
            .any(|(_, changes)| changes.ends_with(Path::new("proj/docs/openspec/changes"))));
    }

    #[test]
    fn scans_tasks_plan_specs_and_decisions() {
        let root = tempdir().unwrap();
        let dir = change_dir(root.path(), "proj", "my-change");
        write_file(
            &dir.join("tasks.md"),
            "# Tasks\n\n- [x] 1.1 First slice\n- [ ] 1.2 Second slice\n- [x] Unnumbered done\n- [ ] 2.1 Blocked slice\nplain text\n",
        );
        write_file(
            &dir.join("plan.json"),
            r#"{
                "fette": {
                    "1.1": {"stato": "fatto", "file": ["src/a.rs"]},
                    "2.1": {"stato": "bloccato", "file": ["src/b.rs", "src/a.rs", 42]},
                    "bad": "not an object"
                },
                "decisioni": [
                    {"id": "D1", "stato": "aperta"},
                    {"id": "D2", "stato": "chiusa"},
                    "junk"
                ]
            }"#,
        );
        write_file(&dir.join("specs/regia-board/spec.md"), "spec");

        let registry = build_registry(&[root.path().to_path_buf()]);
        assert_eq!(registry.schema, SCHEMA);
        assert_eq!(registry.voci.len(), 1);
        let voce = &registry.voci[0];
        assert_eq!(voce.id, "my-change");
        assert_eq!(voce.progetto, "proj");
        assert_eq!(voce.stato, Stato::Bloccato);
        assert_eq!(voce.tasks_totali, 4);
        assert_eq!(voce.tasks_fatte, 2);
        assert_eq!(voce.fette.len(), 3);
        assert_eq!(
            voce.fette[0],
            Fetta {
                n: "1.1".to_string(),
                titolo: "First slice".to_string(),
                fatta: true,
            }
        );
        assert_eq!(voce.fette_bloccate, vec!["2.1".to_string()]);
        assert_eq!(
            voce.file,
            vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        );
        assert_eq!(
            voce.capacita,
            vec!["decisione:D1".to_string(), "regia-board".to_string()]
        );
        assert_eq!(voce.decisioni_aperte, vec!["D1".to_string()]);
    }

    #[test]
    fn impact_falls_back_to_proposal_and_reports_shared_files() {
        let root = tempdir().unwrap();
        for id in ["alpha", "beta"] {
            let dir = change_dir(root.path(), "proj", id);
            write_file(
                &dir.join("proposal.md"),
                "## Why\nx\n\n## Impact\n\n- src/regia/registry.rs\n- https://example.com\n\n## Next\n- ignored\n",
            );
        }
        let registry = build_registry(&[root.path().to_path_buf()]);
        assert_eq!(registry.voci.len(), 2);
        assert_eq!(
            registry.voci[0].file,
            vec!["src/regia/registry.rs".to_string()]
        );

        let report = impatto(&registry, "alpha", "");
        assert_eq!(report.errore, None);
        assert_eq!(report.alte, Some(1));
        assert_eq!(report.basse, Some(0));
        assert_eq!(report.collisioni[0].altra, "beta");
        assert_eq!(
            report.collisioni[0].file.as_deref(),
            Some("src/regia/registry.rs")
        );
        let rendered = render_impatto_text(&report);
        assert!(rendered.starts_with("impatto alpha: 1 alte, 0 basse\n"));
        assert!(rendered.contains("- alta: beta (proj) — src/regia/registry.rs"));
    }

    #[test]
    fn impact_reports_shared_module_when_files_differ() {
        let root = tempdir().unwrap();
        for (id, file) in [("alpha", "src/regia/a.rs"), ("beta", "src/regia/b.rs")] {
            let dir = change_dir(root.path(), "proj", id);
            write_file(&dir.join("proposal.md"), &format!("## Impact\n- {file}\n"));
        }
        let registry = build_registry(&[root.path().to_path_buf()]);
        let report = impatto(&registry, "alpha", "");
        assert_eq!(report.errore, None);
        assert_eq!(report.alte, Some(0));
        assert_eq!(report.basse, Some(1));
        assert_eq!(report.collisioni[0].modulo.as_deref(), Some("src/regia"));
    }

    #[test]
    fn impact_rejects_ambiguous_or_unknown_change_ids() {
        let root_a = tempdir().unwrap();
        let root_b = tempdir().unwrap();
        change_dir(root_a.path(), "pa", "dup");
        change_dir(root_b.path(), "pb", "dup");
        let registry = build_registry(&[root_a.path().to_path_buf(), root_b.path().to_path_buf()]);

        let ambiguous = impatto(&registry, "dup", "");
        assert_eq!(
            ambiguous.errore.as_deref(),
            Some("change omonima in piu progetti: indica il progetto")
        );
        assert!(impatto(&registry, "dup", "pa").errore.is_none());
        let unknown = impatto(&registry, "missing", "");
        assert_eq!(unknown.errore.as_deref(), Some("change non nel registro"));
        assert_eq!(
            render_impatto_text(&unknown),
            "impatto missing: change non nel registro\n"
        );
    }

    #[test]
    fn archived_voci_are_filtered_and_counted_by_date() {
        let root = tempdir().unwrap();
        let archive = root.path().join("proj/openspec/changes/archive");
        for name in [
            "2026-12-12-today",
            "2026-12-10-recent",
            "2026-11-20-month",
            "2025-01-01-old",
            "not-a-change",
            "2026-13-01-invalid",
        ] {
            fs::create_dir_all(archive.join(name)).unwrap();
        }
        fs::write(archive.join("2026-12-11-file"), "").unwrap();

        let today = NaiveDate::from_ymd(2026, 12, 12).unwrap();
        let archived = scan_archived(&[root.path().to_path_buf()], Some(today));
        assert_eq!(archived.totale, 4);
        let dates: Vec<&str> = archived
            .voci
            .iter()
            .map(|voce| voce.data.as_str())
            .collect();
        assert_eq!(
            dates,
            ["2026-12-12", "2026-12-10", "2026-11-20", "2025-01-01"]
        );
        assert_eq!(archived.voci[1].giorni, 2);
        assert_eq!(archived.voci[1].change, "recent");
        assert_eq!(archived.oggi, 1);
        assert_eq!(archived.settimana, 2);
        assert_eq!(archived.mese, 3);
        assert_eq!(archived.serie.len() as i64, SERIE_DAYS);
        let last = archived.serie.last().unwrap();
        assert_eq!(last.data, "2026-12-12");
        assert_eq!(last.n, 1);
        assert_eq!(archived.serie.first().unwrap().data, "2026-11-13");
    }

    #[test]
    fn registry_round_trips_through_disk() {
        let root = tempdir().unwrap();
        let dir = change_dir(root.path(), "proj", "round-trip");
        write_file(&dir.join("tasks.md"), "- [x] 1.1 Done\n- [ ] 1.2 Todo\n");
        write_file(&dir.join("proposal.md"), "## Impact\n- src/lib.rs\n");

        let registry = build_registry(&[root.path().to_path_buf()]);
        let out = root.path().join("state/registro.json");
        let written = write_registry(&out, &registry).unwrap();
        assert_eq!(written, out);
        assert!(out.is_file());

        let loaded = load_registry(&out).unwrap();
        assert_eq!(loaded, registry);

        let text = fs::read_to_string(&out).unwrap();
        assert!(text.contains("\"schema\": 1"));
        assert!(text.contains("\"voci\""));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn malformed_plan_and_missing_tasks_are_ignored() {
        let root = tempdir().unwrap();
        let dir = change_dir(root.path(), "proj", "empty");
        write_file(&dir.join("plan.json"), "{ not json");
        write_file(&dir.join("tasks.md"), "no checkboxes here\n");
        let registry = build_registry(&[root.path().to_path_buf()]);
        let voce = &registry.voci[0];
        assert_eq!(voce.stato, Stato::Pianificato);
        assert_eq!(voce.tasks_totali, 0);
        assert_eq!(voce.tasks_fatte, 0);
        assert!(voce.fette.is_empty());
        assert!(voce.file.is_empty());
    }

    /// Paths differ per machine, so both sides normalize the fixture root to
    /// `<ROOT>` and use forward slashes before comparing.
    fn normalized(value: &serde_json::Value, root: &Path) -> serde_json::Value {
        let root = root
            .display()
            .to_string()
            .replace('\\', "/")
            .trim_start_matches("//?/")
            .to_string();
        fn walk(value: &serde_json::Value, root: &str) -> serde_json::Value {
            match value {
                serde_json::Value::String(text) => {
                    let text = text.replace('\\', "/");
                    let text = text.trim_start_matches("//?/");
                    serde_json::Value::String(text.replace(root, "<ROOT>"))
                }
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.iter().map(|item| walk(item, root)).collect())
                }
                serde_json::Value::Object(map) => serde_json::Value::Object(
                    map.iter()
                        .map(|(key, value)| (key.clone(), walk(value, root)))
                        .collect(),
                ),
                other => other.clone(),
            }
        }
        walk(value, &root)
    }

    /// The golden files are the output of the regia v1 Python registry on this
    /// fixture tree (generated once, committed): the port must agree with it
    /// field by field, not just on the counts.
    #[test]
    fn matches_the_v1_python_output_on_the_golden_fixture() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/regia");
        let golden = |name: &str| -> serde_json::Value {
            serde_json::from_str(
                &fs::read_to_string(root.join("golden").join(format!("{name}.json"))).unwrap(),
            )
            .unwrap()
        };

        let registry = build_registry(&[root.clone()]);
        assert_eq!(
            normalized(&serde_json::to_value(&registry).unwrap(), &root),
            golden("registry"),
            "registry differs from the v1 Python output"
        );

        let archived = scan_archived(
            &[root.clone()],
            Some(NaiveDate::from_ymd(2026, 12, 12).unwrap()),
        );
        assert_eq!(
            normalized(&serde_json::to_value(&archived).unwrap(), &root),
            golden("archived"),
            "archived differs from the v1 Python output"
        );

        let report = impatto(&registry, "change-uno", "");
        assert_eq!(
            normalized(&serde_json::to_value(&report).unwrap(), &root),
            golden("impatto"),
            "impact report differs from the v1 Python output"
        );
    }
}
