import { useCallback, useEffect, useRef, useState } from "react";

import {
  fetchRegiaApprovazioni,
  fetchRegiaBoard,
  fetchRegiaProjects,
  inviaRegiaAzione,
  moveRegiaCard,
  undoRegiaMove,
} from "../lib/api";
import {
  moveCard,
  type RegiaApprovazioniResponse,
  type RegiaArchWindow,
  type RegiaBoardResponse,
  type RegiaColonna,
  type RegiaProject,
} from "../lib/regiaBoard";

/**
 * Board snapshot plus the moves both the view and the undo button share.
 * A move paints optimistically, then reloads from the server so the persisted
 * overrides and the undo history stay the server's.
 */
export function useRegiaBoard() {
  const [board, setBoard] = useState<RegiaBoardResponse | null>(null);
  const [projects, setProjects] = useState<RegiaProject[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [progetto, setProgetto] = useState("");
  const [approvazioni, setApprovazioni] = useState<RegiaApprovazioniResponse | null>(null);
  const [azioneBusy, setAzioneBusy] = useState(false);
  const [azioneErrore, setAzioneErrore] = useState<string | null>(null);
  const [azioneOk, setAzioneOk] = useState<string | null>(null);
  // The archived detail is closed until a count is opened: the home only
  // shows the strip, never the lists.
  const [finestra, setFinestra] = useState<RegiaArchWindow | null>(null);
  const mounted = useRef(true);

  const load = useCallback((): Promise<void> => {
    return new Promise<void>((finish) => {
      void (async () => {
        try {
          const data = await fetchRegiaBoard();
          if (!mounted.current) return;
          if (data) {
            setBoard(data);
            setError(null);
          } else {
            setError("The board could not be loaded.");
          }
        } finally {
          if (mounted.current) setLoading(false);
          finish();
        }
      })();
    });
  }, []);

  const loadProjects = useCallback(async () => {
    const data = await fetchRegiaProjects();
    if (mounted.current && data) setProjects(data.progetti);
  }, []);

  const loadApprovazioni = useCallback(async () => {
    const data = await fetchRegiaApprovazioni();
    if (mounted.current && data) setApprovazioni(data);
  }, []);

  useEffect(() => {
    mounted.current = true;
    void load();
    void loadProjects();
    void loadApprovazioni();
    return () => {
      mounted.current = false;
    };
  }, [load, loadProjects, loadApprovazioni]);

  /** Queues one action for a card or a knowledge item; the click is the recorded approval. */
  const inviaAzione = useCallback(
    async (change: string, azione: string, modello: string, kind?: "change" | "item") => {
      if (azioneBusy) return;
      setAzioneBusy(true);
      setAzioneErrore(null);
      setAzioneOk(null);
      const richiesta = {
        azione,
        change,
        ...(kind === "item" ? { kind } : {}),
        ...(modello.trim() ? { modello: modello.trim() } : {}),
      };
      const reply = await inviaRegiaAzione(richiesta);
      if (!mounted.current) return;
      if (reply) {
        setAzioneOk(`${azione} accodata per ${change}`);
        await loadApprovazioni();
      } else {
        setAzioneErrore(`Azione ${azione} non accodata per ${change} (cap pieno o errore)`);
      }
      if (mounted.current) setAzioneBusy(false);
    },
    [azioneBusy, loadApprovazioni],
  );

  const sposta = useCallback(
    async (card: { progetto: string; change: string }, target: RegiaColonna) => {
      if (busy) return;
      setBusy(true);
      const previous = board;
      if (board) {
        setBoard({ ...board, colonne: moveCard(board.colonne, card.progetto, card.change, target) });
      }
      const reply = await moveRegiaCard(card.change, target, card.progetto);
      if (!mounted.current) return;
      if (reply) await load();
      else {
        setBoard(previous);
        setError("The card could not be moved.");
      }
      if (mounted.current) setBusy(false);
    },
    [board, busy, load],
  );

  /** Clears a card's manual override, putting it back in its computed column. */
  const reimposta = useCallback(
    async (card: { progetto: string; change: string }) => {
      if (busy) return;
      setBusy(true);
      const reply = await moveRegiaCard(card.change, "", card.progetto);
      if (!mounted.current) return;
      if (reply) await load();
      else setError("The move could not be cleared.");
      if (mounted.current) setBusy(false);
    },
    [busy, load],
  );

  const annulla = useCallback(async () => {
    if (busy) return;
    setBusy(true);
    const reply = await undoRegiaMove();
    if (!mounted.current) return;
    if (reply) await load();
    else setError("The last move could not be undone.");
    if (mounted.current) setBusy(false);
  }, [busy, load]);

  return {
    board,
    projects,
    loading,
    error,
    busy,
    progetto,
    setProgetto,
    finestra,
    apriFinestra: setFinestra,
    chiudiFinestra: () => setFinestra(null),
    sposta,
    reimposta,
    annulla,
    ricarica: load,
    approvazioni,
    azioneBusy,
    azioneErrore,
    azioneOk,
    inviaAzione,
    ricaricaApprovazioni: loadApprovazioni,
  };
}
