import type { RegiaApprovazioniResponse } from "../../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD } from "../../lib/surfaces";

interface Props {
  approvazioni: RegiaApprovazioniResponse | null;
  azioneBusy: boolean;
  onRefresh: () => void;
}

/** The dispatch-queue tab: approved actions waiting for the tick. */
export function QueueTab({ approvazioni, azioneBusy, onRefresh }: Props) {
  return (
    <section className={`${CARD} py-3`}>
      <div className="flex flex-wrap items-center gap-3">
        <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">Dispatch queue</span>
        <span className="text-meta text-text-secondary">{approvazioni?.voci.length ?? 0} pending</span>
        <button type="button" className={`${BUTTON_SECONDARY_SM} ml-auto`} onClick={onRefresh} disabled={azioneBusy}>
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
  );
}
