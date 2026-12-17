// Types and pure logic for the regia board view: the v1 JSON shapes from
// `/api/board`, the project filter, the archived strip windows and the
// optimistic kanban move. Keeping this out of the component makes the
// ordering/filtering rules testable without a DOM.

/** The four board columns, in the v1 order. */
export const REGIA_COLONNE = ["pianificato", "in corso", "bloccato", "fatto"] as const;

/** One board column. */
export type RegiaColonna = (typeof REGIA_COLONNE)[number];

/** Human labels of the columns. */
export const REGIA_COLONNE_TITOLI: Record<RegiaColonna, string> = {
  pianificato: "Pianificato",
  "in corso": "In corso",
  bloccato: "Bloccato",
  fatto: "Fatto",
};

/** One card of `/api/board`. */
export interface RegiaCard {
  change: string;
  progetto: string;
  /** Computed lifecycle state, as the v1 wire string. */
  stato: string;
  /** Next unchecked slice number, or `-`. */
  fetta: string;
  sessioni: string[];
  stato_sessioni: string[];
  bloccata: boolean;
  mappa: string;
  /** Set when a manual move put the card in another column. */
  spostata?: boolean;
  /** Change directory, for the plan and change-file links; absent on old servers. */
  path?: string;
}

/** One archived change. */
export interface RegiaArchivedVoce {
  data: string;
  progetto: string;
  change: string;
  /** Days between the archive date and today; negative for future dates. */
  giorni: number;
  path: string;
}

/** One day of the archived sparkline. */
export interface RegiaSerieGiorno {
  data: string;
  n: number;
}

/** The archived-changes document. */
export interface RegiaArchived {
  voci: RegiaArchivedVoce[];
  totale: number;
  oggi: number;
  settimana: number;
  mese: number;
  serie: RegiaSerieGiorno[];
}

/** One project of `/api/progetti`. */
export interface RegiaProject {
  nome: string;
  path: string;
  piani: number;
  per_stato: Record<string, number>;
}

/** One undoable move stored by the server. */
export interface RegiaSpostamento {
  chiave: string;
  precedente?: string;
  colonna?: string;
}

/** Manual moves plus their undo history. */
export interface RegiaBoardState {
  spostamenti: Record<string, string>;
  storia?: RegiaSpostamento[];
}

/** One open work item of the central knowledge, from `/api/board`. */
export interface RegiaKnowledgeItem {
  id: string;
  titolo: string;
  progetto: string;
  stato: string;
  categoria: string;
  testo_breve: string;
  chiave_esterna?: string | null;
}

/** The `knowledge` section of `/api/board`: items, or the section error. */
export interface RegiaKnowledgeSection {
  items: RegiaKnowledgeItem[];
  errore?: string;
  aggiornato_il?: string;
}

/** `/api/board` body. */
export interface RegiaBoardResponse {
  colonne: Record<RegiaColonna, RegiaCard[]>;
  fonti: Record<string, unknown>;
  completo: boolean;
  sessioni_senza_piano: number;
  totali: number;
  fonti_silenziose: string[];
  registro: { schema: number; voci: unknown[] };
  archiviate: RegiaArchived;
  stato: RegiaBoardState;
  /** Absent on pre-knowledge servers. */
  knowledge?: RegiaKnowledgeSection;
}

/** `POST /api/regia/board/move` answer. */
export interface RegiaMoveResponse {
  esito: "spostato" | "annullato";
  change: string;
  colonna?: string;
  stato: RegiaBoardState;
}

/** `POST /api/regia/board/undo` answer. */
export interface RegiaUndoResponse {
  esito: "annullato" | "niente";
  spostamento?: RegiaSpostamento;
  stato: RegiaBoardState;
}

/** `/api/progetti` body. */
export interface RegiaProjectsResponse {
  progetti: RegiaProject[];
}

/** One approved entry of the dispatch queue. */
export interface RegiaVoceCoda {
  id: string;
  sessione: string;
  progetto: string;
  change: string;
  fetta: string;
  titolo: string;
  /** Prompt sent on dispatch; never copied into the history. */
  testo: string;
  /** Optional model override; absent or empty means the dispatcher default. */
  modello?: string;
  stato: string;
  approvata_il: string;
  tentativi: number;
  ultimo_esito: string;
}

/** `GET /api/regia/approvazioni` body. */
export interface RegiaApprovazioniResponse {
  proposte: unknown[];
  voci: RegiaVoceCoda[];
  storia: unknown[];
  snapshot: Record<string, unknown>;
  rifiutate: string[];
}

/** The four dashboard actions, in the server's declaration order. */
export const REGIA_AZIONI = [
  { valore: "miglioramenti", titolo: "Miglioramenti" },
  { valore: "bug", titolo: "Cerca bug" },
  { valore: "revisione", titolo: "Revisione" },
  { valore: "implementa", titolo: "Secondo agente" },
] as const;

/** One action request: action, change and optional model. */
export interface RegiaAzioneRequest {
  azione: string;
  change: string;
  /** Target kind; absent means an OpenSpec change. */
  kind?: "change" | "item";
  modello?: string;
}

/** Knowledge items of one project, or every item when `progetto` is empty. */
export function filtraKnowledgeItems(items: RegiaKnowledgeItem[], progetto: string): RegiaKnowledgeItem[] {
  return progetto === "" ? items : items.filter((item) => item.progetto === progetto);
}

/** The archived detail windows: all, today, last 7 days, last 30 days. */
export type RegiaArchWindow = "tutto" | "oggi" | "settimana" | "mese";

/** Labels of the archived windows. */
export const REGIA_ARCH_WINDOW_TITOLI: Record<RegiaArchWindow, string> = {
  tutto: "tutte",
  oggi: "di oggi",
  settimana: "ultimi 7 giorni",
  mese: "ultimi 30 giorni",
};

/** Stable key of a card, `<progetto>/<change>`, as the server stores it. */
export function cardKey(card: { progetto: string; change: string }): string {
  return `${card.progetto}/${card.change}`;
}

/** Cards of one project, or every card when `progetto` is empty. */
export function filtraCards(cards: RegiaCard[], progetto: string): RegiaCard[] {
  return progetto === "" ? cards : cards.filter((card) => card.progetto === progetto);
}

/** Sorted, unique project names of a set of cards, used when `/api/progetti` is unavailable. */
export function projectNames(cards: RegiaCard[]): string[] {
  return [...new Set(cards.map((card) => card.progetto))].sort((a, b) => a.localeCompare(b));
}

/**
 * Whether an archived change belongs to a window, mirroring the v1 filter:
 * today is exactly 0 days, the 7- and 30-day windows are half-open, and
 * future-dated archives are excluded from every window but "all".
 */
export function archivedInWindow(voce: RegiaArchivedVoce, finestra: RegiaArchWindow): boolean {
  switch (finestra) {
    case "oggi":
      return voce.giorni === 0;
    case "settimana":
      return voce.giorni >= 0 && voce.giorni < 7;
    case "mese":
      return voce.giorni >= 0 && voce.giorni < 30;
    default:
      return true;
  }
}

/** Archived changes of a window, optionally of one project. */
export function filtraArchived(
  archiviate: RegiaArchived,
  finestra: RegiaArchWindow,
  progetto = "",
): RegiaArchivedVoce[] {
  return archiviate.voci.filter(
    (voce) => archivedInWindow(voce, finestra) && (progetto === "" || voce.progetto === progetto),
  );
}

/** The count a window button shows: the server's totals for the three windows. */
export function archivedCount(archiviate: RegiaArchived, finestra: RegiaArchWindow): number {
  switch (finestra) {
    case "oggi":
      return archiviate.oggi;
    case "settimana":
      return archiviate.settimana;
    case "mese":
      return archiviate.mese;
    default:
      return archiviate.totale;
  }
}

/** The column a draggable or droppable id belongs to. */
export function colonnaDi(board: RegiaBoardResponse, id: string): RegiaColonna | null {
  const diretta = REGIA_COLONNE.find((colonna) => colonna === id);
  if (diretta) return diretta;
  return REGIA_COLONNE.find((colonna) => board.colonne[colonna].some((card) => cardKey(card) === id)) ?? null;
}

/** The column a drop moves the card to, or null when it changes nothing. */
export function colonnaDrop(board: RegiaBoardResponse, activeId: string, overId: string): RegiaColonna | null {
  const destinazione = colonnaDi(board, overId);
  if (destinazione === null || destinazione === colonnaDi(board, activeId)) return null;
  return destinazione;
}

/** Tallest sparkline bar, never zero so a height can be a percentage. */
export function serieMax(serie: RegiaSerieGiorno[]): number {
  return Math.max(1, ...serie.map((giorno) => giorno.n));
}

/** Sparkline bar height as a percentage: at least 4% so an empty day stays visible. */
export function barHeight(n: number, max: number): number {
  return n > 0 ? Math.max(12, Math.round((100 * n) / max)) : 4;
}

/** Cards sorted by project then change, case-insensitively, as the server sorts them. */
export function sortCards(cards: RegiaCard[]): RegiaCard[] {
  return [...cards].sort(
    (a, b) =>
      a.progetto.toLowerCase().localeCompare(b.progetto.toLowerCase()) ||
      a.change.toLowerCase().localeCompare(b.change.toLowerCase()),
  );
}

/** One finding of `/api/regia/scan`: a path and a key name, never a value. */
export interface RegiaScanSegnalazione {
  percorso: string;
  chiave: string;
  tipo_problema: string;
}

/** `/api/regia/scan` body. */
export interface RegiaScanResponse {
  segnalazioni: RegiaScanSegnalazione[];
  /** Why the list is empty, when it is not simply "nothing found". */
  messaggio?: string;
}

/** Human labels of the scan problem types. */
export const REGIA_TIPO_PROBLEMA_TITOLI: Record<string, string> = {
  segreto_sospetto: "Secret-like key with a value",
};

/** Label of a problem type: a sentence when known, the server token otherwise. */
export function tipoProblemaTitolo(tipo: string): string {
  return REGIA_TIPO_PROBLEMA_TITOLI[tipo] ?? tipo;
}

/**
 * Optimistically moves a card between columns, marking it as manually moved.
 * Returns the same object when the card is missing or already in the target
 * column, so a no-op drop does not re-render.
 */
export function moveCard(
  colonne: Record<RegiaColonna, RegiaCard[]>,
  progetto: string,
  change: string,
  target: RegiaColonna,
): Record<RegiaColonna, RegiaCard[]> {
  const current = REGIA_COLONNE.find((colonna) =>
    colonne[colonna].some((card) => card.progetto === progetto && card.change === change),
  );
  if (current === undefined || current === target) return colonne;

  let moved: RegiaCard | undefined;
  const next = {} as Record<RegiaColonna, RegiaCard[]>;
  for (const colonna of REGIA_COLONNE) {
    const rows = colonne[colonna];
    const found = rows.find((card) => card.progetto === progetto && card.change === change);
    if (found) moved = { ...found, spostata: true };
    next[colonna] = rows.filter((card) => !(card.progetto === progetto && card.change === change));
  }
  if (moved) next[target] = sortCards([...next[target], moved]);
  return next;
}
