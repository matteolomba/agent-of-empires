import { useState, type DragEvent } from "react";

import { RegiaScanPanel } from "../RegiaScanPanel";
import {
  cardKey,
  filtraCards,
  REGIA_AZIONI,
  REGIA_COLONNE,
  REGIA_COLONNE_TITOLI,
  type RegiaBoardResponse,
  type RegiaCard,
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
  azioneBusy: boolean;
  onSposta: (card: { progetto: string; change: string }, colonna: RegiaColonna) => void;
  onReimposta: (card: { progetto: string; change: string }) => void;
  onAzione: (change: string, azione: string) => void;
}

/** The kanban tab: the columns with their cards and the compact scan panel. */
export function BoardTab({ board, progetto, locked, busy, azioneBusy, onSposta, onReimposta, onAzione }: Props) {
  const [dragging, setDragging] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<RegiaColonna | null>(null);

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
                  onAzione={(azione) => onAzione(card.change, azione)}
                  azioneBusy={azioneBusy}
                />
              ))}
            </section>
          );
        })}
      </div>
    </div>
  );
}

interface CardProps {
  card: RegiaCard;
  dragging: boolean;
  locked: boolean;
  busy: boolean;
  onDragStart: (event: DragEvent<HTMLElement>) => void;
  onDragEnd: () => void;
  onReset: () => void;
  onAzione: (azione: string) => void;
  azioneBusy: boolean;
}

function BoardCard({ card, dragging, locked, busy, onDragStart, onDragEnd, onReset, onAzione, azioneBusy }: CardProps) {
  return (
    <article
      draggable={!locked}
      onDragStart={onDragStart}
      onDragEnd={onDragEnd}
      className={`rounded-lg border border-surface-700/50 bg-surface-900 p-2.5 ${
        locked ? "" : "cursor-grab active:cursor-grabbing"
      } ${dragging ? "opacity-50" : ""}`}
    >
      <div className="flex items-baseline gap-1.5">
        <span className="min-w-0 flex-1 truncate font-mono text-[12px] text-text-primary">{card.change}</span>
        {card.spostata && (
          <span className="rounded bg-brand-600/20 px-1 text-[10px] font-semibold text-brand-400">moved</span>
        )}
      </div>
      <p className="truncate text-meta text-text-dim">{card.progetto}</p>
      <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-[11px]">
        <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">{card.stato}</span>
        <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">slice {card.fetta}</span>
        {card.bloccata && <span className="text-status-error">blocked</span>}
        {card.spostata && (
          <button
            type="button"
            onClick={onReset}
            disabled={locked || busy}
            className="ml-auto cursor-pointer text-text-dim hover:text-text-secondary disabled:opacity-40"
            title="Clear the manual move"
          >
            reset
          </button>
        )}
      </div>
      <div className="mt-2 flex flex-wrap gap-1">
        {REGIA_AZIONI.map((azione) => (
          <button
            key={azione.valore}
            type="button"
            onClick={() => onAzione(azione.valore)}
            disabled={locked || busy || azioneBusy}
            className="cursor-pointer rounded border border-surface-700/60 px-1.5 py-0.5 text-[10px] text-text-secondary hover:border-brand-500 hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-40"
          >
            {azione.titolo}
          </button>
        ))}
      </div>
    </article>
  );
}
