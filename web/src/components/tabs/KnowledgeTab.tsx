import { CardActions } from "../CardActions";
import type { EsitoAzione } from "../../hooks/useRegiaBoard";
import {
  cardKey,
  filtraKnowledgeItems,
  type RegiaKnowledgeItem,
  type RegiaKnowledgeSection,
} from "../../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD } from "../../lib/surfaces";

interface Props {
  knowledge: RegiaKnowledgeSection;
  progetto: string;
  locked: boolean;
  busy: boolean;
  azioneBusy: Record<string, string>;
  esiti: Record<string, EsitoAzione>;
  modelli: string[];
  onAzione: (item: RegiaKnowledgeItem, azione: string, modello: string) => void;
  /** Reloads the board after a failed knowledge source. */
  onRetry?: () => void;
}

/** The knowledge tab: open central-knowledge items, or the source error. */
export function KnowledgeTab({
  knowledge,
  progetto,
  locked,
  busy,
  azioneBusy,
  esiti,
  modelli,
  onAzione,
  onRetry,
}: Props) {
  const items = filtraKnowledgeItems(knowledge.items, progetto);
  return (
    <section className={`${CARD} py-3`}>
      <div className="flex flex-wrap items-center gap-3">
        <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">Knowledge items</span>
        <span className="text-meta text-text-secondary">{items.length} open</span>
        {knowledge.aggiornato_il && <span className="text-meta text-text-dim">updated {knowledge.aggiornato_il}</span>}
      </div>
      {knowledge.errore && (
        <div className="mt-2 flex flex-wrap items-center gap-2">
          <p className="text-meta text-status-error">Knowledge source unavailable: {knowledge.errore}</p>
          {onRetry && (
            <button type="button" className={BUTTON_SECONDARY_SM} onClick={onRetry}>
              Retry
            </button>
          )}
        </div>
      )}
      {items.length === 0 ? (
        <p className="mt-2 text-meta text-text-dim">No open knowledge items.</p>
      ) : (
        <div className="mt-3 grid grid-cols-1 gap-2 md:grid-cols-2 xl:grid-cols-3">
          {items.map((item) => {
            const chiave = cardKey({ progetto: item.progetto, change: item.id });
            return (
              <KnowledgeCard
                key={item.id}
                item={item}
                locked={locked}
                busy={busy}
                azioneInCorso={azioneBusy[chiave]}
                esito={esiti[chiave]}
                modelli={modelli}
                onAzione={(azione, modello) => onAzione(item, azione, modello)}
              />
            );
          })}
        </div>
      )}
    </section>
  );
}

interface KnowledgeCardProps {
  item: RegiaKnowledgeItem;
  locked: boolean;
  busy: boolean;
  azioneInCorso?: string;
  esito?: EsitoAzione;
  modelli: string[];
  onAzione: (azione: string, modello: string) => void;
}

/** One knowledge item: same action buttons as a change card, no drag (the
 * kanban moves only cover OpenSpec changes). */
function KnowledgeCard({ item, locked, busy, azioneInCorso, esito, modelli, onAzione }: KnowledgeCardProps) {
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
      <CardActions
        locked={locked}
        busy={busy}
        azioneInCorso={azioneInCorso}
        esito={esito}
        modelli={modelli}
        onAzione={onAzione}
      />
    </article>
  );
}
