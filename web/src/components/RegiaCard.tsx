import type { DragEvent } from "react";

import { REGIA_AZIONI, type RegiaCard } from "../lib/regiaBoard";

interface Props {
  card: RegiaCard;
  dragging: boolean;
  locked: boolean;
  busy: boolean;
  onDragStart: (event: DragEvent<HTMLElement>) => void;
  onDragEnd: () => void;
  onReset: () => void;
  onAzione: (azione: string) => void;
  onOpen?: () => void;
  azioneBusy: boolean;
}

/**
 * One change card of the kanban. Its title links to the change-file endpoint
 * when the server exposes the change path, and stays plain text otherwise.
 */
export function BoardCard({
  card,
  dragging,
  locked,
  busy,
  onDragStart,
  onDragEnd,
  onReset,
  onAzione,
  onOpen,
  azioneBusy,
}: Props) {
  const href = card.path
    ? `/api/regia/change-file?${new URLSearchParams({
        progetto: card.progetto,
        change: card.change,
        file: "plan.html",
      })}`
    : null;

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
        {href ? (
          <a
            href={href}
            title={card.path}
            onClick={(event) => {
              if (onOpen) {
                event.preventDefault();
                onOpen();
              }
            }}
            className="min-w-0 flex-1 truncate font-mono text-[12px] text-text-primary underline-offset-2 hover:underline focus-visible:outline focus-visible:outline-2 focus-visible:outline-brand-500"
          >
            {card.change}
          </a>
        ) : (
          <span className="min-w-0 flex-1 truncate font-mono text-[12px] text-text-primary">{card.change}</span>
        )}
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
