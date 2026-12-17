import { useCallback, useMemo } from "react";
import { useSearchParams } from "react-router-dom";

import type { RegiaArchWindow } from "../lib/regiaBoard";

// The board's navigation state lives in the URL, so reload, back/forward and
// shared links restore the same tab, project filter and archive window. Only
// this hook reads or writes those three parameters; every other parameter is
// left untouched.

/** The four board tabs, in display order. */
export const REGIA_TABS = ["board", "knowledge", "archive", "queue"] as const;

/** One board tab. */
export type RegiaTab = (typeof REGIA_TABS)[number];

/** Tab shown when the URL names none, or names an unknown one. */
export const REGIA_TAB_PREDEFINITA: RegiaTab = "board";

/**
 * Archive windows accepted in the URL. `tutto` is the full list opened from
 * the archived total, the other three come from the strip counts.
 */
export const REGIA_ARCH_VALORI: readonly RegiaArchWindow[] = ["tutto", "oggi", "settimana", "mese"];

/** Board navigation state, as the URL carries it. */
export interface RegiaBoardParams {
  tab: RegiaTab;
  /** Project filter; empty means every project. */
  progetto: string;
  /** Open archive detail, or null when it is closed. */
  arch: RegiaArchWindow | null;
}

function isRegiaTab(value: string): value is RegiaTab {
  return (REGIA_TABS as readonly string[]).includes(value);
}

function isRegiaArchWindow(value: string): value is RegiaArchWindow {
  return REGIA_ARCH_VALORI.includes(value as RegiaArchWindow);
}

/** Parse the board parameters; unknown values fall back to their defaults. */
export function parseRegiaBoardParams(search: URLSearchParams): RegiaBoardParams {
  const tab = search.get("tab");
  const arch = search.get("arch");
  return {
    tab: tab !== null && isRegiaTab(tab) ? tab : REGIA_TAB_PREDEFINITA,
    progetto: search.get("progetto") ?? "",
    arch: arch !== null && isRegiaArchWindow(arch) ? arch : null,
  };
}

/** Write the board parameters back, dropping defaults and keeping the rest. */
export function writeRegiaBoardParams(
  search: URLSearchParams,
  params: RegiaBoardParams,
): URLSearchParams {
  const next = new URLSearchParams(search);
  if (params.tab === REGIA_TAB_PREDEFINITA) next.delete("tab");
  else next.set("tab", params.tab);
  if (params.progetto === "") next.delete("progetto");
  else next.set("progetto", params.progetto);
  if (params.arch === null) next.delete("arch");
  else next.set("arch", params.arch);
  return next;
}

/** The parsed parameters plus one setter per field. */
export interface RegiaBoardParamsControls {
  params: RegiaBoardParams;
  setTab: (tab: RegiaTab) => void;
  setProgetto: (progetto: string) => void;
  setArch: (arch: RegiaArchWindow | null) => void;
}

/** Read and write the board parameters kept in the URL. */
export function useRegiaBoardParams(): RegiaBoardParamsControls {
  const [search, setSearch] = useSearchParams();
  const params = useMemo(() => parseRegiaBoardParams(search), [search]);

  const update = useCallback(
    (patch: Partial<RegiaBoardParams>) => {
      setSearch((current) => writeRegiaBoardParams(current, { ...parseRegiaBoardParams(current), ...patch }));
    },
    [setSearch],
  );

  return {
    params,
    setTab: useCallback((tab: RegiaTab) => update({ tab }), [update]),
    setProgetto: useCallback((progetto: string) => update({ progetto }), [update]),
    setArch: useCallback((arch: RegiaArchWindow | null) => update({ arch }), [update]),
  };
}
