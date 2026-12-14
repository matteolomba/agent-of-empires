import { useState, type DragEvent } from "react";

import { useRegiaBoard } from "../hooks/useRegiaBoard";
import {
  archivedCount,
  barHeight,
  cardKey,
  filtraArchived,
  filtraCards,
  filtraKnowledgeItems,
  projectNames,
  REGIA_ARCH_WINDOW_TITOLI,
  REGIA_AZIONI,
  REGIA_COLONNE,
  REGIA_COLONNE_TITOLI,
  serieMax,
  type RegiaCard,
  type RegiaColonna,
  type RegiaKnowledgeItem,
} from "../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD, INPUT } from "../lib/surfaces";

interface Props {
  /** Read-only daemon: moves and undo are disabled. */
  readOnly?: boolean;
  /** CityHall client: the server refuses board writes, so the controls are locked. */
  cityhall?: boolean;
}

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

/**
 * The regia board: four kanban columns from the OpenSpec registry, HTML5
 * drag-and-drop moves persisted by the server, undo, a project filter and the
 * archived strip. The archived lists render only after a count is opened.
 *
 * Reduction against v1: an archived row is not clickable, because the fork has
 * no archived-plan viewer endpoint; it shows the archived change and its path.
 */
export function RegiaBoardView({ readOnly = false, cityhall = false }: Props) {
  const {
    board,
    projects,
    loading,
    error,
    busy,
    progetto,
    setProgetto,
    finestra,
    apriFinestra,
    chiudiFinestra,
    sposta,
    reimposta,
    annulla,
    ricarica,
    approvazioni,
    azioneBusy,
    azioneErrore,
    azioneOk,
    inviaAzione,
    ricaricaApprovazioni,
  } = useRegiaBoard();
  const [dragging, setDragging] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<RegiaColonna | null>(null);
  const [archProgetto, setArchProgetto] = useState("");
  const [modelloScelto, setModelloScelto] = useState("");
  const [modelloCustom, setModelloCustom] = useState("");
  const locked = readOnly || cityhall;
  const modelli = [
    ...new Set(
      (approvazioni?.voci ?? [])
        .map((voce) => voce.modello?.trim() ?? "")
        .filter((modello) => modello !== ""),
    ),
  ].sort();
  const modello = modelloScelto === "__custom" ? modelloCustom : modelloScelto;

  if (loading && !board) {
    return <p className="px-4 py-6 text-meta text-text-dim md:px-8">Loading board…</p>;
  }
  if (!board) {
    return <p className="px-4 py-6 text-meta text-status-error md:px-8">{error ?? "The board could not be loaded."}</p>;
  }

  const cards = REGIA_COLONNE.flatMap((colonna) => board.colonne[colonna]);
  const nomiProgetti = projects.length > 0 ? projects.map((project) => project.nome) : projectNames(cards);
  const arch = board.archiviate;
  const max = serieMax(arch.serie);
  const dettaglio = finestra === null ? [] : filtraArchived(arch, finestra, archProgetto);
  const canUndo = (board.stato.storia?.length ?? 0) > 0;

  const onDrop = (event: DragEvent<HTMLElement>, colonna: RegiaColonna) => {
    event.preventDefault();
    setDropTarget(null);
    setDragging(null);
    if (locked) return;
    const payload = readDragged(event.dataTransfer);
    if (payload) void sposta(payload, colonna);
  };

  return (
    <div className="flex-1 min-h-0 flex flex-col overflow-hidden">
      <div className="flex flex-wrap items-center gap-2 border-b border-surface-700/30 px-4 py-3 md:px-8">
        <h2 className="mr-auto text-sm font-semibold text-text-primary md:text-base">Regia board</h2>
        <select
          value={progetto}
          onChange={(event) => setProgetto(event.target.value)}
          className={`${INPUT} w-auto max-w-[14rem]`}
          aria-label="Filter by project"
        >
          <option value="">All projects</option>
          {nomiProgetti.map((nome) => (
            <option key={nome} value={nome}>
              {nome}
            </option>
          ))}
        </select>
        <select
          value={modelloScelto}
          onChange={(event) => setModelloScelto(event.target.value)}
          className={`${INPUT} w-auto max-w-[14rem]`}
          aria-label="Model for the next action (second agent only)"
        >
          <option value="">Default model</option>
          {modelli.map((nome) => (
            <option key={nome} value={nome}>
              {nome}
            </option>
          ))}
          <option value="__custom">Custom…</option>
        </select>
        {modelloScelto === "__custom" && (
          <input
            value={modelloCustom}
            onChange={(event) => setModelloCustom(event.target.value)}
            placeholder="model id"
            aria-label="Custom model id"
            className={`${INPUT} w-auto max-w-[12rem]`}
          />
        )}
        <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => void ricarica()} disabled={busy}>
          Refresh
        </button>
        <button
          type="button"
          className={BUTTON_SECONDARY_SM}
          onClick={() => void annulla()}
          disabled={locked || busy || !canUndo}
          title={canUndo ? "Undo the last move" : "No move to undo"}
        >
          Undo
        </button>
      </div>

      <div className="flex-1 min-h-0 space-y-3 overflow-y-auto px-4 py-3 md:px-8">
        {locked && (
          <p className="text-meta text-text-secondary">
            {cityhall ? "CityHall mode: board moves are disabled." : "Read-only mode: board moves are disabled."}
          </p>
        )}
        {error && <p className="text-meta text-status-error">{error}</p>}
        {azioneErrore && <p className="text-meta text-status-error">{azioneErrore}</p>}
        {azioneOk && <p className="text-meta text-status-fresh-idle">{azioneOk}</p>}

        <section className={`${CARD} py-3`}>
          <div className="flex flex-wrap items-center gap-3">
            <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">Archived</span>
            <button
              type="button"
              onClick={() => apriFinestra("tutto")}
              className="cursor-pointer text-2xl font-bold text-text-primary hover:text-brand-500"
              title="Show every archived change"
            >
              {arch.totale}
            </button>
            {(["oggi", "settimana", "mese"] as const).map((finestraArch) => (
              <button
                key={finestraArch}
                type="button"
                onClick={() => apriFinestra(finestraArch)}
                className="cursor-pointer rounded-full border border-surface-700/60 px-2.5 py-0.5 text-meta text-text-secondary hover:border-brand-500 hover:text-text-primary"
              >
                {finestraArch === "oggi" ? "today" : finestraArch === "settimana" ? "7 days" : "30 days"}{" "}
                {archivedCount(arch, finestraArch)}
              </button>
            ))}
            <div
              className="flex h-10 min-w-[180px] flex-1 items-end gap-[2px]"
              title="Archived changes per day, last 30 days"
              aria-hidden
            >
              {arch.serie.map((giorno, index) => (
                <div
                  key={giorno.data}
                  title={`${giorno.data}: ${giorno.n}`}
                  style={{ height: `${barHeight(giorno.n, max)}%` }}
                  className={`flex-1 rounded-t-sm ${index === arch.serie.length - 1 ? "bg-brand-500" : "bg-text-secondary/35"
                    }`}
                />
              ))}
            </div>
          </div>

          {finestra !== null && (
            <div className="mt-3 border-t border-surface-700/40 pt-3">
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-meta font-semibold text-text-primary">
                  Archived changes {REGIA_ARCH_WINDOW_TITOLI[finestra]} ({dettaglio.length})
                </span>
                <select
                  value={archProgetto}
                  onChange={(event) => setArchProgetto(event.target.value)}
                  className={`${INPUT} ml-auto w-auto max-w-[12rem]`}
                  aria-label="Filter archived changes by project"
                >
                  <option value="">All projects</option>
                  {[...new Set(arch.voci.map((voce) => voce.progetto))].sort().map((nome) => (
                    <option key={nome} value={nome}>
                      {nome}
                    </option>
                  ))}
                </select>
                <button type="button" className={BUTTON_SECONDARY_SM} onClick={chiudiFinestra}>
                  Close
                </button>
              </div>
              {dettaglio.length === 0 ? (
                <p className="mt-2 text-meta text-text-dim">No archived change in this period.</p>
              ) : (
                <ul className="mt-2 max-h-60 overflow-auto">
                  {dettaglio.map((voce) => (
                    <li
                      key={`${voce.data}/${voce.progetto}/${voce.change}`}
                      title={voce.path}
                      className="py-0.5 text-meta text-text-secondary"
                    >
                      <span className="font-mono text-text-dim">{voce.data}</span> · {voce.progetto}/{voce.change}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </section>

        {board.knowledge && (
          <section className={`${CARD} py-3`}>
            <div className="flex flex-wrap items-center gap-3">
              <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">
                Knowledge items
              </span>
              <span className="text-meta text-text-secondary">
                {filtraKnowledgeItems(board.knowledge.items, progetto).length} open
              </span>
              {board.knowledge.aggiornato_il && (
                <span className="text-meta text-text-dim">
                  updated {board.knowledge.aggiornato_il}
                </span>
              )}
            </div>
            {board.knowledge.errore && (
              <p className="mt-2 text-meta text-status-error">
                Knowledge source unavailable: {board.knowledge.errore}
              </p>
            )}
            {filtraKnowledgeItems(board.knowledge.items, progetto).length === 0 ? (
              <p className="mt-2 text-meta text-text-dim">No open knowledge items.</p>
            ) : (
              <div className="mt-3 grid grid-cols-1 gap-2 md:grid-cols-2 xl:grid-cols-3">
                {filtraKnowledgeItems(board.knowledge.items, progetto).map((item) => (
                  <KnowledgeCard
                    key={item.id}
                    item={item}
                    locked={locked}
                    busy={busy}
                    azioneBusy={azioneBusy}
                    onAzione={(azione) => void inviaAzione(item.id, azione, modello, "item")}
                  />
                ))}
              </div>
            )}
          </section>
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
                className={`flex min-h-[8rem] flex-col gap-2 rounded-xl border bg-surface-850 p-2 transition-colors ${dropTarget === colonna ? "border-brand-500" : "border-surface-700/50"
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
                    onReset={() => void reimposta(card)}
                    onAzione={(azione) => void inviaAzione(card.change, azione, modello)}
                    azioneBusy={azioneBusy}
                  />
                ))}
              </section>
            );
          })}
        </div>

        <section className={`${CARD} py-3`}>
          <div className="flex flex-wrap items-center gap-3">
            <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">
              Dispatch queue
            </span>
            <span className="text-meta text-text-secondary">
              {approvazioni?.voci.length ?? 0} pending
            </span>
            <button
              type="button"
              className={`${BUTTON_SECONDARY_SM} ml-auto`}
              onClick={() => void ricaricaApprovazioni()}
              disabled={azioneBusy}
            >
              Refresh queue
            </button>
          </div>
          {(approvazioni?.voci.length ?? 0) === 0 ? (
            <p className="mt-2 text-meta text-text-dim">No approved action waiting.</p>
          ) : (
            <ul className="mt-2 max-h-48 overflow-auto">
              {approvazioni?.voci.map((voce) => (
                <li key={voce.id} className="flex flex-wrap items-baseline gap-2 py-0.5 text-meta">
                  <span className="font-mono text-text-primary">{voce.change}</span>
                  <span className="text-text-dim">{voce.titolo}</span>
                  <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">{voce.stato}</span>
                  {voce.modello && <span className="text-text-dim">model {voce.modello}</span>}
                  <span className="ml-auto text-text-dim">{voce.approvata_il}</span>
                </li>
              ))}
            </ul>
          )}
        </section>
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

interface KnowledgeCardProps {
  item: RegiaKnowledgeItem;
  locked: boolean;
  busy: boolean;
  azioneBusy: boolean;
  onAzione: (azione: string) => void;
}

/** One knowledge item: same action buttons as a change card, no drag (the
 * kanban moves only cover OpenSpec changes). */
function KnowledgeCard({ item, locked, busy, azioneBusy, onAzione }: KnowledgeCardProps) {
  return (
    <article className="rounded-lg border border-surface-700/50 bg-surface-900 p-2.5">
      <div className="flex items-baseline gap-1.5">
        <span className="min-w-0 flex-1 truncate font-mono text-[12px] text-text-primary" title={item.id}>
          {item.titolo}
        </span>
      </div>
      <p className="truncate text-meta text-text-dim">{item.progetto}</p>
      {item.testo_breve && (
        <p className="mt-1 line-clamp-2 text-meta text-text-secondary" title={item.testo_breve}>
          {item.testo_breve}
        </p>
      )}
      <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-[11px]">
        <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">{item.stato}</span>
        <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">{item.categoria}</span>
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

function BoardCard({
  card,
  dragging,
  locked,
  busy,
  onDragStart,
  onDragEnd,
  onReset,
  onAzione,
  azioneBusy,
}: CardProps) {
  return (
    <article
      draggable={!locked}
      onDragStart={onDragStart}
      onDragEnd={onDragEnd}
      className={`rounded-lg border border-surface-700/50 bg-surface-900 p-2.5 ${locked ? "" : "cursor-grab active:cursor-grabbing"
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
