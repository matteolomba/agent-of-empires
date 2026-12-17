import { Link } from "react-router-dom";

import type { RegiaApprovazioniResponse } from "../../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD } from "../../lib/surfaces";

interface Props {
  approvazioni: RegiaApprovazioniResponse | null;
  /** Why the last queue read failed; the old snapshot may still be shown. */
  errore: string | null;
  azioneBusy: boolean;
  onRefresh: () => void;
}

/** A session id the app can open: the dispatcher falls back to `web`. */
function sessionHref(sessione: string): string | null {
  if (sessione === "" || sessione === "web") return null;
  return `/session/${encodeURIComponent(sessione)}`;
}

/** The dispatch-queue tab: approved actions waiting for the tick. */
export function QueueTab({ approvazioni, errore, azioneBusy, onRefresh }: Props) {
  const voci = approvazioni?.voci ?? [];
  return (
    <section className={`${CARD} py-3`}>
      <div className="flex flex-wrap items-center gap-3">
        <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">Dispatch queue</span>
        {approvazioni && <span className="text-meta text-text-secondary">{voci.length} pending</span>}
        <button type="button" className={`${BUTTON_SECONDARY_SM} ml-auto`} onClick={onRefresh} disabled={azioneBusy}>
          Refresh queue
        </button>
      </div>

      {errore && (
        <p className="mt-2 text-meta text-status-error">
          {errore}{" "}
          <button type="button" onClick={onRefresh} className="cursor-pointer underline">
            Retry
          </button>
        </p>
      )}
      {!approvazioni && !errore && (
        <div role="status" aria-label="Loading queue" className="mt-2 space-y-1">
          {[0, 1, 2].map((riga) => (
            <div key={riga} className="h-4 w-2/3 animate-pulse rounded bg-surface-800" />
          ))}
        </div>
      )}
      {approvazioni && voci.length === 0 && <p className="mt-2 text-meta text-text-dim">No approved action waiting.</p>}
      {voci.length > 0 && (
        <ul className="mt-2 max-h-48 overflow-auto">
          {voci.map((voce) => {
            const href = sessionHref(voce.sessione);
            return (
              <li key={voce.id} className="flex flex-wrap items-baseline gap-2 py-0.5 text-meta">
                <span className="font-mono text-text-primary">{voce.change}</span>
                <span className="text-text-dim">{voce.titolo}</span>
                <span className="rounded bg-surface-800 px-1.5 py-0.5 text-text-secondary">{voce.stato}</span>
                {voce.modello && <span className="text-text-dim">model {voce.modello}</span>}
                {href && (
                  <Link to={href} className="underline">
                    Open session
                  </Link>
                )}
                <span className="ml-auto text-text-dim">{voce.approvata_il}</span>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
