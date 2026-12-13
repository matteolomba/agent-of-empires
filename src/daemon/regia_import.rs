//! Imports omp sessions already open in herdr as external, adoptable rows.
//!
//! herdr can host omp panes AoE never started. [`importa_sessioni_herdr`]
//! mirrors those panes into the profile's session store as rows marked
//! [`esterna`](crate::session::Instance), so they show up in the list without
//! AoE taking ownership of the pane: killing or deleting an external row
//! leaves the pane running, and only `aoe session adopt <id>` hands it over.
//! The import never opens, focuses, sends to, or closes a pane.
//!
//! The daemon runs it once at startup and then every [`IMPORT_INTERVAL`]
//! (five minutes) rather than once only: a pane opened later should appear
//! without a daemon restart, and every pass is a cheap idempotent snapshot
//! plus a storage write only when a new pane is found.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::server::AppState;
use crate::session::backend::{BackendKind, SessionBackend};
use crate::session::{projects, Instance, Storage};

/// Cadence of the periodic import pass; the first tick runs at startup.
pub const IMPORT_INTERVAL: Duration = Duration::from_secs(300);

/// What one import pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportReport {
    /// Panes mirrored into new external rows.
    pub importate: usize,
    /// Panes left alone: no cwd, outside the project registry, not omp, or
    /// already present in storage with that pane id.
    pub saltate: usize,
}

/// Mirrors the omp panes under the project registry into `storage`.
///
/// Idempotent: a pane already recorded (adopted or external, trashed or not)
/// is skipped, so a second pass imports nothing. Backend and storage failures
/// propagate; the caller decides whether to retry.
pub fn importa_sessioni_herdr(
    profile: &str,
    storage: &Storage,
    backend: &dyn SessionBackend,
) -> Result<ImportReport> {
    let radici = radici_progetti(profile)?;
    let panes = backend
        .list()
        .context("listing herdr panes for the session import")?;
    let mut report = ImportReport::default();
    storage.update(|righe, _| {
        for pane in panes {
            let Some(cwd) = pane.cwd.as_deref() else {
                report.saltate += 1;
                continue;
            };
            if !agente_omp(pane.agent.as_deref()) || !sotto_radici(Path::new(cwd), &radici) {
                report.saltate += 1;
                continue;
            }
            let pane_id = pane.handle.name.as_str();
            if righe
                .iter()
                .any(|riga| riga.herdr_pane_id.as_deref() == Some(pane_id))
            {
                report.saltate += 1;
                continue;
            }
            let mut instance = Instance::new(&titolo_pane(pane.agent.as_deref(), pane_id), cwd);
            instance.tool = "omp".to_string();
            instance.status = pane.status;
            instance.herdr_pane_id = Some(pane_id.to_string());
            instance.esterna = true;
            righe.push(instance);
            report.importate += 1;
        }
        Ok(())
    })?;
    tracing::info!(
        target: "session.regia_import",
        profile,
        importate = report.importate,
        saltate = report.saltate,
        "herdr session import"
    );
    Ok(report)
}

/// Adopts one external row: clears `esterna` only while its pane still exists.
///
/// Refuses a row that is not external (nothing to adopt) and a pane the
/// backend no longer lists (adopting it would leave AoE owning a dead
/// reference). The row is left untouched on refusal.
pub fn adotta_sessione(storage: &Storage, backend: &dyn SessionBackend, id: &str) -> Result<()> {
    let pani: HashSet<String> = backend
        .list()
        .context("listing herdr panes before adoption")?
        .into_iter()
        .map(|pane| pane.handle.name)
        .collect();
    storage.update(|righe, _| {
        let riga = righe
            .iter_mut()
            .find(|riga| riga.id == id)
            .with_context(|| format!("session {id} is not in this profile"))?;
        anyhow::ensure!(
            riga.esterna,
            "session {} is not an external herdr session",
            riga.title
        );
        let pane = riga
            .herdr_pane_id
            .as_deref()
            .context("external session has no herdr pane id")?;
        anyhow::ensure!(
            pani.contains(pane),
            "herdr pane {pane} no longer exists; the session cannot be adopted"
        );
        riga.esterna = false;
        Ok(())
    })
}

/// Spawns the import loop on the current runtime.
pub fn spawn_regia_import(state: Arc<AppState>) -> tokio::task::JoinHandle<()> {
    let shutdown = state.shutdown.clone();
    tokio::spawn(async move { run_regia_import(state, shutdown).await })
}

/// Runs the import loop until `shutdown` is cancelled.
async fn run_regia_import(state: Arc<AppState>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(IMPORT_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {
                if state.read_only {
                    continue;
                }
                let profile = state.served_profile().to_string();
                let lavoro = state.clone();
                match tokio::task::spawn_blocking(move || importa_una_volta(&lavoro, &profile)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(
                        target: "server.regia_import",
                        %error,
                        "herdr import failed; retrying next interval"
                    ),
                    Err(error) => tracing::warn!(
                        target: "server.regia_import",
                        %error,
                        "herdr import task did not finish"
                    ),
                }
            }
        }
    }
}

/// One import pass over the served profile.
fn importa_una_volta(state: &AppState, profile: &str) -> Result<()> {
    let backend = match crate::session::backend::backend_for(BackendKind::Herdr) {
        Ok(backend) => backend,
        Err(error) => {
            tracing::debug!(
                target: "server.regia_import",
                %error,
                "herdr backend unavailable; session import skipped"
            );
            return Ok(());
        }
    };
    let storage = Storage::open(profile, state.session_service.file_watch.clone())?;
    importa_sessioni_herdr(profile, &storage, backend)?;
    Ok(())
}

/// Project roots of `profile`, the same source the regia tick scans.
fn radici_progetti(profile: &str) -> Result<Vec<PathBuf>> {
    Ok(projects::load_merged(profile)?
        .into_iter()
        .filter(|project| !project.path.is_empty())
        .map(|project| PathBuf::from(project.path))
        .collect())
}

/// Whether `cwd` falls under one of the registry roots.
fn sotto_radici(cwd: &Path, radici: &[PathBuf]) -> bool {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    radici.iter().any(|radice| {
        let radice = radice.canonicalize().unwrap_or_else(|_| radice.clone());
        cwd.starts_with(&radice)
    })
}

/// Whether a herdr `agent` names omp, including compound names like
/// `docker-code+omp`; token equality keeps `compose` from matching.
fn agente_omp(agent: Option<&str>) -> bool {
    agent.is_some_and(|agent| {
        agent
            .split(|carattere: char| !carattere.is_ascii_alphanumeric())
            .any(|parte| parte == "omp")
    })
}

/// Human title of an imported row: the reported agent plus its pane.
fn titolo_pane(agent: Option<&str>, pane: &str) -> String {
    match agent {
        Some(agent) if !agent.is_empty() => format!("{agent} ({pane})"),
        _ => format!("omp ({pane})"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    use serde_json::{json, Value};
    use serial_test::serial;

    use super::*;
    use crate::session::backend::herdr_backend::{with_test_socket, HerdrBackend};
    use crate::session::test_support::isolate_app_dir_at;
    use crate::session::{Project, ProjectScope};

    fn temp_socket() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("herdr.sock");
        (dir, path)
    }

    fn read_request(socket: &mut UnixStream) -> Value {
        let mut line = String::new();
        BufReader::new(&*socket).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(socket: &mut UnixStream, request: &Value, result: Value) {
        let id = request["id"].clone();
        socket
            .write_all(
                serde_json::json!({ "id": id, "result": result })
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        socket.write_all(b"\n").unwrap();
    }

    /// Serves `calls` snapshot requests, each with the same panes.
    fn serve_snapshots(
        listener: UnixListener,
        panes: Value,
        calls: usize,
    ) -> std::thread::JoinHandle<Vec<Value>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..calls {
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                reply(
                    &mut socket,
                    &request,
                    json!({"type": "session_snapshot", "snapshot": {"panes": panes.clone()}}),
                );
                requests.push(request);
            }
            requests
        })
    }

    fn scrivi_registro(root: &Path) -> anyhow::Result<()> {
        let path = crate::session::get_app_dir()?.join("projects.json");
        let projects = vec![Project::new(
            "progetto",
            root.to_string_lossy(),
            ProjectScope::Global,
        )];
        fs::write(path, serde_json::to_vec(&projects)?)?;
        Ok(())
    }

    fn riga_esterna(pane: &str) -> Instance {
        let mut instance = Instance::new("omp esterno", "/tmp");
        instance.tool = "omp".to_string();
        instance.herdr_pane_id = Some(pane.to_string());
        instance.esterna = true;
        instance
    }

    #[test]
    #[serial]
    fn importa_una_volta_e_poi_deduplica() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let _guard = isolate_app_dir_at(home.path());
        let radice = home.path().join("progetto");
        let sotto = radice.join("sub");
        let fuori = home.path().join("fuori");
        fs::create_dir_all(&sotto)?;
        fs::create_dir_all(&fuori)?;
        let radice = radice.canonicalize()?;
        let sotto = sotto.canonicalize()?;
        let fuori = fuori.canonicalize()?;
        scrivi_registro(&radice)?;
        let profile = "default";
        crate::session::create_profile(profile)?;
        let storage = Storage::open_unwatched(profile)?;
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path)?;
        let panes = json!([
            {"pane_id": "w0:p1", "cwd": sotto.to_string_lossy(), "agent": "docker-code+omp", "agent_status": "working"},
            {"pane_id": "w0:p2", "cwd": fuori.to_string_lossy(), "agent": "omp", "agent_status": "idle"},
            {"pane_id": "w0:p3", "cwd": radice.to_string_lossy(), "agent": "claude", "agent_status": "idle"}
        ]);
        let server = serve_snapshots(listener, panes, 2);
        let primo = with_test_socket(&path, || {
            importa_sessioni_herdr(profile, &storage, &HerdrBackend)
        })?;
        let secondo = with_test_socket(&path, || {
            importa_sessioni_herdr(profile, &storage, &HerdrBackend)
        })?;
        assert_eq!(
            primo,
            ImportReport {
                importate: 1,
                saltate: 2
            }
        );
        assert_eq!(
            secondo,
            ImportReport {
                importate: 0,
                saltate: 3
            }
        );
        let righe = storage.load()?;
        assert_eq!(righe.len(), 1);
        assert_eq!(righe[0].herdr_pane_id.as_deref(), Some("w0:p1"));
        assert_eq!(righe[0].tool, "omp");
        assert_eq!(righe[0].project_path, sotto.to_string_lossy());
        assert!(righe[0].esterna);
        assert_eq!(righe[0].status, crate::session::Status::Running);
        assert!(righe[0].title.contains("w0:p1"));
        server.join().unwrap();
        Ok(())
    }

    #[test]
    #[serial]
    fn adotta_solo_con_il_pane_ancora_presente() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let _guard = isolate_app_dir_at(home.path());
        let profile = "default";
        crate::session::create_profile(profile)?;
        let storage = Storage::open_unwatched(profile)?;
        let id = storage.update(|righe, _| {
            let instance = riga_esterna("w0:p7");
            let id = instance.id.clone();
            righe.push(instance);
            Ok(id)
        })?;

        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path)?;
        let server = serve_snapshots(
            listener,
            json!([{"pane_id": "w0:p7", "cwd": "/tmp", "agent": "omp"}]),
            1,
        );
        with_test_socket(&path, || adotta_sessione(&storage, &HerdrBackend, &id))?;
        server.join().unwrap();
        let riga = storage
            .load()?
            .into_iter()
            .find(|riga| riga.id == id)
            .expect("row survives adoption");
        assert!(!riga.esterna);
        Ok(())
    }

    #[test]
    #[serial]
    fn adozione_rifiutata_senza_pane_lascia_la_riga_esterna() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let _guard = isolate_app_dir_at(home.path());
        let profile = "default";
        crate::session::create_profile(profile)?;
        let storage = Storage::open_unwatched(profile)?;
        let id = storage.update(|righe, _| {
            let instance = riga_esterna("w0:p8");
            let id = instance.id.clone();
            righe.push(instance);
            Ok(id)
        })?;
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path)?;
        let server = serve_snapshots(listener, json!([]), 1);
        let esito = with_test_socket(&path, || adotta_sessione(&storage, &HerdrBackend, &id));
        assert!(esito.is_err());
        server.join().unwrap();
        let riga = storage
            .load()?
            .into_iter()
            .find(|riga| riga.id == id)
            .expect("row survives refusal");
        assert!(riga.esterna);
        Ok(())
    }

    #[test]
    fn il_kill_di_una_esterna_non_chiude_il_pane() -> anyhow::Result<()> {
        let (_dir, path) = temp_socket();
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let instance = riga_esterna("w0:p9");
        with_test_socket(&path, || instance.kill_locked())?;
        // No connection reached the mock: the pane was never addressed.
        assert!(listener.accept().is_err());
        Ok(())
    }
}
