import { useState } from "react";

import { useRegiaScan } from "../hooks/useRegiaScan";
import { tipoProblemaTitolo } from "../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD } from "../lib/surfaces";

/**
 * Configuration scan of the regia roots: path, key and problem type only.
 *
 * Compact by default: one summary line, the findings table on request. A
 * missing configuration is not an error: the server answers with an empty
 * list and a message explaining how to create one or pass a root.
 */
export function RegiaScanPanel() {
  const { scan, loading, error, ricarica } = useRegiaScan();
  const [open, setOpen] = useState(false);
  const segnalazioni = scan?.segnalazioni ?? [];

  let riepilogo = scan?.messaggio ?? "No suspicious key found.";
  if (segnalazioni.length > 0) {
    riepilogo = `${segnalazioni.length} suspicious key${segnalazioni.length === 1 ? "" : "s"}`;
  } else if (loading && !scan) {
    riepilogo = "Scanning configuration…";
  }
  if (error) riepilogo = error;

  return (
    <section className={`${CARD} py-2`}>
      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          aria-expanded={open}
          onClick={() => setOpen((value) => !value)}
          className="mr-auto cursor-pointer text-sm font-semibold text-text-primary"
        >
          Configuration scan
        </button>
        <span className={`text-meta ${error ? "text-status-error" : "text-text-dim"}`}>{riepilogo}</span>
        <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => void ricarica()} disabled={loading}>
          Refresh
        </button>
      </div>

      {open && segnalazioni.length === 0 && <p className="mt-2 text-meta text-text-dim">{riepilogo}</p>}

      {open && segnalazioni.length > 0 && (
        <div className="mt-2 max-h-48 overflow-auto">
          <table className="w-full text-meta">
            <thead className="sticky top-0 bg-surface-850 text-left text-text-dim">
              <tr>
                <th className="py-1 pr-3 font-semibold">Path</th>
                <th className="py-1 pr-3 font-semibold">Key</th>
                <th className="py-1 font-semibold">Type</th>
              </tr>
            </thead>
            <tbody>
              {segnalazioni.map((segnalazione) => (
                <tr
                  key={`${segnalazione.percorso}/${segnalazione.chiave}/${segnalazione.tipo_problema}`}
                  className="border-t border-surface-700/30"
                >
                  <td className="break-all py-1 pr-3 font-mono text-text-secondary">{segnalazione.percorso}</td>
                  <td className="py-1 pr-3 font-mono text-text-primary">{segnalazione.chiave}</td>
                  <td className="py-1 text-text-secondary">{tipoProblemaTitolo(segnalazione.tipo_problema)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}
