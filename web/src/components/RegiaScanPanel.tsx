import { useRegiaScan } from "../hooks/useRegiaScan";
import { tipoProblemaTitolo } from "../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, CARD } from "../lib/surfaces";

/**
 * Configuration scan of the regia roots: path, key and problem type only.
 *
 * A missing configuration is not an error: the server answers with an empty
 * list and a message explaining how to create one or pass a root.
 */
export function RegiaScanPanel() {
  const { scan, loading, error, ricarica } = useRegiaScan();
  const segnalazioni = scan?.segnalazioni ?? [];

  return (
    <section className={`${CARD} mx-4 mt-3 py-3 md:mx-8`}>
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="mr-auto text-sm font-semibold text-text-primary">Configuration scan</h2>
        <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => void ricarica()} disabled={loading}>
          Refresh
        </button>
      </div>

      {loading && !scan && <p className="mt-2 text-meta text-text-dim">Scanning configuration…</p>}
      {error && <p className="mt-2 text-meta text-status-error">{error}</p>}

      {scan && segnalazioni.length === 0 && (
        <p className="mt-2 text-meta text-text-dim">{scan.messaggio ?? "No suspicious key found."}</p>
      )}

      {segnalazioni.length > 0 && (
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
