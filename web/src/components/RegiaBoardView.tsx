import { useEffect, useRef, useState, type KeyboardEvent } from "react";

import { useRegiaBoard } from "../hooks/useRegiaBoard";
import { REGIA_TABS, useRegiaBoardParams, type RegiaTab } from "../hooks/useRegiaBoardParams";
import { filtraKnowledgeItems, projectNames, REGIA_COLONNE } from "../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, INPUT } from "../lib/surfaces";
import { ArchiveTab } from "./tabs/ArchiveTab";
import { BoardTab } from "./tabs/BoardTab";
import { KnowledgeTab } from "./tabs/KnowledgeTab";
import { QueueTab } from "./tabs/QueueTab";

interface Props {
  /** Read-only daemon: moves and undo are disabled. */
  readOnly?: boolean;
  /** CityHall client: the server refuses board writes, so the controls are locked. */
  cityhall?: boolean;
}

/** The tab labels, generic English like the rest of the app. */
const TAB_TITOLI: Record<RegiaTab, string> = {
  board: "Board",
  knowledge: "Knowledge",
  archive: "Archive",
  queue: "Queue",
};

/** The neighbouring tab, wrapping around the ends. */
function tabVicina(tab: RegiaTab, passo: 1 | -1): RegiaTab {
  const index = REGIA_TABS.indexOf(tab);
  return REGIA_TABS[(index + passo + REGIA_TABS.length) % REGIA_TABS.length] ?? tab;
}

/**
 * The regia board shell: one tab at a time, with tab, project filter and
 * archive window kept in the URL. The data comes from one shared board
 * snapshot; each tab renders only its own section.
 */
export function RegiaBoardView({ readOnly = false, cityhall = false }: Props) {
  const { params, setTab, setProgetto, setArch } = useRegiaBoardParams();
  const {
    board,
    projects,
    loading,
    error,
    busy,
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
  const [modelloScelto, setModelloScelto] = useState("");
  const [modelloCustom, setModelloCustom] = useState("");
  // The tab whose panel takes focus after the next render; arrow keys leave it null.
  const focusPanel = useRef<RegiaTab | null>(null);
  useEffect(() => {
    if (focusPanel.current === null || focusPanel.current !== params.tab) return;
    document.getElementById(`regia-panel-${params.tab}`)?.focus();
    focusPanel.current = null;
  }, [params.tab]);
  const locked = readOnly || cityhall;
  const modelli = [
    ...new Set(
      (approvazioni?.voci ?? []).map((voce) => voce.modello?.trim() ?? "").filter((modello) => modello !== ""),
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
  const conta: Record<RegiaTab, number | null> = {
    board: null,
    knowledge: filtraKnowledgeItems(board.knowledge?.items ?? [], params.progetto).length,
    archive: board.archiviate.totale,
    queue: approvazioni?.voci.length ?? 0,
  };

  /** Activating a tab moves the reader to its panel; arrow keys stay in the tablist. */
  const selezionaTab = (tab: RegiaTab) => {
    focusPanel.current = tab;
    setTab(tab);
  };

  const onTabKeyDown = (event: KeyboardEvent<HTMLElement>, tab: RegiaTab) => {
    let next: RegiaTab | null = null;
    if (event.key === "ArrowRight") next = tabVicina(tab, 1);
    else if (event.key === "ArrowLeft") next = tabVicina(tab, -1);
    else if (event.key === "Home") next = REGIA_TABS[0] ?? tab;
    else if (event.key === "End") next = REGIA_TABS[REGIA_TABS.length - 1] ?? tab;
    if (next === null) return;
    event.preventDefault();
    setTab(next);
    document.getElementById(`regia-tab-${next}`)?.focus();
  };

  return (
    <div className="flex-1 min-h-0 flex flex-col overflow-hidden">
      <div className="flex flex-wrap items-center gap-2 border-b border-surface-700/30 px-4 py-3 md:px-8">
        <h2 className="mr-auto text-sm font-semibold text-text-primary md:text-base">Regia board</h2>
        <select
          value={params.progetto}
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
          disabled={locked || busy || (board.stato.storia?.length ?? 0) === 0}
          title={(board.stato.storia?.length ?? 0) > 0 ? "Undo the last move" : "No move to undo"}
        >
          Undo
        </button>
      </div>

      <div
        role="tablist"
        aria-label="Regia board sections"
        className="flex flex-wrap items-center gap-1 border-b border-surface-700/30 px-4 md:px-8"
      >
        {REGIA_TABS.map((tab) => (
          <button
            key={tab}
            id={`regia-tab-${tab}`}
            type="button"
            role="tab"
            aria-selected={params.tab === tab}
            aria-controls={`regia-panel-${tab}`}
            tabIndex={params.tab === tab ? 0 : -1}
            onClick={() => selezionaTab(tab)}
            onKeyDown={(event) => onTabKeyDown(event, tab)}
            className={`cursor-pointer border-b-2 px-3 py-2 text-sm ${
              params.tab === tab
                ? "border-brand-500 text-text-primary"
                : "border-transparent text-text-secondary hover:text-text-primary"
            }`}
          >
            {TAB_TITOLI[tab]}
            {conta[tab] !== null && <span className="ml-1.5 text-meta text-text-dim">{conta[tab]}</span>}
          </button>
        ))}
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

        <section
          id={`regia-panel-${params.tab}`}
          role="tabpanel"
          aria-labelledby={`regia-tab-${params.tab}`}
          tabIndex={-1}
          className="focus:outline-none"
        >
          {params.tab === "board" && (
            <BoardTab
              board={board}
              progetto={params.progetto}
              locked={locked}
              busy={busy}
              azioneBusy={azioneBusy}
              onSposta={(card, colonna) => void sposta(card, colonna)}
              onReimposta={(card) => void reimposta(card)}
              onAzione={(change, azione) => void inviaAzione(change, azione, modello)}
            />
          )}
          {params.tab === "knowledge" &&
            (board.knowledge ? (
              <KnowledgeTab
                knowledge={board.knowledge}
                progetto={params.progetto}
                locked={locked}
                busy={busy}
                azioneBusy={azioneBusy}
                onAzione={(itemId, azione) => void inviaAzione(itemId, azione, modello, "item")}
              />
            ) : (
              <p className="text-meta text-text-dim">No knowledge source on this server.</p>
            ))}
          {params.tab === "archive" && (
            <ArchiveTab arch={board.archiviate} finestra={params.arch} onFinestra={setArch} />
          )}
          {params.tab === "queue" && (
            <QueueTab
              approvazioni={approvazioni}
              azioneBusy={azioneBusy}
              onRefresh={() => void ricaricaApprovazioni()}
            />
          )}
        </section>
      </div>
    </div>
  );
}
