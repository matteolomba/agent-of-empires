# regia v2 nel fork

Questo fork di Agent of Empires costruisce la **regia v2**: la board, le approvazioni,
l'automazione e il dispatch della regia v1 dentro il daemon, con le sessioni agenti su due
substrati (tmux per gli agenti esistenti, herdr per omp). Il piano è la change OpenSpec
`regia-v2-aoe-herdr` del repo `ambiente`.

## Installazione da sorgente, un comando

```bash
git clone https://github.com/matteolomba/agent-of-empires && cd agent-of-empires && cargo install --locked --path .
```

Richiede la toolchain pinnata da `rust-toolchain.toml` e le dipendenze native del progetto
(vedi `docs/installation.md`). Il binario finisce in `~/.cargo/bin/aoe`:

```bash
aoe --version
```

## Delta rispetto upstream

| Modulo | Cosa aggiunge |
|---|---|
| `src/herdr/` | client socket sincrono per l'API di herdr: RPC one-shot con timeout, retry solo su metodi di lettura, stream eventi |
| `src/session/backend/` | trait `SessionBackend` (crea, elenca con stato, invia tasti, kill, attach) con adapter tmux invariato e backend herdr |
| `src/regia/registry.rs` | registro OpenSpec della board, golden test contro l'output Python v1 |
| `src/regia/approvals.rs` | coda approvazioni durevole, migrazione da `supervisore.json`, storia solo metadati |
| `src/regia/supervisor.rs` | tick del supervisore puro e deterministico |
| `src/regia/dispatch.rs` | pianificazione delle azioni approvate con i template v1 |
| `src/regia/board_state.rs` | stato kanban persistito con undo |
| `src/regia/omp_metrics.rs` | durata/token/costo dai file sessione di omp, cache mtime+dimensione |
| `src/regia/setup.rs` | rilevamento ambiente, proposta config, scan dei nomi di segreti |
| `src/regia/cutover.rs` | piano di cutover/rollback dalla regia v1 |
| `src/daemon/` | tick 15s, timer giornalieri, import sessioni herdr, launcher del dispatch |
| `src/server/api/` | `/api/board`, `/api/progetti`, `/api/regia/*` |
| `web/src/` | vista board `/board`, pannello scan, metriche omp nella strip |

La scelta del backend è registrata in `ambiente-docs/context/decisioni/0043-regia-v2-backend-sessioni.md`:
trait stretto a cinque operazioni, `omp` su herdr, tutti gli altri agenti su tmux.

## Setup

```bash
aoe regia setup            # propone, scrive solo dopo conferma
aoe regia setup --from-v1  # legge porta/presenza token/radici dalla unit v1
aoe regia scan             # chiavi sospette: percorso e nome, mai il valore
```

La configurazione vive in `<app_dir>/regia/<profilo>/config.json`. Un token della v1 non
viene mai letto: va fornito nell'ambiente del daemon.

## Migrazione dalla regia Python e rollback

```bash
aoe regia cutover          # piano mostrato, conferma richiesta
aoe regia cutover --yes    # senza prompt
aoe regia cutover --rollback
```

Il cutover migra `~/.local/state/regia/supervisore.json` in
`<app_dir>/regia/<profilo>/approvazioni.json` (idempotente) e disabilita le unit utente v1
(`regia-web.service`, `regia-attesa.service`, `regia-revisione.timer`, `regia-salute.timer`,
`regia-bloccati.timer`). Il rollback ferma il daemon del fork e riabilita le stesse unit: la
board Python torna avviabile entro un ciclo.

## Limiti noti

- herdr esiste solo su Linux: il backend herdr è verificato con test di protocollo in CI,
  i viaggi reali si fanno dove herdr gira.
- Il gate di parità 24h fra regia v1 e v2 (board, proposte, storia, timer) è la checklist
  della task 9.2, ancora da firmare sul diario della change.
- AoE non compila su Windows nativo: sviluppo e test in WSL2 o su Linux
  (`docs/regia-sviluppo.md`).
