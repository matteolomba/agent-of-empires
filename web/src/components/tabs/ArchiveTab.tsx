import { useState } from "react";

import {
  archivedCount,
  barHeight,
  filtraArchived,
  REGIA_ARCH_WINDOW_TITOLI,
  serieMax,
  type RegiaArchived,
  type RegiaArchWindow,
} from "../../lib/regiaBoard";
import { EmptyState } from "../EmptyState";
import { BUTTON_SECONDARY_SM, CARD, INPUT } from "../../lib/surfaces";

interface Props {
  arch: RegiaArchived;
  finestra: RegiaArchWindow | null;
  onFinestra: (finestra: RegiaArchWindow | null) => void;
}

/** The archive tab: the counts strip, its histogram and the opened detail. */
export function ArchiveTab({ arch, finestra, onFinestra }: Props) {
  // The strip counts are the server's global totals; this filter only
  // narrows the opened detail list.
  const [archProgetto, setArchProgetto] = useState("");
  const max = serieMax(arch.serie);
  const dettaglio = finestra === null ? [] : filtraArchived(arch, finestra, archProgetto);

  if (arch.totale === 0) return <EmptyState titolo="No archived change yet." />;

  return (
    <section className={`${CARD} py-3`}>
      <div className="flex flex-wrap items-center gap-3">
        <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">Archived</span>
        <button
          type="button"
          onClick={() => onFinestra("tutto")}
          aria-pressed={finestra === "tutto"}
          className={`cursor-pointer text-2xl font-bold hover:text-brand-500 ${
            finestra === "tutto" ? "text-brand-500" : "text-text-primary"
          }`}
          title="Show every archived change"
        >
          {arch.totale}
        </button>
        {(["oggi", "settimana", "mese"] as const).map((finestraArch) => (
          <button
            key={finestraArch}
            type="button"
            onClick={() => onFinestra(finestraArch)}
            aria-pressed={finestra === finestraArch}
            className={`cursor-pointer rounded-full border px-2.5 py-0.5 text-meta ${
              finestra === finestraArch
                ? "border-brand-500 text-text-primary"
                : "border-surface-700/60 text-text-secondary hover:border-brand-500 hover:text-text-primary"
            }`}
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
              className={`flex-1 rounded-t-sm ${
                index === arch.serie.length - 1 ? "bg-brand-500" : "bg-text-secondary/35"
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
            <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => onFinestra(null)}>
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
  );
}
