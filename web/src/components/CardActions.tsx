import { useRef, useState } from "react";
import { Link } from "react-router-dom";

import type { EsitoAzione } from "../hooks/useRegiaBoard";
import { REGIA_AZIONI } from "../lib/regiaBoard";
import { INPUT } from "../lib/surfaces";
import { moveMenuFocus } from "./menuFocus";
import { useOutsideDismiss } from "./useOutsideDismiss";

/** The action that picks its model before dispatch. */
const AZIONE_CON_MODELLO = "implementa";

const BOTTONE =
  "cursor-pointer rounded border border-surface-700/60 px-1.5 py-0.5 text-[10px] text-text-secondary hover:border-brand-500 hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-40";

const VOCE_MENU =
  "block w-full cursor-pointer rounded px-2 py-1 text-left text-[11px] text-text-secondary hover:bg-surface-800 hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-40";

const SPINNER = "ml-1 inline-block h-2.5 w-2.5 animate-spin rounded-full border border-current border-t-transparent";

interface Props {
  locked: boolean;
  /** A board move is in flight. */
  busy: boolean;
  /** The action running on this card, if any. */
  azioneInCorso?: string;
  esito?: EsitoAzione;
  /** Models seen in the dispatch queue. */
  modelli: string[];
  onAzione: (azione: string, modello: string) => void;
}

/**
 * The four actions of one card. The second agent picks its model from an
 * anchored popover; the outcome stays on the card, announced as a status.
 */
export function CardActions({ locked, busy, azioneInCorso, esito, modelli, onAzione }: Props) {
  const [menuOpen, setMenuOpen] = useState(false);
  const [modello, setModello] = useState("");
  const [custom, setCustom] = useState("");
  const buttonRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  useOutsideDismiss(menuOpen, [buttonRef, menuRef], () => setMenuOpen(false));
  const disabled = locked || busy || azioneInCorso !== undefined;

  const apriMenu = () => {
    setMenuOpen(true);
    requestAnimationFrame(() => menuRef.current?.querySelector<HTMLElement>('[role="menuitemradio"]')?.focus());
  };

  const scegli = (scelto: string) => {
    setMenuOpen(false);
    setModello(scelto);
    onAzione(AZIONE_CON_MODELLO, scelto);
  };

  return (
    <div className="mt-2">
      <div className="flex flex-wrap gap-1">
        {REGIA_AZIONI.map((azione) =>
          azione.valore === AZIONE_CON_MODELLO ? (
            <div key={azione.valore} className="relative">
              <button
                ref={buttonRef}
                type="button"
                aria-haspopup="menu"
                aria-expanded={menuOpen}
                onClick={() => (menuOpen ? setMenuOpen(false) : apriMenu())}
                onKeyDown={(event) => {
                  if (event.key === "ArrowDown") {
                    event.preventDefault();
                    apriMenu();
                  }
                }}
                disabled={disabled}
                className={BOTTONE}
              >
                {azione.titolo}
                {modello !== "" && <span className="ml-1 text-text-dim">({modello})</span>}
                {azioneInCorso === azione.valore && <span className={SPINNER} aria-hidden="true" />}
              </button>
              {menuOpen && (
                <div
                  ref={menuRef}
                  role="menu"
                  aria-label="Model for the second agent"
                  onKeyDown={moveMenuFocus}
                  className="absolute left-0 top-full z-20 mt-1 w-60 rounded-lg border border-surface-700 bg-surface-900 p-1 shadow-lg"
                >
                  <button
                    type="button"
                    role="menuitemradio"
                    aria-checked={modello === ""}
                    onClick={() => scegli("")}
                    className={VOCE_MENU}
                  >
                    Default model
                  </button>
                  {modelli.map((nome) => (
                    <button
                      key={nome}
                      type="button"
                      role="menuitemradio"
                      aria-checked={modello === nome}
                      onClick={() => scegli(nome)}
                      className={VOCE_MENU}
                    >
                      {nome}
                    </button>
                  ))}
                  <div className="mt-1 border-t border-surface-700/50 pt-1">
                    <input
                      value={custom}
                      onChange={(event) => setCustom(event.target.value)}
                      placeholder="model id"
                      aria-label="Custom model id"
                      className={`${INPUT} mb-1 w-full`}
                    />
                    <button
                      type="button"
                      role="menuitem"
                      disabled={custom.trim() === ""}
                      onClick={() => scegli(custom.trim())}
                      className={VOCE_MENU}
                    >
                      Use custom model
                    </button>
                  </div>
                </div>
              )}
            </div>
          ) : (
            <button
              key={azione.valore}
              type="button"
              disabled={disabled}
              onClick={() => onAzione(azione.valore, "")}
              className={BOTTONE}
            >
              {azione.titolo}
              {azioneInCorso === azione.valore && <span className={SPINNER} aria-hidden="true" />}
            </button>
          ),
        )}
      </div>
      {esito && (
        <p
          role="status"
          className={`mt-1 text-[11px] ${esito.errore ? "text-status-error" : "text-status-fresh-idle"}`}
        >
          {esito.messaggio}
          {esito.sessione && (
            <>
              {" · "}
              <Link to={`/session/${encodeURIComponent(esito.sessione)}`} className="underline">
                Open session
              </Link>
            </>
          )}
        </p>
      )}
    </div>
  );
}
