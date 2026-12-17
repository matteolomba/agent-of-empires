// @vitest-environment jsdom

// Characterization tests for useRegiaBoard, written before the tab split:
// they pin the data loading and the action round-trips the split must keep.

import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useRegiaBoard } from "../useRegiaBoard";
import {
  cardKey,
  type RegiaApprovazioniResponse,
  type RegiaBoardResponse,
  type RegiaCard,
  type RegiaVoceCoda,
} from "../../lib/regiaBoard";

const card: RegiaCard = {
  change: "uno",
  progetto: "alpha",
  stato: "in corso",
  fetta: "1.1",
  sessioni: [],
  stato_sessioni: [],
  bloccata: false,
  mappa: "non avviato",
};

const board: RegiaBoardResponse = {
  colonne: { pianificato: [card], "in corso": [], bloccato: [], fatto: [] },
  fonti: {},
  completo: true,
  sessioni_senza_piano: 0,
  totali: 1,
  fonti_silenziose: [],
  registro: { schema: 1, voci: [] },
  archiviate: { voci: [], totale: 0, oggi: 0, settimana: 0, mese: 0, serie: [] },
  stato: { spostamenti: {}, storia: [] },
  knowledge: { items: [], aggiornato_il: "2026-12-17" },
};

const voce: RegiaVoceCoda = {
  id: "s1|uno",
  sessione: "s1",
  progetto: "alpha",
  change: "uno",
  fetta: "1.1",
  titolo: "Uno",
  testo: "prompt",
  stato: "approvata",
  approvata_il: "2026-12-17",
  tentativi: 0,
  ultimo_esito: "",
};

const approvazioni: RegiaApprovazioniResponse = {
  proposte: [],
  voci: [voce],
  storia: [],
  snapshot: {},
  rifiutate: [],
};

const json = (body: unknown) => new Response(JSON.stringify(body));

/** Route the requests the hook makes; `overrides` replace a URL's answer. */
function stubFetch(overrides: Record<string, () => Response | Promise<Response>> = {}) {
  const fetchMock = vi.fn(async (url: string) => {
    const override = overrides[url];
    if (override) return await override();
    if (url === "/api/board") return json(board);
    if (url === "/api/progetti") return json({ progetti: [{ nome: "alpha", path: "/p", piani: 1, per_stato: {} }] });
    if (url === "/api/regia/approvazioni") return json(approvazioni);
    return new Response("", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

/** Minimal EventSource stand-in: instances are driven by the tests. */
class FakeEventSource {
  static instances: FakeEventSource[] = [];
  url: string;
  closed = false;
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  private handlers = new Map<string, () => void>();
  constructor(url: string) {
    this.url = url;
    FakeEventSource.instances.push(this);
  }
  addEventListener(type: string, handler: () => void) {
    this.handlers.set(type, handler);
  }
  close() {
    this.closed = true;
  }
  emit(type: string) {
    this.handlers.get(type)?.();
  }
}

const posted = (calls: readonly unknown[][], path: string) =>
  calls
    .filter(([url, init]) => url === path && (init as RequestInit | undefined)?.method === "POST")
    .map(([, init]) => JSON.parse((init as RequestInit).body as string));

afterEach(() => {
  vi.unstubAllGlobals();
  FakeEventSource.instances = [];
});

describe("useRegiaBoard", () => {
  it("loads the board, the projects and the queue on mount", async () => {
    stubFetch();
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.board?.colonne.pianificato).toHaveLength(1);
    expect(result.current.projects.map((project) => project.nome)).toEqual(["alpha"]);
    expect(result.current.approvazioni?.voci).toHaveLength(1);
    expect(result.current.error).toBeNull();
  });

  it("keeps the board error visible when the board request fails", async () => {
    stubFetch({ "/api/board": () => new Response("", { status: 500 }) });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.board).toBeNull();
    expect(result.current.error).toBe("The board could not be loaded.");
  });

  it("moves a card, then reloads the board from the server", async () => {
    const fetchMock = stubFetch({
      "/api/regia/board/move": () =>
        json({ esito: "spostato", change: "uno", colonna: "fatto", stato: { spostamenti: {}, storia: [] } }),
    });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    const boardCalls = fetchMock.mock.calls.filter(([url]) => url === "/api/board").length;
    await act(async () => {
      await result.current.sposta({ progetto: "alpha", change: "uno" }, "fatto");
    });

    expect(posted(fetchMock.mock.calls, "/api/regia/board/move")).toEqual([
      { change: "uno", colonna: "fatto", progetto: "alpha" },
    ]);
    expect(fetchMock.mock.calls.filter(([url]) => url === "/api/board").length).toBe(boardCalls + 1);
    expect(result.current.busy).toBe(false);
  });

  it("reverts the card and reports the error when the move fails", async () => {
    stubFetch({ "/api/regia/board/move": () => new Response("", { status: 500 }) });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    await act(async () => {
      await result.current.sposta({ progetto: "alpha", change: "uno" }, "fatto");
    });

    expect(result.current.board?.colonne.pianificato.map((row) => row.change)).toEqual(["uno"]);
    expect(result.current.error).toBe("The card could not be moved.");
  });

  it("queues an action with its model and reloads the queue", async () => {
    const fetchMock = stubFetch({ "/api/regia/azioni": () => json(voce) });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    await act(async () => {
      await result.current.inviaAzione({ progetto: "alpha", change: "uno" }, "implementa", "m1");
    });

    expect(posted(fetchMock.mock.calls, "/api/regia/azioni")).toEqual([
      { azione: "implementa", change: "uno", progetto: "alpha", modello: "m1" },
    ]);
    expect(result.current.esiti[cardKey({ progetto: "alpha", change: "uno" })]?.messaggio).toBe(
      "implementa accodata per uno",
    );
    expect(result.current.azioneBusy).toEqual({});
  });

  it("marks a knowledge item as such when queueing its action", async () => {
    const fetchMock = stubFetch({ "/api/regia/azioni": () => json(voce) });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    await act(async () => {
      await result.current.inviaAzione({ progetto: "alpha", change: "item-1" }, "bug", "", "item");
    });

    expect(posted(fetchMock.mock.calls, "/api/regia/azioni")).toEqual([
      { azione: "bug", change: "item-1", progetto: "alpha", kind: "item" },
    ]);
  });

  it("keeps one busy card from blocking another", async () => {
    const { promise: gate, resolve: release } = Promise.withResolvers<void>();
    const fetchMock = stubFetch({
      "/api/regia/azioni": async () => {
        await gate;
        return json(voce);
      },
    });
    const { result } = renderHook(() => useRegiaBoard());
    await waitFor(() => expect(result.current.loading).toBe(false));

    const uno = { progetto: "alpha", change: "uno" };
    const due = { progetto: "alpha", change: "due" };
    let first: Promise<void> = Promise.resolve();
    let second: Promise<void> = Promise.resolve();
    act(() => {
      first = result.current.inviaAzione(uno, "implementa", "");
      second = result.current.inviaAzione(due, "bug", "");
    });

    await waitFor(() => expect(result.current.azioneBusy[cardKey(uno)]).toBe("implementa"));
    expect(result.current.azioneBusy[cardKey(due)]).toBe("bug");
    expect(posted(fetchMock.mock.calls, "/api/regia/azioni")).toHaveLength(2);

    release();
    await act(async () => {
      await Promise.all([first, second]);
    });

    expect(result.current.esiti[cardKey(uno)]?.errore).toBe(false);
    expect(result.current.esiti[cardKey(due)]?.errore).toBe(false);
    expect(result.current.azioneBusy).toEqual({});
  });

  it("opens the board stream and reloads on a signal", async () => {
    vi.stubGlobal("EventSource", FakeEventSource);
    const fetchMock = stubFetch();
    const { result } = renderHook(() => useRegiaBoard());
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(FakeEventSource.instances[0]?.url).toBe("/api/regia/board/stream");

    const calls = () => fetchMock.mock.calls.filter(([url]) => url === "/api/board").length;
    const prima = calls();
    act(() => FakeEventSource.instances[0]!.emit("board"));
    await waitFor(() => expect(calls()).toBe(prima + 1));
  });

  it("closes the stream while the page is hidden and reopens it", async () => {
    vi.stubGlobal("EventSource", FakeEventSource);
    stubFetch();
    renderHook(() => useRegiaBoard());
    await waitFor(() => expect(FakeEventSource.instances.length).toBe(1));

    let stato: DocumentVisibilityState = "hidden";
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => stato });
    try {
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      expect(FakeEventSource.instances[0]?.closed).toBe(true);

      stato = "visible";
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      expect(FakeEventSource.instances[1]).toBeDefined();
    } finally {
      Reflect.deleteProperty(document, "visibilityState");
    }
  });

  it("reconnects with the shared backoff after an error", async () => {
    vi.stubGlobal("EventSource", FakeEventSource);
    stubFetch();
    renderHook(() => useRegiaBoard());
    await waitFor(() => expect(FakeEventSource.instances.length).toBe(1));

    vi.useFakeTimers();
    try {
      act(() => FakeEventSource.instances[0]!.onerror?.());
      expect(FakeEventSource.instances[0]?.closed).toBe(true);
      act(() => vi.advanceTimersByTime(200));
      expect(FakeEventSource.instances.length).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("defers a stream signal while a card is dragged", async () => {
    vi.stubGlobal("EventSource", FakeEventSource);
    const fetchMock = stubFetch();
    const { result } = renderHook(() => useRegiaBoard());
    await waitFor(() => expect(result.current.loading).toBe(false));

    const calls = () => fetchMock.mock.calls.filter(([url]) => url === "/api/board").length;
    const prima = calls();
    act(() => result.current.inizioDrag());
    act(() => FakeEventSource.instances[0]!.emit("board"));
    expect(calls()).toBe(prima);

    act(() => result.current.fineDrag());
    await waitFor(() => expect(calls()).toBe(prima + 1));
  });

  it("discards a board answer that arrives out of order", async () => {
    const { promise: gate, resolve: release } = Promise.withResolvers<void>();
    let boardCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        if (url === "/api/board") {
          boardCalls += 1;
          if (boardCalls === 2) {
            await gate;
            return json({ ...board, colonne: { ...board.colonne, pianificato: [{ ...card, change: "vecchia" }] } });
          }
          return json({
            ...board,
            colonne: { ...board.colonne, pianificato: [{ ...card, change: `nuova-${boardCalls}` }] },
          });
        }
        if (url === "/api/progetti") return json({ progetti: [] });
        return json(approvazioni);
      }),
    );
    const { result } = renderHook(() => useRegiaBoard());
    await waitFor(() => expect(result.current.loading).toBe(false));

    let slow: Promise<void> = Promise.resolve();
    act(() => {
      slow = result.current.ricarica();
    });
    act(() => {
      void result.current.ricarica();
    });
    await waitFor(() => expect(boardCalls).toBe(3));

    release();
    await act(async () => {
      await slow;
    });
    expect(result.current.board?.colonne.pianificato[0]?.change).toBe("nuova-3");
  });

  it("undoes the last move through the server", async () => {
    const fetchMock = stubFetch({
      "/api/regia/board/undo": () => json({ esito: "annullato", stato: { spostamenti: {}, storia: [] } }),
    });
    const { result } = renderHook(() => useRegiaBoard());

    await waitFor(() => expect(result.current.loading).toBe(false));
    await act(async () => {
      await result.current.annulla();
    });

    expect(posted(fetchMock.mock.calls, "/api/regia/board/undo")).toEqual([{}]);
    expect(result.current.busy).toBe(false);
  });
});
