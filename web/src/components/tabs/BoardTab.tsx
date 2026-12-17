import { useState, type DragEvent } from "react";

import { ChangePreview } from "../ChangePreview";
import { BoardCard } from "../RegiaCard";
import { RegiaScanPanel } from "../RegiaScanPanel";
import type { EsitoAzione } from "../../hooks/useRegiaBoard";
import {
  cardKey,
  filtraCards,
  REGIA_COLONNE,
  REGIA_COLONNE_TITOLI,
  type RegiaBoardResponse,
  type RegiaColonna,
} from "../../lib/regiaBoard";

/** Drag payload type, so a drop from another surface is ignored. */
const DRAG_TYPE = "application/x-regia-card";

/** The dragged card's identity, or null for foreign data. */
function readDragged(data: DataTransfer): { progetto: string; change: string } | null {
  const raw = data.getData(DRAG_TYPE);
  if (!raw) return null;
  try {
    const value: unknown = JSON.parse(raw);
    if (typeof value === "object" && value !== null) {
      const { progetto, change } = value as { progetto?: unknown; change?: unknown };
      if (typeof progetto === "string" && typeof change === "string") return { progetto, change };
    }
  } catch {
    // Not our payload; ignore it.
  }
  return null;
}

interface Props {
  board: RegiaBoardResponse;
  progetto: string;
  locked: boolean;
  busy: boolean;
  azioneBusy: Record<string, string>;
  esiti: Record<string, EsitoAzione>;
  modelli: string[];
  onSposta: (card: { progetto: string; change: string }, colonna: RegiaColonna) => void;
  onReimposta: (card: { progetto: string; change: string }) => void;
  onAzione: (card: { progetto: string; change: string }, azione: string, modello: string) => void;
}

/** The kanban tab: the columns with their cards and the compact scan panel. */
export function BoardTab({
  board,
  progetto,
  locked,
  busy,
  azioneBusy,
  esiti,
  modelli,
  onSposta,
  onReimposta,
  onAzione,
}: Props) {
  const [dragging, setDragging] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<RegiaColonna | null>(null);
  const [preview, setPreview] = useState<{ progetto: string; change: string } | null>(null);

  const onDrop = (event: DragEvent<HTMLElement>, colonna: RegiaColonna) => {
    event.preventDefault();
    setDropTarget(null);
    setDragging(null);
    if (locked) return;
    const payload = readDragged(event.dataTransfer);
    if (payload) void onSposta(payload, colonna);
  };

  return (
    <div className="space-y-3">
      <RegiaScanPanel />
      {preview && (
        <ChangePreview progetto={preview.progetto} change={preview.change} onClose={() => setPreview(null)} />
      )}
      <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
        {REGIA_COLONNE.map((colonna) => {
          const rows = filtraCards(board.colonne[colonna], progetto);
          return (
            <section
              key={colonna}
              onDragOver={(event) => {
                if (!locked) {
                  event.preventDefault();
                  event.dataTransfer.dropEffect = "move";
                }
              }}
              onDragEnter={() => {
                if (!locked) setDropTarget(colonna);
              }}
              onDrop={(event) => onDrop(event, colonna)}
              className={`flex min-h-[8rem] flex-col gap-2 rounded-xl border bg-surface-850 p-2 transition-colors ${
                dropTarget === colonna ? "border-brand-500" : "border-surface-700/50"
              }`}
            >
              <h3 className="flex items-center justify-between px-1 text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">
                {REGIA_COLONNE_TITOLI[colonna]}
                <span className="text-text-secondary">{rows.length}</span>
              </h3>
              {rows.length === 0 && <p className="px-1 text-meta text-text-dim">No changes.</p>}
              {rows.map((card) => (
                <BoardCard
                  key={cardKey(card)}
                  card={card}
                  dragging={dragging === cardKey(card)}
                  locked={locked}
                  busy={busy}
                  onDragStart={(event) => {
                    event.dataTransfer.setData(
                      DRAG_TYPE,
                      JSON.stringify({ progetto: card.progetto, change: card.change }),
                    );
                    event.dataTransfer.effectAllowed = "move";
                    setDragging(cardKey(card));
                  }}
                  onDragEnd={() => {
                    setDragging(null);
                    setDropTarget(null);
                  }}
                  onReset={() => void onReimposta(card)}
                  onAzione={(azione, modello) => onAzione(card, azione, modello)}
                  onOpen={() => setPreview({ progetto: card.progetto, change: card.change })}
                  azioneInCorso={azioneBusy[cardKey(card)]}
                  esito={esiti[cardKey(card)]}
                  modelli={modelli}
                />
              ))}
            </section>
          );
        })}
      </div>
    </div>
  );
}
