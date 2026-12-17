// @vitest-environment jsdom

// Characterization tests for RegiaBoardView, written before the tab split:
// they pin the board tab's rendering, filtering, actions, drag payload and undo
// gate, which the split must keep working.

import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RegiaBoardView } from "../RegiaBoardView";
import type { RegiaBoardResponse, RegiaCard, RegiaVoceCoda } from "../../lib/regiaBoard";

const cardBase: RegiaCard = {
  change: "",
  progetto: "",
  stato: "in corso",
  fetta: "1.1",
  sessioni: [],
  stato_sessioni: [],
  bloccata: false,
  mappa: "non avviato",
};

const board: RegiaBoardResponse = {
  colonne: {
    pianificato: [{ ...cardBase, change: "uno", progetto: "alpha" }],
    "in corso": [],
    bloccato: [],
    fatto: [{ ...cardBase, change: "due", progetto: "beta" }],
  },
  fonti: {},
  completo: true,
  sessioni_senza_piano: 0,
  totali: 2,
  fonti_silenziose: [],
  registro: { schema: 1, voci: [] },
  archiviate: { voci: [], totale: 0, oggi: 0, settimana: 0, mese: 0, serie: [] },
  stato: { spostamenti: {}, storia: [{ chiave: "alpha/uno", colonna: "fatto" }] },
};

const voce: RegiaVoceCoda = {
  id: "s1|uno",
  sessione: "s1",
  progetto: "alpha",
  change: "in-coda",
  fetta: "1.1",
  titolo: "Uno",
  testo: "prompt",
  stato: "approvata",
  approvata_il: "2026-12-17",
  tentativi: 0,
  ultimo_esito: "",
};

const json = (body: unknown) => new Response(JSON.stringify(body));

function stubFetch() {
  const fetchMock = vi.fn(async (url: string) => {
    if (url === "/api/board") return json(board);
    if (url === "/api/progetti")
      return json({
        progetti: [
          { nome: "alpha", path: "/a", piani: 1, per_stato: {} },
          { nome: "beta", path: "/b", piani: 1, per_stato: {} },
        ],
      });
    if (url === "/api/regia/approvazioni")
      return json({ proposte: [], voci: [voce], storia: [], snapshot: {}, rifiutate: [] });
    if (url === "/api/regia/azioni") return json(voce);
    if (url === "/api/regia/board/move")
      return json({ esito: "spostato", change: "uno", colonna: "fatto", stato: { spostamenti: {}, storia: [] } });
    return new Response("", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

const renderView = () =>
  render(
    <MemoryRouter initialEntries={["/board"]}>
      <RegiaBoardView />
    </MemoryRouter>,
  );

const posted = (calls: readonly unknown[][], path: string) =>
  calls
    .filter(([url, init]) => url === path && (init as RequestInit | undefined)?.method === "POST")
    .map(([, init]) => JSON.parse((init as RequestInit).body as string));

afterEach(() => vi.unstubAllGlobals());

describe("RegiaBoardView (board tab)", () => {
  it("renders every column and card from the board response", async () => {
    stubFetch();
    renderView();

    await screen.findByText("uno");
    expect(screen.getByText("due")).toBeTruthy();
    expect(screen.getByRole("heading", { name: /Pianificato/ })).toBeTruthy();
    expect(screen.getByRole("heading", { name: /Fatto/ })).toBeTruthy();
  });

  it("filters cards by project", async () => {
    stubFetch();
    renderView();

    await screen.findByText("uno");
    fireEvent.change(screen.getByLabelText("Filter by project"), { target: { value: "alpha" } });

    expect(screen.getByText("uno")).toBeTruthy();
    expect(screen.queryByText("due")).toBeNull();
  });

  it("queues the action of the clicked card", async () => {
    const fetchMock = stubFetch();
    renderView();

    await screen.findByText("uno");
    const [firstAction] = screen.getAllByRole("button", { name: "Miglioramenti" });
    fireEvent.click(firstAction!);

    await waitFor(() =>
      expect(posted(fetchMock.mock.calls, "/api/regia/azioni")).toEqual([{ azione: "miglioramenti", change: "uno" }]),
    );
  });

  it("carries the dragged card identity in the drag payload and moves it on drop", async () => {
    const fetchMock = stubFetch();
    renderView();

    const title = await screen.findByText("uno");
    const article = title.closest("article")!;
    const setData = vi.fn();
    fireEvent.dragStart(article, { dataTransfer: { setData, effectAllowed: "" } });
    expect(setData).toHaveBeenCalledWith(
      "application/x-regia-card",
      JSON.stringify({ progetto: "alpha", change: "uno" }),
    );

    const column = screen.getByRole("heading", { name: /Fatto/ }).closest("section")!;
    fireEvent.drop(column, { dataTransfer: { getData: () => setData.mock.calls[0]![1] as string } });

    await waitFor(() =>
      expect(posted(fetchMock.mock.calls, "/api/regia/board/move")).toEqual([
        { change: "uno", colonna: "fatto", progetto: "alpha" },
      ]),
    );
  });

  it("enables undo only when the server has a move history", async () => {
    stubFetch();
    renderView();

    await screen.findByText("uno");
    expect(screen.getByRole("button", { name: "Undo" })).toHaveProperty("disabled", false);
  });
});
