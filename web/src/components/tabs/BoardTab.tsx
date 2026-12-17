import { useState, type ReactNode } from "react";
import {
  closestCenter,
  DndContext,
  MeasuringStrategy,
  KeyboardSensor,
  PointerSensor,
  useDroppable,
  useSensor,
  useSensors,
  type Announcements,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  sortableKeyboardCoordinates,
  useSortable,
  verticalListSortingStrategy,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { GripVertical } from "lucide-react";

import { ChangePreview } from "../ChangePreview";
import { BoardCard } from "../RegiaCard";
import { RegiaScanPanel } from "../RegiaScanPanel";
import type { EsitoAzione } from "../../hooks/useRegiaBoard";
import {
  cardKey,
  colonnaDrop,
  filtraCards,
  REGIA_COLONNE,
  REGIA_COLONNE_TITOLI,
  type RegiaBoardResponse,
  type RegiaCard,
  type RegiaColonna,
} from "../../lib/regiaBoard";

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
  /** A drag starts: the board hook holds stream signals until its end. */
  onDragStart: () => void;
  /** A drag ends or is cancelled: held signals are applied. */
  onDragEnd: () => void;
}

/** One card's identity, as dnd-kit data carries it. */
function isCardTarget(value: unknown): value is { progetto: string; change: string } {
  if (typeof value !== "object" || value === null) return false;
  const { progetto, change } = value as { progetto?: unknown; change?: unknown };
  return typeof progetto === "string" && typeof change === "string";
}

const ANNOUNCEMENTS: Announcements = {
  onDragStart: ({ active }) => `Picked up ${active.id}.`,
  onDragOver: ({ over }) => (over ? `Over ${over.id}.` : "Over no target."),
  onDragEnd: ({ over }) => (over ? `Dropped on ${over.id}.` : "Dropped."),
  onDragCancel: () => "Move cancelled.",
};

/** The kanban tab: sortable cards over droppable columns, pointer and keyboard. */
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
  onDragStart,
  onDragEnd,
}: Props) {
  const [preview, setPreview] = useState<{ progetto: string; change: string } | null>(null);
  const [annuncio, setAnnuncio] = useState<string | null>(null);
  // On a phone the four columns would stack into one long page: one status
  // shows at a time, chosen here. On md+ every column is visible again.
  const [statoAttivo, setStatoAttivo] = useState<RegiaColonna>("pianificato");
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const handleDragEnd = ({ active, over }: DragEndEvent) => {
    onDragEnd();
    if (!over || locked) return;
    const dati: unknown = active.data.current?.card;
    if (!isCardTarget(dati)) return;
    const destinazione = colonnaDrop(board, String(active.id), String(over.id));
    if (destinazione === null) return;
    setAnnuncio(`${dati.change} moved to ${destinazione}`);
    onSposta(dati, destinazione);
  };

  return (
    <div className="space-y-3">
      <RegiaScanPanel />
      {preview && (
        <ChangePreview progetto={preview.progetto} change={preview.change} onClose={() => setPreview(null)} />
      )}
      <p role="status" className="text-meta text-text-secondary">
        {annuncio}
      </p>
      <DndContext
        sensors={sensors}
        collisionDetection={closestCenter}
        measuring={{ droppable: { strategy: MeasuringStrategy.Always } }}
        accessibility={{ announcements: ANNOUNCEMENTS }}
        onDragStart={onDragStart}
        onDragCancel={onDragEnd}
        onDragEnd={handleDragEnd}
      >
        <div role="group" aria-label="Filter the board by status" className="flex gap-1 overflow-x-auto md:hidden">
          {REGIA_COLONNE.map((colonna) => (
            <button
              key={colonna}
              type="button"
              aria-pressed={statoAttivo === colonna}
              onClick={() => setStatoAttivo(colonna)}
              className={`cursor-pointer whitespace-nowrap rounded-full border px-2.5 py-0.5 text-meta ${
                statoAttivo === colonna
                  ? "border-brand-500 text-text-primary"
                  : "border-surface-700/60 text-text-secondary"
              }`}
            >
              {REGIA_COLONNE_TITOLI[colonna]} {filtraCards(board.colonne[colonna], progetto).length}
            </button>
          ))}
        </div>
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
          {REGIA_COLONNE.map((colonna) => {
            const rows = filtraCards(board.colonne[colonna], progetto);
            return (
              <KanbanColonna key={colonna} colonna={colonna} righe={rows.length} nascosta={statoAttivo !== colonna}>
                <SortableContext items={rows.map(cardKey)} strategy={verticalListSortingStrategy}>
                  {rows.map((card) => (
                    <SortableCard
                      key={cardKey(card)}
                      card={card}
                      locked={locked}
                      busy={busy}
                      azioneInCorso={azioneBusy[cardKey(card)]}
                      esito={esiti[cardKey(card)]}
                      modelli={modelli}
                      onReset={() => void onReimposta(card)}
                      onAzione={(azione, modello) => onAzione(card, azione, modello)}
                      onOpen={() => setPreview({ progetto: card.progetto, change: card.change })}
                    />
                  ))}
                </SortableContext>
              </KanbanColonna>
            );
          })}
        </div>
      </DndContext>
    </div>
  );
}

interface ColonnaProps {
  colonna: RegiaColonna;
  righe: number;
  /** Hidden on a phone, always shown from md up. */
  nascosta: boolean;
  children: ReactNode;
}

function KanbanColonna({ colonna, righe, nascosta, children }: ColonnaProps) {
  const { setNodeRef, isOver } = useDroppable({ id: colonna });
  return (
    <section
      ref={setNodeRef}
      className={`${nascosta ? "hidden md:flex" : "flex"} min-h-[8rem] flex-col gap-2 rounded-xl border bg-surface-850 p-2 transition-colors ${
        isOver ? "border-brand-500" : "border-surface-700/50"
      }`}
    >
      <h3 className="flex items-center justify-between px-1 text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">
        {REGIA_COLONNE_TITOLI[colonna]}
        <span className="text-text-secondary">{righe}</span>
      </h3>
      {righe === 0 && <p className="px-1 text-meta text-text-dim">No changes.</p>}
      {children}
    </section>
  );
}

interface SortableCardProps {
  card: RegiaCard;
  locked: boolean;
  busy: boolean;
  azioneInCorso?: string;
  esito?: EsitoAzione;
  modelli: string[];
  onReset: () => void;
  onAzione: (azione: string, modello: string) => void;
  onOpen: () => void;
}

function SortableCard({
  card,
  locked,
  busy,
  azioneInCorso,
  esito,
  modelli,
  onReset,
  onAzione,
  onOpen,
}: SortableCardProps) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id: cardKey(card),
    data: { card: { progetto: card.progetto, change: card.change } },
    disabled: locked,
  });

  return (
    <div ref={setNodeRef} style={{ transform: CSS.Transform.toString(transform), transition }}>
      <BoardCard
        card={card}
        dragging={isDragging}
        locked={locked}
        busy={busy}
        azioneInCorso={azioneInCorso}
        esito={esito}
        modelli={modelli}
        onReset={onReset}
        onAzione={onAzione}
        onOpen={onOpen}
        dragHandle={
          <button
            type="button"
            {...attributes}
            {...listeners}
            aria-label={`Move ${card.change}`}
            disabled={locked}
            className="cursor-grab touch-none text-text-dim hover:text-text-secondary active:cursor-grabbing"
          >
            <GripVertical className="h-3.5 w-3.5" aria-hidden="true" />
          </button>
        }
      />
    </div>
  );
}
