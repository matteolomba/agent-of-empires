import { describe, expect, it } from "vitest";

import {
  archivedCount,
  archivedInWindow,
  barHeight,
  cardKey,
  filtraArchived,
  filtraCards,
  moveCard,
  projectNames,
  REGIA_COLONNE,
  serieMax,
  sortCards,
  type RegiaArchived,
  type RegiaArchivedVoce,
  type RegiaCard,
  type RegiaColonna,
} from "./regiaBoard";

function card(progetto: string, change: string, stato = "pianificato"): RegiaCard {
  return {
    change,
    progetto,
    stato,
    fetta: "1.1",
    sessioni: [],
    stato_sessioni: [],
    bloccata: false,
    mappa: "non avviato",
  };
}

function columns(rows: Partial<Record<RegiaColonna, RegiaCard[]>>): Record<RegiaColonna, RegiaCard[]> {
  return {
    pianificato: rows.pianificato ?? [],
    "in corso": rows["in corso"] ?? [],
    bloccato: rows.bloccato ?? [],
    fatto: rows.fatto ?? [],
  };
}

function archivedVoce(giorni: number, progetto = "proj"): RegiaArchivedVoce {
  return { data: "2026-12-01", progetto, change: "one", giorni, path: "/archive/one" };
}

describe("regia board card logic", () => {
  it("keys a card by project and change", () => {
    expect(cardKey({ progetto: "a", change: "b" })).toBe("a/b");
  });

  it("filters cards by project and keeps every card when the filter is empty", () => {
    const cards = [card("beta", "two"), card("alpha", "one")];
    expect(filtraCards(cards, "")).toBe(cards);
    expect(filtraCards(cards, "alpha").map(cardKey)).toEqual(["alpha/one"]);
  });

  it("lists project names sorted and unique", () => {
    expect(projectNames([card("beta", "b"), card("Alpha", "a"), card("beta", "c")])).toEqual(["Alpha", "beta"]);
  });

  it("sorts by project then change, case-insensitively, without mutating", () => {
    const cards = [card("Zeta", "b"), card("alpha", "c"), card("Alpha", "a")];
    expect(sortCards(cards).map(cardKey)).toEqual(["Alpha/a", "alpha/c", "Zeta/b"]);
    expect(cards.map(cardKey)).toEqual(["Zeta/b", "alpha/c", "Alpha/a"]);
  });

  it("moves a card across columns and marks it moved", () => {
    const prima = columns({ "in corso": [card("alpha", "one", "in corso")] });
    const dopo = moveCard(prima, "alpha", "one", "fatto");
    expect(dopo["in corso"]).toEqual([]);
    expect(dopo.fatto.map(cardKey)).toEqual(["alpha/one"]);
    expect(dopo.fatto[0]?.spostata).toBe(true);
  });

  it("returns the same columns for a same-column or missing card", () => {
    const prima = columns({ pianificato: [card("alpha", "one")] });
    expect(moveCard(prima, "alpha", "one", "pianificato")).toBe(prima);
    expect(moveCard(prima, "alpha", "missing", "fatto")).toBe(prima);
  });
});

describe("regia board archived strip", () => {
  it("uses the v1 half-open windows and excludes future archives", () => {
    expect(archivedInWindow(archivedVoce(0), "oggi")).toBe(true);
    expect(archivedInWindow(archivedVoce(1), "oggi")).toBe(false);
    expect(archivedInWindow(archivedVoce(6), "settimana")).toBe(true);
    expect(archivedInWindow(archivedVoce(7), "settimana")).toBe(false);
    expect(archivedInWindow(archivedVoce(29), "mese")).toBe(true);
    expect(archivedInWindow(archivedVoce(30), "mese")).toBe(false);
    expect(archivedInWindow(archivedVoce(-1), "mese")).toBe(false);
    expect(archivedInWindow(archivedVoce(-1), "tutto")).toBe(true);
  });

  it("filters a window by project", () => {
    const archiviate: RegiaArchived = {
      voci: [archivedVoce(0, "alpha"), archivedVoce(2, "beta"), archivedVoce(40, "alpha")],
      totale: 3,
      oggi: 1,
      settimana: 2,
      mese: 2,
      serie: [],
    };
    expect(filtraArchived(archiviate, "settimana").length).toBe(2);
    expect(filtraArchived(archiviate, "settimana", "alpha").length).toBe(1);
    expect(archivedCount(archiviate, "tutto")).toBe(3);
    expect(archivedCount(archiviate, "mese")).toBe(2);
  });

  it("scales sparkline bars from the tallest day", () => {
    const serie = [
      { data: "2026-12-10", n: 0 },
      { data: "2026-12-11", n: 2 },
      { data: "2026-12-12", n: 4 },
    ];
    const max = serieMax(serie);
    expect(max).toBe(4);
    expect(barHeight(4, max)).toBe(100);
    expect(barHeight(2, max)).toBe(50);
    expect(barHeight(0, max)).toBe(4);
    expect(serieMax([])).toBe(1);
  });

  it("keeps the four v1 columns in order", () => {
    expect(REGIA_COLONNE).toEqual(["pianificato", "in corso", "bloccato", "fatto"]);
  });
});
