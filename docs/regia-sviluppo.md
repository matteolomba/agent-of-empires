# Sviluppo del fork regia

Fatti verificati il 2026-12-11/12 sulla macchina Windows con WSL2 (Ubuntu 24.04).

## Dove si compila

- **Solo Linux o WSL2.** Upstream supporta Windows attraverso WSL2 soltanto; una build
  nativa Windows MSVC non compila (362 errori: API solo Unix come `nix`, `libc`,
  `std::os::unix`, `UnixStream`). Non perdere tempo a risolverla.
- WSL Ubuntu 24.04: rustup installa la toolchain pinnata dal repo (`rust-toolchain.toml`,
  1.100.1), `tmux` 3.4 presente.
- **Node 22 serve ai test** (non alla build): le fixture sandbox creano un finto runtime
  `docker` con shebang node e usano `Array.prototype.toSorted`. Con Node 18 (quello di apt)
  11 test falliscono con `CannotFindBinaryPath` o `toSorted is not a function`. Il tarball
  ufficiale va in `~/.local/node22`.
- Target dir fuori dal repo consigliata: `CARGO_TARGET_DIR=$HOME/aoe-target` (ext4, non
  `/mnt/d`).

## Baseline della suite

`cargo test` sul commit upstream `5b75aef`: **8500 passati, 27 ignorati**, con questi
fallimenti d'ambiente noti:

| Test | Perché fallisce qui |
|---|---|
| `server::tunnel::tests::a_backend_is_live_while_it_accepts_connections` | sotto la rete WSL2 connettersi a `127.0.0.1:0` riesce, mentre il test pretende il rifiuto |
| `tmux::tests::omp_cached_poll_only_fetches_unobserved_titles` | interferenza fra test tmux paralleli; isolato passa |
| `session::instance::accessors::tests::claude_hook_publisher_proof_respects_hook_disabling_argv` | dipendente dall'ordine, comparso in CI |
| `acp::acp_client::runner::tests::prime_frontend_rereads_the_env_file_after_the_daemon` | richiede un daemon `prime-agent` non installato |
| `session::sandbox_login::helper::tests::sandbox_login_helper_url_timeout` | sensibile ai tempi sotto carico |
| `server::tunnel::tests::a_failed_tailscale_start_leaves_port_443_as_exposed_as_it_found_it` | rete/porte dell'ambiente del runner |
| suite `integration` (`hidden_env_batch`, `session_id_acquisition`, `terminal_smart_rename`, `tmux_reachability`, `tmux_send_keys`) | server tmux condiviso fra test dello stesso binario: un server morto fa fallire insieme test non collegati |

Un `ERROR_SHARING_VIOLATION` sul disco `ext4.vhdx` di WSL blocca l'avvio della distro fino
a un riavvio della macchina: non è un problema del fork.

## CI del fork

`.github/workflows/regia-ci.yml` su `ubuntu-latest`: build di tutti i target e clippy
sono il gate vero. La suite lib (più i target piccoli) gira come gate con tre test
upstream esclusi perché falliscono per motivi d'ambiente, non del fork: metadata tmux
che cambia con la versione di tmux, stato globale dipendente dall'ordine, daemon
`prime-agent` non installato. La suite di integrazione condivide un server tmux fra i
test dello stesso binario e viene riportata senza bloccare (un server morto fa fallire
insieme test non collegati).

## Metriche omp: confronto Rust/Python su file reale (2026-12-12)

Stesso file di sessione omp (`--D--Cartelle-Sviluppo--`, 2026-12-11): la logica v1 di
`regia_web._metriche_sessione` e `regia::omp_metrics::read_session_metrics` danno gli stessi
valori: durata 1083 minuti, 351403814 tokeni (`totalTokens` sommati, semantica v1), costo 0.0.
Il confronto è stato eseguito in locale (Python su Windows, binario Rust di scratch su Windows);
il file non è stato copiato né versionato.

## Cutover provato sotto systemd reale (WSL, 2026-12-12)

Con unit utente stub `regia-*` abilitate in WSL Ubuntu e un `supervisore.json` di fixture:
`aoe regia cutover --yes` migra lo stato in `approvazioni.json` (1 proposta importata) e
disabilita tutte e cinque le unit (`is-enabled` → `disabled`). `aoe regia cutover --rollback
--yes` le riabilita tutte (`enabled`); l'unico passo fallito è `stop aoe.service`, assente
nell'ambiente di prova e riportato come tale senza abortire gli altri passi. Resta la checklist
di parità 24h (task 9.2) sulla macchina con la regia v1 vera.

## herdr

herdr vive solo sulla macchina Linux con socket Unix (`~/.config/herdr/herdr.sock`). Il
backend herdr si sviluppa qui con test unitari sul protocollo (mock server su Unix socket,
eseguiti in CI Linux); i viaggi reali si fanno solo dove herdr gira.
