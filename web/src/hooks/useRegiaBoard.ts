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
  cardKey,
  moveCard,
  type RegiaApprovazioniResponse,
  type RegiaBoardResponse,
  type RegiaColonna,
  type RegiaProject,
} from "../lib/regiaBoard";

/** Outcome of one card action, shown on the card it belongs to. */
export interface EsitoAzione {
  messaggio: string;
  errore: boolean;
  /** Session the action was queued for, when the server named a real one. */
  sessione?: string;
}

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
  const [approvazioni, setApprovazioni] = useState<RegiaApprovazioniResponse | null>(null);
  const [azioneBusy, setAzioneBusy] = useState<Record<string, string>>({});
  const [esiti, setEsiti] = useState<Record<string, EsitoAzione>>({});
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
    async (card: { progetto: string; change: string }, azione: string, modello: string, kind?: "change" | "item") => {
      const chiave = cardKey(card);
      if (azioneBusy[chiave]) return;
      setAzioneBusy((current) => ({ ...current, [chiave]: azione }));
      setEsiti((current) => {
        const next = { ...current };
        delete next[chiave];
        return next;
      });
      const richiesta = {
        azione,
        change: card.change,
        ...(kind === "item" ? { kind } : {}),
        ...(modello.trim() ? { modello: modello.trim() } : {}),
      };
      const reply = await inviaRegiaAzione(richiesta);
      if (!mounted.current) return;
      setEsiti((current) => ({
        ...current,
        [chiave]: reply
          ? {
              messaggio: `${azione} accodata per ${card.change}`,
              errore: false,
              ...(reply.sessione && reply.sessione !== "web" ? { sessione: reply.sessione } : {}),
            }
          : {
              messaggio: `Azione ${azione} non accodata per ${card.change} (cap pieno o errore)`,
              errore: true,
            },
      }));
      if (reply) await loadApprovazioni();
      if (mounted.current) {
        setAzioneBusy((current) => {
          const next = { ...current };
          delete next[chiave];
          return next;
        });
      }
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
    sposta,
    reimposta,
    annulla,
    ricarica: load,
    approvazioni,
    azioneBusy,
    esiti,
    inviaAzione,
    ricaricaApprovazioni: loadApprovazioni,
  };
}
