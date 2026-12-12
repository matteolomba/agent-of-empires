//! Daemon implementation of the dispatch launch seam over the herdr backend.
//!
//! [`crate::regia::dispatch`] decides *what* may start; this module is the only
//! effect: it creates a `omp` pane on the herdr substrate, records the AoE
//! session row, and types the planned prompt into it. It uses the same
//! [`SessionBackend`](crate::session::backend::SessionBackend) the daemon's
//! create path uses for `omp` ([`backend_for`] with
//! [`BackendKind::Herdr`]), so a herdr test socket exercises the real wire
//! calls.
//!
//! The launcher is synchronous because the dispatch pass runs inside the
//! daemon tick's `spawn_blocking`; the backend and storage calls are blocking
//! anyway.
//!
//! A failed launch never leaves a half-created session behind: the pane is
//! closed and the row removed before the error is reported.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use crate::file_watch::FileWatchService;
use crate::regia::dispatch::{Avvia, EsitoAvvio, PianoDispatch};
use crate::session::backend::{backend_for, BackendKind, SessionHandle, SessionSpec};
use crate::session::{Instance, Status, Storage};

/// The omp flag carrying a model override, from the agent's managed arguments.
const MODEL_FLAG: &str = "--model";

/// Where one approved queue entry runs: the project root and change id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destinazione {
    /// Project root the agent starts in.
    pub cwd: PathBuf,
    /// OpenSpec change the prompt targets, used in the session title.
    pub change: String,
}

/// Launches one planned dispatch as an `omp` session on herdr.
///
/// Queue entries are keyed by [`PianoDispatch::chiave`]; an entry without a
/// destination is refused rather than launched into an arbitrary directory.
pub struct HerdrAvvia {
    profile: String,
    destinazioni: BTreeMap<String, Destinazione>,
    /// Watch service of the daemon profile, so the new row is published.
    file_watch: Arc<FileWatchService>,
}

impl HerdrAvvia {
    /// Builds a launcher for `profile` with one destination per queue voice id.
    pub fn new(
        profile: impl Into<String>,
        destinazioni: BTreeMap<String, Destinazione>,
        file_watch: Arc<FileWatchService>,
    ) -> Self {
        Self {
            profile: profile.into(),
            destinazioni,
            file_watch,
        }
    }

    /// Creates, records and prompts one session, cleaning up on any failure.
    fn prova(&mut self, piano: &PianoDispatch) -> Result<String> {
        let destinazione = self
            .destinazioni
            .get(&piano.chiave)
            .ok_or_else(|| anyhow!("nessun progetto per la voce {}", piano.chiave))?;
        let backend = backend_for(BackendKind::Herdr).context("backend herdr non disponibile")?;
        let cwd = destinazione.cwd.to_string_lossy().into_owned();
        let titolo = titolo_sessione(&destinazione.change);
        let mut istanza = Instance::new(&titolo, &cwd);
        istanza.tool = "omp".to_string();
        istanza.source_profile = self.profile.clone();
        istanza.status = Status::Starting;
        istanza.agent_model = piano.modello.clone();
        let comando = comando_omp(&istanza, piano.modello.as_deref());
        let id = istanza.id.clone();
        let storage = Storage::new(&self.profile, self.file_watch.clone())
            .context("aprendo lo storage delle sessioni per il dispatch")?;
        let riga = istanza.clone();
        storage
            .update(|righe, _| {
                righe.push(riga);
                Ok(())
            })
            .context("registrando la sessione del dispatch")?;

        let mut handle: Option<SessionHandle> = None;
        let esito = (|| -> Result<()> {
            let spec = SessionSpec {
                instance_id: &id,
                title: &titolo,
                cwd: &cwd,
                command: Some(comando.as_str()),
                profile: &self.profile,
                size: None,
            };
            let creato = backend
                .create(&spec)
                .with_context(|| format!("creando la pane herdr per la voce {}", piano.chiave))?;
            handle = Some(creato.clone());
            storage
                .update(|righe, _| {
                    if let Some(riga) = righe.iter_mut().find(|riga| riga.id == id) {
                        riga.herdr_pane_id = Some(creato.name.clone());
                        riga.status = Status::Running;
                    }
                    Ok(())
                })
                .context("registrando la pane herdr della sessione")?;
            backend
                .send_keys(
                    &creato,
                    &piano.prompt,
                    Duration::from_millis(istanza.send_keys_enter_delay()),
                )
                .with_context(|| format!("inviando il prompt alla voce {}", piano.chiave))?;
            Ok(())
        })();

        if let Err(errore) = esito {
            if let Some(handle) = &handle {
                if let Err(pulizia) = backend.kill(handle) {
                    tracing::warn!(
                        target: "server.regia_dispatch",
                        session = %id,
                        %pulizia,
                        "chiusura della pane herdr fallita dopo un avvio fallito"
                    );
                }
            }
            if let Err(pulizia) = storage.update(|righe, _| {
                righe.retain(|riga| riga.id != id);
                Ok(())
            }) {
                tracing::warn!(
                    target: "server.regia_dispatch",
                    session = %id,
                    %pulizia,
                    "rimozione della riga fallita dopo un avvio fallito"
                );
            }
            return Err(errore);
        }
        Ok(id)
    }
}

impl Avvia for HerdrAvvia {
    fn avvia(&mut self, piano: &PianoDispatch) -> EsitoAvvio {
        match self.prova(piano) {
            Ok(sessione) => EsitoAvvio::Avviata { sessione },
            Err(errore) => EsitoAvvio::Errore(format!("{errore:#}")),
        }
    }
}

/// Session title: the change id, so the row is recognizable in the session list.
fn titolo_sessione(change: &str) -> String {
    let change = change.trim();
    if change.is_empty() {
        "regia".to_string()
    } else {
        format!("regia {change}")
    }
}

/// The omp command line, with the model override quoted for the shell.
fn comando_omp(istanza: &Instance, modello: Option<&str>) -> String {
    let base = istanza.get_tool_command().into_owned();
    match modello.map(str::trim).filter(|modello| !modello.is_empty()) {
        Some(modello) => format!(
            "{base} {MODEL_FLAG} {}",
            crate::session::environment::shell_escape(modello)
        ),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regia::dispatch::{esegui, ContestoDispatch};
    use crate::session::backend::herdr_backend::with_test_socket;
    use crate::session::test_support::isolate_app_dir;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::thread::JoinHandle;

    const PROFILE: &str = "regia-test";

    fn piano(chiave: &str, prompt: &str) -> PianoDispatch {
        PianoDispatch {
            azione: crate::regia::dispatch::Azione::Miglioramenti,
            prompt: prompt.to_string(),
            modello: None,
            chiave: chiave.to_string(),
        }
    }

    fn destinazione(cwd: &std::path::Path) -> Destinazione {
        Destinazione {
            cwd: cwd.to_path_buf(),
            change: "change".to_string(),
        }
    }

    fn read_request(socket: &mut UnixStream) -> Value {
        let mut line = String::new();
        BufReader::new(&*socket).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(socket: &mut UnixStream, request: &Value, result: Value) {
        let id = request["id"].clone();
        socket
            .write_all(json!({ "id": id, "result": result }).to_string().as_bytes())
            .unwrap();
        socket.write_all(b"\n").unwrap();
    }

    /// Serves `creazioni` create+prompt groups; `fallisci_apertura` makes the
    /// first `terminal.open` answer with an error.
    fn serve(
        listener: UnixListener,
        cwd: String,
        creazioni: usize,
        fallisci_apertura: bool,
    ) -> JoinHandle<Vec<Value>> {
        std::thread::spawn(move || {
            let mut requests = Vec::new();
            for indice in 0..creazioni {
                // 1. session.snapshot
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                requests.push(request.clone());
                reply(
                    &mut socket,
                    &request,
                    json!({"type": "session_snapshot", "snapshot": {"panes": []}}),
                );
                // 2. events.subscribe: ack, then the new pane.
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                requests.push(request.clone());
                let id = request["id"].clone();
                socket
                    .write_all(
                        json!({"id": id, "result": {"type": "subscription_started"}})
                            .to_string()
                            .as_bytes(),
                    )
                    .unwrap();
                socket.write_all(b"\n").unwrap();
                let pane = format!("w0:p{}", 9 + indice);
                socket
                    .write_all(
                        format!(
                            "{{\"event\":\"pane_created\",\"data\":{{\"pane_id\":\"{pane}\",\"cwd\":\"{cwd}\",\"agent\":null}}}}\n"
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                // 3. terminal.open
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                requests.push(request.clone());
                if fallisci_apertura && indice == 0 {
                    let id = request["id"].clone();
                    socket
                        .write_all(
                            json!({"id": id, "error": "terminale non disponibile"})
                                .to_string()
                                .as_bytes(),
                        )
                        .unwrap();
                    socket.write_all(b"\n").unwrap();
                    continue;
                }
                reply(&mut socket, &request, json!({"type": "ok"}));
                // 4. pane.send_text
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                requests.push(request.clone());
                reply(&mut socket, &request, json!({"type": "ok"}));
                // 5. pane.send_keys
                let (mut socket, _) = listener.accept().unwrap();
                let request = read_request(&mut socket);
                requests.push(request.clone());
                reply(&mut socket, &request, json!({"type": "ok"}));
            }
            requests
        })
    }

    fn tmp_socket(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("herdr.sock")
    }

    #[test]
    fn crea_una_sessione_e_invia_il_prompt() {
        let _app = isolate_app_dir();
        let progetto = tempfile::tempdir().unwrap();
        let socket_dir = tempfile::tempdir().unwrap();
        let socket = tmp_socket(&socket_dir);
        let listener = UnixListener::bind(&socket).unwrap();
        let cwd = progetto.path().display().to_string();
        let server = serve(listener, cwd.clone(), 1, false);
        let mut launcher = HerdrAvvia::new(
            PROFILE,
            BTreeMap::from([("voce".to_string(), destinazione(progetto.path()))]),
            FileWatchService::noop(),
        );
        let esito = with_test_socket(&socket, || launcher.avvia(&piano("voce", "fai la cosa")));
        let EsitoAvvio::Avviata { sessione } = esito else {
            panic!("atteso avvio, ottenuto {esito:?}");
        };
        let requests = server.join().unwrap();
        let aperti: Vec<_> = requests
            .iter()
            .filter(|request| request["method"] == "terminal.open")
            .collect();
        assert_eq!(aperti.len(), 1);
        assert_eq!(aperti[0]["params"]["folder"], json!(cwd));
        assert!(aperti[0]["params"]["argv"][2]
            .as_str()
            .unwrap()
            .starts_with("omp"));
        let inviati: Vec<_> = requests
            .iter()
            .filter(|request| request["method"] == "pane.send_text")
            .collect();
        assert_eq!(inviati.len(), 1);
        assert_eq!(inviati[0]["params"]["text"], "fai la cosa");

        let righe = Storage::new_unwatched(PROFILE).unwrap().load().unwrap();
        assert_eq!(righe.len(), 1);
        assert_eq!(righe[0].id, sessione);
        assert_eq!(righe[0].herdr_pane_id.as_deref(), Some("w0:p9"));
        assert_eq!(righe[0].status, Status::Running);
    }

    #[test]
    fn il_cap_globale_ferma_le_creazioni() {
        let _app = isolate_app_dir();
        let progetto = tempfile::tempdir().unwrap();
        let socket_dir = tempfile::tempdir().unwrap();
        let socket = tmp_socket(&socket_dir);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = serve(
            listener,
            progetto.path().display().to_string(),
            crate::regia::dispatch::CAP_AZIONI,
            false,
        );
        let mut destinazioni = BTreeMap::new();
        let mut coda = serde_json::from_value(json!({
            "proposte": [],
            "voci": (0..3).map(|n| json!({
                "id": format!("voce-{n}"),
                "sessione": "s1",
                "progetto": "proj",
                "change": "change",
                "fetta": "1.1",
                "titolo": "titolo",
                "testo": "procedura `miglioramenti`",
                "stato": "approvata",
                "approvata_il": "2026-12-12T10:00:00+00:00",
                "tentativi": 0,
                "ultimo_esito": "",
            })).collect::<Vec<_>>(),
            "storia": [],
            "snapshot": {},
            "rifiutate": [],
        }))
        .unwrap();
        for n in 0..3 {
            destinazioni.insert(format!("voce-{n}"), destinazione(progetto.path()));
        }
        let mut launcher = HerdrAvvia::new(PROFILE, destinazioni, FileWatchService::noop());
        let contesto = ContestoDispatch::default();
        let report = with_test_socket(&socket, || esegui(&mut coda, &contesto, &mut launcher));
        assert_eq!(report.avviate.len(), crate::regia::dispatch::CAP_AZIONI);
        assert_eq!(report.saltate.len(), 1);
        let requests = server.join().unwrap();
        let aperti = requests
            .iter()
            .filter(|request| request["method"] == "terminal.open")
            .count();
        assert_eq!(aperti, crate::regia::dispatch::CAP_AZIONI);
    }

    #[test]
    fn errore_del_backend_rimuove_la_riga() {
        let _app = isolate_app_dir();
        let progetto = tempfile::tempdir().unwrap();
        let socket_dir = tempfile::tempdir().unwrap();
        let socket = tmp_socket(&socket_dir);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = serve(listener, progetto.path().display().to_string(), 1, true);
        let mut launcher = HerdrAvvia::new(
            PROFILE,
            BTreeMap::from([("voce".to_string(), destinazione(progetto.path()))]),
            FileWatchService::noop(),
        );
        let esito = with_test_socket(&socket, || launcher.avvia(&piano("voce", "fai la cosa")));
        assert!(
            matches!(&esito, EsitoAvvio::Errore(messaggio) if messaggio.contains("terminale non disponibile")),
            "{esito:?}"
        );
        server.join().unwrap();
        let righe = Storage::new_unwatched(PROFILE).unwrap().load().unwrap();
        assert!(righe.is_empty(), "{righe:?}");
    }

    #[test]
    fn voce_senza_destinazione_e_un_errore() {
        let mut launcher = HerdrAvvia::new(PROFILE, BTreeMap::new(), FileWatchService::noop());
        let esito = launcher.avvia(&piano("sconosciuta", "prompt"));
        assert!(matches!(esito, EsitoAvvio::Errore(_)), "{esito:?}");
    }
}
