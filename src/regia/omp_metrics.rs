//! omp session metrics: duration, tokens and cost read from omp's session
//! JSONL files, with an mtime+size cache.
//!
//! Ported from the regia v1 Python `_metriche_sessione` helper in
//! `regia_web.py` and matched to the session format written by omp:
//! `packages/coding-agent/src/session/session-entries.ts` defines every JSONL
//! line as a record carrying an ISO-8601 `timestamp`; assistant messages carry
//! `message.usage` while `model_usage` records carry `usage`, both shaped like
//! `Usage` in `packages/catalog/src/types.ts` (`input`, `output`, `cacheRead`,
//! `cacheWrite`, `totalTokens`, `cost.total`).
//!
//! Session files live under `<sessions root>/<slug of the cwd>/<file>.jsonl`;
//! the slug encoding mirrors `getDefaultSessionDirName` in
//! `packages/coding-agent/src/session/session-paths.ts`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::Value;

/// Metrics extracted from a single omp session file.
///
/// Every optional field is `None` when the file carries no evidence for it
/// (no usage record, fewer than two valid timestamps). A malformed line never
/// fails the read; only an I/O error does.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionMetrics {
    /// Wall-clock span between the first and the last timestamped record.
    pub durata: Option<Duration>,
    /// Prompt-side tokens: `input + cacheRead + cacheWrite` summed over the
    /// usage records (cached and uncached prompt buckets together).
    pub token_in: Option<u64>,
    /// Output tokens (`output`) summed over the usage records.
    pub token_out: Option<u64>,
    /// `totalTokens` summed over the usage records, the figure regia v1 showed.
    pub total_tokens: Option<u64>,
    /// `cost.total` summed over the usage records, in the provider's unit.
    pub costo: Option<f64>,
}

/// Reads the metrics of one omp session file.
///
/// Lines that are not valid JSON (or lack the expected shape) are skipped;
/// only failing to open or read the file is an error.
pub fn read_session_metrics(path: &Path) -> Result<SessionMetrics> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut accumulator = Accumulator::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(stamp) = record
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp)
        {
            accumulator.first_stamp.get_or_insert(stamp);
            accumulator.last_stamp = Some(stamp);
            accumulator.stamp_count += 1;
        }
        let Some(usage) = record_usage(&record) else {
            continue;
        };
        let has_usage_field = ["totalTokens", "input", "output", "cacheRead", "cacheWrite"]
            .iter()
            .any(|field| usage.get(*field).is_some());
        if !has_usage_field {
            continue;
        }
        accumulator.seen_usage = true;
        accumulator.token_in = accumulator
            .token_in
            .saturating_add(count(usage.get("input")))
            .saturating_add(count(usage.get("cacheRead")))
            .saturating_add(count(usage.get("cacheWrite")));
        accumulator.token_out = accumulator
            .token_out
            .saturating_add(count(usage.get("output")));
        accumulator.total_tokens = accumulator
            .total_tokens
            .saturating_add(count(usage.get("totalTokens")));
        if let Some(cost) = usage
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
        {
            accumulator.cost += cost;
        }
    }
    Ok(accumulator.finish())
}

/// Cache of session metrics keyed by path, invalidated when the file's mtime
/// or size changes (the same key regia v1 used).
#[derive(Debug, Default)]
pub struct MetricsCache {
    entries: HashMap<PathBuf, (CacheKey, SessionMetrics)>,
}

impl MetricsCache {
    /// Creates an empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the metrics for `path`, re-reading the file only when its mtime
    /// or size changed since the cached read.
    pub fn get(&mut self, path: &Path) -> Result<&SessionMetrics> {
        let metadata = fs::metadata(path)?;
        let key = CacheKey {
            mtime: metadata.modified()?,
            size: metadata.len(),
        };
        let stale = self
            .entries
            .get(path)
            .is_none_or(|(cached, _)| *cached != key);
        if stale {
            let metrics = read_session_metrics(path)?;
            self.entries.insert(path.to_path_buf(), (key, metrics));
        }
        Ok(&self.entries.get(path).expect("entry inserted above").1)
    }
}

/// Finds the newest omp session file for `cwd` under `sessions_root`.
///
/// The cwd is encoded with omp's slug rule (`getDefaultSessionDirName`) and the
/// newest `*.jsonl` below that bucket wins, matching regia v1's mtime ordering.
/// Returns `None` when the bucket is missing or holds no session file.
pub fn latest_session_file(cwd: &Path, sessions_root: &Path) -> Option<PathBuf> {
    let cwd = canonical_or_absolute(cwd);
    let home = home_dir().map(|home| canonical_or_absolute(&home));
    let temp_root = canonical_or_absolute(&std::env::temp_dir());
    let bucket = sessions_root.join(session_dir_name(&cwd, home.as_deref(), &temp_root));
    if !bucket.is_dir() {
        return None;
    }
    newest_jsonl(&bucket)
}

/// Default omp session store: `<home>/.omp/agent/sessions`.
///
/// A `PI_CONFIG_DIR` override or a profile store
/// (`~/.omp/profiles/<name>/agent/sessions`) is not resolved here: regia v1
/// read the default store, and a session row carries no profile.
pub fn default_sessions_root() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".omp").join("agent").join("sessions"))
}

/// Cache key of one read: the file's mtime and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    mtime: SystemTime,
    size: u64,
}

/// The session bucket [`latest_session_file`] reads for `cwd`, for tests that
/// place fixture files in a temporary sessions root.
#[cfg(test)]
pub(crate) fn session_bucket_for(cwd: &Path, sessions_root: &Path) -> PathBuf {
    let cwd = canonical_or_absolute(cwd);
    let home = home_dir().map(|home| canonical_or_absolute(&home));
    let temp_root = canonical_or_absolute(&std::env::temp_dir());
    sessions_root.join(session_dir_name(&cwd, home.as_deref(), &temp_root))
}

/// Running totals while a session file is scanned.
#[derive(Debug, Default)]
struct Accumulator {
    token_in: u64,
    token_out: u64,
    total_tokens: u64,
    cost: f64,
    seen_usage: bool,
    first_stamp: Option<(i64, u32)>,
    last_stamp: Option<(i64, u32)>,
    stamp_count: usize,
}

impl Accumulator {
    fn finish(self) -> SessionMetrics {
        let durata = match (self.first_stamp, self.last_stamp) {
            (Some(first), Some(last)) if self.stamp_count >= 2 => timestamp_span(first, last),
            _ => None,
        };
        SessionMetrics {
            durata,
            token_in: self.seen_usage.then_some(self.token_in),
            token_out: self.seen_usage.then_some(self.token_out),
            total_tokens: self.seen_usage.then_some(self.total_tokens),
            costo: self.seen_usage.then_some(self.cost),
        }
    }
}

/// The usage object of a session record: `message.usage` for message entries,
/// `usage` for `model_usage` entries.
fn record_usage(record: &Value) -> Option<&Value> {
    let usage = record
        .get("message")
        .and_then(|message| message.get("usage"))
        .or_else(|| record.get("usage"))?;
    usage.is_object().then_some(usage)
}

/// Reads a non-negative numeric field, treating a missing or bogus value as 0.
fn count(value: Option<&Value>) -> u64 {
    match value {
        Some(value) => value
            .as_u64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|number| number.is_finite() && *number >= 0.0)
                    .map(|number| number as u64)
            })
            .unwrap_or(0),
        None => 0,
    }
}

/// Difference between two parsed timestamps, `None` when the last precedes
/// the first.
fn timestamp_span(first: (i64, u32), last: (i64, u32)) -> Option<Duration> {
    let nanos = (i128::from(last.0) - i128::from(first.0)) * 1_000_000_000
        + (i128::from(last.1) - i128::from(first.1));
    let nanos = u64::try_from(nanos).ok()?;
    Some(Duration::new(
        nanos / 1_000_000_000,
        (nanos % 1_000_000_000) as u32,
    ))
}

/// Parses the ISO-8601 timestamps omp writes into epoch seconds and nanos.
///
/// Accepts `YYYY-MM-DDTHH:MM:SS[.fraction]` followed by `Z`, a `+HH:MM` /
/// `-HH:MM` offset, or nothing.
fn parse_timestamp(text: &str) -> Option<(i64, u32)> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let year = digits(bytes, 0, 4)? as i32;
    if bytes[4] != b'-' {
        return None;
    }
    let month = digits(bytes, 5, 2)?;
    if bytes[7] != b'-' {
        return None;
    }
    let day = digits(bytes, 8, 2)?;
    if bytes[10] != b'T' && bytes[10] != b' ' {
        return None;
    }
    let hour = digits(bytes, 11, 2)?;
    if bytes[13] != b':' {
        return None;
    }
    let minute = digits(bytes, 14, 2)?;
    if bytes[16] != b':' {
        return None;
    }
    let second = digits(bytes, 17, 2)?;

    let mut index = 19;
    let mut nanos = 0u32;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return None;
        }
        let mut scale = 100_000_000u32;
        for &digit in &bytes[start..index] {
            if scale == 0 {
                break;
            }
            nanos += u32::from(digit - b'0') * scale;
            scale /= 10;
        }
    }
    let offset_seconds = match bytes.get(index) {
        None => 0i64,
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            if bytes.len() != index + 6 || bytes[index + 3] != b':' {
                return None;
            }
            let offset_hours = i64::from(digits(bytes, index + 1, 2)?);
            let offset_minutes = i64::from(digits(bytes, index + 4, 2)?);
            if offset_hours > 23 || offset_minutes > 59 {
                return None;
            }
            let magnitude = offset_hours * 3600 + offset_minutes * 60;
            if *sign == b'-' {
                -magnitude
            } else {
                magnitude
            }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let epoch = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
        - offset_seconds;
    Some((epoch, nanos))
}

/// Reads `count` ASCII digits starting at `start`.
fn digits(bytes: &[u8], start: usize, count: usize) -> Option<u32> {
    let slice = bytes.get(start..start + count)?;
    let mut value = 0u32;
    for &byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(if month <= 2 { year - 1 } else { year });
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// omp's session directory name for `cwd`, mirroring `getDefaultSessionDirName`.
///
/// The temp root wins over the home directory (it may nest inside it), then a
/// home-relative name, then the legacy absolute form.
fn session_dir_name(cwd: &Path, home: Option<&Path>, temp_root: &Path) -> String {
    if let Ok(relative) = cwd.strip_prefix(temp_root) {
        return encode_relative("-tmp", relative);
    }
    if let Some(home) = home {
        if let Ok(relative) = cwd.strip_prefix(home) {
            return encode_relative("-", relative);
        }
    }
    let absolute = cwd.to_string_lossy();
    let trimmed = absolute.trim_start_matches(['/', '\\']);
    format!("--{}--", encode_path(trimmed))
}

/// Joins a scope prefix to an encoded relative path, omp style.
fn encode_relative(prefix: &str, relative: &Path) -> String {
    let encoded = encode_path(&relative.to_string_lossy());
    if encoded.is_empty() {
        return prefix.to_string();
    }
    if prefix.ends_with('-') {
        format!("{prefix}{encoded}")
    } else {
        format!("{prefix}-{encoded}")
    }
}

/// Encodes path separators and drive colons the way omp names session dirs.
fn encode_path(text: &str) -> String {
    text.replace(['/', '\\', ':'], "-")
}

/// Newest `*.jsonl` file below `root`, recursing into subdirectories.
fn newest_jsonl(root: &Path) -> Option<PathBuf> {
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file()
                || path.extension().and_then(|extension| extension.to_str()) != Some("jsonl")
            {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
                continue;
            };
            let better = match &newest {
                None => true,
                Some((time, existing)) => {
                    modified > *time || (modified == *time && path > *existing)
                }
            };
            if better {
                newest = Some((modified, path));
            }
        }
    }
    newest.map(|(_, path)| path)
}

/// Absolute, symlink-resolved form of `path` when it exists, else its absolute
/// spelling. Mirrors omp's `resolveEquivalentPath`.
fn canonical_or_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let resolved = fs::canonicalize(&absolute).unwrap_or(absolute);
    strip_verbatim_prefix(resolved)
}

/// Drops Windows' `\\?\` verbatim prefix so paths compare like omp's.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// The user's home directory from the environment.
fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                Some(PathBuf::from(drive).join(path))
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    const HEADER: &str =
        r#"{"type":"session","id":"s1","timestamp":"2026-01-01T10:00:00.000Z","cwd":"/tmp/p"}"#;
    const ASSISTANT: &str = r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T10:00:05.000Z","message":{"role":"assistant","usage":{"input":100,"output":50,"cacheRead":10,"cacheWrite":5,"totalTokens":165,"cost":{"input":0.004,"output":0.005,"cacheRead":0.0,"cacheWrite":0.0,"total":0.01}}}}"#;
    const MODEL_USAGE: &str = r#"{"type":"model_usage","id":"u1","parentId":null,"timestamp":"2026-01-01T10:05:30.500Z","purpose":"title","usage":{"input":20,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":30,"cost":{"total":0.005}}}"#;

    fn write_session(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempdir().unwrap();
        let path = directory.path().join("2026-01-01T10-00-00-000Z_s1.jsonl");
        fs::write(&path, contents).unwrap();
        (directory, path)
    }

    #[test]
    fn reads_real_session_format() {
        let contents = format!("{HEADER}\n{ASSISTANT}\n{{not json at all\n{MODEL_USAGE}\n");
        let (_directory, path) = write_session(&contents);
        let metrics = read_session_metrics(&path).unwrap();
        assert_eq!(metrics.durata, Some(Duration::new(330, 500_000_000)));
        assert_eq!(metrics.token_in, Some(135));
        assert_eq!(metrics.token_out, Some(60));
        assert_eq!(metrics.total_tokens, Some(195));
        assert_eq!(metrics.costo, Some(0.015));
    }

    #[test]
    fn skips_malformed_lines() {
        let contents = format!("not json\n[1,2,3]\n{ASSISTANT}\n{{\"broken\":\n");
        let (_directory, path) = write_session(&contents);
        let metrics = read_session_metrics(&path).unwrap();
        assert_eq!(metrics.token_out, Some(50));
        // A single timestamp cannot give a duration.
        assert_eq!(metrics.durata, None);
    }

    #[test]
    fn missing_file_is_an_error() {
        let directory = tempdir().unwrap();
        assert!(read_session_metrics(&directory.path().join("missing.jsonl")).is_err());
    }

    #[test]
    fn empty_file_has_no_metrics() {
        let (_directory, path) = write_session("");
        let metrics = read_session_metrics(&path).unwrap();
        assert_eq!(metrics, SessionMetrics::default());
    }

    #[test]
    fn parses_timestamps_with_offsets_and_fractions() {
        assert_eq!(
            parse_timestamp("2026-01-01T10:00:00Z"),
            Some((1_767_261_600, 0))
        );
        assert_eq!(
            parse_timestamp("2026-01-01T11:00:00+01:00"),
            Some((1_767_261_600, 0))
        );
        assert_eq!(
            parse_timestamp("2026-01-01T10:00:00.25Z"),
            Some((1_767_261_600, 250_000_000))
        );
        assert_eq!(parse_timestamp("garbage"), None);
        assert_eq!(parse_timestamp("2026-13-01T10:00:00Z"), None);
    }

    #[test]
    fn cache_does_not_reread_while_mtime_and_size_hold() {
        let (_directory, path) = write_session(ASSISTANT);
        let mut cache = MetricsCache::new();
        let first = cache.get(&path).unwrap() as *const SessionMetrics;
        let second = cache.get(&path).unwrap() as *const SessionMetrics;
        assert_eq!(first, second);
    }

    #[test]
    fn cache_invalidates_on_size_change() {
        let (_directory, path) = write_session(ASSISTANT);
        let mut cache = MetricsCache::new();
        assert_eq!(cache.get(&path).unwrap().total_tokens, Some(165));
        let appended = format!("{ASSISTANT}\n{MODEL_USAGE}\n");
        fs::write(&path, appended).unwrap();
        assert_eq!(cache.get(&path).unwrap().total_tokens, Some(195));
    }

    #[test]
    fn cache_reports_missing_file() {
        let directory = tempdir().unwrap();
        let mut cache = MetricsCache::new();
        assert!(cache.get(&directory.path().join("missing.jsonl")).is_err());
    }

    #[test]
    fn session_dir_name_matches_omp_slug() {
        let home = Path::new("/home/user");
        let temp_root = Path::new("/tmp");
        assert_eq!(
            session_dir_name(Path::new("/tmp/project/sub"), Some(home), temp_root),
            "-tmp-project-sub"
        );
        assert_eq!(
            session_dir_name(Path::new("/home/user/dev/app"), Some(home), temp_root),
            "-dev-app"
        );
        assert_eq!(
            session_dir_name(Path::new("/opt/data/app"), Some(home), temp_root),
            "--opt-data-app--"
        );
        assert_eq!(
            session_dir_name(Path::new("/home/user"), Some(home), temp_root),
            "-"
        );
    }

    #[test]
    fn latest_session_file_picks_newest() {
        let working = tempdir().unwrap();
        let sessions_root = tempdir().unwrap();
        let cwd = working.path().join("project");
        fs::create_dir_all(&cwd).unwrap();
        let cwd = canonical_or_absolute(&cwd);
        let home = home_dir().map(|home| canonical_or_absolute(&home));
        let temp_root = canonical_or_absolute(&std::env::temp_dir());
        let bucket = sessions_root
            .path()
            .join(session_dir_name(&cwd, home.as_deref(), &temp_root));
        fs::create_dir_all(&bucket).unwrap();

        let older = bucket.join("older.jsonl");
        fs::write(&older, ASSISTANT).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let newer = bucket.join("newer.jsonl");
        fs::write(&newer, MODEL_USAGE).unwrap();

        assert_eq!(latest_session_file(&cwd, sessions_root.path()), Some(newer));
    }

    #[test]
    fn latest_session_file_missing_bucket() {
        let working = tempdir().unwrap();
        let sessions_root = tempdir().unwrap();
        assert_eq!(
            latest_session_file(working.path(), sessions_root.path()),
            None
        );
    }
}
