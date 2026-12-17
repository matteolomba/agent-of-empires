// @vitest-environment jsdom

import { describe, expect, it } from "vitest";

import { cardKey, colonnaDrop, type RegiaBoardResponse, type RegiaCard } from "../../lib/regiaBoard";

const cardBase: RegiaCard = {
  change: "",
  progetto: "alpha",
  stato: "in corso",
  fetta: "1.1",
  sessioni: [],
  stato_sessioni: [],
  bloccata: false,
  mappa: "non avviato",
};

const uno = { ...cardBase, change: "uno" };
const due = { ...cardBase, change: "due" };

const board: RegiaBoardResponse = {
  colonne: { pianificato: [uno], "in corso": [], bloccato: [], fatto: [due] },
  fonti: {},
  completo: true,
  sessioni_senza_piano: 0,
  totali: 2,
  fonti_silenziose: [],
  registro: { schema: 1, voci: [] },
  archiviate: { voci: [], totale: 0, oggi: 0, settimana: 0, mese: 0, serie: [] },
  stato: { spostamenti: {}, storia: [] },
};

const id = (card: RegiaCard) => cardKey(card);

describe("colonnaDrop", () => {
  it("moves a card to the column under the pointer", () => {
    expect(colonnaDrop(board, id(uno), "fatto")).toBe("fatto");
  });

  it("takes the column of the card under the pointer", () => {
    expect(colonnaDrop(board, id(uno), id(due))).toBe("fatto");
  });

  it("changes nothing when the drop stays in the same column", () => {
    expect(colonnaDrop(board, id(uno), "pianificato")).toBeNull();
    expect(colonnaDrop(board, id(uno), id(uno))).toBeNull();
  });

  it("ignores an unknown target", () => {
    expect(colonnaDrop(board, id(uno), "sconosciuto")).toBeNull();
  });
});
