import { useEffect, useRef, type KeyboardEvent } from "react";

import { useRegiaBoard } from "../hooks/useRegiaBoard";
import { REGIA_TABS, useRegiaBoardParams, type RegiaTab } from "../hooks/useRegiaBoardParams";
import { filtraKnowledgeItems, projectNames, REGIA_COLONNE } from "../lib/regiaBoard";
import { BUTTON_SECONDARY_SM, INPUT } from "../lib/surfaces";
import { EmptyState } from "./EmptyState";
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
    approvazioniErrore,
    azioneBusy,
    esiti,
    aggiornatoIl,
    inizioDrag,
    fineDrag,
    inviaAzione,
    ricaricaApprovazioni,
  } = useRegiaBoard();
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

  if (loading && !board) {
    return (
      <div role="status" aria-label="Loading board" className="space-y-3 px-4 py-3 md:px-8">
        <div className="h-8 w-1/3 animate-pulse rounded bg-surface-800" />
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-4">
          {REGIA_COLONNE.map((colonna) => (
            <div key={colonna} className="h-40 animate-pulse rounded-xl border border-surface-700/50 bg-surface-850" />
          ))}
        </div>
      </div>
    );
  }
  if (!board) {
    return <EmptyState titolo={error ?? "The board could not be loaded."} onRetry={() => void ricarica()} />;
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
    // Re-activating the current tab must not leave a pending focus request
    // that a later arrow-key change would consume.
    if (tab === params.tab) {
      focusPanel.current = null;
      return;
    }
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
        {aggiornatoIl && <span className="text-meta text-text-dim">updated {aggiornatoIl}</span>}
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
            aria-controls={params.tab === tab ? `regia-panel-${tab}` : undefined}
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
        {error && (
          <div className="flex flex-wrap items-center gap-2">
            <p className="text-meta text-status-error">{error}</p>
            <button type="button" className={BUTTON_SECONDARY_SM} onClick={() => void ricarica()}>
              Retry
            </button>
          </div>
        )}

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
              esiti={esiti}
              modelli={modelli}
              onSposta={(card, colonna) => void sposta(card, colonna)}
              onReimposta={(card) => void reimposta(card)}
              onAzione={(card, azione, modello) => void inviaAzione(card, azione, modello)}
              onDragStart={inizioDrag}
              onDragEnd={fineDrag}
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
                esiti={esiti}
                modelli={modelli}
                onRetry={() => void ricarica()}
                onAzione={(item, azione, modello) =>
                  void inviaAzione({ progetto: item.progetto, change: item.id }, azione, modello, "item")
                }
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
              errore={approvazioniErrore}
              azioneBusy={Object.keys(azioneBusy).length > 0}
              onRefresh={() => void ricaricaApprovazioni()}
            />
          )}
        </section>
      </div>
    </div>
  );
}
