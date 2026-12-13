# Esperimento 1.2: profilo Pi puntato a omp

Data: 2026-12-11. Macchina: PC Windows (omp nativo Windows), AoE compilato ed eseguito in
WSL2 Ubuntu 24.04. Base: upstream `5b75aef`, ramo `regia-herdr-backend`.

Scopo: verificare cosa succede quando il profilo `pi` di AoE lancia `omp` invece di `pi`,
senza modificare codice del fork (solo config utente: uno shim `pi` in `~/bin`).

## Setup

- `~/bin/pi`: shim bash che esegue `omp.exe` (interop WSL) traducendo `--session <id>` in
  `--resume <id>`, passando `-e` e `--session-id` invariati, e convertendo con `wslpath -w`
  i percorsi passati a omp (estensione e `AOE_SESSION_ID_FILE`).
- `aoe add --tool pi -l` in un repo temporaneo, poi `aoe session stop/start` per la ripresa.
- `aoe` stock da `target/debug`, nessuna modifica al codice.

## Cosa funziona

- omp parte nel pane tmux e la TUI renderizza correttamente (`v19.5.1`, prompt `π >`).
- omp accetta i flag che AoE passa per Pi: `-e <estensione>` (carica l'estensione
  `pi-aoe-session-id.js`) e `--session-id <uuid>`.
- Il profilo `pi` resta `AlwaysYolo`, quindi nessun flag di permessi da tradurre.

## Cosa si rompe

1. **Ripresa.** Il profilo Pi riprende con `--session <id>`; omp usa `--resume <id>` (o
   `--continue` per l'ultima). Lo shim traduce, ma AoE non conosce i flag reali: qualsiasi
   altro punto del fork che costruisce la riga di ripresa resta sbagliato.
2. **Cattura identità sessione.** Il backend `SessionCaptureBackend::Pi` si aspetta
   l'estensione `pi-aoe-session-id.js` e il sidecar `AOE_SESSION_ID_FILE`. Dopo il ciclo
   complete, nessun file `session_id` risulta pubblicato e `aoe session show exp-pi-omp`
   riporta `Status: Error`; `aoe ps` non mostra sessioni vive. Il poller non ottiene la
   conversazione nativa.
3. **Store sessioni.** omp scrive in `~/.omp/agent/sessions/<slug del cwd>/` (qui lo slug è
   il percorso UNC WSL `---wsl.localhost-Ubuntu-24.04-tmp-pi-omp-exp…--`), mentre il backend
   Pi legge i percorsi di `~/.pi` e il suo sidecar. Mismatch diretto.
4. **Rilevamento stato.** `detect_pi_status` legge i pattern della TUI di Pi; con omp lo
   stato ricade su Error dopo il restart invece di idle/working/blocked.
5. **cwd via interop.** Il pane gira su Linux e omp su Windows: il cwd arriva a omp come
   percorso UNC. Artefatto dell'esperimento, non un difetto del fork.

## Conclusione

Aliasare `pi` a `omp` non basta. Serve un profilo `omp` dedicato (fetta 4.1) con:

- strategia di ripresa omp (`--continue` per l'ultima, `--resume <id>` per una specifica,
  `--session-id <id>` per fissarne una nuova);
- cattura dello stato da herdr (fonte primaria) e dei file in `~/.omp/agent/sessions/` per
  durata/token/costo, non dal sidecar Pi;
- rilevamento stato proprio, non `detect_pi_status`;
- nessuna dipendenza dall'estensione Pi per l'identità.

## Verifica diretta dei flag di omp (2026-12-12)

In WSL, con `omp.exe` in un pane tmux e `--session-dir` isolato:

- `--session-id <uuid>` avvia una sessione con quell'id; il file
  `<timestamp>_<uuid>.jsonl` compare solo dopo il primo prompt.
- `--resume <uuid>` riapre la stessa conversazione (risposta precedente visibile).
- Senza prompt, uccidendo il processo prima del primo messaggio la sessione non è
  persistita e `--resume <uuid>` risponde `Session "<uuid>" not found` (exit 1).
  Per questo il riavvio AoE di una sessione mai usata deve ricadere su
  `--session-id <stesso uuid>`, che omp apre come nuova sessione sotto lo stesso id.

## Limiti

- Niente herdr su Windows e niente omp nativo Linux su questa macchina: il backend herdr si
  prova in CI (test unitari sul protocollo) e su una macchina Linux con herdr.
- Resta da provare il giro completo AoE → backend herdr → omp sulla macchina Linux.
